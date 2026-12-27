//! `report`: rebuild a run's reports from its `summary.json`, e.g. after changing expectations (milestone M3).

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mr_replay::RunSummary;
use mr_report::{Options, Report, RunInfo, Thresholds};

use crate::db::{Config, DEFAULT_CONFIG, load_config};

#[derive(clap::Args)]
pub struct ReportArgs {
    /// Run directory (from `mreplay run`), holding summary.json.
    #[arg(long, default_value = "run/replay")]
    run: PathBuf,
    /// Config file with [[expect]], [compare] and [report] sections.
    #[arg(short, long, default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    /// The migration's migration.json (default: the one the run used).
    #[arg(long)]
    migration: Option<PathBuf>,
    /// The lock analysis's locks.json (default: locks/locks.json beside the run directory, if it exists).
    #[arg(long)]
    locks: Option<PathBuf>,
    #[arg(long)]
    html: Option<PathBuf>,
    #[arg(long)]
    json: Option<PathBuf>,
    #[arg(long)]
    junit: Option<PathBuf>,
    #[arg(long)]
    markdown: Option<PathBuf>,
    /// Link to the full report, put at the end of the Markdown summary.
    #[arg(long)]
    link: Option<String>,
    /// Show sample values and statements as captured.
    #[arg(long)]
    no_redact: bool,
}

/// Where each format goes.
pub(crate) struct Outputs {
    pub html: Option<PathBuf>,
    pub json: Option<PathBuf>,
    pub junit: Option<PathBuf>,
    pub markdown: Option<PathBuf>,
    pub link: Option<String>,
}

impl Outputs {
    /// All four formats in `dir`.
    pub(crate) fn all_in(dir: &Path) -> Self {
        Outputs {
            html: Some(dir.join("report.html")),
            json: Some(dir.join("report.json")),
            junit: Some(dir.join("junit.xml")),
            markdown: Some(dir.join("summary.md")),
            link: None,
        }
    }
}

pub(crate) fn options(config: &Config, no_redact: bool) -> Options {
    Options {
        fidelity_min: config.compare.fidelity_min.unwrap_or(0.99),
        redact: !no_redact && config.report.redact_samples.unwrap_or(true),
        expect: config.expect.clone(),
        thresholds: thresholds(config),
    }
}

pub(crate) fn thresholds(config: &Config) -> Thresholds {
    let d = Thresholds::default();
    let p = &config.perf;
    Thresholds {
        p95_ratio_warn: p.p95_ratio_warn.unwrap_or(d.p95_ratio_warn),
        min_abs_ms: p.min_abs_ms.unwrap_or(d.min_abs_ms),
        p_max: p.p_max.unwrap_or(d.p_max),
        p95_ratio_block: p.p95_ratio_block.unwrap_or(d.p95_ratio_block),
        block_share: p.block_share.unwrap_or(d.block_share),
        full_scan_block_rows: p.full_scan_block_rows.unwrap_or(d.full_scan_block_rows),
        ddl_block_writes_s: config.ddl.block_writes_s.unwrap_or(d.ddl_block_writes_s),
        lock_wait_block_s: config.locks.mdl_wait_block_s.unwrap_or(d.lock_wait_block_s),
    }
}

/// `locks/locks.json` beside a run directory, if it exists.
pub(crate) fn default_locks(run_dir: &Path) -> Option<PathBuf> {
    let parent = run_dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Some(parent.join("locks").join("locks.json")).filter(|p| p.exists())
}

pub(crate) fn load_locks(path: &Path) -> Result<mr_locks::LockReport> {
    let f = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    serde_json::from_reader(BufReader::new(f)).with_context(|| format!("invalid lock analysis {}", path.display()))
}

pub(crate) fn load_migration(path: &Path) -> Result<mr_shadow::migrate::Outcome> {
    let f = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    serde_json::from_reader(BufReader::new(f)).with_context(|| format!("invalid migration outcome {}", path.display()))
}

fn write_file(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut w = BufWriter::new(File::create(path).with_context(|| format!("cannot create {}", path.display()))?);
    w.write_all(text.as_bytes())?;
    w.flush()?;
    Ok(())
}

/// Write the formats asked for; returns the paths written.
pub(crate) fn write(report: &Report, out: &Outputs) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    if let Some(p) = &out.json {
        write_file(p, &serde_json::to_string_pretty(report)?)?;
        written.push(p.clone());
    }
    if let Some(p) = &out.html {
        write_file(p, &mr_report::html::render(report))?;
        written.push(p.clone());
    }
    if let Some(p) = &out.junit {
        write_file(p, &mr_report::junit::render(report))?;
        written.push(p.clone());
    }
    if let Some(p) = &out.markdown {
        let link = out
            .link
            .clone()
            .or_else(|| out.html.as_ref().and_then(|h| h.file_name()).map(|n| n.to_string_lossy().into_owned()));
        write_file(p, &mr_report::markdown::render(report, link.as_deref()))?;
        written.push(p.clone());
    }
    Ok(written)
}

pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn report(a: ReportArgs) -> Result<u8> {
    let path = a.run.join("summary.json");
    let f = File::open(&path)
        .with_context(|| format!("cannot open {} (is {} a run directory?)", path.display(), a.run.display()))?;
    let summary: RunSummary =
        serde_json::from_reader(BufReader::new(f)).with_context(|| format!("invalid {}", path.display()))?;
    let run: Option<RunInfo> =
        File::open(a.run.join("run.json")).ok().and_then(|f| serde_json::from_reader(BufReader::new(f)).ok());
    let migration_path =
        a.migration.clone().or_else(|| run.as_ref().and_then(|r| r.migration.clone()).map(PathBuf::from));
    let migration = migration_path.as_deref().map(load_migration).transpose()?;
    let locks_path = a.locks.clone().or_else(|| default_locks(&a.run));
    let locks = locks_path.as_deref().map(load_locks).transpose()?;
    let (config, _) = load_config(&a.config)?;
    let report =
        mr_report::build(&summary, run, migration.as_ref(), locks.as_ref(), &options(&config, a.no_redact), &now());

    let any = a.html.is_some() || a.json.is_some() || a.junit.is_some() || a.markdown.is_some();
    let mut out = if any {
        Outputs { html: a.html, json: a.json, junit: a.junit, markdown: a.markdown, link: None }
    } else {
        Outputs::all_in(&a.run)
    };
    out.link = a.link;
    let written = write(&report, &out)?;
    print_verdict(&report);
    for p in written {
        println!("  wrote {}", p.display());
    }
    Ok(report.verdict.exit_code)
}

/// The issue list and verdict, as `run` and `report` print them.
pub(crate) fn print_issues(r: &Report) {
    let t = crate::thousands;
    let shown: Vec<_> = r.blocking.iter().chain(&r.warnings).chain(&r.expected).chain(&r.infos).collect();
    for i in shown.iter().take(15) {
        let label = if i.expected.is_some() { "expected".to_owned() } else { i.severity.name().to_uppercase() };
        let mut fp = i.fingerprint.clone();
        if fp.chars().count() > 100 {
            fp = fp.chars().take(99).collect::<String>() + "…";
        }
        println!("\n  [{label}] {} × {}  {fp}", i.class, t(i.count));
        if let Some(why) = &i.expected {
            println!("      expected: {why}");
        }
        if let Some(c) = &i.caused_by {
            println!("      possibly caused by {} on {}: {}", c.class.name(), c.table, c.fingerprint);
        }
        for d in i.details.iter().take(4) {
            println!("      {d}");
        }
        if let Some(x) = i.samples.first() {
            println!("      A: {}", x.a);
            println!("      B: {}", x.b);
            if let Some((ra, rb)) = &x.first_difference {
                println!("      first differing row  A: ({})  B: ({})", ra.join(", "), rb.join(", "));
            }
        }
    }
    if shown.len() > 15 {
        println!("\n  … {} more in the report", shown.len() - 15);
    }
}

pub(crate) fn print_verdict(r: &Report) {
    println!("\nVerdict: {} (exit {}): {}", r.verdict.result.to_uppercase(), r.verdict.exit_code, r.verdict.reason);
}
