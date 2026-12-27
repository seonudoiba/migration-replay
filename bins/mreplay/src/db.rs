//! `snapshot`, `shadow` and `migrate`: the commands that touch databases (milestone M1).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mr_shadow::migrate::{MigrateOptions, Step};
use mr_shadow::shadow::{UpOptions, human_bytes};
use mr_shadow::snapshot::SnapshotOptions;
use mr_shadow::{Docker, Dsn, ShadowSet};
use serde::Deserialize;

/// Where shadow state lives unless `--state` says otherwise.
pub(crate) const DEFAULT_STATE: &str = ".mreplay";
pub(crate) const DEFAULT_CONFIG: &str = "mreplay.toml";

#[derive(clap::Args)]
pub struct SnapshotArgs {
    /// Production, e.g. mysql://user@host:3306/app. The password can be left out and given in MYSQL_PWD.
    #[arg(long)]
    dsn: String,
    /// Database to dump (repeatable; default: the DSN's database).
    #[arg(long = "database")]
    databases: Vec<String>,
    /// Snapshot directory to create.
    #[arg(short, long)]
    output: PathBuf,
    /// Image for the dump tools and the shadows (default: the image matching production's version).
    #[arg(long)]
    image: Option<String>,
    /// Do not record the replication position (no RELOAD / REPLICATION CLIENT needed); replay will cut by time.
    #[arg(long)]
    no_position: bool,
    /// zstd compression level for the dump.
    #[arg(long, default_value_t = 3)]
    level: i32,
}

#[derive(Subcommand)]
pub enum ShadowCommand {
    /// Restore a snapshot into new shadows (the first is restored, the others cloned from it).
    Up(ShadowUpArgs),
    /// Remove shadows: all of them, or those named.
    Down(ShadowDownArgs),
    /// Put shadows back to the snapshot's state from the pristine copy (needs `up --pristine`).
    Reset(ShadowResetArgs),
    /// Show the shadows and how to connect to them.
    List(StateArg),
}

#[derive(clap::Args)]
pub struct StateArg {
    /// Directory holding the shadows' state.
    #[arg(long, default_value = DEFAULT_STATE)]
    state: PathBuf,
}

#[derive(clap::Args)]
pub struct ShadowUpArgs {
    /// Snapshot directory (from `mreplay snapshot`).
    #[arg(long)]
    snapshot: PathBuf,
    /// Shadow name (repeatable). Default: a and b.
    #[arg(long = "name")]
    names: Vec<String>,
    /// Image to run instead of the snapshot's, e.g. to test a server upgrade.
    #[arg(long)]
    image: Option<String>,
    /// CPU limit per shadow, e.g. 4.
    #[arg(long)]
    cpus: Option<String>,
    /// Memory limit per shadow, e.g. 8g.
    #[arg(long)]
    memory: Option<String>,
    /// Do not copy production's server variables (sql_mode, collations, optimizer_switch, …).
    #[arg(long)]
    no_vars: bool,
    /// How long to wait for each server to start.
    #[arg(long, default_value = "10m")]
    ready_timeout: String,
    /// Keep a copy of the restored data, so `shadow reset` can put shadows back quickly between runs.
    #[arg(long)]
    pristine: bool,
    /// Config file supplying [shadows] defaults, if present.
    #[arg(short, long, default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    #[command(flatten)]
    state: StateArg,
}

#[derive(clap::Args)]
pub struct ShadowResetArgs {
    /// Shadow to reset (repeatable). Default: all.
    #[arg(long = "name")]
    names: Vec<String>,
    /// How long to wait for each server to start.
    #[arg(long, default_value = "10m")]
    ready_timeout: String,
    #[command(flatten)]
    state: StateArg,
}

#[derive(clap::Args)]
pub struct ShadowDownArgs {
    /// Shadow to remove (repeatable). Default: all shadows in the state directory.
    #[arg(long = "name")]
    names: Vec<String>,
    /// Remove all shadows in the state directory (the default when no --name is given).
    #[arg(long, conflicts_with = "names")]
    all: bool,
    #[command(flatten)]
    state: StateArg,
}

/// The migration step, overriding the config's [migration] section.
#[derive(clap::Args)]
pub struct StepArgs {
    /// Config file with a [migration] section.
    #[arg(short, long, default_value = DEFAULT_CONFIG)]
    pub(crate) config: PathBuf,
    /// Migration command, overriding the config (`{{shadow.host}}` etc. are replaced).
    #[arg(long, conflicts_with = "sql_files")]
    command: Option<String>,
    /// SQL file to run, overriding the config (repeatable, in order).
    #[arg(long = "sql-file")]
    sql_files: Vec<PathBuf>,
    /// Working directory for the command.
    #[arg(long)]
    workdir: Option<PathBuf>,
    /// Stop the migration after this long, e.g. 2h.
    #[arg(long)]
    timeout: Option<String>,
}

#[derive(clap::Args)]
pub struct MigrateArgs {
    /// Shadow to migrate (repeatable). Default: b.
    #[arg(long = "shadow")]
    shadows: Vec<String>,
    #[command(flatten)]
    step: StepArgs,
    /// Results directory; each shadow gets a subdirectory.
    #[arg(short, long, default_value = "run/migrate")]
    output: PathBuf,
    /// Do not probe which ALTER algorithm (INSTANT, INPLACE, COPY) each DDL statement needs.
    #[arg(long)]
    no_probe: bool,
    /// Print the outcome as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    state: StateArg,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Config {
    migration: MigrationConfig,
    shadows: ShadowsConfig,
    pub(crate) expect: Vec<mr_report::Expect>,
    pub(crate) compare: CompareConfig,
    pub(crate) report: ReportConfig,
    pub(crate) perf: PerfConfig,
    pub(crate) locks: LocksConfig,
    pub(crate) ddl: DdlConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PerfConfig {
    pub(crate) p95_ratio_warn: Option<f64>,
    pub(crate) p95_ratio_block: Option<f64>,
    pub(crate) min_abs_ms: Option<f64>,
    pub(crate) p_max: Option<f64>,
    pub(crate) block_share: Option<f64>,
    pub(crate) full_scan_block_rows: Option<f64>,
    /// Compare EXPLAIN plans after the replay (default true).
    pub(crate) explain: Option<bool>,
    /// At most this many statements are explained (the busiest on B, and every slower one).
    pub(crate) explain_limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LocksConfig {
    pub(crate) warmup: Option<String>,
    pub(crate) cooldown: Option<String>,
    pub(crate) sample_every: Option<String>,
    pub(crate) mdl_wait_block_s: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DdlConfig {
    /// DDL that blocks writes for this many seconds or more fails the run.
    pub(crate) block_writes_s: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CompareConfig {
    pub(crate) fidelity_min: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ReportConfig {
    pub(crate) redact_samples: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MigrationConfig {
    command: Option<String>,
    workdir: Option<String>,
    env: BTreeMap<String, String>,
    timeout: Option<String>,
    sql_files: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ShadowsConfig {
    image: Option<String>,
    cpus: Option<toml::Value>,
    memory: Option<String>,
    vars_from_production: Option<bool>,
}

/// Load the config if the file exists. A missing default config is fine; a missing named one is not.
pub(crate) fn load_config(path: &Path) -> Result<(Config, PathBuf)> {
    let base = path.parent().map(Path::to_path_buf).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| ".".into());
    if !path.exists() {
        if path != Path::new(DEFAULT_CONFIG) {
            bail!("config file {} not found", path.display());
        }
        return Ok((Config::default(), base));
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let config: Config = toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
    for e in &config.expect {
        e.validate().map_err(|m| anyhow::anyhow!("invalid config {}: {m}", path.display()))?;
    }
    Ok((config, base))
}

pub(crate) fn one_line(sql: &str, max: usize) -> String {
    let s = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max { s.chars().take(max - 1).collect::<String>() + "…" } else { s }
}

/// The algorithm probe's results, one line per DDL statement.
fn print_probes(o: &mr_shadow::migrate::Outcome) {
    if o.probes.is_empty() {
        return;
    }
    println!("  algorithms  (what MySQL picks for each DDL statement; time on this full-size copy)");
    for p in &o.probes {
        let mark = if p.blocks_writes() { "BLOCKS WRITES" } else { "" };
        println!("    {:<28} {:>7.2} s  {:<13} {}", mr_report::probe_line(p), p.duration_s, mark, one_line(&p.sql, 70));
    }
}

pub(crate) fn duration(s: &str) -> Result<Duration> {
    Ok(Duration::from_nanos(super::parse_duration_ns(s)?))
}

fn progress(start: Instant) -> impl FnMut(String) {
    move |line| eprintln!("[{:>6.1}s] {line}", start.elapsed().as_secs_f64())
}

pub fn snapshot(a: SnapshotArgs) -> Result<()> {
    let docker = Docker::new();
    let dsn = Dsn::parse(&a.dsn)?;
    let opts = SnapshotOptions {
        dsn,
        databases: a.databases,
        out_dir: a.output.clone(),
        image: a.image,
        position: !a.no_position,
        level: a.level.clamp(1, 19),
    };
    let start = Instant::now();
    let m = mr_shadow::snapshot::take(&docker, &opts, &mut progress(start))?;
    println!("Snapshot {}", a.output.display());
    println!("  server      {} ({})", m.server_version, m.source);
    println!("  databases   {}", m.databases.join(", "));
    println!("  dump        {} SQL, {} compressed", human_bytes(m.sql_bytes), human_bytes(m.dump_bytes));
    match (&m.position.gtid_executed, &m.position.binlog_file, m.position.binlog_pos) {
        (Some(g), _, _) => println!("  position    GTID {g}"),
        (None, Some(f), Some(p)) => println!("  position    binlog {f}:{p}"),
        _ => println!("  position    none recorded (replay will cut by time)"),
    }
    println!("  shadows run {}", m.image);
    println!("  took        {:.1} s", start.elapsed().as_secs_f64());
    Ok(())
}

pub fn shadow(c: ShadowCommand) -> Result<()> {
    let docker = Docker::new();
    match c {
        ShadowCommand::Up(a) => {
            let (config, _) = load_config(&a.config)?;
            let cpus = a.cpus.or_else(|| {
                config.shadows.cpus.as_ref().map(|v| match v {
                    toml::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
            });
            let names = if a.names.is_empty() { vec!["a".to_owned(), "b".to_owned()] } else { a.names };
            let opts = UpOptions {
                snapshot_dir: a.snapshot,
                names,
                image: a.image.or(config.shadows.image),
                cpus,
                memory: a.memory.or(config.shadows.memory),
                sync_vars: !a.no_vars && config.shadows.vars_from_production.unwrap_or(true),
                ready_timeout: duration(&a.ready_timeout)?,
                pristine: a.pristine,
            };
            let start = Instant::now();
            let report = mr_shadow::shadow::up(&docker, &a.state.state, &opts, &mut progress(start))
                .context("could not create the shadows (run `mreplay shadow down` to clean up)")?;
            for n in &report.notes {
                eprintln!("note: {n}");
            }
            println!(
                "{} shadows up in {:.1} s (restore {:.1} s, clones {:.1} s; {} tables analyzed)",
                report.set.shadows.len(),
                report.total_secs,
                report.restore_secs,
                report.clone_secs,
                report.tables_analyzed
            );
            print_set(&report.set, &docker, &a.state.state);
            Ok(())
        }
        ShadowCommand::Reset(a) => {
            let start = Instant::now();
            let set = mr_shadow::shadow::reset(
                &docker,
                &a.state.state,
                &a.names,
                duration(&a.ready_timeout)?,
                &mut progress(start),
            )?;
            println!("Reset in {:.1} s", start.elapsed().as_secs_f64());
            print_set(&set, &docker, &a.state.state);
            Ok(())
        }
        ShadowCommand::Down(a) => {
            let names = if a.all { Vec::new() } else { a.names };
            let report = mr_shadow::shadow::down(&docker, &a.state.state, &names)?;
            if report.removed.is_empty() && report.failed.is_empty() {
                println!("No shadows to remove.");
            }
            if !report.removed.is_empty() {
                println!("Removed {}", report.removed.join(", "));
            }
            if !report.failed.is_empty() {
                for (name, err) in &report.failed {
                    eprintln!("could not remove shadow {name}: {err}");
                }
                bail!("{} shadows were not removed; run `mreplay shadow down` again", report.failed.len());
            }
            Ok(())
        }
        ShadowCommand::List(a) => {
            match ShadowSet::load(&a.state)? {
                Some(set) => print_set(&set, &docker, &a.state),
                None => println!("No shadows (state directory {}).", a.state.display()),
            }
            Ok(())
        }
    }
}

fn print_set(set: &ShadowSet, docker: &Docker, state: &Path) {
    println!("  image {} · databases {} · user {}", set.image, set.databases.join(", "), set.user);
    for (s, running) in mr_shadow::shadow::status(docker, set) {
        println!(
            "  {:<8} 127.0.0.1:{:<6} {:<8} {}",
            s.name,
            s.port,
            if running { "running" } else { "stopped" },
            s.container
        );
    }
    println!(
        "  connect with user {} on 127.0.0.1 and the port above; the password is in {}",
        set.user,
        state.join(mr_shadow::shadow::STATE_FILE).display()
    );
}

/// The migration step and its timeout, from the arguments or the config.
pub(crate) fn migration_step(a: &StepArgs, config: &Config, base: &Path) -> Result<(Step, Option<Duration>)> {
    let resolve = |p: &str| -> PathBuf {
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { base.join(p) }
    };
    let workdir = a.workdir.clone().or_else(|| config.migration.workdir.as_deref().map(resolve));
    let step = if let Some(command) = a.command.clone() {
        Step::Command { command, workdir, env: config.migration.env.clone() }
    } else if !a.sql_files.is_empty() {
        Step::SqlFiles(a.sql_files.clone())
    } else if let Some(command) = config.migration.command.clone() {
        Step::Command { command, workdir, env: config.migration.env.clone() }
    } else if !config.migration.sql_files.is_empty() {
        Step::SqlFiles(config.migration.sql_files.iter().map(|f| resolve(f)).collect())
    } else {
        bail!("no migration: give --command or --sql-file, or a [migration] section in {}", a.config.display());
    };
    let timeout = a.timeout.as_deref().or(config.migration.timeout.as_deref()).map(duration).transpose()?;
    Ok((step, timeout))
}

pub fn migrate(a: MigrateArgs) -> Result<u8> {
    let docker = Docker::new();
    let Some(set) = ShadowSet::load(&a.state.state)? else {
        bail!("no shadows (state directory {}); run `mreplay shadow up` first", a.state.state.display());
    };
    let (config, base) = load_config(&a.step.config)?;
    let (step, timeout) = migration_step(&a.step, &config, &base)?;
    let names = if a.shadows.is_empty() { vec!["b".to_owned()] } else { a.shadows.clone() };
    let opts = MigrateOptions { step, timeout, out_dir: a.output.clone(), probe: !a.no_probe };

    let start = Instant::now();
    let mut outcomes = Vec::new();
    for name in &names {
        let shadow = set.get(name)?;
        outcomes.push(mr_shadow::migrate::run(&docker, &set, shadow, &opts, &mut progress(start))?);
    }

    if a.json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    } else {
        for o in &outcomes {
            let verdict = if o.success { "succeeded" } else { "FAILED" };
            println!("Shadow {}: migration {verdict} in {:.1} s", o.shadow, o.duration_s);
            if let Some(f) = &o.failure {
                println!("  failure     {}", f.lines().next().unwrap_or(f));
            }
            let counts: Vec<String> = o.counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
            println!("  statements  {} ({})", o.statements.len(), counts.join(", "));
            println!("  schema      {} changes", o.changes.len());
            for c in o.changes.iter().take(20) {
                println!("    {c}");
            }
            if o.changes.len() > 20 {
                println!("    … {} more in schema-diff.txt", o.changes.len() - 20);
            }
            let mut slow: Vec<_> = o.ddl().collect();
            slow.sort_by(|x, y| y.approx_s.total_cmp(&x.approx_s));
            for s in slow.iter().take(5) {
                println!("  ddl {:>7.2} s  {}", s.approx_s, one_line(&s.sql, 90));
            }
            print_probes(o);
            println!("  details     {}", o.out_dir.display());
        }
    }
    // Exit 1: the migration failed on a full-size copy, which blocks it like a divergence would.
    Ok(if outcomes.iter().all(|o| o.success) { 0 } else { 1 })
}
