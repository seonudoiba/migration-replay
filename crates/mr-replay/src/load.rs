//! Traffic as load: the captured sessions run against one shadow at their captured pace, nothing compared. The lock
//! analysis runs the migration while this goes on and watches who waits.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use mr_traffic::TrafficReader;

use crate::engine::{Done, Job, LOOKAHEAD, Msg, Planner, ReplayOptions, Side, spawn_worker};
use crate::outcome::Outcome;
use crate::session::Target;
use crate::summary::Counts;
use crate::{ReplayError, Result};

/// One statement that ran.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadEvent {
    /// When it was due (its captured offset, scaled), from the start of the load.
    pub sent_s: f64,
    /// From when it was due to its answer: includes time queued behind the session's earlier statements, which is
    /// how long the application would have waited.
    pub ms: f64,
    /// The database error code, if it failed.
    pub error: Option<u16>,
    /// The replayer could not run it.
    pub tool_error: bool,
}

#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Cut, filters and statement budget; the mode is ignored.
    pub replay: ReplayOptions,
    /// 2 runs the traffic twice as fast as captured.
    pub speed: f64,
    /// After `stop` (or the end of the traffic), how long to wait for statements still running.
    pub drain: Duration,
}

/// How the load ended.
#[derive(Debug, Clone, Default)]
pub struct LoadSummary {
    pub counts: Counts,
    /// The traffic ran out before `stop` was set.
    pub traffic_ended: bool,
    /// Statements that had not finished when the drain time ran out.
    pub unfinished: u64,
}

/// Run the traffic against `target` until it ends or `stop` is set. `sink` gets every finished statement.
pub fn load<R: Read + Seek>(
    reader: &mut TrafficReader<R>,
    target: Target,
    opts: &LoadOptions,
    stop: &AtomicBool,
    sink: &mut dyn FnMut(LoadEvent),
) -> Result<LoadSummary> {
    let mut planner = Planner::new(reader, &opts.replay)?;
    let mut counts = Counts::default();
    let (done_tx, done_rx) = mpsc::channel::<Done>();
    let mut sessions: HashMap<u32, mpsc::Sender<Job>> = HashMap::new();
    // When each statement not yet finished was due.
    let mut pending: HashMap<u64, Instant> = HashMap::new();
    let start = Instant::now();
    let mut first_t: Option<u64> = None;
    let mut next_id = 0u64;
    let mut traffic_ended = true;

    let mut take = |d: Done, pending: &mut HashMap<u64, Instant>, counts: &mut Counts| {
        let (id, _, outcome, apply_ms) = d;
        let Some(due) = pending.remove(&id) else { return };
        let sent_s = due.saturating_duration_since(start).as_secs_f64();
        let ms = apply_ms.max(Instant::now().saturating_duration_since(due).as_secs_f64() * 1e3);
        counts.replayed += 1;
        let (error, tool_error) = match &outcome {
            Outcome::Error { code, .. } => (Some(*code), false),
            Outcome::ToolError { .. } => {
                counts.tool_errors += 1;
                (None, true)
            }
            _ => (None, false),
        };
        sink(LoadEvent { sent_s, ms, error, tool_error });
    };

    for rec in reader.records() {
        if stop.load(Ordering::Relaxed) {
            traffic_ended = false;
            break;
        }
        let item = match planner.plan(rec?, &mut counts) {
            Ok(Some(Msg::Item(item))) => item,
            Ok(Some(Msg::End(sid))) => {
                sessions.remove(&sid);
                continue;
            }
            Ok(None) => continue,
            Err(()) => break,
        };
        let t0 = *first_t.get_or_insert(item.t);
        let due = start + Duration::from_secs_f64(item.t.saturating_sub(t0) as f64 / 1e9 / opts.speed.max(1e-6));
        // Take answers until shortly before the statement is due.
        let until = due.checked_sub(LOOKAHEAD).unwrap_or(due);
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let Some(left) = until.checked_duration_since(Instant::now()) else { break };
            match done_rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(d) => take(d, &mut pending, &mut counts),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ReplayError::Worker("a load worker stopped unexpectedly".into()));
                }
            }
        }
        while let Ok(d) = done_rx.try_recv() {
            take(d, &mut pending, &mut counts);
        }
        let id = next_id;
        next_id += 1;
        let report = item.stmt.is_some();
        if report {
            pending.insert(id, due);
        }
        let w = sessions.entry(item.sid).or_insert_with(|| spawn_worker(target.clone(), done_tx.clone(), Side::A));
        if w.send(Job { id, op: item.op, due: Some(due), report }).is_err() {
            return Err(ReplayError::Worker("a load worker stopped unexpectedly".into()));
        }
    }
    // Closing the channels ends each worker after its queue.
    sessions.clear();
    drop(done_tx);
    let deadline = Instant::now() + opts.drain;
    while !pending.is_empty() {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        match done_rx.recv_timeout(left) {
            Ok(d) => take(d, &mut pending, &mut counts),
            Err(_) => break,
        }
    }
    Ok(LoadSummary { counts, traffic_ended, unfinished: pending.len() as u64 })
}
