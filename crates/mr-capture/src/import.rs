//! Turns capture events into a traffic file, with filters and session sampling.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;

use mr_traffic::{CaptureSource, Engine, FORMAT_VERSION, Header, Record, TrafficWriter};
use sql_rewrite::{Dialect, fingerprint, fingerprint_hash, statement_kind};

use crate::{CaptureError, CaptureEvent, Result};

/// What the traffic file's header says about the source.
#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub engine: Engine,
    pub server_version: String,
    pub source: CaptureSource,
    pub server_vars: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Drop every statement of sessions logged in as these users (replication, monitoring).
    pub exclude_users: Vec<String>,
    /// Keep only statements run while one of these databases is the default. Empty: all.
    pub include_dbs: Vec<String>,
    /// Drop statements with these fingerprints: SQL text (fingerprinted first) or a 16-digit hex hash.
    pub exclude_fingerprints: Vec<String>,
    /// Stop after this many statements.
    pub max_statements: Option<u64>,
    /// Stop at events this long after the first one.
    pub duration_ns: Option<u64>,
    /// Share of sessions kept whole, 0–1. Sessions are kept or dropped entirely, never statement by statement,
    /// so transactions stay intact.
    pub sample_sessions: f64,
    /// With sampling, still keep the writes of sessions that were not sampled, so the database state stays the
    /// same as production's.
    pub all_writes: bool,
    /// Seed for the sampling decision, so a re-import makes the same choice.
    pub seed: u64,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions {
            exclude_users: Vec::new(),
            include_dbs: Vec::new(),
            exclude_fingerprints: Vec::new(),
            max_statements: None,
            duration_ns: None,
            sample_sessions: 1.0,
            all_writes: false,
            seed: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub events_read: u64,
    pub statements_written: u64,
    pub sessions_written: u64,
    pub filtered_user: u64,
    pub filtered_db: u64,
    pub filtered_fingerprint: u64,
    pub filtered_sampling: u64,
    /// Writes kept from unsampled sessions because of `all_writes`.
    pub kept_writes_unsampled: u64,
    pub fingerprints: u64,
    /// Why the import stopped before the end of its input, if it did.
    pub stopped_early: Option<String>,
}

struct Session {
    sid: u32,
    user: String,
    db: Option<String>,
    /// The database the replayer will be in: what the last written SessionStart / InitDb said.
    emitted_db: Option<String>,
    started: bool,
    seq: u32,
    sampled: bool,
}

pub struct Importer {
    opts: ImportOptions,
    dialect: Dialect,
    excluded_fps: HashSet<u64>,
    excluded_users: HashSet<String>,
    sessions: HashMap<u64, Session>,
    next_sid: u32,
    started_at: i64,
    fps_seen: HashSet<u64>,
    fps_pending: Vec<(u64, String)>,
    report: ImportReport,
}

const FINGERPRINT_FLUSH: usize = 256;

impl Importer {
    pub fn new(opts: ImportOptions, dialect: Dialect) -> Self {
        let excluded_fps = opts
            .exclude_fingerprints
            .iter()
            .flat_map(|f| {
                let mut v = vec![fingerprint_hash(&fingerprint(f, dialect))];
                if f.len() == 16
                    && let Ok(h) = u64::from_str_radix(f, 16)
                {
                    v.push(h);
                }
                v
            })
            .collect();
        let excluded_users = opts.exclude_users.iter().cloned().collect();
        Importer {
            opts,
            dialect,
            excluded_fps,
            excluded_users,
            sessions: HashMap::new(),
            next_sid: 0,
            started_at: 0,
            fps_seen: HashSet::new(),
            fps_pending: Vec::new(),
            report: ImportReport::default(),
        }
    }

    /// Read every event and write the traffic file. `info` is called after the first event is read, so a source
    /// that learns the server version from its banner can report it.
    pub fn run<I, W, F>(mut self, events: &mut I, info: F, out: W) -> Result<(ImportReport, W)>
    where
        I: Iterator<Item = Result<CaptureEvent>>,
        W: Write,
        F: FnOnce(&I) -> SourceInfo,
    {
        let first = match events.next() {
            Some(e) => e?,
            None => return Err(CaptureError::Empty),
        };
        let info = info(events);
        self.started_at = first.t_ns();
        let mut w = TrafficWriter::new(out)?;
        w.write(&Record::Header(Header {
            version: FORMAT_VERSION,
            engine: info.engine,
            server_version: info.server_version,
            source: info.source,
            started_at: self.started_at,
            snapshot_ref: None,
            server_vars: info.server_vars,
        }))?;

        let mut next = Some(Ok(first));
        while let Some(ev) = next {
            let ev = ev?;
            self.report.events_read += 1;
            if let Some(d) = self.opts.duration_ns
                && ev.t_ns().saturating_sub(self.started_at) as u64 > d
            {
                self.report.stopped_early = Some("duration reached".into());
                break;
            }
            if let Some(max) = self.opts.max_statements
                && self.report.statements_written >= max
            {
                self.report.stopped_early = Some("max statements reached".into());
                break;
            }
            self.event(ev, &mut w)?;
            next = events.next();
        }

        self.flush_fingerprints(&mut w, true)?;
        let out = w.finish()?;
        self.report.fingerprints = self.fps_seen.len() as u64;
        Ok((self.report, out))
    }

    fn rel(&self, t_ns: i64) -> u64 {
        t_ns.saturating_sub(self.started_at).max(0) as u64
    }

    fn new_session(&mut self, thread: u64, t_ns: i64, user: String, db: Option<String>) -> Session {
        let sid = self.next_sid;
        self.next_sid += 1;
        let sampled = self.opts.sample_sessions >= 1.0 || {
            let mut key = [0u8; 24];
            key[..8].copy_from_slice(&self.opts.seed.to_le_bytes());
            key[8..16].copy_from_slice(&thread.to_le_bytes());
            key[16..].copy_from_slice(&t_ns.to_le_bytes());
            let h = xxhash_rust::xxh3::xxh3_64(&key);
            (h as f64 / u64::MAX as f64) < self.opts.sample_sessions
        };
        Session { sid, user, db, emitted_db: None, started: false, seq: 0, sampled }
    }

    fn event<W: Write>(&mut self, ev: CaptureEvent, w: &mut TrafficWriter<W>) -> Result<()> {
        match ev {
            CaptureEvent::Connect { thread, t_ns, user, db } => {
                if let Some(old) = self.sessions.remove(&thread)
                    && old.started
                {
                    w.write(&Record::SessionEnd { sid: old.sid, t: self.rel(t_ns) })?;
                }
                let s = self.new_session(thread, t_ns, user, db);
                self.sessions.insert(thread, s);
            }
            CaptureEvent::Quit { thread, t_ns } => {
                if let Some(s) = self.sessions.remove(&thread)
                    && s.started
                {
                    w.write(&Record::SessionEnd { sid: s.sid, t: self.rel(t_ns) })?;
                }
            }
            CaptureEvent::InitDb { thread, t_ns, db } => {
                // Takes effect for the next written statement; see `write_query`.
                if !self.sessions.contains_key(&thread) {
                    let s = self.new_session(thread, t_ns, String::new(), None);
                    self.sessions.insert(thread, s);
                }
                if let Some(s) = self.sessions.get_mut(&thread) {
                    s.db = Some(db);
                }
            }
            CaptureEvent::Query { thread, t_ns, dur_us, sql, result, user } => {
                if !self.sessions.contains_key(&thread) {
                    let s = self.new_session(thread, t_ns, String::new(), None);
                    self.sessions.insert(thread, s);
                }
                let t = self.rel(t_ns);
                let dialect = self.dialect;
                let fp = fingerprint(&sql, dialect);
                let hash = fingerprint_hash(&fp);
                let s = self.sessions.get_mut(&thread).expect("inserted above");
                if s.user.is_empty()
                    && let Some(u) = user
                {
                    s.user = u;
                }

                if self.excluded_users.contains(&s.user) {
                    self.report.filtered_user += 1;
                    return Ok(());
                }
                if !self.opts.include_dbs.is_empty()
                    && !s.db.as_ref().is_some_and(|d| self.opts.include_dbs.contains(d))
                {
                    self.report.filtered_db += 1;
                    return Ok(());
                }
                if self.excluded_fps.contains(&hash) {
                    self.report.filtered_fingerprint += 1;
                    return Ok(());
                }
                if !s.sampled {
                    if self.opts.all_writes && statement_kind(&sql, dialect).is_write() {
                        self.report.kept_writes_unsampled += 1;
                    } else {
                        self.report.filtered_sampling += 1;
                        return Ok(());
                    }
                }

                if !s.started {
                    s.started = true;
                    s.emitted_db = s.db.clone();
                    w.write(&Record::SessionStart {
                        sid: s.sid,
                        t,
                        user: s.user.clone(),
                        db: s.db.clone(),
                        charset: 0,
                        vars: Vec::new(),
                    })?;
                    self.report.sessions_written += 1;
                } else if s.emitted_db != s.db
                    && let Some(db) = s.db.clone()
                {
                    w.write(&Record::InitDb { sid: s.sid, seq: s.seq, t, db })?;
                    s.seq += 1;
                    s.emitted_db = s.db.clone();
                }
                w.write(&Record::Query { sid: s.sid, seq: s.seq, t, dur: dur_us, sql, result })?;
                s.seq += 1;
                self.report.statements_written += 1;

                if self.fps_seen.insert(hash) {
                    self.fps_pending.push((hash, fp));
                }
                self.flush_fingerprints(w, false)?;
            }
        }
        Ok(())
    }

    fn flush_fingerprints<W: Write>(&mut self, w: &mut TrafficWriter<W>, force: bool) -> Result<()> {
        if self.fps_pending.is_empty() || (!force && self.fps_pending.len() < FINGERPRINT_FLUSH) {
            return Ok(());
        }
        let table = std::mem::take(&mut self.fps_pending);
        w.write(&Record::Fingerprints { table })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_traffic::{ResultSummary, TrafficReader};
    use std::io::Cursor;

    fn q(thread: u64, t_ns: i64, sql: &str) -> CaptureEvent {
        CaptureEvent::Query { thread, t_ns, dur_us: 0, sql: sql.into(), result: ResultSummary::Unknown, user: None }
    }

    fn import(events: Vec<CaptureEvent>, opts: ImportOptions) -> (ImportReport, Vec<Record>) {
        let mut it = events.into_iter().map(Ok);
        let info = |_: &_| SourceInfo {
            engine: Engine::MySql,
            server_version: "8.0.40".into(),
            source: CaptureSource::GeneralLog,
            server_vars: BTreeMap::new(),
        };
        let (report, bytes) = Importer::new(opts, Dialect::MySql).run(&mut it, info, Vec::new()).unwrap();
        let mut r = TrafficReader::open(Cursor::new(bytes)).unwrap();
        let recs = r.records().map(|x| x.unwrap()).collect();
        (report, recs)
    }

    fn base() -> Vec<CaptureEvent> {
        vec![
            CaptureEvent::Connect { thread: 1, t_ns: 1_000, user: "app".into(), db: Some("shop".into()) },
            q(1, 2_000, "SELECT * FROM orders WHERE id = 1"),
            CaptureEvent::InitDb { thread: 1, t_ns: 3_000, db: "reports".into() },
            q(1, 4_000, "UPDATE totals SET n = n + 1"),
            CaptureEvent::Connect { thread: 2, t_ns: 5_000, user: "monitor".into(), db: None },
            q(2, 6_000, "SELECT 1"),
            q(3, 7_000, "SELECT * FROM orders WHERE id = 2"),
            CaptureEvent::Quit { thread: 1, t_ns: 8_000 },
        ]
    }

    #[test]
    fn writes_sessions_queries_and_db_changes() {
        let (rep, recs) = import(base(), ImportOptions { exclude_users: vec!["monitor".into()], ..Default::default() });
        assert_eq!(rep.statements_written, 3);
        assert_eq!(rep.filtered_user, 1);
        assert_eq!(rep.sessions_written, 2);
        let kinds: Vec<&str> = recs
            .iter()
            .map(|r| match r {
                Record::SessionStart { .. } => "start",
                Record::InitDb { .. } => "initdb",
                Record::Query { .. } => "query",
                Record::SessionEnd { .. } => "end",
                Record::Fingerprints { .. } => "fps",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["start", "query", "initdb", "query", "start", "query", "end", "fps"]);
        assert!(
            matches!(&recs[0], Record::SessionStart { t: 1_000, user, db: Some(db), .. } if user == "app" && db == "shop")
        );
        assert!(matches!(&recs[4], Record::SessionStart { user, .. } if user.is_empty()));
        match recs.last().unwrap() {
            Record::Fingerprints { table } => assert_eq!(table.len(), 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn include_db_and_fingerprint_filters() {
        let (rep, _) = import(
            base(),
            ImportOptions {
                include_dbs: vec!["shop".into()],
                exclude_fingerprints: vec!["select * from orders where id = 99".into()],
                ..Default::default()
            },
        );
        // thread 1 SELECT is shop but excluded by fingerprint; UPDATE is in reports; thread 2/3 have no db.
        assert_eq!(rep.statements_written, 0);
        assert_eq!(rep.filtered_fingerprint, 1);
        assert_eq!(rep.filtered_db, 3);
    }

    #[test]
    fn max_statements_and_duration_stop_early() {
        let (rep, _) = import(base(), ImportOptions { max_statements: Some(2), ..Default::default() });
        assert_eq!(rep.statements_written, 2);
        assert_eq!(rep.stopped_early.as_deref(), Some("max statements reached"));
        let (rep, _) = import(base(), ImportOptions { duration_ns: Some(3_500), ..Default::default() });
        assert_eq!(rep.statements_written, 2);
        assert_eq!(rep.stopped_early.as_deref(), Some("duration reached"));
    }

    #[test]
    fn sampling_keeps_whole_sessions_and_optionally_writes() {
        let mut evs = Vec::new();
        for thread in 0..400u64 {
            let t = thread as i64 * 10;
            evs.push(CaptureEvent::Connect { thread, t_ns: t, user: "app".into(), db: Some("shop".into()) });
            evs.push(q(thread, t + 1, "SELECT * FROM t WHERE id = 1"));
            evs.push(q(thread, t + 2, "INSERT INTO t VALUES (1)"));
            evs.push(CaptureEvent::Quit { thread, t_ns: t + 3 });
        }
        let (rep, recs) = import(evs.clone(), ImportOptions { sample_sessions: 0.25, seed: 7, ..Default::default() });
        let kept = rep.sessions_written;
        assert!((60..=140).contains(&kept), "kept {kept} of 400");
        assert_eq!(rep.statements_written, kept * 2, "sessions are whole");
        let starts = recs.iter().filter(|r| matches!(r, Record::SessionStart { .. })).count() as u64;
        assert_eq!(starts, kept);

        let (rep2, _) =
            import(evs, ImportOptions { sample_sessions: 0.25, seed: 7, all_writes: true, ..Default::default() });
        assert_eq!(rep2.statements_written, kept * 2 + (400 - kept));
        assert_eq!(rep2.kept_writes_unsampled, 400 - kept);
    }

    #[test]
    fn empty_input_is_an_error() {
        let mut it = std::iter::empty();
        let info = |_: &_| unreachable!();
        let r = Importer::new(ImportOptions::default(), Dialect::MySql).run(&mut it, info, Vec::new());
        assert!(matches!(r, Err(CaptureError::Empty)));
    }
}
