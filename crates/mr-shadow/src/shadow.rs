//! `mreplay shadow up|down|list`: database copies in Docker, restored from a snapshot.
//!
//! The dump is restored once, into the first shadow. That shadow is then stopped and its data volume copied for each
//! further shadow, which is much faster than restoring again and guarantees every shadow starts byte-identical,
//! statistics included. Each copy drops `auto.cnf` so it gets its own server UUID.
//!
//! The state of a set of shadows (names, ports, passwords) lives in `<state>/shadows.json`, by default
//! `.mreplay/shadows.json` in the working directory.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::client::{Client, Endpoint, clean_stderr};
use crate::docker::{Docker, LABEL};
use crate::snapshot::Manifest;
use crate::version::{Flavor, ServerVersion, version_from_image};
use crate::{Result, ShadowError, quote_ident, quote_str, random_secret};

pub const STATE_FILE: &str = "shadows.json";
/// The account migrations and replays use on every shadow.
pub const APP_USER: &str = "mreplay";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shadow {
    pub name: String,
    pub container: String,
    pub volume: String,
    /// Port on 127.0.0.1.
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowSet {
    pub version: u32,
    pub snapshot: PathBuf,
    pub image: String,
    pub flavor: Flavor,
    pub server_version: String,
    pub databases: Vec<String>,
    pub root_password: String,
    pub user: String,
    pub password: String,
    pub created_at: String,
    /// mysqld options applied from production's variables.
    pub server_flags: Vec<String>,
    pub shadows: Vec<Shadow>,
    /// A volume holding the restored data as it was before any shadow ran, for `reset` (`up --pristine`).
    #[serde(default)]
    pub pristine: Option<String>,
    #[serde(default)]
    pub cpus: Option<String>,
    #[serde(default)]
    pub memory: Option<String>,
}

impl ShadowSet {
    pub fn load(state_dir: &Path) -> Result<Option<ShadowSet>> {
        let path = state_dir.join(STATE_FILE);
        match File::open(&path) {
            Ok(f) => Ok(Some(serde_json::from_reader(BufReader::new(f))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(state_dir)?;
        let tmp = state_dir.join(format!("{STATE_FILE}.partial"));
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            serde_json::to_writer_pretty(&mut w, self)?;
            w.flush()?;
        }
        std::fs::rename(&tmp, state_dir.join(STATE_FILE))?;
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<&Shadow> {
        self.shadows.iter().find(|s| s.name == name).ok_or_else(|| {
            let names: Vec<&str> = self.shadows.iter().map(|s| s.name.as_str()).collect();
            ShadowError::Invalid(format!("no shadow named {name:?} (shadows: {})", names.join(", ")))
        })
    }

    fn tools(&self) -> ServerVersion {
        version_from_image(&self.image)
            .or_else(|| ServerVersion::parse(&self.server_version))
            .unwrap_or(ServerVersion { flavor: self.flavor, major: 8, minor: 0, patch: 0, raw: String::new() })
    }

    pub fn root<'a>(&self, docker: &'a Docker, shadow: &Shadow) -> Client<'a> {
        Client {
            docker,
            endpoint: Endpoint::Container(shadow.container.clone()),
            program: self.tools().client().to_owned(),
            user: "root".into(),
            password: self.root_password.clone(),
            database: None,
        }
    }

    /// The application account, in the first snapshot database.
    pub fn app<'a>(&self, docker: &'a Docker, shadow: &Shadow) -> Client<'a> {
        Client {
            user: self.user.clone(),
            password: self.password.clone(),
            database: self.databases.first().cloned(),
            ..self.root(docker, shadow)
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpOptions {
    pub snapshot_dir: PathBuf,
    pub names: Vec<String>,
    /// Override the snapshot's image (e.g. to compare a server upgrade).
    pub image: Option<String>,
    pub cpus: Option<String>,
    pub memory: Option<String>,
    /// Apply production's variables as mysqld options.
    pub sync_vars: bool,
    pub ready_timeout: Duration,
    /// Keep a copy of the restored data so shadows can be reset without restoring again.
    pub pristine: bool,
}

/// What `up` did, for the CLI.
#[derive(Debug, Clone)]
pub struct UpReport {
    pub set: ShadowSet,
    pub restore_secs: f64,
    pub clone_secs: f64,
    pub total_secs: f64,
    pub tables_analyzed: usize,
    pub notes: Vec<String>,
}

pub fn container_name(name: &str) -> String {
    format!("mreplay-{name}")
}

fn validate_names(names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Err(ShadowError::Invalid("give at least one shadow name".into()));
    }
    for (i, n) in names.iter().enumerate() {
        let ok = !n.is_empty()
            && n.len() <= 40
            && n.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_');
        if !ok {
            return Err(ShadowError::Invalid(format!("bad shadow name {n:?}: use lowercase letters, digits, - and _")));
        }
        if names[..i].contains(n) {
            return Err(ShadowError::Invalid(format!("shadow name {n:?} given twice")));
        }
    }
    Ok(())
}

/// mysqld options that make a shadow behave like production. Returns the options and notes about values that could
/// not be applied as they were.
pub fn mysqld_flags(vars: &BTreeMap<String, String>, flavor: Flavor) -> (Vec<String>, Vec<String>) {
    const APPLIED: &[(&str, &str)] = &[
        ("sql_mode", "sql-mode"),
        ("lower_case_table_names", "lower-case-table-names"),
        ("character_set_server", "character-set-server"),
        ("collation_server", "collation-server"),
        ("explicit_defaults_for_timestamp", "explicit-defaults-for-timestamp"),
        ("optimizer_switch", "optimizer-switch"),
        ("transaction_isolation", "transaction-isolation"),
        ("tx_isolation", "transaction-isolation"),
        ("innodb_strict_mode", "innodb-strict-mode"),
        ("innodb_page_size", "innodb-page-size"),
        ("max_allowed_packet", "max-allowed-packet"),
        ("group_concat_max_len", "group-concat-max-len"),
        ("div_precision_increment", "div-precision-increment"),
        ("default_storage_engine", "default-storage-engine"),
        ("log_bin_trust_function_creators", "log-bin-trust-function-creators"),
        ("sql_require_primary_key", "sql-require-primary-key"),
    ];
    let mut flags = Vec::new();
    let mut notes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (var, opt) in APPLIED {
        let Some(value) = vars.get(*var) else { continue };
        if !seen.insert(*opt) {
            continue;
        }
        let mut value = value.clone();
        if *var == "lower_case_table_names" && value == "2" {
            notes.push("production has lower_case_table_names = 2 (macOS/Windows); shadows use 1".into());
            value = "1".into();
        }
        if *var == "sql_require_primary_key" && flavor == Flavor::MariaDb {
            continue;
        }
        flags.push(format!("--{opt}={value}"));
    }
    if let Some(tz) = vars.get("time_zone") {
        let b = tz.as_bytes();
        let offset = b.len() == 6 && matches!(b[0], b'+' | b'-') && b[3] == b':';
        if offset {
            flags.push(format!("--default-time-zone={tz}"));
        } else if tz != "SYSTEM" {
            notes.push(format!("production time_zone is {tz:?}; shadows use UTC (named zones need time zone tables)"));
        } else if let Some(sys) = vars.get("system_time_zone").filter(|s| !s.is_empty() && *s != "UTC") {
            notes.push(format!("production runs in system time zone {sys}; shadows run in UTC"));
        }
    }
    (flags, notes)
}

/// Create the shadows. `log` receives progress lines.
pub fn up(docker: &Docker, state_dir: &Path, opts: &UpOptions, log: &mut dyn FnMut(String)) -> Result<UpReport> {
    let t0 = Instant::now();
    validate_names(&opts.names)?;
    if let Some(existing) = ShadowSet::load(state_dir)? {
        let names: Vec<&str> = existing.shadows.iter().map(|s| s.name.as_str()).collect();
        return Err(ShadowError::Invalid(format!(
            "shadows are already up ({}; state in {}); run `mreplay shadow down` first",
            names.join(", "),
            state_dir.display()
        )));
    }
    docker.server_version()?;
    let manifest = Manifest::load(&opts.snapshot_dir)?;
    let dump = manifest.dump_path(&opts.snapshot_dir);
    if !dump.exists() {
        return Err(ShadowError::Invalid(format!("snapshot dump {} is missing", dump.display())));
    }
    for n in &opts.names {
        let c = container_name(n);
        if docker.exists("container", &c) || docker.exists("volume", &format!("{c}-data")) {
            return Err(ShadowError::Invalid(format!(
                "a container or volume named {c} already exists; remove it or pick another shadow name"
            )));
        }
    }
    if opts.pristine && docker.exists("volume", PRISTINE_VOLUME) {
        return Err(ShadowError::Invalid(format!(
            "volume {PRISTINE_VOLUME} already exists (left from earlier shadows?); remove it first"
        )));
    }
    let image = opts.image.clone().unwrap_or_else(|| manifest.image.clone());
    let (flags, mut notes) =
        if opts.sync_vars { mysqld_flags(&manifest.server_vars, manifest.flavor) } else { (Vec::new(), Vec::new()) };
    if opts.image.is_some() && opts.image.as_deref() != Some(manifest.image.as_str()) {
        notes.push(format!("shadows run {image}; production ran {}", manifest.image));
    }

    let mut set = ShadowSet {
        version: 1,
        snapshot: std::path::absolute(&opts.snapshot_dir).unwrap_or_else(|_| opts.snapshot_dir.clone()),
        image: image.clone(),
        flavor: manifest.flavor,
        server_version: manifest.server_version.clone(),
        databases: manifest.databases.clone(),
        root_password: random_secret(),
        user: APP_USER.into(),
        password: random_secret(),
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        server_flags: flags.clone(),
        shadows: Vec::new(),
        pristine: None,
        cpus: opts.cpus.clone(),
        memory: opts.memory.clone(),
    };
    // Save early so `shadow down` can clean up if anything below fails.
    let placeholder = |n: &String| Shadow {
        name: n.clone(),
        container: container_name(n),
        volume: format!("{}-data", container_name(n)),
        port: 0,
    };
    set.shadows = opts.names.iter().map(placeholder).collect();
    set.save(state_dir)?;

    let first = set.shadows[0].clone();
    log(format!("starting shadow {} ({image})", first.name));
    create_volume(docker, &first)?;
    run_container(docker, &set, &first, &opts.cpus, &opts.memory)?;
    set.root(docker, &first).wait_ready(opts.ready_timeout)?;

    let tr = Instant::now();
    log(format!("restoring {} into shadow {}", human_bytes(manifest.sql_bytes), first.name));
    restore(&set.root(docker, &first), &dump)?;
    let root = set.root(docker, &first);
    root.execute(&format!(
        "CREATE USER {u}@'%' IDENTIFIED BY {p}; GRANT ALL PRIVILEGES ON *.* TO {u}@'%' WITH GRANT OPTION;",
        u = quote_str(&set.user),
        p = quote_str(&set.password)
    ))?;
    let tables_analyzed = analyze(&root, &set.databases)?;
    let restore_secs = tr.elapsed().as_secs_f64();
    log(format!("restored and analyzed {tables_analyzed} tables in {restore_secs:.1} s"));

    let tc = Instant::now();
    if set.shadows.len() > 1 || opts.pristine {
        docker.output(&["stop", "--time", "120", &first.container])?;
        if opts.pristine {
            let volume = PRISTINE_VOLUME.to_owned();
            log(format!("keeping a pristine copy of shadow {} in volume {volume}", first.name));
            docker.output(&["volume", "create", "--label", &format!("{LABEL}=pristine"), &volume])?;
            set.pristine = Some(volume.clone());
            set.save(state_dir)?;
            copy_volume(docker, &image, &first.volume, &volume)?;
        }
        for s in &set.shadows[1..] {
            log(format!("cloning shadow {} into {}", first.name, s.name));
            create_volume(docker, s)?;
            copy_volume(docker, &image, &first.volume, &s.volume)?;
            run_container(docker, &set, s, &opts.cpus, &opts.memory)?;
        }
        docker.output(&["start", &first.container])?;
        for s in &set.shadows {
            set.root(docker, s).wait_ready(opts.ready_timeout)?;
        }
    }
    let clone_secs = tc.elapsed().as_secs_f64();

    for s in &mut set.shadows {
        s.port = docker.host_port(&s.container, 3306)?;
    }
    set.save(state_dir)?;
    Ok(UpReport { set, restore_secs, clone_secs, total_secs: t0.elapsed().as_secs_f64(), tables_analyzed, notes })
}

/// The volume `up --pristine` keeps.
pub const PRISTINE_VOLUME: &str = "mreplay-pristine-data";

/// Copy a stopped server's data directory to another volume (`auto.cnf` is dropped so the copy gets its own UUID).
fn copy_volume(docker: &Docker, image: &str, from: &str, to: &str) -> Result<()> {
    docker
        .output(&[
            "run",
            "--rm",
            "-v",
            &format!("{from}:/from:ro"),
            "-v",
            &format!("{to}:/to"),
            "--entrypoint",
            "sh",
            image,
            "-c",
            "cp -a /from/. /to/ && rm -f /to/auto.cnf",
        ])
        .map(|_| ())
}

/// Put shadows back to the snapshot's state from the pristine copy: each gets a new container and volume (and a new
/// port). Much faster than restoring the dump again.
pub fn reset(
    docker: &Docker,
    state_dir: &Path,
    names: &[String],
    ready_timeout: Duration,
    log: &mut dyn FnMut(String),
) -> Result<ShadowSet> {
    let Some(mut set) = ShadowSet::load(state_dir)? else {
        return Err(ShadowError::Invalid(format!("no shadows (state directory {})", state_dir.display())));
    };
    let Some(pristine) = set.pristine.clone() else {
        return Err(ShadowError::Invalid(
            "these shadows have no pristine copy; create them with `shadow up --pristine`".into(),
        ));
    };
    let targets: Vec<Shadow> = if names.is_empty() {
        set.shadows.clone()
    } else {
        names.iter().map(|n| set.get(n).cloned()).collect::<Result<_>>()?
    };
    // In parallel: on a slow Docker host each reset is mostly waiting.
    log(format!("resetting {}", targets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")));
    let results: Vec<Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|s| {
                let (set, pristine) = (&set, &pristine);
                scope.spawn(move || -> Result<()> {
                    remove_one(docker, s)?;
                    create_volume(docker, s)?;
                    copy_volume(docker, &set.image, pristine, &s.volume)?;
                    run_container(docker, set, s, &set.cpus, &set.memory)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(ShadowError::Invalid("reset thread panicked".into()))))
            .collect()
    });
    results.into_iter().collect::<Result<Vec<()>>>()?;
    for s in &targets {
        set.root(docker, s).wait_ready(ready_timeout)?;
        let port = docker.host_port(&s.container, 3306)?;
        if let Some(x) = set.shadows.iter_mut().find(|x| x.name == s.name) {
            x.port = port;
        }
    }
    set.save(state_dir)?;
    Ok(set)
}

fn create_volume(docker: &Docker, s: &Shadow) -> Result<()> {
    docker.output(&["volume", "create", "--label", &format!("{LABEL}={}", s.name), &s.volume]).map(|_| ())
}

fn run_container(
    docker: &Docker,
    set: &ShadowSet,
    s: &Shadow,
    cpus: &Option<String>,
    memory: &Option<String>,
) -> Result<()> {
    let mut args: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        // A minimal init reaps zombie processes, which otherwise can leave a container that cannot be removed.
        "--init".into(),
        "--name".into(),
        s.container.clone(),
        "--label".into(),
        format!("{LABEL}={}", s.name),
        "-v".into(),
        format!("{}:/var/lib/mysql", s.volume),
        "-e".into(),
        "MYSQL_ROOT_PASSWORD".into(),
        "-e".into(),
        "MARIADB_ROOT_PASSWORD".into(),
        "-p".into(),
        "127.0.0.1::3306".into(),
    ];
    if let Some(c) = cpus {
        args.extend(["--cpus".into(), c.clone()]);
    }
    if let Some(m) = memory {
        args.extend(["--memory".into(), m.clone()]);
    }
    args.push(set.image.clone());
    args.extend(set.server_flags.iter().cloned());
    let out = docker
        .command()
        .args(&args)
        .env("MYSQL_ROOT_PASSWORD", &set.root_password)
        .env("MARIADB_ROOT_PASSWORD", &set.root_password)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| ShadowError::DockerMissing(e.to_string()))?;
    if !out.status.success() {
        return Err(ShadowError::Docker {
            command: format!("run {} {}", s.container, set.image),
            message: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    Ok(())
}

/// Stream the dump into the server. `SET @@GLOBAL.GTID_PURGED` is dropped: shadows start with their own GTID history,
/// and the snapshot's position is in the manifest.
fn restore(client: &Client, dump: &Path) -> Result<()> {
    let mut input = BufReader::with_capacity(1 << 20, zstd::stream::Decoder::new(File::open(dump)?)?);
    let extra = vec!["--max-allowed-packet=1G".to_owned(), "--default-character-set=utf8mb4".to_owned()];
    let mut child = client.spawn(&client.program, &extra, Stdio::piped(), Stdio::null())?;
    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr_reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = BufReader::new(stderr).read_to_end(&mut s);
        s
    });
    let mut stdin = BufWriter::with_capacity(1 << 20, child.stdin.take().expect("stdin is piped"));
    let mut line = Vec::new();
    let mut skipping = false;
    let mut copy = || -> std::io::Result<()> {
        loop {
            line.clear();
            if input.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let ends_stmt = line.windows(2).any(|w| w == b"';");
            if skipping {
                skipping = !ends_stmt;
                continue;
            }
            if line.starts_with(b"SET @@GLOBAL.GTID_PURGED") {
                skipping = !ends_stmt;
                continue;
            }
            stdin.write_all(&line)?;
        }
        stdin.flush()
    };
    let copied = copy();
    drop(stdin);
    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        return Err(ShadowError::Client {
            program: format!("restore ({})", client.program),
            message: clean_stderr(&stderr),
        });
    }
    copied?;
    Ok(())
}

/// `ANALYZE TABLE` every base table so the shadows' plans start from fresh statistics.
fn analyze(root: &Client, databases: &[String]) -> Result<usize> {
    if databases.is_empty() {
        return Ok(0);
    }
    let list: Vec<String> = databases.iter().map(|d| quote_str(d)).collect();
    let rows = root.query(&format!(
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.TABLES WHERE TABLE_TYPE = 'BASE TABLE' AND TABLE_SCHEMA IN ({})",
        list.join(", ")
    ))?;
    let names: Vec<String> = rows
        .iter()
        .map(|r| format!("{}.{}", quote_ident(&crate::tsv::text(r, 0)), quote_ident(&crate::tsv::text(r, 1))))
        .collect();
    for chunk in names.chunks(100) {
        root.execute(&format!("ANALYZE TABLE {};", chunk.join(", ")))?;
    }
    Ok(names.len())
}

/// What `down` removed, and what it could not.
#[derive(Debug, Clone, Default)]
pub struct DownReport {
    pub removed: Vec<String>,
    /// Shadow name and error. These stay in the state file so `down` can be run again.
    pub failed: Vec<(String, String)>,
}

/// Remove shadows: `names` or, when empty, the whole set. Every shadow is attempted even if one fails.
pub fn down(docker: &Docker, state_dir: &Path, names: &[String]) -> Result<DownReport> {
    let Some(mut set) = ShadowSet::load(state_dir)? else {
        return Ok(DownReport::default());
    };
    let targets: Vec<Shadow> = if names.is_empty() {
        set.shadows.clone()
    } else {
        names.iter().map(|n| set.get(n).cloned()).collect::<Result<_>>()?
    };
    let mut report = DownReport::default();
    for s in &targets {
        match remove_one(docker, s) {
            Ok(()) => report.removed.push(s.name.clone()),
            Err(e) => report.failed.push((s.name.clone(), e.to_string())),
        }
    }
    set.shadows.retain(|s| !report.removed.contains(&s.name));
    if set.shadows.is_empty()
        && let Some(p) = &set.pristine
        && docker.exists("volume", p)
    {
        match docker.output(&["volume", "rm", p]) {
            Ok(_) => report.removed.push("pristine copy".into()),
            Err(e) => {
                report.failed.push(("pristine copy".into(), e.to_string()));
                set.save(state_dir)?;
                return Ok(report);
            }
        }
    }
    if set.shadows.is_empty() {
        let _ = std::fs::remove_file(state_dir.join(STATE_FILE));
        let _ = std::fs::remove_dir(state_dir);
    } else {
        set.save(state_dir)?;
    }
    Ok(report)
}

/// Remove a shadow's container and volume, retrying once: Docker Desktop sometimes refuses the first kill.
fn remove_one(docker: &Docker, s: &Shadow) -> Result<()> {
    let attempt = |args: &[&str], kind: &str, name: &str| -> Result<()> {
        if !docker.exists(kind, name) {
            return Ok(());
        }
        match docker.output(args) {
            Ok(_) => Ok(()),
            Err(_) => {
                std::thread::sleep(Duration::from_secs(5));
                if docker.exists(kind, name) { docker.output(args).map(|_| ()) } else { Ok(()) }
            }
        }
    };
    attempt(&["rm", "-f", "-v", &s.container], "container", &s.container)?;
    attempt(&["volume", "rm", &s.volume], "volume", &s.volume)
}

/// Whether each shadow's container is running.
pub fn status(docker: &Docker, set: &ShadowSet) -> Vec<(Shadow, bool)> {
    set.shadows.iter().map(|s| (s.clone(), docker.running(&s.container))).collect()
}

pub fn human_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} KB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated() {
        assert!(validate_names(&["a".into(), "b-2".into()]).is_ok());
        assert!(validate_names(&[]).is_err());
        assert!(validate_names(&["A".into()]).is_err());
        assert!(validate_names(&["a".into(), "a".into()]).is_err());
        assert!(validate_names(&["a b".into()]).is_err());
    }

    #[test]
    fn flags_from_production_vars() {
        let vars: BTreeMap<String, String> = [
            ("sql_mode", "STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION"),
            ("lower_case_table_names", "2"),
            ("character_set_server", "utf8mb4"),
            ("transaction_isolation", "READ-COMMITTED"),
            ("tx_isolation", "READ-COMMITTED"),
            ("time_zone", "+01:00"),
            ("innodb_buffer_pool_size", "134217728"),
            ("version", "8.0.40"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let (flags, notes) = mysqld_flags(&vars, Flavor::MySql);
        assert!(flags.contains(&"--sql-mode=STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION".to_owned()));
        assert!(flags.contains(&"--lower-case-table-names=1".to_owned()));
        assert!(flags.contains(&"--default-time-zone=+01:00".to_owned()));
        assert_eq!(flags.iter().filter(|f| f.starts_with("--transaction-isolation")).count(), 1);
        assert!(
            !flags.iter().any(|f| f.contains("buffer-pool")),
            "memory settings follow the container, not production"
        );
        assert_eq!(notes.len(), 1);

        let named: BTreeMap<String, String> = [("time_zone".to_owned(), "Africa/Lagos".to_owned())].into();
        let (flags, notes) = mysqld_flags(&named, Flavor::MySql);
        assert!(flags.is_empty());
        assert!(notes[0].contains("Africa/Lagos"));
    }
}
