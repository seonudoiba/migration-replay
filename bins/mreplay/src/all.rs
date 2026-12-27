//! `all`: the whole pipeline, for CI (milestone M5, design section 19).
//!
//! 1. Shadows: put existing ones back to the snapshot (`shadow reset`, needs `--pristine` at creation), or create
//!    them from `--snapshot` with a pristine copy for the next run.
//! 2. `migrate` on B (with the algorithm probe).
//! 3. `run`: replay on A and B, compare, EXPLAIN, reports.
//! 4. With `--locks`: `locks` on C, then the reports are rebuilt with its result.
//!
//! The exit code is the report's: 0 pass, 1 blocking findings or a failed migration, 3 inconclusive, 2 tool error.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use mr_shadow::ShadowSet;

#[derive(clap::Args)]
pub struct AllArgs {
    /// Traffic file (.mrt).
    #[arg(long)]
    traffic: PathBuf,
    /// Config file: [migration], [[expect]], [perf], [locks], [ddl], [report].
    #[arg(short, long, default_value = super::db::DEFAULT_CONFIG)]
    config: PathBuf,
    /// Snapshot to create the shadows from when there are none yet.
    #[arg(long)]
    snapshot: Option<PathBuf>,
    /// Migration SQL file, instead of the config's [migration] (repeatable, in order).
    #[arg(long = "sql-file")]
    sql_files: Vec<PathBuf>,
    /// Also run the lock analysis on a third shadow, c.
    #[arg(long)]
    locks: bool,
    /// Replay mode for A and B: lockstep, sessions or max.
    #[arg(long, default_value = "lockstep")]
    mode: String,
    /// How to skip traffic the snapshot already holds: auto, gtid, time or none.
    #[arg(long, default_value = "auto")]
    cut: String,
    /// Link to the full report, for the end of the Markdown summary (e.g. the CI artefact's URL).
    #[arg(long)]
    link: Option<String>,
    /// Results: migrate/, replay/ (with report.html, report.json, junit.xml, summary.md), locks/.
    #[arg(short, long, default_value = "mreplay-out")]
    output: PathBuf,
    /// Shadow state directory.
    #[arg(long, default_value = super::db::DEFAULT_STATE)]
    state: PathBuf,
}

fn s(p: &Path) -> String {
    p.display().to_string()
}

fn step(name: &str, args: Vec<String>) -> Result<u8> {
    eprintln!("\n== mreplay {name}");
    super::run_args(&args)
}

pub fn all(a: AllArgs) -> Result<u8> {
    let names: Vec<&str> = if a.locks { vec!["a", "b", "c"] } else { vec!["a", "b"] };
    let state = s(&a.state);
    let mut shadows = vec!["shadow".to_owned()];
    match ShadowSet::load(&a.state)? {
        Some(set) => {
            if set.pristine.is_none() {
                bail!(
                    "the shadows in {state} have no pristine copy, so they cannot be reset between runs; remove them \
                     (`mreplay shadow down --state {state}`) and run again with --snapshot"
                );
            }
            if let Some(missing) = names.iter().find(|n| set.get(n).is_err()) {
                bail!("there is no shadow {missing} in {state}; recreate the shadows with --snapshot");
            }
            shadows.extend(["reset".into(), "--state".into(), state.clone()]);
        }
        None => {
            let Some(snap) = &a.snapshot else {
                bail!("no shadows in {state}: give --snapshot to create them");
            };
            shadows.extend(["up".into(), "--snapshot".into(), s(snap), "--pristine".into()]);
            for n in &names {
                shadows.extend(["--name".into(), (*n).to_owned()]);
            }
            shadows.extend(["--state".into(), state.clone(), "-c".into(), s(&a.config)]);
        }
    }
    let code = step(&shadows[1], shadows.clone())?;
    if code != 0 {
        bail!("preparing the shadows failed (exit {code})");
    }

    let migrate_dir = a.output.join("migrate");
    let mut migrate: Vec<String> = vec!["migrate".into(), "--shadow".into(), "b".into(), "-c".into(), s(&a.config)];
    let mut sql = Vec::new();
    for f in &a.sql_files {
        sql.extend(["--sql-file".to_owned(), s(f)]);
    }
    migrate.extend(sql.clone());
    migrate.extend(["-o".into(), s(&migrate_dir), "--state".into(), state.clone()]);
    // A failed migration is reported by `run` (it fails the run), so carry on.
    step("migrate", migrate)?;

    let replay_dir = a.output.join("replay");
    let migration = s(&migrate_dir.join("b").join("migration.json"));
    let run: Vec<String> = vec![
        "run".into(),
        "--traffic".into(),
        s(&a.traffic),
        "--mode".into(),
        a.mode.clone(),
        "--cut".into(),
        a.cut.clone(),
        "-c".into(),
        s(&a.config),
        "--migration".into(),
        migration.clone(),
        "-o".into(),
        s(&replay_dir),
        "--state".into(),
        state.clone(),
    ];
    let mut code = step("run", run)?;

    if a.locks {
        let locks_dir = a.output.join("locks");
        let mut locks: Vec<String> = vec![
            "locks".into(),
            "--traffic".into(),
            s(&a.traffic),
            "--shadow".into(),
            "c".into(),
            "--cut".into(),
            a.cut.clone(),
            "-c".into(),
            s(&a.config),
        ];
        locks.extend(sql);
        locks.extend(["-o".into(), s(&locks_dir), "--state".into(), state.clone()]);
        step("locks", locks)?;
        let locks_json = locks_dir.join("locks.json");
        if locks_json.exists() {
            let mut report: Vec<String> = vec![
                "report".into(),
                "--run".into(),
                s(&replay_dir),
                "--locks".into(),
                s(&locks_json),
                "--migration".into(),
                migration,
                "-c".into(),
                s(&a.config),
            ];
            if let Some(l) = &a.link {
                report.extend(["--link".into(), l.clone()]);
            }
            code = step("report", report)?;
        }
    } else if let Some(l) = &a.link {
        // Only the Markdown link changes; rebuild so it is in summary.md.
        code = step(
            "report",
            vec![
                "report".into(),
                "--run".into(),
                s(&replay_dir),
                "--migration".into(),
                migration,
                "-c".into(),
                s(&a.config),
                "--link".into(),
                l.clone(),
            ],
        )?;
    }
    eprintln!("\nReports in {}", replay_dir.display());
    Ok(code)
}
