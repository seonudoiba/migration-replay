//! Lock analysis (design section 14): a migration that is correct can still take production down by locking a busy
//! table. On shadow C, fresh from the snapshot:
//!
//! 1. the captured traffic runs at its captured pace ([`mr_replay::load`]), as root so the migration's general log
//!    (which keeps only the application account) does not mix it in;
//! 2. after a warm-up, the migration runs on C while the traffic continues;
//! 3. every `sample_every`, the sessions waiting for a metadata lock (`information_schema.PROCESSLIST`) and for row
//!    locks (`information_schema.INNODB_TRX`) are counted, with the longest wait;
//! 4. after a cool-down the traffic stops, and the result is a timeline, the waits during each DDL statement, and
//!    latency and errors before and during the migration.

use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mr_perf::Percentiles;
use mr_perf::stats::percentiles;
use mr_replay::Target;
use mr_replay::load::{LoadEvent, LoadOptions, load};
use mr_shadow::migrate::{MigrateOptions, Outcome};
use mr_shadow::{Docker, Shadow, ShadowSet};
use mr_traffic::TrafficReader;
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder};
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error(transparent)]
    Shadow(#[from] mr_shadow::ShadowError),
    #[error(transparent)]
    Replay(#[from] mr_replay::ReplayError),
    #[error("lock monitor: {0}")]
    Monitor(String),
}

#[derive(Debug, Clone)]
pub struct LockOptions {
    /// Traffic before the migration starts, for a baseline.
    pub warmup: Duration,
    /// Traffic after the migration ends.
    pub cooldown: Duration,
    pub sample_every: Duration,
    pub load: LoadOptions,
}

/// One look at the waiting sessions. Times are seconds from the start of the analysis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LockSample {
    pub t_s: f64,
    /// Sessions in `Waiting for table metadata lock`.
    pub mdl_waiting: u32,
    pub mdl_longest_s: f64,
    /// InnoDB transactions in `LOCK WAIT`.
    pub row_waiting: u32,
    pub row_longest_s: f64,
}

/// One second of the timeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    pub t_s: u32,
    /// Statements due in this second, and how many failed.
    pub statements: u32,
    pub errors: u32,
    pub p99_ms: f64,
    /// Most sessions seen waiting for a lock during the second.
    pub waiting: u32,
}

/// A migration statement and the waits while it ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DdlWindow {
    pub sql: String,
    pub start_s: f64,
    pub duration_s: f64,
    pub max_waiting: u32,
    pub longest_wait_s: f64,
    /// Replayed statements that failed with a lock error while it ran.
    pub lock_errors: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Errors {
    /// 1205: lock wait timeout.
    pub lock_wait_timeouts: u64,
    /// 1213: deadlock.
    pub deadlocks: u64,
    pub other: u64,
    pub replayer: u64,
}

impl Errors {
    fn add(&mut self, e: &LoadEvent) {
        match (e.error, e.tool_error) {
            (Some(1205), _) => self.lock_wait_timeouts += 1,
            (Some(1213), _) => self.deadlocks += 1,
            (Some(_), _) => self.other += 1,
            (None, true) => self.replayer += 1,
            _ => {}
        }
    }

    pub fn lock_errors(&self) -> u64 {
        self.lock_wait_timeouts + self.deadlocks
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LockReport {
    pub shadow: String,
    pub migration_success: bool,
    pub migration_failure: Option<String>,
    /// From the start of the analysis.
    pub migration_start_s: f64,
    pub migration_end_s: f64,
    pub end_s: f64,
    pub replayed: u64,
    /// When the last replayed statement was due, if that was before the last DDL statement ended: the migration ran
    /// partly without load and the waits are a lower bound.
    pub traffic_ended_s: Option<f64>,
    /// When the last DDL statement ended.
    #[serde(default)]
    pub ddl_end_s: f64,
    /// Latency of replayed statements due before and during the migration.
    pub latency_before: Percentiles,
    pub latency_during: Percentiles,
    pub statements_during: u64,
    pub errors_before: Errors,
    pub errors_during: Errors,
    pub max_waiting: u32,
    pub longest_wait_s: f64,
    /// Seconds during the migration with at least one session waiting.
    pub waiting_s: f64,
    pub ddl: Vec<DdlWindow>,
    pub timeline: Vec<Bucket>,
    pub samples: Vec<LockSample>,
}

impl LockReport {
    /// A short verdict line.
    pub fn headline(&self) -> String {
        if self.max_waiting == 0 && self.errors_during.lock_errors() == 0 {
            return "no session waited for a lock during the migration".into();
        }
        format!(
            "up to {} sessions waited for locks during the migration, the longest {:.1} s; p99 latency {:.1} ms before, \
             {:.1} ms during; {} lock errors",
            self.max_waiting,
            self.longest_wait_s,
            self.latency_before.p99,
            self.latency_during.p99,
            self.errors_during.lock_errors()
        )
    }
}

/// The sessions waiting now, by connection id. Wait times are measured here from when a session is first seen
/// waiting: the server's own (`PROCESSLIST.TIME`, `TRX_WAIT_STARTED` against `NOW()`) follow each session's clock,
/// which the replay sets to the captured time.
const MONITOR_SQL: &str = "SELECT \
    (SELECT GROUP_CONCAT(ID) FROM information_schema.PROCESSLIST WHERE STATE LIKE 'Waiting for table metadata lock%'), \
    (SELECT GROUP_CONCAT(TRX_MYSQL_THREAD_ID) FROM information_schema.INNODB_TRX WHERE TRX_STATE = 'LOCK WAIT'), \
    UNIX_TIMESTAMP(NOW(6))";

/// Tracks how long each waiting session has been waiting, across samples.
#[derive(Default)]
struct Waits {
    first_seen: std::collections::HashMap<(bool, u64), f64>,
}

impl Waits {
    /// Record the sessions waiting at `t` (`row` for row locks); returns how many, and the longest wait so far.
    fn update(&mut self, t: f64, ids: Option<&str>, row: bool) -> (u32, f64) {
        let now: Vec<u64> = ids.unwrap_or("").split(',').filter_map(|x| x.trim().parse().ok()).collect();
        self.first_seen.retain(|(r, id), _| *r != row || now.contains(id));
        let mut longest: f64 = 0.0;
        for id in &now {
            let first = *self.first_seen.entry((row, *id)).or_insert(t);
            longest = longest.max(t - first);
        }
        (now.len() as u32, longest)
    }
}

fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn connect(host: &str, port: u16, password: &str) -> Result<Conn, LockError> {
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some(host.to_owned()))
        .tcp_port(port)
        .user(Some("root"))
        .pass(Some(password.to_owned()))
        .prefer_socket(false);
    Conn::new(opts).map_err(|e| LockError::Monitor(format!("cannot connect: {e}")))
}

/// Run the analysis on `shadow` (which must not be migrated yet). The migration step is `migrate`; its probe is not
/// run here.
pub fn analyze<R: Read + Seek + Send>(
    docker: &Docker,
    set: &ShadowSet,
    shadow: &Shadow,
    reader: &mut TrafficReader<R>,
    migrate: &MigrateOptions,
    opts: &LockOptions,
    log: &mut dyn FnMut(String),
) -> Result<(LockReport, Outcome), LockError> {
    let target = Target {
        name: shadow.name.clone(),
        host: "127.0.0.1".into(),
        port: shadow.port,
        user: "root".into(),
        password: set.root_password.clone(),
        added_columns: Default::default(),
    };
    let migrate = MigrateOptions { probe: false, ..migrate.clone() };
    let t0 = Instant::now();
    let t0_unix = unix_now();
    let stop_load = AtomicBool::new(false);
    let stop_monitor = AtomicBool::new(false);
    let load_done = AtomicBool::new(false);
    let (ev_tx, ev_rx) = mpsc::channel::<LoadEvent>();
    let mut monitor_conn = connect("127.0.0.1", shadow.port, &set.root_password)?;

    let (load_result, samples, outcome, mig_start, mig_end, traffic_ended) = std::thread::scope(|s| {
        let loader = s.spawn(|| {
            let mut sink = |e: LoadEvent| {
                let _ = ev_tx.send(e);
            };
            let r = load(reader, target, &opts.load, &stop_load, &mut sink);
            load_done.store(true, Ordering::Relaxed);
            (r, t0.elapsed().as_secs_f64())
        });
        let monitor = s.spawn(|| {
            let mut samples = Vec::new();
            let mut last_error = None;
            let mut waits = Waits::default();
            while !stop_monitor.load(Ordering::Relaxed) {
                let next = Instant::now() + opts.sample_every;
                match monitor_conn.query_first::<(Option<String>, Option<String>, f64), _>(MONITOR_SQL) {
                    Ok(Some((mdl_ids, row_ids, server_now))) => {
                        let t = if server_now > 0.0 { server_now - t0_unix } else { t0.elapsed().as_secs_f64() };
                        let (mdl, mdl_s) = waits.update(t, mdl_ids.as_deref(), false);
                        let (row, row_s) = waits.update(t, row_ids.as_deref(), true);
                        samples.push(LockSample {
                            t_s: t,
                            mdl_waiting: mdl,
                            mdl_longest_s: mdl_s,
                            row_waiting: row,
                            row_longest_s: row_s,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => last_error = Some(e.to_string()),
                }
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
            (samples, last_error)
        });

        let wait_while_loading = |d: Duration| {
            let until = Instant::now() + d;
            while Instant::now() < until && !load_done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        log(format!("warming up for {} s with traffic on shadow {}", opts.warmup.as_secs(), shadow.name));
        wait_while_loading(opts.warmup);
        let mig_start = t0.elapsed().as_secs_f64();
        log(format!("running the migration on shadow {} under traffic", shadow.name));
        let outcome = mr_shadow::migrate::run(docker, set, shadow, &migrate, &mut |m| log(m));
        let mig_end = t0.elapsed().as_secs_f64();
        log(format!("migration done; cooling down for {} s", opts.cooldown.as_secs()));
        wait_while_loading(opts.cooldown);
        stop_load.store(true, Ordering::Relaxed);
        let (load_result, _) = loader.join().unwrap_or_else(|_| {
            (Err(mr_replay::ReplayError::Worker("the load thread panicked".into())), t0.elapsed().as_secs_f64())
        });
        stop_monitor.store(true, Ordering::Relaxed);
        let (samples, monitor_error) = monitor.join().unwrap_or_default();
        if samples.is_empty()
            && let Some(e) = monitor_error
        {
            log(format!("warning: the lock monitor got no samples: {e}"));
        }
        let traffic_ended = load_result.as_ref().ok().is_some_and(|l| l.traffic_ended);
        (load_result, samples, outcome, mig_start, mig_end, traffic_ended)
    });
    let outcome = outcome?;
    let load = load_result?;
    drop(ev_tx);
    let events: Vec<LoadEvent> = ev_rx.into_iter().collect();
    let end_s = t0.elapsed().as_secs_f64();

    // Statement times from the general log are server time; the migration's own start is the better anchor if the
    // server's clock is off from this host's.
    let server_offset = outcome.started_unix - t0_unix;
    let ddl_start = |at_s: f64| if outcome.started_unix > 0.0 { server_offset + at_s } else { mig_start + at_s };
    let mut report = LockReport {
        shadow: shadow.name.clone(),
        migration_success: outcome.success,
        migration_failure: outcome.failure.clone(),
        migration_start_s: mig_start,
        migration_end_s: mig_end,
        end_s,
        replayed: load.counts.replayed,
        ..Default::default()
    };
    let ddl: Vec<(String, f64, f64)> = outcome.ddl().map(|d| (d.sql.clone(), ddl_start(d.at_s), d.approx_s)).collect();
    summarize(&mut report, &events, &samples, &ddl, opts.sample_every.as_secs_f64(), opts.warmup.as_secs_f64());
    if !traffic_ended {
        report.traffic_ended_s = None;
    }
    Ok((report, outcome))
}

/// Fill in the figures from the raw events and samples. `ddl` is (statement, start, duration).
fn summarize(
    r: &mut LockReport,
    events: &[LoadEvent],
    samples: &[LockSample],
    ddl: &[(String, f64, f64)],
    sample_every: f64,
    warmup: f64,
) {
    let (ms, me) = (r.migration_start_s, r.migration_end_s);
    let mut before: Vec<f64> = Vec::new();
    let mut during: Vec<f64> = Vec::new();
    for e in events {
        if e.sent_s < ms && e.sent_s >= ms - warmup.max(1.0) {
            before.push(e.ms);
            r.errors_before.add(e);
        } else if (ms..=me).contains(&e.sent_s) {
            during.push(e.ms);
            r.errors_during.add(e);
        }
    }
    r.statements_during = during.len() as u64;
    r.ddl_end_s = ddl.iter().map(|(_, start, dur)| start + dur).fold(f64::NAN, f64::max);
    if r.ddl_end_s.is_nan() {
        r.ddl_end_s = me;
    }
    let last_due = events.iter().map(|e| e.sent_s).fold(0.0, f64::max);
    r.traffic_ended_s = (last_due < r.ddl_end_s).then_some(last_due);
    r.latency_before = percentiles(&mut before);
    r.latency_during = percentiles(&mut during);
    let waiting = |s: &LockSample| s.mdl_waiting + s.row_waiting;
    let longest = |s: &LockSample| s.mdl_longest_s.max(s.row_longest_s);
    for s in samples.iter().filter(|s| (ms..=me + sample_every).contains(&s.t_s)) {
        r.max_waiting = r.max_waiting.max(waiting(s));
        r.longest_wait_s = r.longest_wait_s.max(longest(s));
        if waiting(s) > 0 {
            r.waiting_s += sample_every;
        }
    }
    r.ddl = ddl
        .iter()
        .map(|(sql, start, dur)| {
            // A statement waiting for its own metadata lock shows up just after it ends too.
            let window = *start..=start + dur + sample_every;
            let inside: Vec<&LockSample> = samples.iter().filter(|s| window.contains(&s.t_s)).collect();
            DdlWindow {
                sql: sql.clone(),
                start_s: *start,
                duration_s: *dur,
                max_waiting: inside.iter().map(|s| waiting(s)).max().unwrap_or(0),
                longest_wait_s: inside.iter().map(|s| longest(s)).fold(0.0, f64::max),
                lock_errors: events
                    .iter()
                    .filter(|e| window.contains(&e.sent_s) && matches!(e.error, Some(1205 | 1213)))
                    .count() as u64,
            }
        })
        .collect();
    let seconds = r.end_s.ceil().max(1.0) as usize;
    let mut buckets: Vec<Bucket> = (0..seconds).map(|t| Bucket { t_s: t as u32, ..Default::default() }).collect();
    let mut per_second: Vec<Vec<f64>> = vec![Vec::new(); seconds];
    for e in events {
        let i = (e.sent_s.max(0.0) as usize).min(seconds - 1);
        buckets[i].statements += 1;
        if e.error.is_some() || e.tool_error {
            buckets[i].errors += 1;
        }
        per_second[i].push(e.ms);
    }
    for (b, mut v) in buckets.iter_mut().zip(per_second) {
        b.p99_ms = percentiles(&mut v).p99;
    }
    for s in samples {
        let i = (s.t_s.max(0.0) as usize).min(seconds - 1);
        buckets[i].waiting = buckets[i].waiting.max(waiting(s));
    }
    r.timeline = buckets;
    r.samples = samples.to_vec();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_are_attributed_to_the_ddl_that_caused_them() {
        let mut r = LockReport { migration_start_s: 10.0, migration_end_s: 20.0, end_s: 25.0, ..Default::default() };
        let ev = |t: f64, ms: f64, error: Option<u16>| LoadEvent { sent_s: t, ms, error, tool_error: false };
        let events = vec![ev(5.0, 2.0, None), ev(9.0, 3.0, None), ev(12.0, 4000.0, None), ev(13.0, 50.0, Some(1205))];
        let sample = |t: f64, mdl: u32, longest: f64| LockSample {
            t_s: t,
            mdl_waiting: mdl,
            mdl_longest_s: longest,
            row_waiting: 0,
            row_longest_s: 0.0,
        };
        let samples = vec![sample(8.0, 0, 0.0), sample(12.5, 3, 2.0), sample(14.0, 5, 3.5), sample(19.0, 0, 0.0)];
        let ddl = vec![
            ("ALTER TABLE orders MODIFY total DECIMAL(14,2)".to_owned(), 11.0, 4.0),
            ("ALTER TABLE customers ADD COLUMN x INT".to_owned(), 17.0, 0.1),
        ];
        summarize(&mut r, &events, &samples, &ddl, 0.5, 120.0);
        assert_eq!((r.max_waiting, r.longest_wait_s, r.waiting_s), (5, 3.5, 1.0));
        assert_eq!(r.statements_during, 2);
        assert_eq!(r.errors_during.lock_wait_timeouts, 1);
        assert_eq!(r.latency_before.p99, 3.0);
        assert_eq!((r.ddl[0].max_waiting, r.ddl[0].lock_errors), (5, 1));
        assert_eq!(r.ddl[1].max_waiting, 0);
        assert_eq!(r.timeline.len(), 25);
        assert_eq!((r.timeline[12].statements, r.timeline[12].waiting), (1, 3));
        assert!(r.headline().starts_with("up to 5 sessions waited"));
        assert_eq!(r.ddl_end_s, 17.1);
        assert_eq!(r.traffic_ended_s, Some(13.0), "the last statement was due before the last DDL ended");
    }

    #[test]
    fn waits_are_timed_from_first_sight() {
        let mut w = Waits::default();
        assert_eq!(w.update(10.0, Some("7"), false), (1, 0.0));
        assert_eq!(w.update(10.5, Some("7,9"), false), (2, 0.5));
        assert_eq!(w.update(12.0, Some("9"), false), (1, 1.5), "7 stopped waiting; 9 since 10.5");
        assert_eq!(w.update(12.5, None, false), (0, 0.0));
        assert_eq!(w.update(13.0, Some("9"), false), (1, 0.0), "a new wait starts again");
        assert_eq!(w.update(13.0, Some("4"), true).0, 1, "row waits are tracked separately");
        assert_eq!(w.update(14.0, Some("9"), false), (1, 1.0));
    }
}
