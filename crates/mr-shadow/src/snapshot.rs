//! `mreplay snapshot`: a consistent logical dump of production, its replication position, and the server variables
//! the shadows must copy.
//!
//! ```text
//! snap/
//!   snapshot.json   manifest: version, image, databases, position, server variables, times
//!   dump.sql.zst    mysqldump --single-transaction output, zstd-compressed
//! ```

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};

use crate::client::{Client, Endpoint, clean_stderr};
use crate::docker::Docker;
use crate::dsn::Dsn;
use crate::version::{Flavor, ServerVersion};
use crate::{Result, ShadowError, quote_str};

pub const MANIFEST: &str = "snapshot.json";
pub const DUMP: &str = "dump.sql.zst";
pub const FORMAT: u32 = 1;

/// Image used to read the server version when no image is given; the dump itself uses the matching image.
pub const BOOTSTRAP_IMAGE: &str = "mysql:8.0";

/// Variables recorded from production. Those in [`crate::shadow::mysqld_flags`] are applied to the shadows.
pub const RECORDED_VARS: &[&str] = &[
    "version",
    "version_comment",
    "sql_mode",
    "lower_case_table_names",
    "character_set_server",
    "collation_server",
    "time_zone",
    "system_time_zone",
    "explicit_defaults_for_timestamp",
    "optimizer_switch",
    "transaction_isolation",
    "tx_isolation",
    "innodb_strict_mode",
    "innodb_page_size",
    "innodb_buffer_pool_size",
    "max_allowed_packet",
    "group_concat_max_len",
    "div_precision_increment",
    "default_storage_engine",
    "log_bin_trust_function_creators",
    "sql_require_primary_key",
    "gtid_mode",
    "log_bin",
];

/// Where the dump stands in production's history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// MySQL `gtid_executed` (from `GTID_PURGED` in the dump) or MariaDB `gtid_slave_pos`.
    pub gtid_executed: Option<String>,
    pub binlog_file: Option<String>,
    pub binlog_pos: Option<u64>,
}

impl Position {
    pub fn is_empty(&self) -> bool {
        self.gtid_executed.is_none() && self.binlog_file.is_none()
    }

    /// One string for the traffic file's `SnapshotRef.position`: the GTID set, else `file:pos`.
    pub fn as_ref_string(&self) -> Option<String> {
        self.gtid_executed.clone().or_else(|| match (&self.binlog_file, self.binlog_pos) {
            (Some(f), Some(p)) => Some(format!("{f}:{p}")),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub flavor: Flavor,
    pub server_version: String,
    /// The image the shadows should run: the production version unless overridden.
    pub image: String,
    pub databases: Vec<String>,
    /// Production as `mysql://user@host:port`, without the password.
    pub source: String,
    /// UTC, RFC 3339: just before the dump's transaction began, and when the dump finished.
    pub started_at: String,
    pub finished_at: String,
    pub position: Position,
    pub server_vars: BTreeMap<String, String>,
    pub dump_file: String,
    /// Size of the compressed dump, and of the SQL it holds.
    pub dump_bytes: u64,
    pub sql_bytes: u64,
}

impl Manifest {
    pub fn load(dir: &Path) -> Result<Manifest> {
        let path = dir.join(MANIFEST);
        let f = File::open(&path).map_err(|e| {
            ShadowError::Invalid(format!("cannot open {}: {e} (is this a snapshot directory?)", path.display()))
        })?;
        let m: Manifest = serde_json::from_reader(BufReader::new(f))?;
        if m.format > FORMAT {
            return Err(ShadowError::Invalid(format!("snapshot format {} is newer than this tool supports", m.format)));
        }
        Ok(m)
    }

    pub fn dump_path(&self, dir: &Path) -> PathBuf {
        dir.join(&self.dump_file)
    }

    pub fn version(&self) -> Option<ServerVersion> {
        ServerVersion::parse(&self.server_version)
    }
}

#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    pub dsn: Dsn,
    /// Databases to dump; empty: the DSN's database.
    pub databases: Vec<String>,
    pub out_dir: PathBuf,
    /// Image for the client tools and the shadows (default: the one matching the server version).
    pub image: Option<String>,
    /// Record the replication position (needs RELOAD and REPLICATION CLIENT, or the MariaDB equivalents).
    pub position: bool,
    /// zstd level.
    pub level: i32,
}

/// Take a snapshot. `log` receives progress lines.
pub fn take(docker: &Docker, opts: &SnapshotOptions, log: &mut dyn FnMut(String)) -> Result<Manifest> {
    let mut databases = opts.databases.clone();
    if databases.is_empty() {
        databases.extend(opts.dsn.database.clone());
    }
    if databases.is_empty() {
        return Err(ShadowError::Invalid(
            "name the databases to dump (a database in the DSN, or --database); system schemas are never dumped".into(),
        ));
    }
    if let Some(sys) =
        databases.iter().find(|d| matches!(d.as_str(), "mysql" | "sys" | "information_schema" | "performance_schema"))
    {
        return Err(ShadowError::Invalid(format!("refusing to dump the system schema `{sys}`")));
    }
    if opts.out_dir.join(MANIFEST).exists() {
        return Err(ShadowError::Invalid(format!("{} already holds a snapshot", opts.out_dir.display())));
    }
    std::fs::create_dir_all(&opts.out_dir)?;
    let password = opts.dsn.password.clone().or_else(|| std::env::var("MYSQL_PWD").ok()).unwrap_or_default();

    // 1. Server version and variables.
    let bootstrap = opts.image.clone().unwrap_or_else(|| BOOTSTRAP_IMAGE.to_owned());
    let boot_version = crate::version::version_from_image(&bootstrap);
    let remote = |image: &str| Endpoint::Remote {
        image: image.to_owned(),
        host: opts.dsn.container_host().to_owned(),
        port: opts.dsn.port,
    };
    let probe = Client {
        docker,
        endpoint: remote(&bootstrap),
        program: boot_version.as_ref().map_or("mysql", |v| v.client()).to_owned(),
        user: opts.dsn.user.clone(),
        password: password.clone(),
        database: None,
    };
    log(format!("reading server variables from {}", opts.dsn));
    let list: Vec<String> = RECORDED_VARS.iter().map(|v| quote_str(v)).collect();
    let rows = probe.query(&format!("SHOW GLOBAL VARIABLES WHERE Variable_name IN ({})", list.join(", ")))?;
    let server_vars: BTreeMap<String, String> = rows
        .iter()
        .filter_map(|r| {
            Some((r.first().cloned().flatten()?.to_ascii_lowercase(), r.get(1).cloned().flatten().unwrap_or_default()))
        })
        .collect();
    let raw_version = server_vars.get("version").cloned().unwrap_or_default();
    let mut version = ServerVersion::parse(&raw_version)
        .ok_or_else(|| ShadowError::Invalid(format!("cannot read the server version ({raw_version:?})")))?;
    if server_vars.get("version_comment").is_some_and(|c| c.to_ascii_lowercase().contains("mariadb")) {
        version.flavor = Flavor::MariaDb;
    }
    let image = opts.image.clone().unwrap_or_else(|| version.image());
    log(format!("server {} {raw_version}; shadows will use {image}", flavor_name(version.flavor)));

    // 2. The dump.
    let tools = crate::version::version_from_image(&image).unwrap_or_else(|| version.clone());
    let dumper = Client { endpoint: remote(&image), program: tools.client().to_owned(), ..probe };
    let mut args: Vec<String> = vec![
        "--single-transaction".into(),
        "--routines".into(),
        "--triggers".into(),
        "--events".into(),
        "--hex-blob".into(),
        "--no-tablespaces".into(),
        "--default-character-set=utf8mb4".into(),
    ];
    if opts.position {
        args.extend(version.position_flags());
    } else if version.flavor == Flavor::MySql {
        args.push("--set-gtid-purged=OFF".into());
    }
    args.push("--databases".into());
    args.extend(databases.iter().cloned());

    let started_at = chrono::Utc::now();
    log(format!("dumping {} with {}", databases.join(", "), tools.dump()));
    let mut child = dumper.spawn(tools.dump(), &args, Stdio::null(), Stdio::piped())?;
    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr_reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = BufReader::new(stderr).read_to_end(&mut s);
        s
    });
    let stdout = child.stdout.take().expect("stdout is piped");
    let dump_path = opts.out_dir.join(DUMP);
    let copied = write_dump(stdout, &dump_path, opts.level);
    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        let _ = std::fs::remove_file(&dump_path);
        let mut message = clean_stderr(&stderr);
        if opts.position
            && (message.contains("RELOAD") || message.contains("REPLICATION") || message.contains("Access denied"))
        {
            message.push_str(
                "\n(recording the position needs RELOAD and REPLICATION CLIENT; or pass --no-position to cut by time)",
            );
        }
        return Err(ShadowError::Client { program: tools.dump().into(), message });
    }
    let (header, sql_bytes, tail) = match copied {
        Ok(x) => x,
        Err(e) => {
            let _ = std::fs::remove_file(&dump_path);
            return Err(e);
        }
    };
    if !String::from_utf8_lossy(&tail).contains("Dump completed") {
        let _ = std::fs::remove_file(&dump_path);
        return Err(ShadowError::Invalid("the dump ended early (no \"Dump completed\" line)".into()));
    }
    let position = parse_position(&header);
    if opts.position && position.is_empty() {
        log("note: production has no binary log or GTIDs; replay will cut by time".into());
    }

    let manifest = Manifest {
        format: FORMAT,
        flavor: version.flavor,
        server_version: raw_version,
        image,
        databases,
        source: Dsn { password: None, database: None, ..opts.dsn.clone() }.to_string(),
        started_at: started_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        finished_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        position,
        server_vars,
        dump_file: DUMP.into(),
        dump_bytes: std::fs::metadata(&dump_path)?.len(),
        sql_bytes,
    };
    let tmp = opts.out_dir.join(format!("{MANIFEST}.partial"));
    serde_json::to_writer_pretty(BufWriter::new(File::create(&tmp)?), &manifest)?;
    std::fs::rename(&tmp, opts.out_dir.join(MANIFEST))?;
    Ok(manifest)
}

fn flavor_name(f: Flavor) -> &'static str {
    match f {
        Flavor::MySql => "MySQL",
        Flavor::MariaDb => "MariaDB",
    }
}

/// Compress the dump to `path`. Returns the header lines (up to the first database), the SQL size, and the last bytes.
fn write_dump(stdout: impl Read, path: &Path, level: i32) -> Result<(Vec<String>, u64, Vec<u8>)> {
    let mut input = BufReader::with_capacity(1 << 20, stdout);
    let mut enc = zstd::stream::Encoder::new(BufWriter::with_capacity(1 << 20, File::create(path)?), level)?;
    let mut header = Vec::new();
    let mut total = 0u64;
    let mut line = Vec::new();
    // Header: everything before the first database. Bounded so a dump of a server with odd output still streams.
    while header.len() < 2000 {
        line.clear();
        let n = input.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        enc.write_all(&line)?;
        total += n as u64;
        let text = String::from_utf8_lossy(&line).trim_end().to_owned();
        let done = text.starts_with("-- Current Database") || text.starts_with("CREATE DATABASE");
        header.push(text);
        if done {
            break;
        }
    }
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        enc.write_all(&buf[..n])?;
        total += n as u64;
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 4096 {
            tail.drain(..tail.len() - 4096);
        }
    }
    if tail.is_empty() {
        tail = header.join("\n").into_bytes();
    }
    enc.finish()?.flush()?;
    Ok((header, total, tail))
}

/// Read the position comments mysqldump writes near the top of a dump.
///
/// ```text
/// SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ '3e11fa47-71ca-11e1-9e33-c80aa9429562:1-5';            MySQL
/// -- CHANGE REPLICATION SOURCE TO SOURCE_LOG_FILE='binlog.000002', SOURCE_LOG_POS=157;          MySQL 8.0.26+
/// -- CHANGE MASTER TO MASTER_LOG_FILE='mysql-bin.000003', MASTER_LOG_POS=154;                   older, MariaDB
/// -- SET GLOBAL gtid_slave_pos='0-1-5';                                                          MariaDB --gtid
/// ```
pub fn parse_position(header: &[String]) -> Position {
    let mut p = Position::default();
    let mut i = 0;
    while i < header.len() {
        let line = header[i].trim();
        if line.starts_with("SET @@GLOBAL.GTID_PURGED") {
            let mut stmt = line.to_owned();
            while !stmt.contains("';") && i + 1 < header.len() {
                i += 1;
                stmt.push_str(header[i].trim());
            }
            let value = stmt.rsplit_once("*/").map_or_else(|| stmt.split_once('=').map_or("", |x| x.1), |x| x.1);
            let value: String =
                value.trim().trim_end_matches(';').trim_matches('\'').chars().filter(|c| !c.is_whitespace()).collect();
            if !value.is_empty() {
                p.gtid_executed = Some(value);
            }
        } else if let Some(rest) = line.strip_prefix("-- SET GLOBAL gtid_slave_pos=") {
            let value = rest.trim_end_matches(';').trim_matches('\'');
            if !value.is_empty() {
                p.gtid_executed = Some(value.to_owned());
            }
        } else if line.starts_with("-- CHANGE REPLICATION SOURCE TO") || line.starts_with("-- CHANGE MASTER TO") {
            for part in line.split([',', ' ']) {
                let part = part.trim().trim_end_matches(';');
                if let Some(f) = part.strip_prefix("SOURCE_LOG_FILE=").or_else(|| part.strip_prefix("MASTER_LOG_FILE="))
                {
                    p.binlog_file = Some(f.trim_matches('\'').to_owned());
                }
                if let Some(n) = part.strip_prefix("SOURCE_LOG_POS=").or_else(|| part.strip_prefix("MASTER_LOG_POS=")) {
                    p.binlog_pos = n.parse().ok();
                }
            }
        }
        i += 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(str::to_owned).collect()
    }

    #[test]
    fn mysql8_position() {
        let p = parse_position(&lines(
            "-- MySQL dump 10.13\nSET @@SESSION.SQL_LOG_BIN= 0;\n\n-- GTID state at the beginning of the backup \n\n\
SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ '3e11fa47-71ca-11e1-9e33-c80aa9429562:1-5,\n\
4f22bb58-71ca-11e1-9e33-c80aa9429562:1-12';\n\n\
--\n-- Position to start replication or point-in-time recovery from\n--\n\n\
-- CHANGE REPLICATION SOURCE TO SOURCE_LOG_FILE='binlog.000002', SOURCE_LOG_POS=157;\n",
        ));
        assert_eq!(
            p.gtid_executed.as_deref(),
            Some("3e11fa47-71ca-11e1-9e33-c80aa9429562:1-5,4f22bb58-71ca-11e1-9e33-c80aa9429562:1-12")
        );
        assert_eq!(p.binlog_file.as_deref(), Some("binlog.000002"));
        assert_eq!(p.binlog_pos, Some(157));
        assert!(p.as_ref_string().unwrap().starts_with("3e11fa47"));
    }

    #[test]
    fn older_and_mariadb_positions() {
        let p = parse_position(&lines("-- CHANGE MASTER TO MASTER_LOG_FILE='mysql-bin.000003', MASTER_LOG_POS=154;"));
        assert_eq!(p.as_ref_string().as_deref(), Some("mysql-bin.000003:154"));
        let m = parse_position(&lines(
            "-- CHANGE MASTER TO MASTER_LOG_FILE='mysqld-bin.000002', MASTER_LOG_POS=344;\n-- SET GLOBAL gtid_slave_pos='0-1-5';",
        ));
        assert_eq!(m.gtid_executed.as_deref(), Some("0-1-5"));
        assert_eq!(m.binlog_pos, Some(344));
        assert!(parse_position(&lines("-- MySQL dump")).is_empty());
    }

    #[test]
    fn dump_writer_keeps_header_and_tail() {
        let dir = std::env::temp_dir().join(format!("mr-shadow-dump-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.sql.zst");
        let body = "-- MySQL dump\n-- CHANGE MASTER TO MASTER_LOG_FILE='b.1', MASTER_LOG_POS=4;\n-- Current Database: `shop`\n\
CREATE TABLE t (id int);\nINSERT INTO t VALUES (1);\n-- Dump completed on 2027-01-10\n";
        let (header, total, tail) = write_dump(body.as_bytes(), &path, 3).unwrap();
        assert_eq!(header.len(), 3);
        assert_eq!(total, body.len() as u64);
        assert!(String::from_utf8_lossy(&tail).contains("Dump completed"));
        let back = zstd::decode_all(File::open(&path).unwrap()).unwrap();
        assert_eq!(back, body.as_bytes());
        std::fs::remove_dir_all(&dir).ok();
    }
}
