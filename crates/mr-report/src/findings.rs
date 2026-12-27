//! Findings that are not answer divergences: slower statements, worse plans, DDL that blocks writes, lock waits.
//! Each becomes a [`Group`] (so expectations apply to it as to divergences) with lines of detail, and a severity
//! decided here from the [`Thresholds`].

use mr_locks::LockReport;
use mr_perf::Latency;
use mr_replay::{Class, Group, RunSummary, Severity};
use mr_shadow::migrate::Outcome;
use mr_shadow::probe::Probe;
use serde::{Deserialize, Serialize};
use sql_rewrite::{Dialect, fingerprint, fingerprint_hash, tables};

use crate::{clip, thousands};

/// When a finding is a warning and when it blocks (design sections 13 and 14; `[perf]`, `[locks]` and `[ddl]` in
/// the config).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    /// A fingerprint is slower when B's p95 is this many times A's…
    pub p95_ratio_warn: f64,
    /// …and at least this many milliseconds more…
    pub min_abs_ms: f64,
    /// …and the Mann–Whitney p-value is below this.
    pub p_max: f64,
    /// Blocking when the ratio is above this, for a fingerprint with more than `block_share` of B's statement time.
    pub p95_ratio_block: f64,
    pub block_share: f64,
    /// A new full scan of a table estimated at this many rows or more blocks.
    pub full_scan_block_rows: f64,
    /// DDL that blocks writes for this long or longer blocks.
    pub ddl_block_writes_s: f64,
    /// A lock wait this long or longer during the migration blocks.
    pub lock_wait_block_s: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            p95_ratio_warn: 1.5,
            min_abs_ms: 5.0,
            p_max: 0.01,
            p95_ratio_block: 5.0,
            block_share: 0.01,
            full_scan_block_rows: 100_000.0,
            ddl_block_writes_s: 10.0,
            lock_wait_block_s: 5.0,
        }
    }
}

/// A finding: the group expectations see, and its explanation.
pub(crate) struct Finding {
    pub group: Group,
    pub details: Vec<String>,
}

fn group(class: Class, severity: Severity, fp: String, count: u64, tables: Vec<String>) -> Group {
    Group {
        class,
        severity,
        fingerprint_hash: format!("{:016x}", fingerprint_hash(&fp)),
        fingerprint: fp,
        count,
        samples: Vec::new(),
        tables,
        caused_by: None,
    }
}

fn ms(x: f64) -> String {
    if x >= 100.0 { format!("{x:.0} ms") } else { format!("{x:.1} ms") }
}

fn secs(x: f64) -> String {
    if x >= 120.0 { format!("{:.1} min", x / 60.0) } else { format!("{x:.1} s") }
}

pub(crate) fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{b} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// Is a latency row a regression, and does it block?
pub fn perf_verdict(l: &Latency, total_b_ms: f64, t: &Thresholds) -> Option<Severity> {
    let ratio = l.p95_ratio();
    let slower = ratio > t.p95_ratio_warn && l.b.p95 - l.a.p95 > t.min_abs_ms && l.p_value.is_some_and(|p| p < t.p_max);
    if !slower {
        return None;
    }
    let share = if total_b_ms > 0.0 { l.total_b_ms / total_b_ms } else { 0.0 };
    Some(if ratio > t.p95_ratio_block && share > t.block_share { Severity::Blocking } else { Severity::Warning })
}

fn perf(summary: &RunSummary, t: &Thresholds, redact: bool) -> Vec<Finding> {
    let total_b: f64 = summary.latency.iter().map(|l| l.total_b_ms).sum();
    let mut out = Vec::new();
    for l in &summary.latency {
        let Some(severity) = perf_verdict(l, total_b, t) else { continue };
        let mut details = vec![
            format!(
                "p95 {} → {} (×{:.1}); p50 {} → {}; p = {:.1e}",
                ms(l.a.p95),
                ms(l.b.p95),
                l.p95_ratio(),
                ms(l.a.p50),
                ms(l.b.p50),
                l.p_value.unwrap_or(1.0)
            ),
            format!(
                "{:+.1} s in total over {} executions ({:.1} % of B's statement time)",
                (l.total_b_ms - l.total_a_ms) / 1e3,
                thousands(l.count),
                if total_b > 0.0 { l.total_b_ms / total_b * 100.0 } else { 0.0 }
            ),
        ];
        details.extend(resource_line(l));
        if !redact && let Some(s) = &l.sample {
            details.push(format!("slowest on B ({}): {}", ms(s.b_ms), clip(&s.sql, 300)));
        }
        out.push(Finding {
            group: group(
                Class::PerfRegression,
                severity,
                l.fingerprint.clone(),
                l.count,
                tables(&l.fingerprint, Dialect::MySql).all,
            ),
            details,
        });
    }
    out
}

fn resource_line(l: &Latency) -> Option<String> {
    let [a, b] = l.resources?;
    let (ea, eb) = (a.rows_examined_per_call(), b.rows_examined_per_call());
    let mut parts = Vec::new();
    if (eb - ea).abs() >= 1.0 {
        parts.push(format!(
            "rows examined per call {} → {}",
            thousands(ea.round() as u64),
            thousands(eb.round() as u64)
        ));
    }
    if b.tmp_disk_tables > a.tmp_disk_tables {
        parts.push(format!("temporary tables on disk {} → {}", a.tmp_disk_tables, b.tmp_disk_tables));
    }
    if b.sort_merge_passes > a.sort_merge_passes {
        parts.push(format!("sort merge passes {} → {}", a.sort_merge_passes, b.sort_merge_passes));
    }
    if b.no_index_used > a.no_index_used {
        parts.push(format!("executions without an index {} → {}", a.no_index_used, b.no_index_used));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn plans(summary: &RunSummary, t: &Thresholds) -> Vec<Finding> {
    summary
        .plans
        .iter()
        .map(|p| {
            let count =
                summary.latency.iter().find(|l| l.fingerprint_hash == p.fingerprint_hash).map_or(1, |l| l.count);
            let severity = if p.new_full_scan_rows.is_some_and(|r| r >= t.full_scan_block_rows) {
                Severity::Blocking
            } else {
                Severity::Warning
            };
            let mut details = p.reasons.clone();
            details.push(format!("plan on A: {}", p.a.line()));
            details.push(format!("plan on B: {}", p.b.line()));
            let mut g = group(
                Class::PlanRegression,
                severity,
                p.fingerprint.clone(),
                count,
                tables(&p.fingerprint, Dialect::MySql).all,
            );
            g.fingerprint_hash = p.fingerprint_hash.clone();
            Finding { group: g, details }
        })
        .collect()
}

/// A probe as one line for the migration section.
pub fn probe_line(p: &Probe) -> String {
    match (p.effective(), &p.error) {
        ((Some(a), lock), _) => {
            let mut s = format!("ALGORITHM={a}");
            if let Some(l) = lock {
                s.push_str(&format!(", LOCK={l}"));
            }
            s
        }
        (_, Some(e)) => format!("not probed: {e}"),
        _ => "not probed".into(),
    }
}

fn ddl(migration: &Outcome, t: &Thresholds) -> Vec<Finding> {
    let mut out = Vec::new();
    for p in migration.probes.iter().filter(|p| p.blocks_writes()) {
        let severity = if p.duration_s >= t.ddl_block_writes_s { Severity::Blocking } else { Severity::Warning };
        let sql = p.sql.split_whitespace().collect::<Vec<_>>().join(" ");
        let size = match (p.table_rows, p.table_bytes) {
            (Some(r), Some(b)) => format!(" ({} rows, {})", thousands(r), human_bytes(b)),
            (Some(r), None) => format!(" ({} rows)", thousands(r)),
            _ => String::new(),
        };
        let what = if p.effective().0.is_some_and(|a| a.eq_ignore_ascii_case("COPY")) {
            "copies the table"
        } else {
            "rebuilds the table with a lock"
        };
        let blocked = if p.blocks_reads() { "reads and writes" } else { "writes" };
        let mut details = vec![format!(
            "{what} ({}): {blocked} to {} wait about {} on the full-size copy{size}",
            probe_line(p),
            p.table,
            secs(p.duration_s)
        )];
        if let (Some(a), Some(w)) = (p.algorithm.as_deref(), p.effective().0)
            && a != w
        {
            details.push(format!(
                "as written ({}); ALGORITHM={a}{} would work",
                p.written.join(", "),
                p.lock.as_deref().map(|l| format!(", LOCK={l}")).unwrap_or_default()
            ));
        }
        for r in &p.rejected {
            details.push(format!("refused: {r}"));
        }
        details.push(
            "consider gh-ost or pt-online-schema-change, or a change MySQL can make online (for example an instant \
             ADD COLUMN plus a backfill)"
                .into(),
        );
        let tables = p.table.split_once('.').map(|(_, t)| vec![t.to_lowercase()]).unwrap_or_default();
        out.push(Finding {
            group: group(Class::DdlBlocksWrites, severity, fingerprint(&sql, Dialect::MySql), 1, tables),
            details,
        });
    }
    out
}

fn locks(l: &LockReport, t: &Thresholds) -> Vec<Finding> {
    let mut out = Vec::new();
    let context = format!(
        "p99 latency of replayed statements {} before the migration, {} during it; {} lock errors during it \
         ({} lock wait timeouts, {} deadlocks)",
        ms(l.latency_before.p99),
        ms(l.latency_during.p99),
        l.errors_during.lock_errors(),
        l.errors_during.lock_wait_timeouts,
        l.errors_during.deadlocks
    );
    let short_traffic = l.traffic_ended_s.filter(|e| *e < l.migration_end_s).map(|e| {
        format!(
            "the traffic ended {} into the migration, so its last {} ran without load: waits are a lower bound",
            secs((e - l.migration_start_s).max(0.0)),
            secs(l.migration_end_s - e.max(l.migration_start_s))
        )
    });
    let mut attributed = 0;
    for w in l.ddl.iter().filter(|w| w.max_waiting > 0 || w.lock_errors > 0) {
        attributed += 1;
        let severity = if w.longest_wait_s >= t.lock_wait_block_s || w.lock_errors > 0 {
            Severity::Blocking
        } else {
            Severity::Warning
        };
        let sql = w.sql.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut details = vec![
            format!(
                "up to {} sessions waited for locks while it ran ({}), the longest {}",
                w.max_waiting,
                secs(w.duration_s),
                secs(w.longest_wait_s)
            ),
            context.clone(),
        ];
        if w.lock_errors > 0 {
            details.push(format!("{} replayed statements failed with a lock error while it ran", w.lock_errors));
        }
        details.extend(short_traffic.clone());
        let tables = tables(&sql, Dialect::MySql).written.into_iter().collect();
        out.push(Finding {
            group: group(Class::LockWait, severity, fingerprint(&sql, Dialect::MySql), w.max_waiting.into(), tables),
            details,
        });
    }
    if attributed == 0 && (l.max_waiting > 0 || l.errors_during.lock_errors() > 0) {
        let severity = if l.longest_wait_s >= t.lock_wait_block_s || l.errors_during.lock_errors() > 0 {
            Severity::Blocking
        } else {
            Severity::Warning
        };
        let mut details = vec![l.headline(), context];
        details.extend(short_traffic);
        out.push(Finding {
            group: group(Class::LockWait, severity, "the migration".into(), l.max_waiting.into(), Vec::new()),
            details,
        });
    }
    out
}

/// Every finding of these kinds, in a stable order.
pub(crate) fn all(
    summary: &RunSummary,
    migration: Option<&Outcome>,
    lock: Option<&LockReport>,
    t: &Thresholds,
    redact: bool,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if let Some(m) = migration {
        out.extend(ddl(m, t));
    }
    if let Some(l) = lock {
        out.extend(locks(l, t));
    }
    out.extend(plans(summary, t));
    out.extend(perf(summary, t, redact));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_perf::Percentiles;

    #[test]
    fn perf_thresholds() {
        let t = Thresholds::default();
        let p = |p95: f64| Percentiles { mean: p95, p50: p95, p95, p99: p95 };
        let mut l = Latency {
            fingerprint_hash: "1".into(),
            fingerprint: "select * from orders where status = ?".into(),
            count: 500,
            total_a_ms: 1000.0,
            total_b_ms: 9000.0,
            a: p(2.0),
            b: p(18.0),
            p_value: Some(1e-20),
            explainable: true,
            sample: None,
            resources: None,
        };
        assert_eq!(perf_verdict(&l, 20_000.0, &t), Some(Severity::Blocking));
        assert_eq!(perf_verdict(&l, 2e9, &t), Some(Severity::Warning), "a tiny share of the time");
        l.b = p(6.0);
        assert_eq!(perf_verdict(&l, 20_000.0, &t), None, "only 4 ms slower");
        l.b = p(18.0);
        l.p_value = Some(0.2);
        assert_eq!(perf_verdict(&l, 20_000.0, &t), None, "not significant");
    }

    #[test]
    fn copies_are_flagged_with_their_duration() {
        let probe = Probe {
            statement: 0,
            sql: "ALTER TABLE orders MODIFY total DECIMAL(14,2) NOT NULL".into(),
            table: "shop.orders".into(),
            algorithm: Some("COPY".into()),
            lock: Some("SHARED".into()),
            written: Vec::new(),
            rejected: vec!["ALGORITHM=INSTANT: ALGORITHM=INSTANT is not supported.".into()],
            error: None,
            duration_s: 14.2,
            table_rows: Some(200_000),
            table_bytes: Some(40 << 20),
        };
        let m = Outcome {
            shadow: "b".into(),
            success: true,
            started_unix: 0.0,
            failure: None,
            duration_s: 15.0,
            statements: Vec::new(),
            counts: Default::default(),
            changes: Vec::new(),
            out_dir: ".".into(),
            probes: vec![probe.clone()],
        };
        let f = ddl(&m, &Thresholds::default());
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].group.severity, Severity::Blocking);
        assert_eq!(
            f[0].details[0],
            "copies the table (ALGORITHM=COPY, LOCK=SHARED): writes to shop.orders wait about 14.2 s on the full-size \
             copy (200,000 rows, 40.0 MB)"
        );
        assert_eq!(f[0].group.tables, ["orders"]);
        let short = Outcome { probes: vec![Probe { duration_s: 0.4, ..probe }], ..m };
        assert_eq!(ddl(&short, &Thresholds::default())[0].group.severity, Severity::Warning);
    }
}
