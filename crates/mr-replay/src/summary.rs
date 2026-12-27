//! Collecting results: counts, divergences grouped by fingerprint and class, and samples.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;

use serde::{Deserialize, Serialize};
use sql_rewrite::{Dialect, tables};

use crate::analysis::Analysis;
use crate::compare::{Class, Severity};
use crate::outcome::Outcome;

const SAMPLES_PER_GROUP: usize = 3;
/// At most this many divergences go to divergences.jsonl; the groups still count them all.
const MAX_LOGGED: u64 = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sample {
    pub sid: u32,
    pub seq: u32,
    /// Nanoseconds since the capture started.
    pub t: u64,
    pub sql: String,
    pub a: Outcome,
    pub b: Outcome,
}

/// An earlier divergent write that may explain a group: the group's statements touch a table that write changed
/// differently on A and B (directly, or through writes that followed it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cause {
    pub class: Class,
    pub fingerprint_hash: String,
    pub fingerprint: String,
    /// The table that links them.
    pub table: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub class: Class,
    pub severity: Severity,
    pub fingerprint_hash: String,
    pub fingerprint: String,
    pub count: u64,
    pub samples: Vec<Sample>,
    /// Tables the statement names (lowercase, without schema).
    #[serde(default)]
    pub tables: Vec<String>,
    /// Set when the group's first divergence came after a divergent write to a table it touches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caused_by: Option<Cause>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Counts {
    /// Statements (queries, executes, prepares) read from the traffic file.
    pub statements: u64,
    /// Run on both shadows.
    pub replayed: u64,
    pub identical: u64,
    pub divergent: u64,
    pub skipped_before_snapshot: u64,
    pub skipped_reads_only: u64,
    pub excluded: u64,
    /// Statements where the replayer itself failed on either shadow.
    pub tool_errors: u64,
    pub sessions: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub mode: String,
    pub counts: Counts,
    /// Share of replayed statements that ran without replayer errors (0–1).
    pub fidelity: f64,
    pub blocking: u64,
    pub warnings: u64,
    pub infos: u64,
    pub by_class: BTreeMap<String, u64>,
    pub groups: Vec<Group>,
    pub duration_s: f64,
    pub statements_per_s: f64,
    /// The first replayer error, to explain a low fidelity.
    pub first_tool_error: Option<String>,
    /// Latency per fingerprint on A and B, largest increase first.
    #[serde(default)]
    pub latency: Vec<mr_perf::Latency>,
    /// Statements whose plan on B is worse than on A (filled in after the replay by EXPLAIN).
    #[serde(default)]
    pub plans: Vec<mr_perf::PlanDiff>,
    /// Statements EXPLAIN failed for, on either shadow.
    #[serde(default)]
    pub explain_failures: u64,
}

pub struct Collector {
    pub counts: Counts,
    groups: HashMap<(u64, Class), Group>,
    log: Option<Box<dyn Write + Send>>,
    logged: u64,
    first_tool_error: Option<String>,
    /// Tables a divergent write changed, and the write at the root of it.
    tainted: HashMap<String, Cause>,
    /// Per captured session, its latest divergent write: explains `SELECT LAST_INSERT_ID()` and other statements
    /// that read session state rather than a table.
    session_write: HashMap<u32, Cause>,
    latency: mr_perf::Accumulator,
}

impl Collector {
    pub fn new(log: Option<Box<dyn Write + Send>>) -> Self {
        Collector {
            counts: Counts::default(),
            groups: HashMap::new(),
            log,
            logged: 0,
            first_tool_error: None,
            tainted: HashMap::new(),
            session_write: HashMap::new(),
            latency: mr_perf::Accumulator::default(),
        }
    }

    /// Record a statement's latency on A and B (both answered).
    pub fn latency(
        &mut self,
        an: &Analysis,
        a_ms: f64,
        b_ms: f64,
        rep: impl FnOnce() -> Option<mr_perf::Representative>,
    ) {
        let explainable = !an.excluded && {
            let f = an.fingerprint.as_str();
            f.starts_with("select ") || f.starts_with("update ") || f.starts_with("delete ") || f.starts_with("(select")
        };
        self.latency.add(an.hash, &an.fingerprint, explainable, a_ms, b_ms, rep);
    }

    /// Record one replayed statement.
    pub fn statement(&mut self, an: &Analysis, sample: Sample, class: Option<Class>) {
        self.counts.replayed += 1;
        for o in [&sample.a, &sample.b] {
            if let Outcome::ToolError { message } = o {
                self.counts.tool_errors += 1;
                self.first_tool_error.get_or_insert_with(|| message.clone());
                return;
            }
        }
        let Some(class) = class else {
            self.counts.identical += 1;
            return;
        };
        self.counts.divergent += 1;
        if let Some(log) = self.log.as_mut()
            && self.logged < MAX_LOGGED
        {
            #[derive(Serialize)]
            struct Line<'a> {
                class: Class,
                fingerprint_hash: String,
                #[serde(flatten)]
                sample: &'a Sample,
            }
            let line = Line { class, fingerprint_hash: format!("{:016x}", an.hash), sample: &sample };
            // Flushed per line: divergences are rare, and an interrupted run should keep the ones it found.
            if serde_json::to_writer(&mut *log, &line).is_ok() {
                let _ = log.write_all(b"\n");
                let _ = log.flush();
            }
            self.logged += 1;
        }
        let hash = format!("{:016x}", an.hash);
        let named = tables(&sample.sql, Dialect::MySql);
        // Only differences in data can follow from data a write changed; a new error has its own cause.
        let data_dependent = matches!(
            class,
            Class::ResultMismatch | Class::RowsAffectedMismatch | Class::IdDrift | Class::UnstableOrder
        );
        let cause = named
            .all
            .iter()
            .find_map(|t| self.tainted.get(t))
            .or_else(|| if named.all.is_empty() { self.session_write.get(&sample.sid) } else { None })
            .filter(|c| data_dependent && !(c.class == class && c.fingerprint_hash == hash))
            .cloned();
        if an.kind.is_write() {
            let table = named.written.clone().unwrap_or_default();
            let root = cause.clone().unwrap_or_else(|| Cause {
                class,
                fingerprint_hash: hash.clone(),
                fingerprint: an.fingerprint.clone(),
                table: table.clone(),
            });
            self.session_write.insert(sample.sid, Cause { table, ..root });
        }
        if an.kind.is_write()
            && let Some(w) = &named.written
            && !self.tainted.contains_key(w)
        {
            let root = cause.clone().unwrap_or_else(|| Cause {
                class,
                fingerprint_hash: hash.clone(),
                fingerprint: an.fingerprint.clone(),
                table: w.clone(),
            });
            self.tainted.insert(w.clone(), Cause { table: w.clone(), ..root });
        }
        let g = self.groups.entry((an.hash, class)).or_insert_with(|| Group {
            class,
            severity: class.severity(),
            fingerprint_hash: hash,
            fingerprint: an.fingerprint.clone(),
            count: 0,
            samples: Vec::new(),
            tables: named.all,
            caused_by: cause,
        });
        g.count += 1;
        if g.samples.len() < SAMPLES_PER_GROUP {
            g.samples.push(sample);
        }
    }

    pub fn finish(mut self, mode: &str, duration_s: f64) -> RunSummary {
        if let Some(log) = self.log.as_mut() {
            let _ = log.flush();
        }
        let mut groups: Vec<Group> = self.groups.into_values().collect();
        groups.sort_by(|a, b| {
            a.severity.cmp(&b.severity).then(b.count.cmp(&a.count)).then(a.fingerprint.cmp(&b.fingerprint))
        });
        let mut by_class: BTreeMap<String, u64> = BTreeMap::new();
        let (mut blocking, mut warnings, mut infos) = (0, 0, 0);
        for g in &groups {
            *by_class.entry(g.class.name().to_owned()).or_default() += g.count;
            match g.severity {
                Severity::Blocking => blocking += g.count,
                Severity::Warning => warnings += g.count,
                Severity::Info => infos += g.count,
            }
        }
        let c = &self.counts;
        let fidelity = if c.replayed == 0 { 0.0 } else { (c.replayed - c.tool_errors) as f64 / c.replayed as f64 };
        RunSummary {
            mode: mode.to_owned(),
            fidelity,
            blocking,
            warnings,
            infos,
            by_class,
            groups,
            duration_s,
            statements_per_s: if duration_s > 0.0 { c.replayed as f64 / duration_s } else { 0.0 },
            first_tool_error: self.first_tool_error,
            counts: self.counts,
            latency: self.latency.finish(),
            plans: Vec::new(),
            explain_failures: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::analyze;

    fn feed(c: &mut Collector, sql: &str, class: Option<Class>) {
        let an = analyze(sql, false);
        let ok = Outcome::Ok { affected_rows: 1, last_insert_id: None, warnings: 0 };
        let sample = Sample { sid: 1, seq: 1, t: 0, sql: sql.into(), a: ok.clone(), b: ok };
        c.statement(&an, sample, class);
    }

    #[test]
    fn reads_after_a_divergent_write_are_linked_to_it() {
        let mut c = Collector::new(None);
        feed(&mut c, "SELECT * FROM orders WHERE id = 1", Some(Class::ResultMismatch));
        feed(&mut c, "INSERT INTO orders (total) VALUES (1.25)", Some(Class::WarningNew));
        feed(&mut c, "INSERT INTO orders (total) VALUES (2.25)", Some(Class::WarningNew));
        feed(&mut c, "SELECT SUM(total) FROM orders", Some(Class::ResultMismatch));
        feed(&mut c, "SELECT o.id FROM customers c JOIN orders o ON o.cid = c.id", Some(Class::ErrorNew));
        feed(&mut c, "SELECT LAST_INSERT_ID()", Some(Class::ResultMismatch));
        let s = c.finish("lockstep", 1.0);
        let by_fp = |fp: &str| s.groups.iter().find(|g| g.fingerprint.starts_with(fp)).unwrap();
        assert_eq!(by_fp("select * from orders").caused_by, None, "diverged before the write");
        assert_eq!(by_fp("insert into orders").caused_by, None, "the root itself");
        assert_eq!(by_fp("insert into orders").count, 2);
        let sum = by_fp("select sum").caused_by.clone().expect("linked");
        assert_eq!((sum.class, sum.table.as_str()), (Class::WarningNew, "orders"));
        assert_eq!(by_fp("select o.id").caused_by, None, "a new error is not a data difference");
        assert_eq!(by_fp("select o.id").tables, ["customers", "orders"]);
        let id = by_fp("select last_insert_id").caused_by.clone().expect("linked through the session");
        assert_eq!((id.class, id.table.as_str()), (Class::WarningNew, "orders"));
    }
}
