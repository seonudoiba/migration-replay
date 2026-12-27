//! Migration Replay performance analysis (design section 13).
//!
//! * [`stats`]: percentiles and the Mann–Whitney U test.
//! * [`Accumulator`]: per-fingerprint latency on A and B, collected while replaying, reduced to [`Latency`] rows.
//! * [`plan`]: EXPLAIN plans, summarized and compared; [`explain_all`] runs them on both shadows.
//! * [`Resources`]: rows examined, temporary tables and sorts per fingerprint from `performance_schema`.
//!
//! Thresholds (what counts as a regression) are applied by the report, so they can change without a new replay.

pub mod plan;
pub mod stats;

use std::collections::HashMap;

use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use plan::{PlanDiff, PlanSummary};
pub use stats::Percentiles;

/// Latency samples kept per fingerprint (pairs of A and B), by reservoir sampling.
const RESERVOIR: usize = 2000;
/// Fingerprints kept in the summary, by total time change.
const MAX_ROWS: usize = 2000;

/// A statement to EXPLAIN for a fingerprint: its slowest execution on B.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Representative {
    /// Runnable text (parameters of prepared statements written in).
    pub sql: String,
    pub db: Option<String>,
    pub b_ms: f64,
}

/// Per-fingerprint figures from `performance_schema.events_statements_summary_by_digest` (sums over the run).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Resources {
    pub calls: u64,
    pub rows_examined: u64,
    pub rows_sent: u64,
    pub tmp_tables: u64,
    pub tmp_disk_tables: u64,
    pub sort_merge_passes: u64,
    pub no_index_used: u64,
}

impl Resources {
    pub fn rows_examined_per_call(&self) -> f64 {
        if self.calls == 0 { 0.0 } else { self.rows_examined as f64 / self.calls as f64 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Latency {
    pub fingerprint_hash: String,
    pub fingerprint: String,
    /// Executions measured on both shadows.
    pub count: u64,
    pub total_a_ms: f64,
    pub total_b_ms: f64,
    pub a: Percentiles,
    pub b: Percentiles,
    /// Mann–Whitney U, two-sided; None with too few samples.
    pub p_value: Option<f64>,
    /// Reads (and UPDATE/DELETE): their plans can be compared.
    pub explainable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<Representative>,
    /// A's, then B's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<[Resources; 2]>,
}

impl Latency {
    pub fn p95_ratio(&self) -> f64 {
        if self.a.p95 > 0.0 { self.b.p95 / self.a.p95 } else { 1.0 }
    }
}

struct Acc {
    fingerprint: String,
    explainable: bool,
    count: u64,
    total_a: f64,
    total_b: f64,
    pairs: Vec<(f64, f64)>,
    slowest: Option<Representative>,
}

/// Collects latencies while replaying.
pub struct Accumulator {
    by_hash: HashMap<u64, Acc>,
    rng: u64,
}

impl Default for Accumulator {
    fn default() -> Self {
        Accumulator { by_hash: HashMap::new(), rng: 0x9e37_79b9_7f4a_7c15 }
    }
}

impl Accumulator {
    /// One execution: milliseconds on A and B. `rep` is called only when this is the slowest on B so far.
    pub fn add(
        &mut self,
        hash: u64,
        fingerprint: &str,
        explainable: bool,
        a_ms: f64,
        b_ms: f64,
        rep: impl FnOnce() -> Option<Representative>,
    ) {
        let acc = self.by_hash.entry(hash).or_insert_with(|| Acc {
            fingerprint: fingerprint.to_owned(),
            explainable,
            count: 0,
            total_a: 0.0,
            total_b: 0.0,
            pairs: Vec::new(),
            slowest: None,
        });
        acc.count += 1;
        acc.total_a += a_ms;
        acc.total_b += b_ms;
        if acc.pairs.len() < RESERVOIR {
            acc.pairs.push((a_ms, b_ms));
        } else {
            // xorshift64: reproducible, and enough for sampling.
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            let j = (self.rng % acc.count) as usize;
            if j < RESERVOIR {
                acc.pairs[j] = (a_ms, b_ms);
            }
        }
        if explainable
            && acc.slowest.as_ref().is_none_or(|s| b_ms > s.b_ms)
            && let Some(r) = rep()
        {
            acc.slowest = Some(r);
        }
    }

    /// Rows sorted by total time change on B (largest increase first).
    pub fn finish(self) -> Vec<Latency> {
        let mut rows: Vec<Latency> = self
            .by_hash
            .into_iter()
            .map(|(hash, acc)| {
                let mut a: Vec<f64> = acc.pairs.iter().map(|p| p.0).collect();
                let mut b: Vec<f64> = acc.pairs.iter().map(|p| p.1).collect();
                let p_value = stats::mann_whitney_p(&a, &b);
                Latency {
                    fingerprint_hash: format!("{hash:016x}"),
                    fingerprint: acc.fingerprint,
                    count: acc.count,
                    total_a_ms: acc.total_a,
                    total_b_ms: acc.total_b,
                    a: stats::percentiles(&mut a),
                    b: stats::percentiles(&mut b),
                    p_value,
                    explainable: acc.explainable,
                    sample: acc.slowest,
                    resources: None,
                }
            })
            .collect();
        rows.sort_by(|x, y| {
            (y.total_b_ms - y.total_a_ms)
                .total_cmp(&(x.total_b_ms - x.total_a_ms))
                .then(x.fingerprint.cmp(&y.fingerprint))
        });
        rows.truncate(MAX_ROWS);
        rows
    }
}

/// A server to connect to.
#[derive(Debug, Clone)]
pub struct Server {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

impl Server {
    pub fn connect(&self) -> Result<Conn, String> {
        let opts = OptsBuilder::new()
            .ip_or_hostname(Some(self.host.clone()))
            .tcp_port(self.port)
            .user(Some(self.user.clone()))
            .pass(Some(self.password.clone()))
            .prefer_socket(false);
        let mut conn = Conn::new(opts).map_err(|e| format!("cannot connect to shadow {}: {e}", self.name))?;
        conn.query_drop("SET NAMES utf8mb4").map_err(|e| e.to_string())?;
        Ok(conn)
    }
}

/// Clear the statement digests, so the figures read after the replay are the replay's.
pub fn reset_digests(server: &Server) -> Result<(), String> {
    server
        .connect()?
        .query_drop("TRUNCATE TABLE performance_schema.events_statements_summary_by_digest")
        .map_err(|e| format!("shadow {}: {e}", server.name))
}

/// A row of events_statements_summary_by_digest: digest text and seven counters.
type DigestRow = (Option<String>, u64, u64, u64, u64, u64, u64, u64);

/// Statement digests by our fingerprint hash (MySQL's digest text fingerprinted the same way as the traffic).
pub fn read_digests(server: &Server) -> Result<HashMap<String, Resources>, String> {
    let mut conn = server.connect()?;
    let rows: Vec<DigestRow> = conn
        .query(
            "SELECT DIGEST_TEXT, COUNT_STAR, SUM_ROWS_EXAMINED, SUM_ROWS_SENT, SUM_CREATED_TMP_TABLES, \
             SUM_CREATED_TMP_DISK_TABLES, SUM_SORT_MERGE_PASSES, SUM_NO_INDEX_USED \
             FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT IS NOT NULL",
        )
        .map_err(|e| format!("shadow {}: {e}", server.name))?;
    let mut out: HashMap<String, Resources> = HashMap::new();
    for (text, calls, examined, sent, tmp, tmp_disk, merges, no_index) in rows {
        let Some(text) = text else { continue };
        let fp = sql_rewrite::fingerprint(&text, sql_rewrite::Dialect::MySql);
        let r = out.entry(format!("{:016x}", sql_rewrite::fingerprint_hash(&fp))).or_default();
        r.calls += calls;
        r.rows_examined += examined;
        r.rows_sent += sent;
        r.tmp_tables += tmp;
        r.tmp_disk_tables += tmp_disk;
        r.sort_merge_passes += merges;
        r.no_index_used += no_index;
    }
    Ok(out)
}

/// Attach digest figures to latency rows.
pub fn attach_resources(rows: &mut [Latency], a: &HashMap<String, Resources>, b: &HashMap<String, Resources>) {
    for r in rows {
        if let (Some(x), Some(y)) = (a.get(&r.fingerprint_hash), b.get(&r.fingerprint_hash)) {
            r.resources = Some([*x, *y]);
        }
    }
}

/// A plan comparison with the raw plans, for writing beside the summary.
pub struct Explained {
    pub diff: PlanDiff,
    pub a: Value,
    pub b: Value,
}

struct Explainer {
    conn: Conn,
    db: Option<String>,
}

impl Explainer {
    fn explain(&mut self, db: Option<&str>, sql: &str) -> Result<Value, String> {
        if let Some(d) = db
            && self.db.as_deref() != Some(d)
        {
            self.conn.query_drop(format!("USE `{}`", d.replace('`', "``"))).map_err(|e| e.to_string())?;
            self.db = Some(d.to_owned());
        }
        let text: Option<String> =
            self.conn.query_first(format!("EXPLAIN FORMAT=JSON {sql}")).map_err(|e| e.to_string())?;
        serde_json::from_str(&text.ok_or("EXPLAIN returned nothing")?).map_err(|e| e.to_string())
    }
}

/// EXPLAIN each row's representative statement on A and B (both at once) and keep those whose plan got worse.
/// Returns the comparisons and how many statements could not be explained on either shadow.
pub fn explain_all(a: &Server, b: &Server, rows: &[&Latency]) -> Result<(Vec<Explained>, usize), String> {
    let work: Vec<(Option<String>, String)> =
        rows.iter().filter_map(|r| r.sample.as_ref()).map(|s| (s.db.clone(), s.sql.clone())).collect();
    let run = |server: &Server| -> Result<Vec<Result<Value, String>>, String> {
        let mut e = Explainer { conn: server.connect()?, db: None };
        Ok(work.iter().map(|(db, sql)| e.explain(db.as_deref(), sql)).collect())
    };
    let (pa, pb) = std::thread::scope(|s| {
        let ha = s.spawn(|| run(a));
        let hb = s.spawn(|| run(b));
        (
            ha.join().unwrap_or_else(|_| Err("EXPLAIN thread panicked".into())),
            hb.join().unwrap_or_else(|_| Err("EXPLAIN thread panicked".into())),
        )
    });
    let (pa, pb) = (pa?, pb?);
    let mut out = Vec::new();
    let mut failed = 0;
    let with_sample = rows.iter().filter(|r| r.sample.is_some());
    for ((row, ra), rb) in with_sample.zip(pa).zip(pb) {
        let (Ok(ja), Ok(jb)) = (ra, rb) else {
            failed += 1;
            continue;
        };
        let (sa, sb) = (plan::summarize(&ja), plan::summarize(&jb));
        let (reasons, full) = plan::diff(&sa, &sb);
        if reasons.is_empty() {
            continue;
        }
        out.push(Explained {
            diff: PlanDiff {
                fingerprint_hash: row.fingerprint_hash.clone(),
                fingerprint: row.fingerprint.clone(),
                reasons,
                new_full_scan_rows: full,
                a: sa,
                b: sb,
            },
            a: ja,
            b: jb,
        });
    }
    Ok((out, failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_and_orders_by_time_change() {
        let mut acc = Accumulator::default();
        for i in 0..3000 {
            let jitter = (i % 5) as f64 * 0.1;
            acc.add(1, "select a", true, 10.0 + jitter, 10.0 + jitter, || None);
            acc.add(2, "select b", true, 2.0 + jitter, 9.0 + jitter, || {
                Some(Representative { sql: format!("select b /* {i} */"), db: None, b_ms: 9.0 + jitter })
            });
        }
        let rows = acc.finish();
        assert_eq!(rows[0].fingerprint, "select b", "largest increase first");
        assert_eq!(rows[0].count, 3000);
        assert!((rows[0].total_b_ms - rows[0].total_a_ms - 21_000.0).abs() < 1e-6);
        assert!(rows[0].p95_ratio() > 3.0 && rows[0].p_value.unwrap() < 1e-9);
        assert!(rows[0].sample.as_ref().unwrap().b_ms >= 9.4);
        assert!(rows[1].p_value.unwrap() > 0.5);
    }
}
