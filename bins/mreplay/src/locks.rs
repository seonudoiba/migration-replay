//! `locks`: run the migration on shadow C while the captured traffic plays against it, and report who waited for
//! locks (milestone M4, design section 14).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use mr_locks::{LockOptions, LockReport};
use mr_replay::load::LoadOptions;
use mr_replay::{Mode, ReplayOptions};
use mr_shadow::migrate::MigrateOptions;
use mr_shadow::{Docker, ShadowSet};

use crate::db::{StepArgs, duration, load_config, migration_step, one_line};
use crate::run::{CutArg, cut_for};

#[derive(clap::Args)]
pub struct LocksArgs {
    /// Traffic file (.mrt).
    #[arg(long)]
    traffic: PathBuf,
    /// Shadow to run on: fresh from the snapshot, not migrated (it is migrated by this command).
    #[arg(long, default_value = "c")]
    shadow: String,
    #[command(flatten)]
    step: StepArgs,
    /// Traffic before the migration starts (default: [locks] warmup, or 2m).
    #[arg(long)]
    warmup: Option<String>,
    /// Traffic after the migration ends (default: [locks] cooldown, or 30s).
    #[arg(long)]
    cooldown: Option<String>,
    /// Speed factor for the traffic (2 = twice as fast as captured).
    #[arg(long, default_value_t = 1.0)]
    speed: f64,
    /// How to skip traffic the snapshot already contains.
    #[arg(long, value_enum, default_value = "auto")]
    cut: CutArg,
    /// Skip writes (the migration still runs).
    #[arg(long)]
    reads_only: bool,
    /// Treat SYSDATE() like NOW().
    #[arg(long)]
    sysdate_is_now: bool,
    /// Results directory: locks.json, and the migration's outcome in a subdirectory.
    #[arg(short, long, default_value = "run/locks")]
    output: PathBuf,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
    /// Shadow state directory.
    #[arg(long, default_value = super::db::DEFAULT_STATE)]
    state: PathBuf,
}

pub fn locks(a: LocksArgs) -> Result<u8> {
    let docker = Docker::new();
    let Some(set) = ShadowSet::load(&a.state)? else {
        bail!("no shadows (state directory {}); run `mreplay shadow up` first", a.state.display());
    };
    let shadow = set.get(&a.shadow)?;
    let (config, base) = load_config(&a.step.config)?;
    let (step, timeout) = migration_step(&a.step, &config, &base)?;
    let mut reader = super::open_traffic(&a.traffic)?;
    let header = reader.header().clone();
    let (cut, cut_name) = cut_for(a.cut, &set.snapshot, &header)?;
    let warmup = duration(a.warmup.as_deref().or(config.locks.warmup.as_deref()).unwrap_or("2m"))?;
    let cooldown = duration(a.cooldown.as_deref().or(config.locks.cooldown.as_deref()).unwrap_or("30s"))?;
    let sample_every = duration(config.locks.sample_every.as_deref().unwrap_or("500ms"))?;
    let opts = LockOptions {
        warmup,
        cooldown,
        sample_every,
        load: LoadOptions {
            replay: ReplayOptions {
                mode: Mode::Sessions { speed: a.speed },
                reads_only: a.reads_only,
                cut,
                max_statements: None,
                sysdate_is_now: a.sysdate_is_now,
                include_catalog: false,
                stall: Duration::from_millis(500),
            },
            speed: a.speed,
            drain: Duration::from_secs(30),
        },
    };
    let migrate = MigrateOptions { step, timeout, out_dir: a.output.clone(), probe: false };
    eprintln!(
        "Lock analysis on shadow {} (port {}): traffic {} at {}×, cut {cut_name}",
        shadow.name,
        shadow.port,
        a.traffic.display(),
        a.speed
    );
    let start = Instant::now();
    let mut log = move |line: String| eprintln!("[{:>6.1}s] {line}", start.elapsed().as_secs_f64());
    let (report, outcome) = mr_locks::analyze(&docker, &set, shadow, &mut reader, &migrate, &opts, &mut log)?;

    std::fs::create_dir_all(&a.output)?;
    let path = a.output.join("locks.json");
    let mut w = BufWriter::new(File::create(&path)?);
    serde_json::to_writer_pretty(&mut w, &report)?;
    w.flush()?;

    let thresholds = super::report::thresholds(&config);
    let blocking = blocks(&report, thresholds.lock_wait_block_s);
    if a.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print(&report, &outcome);
        println!("  details in {}", path.display());
    }
    Ok(if !outcome.success || blocking { 1 } else { 0 })
}

/// Whether the waits fail the run, as the report decides.
fn blocks(r: &LockReport, wait_block_s: f64) -> bool {
    r.longest_wait_s >= wait_block_s || r.errors_during.lock_errors() > 0
}

fn print(r: &LockReport, o: &mr_shadow::migrate::Outcome) {
    let t = super::thousands;
    println!(
        "Migration on shadow {} {} in {:.1} s under traffic ({} statements replayed, {} during the migration)",
        r.shadow,
        if r.migration_success { "succeeded" } else { "FAILED" },
        r.migration_end_s - r.migration_start_s,
        t(r.replayed),
        t(r.statements_during)
    );
    if let Some(f) = &o.failure {
        println!("  failure     {}", f.lines().next().unwrap_or(f));
    }
    println!("  locks       {}", r.headline());
    println!(
        "  latency     p50 {:.1} ms, p99 {:.1} ms before; p50 {:.1} ms, p99 {:.1} ms during",
        r.latency_before.p50, r.latency_before.p99, r.latency_during.p50, r.latency_during.p99
    );
    let e = &r.errors_during;
    println!(
        "  errors      during the migration: {} lock wait timeouts, {} deadlocks, {} other, {} replayer",
        e.lock_wait_timeouts, e.deadlocks, e.other, e.replayer
    );
    if let Some(end) = r.traffic_ended_s.filter(|e| *e < r.migration_end_s) {
        println!("  note        the traffic ended at {end:.1} s, before the migration did: waits are a lower bound");
    }
    for d in &r.ddl {
        println!(
            "  ddl {:>7.2} s  {:>3} waiting, longest {:>5.1} s  {}",
            d.duration_s,
            d.max_waiting,
            d.longest_wait_s,
            one_line(&d.sql, 70)
        );
    }
}
