//! Statistics over a traffic file, for `mreplay inspect`.

use std::collections::{BTreeMap, HashMap, HashSet};

use sql_rewrite::{Dialect, fingerprint, fingerprint_hash, statement_kind};

use crate::{Record, ResultSummary};

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct FingerprintStat {
    pub hash: String,
    pub text: String,
    pub count: u64,
    /// Sum of captured durations, in microseconds (0 when the source records none).
    pub total_us: u64,
    pub writes: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TrafficStats {
    pub sessions: u64,
    /// Sessions whose connect happened before the capture began (user unknown).
    pub sessions_without_connect: u64,
    /// `Query` plus `Execute` records.
    pub statements: u64,
    pub queries: u64,
    pub executes: u64,
    pub prepares: u64,
    pub init_dbs: u64,
    pub writes: u64,
    pub errors: u64,
    pub first_t: Option<u64>,
    pub last_t: Option<u64>,
    pub users: BTreeMap<String, u64>,
    pub databases: BTreeMap<String, u64>,
    pub fingerprints: Vec<FingerprintStat>,
}

impl TrafficStats {
    /// Share of statements that write, 0–1.
    pub fn write_share(&self) -> f64 {
        if self.statements == 0 { 0.0 } else { self.writes as f64 / self.statements as f64 }
    }

    /// Time between the first and last timed record, in nanoseconds.
    pub fn span_ns(&self) -> u64 {
        match (self.first_t, self.last_t) {
            (Some(a), Some(b)) => b.saturating_sub(a),
            _ => 0,
        }
    }
}

/// Accumulates statistics one record at a time.
pub struct StatsBuilder {
    dialect: Dialect,
    stats: TrafficStats,
    fps: HashMap<u64, FingerprintStat>,
    prepared: HashMap<(u32, u32), String>,
    session_user: HashMap<u32, String>,
    session_db: HashMap<u32, Option<String>>,
    seen_sessions: HashSet<u32>,
}

impl StatsBuilder {
    pub fn new(dialect: Dialect) -> Self {
        StatsBuilder {
            dialect,
            stats: TrafficStats::default(),
            fps: HashMap::new(),
            prepared: HashMap::new(),
            session_user: HashMap::new(),
            session_db: HashMap::new(),
            seen_sessions: HashSet::new(),
        }
    }

    pub fn add(&mut self, record: &Record) {
        if let Some(t) = record.t() {
            self.stats.first_t = Some(self.stats.first_t.map_or(t, |x| x.min(t)));
            self.stats.last_t = Some(self.stats.last_t.map_or(t, |x| x.max(t)));
        }
        match record {
            Record::SessionStart { sid, user, db, .. } => {
                if self.seen_sessions.insert(*sid) {
                    self.stats.sessions += 1;
                    if user.is_empty() {
                        self.stats.sessions_without_connect += 1;
                    }
                }
                self.session_user.insert(*sid, user.clone());
                self.session_db.insert(*sid, db.clone());
            }
            Record::InitDb { sid, db, .. } => {
                self.stats.init_dbs += 1;
                self.session_db.insert(*sid, Some(db.clone()));
            }
            Record::Prepare { sid, stmt, sql, .. } => {
                self.stats.prepares += 1;
                self.prepared.insert((*sid, *stmt), sql.clone());
            }
            Record::Query { sid, dur, sql, result, .. } => {
                self.stats.queries += 1;
                self.statement(*sid, sql, *dur, result);
            }
            Record::Execute { sid, stmt, dur, result, .. } => {
                self.stats.executes += 1;
                let sql = self.prepared.get(&(*sid, *stmt)).cloned().unwrap_or_default();
                self.statement(*sid, &sql, *dur, result);
            }
            Record::Close { sid, stmt, .. } => {
                self.prepared.remove(&(*sid, *stmt));
            }
            _ => {}
        }
    }

    fn statement(&mut self, sid: u32, sql: &str, dur: u64, result: &ResultSummary) {
        if self.seen_sessions.insert(sid) {
            // A statement with no SessionStart: count the session anyway.
            self.stats.sessions += 1;
            self.stats.sessions_without_connect += 1;
        }
        self.stats.statements += 1;
        let write = statement_kind(sql, self.dialect).is_write();
        if write {
            self.stats.writes += 1;
        }
        if matches!(result, ResultSummary::Error { .. }) {
            self.stats.errors += 1;
        }
        let user = self.session_user.get(&sid).map(String::as_str).filter(|u| !u.is_empty()).unwrap_or("(unknown)");
        bump(&mut self.stats.users, user);
        let db = self.session_db.get(&sid).and_then(|d| d.as_deref()).unwrap_or("(none)");
        bump(&mut self.stats.databases, db);

        let text = fingerprint(sql, self.dialect);
        let hash = fingerprint_hash(&text);
        let entry = self.fps.entry(hash).or_insert_with(|| FingerprintStat {
            hash: format!("{hash:016x}"),
            text,
            count: 0,
            total_us: 0,
            writes: write,
        });
        entry.count += 1;
        entry.total_us += dur;
    }

    /// Finish, with fingerprints sorted by count (most frequent first).
    pub fn finish(mut self) -> TrafficStats {
        let mut fps: Vec<FingerprintStat> = self.fps.into_values().collect();
        fps.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.text.cmp(&b.text)));
        self.stats.fingerprints = fps;
        self.stats
    }
}

/// Add one to the count for a key, allocating only the first time the key is seen.
fn bump(map: &mut BTreeMap<String, u64>, key: &str) {
    match map.get_mut(key) {
        Some(n) => *n += 1,
        None => {
            map.insert(key.to_owned(), 1);
        }
    }
}

impl TrafficStats {
    /// Compute statistics from records.
    pub fn from_records<'a>(dialect: Dialect, records: impl IntoIterator<Item = &'a Record>) -> Self {
        let mut b = StatsBuilder::new(dialect);
        for r in records {
            b.add(r);
        }
        b.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_sessions_statements_and_writes() {
        let recs = vec![
            Record::SessionStart {
                sid: 1,
                t: 0,
                user: "app".into(),
                db: Some("shop".into()),
                charset: 0,
                vars: vec![],
            },
            Record::Query {
                sid: 1,
                seq: 0,
                t: 10,
                dur: 5,
                sql: "SELECT * FROM t WHERE id = 1".into(),
                result: ResultSummary::Unknown,
            },
            Record::Query {
                sid: 1,
                seq: 1,
                t: 20,
                dur: 7,
                sql: "SELECT * FROM t WHERE id = 2".into(),
                result: ResultSummary::Unknown,
            },
            Record::Query {
                sid: 2,
                seq: 0,
                t: 30,
                dur: 1,
                sql: "UPDATE t SET a = 1".into(),
                result: ResultSummary::Unknown,
            },
            Record::SessionEnd { sid: 1, t: 40 },
        ];
        let s = TrafficStats::from_records(Dialect::MySql, &recs);
        assert_eq!(s.sessions, 2);
        assert_eq!(s.sessions_without_connect, 1);
        assert_eq!(s.statements, 3);
        assert_eq!(s.writes, 1);
        assert_eq!(s.span_ns(), 40);
        assert_eq!(s.fingerprints[0].count, 2);
        assert_eq!(s.fingerprints[0].total_us, 12);
        assert_eq!(s.databases["shop"], 2);
        assert_eq!(s.users["(unknown)"], 1);
    }
}
