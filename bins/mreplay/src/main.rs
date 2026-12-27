//! `mreplay`: the Migration Replay command-line tool.
//!
//! This version covers milestones M0–M4: importing MySQL and MariaDB logs into a traffic file, inspecting and
//! exporting traffic files, snapshots, Docker shadows, the migration step with its ALTER algorithm probe, replay with
//! comparison, latency and plan analysis, the lock analysis under traffic, expected changes and reports.

mod all;
mod db;
mod locks;
mod report;
mod run;

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use mr_capture::general_log::GeneralLogReader;
use mr_capture::slow_log::{SlowLogOptions, SlowTime, read_slow_log};
use mr_capture::{ImportOptions, ImportReport, Importer, SourceInfo, TimeOptions};
use mr_traffic::{CaptureSource, Engine, StatsBuilder, TrafficReader, TrafficStats};

// The tool allocates for every statement it reads; the system allocator is far slower on some platforms.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "mreplay", version, about = "Replay production traffic against a migrated database copy")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Convert a server log into a traffic file (.mrt).
    Import(ImportArgs),
    /// Print statistics about a traffic file.
    Inspect(InspectArgs),
    /// Convert a traffic file to JSON lines, one record per line.
    Export(ExportArgs),
    /// Dump a production database with its replication position and server variables.
    Snapshot(db::SnapshotArgs),
    /// Create, list or remove shadow databases restored from a snapshot.
    #[command(subcommand)]
    Shadow(db::ShadowCommand),
    /// Run the migration against shadows, recording its statements and the schema diff.
    Migrate(db::MigrateArgs),
    /// Replay a traffic file against shadows A and B, report every divergence and write the reports.
    Run(run::RunArgs),
    /// Rebuild a run's reports (HTML, JSON, JUnit, Markdown), e.g. after changing [[expect]] entries.
    Report(report::ReportArgs),
    /// Run the migration on a fresh shadow while the traffic plays against it, and report lock waits.
    Locks(locks::LocksArgs),
    /// The whole pipeline for CI: fresh shadows, migrate, replay, lock analysis, reports.
    All(all::AllArgs),
}

#[derive(Clone, Copy, ValueEnum)]
enum LogFormat {
    /// MySQL / MariaDB general query log.
    GeneralLog,
    /// MySQL / MariaDB slow query log (use long_query_time = 0 for full capture).
    SlowLog,
}

#[derive(Clone, Copy, ValueEnum)]
enum EngineArg {
    /// Detect from the log's banner (MariaDB if it says so, otherwise MySQL).
    Auto,
    Mysql,
    Mariadb,
}

#[derive(Clone, Copy, ValueEnum)]
enum SlowTimeArg {
    /// `# Time:` is when the statement finished (start = time − Query_time).
    End,
    /// `# Time:` is when the statement started.
    Start,
}

#[derive(clap::Args)]
struct ImportArgs {
    /// Log format.
    #[arg(long, value_enum)]
    from: LogFormat,
    /// Log file, or `-` for standard input.
    input: PathBuf,
    /// Traffic file to write.
    #[arg(short, long)]
    output: PathBuf,
    #[arg(long, value_enum, default_value = "auto")]
    engine: EngineArg,
    /// Server version for the header when the log has no banner (e.g. 8.0.40).
    #[arg(long)]
    server_version: Option<String>,
    /// Offset of the server's local time from UTC, for timestamps without a zone (e.g. +01:00).
    #[arg(long, default_value = "+00:00", allow_hyphen_values = true)]
    utc_offset: String,
    /// Slow log only: what its `# Time:` lines mean.
    #[arg(long, value_enum, default_value = "end")]
    slow_time: SlowTimeArg,
    /// Skip sessions of this user (repeatable): replication, monitoring.
    #[arg(long = "exclude-user")]
    exclude_users: Vec<String>,
    /// Keep only statements run in this default database (repeatable).
    #[arg(long = "include-db")]
    include_dbs: Vec<String>,
    /// Skip statements with this fingerprint: SQL text or 16-digit hex hash (repeatable).
    #[arg(long = "exclude-fingerprint")]
    exclude_fingerprints: Vec<String>,
    /// Stop after this many statements.
    #[arg(long)]
    max_statements: Option<u64>,
    /// Stop this long after the first event, e.g. 1h, 15m, 90s, 1h30m.
    #[arg(long)]
    duration: Option<String>,
    /// Share of sessions to keep whole, 0–1.
    #[arg(long, default_value_t = 1.0)]
    sample_sessions: f64,
    /// With --sample-sessions, still keep writes from sessions that were not sampled.
    #[arg(long)]
    all_writes: bool,
    /// Seed for session sampling.
    #[arg(long, default_value_t = 0)]
    seed: u64,
    /// Print the import report as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct InspectArgs {
    /// Traffic file.
    file: PathBuf,
    /// Number of top fingerprints to list.
    #[arg(long, default_value_t = 10)]
    top: usize,
    /// Print as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct ExportArgs {
    /// Traffic file.
    file: PathBuf,
    /// JSON lines (the only format for now; accepted for compatibility with the documented CLI).
    #[arg(long, default_value_t = true)]
    jsonl: bool,
    /// Output file (default: standard output).
    #[arg(short, long)]
    output: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli.command) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            // Exit code 2: tool or environment error, as in the report's exit-code table.
            ExitCode::from(2)
        }
    }
}

/// Run one command; its exit code.
fn dispatch(command: Command) -> anyhow::Result<u8> {
    match command {
        Command::Import(a) => import(a).map(|()| 0),
        Command::Inspect(a) => inspect(a).map(|()| 0),
        Command::Export(a) => export(a).map(|()| 0),
        Command::Snapshot(a) => db::snapshot(a).map(|()| 0),
        Command::Shadow(c) => db::shadow(c).map(|()| 0),
        Command::Migrate(a) => db::migrate(a),
        Command::Run(a) => run::run(a),
        Command::Report(a) => report::report(a),
        Command::Locks(a) => locks::locks(a),
        Command::All(a) => all::all(a),
    }
}

/// Parse and run a command line (without the program name), as `all` does for each step.
fn run_args<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> anyhow::Result<u8> {
    let argv = std::iter::once(std::ffi::OsStr::new("mreplay")).chain(args.iter().map(AsRef::as_ref));
    let cli = Cli::try_parse_from(argv).map_err(|e| anyhow::anyhow!("internal command line: {e}"))?;
    dispatch(cli.command)
}

fn open_input(path: &Path) -> Result<Box<dyn BufRead>> {
    if path.as_os_str() == "-" {
        Ok(Box::new(BufReader::with_capacity(1 << 20, io::stdin())))
    } else {
        let f = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Ok(Box::new(BufReader::with_capacity(1 << 20, f)))
    }
}

fn import(a: ImportArgs) -> Result<()> {
    if !(0.0..=1.0).contains(&a.sample_sessions) {
        bail!("--sample-sessions must be between 0 and 1");
    }
    let time = TimeOptions { local_offset_secs: parse_utc_offset(&a.utc_offset)? };
    let opts = ImportOptions {
        exclude_users: a.exclude_users.clone(),
        include_dbs: a.include_dbs.clone(),
        exclude_fingerprints: a.exclude_fingerprints.clone(),
        max_statements: a.max_statements,
        duration_ns: a.duration.as_deref().map(parse_duration_ns).transpose()?,
        sample_sessions: a.sample_sessions,
        all_writes: a.all_writes,
        seed: a.seed,
    };
    let input = open_input(&a.input)?;

    // Write to a temporary name, then rename: an interrupted import never leaves a file that looks complete.
    let tmp = a.output.with_extension("mrt.partial");
    let out = BufWriter::with_capacity(
        1 << 20,
        File::create(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?,
    );
    let dialect = sql_rewrite::Dialect::MySql;

    let engine_for = |version: &str| match a.engine {
        EngineArg::Mysql => Engine::MySql,
        EngineArg::Mariadb => Engine::MariaDb,
        EngineArg::Auto if version.contains("MariaDB") => Engine::MariaDb,
        EngineArg::Auto => Engine::MySql,
    };

    let result: Result<ImportReport> = (|| match a.from {
        LogFormat::GeneralLog => {
            let mut reader = GeneralLogReader::new(input, time);
            let info = |r: &GeneralLogReader<Box<dyn BufRead>>| {
                let version =
                    a.server_version.clone().or_else(|| r.server_version().map(str::to_owned)).unwrap_or_default();
                SourceInfo {
                    engine: engine_for(&version),
                    server_version: version,
                    source: CaptureSource::GeneralLog,
                    server_vars: Default::default(),
                }
            };
            let (report, out) = Importer::new(opts, dialect).run(&mut reader, info, out)?;
            out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            let st = reader.stats();
            if st.failed_connects > 0 || !st.skipped.is_empty() {
                let skipped: Vec<String> = st.skipped.iter().map(|(k, v)| format!("{k} ×{v}")).collect();
                eprintln!(
                    "note: {} log lines; skipped {} failed connects{}{}",
                    st.lines,
                    st.failed_connects,
                    if skipped.is_empty() { "" } else { "; protocol commands: " },
                    skipped.join(", ")
                );
            }
            Ok(report)
        }
        LogFormat::SlowLog => {
            let log = read_slow_log(
                input,
                SlowLogOptions {
                    time,
                    slow_time: match a.slow_time {
                        SlowTimeArg::End => SlowTime::End,
                        SlowTimeArg::Start => SlowTime::Start,
                    },
                },
            )?;
            let version = a.server_version.clone().or(log.server_version.clone()).unwrap_or_default();
            let info = SourceInfo {
                engine: engine_for(&version),
                server_version: version,
                source: CaptureSource::SlowLog,
                server_vars: Default::default(),
            };
            if log.stats.untimed > 0 {
                eprintln!("note: {} slow-log entries had no time and were skipped", log.stats.untimed);
            }
            let mut events = log.events.into_iter().map(Ok);
            let (report, out) = Importer::new(opts, dialect).run(&mut events, |_| info, out)?;
            out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            Ok(report)
        }
    })();

    let report = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    std::fs::rename(&tmp, &a.output).with_context(|| format!("cannot write {}", a.output.display()))?;

    if a.json {
        println!("{}", serde_json::to_string_pretty(&report_json(&report))?);
    } else {
        println!("Wrote {}", a.output.display());
        println!("  statements  {}", thousands(report.statements_written));
        println!("  sessions    {}", thousands(report.sessions_written));
        println!("  fingerprints {}", thousands(report.fingerprints));
        let filtered = [
            ("user", report.filtered_user),
            ("database", report.filtered_db),
            ("fingerprint", report.filtered_fingerprint),
            ("sampling", report.filtered_sampling),
        ];
        let parts: Vec<String> =
            filtered.iter().filter(|(_, n)| *n > 0).map(|(k, n)| format!("{} by {k}", thousands(*n))).collect();
        if !parts.is_empty() {
            println!("  filtered    {}", parts.join(", "));
        }
        if report.kept_writes_unsampled > 0 {
            println!("  kept writes from unsampled sessions: {}", thousands(report.kept_writes_unsampled));
        }
        if let Some(why) = &report.stopped_early {
            println!("  stopped early: {why}");
        }
    }
    Ok(())
}

fn report_json(r: &ImportReport) -> serde_json::Value {
    serde_json::json!({
        "events_read": r.events_read,
        "statements_written": r.statements_written,
        "sessions_written": r.sessions_written,
        "fingerprints": r.fingerprints,
        "filtered": {
            "user": r.filtered_user,
            "database": r.filtered_db,
            "fingerprint": r.filtered_fingerprint,
            "sampling": r.filtered_sampling,
        },
        "kept_writes_unsampled": r.kept_writes_unsampled,
        "stopped_early": r.stopped_early,
    })
}

pub(crate) fn open_traffic(path: &Path) -> Result<TrafficReader<BufReader<File>>> {
    let f = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    TrafficReader::open(BufReader::with_capacity(1 << 20, f)).with_context(|| format!("cannot read {}", path.display()))
}

fn inspect(a: InspectArgs) -> Result<()> {
    let mut reader = open_traffic(&a.file)?;
    let header = reader.header().clone();
    let file_len = reader.file_len();
    let mut b = StatsBuilder::new(header.engine.dialect());
    for rec in reader.records() {
        b.add(&rec?);
    }
    let stats: TrafficStats = b.finish();

    if a.json {
        let top: Vec<_> = stats.fingerprints.iter().take(a.top).collect();
        let v = serde_json::json!({
            "file": a.file.display().to_string(),
            "bytes": file_len,
            "format_version": header.version,
            "engine": header.engine.name(),
            "server_version": header.server_version,
            "source": header.source.name(),
            "started_at": format_time(header.started_at),
            "span_ns": stats.span_ns(),
            "sessions": stats.sessions,
            "sessions_without_connect": stats.sessions_without_connect,
            "statements": stats.statements,
            "writes": stats.writes,
            "write_share": stats.write_share(),
            "errors": stats.errors,
            "fingerprint_count": stats.fingerprints.len(),
            "users": stats.users,
            "databases": stats.databases,
            "top_fingerprints": top,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }

    let mut o = io::stdout().lock();
    writeln!(o, "File          {} (format v{}, {})", a.file.display(), header.version, bytes(file_len))?;
    let version =
        if header.server_version.is_empty() { "version unknown".to_owned() } else { header.server_version.clone() };
    writeln!(o, "Engine        {} {} · source {}", header.engine.name(), version, header.source.name())?;
    let start_ns = header.started_at + stats.first_t.unwrap_or(0) as i64;
    let end_ns = header.started_at + stats.last_t.unwrap_or(0) as i64;
    writeln!(o, "Captured      {} → {} ({})", format_time(start_ns), format_time(end_ns), span(stats.span_ns()))?;
    let no_connect = if stats.sessions_without_connect > 0 {
        format!(" ({} began before the capture)", thousands(stats.sessions_without_connect))
    } else {
        String::new()
    };
    writeln!(o, "Sessions      {}{no_connect}", thousands(stats.sessions))?;
    writeln!(o, "Statements    {} · {:.1} % writes", thousands(stats.statements), stats.write_share() * 100.0)?;
    if stats.errors > 0 {
        writeln!(o, "Errors        {}", thousands(stats.errors))?;
    }
    writeln!(o, "Fingerprints  {}", thousands(stats.fingerprints.len() as u64))?;
    writeln!(o, "Users         {}", top_map(&stats.users))?;
    writeln!(o, "Databases     {}", top_map(&stats.databases))?;
    if !stats.fingerprints.is_empty() && a.top > 0 {
        writeln!(o)?;
        writeln!(o, "Top fingerprints by count")?;
        writeln!(o, "{:>10}  {:>11}  {:<16}  fingerprint", "count", "total ms", "hash")?;
        for f in stats.fingerprints.iter().take(a.top) {
            let mut text: String = f.text.replace('\n', " ");
            if text.chars().count() > 90 {
                text = text.chars().take(89).collect::<String>() + "…";
            }
            writeln!(o, "{:>10}  {:>11.1}  {:<16}  {text}", thousands(f.count), f.total_us as f64 / 1000.0, f.hash)?;
        }
    }
    Ok(())
}

fn export(a: ExportArgs) -> Result<()> {
    if !a.jsonl {
        bail!("only --jsonl export is supported");
    }
    let mut reader = open_traffic(&a.file)?;
    let mut out: Box<dyn Write> = match &a.output {
        Some(p) => Box::new(BufWriter::new(File::create(p).with_context(|| format!("cannot create {}", p.display()))?)),
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };
    let header = mr_traffic::Record::Header(reader.header().clone());
    serde_json::to_writer(&mut out, &header)?;
    writeln!(out)?;
    for rec in reader.records() {
        serde_json::to_writer(&mut out, &rec?)?;
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}

fn top_map(m: &std::collections::BTreeMap<String, u64>) -> String {
    let mut v: Vec<(&String, &u64)> = m.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let shown: Vec<String> = v.iter().take(5).map(|(k, n)| format!("{k} ({})", thousands(**n))).collect();
    let more = if v.len() > 5 { format!(", +{} more", v.len() - 5) } else { String::new() };
    if shown.is_empty() { "—".into() } else { shown.join(", ") + &more }
}

pub(crate) fn parse_duration_ns(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let unit: u64 = match c {
            'h' => 3_600_000_000_000,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                1_000_000
            }
            'm' => 60_000_000_000,
            's' => 1_000_000_000,
            _ => bail!("bad duration {s:?}: use units h, m, s, ms (e.g. 1h30m)"),
        };
        let n: u64 = num.parse().with_context(|| format!("bad duration {s:?}"))?;
        total += n * unit;
        num.clear();
    }
    if !num.is_empty() {
        bail!("bad duration {s:?}: a number needs a unit (h, m, s, ms)");
    }
    Ok(total)
}

fn parse_utc_offset(s: &str) -> Result<i32> {
    let s = s.trim();
    if s == "0" || s.eq_ignore_ascii_case("z") || s.eq_ignore_ascii_case("utc") {
        return Ok(0);
    }
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'+') => (1, &s[1..]),
        Some(b'-') => (-1, &s[1..]),
        _ => bail!("bad UTC offset {s:?}: use +HH:MM or -HH:MM"),
    };
    let (h, m) = rest.split_once(':').unwrap_or((rest, "0"));
    let h: i32 = h.parse().with_context(|| format!("bad UTC offset {s:?}"))?;
    let m: i32 = m.parse().with_context(|| format!("bad UTC offset {s:?}"))?;
    if h > 14 || m > 59 {
        bail!("bad UTC offset {s:?}");
    }
    Ok(sign * (h * 3600 + m * 60))
}

fn format_time(ns: i64) -> String {
    chrono::DateTime::from_timestamp_nanos(ns).format("%Y-%m-%d %H:%M:%S%.3f UTC").to_string()
}

fn span(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h} h {m:02} m")
    } else if m > 0 {
        format!("{m} m {sec:02} s")
    } else {
        format!("{:.3} s", ns as f64 / 1e9)
    }
}

fn bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} KB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

pub(crate) fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration_ns("1h").unwrap(), 3_600_000_000_000);
        assert_eq!(parse_duration_ns("1h30m").unwrap(), 5_400_000_000_000);
        assert_eq!(parse_duration_ns("90s").unwrap(), 90_000_000_000);
        assert_eq!(parse_duration_ns("250ms").unwrap(), 250_000_000);
        assert!(parse_duration_ns("10").is_err());
        assert!(parse_duration_ns("1d").is_err());
    }

    #[test]
    fn offsets() {
        assert_eq!(parse_utc_offset("+01:00").unwrap(), 3600);
        assert_eq!(parse_utc_offset("-05:30").unwrap(), -19800);
        assert_eq!(parse_utc_offset("0").unwrap(), 0);
        assert!(parse_utc_offset("1").is_err());
    }

    #[test]
    fn number_formatting() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(1_284_113), "1,284,113");
        assert_eq!(thousands(999), "999");
    }
}
