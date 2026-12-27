//! `run`: replay a traffic file against shadows A and B, compare every answer (milestone M2) and write the reports
//! (M3).

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use mr_replay::summary::Counts;
use mr_replay::{Cut, GtidSet, Mode, ReplayOptions, RunSummary, Target};
use mr_report::RunInfo;
use mr_shadow::ShadowSet;
use mr_shadow::schema::{ChangeKind, ObjectKind};
use mr_shadow::snapshot::Manifest;
use mr_traffic::CaptureSource;

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    /// Capture order, one statement at a time on A and B: deterministic (default).
    Lockstep,
    /// Sessions concurrent, statements at their captured offsets (scaled by --speed).
    Sessions,
    /// Sessions concurrent, no delays.
    Max,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CutArg {
    /// GTIDs when the capture recorded commits, otherwise the snapshot's start time.
    Auto,
    Gtid,
    Time,
    /// Replay everything.
    None,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// Traffic file (.mrt).
    #[arg(long)]
    traffic: PathBuf,
    /// Baseline shadow.
    #[arg(long, default_value = "a")]
    a: String,
    /// Migrated shadow.
    #[arg(long, default_value = "b")]
    b: String,
    #[arg(long, value_enum, default_value = "lockstep")]
    mode: ModeArg,
    /// Speed factor for --mode sessions (2 = twice as fast as captured).
    #[arg(long, default_value_t = 1.0)]
    speed: f64,
    /// Skip writes (useful when the shadows should stay untouched).
    #[arg(long)]
    reads_only: bool,
    /// Snapshot the shadows were restored from (default: the one in the shadow state), to skip traffic it contains.
    #[arg(long)]
    snapshot: Option<PathBuf>,
    /// How to skip traffic the snapshot already contains.
    #[arg(long, value_enum, default_value = "auto")]
    cut: CutArg,
    /// Stop after this many statements.
    #[arg(long)]
    max_statements: Option<u64>,
    /// Treat SYSDATE() like NOW() (as mysqld --sysdate-is-now does).
    #[arg(long)]
    sysdate_is_now: bool,
    /// Replay SHOW and information_schema queries too.
    #[arg(long)]
    include_catalog: bool,
    /// Lockstep: move on when a statement runs longer than this (it is waiting for another session's lock).
    #[arg(long, default_value = "500ms")]
    stall: String,
    /// Results directory: summary.json, divergences.jsonl and the reports.
    #[arg(short, long, default_value = "run/replay")]
    output: PathBuf,
    /// Config file with [[expect]], [compare] and [report] sections.
    #[arg(short, long, default_value = super::db::DEFAULT_CONFIG)]
    config: PathBuf,
    /// The migration's outcome (default: run/migrate/<B>/migration.json if it exists). Columns it added are not
    /// reported when `SELECT *` gains them, and a failed migration fails the run.
    #[arg(long)]
    migration: Option<PathBuf>,
    /// Show sample values and statements in the reports as captured.
    #[arg(long)]
    no_redact: bool,
    /// Do not compare EXPLAIN plans or read performance_schema after the replay.
    #[arg(long)]
    no_explain: bool,
    /// The lock analysis to include (default: locks/locks.json beside the output directory, if it exists).
    #[arg(long)]
    locks: Option<PathBuf>,
    /// Print the summary as JSON.
    #[arg(long)]
    json: bool,
    /// Shadow state directory.
    #[arg(long, default_value = super::db::DEFAULT_STATE)]
    state: PathBuf,
}

/// How to skip traffic the snapshot already holds, and a description.
pub(crate) fn cut_for(
    arg: CutArg,
    snapshot_dir: &std::path::Path,
    header: &mr_traffic::Header,
) -> Result<(Cut, &'static str)> {
    let cut = if arg == CutArg::None {
        Cut::None
    } else {
        let m = Manifest::load(snapshot_dir).with_context(|| {
            format!("cannot read the snapshot in {} (use --cut none to replay everything)", snapshot_dir.display())
        })?;
        let records_commits = matches!(header.source, CaptureSource::TenantGuard | CaptureSource::Pcap);
        let gtid = m.position.gtid_executed.as_deref().map(GtidSet::parse).filter(|g| !g.is_empty());
        match (arg, gtid) {
            (CutArg::Gtid, None) => bail!("the snapshot has no GTID position; use --cut time"),
            (CutArg::Gtid, Some(g)) => Cut::Gtid(g),
            (CutArg::Auto, Some(g)) if records_commits => Cut::Gtid(g),
            _ => Cut::Time { before_ns: rfc3339_ns(&m.started_at)? },
        }
    };
    let name = match &cut {
        Cut::None => "none",
        Cut::Time { .. } => {
            "time (approximate: statements in flight when the dump began may be replayed twice or missed)"
        }
        Cut::Gtid(_) => "gtid",
    };
    Ok((cut, name))
}

/// Root on a shadow, for EXPLAIN and performance_schema.
fn root_server(set: &ShadowSet, name: &str) -> Result<mr_perf::Server> {
    let s = set.get(name)?;
    Ok(mr_perf::Server {
        name: s.name.clone(),
        host: "127.0.0.1".into(),
        port: s.port,
        user: "root".into(),
        password: set.root_password.clone(),
    })
}

/// EXPLAIN the busiest statements and every slower one on A and B; keep the worse plans.
fn compare_plans(
    summary: &mut RunSummary,
    ra: &mr_perf::Server,
    rb: &mr_perf::Server,
    limit: usize,
    thresholds: &mr_report::Thresholds,
    out_dir: &std::path::Path,
) -> Result<()> {
    let total_b: f64 = summary.latency.iter().map(|l| l.total_b_ms).sum();
    let mut chosen: Vec<&mr_perf::Latency> =
        summary.latency.iter().filter(|l| l.explainable && l.sample.is_some()).collect();
    // Slower ones first, then by time on B.
    chosen.sort_by(|x, y| {
        let fx = mr_report::perf_verdict(x, total_b, thresholds).is_some();
        let fy = mr_report::perf_verdict(y, total_b, thresholds).is_some();
        fy.cmp(&fx).then(y.total_b_ms.total_cmp(&x.total_b_ms))
    });
    chosen.truncate(limit);
    if chosen.is_empty() {
        return Ok(());
    }
    eprintln!("Comparing EXPLAIN plans of {} statements on A and B", chosen.len());
    let (explained, failed) = mr_perf::explain_all(ra, rb, &chosen).map_err(anyhow::Error::msg)?;
    let dir = out_dir.join("plans");
    if !explained.is_empty() {
        std::fs::create_dir_all(&dir)?;
    }
    for e in &explained {
        let doc =
            serde_json::json!({ "fingerprint": e.diff.fingerprint, "reasons": e.diff.reasons, "a": e.a, "b": e.b });
        std::fs::write(dir.join(format!("{}.json", e.diff.fingerprint_hash)), serde_json::to_string_pretty(&doc)?)?;
    }
    summary.plans = explained.into_iter().map(|e| e.diff).collect();
    summary.explain_failures = failed as u64;
    Ok(())
}

fn rfc3339_ns(s: &str) -> Result<i64> {
    let t = chrono::DateTime::parse_from_rfc3339(s).with_context(|| format!("bad time {s:?} in the snapshot"))?;
    t.timestamp_nanos_opt().context("snapshot time out of range")
}

pub fn run(a: RunArgs) -> Result<u8> {
    let Some(set) = ShadowSet::load(&a.state)? else {
        bail!("no shadows (state directory {}); run `mreplay shadow up` first", a.state.display());
    };
    if a.a == a.b {
        eprintln!("note: A and B are the same shadow; this only checks the replay itself");
    }
    let (config, _) = super::db::load_config(&a.config)?;
    let migration_path = a.migration.clone().or_else(|| {
        let p = PathBuf::from("run/migrate").join(&a.b).join("migration.json");
        p.exists().then_some(p)
    });
    let migration = migration_path.as_deref().map(super::report::load_migration).transpose()?;
    // Columns the migration added, as schema.table.column.
    let added: HashSet<String> = migration
        .iter()
        .flat_map(|m| &m.changes)
        .filter(|c| c.kind == ChangeKind::Added && c.object == ObjectKind::Column)
        .map(|c| c.name.to_lowercase())
        .collect();
    let target = |name: &str, added: HashSet<String>| -> Result<Target> {
        let s = set.get(name)?;
        Ok(Target {
            name: s.name.clone(),
            host: "127.0.0.1".into(),
            port: s.port,
            user: set.user.clone(),
            password: set.password.clone(),
            added_columns: Arc::new(added),
        })
    };
    let (ta, tb) = (target(&a.a, HashSet::new())?, target(&a.b, added)?);

    let mut reader = super::open_traffic(&a.traffic)?;
    let header = reader.header().clone();

    let snapshot_dir = a.snapshot.clone().unwrap_or_else(|| set.snapshot.clone());
    let (cut, cut_name) = cut_for(a.cut, &snapshot_dir, &header)?;

    let mode = match a.mode {
        ModeArg::Lockstep => Mode::Lockstep,
        ModeArg::Sessions => Mode::Sessions { speed: a.speed },
        ModeArg::Max => Mode::Max,
    };
    let opts = ReplayOptions {
        mode,
        reads_only: a.reads_only,
        cut,
        max_statements: a.max_statements,
        sysdate_is_now: a.sysdate_is_now,
        include_catalog: a.include_catalog,
        stall: std::time::Duration::from_nanos(super::parse_duration_ns(&a.stall)?),
    };

    std::fs::create_dir_all(&a.output).with_context(|| format!("cannot create {}", a.output.display()))?;
    let log_path = a.output.join("divergences.jsonl");
    let log = BufWriter::new(File::create(&log_path).with_context(|| format!("cannot create {}", log_path.display()))?);

    eprintln!(
        "Replaying {} on {} (A, port {}) and {} (B, port {}), mode {}, cut {cut_name}",
        a.traffic.display(),
        ta.name,
        ta.port,
        tb.name,
        tb.port,
        mode.name()
    );
    if let Some(p) = &migration_path {
        eprintln!("Migration outcome from {}", p.display());
    }
    let started_at = super::report::now();
    let start = Instant::now();
    let mut progress = |c: &Counts| {
        eprintln!(
            "[{:>6.1}s] {} replayed, {} divergent, {} replayer errors",
            start.elapsed().as_secs_f64(),
            super::thousands(c.replayed),
            super::thousands(c.divergent),
            super::thousands(c.tool_errors)
        );
    };
    let explain = !a.no_explain && config.perf.explain.unwrap_or(true);
    let (ra, rb) = (root_server(&set, &a.a)?, root_server(&set, &a.b)?);
    // Statement digests from performance_schema: reset now, read after the replay.
    let digests = explain
        && match mr_perf::reset_digests(&ra).and_then(|()| mr_perf::reset_digests(&rb)) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("note: no performance_schema figures: {e}");
                false
            }
        };
    let mut summary = mr_replay::replay(&mut reader, ta, tb, &opts, Some(Box::new(log)), &mut progress)?;
    if digests {
        match (mr_perf::read_digests(&ra), mr_perf::read_digests(&rb)) {
            (Ok(da), Ok(db)) => mr_perf::attach_resources(&mut summary.latency, &da, &db),
            (Err(e), _) | (_, Err(e)) => eprintln!("note: no performance_schema figures: {e}"),
        }
    }
    let thresholds = super::report::thresholds(&config);
    if explain
        && let Err(e) =
            compare_plans(&mut summary, &ra, &rb, config.perf.explain_limit.unwrap_or(50), &thresholds, &a.output)
    {
        eprintln!("note: plans not compared: {e:#}");
    }

    let path = a.output.join("summary.json");
    let mut w = BufWriter::new(File::create(&path)?);
    serde_json::to_writer_pretty(&mut w, &summary)?;
    w.flush()?;

    let info = RunInfo {
        traffic: a.traffic.display().to_string(),
        a: a.a.clone(),
        b: a.b.clone(),
        mode: summary.mode.clone(),
        cut: cut_name.split(' ').next().unwrap_or(cut_name).to_owned(),
        started_at,
        snapshot: Some(snapshot_dir.display().to_string()),
        migration: migration_path.as_ref().map(|p| p.display().to_string()),
        tool_version: env!("CARGO_PKG_VERSION").into(),
    };
    std::fs::write(a.output.join("run.json"), serde_json::to_string_pretty(&info)?)?;
    let locks_path = a.locks.clone().or_else(|| super::report::default_locks(&a.output));
    let locks = locks_path.as_deref().map(super::report::load_locks).transpose()?;
    let opts = super::report::options(&config, a.no_redact);
    let report =
        mr_report::build(&summary, Some(info), migration.as_ref(), locks.as_ref(), &opts, &super::report::now());
    let written = super::report::write(&report, &super::report::Outputs::all_in(&a.output))?;

    if a.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_summary(&summary, &report);
        let names: Vec<String> =
            written.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
        println!("  reports in {}: {}", a.output.display(), names.join(", "));
    }
    Ok(report.verdict.exit_code)
}

fn print_summary(s: &RunSummary, r: &mr_report::Report) {
    let c = &s.counts;
    let t = super::thousands;
    println!("Replay ({}) finished in {:.1} s, {:.0} statements/s", s.mode, s.duration_s, s.statements_per_s);
    println!("  statements   {} in traffic, {} replayed on both shadows", t(c.statements), t(c.replayed));
    println!(
        "  skipped      {} in the snapshot already, {} writes (--reads-only), {} catalog/SHOW",
        t(c.skipped_before_snapshot),
        t(c.skipped_reads_only),
        t(c.excluded)
    );
    println!("  identical    {}", t(c.identical));
    let rt = &r.totals;
    println!(
        "  divergent    {} ({} blocking, {} warnings, {} info, {} expected)",
        t(c.divergent),
        t(rt.blocking),
        t(rt.warnings),
        t(rt.infos),
        t(rt.expected)
    );
    println!("  fidelity     {:.2}% ({} replayer errors)", s.fidelity * 100.0, t(c.tool_errors));
    if let Some(e) = &s.first_tool_error {
        println!("  first error  {e}");
    }
    if let Some(m) = r.migration.as_ref().filter(|m| !m.success) {
        println!("  migration    FAILED: {}", m.failure.as_deref().unwrap_or("unknown error"));
    }
    super::report::print_issues(r);
    super::report::print_verdict(r);
}
