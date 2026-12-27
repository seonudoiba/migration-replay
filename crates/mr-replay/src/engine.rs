//! Reading a traffic file and running it against two shadows.
//!
//! Every captured session gets one worker thread per shadow, so A and B run independently and a session that waits for
//! a lock does not stop the others. The coordinator (the calling thread) reads the traffic, sends each statement to its
//! session's two workers, and compares the answers as they arrive.
//!
//! * `lockstep`: statements are sent in global capture order, each after the previous one finished on both shadows.
//!   A statement still running after [`ReplayOptions::stall`] is taken to be waiting for a lock held by another
//!   session (as it was in production), and the replay moves on; its session's later statements queue behind it.
//! * `sessions`: statements start at their captured offsets (scaled by `speed`). Realistic concurrency; A and B can
//!   see different interleavings.
//! * `max`: as fast as possible, sessions concurrent.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use mr_traffic::{Record, TrafficReader, Value as TrafficValue};
use mysql::Value;

use crate::analysis::{Analysis, analyze};
use crate::compare::compare;
use crate::gtid::GtidSet;
use crate::outcome::Outcome;
use crate::session::{Op, ShadowSession, Target};
use crate::summary::{Collector, Counts, RunSummary, Sample};
use crate::{ReplayError, Result};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Lockstep,
    Sessions { speed: f64 },
    Max,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Lockstep => "lockstep",
            Mode::Sessions { .. } => "sessions",
            Mode::Max => "max",
        }
    }
}

/// Which captured statements the snapshot already contains.
#[derive(Debug, Clone)]
pub enum Cut {
    None,
    /// Skip statements that started before this Unix time (ns): approximate, for log-based captures.
    Time {
        before_ns: i64,
    },
    /// Skip transactions whose commit GTID is in the set: exact, for captures that record commits.
    Gtid(GtidSet),
}

#[derive(Debug, Clone)]
pub struct ReplayOptions {
    pub mode: Mode,
    pub reads_only: bool,
    pub cut: Cut,
    pub max_statements: Option<u64>,
    pub sysdate_is_now: bool,
    /// Replay SHOW and catalog queries too.
    pub include_catalog: bool,
    /// Lockstep: how long a statement may run before the replay moves on without it.
    pub stall: Duration,
}

/// One unit of work for a session.
pub(crate) struct Item {
    pub(crate) sid: u32,
    pub(crate) seq: u32,
    pub(crate) t: u64,
    pub(crate) op: Op,
    /// Statements are compared; session steps (connect, USE, close) are only applied.
    pub(crate) stmt: Option<(String, Analysis, bool)>,
}

pub(crate) enum Msg {
    Item(Item),
    End(u32),
}

/// Statements sent but not yet compared, at most (max mode), to bound memory.
const MAX_IN_FLIGHT: usize = 10_000;
/// Sessions mode: how far ahead of its start time a statement is handed to its workers.
pub(crate) const LOOKAHEAD: Duration = Duration::from_millis(200);

fn to_value(v: &TrafficValue) -> Value {
    match v {
        TrafficValue::Null => Value::NULL,
        TrafficValue::Int(i) => Value::Int(*i),
        TrafficValue::UInt(u) => Value::UInt(*u),
        TrafficValue::Double(f) => Value::Double(*f),
        TrafficValue::Decimal(s) | TrafficValue::Text(s) | TrafficValue::DateTime(s) => {
            Value::Bytes(s.clone().into_bytes())
        }
        TrafficValue::Bytes(b) => Value::Bytes(b.clone()),
    }
}

/// A prepared statement's text with its parameters written in, so it can be run as text (for EXPLAIN).
fn inline_params(sql: &str, params: &[Value]) -> String {
    let tokens = sql_rewrite::tokenize(sql, sql_rewrite::Dialect::MySql);
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut pos = 0;
    let mut values = params.iter();
    for t in tokens.iter().filter(|t| t.kind == sql_rewrite::TokenKind::Placeholder) {
        let Some(v) = values.next() else { break };
        out.push_str(&sql[pos..t.start]);
        out.push_str(&v.as_sql(false));
        pos = t.end;
    }
    out.push_str(&sql[pos..]);
    out
}

/// Transactions to skip under a GTID cut: (session, seq) of every statement before a commit the snapshot holds.
fn gtid_skips<R: Read + Seek>(reader: &mut TrafficReader<R>, set: &GtidSet) -> Result<HashSet<(u32, u32)>> {
    let mut pending: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut skip = HashSet::new();
    for rec in reader.records() {
        match rec? {
            Record::Query { sid, seq, .. } | Record::Execute { sid, seq, .. } => {
                pending.entry(sid).or_default().push(seq)
            }
            Record::Commit { sid, gtid, .. } => {
                let seqs = pending.remove(&sid).unwrap_or_default();
                if gtid.as_deref().is_some_and(|g| set.contains(g)) {
                    skip.extend(seqs.into_iter().map(|s| (sid, s)));
                }
            }
            _ => {}
        }
    }
    Ok(skip)
}

/// Turns records into work items, applying the cut and filters.
pub(crate) struct Planner {
    started_at: i64,
    opts: ReplayOptions,
    gtid_skip: HashSet<(u32, u32)>,
    prepared: HashMap<(u32, u32), String>,
    budget: Option<u64>,
}

impl Planner {
    pub(crate) fn new<R: Read + Seek>(reader: &mut TrafficReader<R>, opts: &ReplayOptions) -> Result<Planner> {
        let gtid_skip = match &opts.cut {
            Cut::Gtid(set) => gtid_skips(reader, set)?,
            _ => HashSet::new(),
        };
        Ok(Planner {
            started_at: reader.header().started_at,
            opts: opts.clone(),
            gtid_skip,
            prepared: HashMap::new(),
            budget: opts.max_statements,
        })
    }

    fn timestamp(&self, t: u64, an: &Analysis) -> Option<f64> {
        (an.uses_time || an.kind.is_write()).then(|| (self.started_at as f64 + t as f64) / 1e9)
    }

    fn skip(&self, counts: &mut Counts, sid: u32, seq: u32, t: u64, an: &Analysis) -> bool {
        let before = match &self.opts.cut {
            Cut::None => false,
            Cut::Time { before_ns } => self.started_at.saturating_add(t as i64) < *before_ns,
            Cut::Gtid(_) => self.gtid_skip.contains(&(sid, seq)),
        };
        if before {
            counts.skipped_before_snapshot += 1;
            return true;
        }
        if an.excluded && !self.opts.include_catalog {
            counts.excluded += 1;
            return true;
        }
        if self.opts.reads_only && an.kind.is_write() {
            counts.skipped_reads_only += 1;
            return true;
        }
        false
    }

    /// The item for a record, or a session end, or nothing. Returns Err(()) when the statement budget is used up.
    pub(crate) fn plan(&mut self, rec: Record, counts: &mut Counts) -> std::result::Result<Option<Msg>, ()> {
        let msg = match rec {
            Record::SessionStart { sid, t, db, vars, .. } => {
                counts.sessions += 1;
                Msg::Item(Item { sid, seq: 0, t, op: Op::Start { db, vars }, stmt: None })
            }
            Record::SessionEnd { sid, .. } => Msg::End(sid),
            Record::InitDb { sid, seq, t, db } => Msg::Item(Item { sid, seq, t, op: Op::InitDb { db }, stmt: None }),
            Record::Close { sid, seq, stmt } => {
                self.prepared.remove(&(sid, stmt));
                Msg::Item(Item { sid, seq, t: 0, op: Op::Close { stmt }, stmt: None })
            }
            Record::Prepare { sid, seq, t, stmt, sql } => {
                // Always prepared (later executions need it), and compared: a failed PREPARE on B is a divergence.
                counts.statements += 1;
                self.prepared.insert((sid, stmt), sql.clone());
                let an = analyze(&sql, self.opts.sysdate_is_now);
                Msg::Item(Item { sid, seq, t, op: Op::Prepare { stmt, sql: sql.clone() }, stmt: Some((sql, an, true)) })
            }
            Record::Query { sid, seq, t, sql, .. } => {
                counts.statements += 1;
                let an = analyze(&sql, self.opts.sysdate_is_now);
                if self.skip(counts, sid, seq, t, &an) {
                    return Ok(None);
                }
                if self.budget.is_some_and(|b| b == 0) {
                    return Err(());
                }
                self.budget = self.budget.map(|b| b - 1);
                let timestamp = self.timestamp(t, &an);
                Msg::Item(Item {
                    sid,
                    seq,
                    t,
                    op: Op::Query { sql: sql.clone(), timestamp },
                    stmt: Some((sql, an, false)),
                })
            }
            Record::Execute { sid, seq, t, stmt, params, .. } => {
                counts.statements += 1;
                let sql = self.prepared.get(&(sid, stmt)).cloned().unwrap_or_default();
                let an = analyze(&sql, self.opts.sysdate_is_now);
                if self.skip(counts, sid, seq, t, &an) {
                    return Ok(None);
                }
                if self.budget.is_some_and(|b| b == 0) {
                    return Err(());
                }
                self.budget = self.budget.map(|b| b - 1);
                let timestamp = self.timestamp(t, &an);
                let params = params.iter().map(to_value).collect();
                Msg::Item(Item {
                    sid,
                    seq,
                    t,
                    op: Op::Execute { stmt, params, timestamp },
                    stmt: Some((sql, an, false)),
                })
            }
            Record::Header(_) | Record::Commit { .. } | Record::Fingerprints { .. } | Record::Index { .. } => {
                return Ok(None);
            }
        };
        Ok(Some(msg))
    }
}

/// Progress callback: counts so far.
pub type Progress<'a> = &'a mut dyn FnMut(&Counts);

/// Replay the traffic against A and B. Divergences are written to `log` (JSON lines) when given.
pub fn replay<R: Read + Seek>(
    reader: &mut TrafficReader<R>,
    a: Target,
    b: Target,
    opts: &ReplayOptions,
    log: Option<Box<dyn std::io::Write + Send>>,
    progress: Progress<'_>,
) -> Result<RunSummary> {
    let start = Instant::now();
    let mut planner = Planner::new(reader, opts)?;
    let mut c = Coordinator::new(a, b, opts.mode, opts.stall, Collector::new(log));
    let mut last_report = Instant::now();
    for rec in reader.records() {
        let msg = match planner.plan(rec?, &mut c.collector.counts) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(()) => break,
        };
        match msg {
            Msg::End(sid) => {
                c.sessions.remove(&sid);
            }
            Msg::Item(item) => c.dispatch(item)?,
        }
        if last_report.elapsed() > Duration::from_secs(2) {
            progress(&c.collector.counts);
            last_report = Instant::now();
        }
    }
    c.finish()?;
    progress(&c.collector.counts);
    Ok(c.collector.finish(opts.mode.name(), start.elapsed().as_secs_f64()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    A,
    B,
}

pub(crate) struct Job {
    pub(crate) id: u64,
    pub(crate) op: Op,
    pub(crate) due: Option<Instant>,
    /// Report the outcome (statements); session steps are applied silently.
    pub(crate) report: bool,
}

/// A finished job: its id, the shadow, the answer, and how long the shadow took (ms).
pub(crate) type Done = (u64, Side, Outcome, f64);

/// A captured session's two workers.
struct SessionWorkers {
    a: mpsc::Sender<Job>,
    b: mpsc::Sender<Job>,
}

pub(crate) fn spawn_worker(target: Target, done: mpsc::Sender<Done>, side: Side) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::spawn(move || {
        let mut session = ShadowSession::new(target);
        for job in rx {
            if let Some(wait) = job.due.and_then(|due| due.checked_duration_since(Instant::now())) {
                std::thread::sleep(wait);
            }
            let started = Instant::now();
            let outcome = session.apply(&job.op);
            let ms = started.elapsed().as_secs_f64() * 1e3;
            if job.report && done.send((job.id, side, outcome, ms)).is_err() {
                break;
            }
        }
    });
    tx
}

struct Pending {
    item: Item,
    a: Option<(Outcome, f64)>,
    b: Option<(Outcome, f64)>,
    /// The session's database when the statement was sent.
    db: Option<String>,
}

struct Coordinator {
    a: Target,
    b: Target,
    mode: Mode,
    stall: Duration,
    collector: Collector,
    sessions: HashMap<u32, SessionWorkers>,
    /// Each session's current database, for EXPLAIN.
    dbs: HashMap<u32, Option<String>>,
    pending: HashMap<u64, Pending>,
    done_tx: mpsc::Sender<Done>,
    done_rx: mpsc::Receiver<Done>,
    next_id: u64,
    /// Moving average of how long a statement takes on both shadows.
    latency: Duration,
    start: Instant,
    first_t: Option<u64>,
}

impl Coordinator {
    fn new(a: Target, b: Target, mode: Mode, stall: Duration, collector: Collector) -> Self {
        let (done_tx, done_rx) = mpsc::channel();
        Coordinator {
            a,
            b,
            mode,
            stall,
            collector,
            sessions: HashMap::new(),
            dbs: HashMap::new(),
            pending: HashMap::new(),
            done_tx,
            done_rx,
            next_id: 0,
            latency: Duration::ZERO,
            start: Instant::now(),
            first_t: None,
        }
    }

    fn gone() -> ReplayError {
        ReplayError::Worker("a session worker stopped unexpectedly".into())
    }

    /// Take one finished answer; compare once both sides are in.
    fn take(&mut self, (id, side, outcome, ms): Done) {
        let Some(p) = self.pending.get_mut(&id) else { return };
        match side {
            Side::A => p.a = Some((outcome, ms)),
            Side::B => p.b = Some((outcome, ms)),
        }
        if p.a.is_some() && p.b.is_some() {
            let p = self.pending.remove(&id).expect("present");
            let ((oa, ms_a), (ob, ms_b)) = (p.a.expect("a"), p.b.expect("b"));
            if let Some((sql, an, prepare)) = p.item.stmt {
                let class = compare(&an, prepare, &oa, &ob);
                if !prepare && oa.is_answer() && ob.is_answer() {
                    let (op, db) = (&p.item.op, p.db);
                    let rep = || {
                        let text = match op {
                            Op::Query { sql, .. } => sql.clone(),
                            Op::Execute { params, .. } => inline_params(&sql, params),
                            _ => return None,
                        };
                        Some(mr_perf::Representative { sql: text, db, b_ms: ms_b })
                    };
                    self.collector.latency(&an, ms_a, ms_b, rep);
                }
                let sample = Sample { sid: p.item.sid, seq: p.item.seq, t: p.item.t, sql, a: oa, b: ob };
                self.collector.statement(&an, sample, class);
            }
        }
    }

    /// Take answers until `deadline`, or until `id` is compared if given.
    fn drain_until(&mut self, deadline: Instant, id: Option<u64>) -> Result<()> {
        loop {
            if id.is_some_and(|id| !self.pending.contains_key(&id)) {
                return Ok(());
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { return Ok(()) };
            match self.done_rx.recv_timeout(left) {
                Ok(d) => self.take(d),
                Err(RecvTimeoutError::Timeout) => return Ok(()),
                Err(RecvTimeoutError::Disconnected) => return Err(Self::gone()),
            }
        }
    }

    fn dispatch(&mut self, item: Item) -> Result<()> {
        let t0 = *self.first_t.get_or_insert(item.t);
        let due = match self.mode {
            Mode::Sessions { speed } if speed > 0.0 => {
                let due = self.start + Duration::from_secs_f64(item.t.saturating_sub(t0) as f64 / 1e9 / speed);
                // Do not read far ahead: answers are compared meanwhile.
                self.drain_until(due.checked_sub(LOOKAHEAD).unwrap_or(due), None)?;
                Some(due)
            }
            _ => None,
        };
        if self.mode == Mode::Max {
            while self.pending.len() >= MAX_IN_FLIGHT {
                let d = self.done_rx.recv().map_err(|_| Self::gone())?;
                self.take(d);
            }
            while let Ok(d) = self.done_rx.try_recv() {
                self.take(d);
            }
        }

        let id = self.next_id;
        self.next_id += 1;
        // Session starts are waited for too, so a slow connect is not mistaken for a lock wait.
        let report = item.stmt.is_some() || matches!(item.op, Op::Start { .. });
        match &item.op {
            Op::Start { db, .. } => {
                self.dbs.insert(item.sid, db.clone());
            }
            Op::InitDb { db } => {
                self.dbs.insert(item.sid, Some(db.clone()));
            }
            _ => {}
        }
        let db = self.dbs.get(&item.sid).cloned().flatten();
        let (a, b, done) = (&self.a, &self.b, &self.done_tx);
        let w = self.sessions.entry(item.sid).or_insert_with(|| SessionWorkers {
            a: spawn_worker(a.clone(), done.clone(), Side::A),
            b: spawn_worker(b.clone(), done.clone(), Side::B),
        });
        w.a.send(Job { id, op: item.op.clone(), due, report }).map_err(|_| Self::gone())?;
        w.b.send(Job { id, op: item.op.clone(), due, report }).map_err(|_| Self::gone())?;
        if report {
            self.pending.insert(id, Pending { item, a: None, b: None, db });
            if self.mode == Mode::Lockstep {
                // A slow link is not a lock wait: allow a few typical round trips beyond the configured stall.
                let wait = self.stall.max(self.latency.mul_f64(4.0));
                let sent = Instant::now();
                self.drain_until(sent + wait, Some(id))?;
                if !self.pending.contains_key(&id) {
                    // Typical latency, from statements that finished without stalling.
                    self.latency = self.latency.mul_f64(0.9) + sent.elapsed().mul_f64(0.1);
                }
            }
        }
        Ok(())
    }

    /// Close every session and wait for all answers.
    fn finish(&mut self) -> Result<()> {
        self.sessions.clear();
        while !self.pending.is_empty() {
            let d = self.done_rx.recv().map_err(|_| Self::gone())?;
            self.take(d);
        }
        Ok(())
    }
}
