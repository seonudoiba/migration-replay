//! `mreplay migrate`: run the migration against a shadow and record what it did.
//!
//! While the migration runs, the shadow's general log goes to `mysql.general_log`; afterwards the statements run by
//! the application account are read back. Only that account is used by the migration, so the tool's own queries (as
//! root) are not mixed in. The schema is read before and after and diffed.
//!
//! Durations are approximate: the general log records when each statement started, so a statement's time is the gap
//! to the next statement on the same connection (or to the end of the migration).

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sql_rewrite::{Dialect, StatementKind, statement_kind};

use crate::docker::Docker;
use crate::probe::{self, Probe};
use crate::schema::{Schema, SchemaChange, diff};
use crate::shadow::{Shadow, ShadowSet};
use crate::tsv::text;
use crate::{Result, ShadowError, quote_str};

#[derive(Debug, Clone)]
pub enum Step {
    /// A shell command (`sh -c`, or `cmd /C` on Windows), with `{{shadow.*}}` templates in it and in `env`.
    Command { command: String, workdir: Option<PathBuf>, env: BTreeMap<String, String> },
    /// SQL files run in order with the `mysql` client, in the first snapshot database.
    SqlFiles(Vec<PathBuf>),
}

#[derive(Debug, Clone)]
pub struct MigrateOptions {
    pub step: Step,
    pub timeout: Option<Duration>,
    /// Results go to `<out_dir>/<shadow>/`.
    pub out_dir: PathBuf,
    /// Run the algorithm probe on the DDL afterwards ([`crate::probe`]).
    pub probe: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoggedStatement {
    /// Seconds since the migration started.
    pub at_s: f64,
    pub connection: u64,
    pub kind: String,
    /// Approximate, see the module documentation.
    pub approx_s: f64,
    pub sql: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub shadow: String,
    pub success: bool,
    /// Server time (Unix seconds) when the general log started; statements' `at_s` count from it.
    #[serde(default)]
    pub started_unix: f64,
    /// Why it failed: exit status, timeout, or the client's error.
    pub failure: Option<String>,
    pub duration_s: f64,
    pub statements: Vec<LoggedStatement>,
    pub counts: BTreeMap<String, usize>,
    pub changes: Vec<SchemaChange>,
    pub out_dir: PathBuf,
    /// The algorithm and lock each DDL statement needs (MySQL), see [`crate::probe`].
    #[serde(default)]
    pub probes: Vec<Probe>,
}

impl Outcome {
    pub fn ddl(&self) -> impl Iterator<Item = &LoggedStatement> {
        self.statements.iter().filter(|s| s.kind == "ddl")
    }
}

/// Values for `{{shadow.*}}` templates.
pub fn template_vars(set: &ShadowSet, shadow: &Shadow) -> BTreeMap<&'static str, String> {
    let db = set.databases.first().cloned().unwrap_or_default();
    BTreeMap::from([
        ("shadow.name", shadow.name.clone()),
        ("shadow.host", "127.0.0.1".to_owned()),
        ("shadow.port", shadow.port.to_string()),
        ("shadow.db", db.clone()),
        ("shadow.user", set.user.clone()),
        ("shadow.password", set.password.clone()),
        ("shadow.url", format!("mysql://{}:{}@127.0.0.1:{}/{db}", set.user, set.password, shadow.port)),
    ])
}

/// Replace `{{name}}` (spaces allowed inside the braces). Unknown names are an error, so a typo does not silently point
/// a migration at the wrong database.
pub fn render(template: &str, vars: &BTreeMap<&str, String>) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find("}}").ok_or_else(|| ShadowError::Invalid(format!("unclosed {{{{ in {template:?}")))?;
        let name = after[..end].trim();
        let value = vars.get(name).ok_or_else(|| {
            let known: Vec<&str> = vars.keys().copied().collect();
            ShadowError::Invalid(format!("unknown template variable {{{{{name}}}}} (known: {})", known.join(", ")))
        })?;
        out.push_str(value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

pub fn run(
    docker: &Docker,
    set: &ShadowSet,
    shadow: &Shadow,
    opts: &MigrateOptions,
    log: &mut dyn FnMut(String),
) -> Result<Outcome> {
    let out_dir = opts.out_dir.join(&shadow.name);
    std::fs::create_dir_all(&out_dir)?;
    let root = set.root(docker, shadow);
    let vars = template_vars(set, shadow);
    // Each client session is a `docker exec`, so the work before and after the step is batched into one each.
    let schema_queries = Schema::queries(&set.databases);

    log(format!("reading the schema of shadow {}", shadow.name));
    let before = Schema::from_sections(&root.query_sections(&schema_queries)?);
    // Table definitions for the probe, then the general log on, in one session.
    let base_tables: Vec<&str> =
        before.tables.iter().filter(|(_, t)| t.kind == "BASE TABLE").map(|(k, _)| k.as_str()).collect();
    let mut queries =
        if opts.probe { probe::before_queries(base_tables.iter().copied(), &set.databases) } else { Vec::new() };
    let m = queries.len();
    queries.push(
        "SET GLOBAL general_log = 'OFF'; TRUNCATE TABLE mysql.general_log; SET GLOBAL log_output = 'TABLE'; \
         SET GLOBAL general_log = 'ON'; SELECT UNIX_TIMESTAMP(NOW(6))"
            .to_owned(),
    );
    log(format!("turning on the general log of shadow {}", shadow.name));
    let sections = root.query_sections(&queries)?;
    let tables_before =
        if opts.probe { probe::tables_before(base_tables.iter().copied(), &sections[..m]) } else { Default::default() };
    let server_start: f64 = sections[m].first().and_then(|r| text(r, 0).parse().ok()).unwrap_or(0.0);
    let started = Instant::now();
    let stdout_path = out_dir.join("stdout.log");
    let stderr_path = out_dir.join("stderr.log");
    let failure = match &opts.step {
        Step::Command { command, workdir, env } => {
            let rendered = render(command, &vars)?;
            log(format!("running the migration command on shadow {}", shadow.name));
            let mut cmd = shell(&rendered);
            if let Some(w) = workdir {
                cmd.current_dir(w);
            }
            for (k, v) in &vars {
                cmd.env(format!("MREPLAY_{}", k.replace('.', "_").to_ascii_uppercase()), v);
            }
            for (k, v) in env {
                cmd.env(k, render(v, &vars)?);
            }
            cmd.stdin(Stdio::null()).stdout(File::create(&stdout_path)?).stderr(File::create(&stderr_path)?);
            let child =
                cmd.spawn().map_err(|e| ShadowError::Invalid(format!("cannot start the migration command: {e}")))?;
            wait(child, opts.timeout, started)?
        }
        Step::SqlFiles(files) => {
            let app = set.app(docker, shadow);
            let mut failure = None;
            let mut out = File::create(&stdout_path)?;
            let mut err = File::create(&stderr_path)?;
            for f in files {
                log(format!("running {} on shadow {}", f.display(), shadow.name));
                let input =
                    File::open(f).map_err(|e| ShadowError::Invalid(format!("cannot open {}: {e}", f.display())))?;
                let mut extra = vec!["--default-character-set=utf8mb4".to_owned(), "--table".to_owned()];
                extra.extend(app.database.clone());
                let child = app.spawn(&app.program, &extra, Stdio::from(input), Stdio::piped())?;
                let output = child.wait_with_output()?;
                out.write_all(&output.stdout)?;
                err.write_all(&output.stderr)?;
                if !output.status.success() {
                    let msg = crate::client::clean_stderr(&output.stderr);
                    failure = Some(format!("{}: {msg}", f.display()));
                    break;
                }
                if let Some(t) = opts.timeout
                    && started.elapsed() > t
                {
                    failure = Some(format!("timed out after {} s", t.as_secs()));
                    break;
                }
            }
            failure
        }
    };
    let duration_s = started.elapsed().as_secs_f64();
    // A command's own error message is more useful than its exit code.
    let failure = failure.map(|f| match last_line(&stderr_path) {
        Some(line) if matches!(opts.step, Step::Command { .. }) => format!("{f}: {line}"),
        _ => f,
    });

    log(format!("reading what the migration ran, and the schema of shadow {} after it", shadow.name));
    let mut queries = vec![
        "SET GLOBAL general_log = 'OFF'; SELECT UNIX_TIMESTAMP(NOW(6))".to_owned(),
        format!(
            "SELECT UNIX_TIMESTAMP(event_time), thread_id, command_type, CONVERT(argument USING utf8mb4) \
             FROM mysql.general_log WHERE user_host LIKE {} AND command_type IN ('Query', 'Execute', 'Quit')",
            quote_str(&format!("{}[%", set.user))
        ),
        "TRUNCATE TABLE mysql.general_log; SET GLOBAL log_output = 'FILE'; SELECT 1".to_owned(),
    ];
    queries.extend(schema_queries);
    let sections = root.query_sections(&queries)?;
    let server_end: f64 =
        sections[0].first().and_then(|r| text(r, 0).parse().ok()).unwrap_or(server_start + duration_s);
    let statements = to_statements(&sections[1], server_start, server_end);
    let after = Schema::from_sections(&sections[3..]);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in &statements {
        *counts.entry(s.kind.clone()).or_default() += 1;
    }

    let changes = diff(&before, &after);
    let probes = if opts.probe && statements.iter().any(|s| s.kind == "ddl") {
        log(format!("probing the DDL algorithms on shadow {}", shadow.name));
        let db = set.databases.first().cloned().unwrap_or_default();
        probe::run(&root, &statements, &tables_before, &db, log)?
    } else {
        Vec::new()
    };

    let outcome = Outcome {
        shadow: shadow.name.clone(),
        success: failure.is_none(),
        started_unix: server_start,
        failure,
        duration_s,
        statements,
        counts,
        changes,
        out_dir: out_dir.clone(),
        probes,
    };
    write_json(&out_dir.join("schema-before.json"), &before)?;
    write_json(&out_dir.join("schema-after.json"), &after)?;
    write_json(&out_dir.join("migration.json"), &outcome)?;
    let mut d = BufWriter::new(File::create(out_dir.join("schema-diff.txt"))?);
    for c in &outcome.changes {
        writeln!(d, "{c}")?;
    }
    d.flush()?;
    Ok(outcome)
}

/// SQL on one line, shortened to `max` characters.
pub(crate) fn one_line(sql: &str, max: usize) -> String {
    let s = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max { s.chars().take(max - 1).collect::<String>() + "…" } else { s }
}

/// The last non-empty line of a log file.
fn last_line(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    serde_json::to_writer_pretty(&mut w, value)?;
    w.flush()?;
    Ok(())
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new("cmd");
    c.arg("/C").raw_arg(command);
    c
}

#[cfg(not(windows))]
fn shell(command: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(command);
    c
}

/// Wait for the command, killing it at the timeout. Returns the failure, if any.
fn wait(mut child: Child, timeout: Option<Duration>, started: Instant) -> Result<Option<String>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(match (status.success(), status.code()) {
                (true, _) => None,
                (false, Some(code)) => Some(format!("the migration command exited with code {code}")),
                (false, None) => Some("the migration command was killed by a signal".to_owned()),
            });
        }
        if let Some(t) = timeout
            && started.elapsed() > t
        {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Some(format!("timed out after {} s; the command was killed", t.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn kind_name(k: StatementKind) -> &'static str {
    match k {
        StatementKind::Read => "read",
        StatementKind::Write => "write",
        StatementKind::Ddl => "ddl",
        StatementKind::Transaction => "transaction",
        StatementKind::Session => "session",
        StatementKind::Other => "other",
    }
}

/// General-log rows (time, connection, command, text), in log order, to statements with approximate durations.
/// `Quit` rows end their connection's last statement; connections without one run to `end`.
fn to_statements(rows: &[Vec<Option<String>>], start: f64, end: f64) -> Vec<LoggedStatement> {
    let events: Vec<(f64, u64, bool, String)> = rows
        .iter()
        .map(|r| {
            let t: f64 = text(r, 0).parse().unwrap_or(start);
            ((t - start).max(0.0), text(r, 1).parse().unwrap_or(0), text(r, 2) == "Quit", text(r, 3))
        })
        .collect();
    let total = (end - start).max(0.0);
    let mut next_on_conn: HashMap<u64, f64> = HashMap::new();
    let mut out: Vec<LoggedStatement> = Vec::with_capacity(events.len());
    for (at_s, connection, quit, sql) in events.into_iter().rev() {
        let next = next_on_conn.get(&connection).copied().unwrap_or(total);
        next_on_conn.insert(connection, at_s);
        if quit {
            continue;
        }
        out.push(LoggedStatement {
            at_s,
            connection,
            kind: kind_name(statement_kind(&sql, Dialect::MySql)).to_owned(),
            approx_s: (next - at_s).max(0.0),
            sql,
        });
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates() {
        let vars = BTreeMap::from([("shadow.host", "127.0.0.1".to_owned()), ("shadow.port", "55001".to_owned())]);
        assert_eq!(render("{{shadow.host}}:{{ shadow.port }}", &vars).unwrap(), "127.0.0.1:55001");
        assert_eq!(render("no templates", &vars).unwrap(), "no templates");
        assert!(render("{{shadow.hots}}", &vars).unwrap_err().to_string().contains("shadow.hots"));
        assert!(render("{{shadow.host", &vars).is_err());
    }

    #[test]
    fn statement_durations_follow_the_connection() {
        let row =
            |t: &str, c: &str, sql: &str| vec![Some(t.into()), Some(c.into()), Some("Query".into()), Some(sql.into())];
        let rows = vec![
            row("100.0", "7", "SET NAMES utf8mb4"),
            row("100.5", "7", "ALTER TABLE orders ADD INDEX idx_status (status)"),
            row("100.6", "8", "SELECT 1"),
            row("102.5", "7", "INSERT INTO migrations VALUES (1)"),
            vec![Some("102.75".into()), Some("7".into()), Some("Quit".into()), Some(String::new())],
        ];
        let s = to_statements(&rows, 100.0, 103.0);
        assert_eq!(s.iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(), ["session", "ddl", "read", "write"]);
        assert!((s[1].approx_s - 2.0).abs() < 1e-9, "ALTER lasted until the next statement on connection 7");
        assert!((s[2].approx_s - 2.4).abs() < 1e-9, "last statement on connection 8 runs to the end");
        assert_eq!(s.len(), 4, "Quit is a boundary, not a statement");
        assert!((s[3].approx_s - 0.25).abs() < 1e-9, "the last statement on connection 7 ends at its Quit");
    }
}
