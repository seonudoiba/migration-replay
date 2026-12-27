//! Migration Replay reports.
//!
//! A [`Report`] is built from a replay's [`RunSummary`], the migration's outcome (if known) and the author's
//! [`Expect`]ations, then written as HTML, JSON, JUnit XML or Markdown. The report, not the raw summary, decides the
//! verdict and exit code, so changing expectations and re-running `mreplay report` needs no new replay.
//!
//! * [`expect`]: declared, intended changes (section 15 of the design).
//! * findings: slower statements, worse plans, DDL that blocks writes and lock waits, judged by [`Thresholds`].
//! * [`redact`]: sample values replaced by their type and length.
//! * [`html`], [`junit`], [`markdown`]: output formats; JSON is the [`Report`] serialized.

pub mod expect;
mod findings;
pub mod html;
pub mod junit;
pub mod markdown;
pub mod redact;

use mr_replay::summary::Counts;
use mr_replay::{Cause, Group, RunSummary, Severity};
use serde::{Deserialize, Serialize};

pub use expect::Expect;
pub use findings::{Thresholds, perf_verdict, probe_line};

/// Version of the JSON report's layout. Bumped when a field changes meaning or is removed.
pub const SCHEMA_VERSION: u32 = 1;
/// Samples shown per issue.
const SAMPLES: usize = 3;
/// DDL statements listed in the migration section.
const DDL_SHOWN: usize = 10;

/// What a run was, written by `mreplay run` as `run.json` beside `summary.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunInfo {
    pub traffic: String,
    pub a: String,
    pub b: String,
    pub mode: String,
    pub cut: String,
    pub started_at: String,
    pub snapshot: Option<String>,
    pub migration: Option<String>,
    pub tool_version: String,
}

/// Settings that change the verdict or what is shown.
#[derive(Debug, Clone)]
pub struct Options {
    /// Below this share of statements replayed without replayer errors, the run is inconclusive.
    pub fidelity_min: f64,
    /// Replace sample values and statement text by placeholders.
    pub redact: bool,
    pub expect: Vec<Expect>,
    pub thresholds: Thresholds,
}

impl Default for Options {
    fn default() -> Self {
        Options { fidelity_min: 0.99, redact: true, expect: Vec::new(), thresholds: Thresholds::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub run: Option<RunInfo>,
    pub counts: Counts,
    pub fidelity: f64,
    pub fidelity_min: f64,
    pub duration_s: f64,
    pub statements_per_s: f64,
    pub first_tool_error: Option<String>,
    pub migration: Option<MigrationInfo>,
    /// Issues by section, each sorted by executions, most first.
    pub blocking: Vec<Issue>,
    pub warnings: Vec<Issue>,
    pub infos: Vec<Issue>,
    /// Divergences the expectations account for: shown, but they do not fail the run.
    pub expected: Vec<Issue>,
    pub totals: Totals,
    pub verdict: Verdict,
    pub redacted: bool,
    /// Fingerprints with the largest increase in total time on B (at most 10), flagged or not.
    #[serde(default)]
    pub latency: Vec<LatencyRow>,
    /// Plans compared with EXPLAIN, and how many could not be explained.
    #[serde(default)]
    pub plans_worse: usize,
    #[serde(default)]
    pub explain_failures: u64,
    /// The lock analysis on shadow C, if it ran (without its raw samples).
    #[serde(default)]
    pub locks: Option<mr_locks::LockReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyRow {
    pub fingerprint: String,
    pub count: u64,
    pub a_p95_ms: f64,
    pub b_p95_ms: f64,
    pub ratio: f64,
    /// Total time change on B, seconds.
    pub delta_s: f64,
    pub p_value: Option<f64>,
    /// Flagged as a regression (warning or blocking).
    pub flagged: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Totals {
    pub blocking_groups: usize,
    pub blocking: u64,
    pub warning_groups: usize,
    pub warnings: u64,
    pub info_groups: usize,
    pub infos: u64,
    pub expected_groups: usize,
    pub expected: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    /// 0 pass, 1 blocking divergences or a failed migration, 3 inconclusive.
    pub exit_code: u8,
    /// `pass`, `fail` or `inconclusive`.
    pub result: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationInfo {
    pub shadow: String,
    pub success: bool,
    pub failure: Option<String>,
    pub duration_s: f64,
    pub statements: usize,
    pub counts: std::collections::BTreeMap<String, usize>,
    /// The slowest DDL statements: approximate seconds and text.
    pub slowest_ddl: Vec<(f64, String)>,
    /// Schema changes, one line each (`+ column shop.orders.status  varchar(20)`).
    pub changes: Vec<String>,
    /// The algorithm and lock each DDL statement needs.
    #[serde(default)]
    pub probes: Vec<mr_shadow::probe::Probe>,
}

impl MigrationInfo {
    pub fn from_outcome(o: &mr_shadow::migrate::Outcome) -> Self {
        let mut ddl: Vec<(f64, String)> =
            o.ddl().map(|s| (s.approx_s, s.sql.split_whitespace().collect::<Vec<_>>().join(" "))).collect();
        ddl.sort_by(|x, y| y.0.total_cmp(&x.0));
        ddl.truncate(DDL_SHOWN);
        MigrationInfo {
            shadow: o.shadow.clone(),
            success: o.success,
            failure: o.failure.clone(),
            duration_s: o.duration_s,
            statements: o.statements.len(),
            counts: o.counts.clone(),
            slowest_ddl: ddl,
            changes: o.changes.iter().map(ToString::to_string).collect(),
            probes: o.probes.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Issue {
    pub class: String,
    pub severity: Severity,
    pub fingerprint: String,
    pub fingerprint_hash: String,
    pub count: u64,
    pub tables: Vec<String>,
    pub caused_by: Option<Cause>,
    /// Why this is expected, for issues in [`Report::expected`].
    pub expected: Option<String>,
    pub samples: Vec<IssueSample>,
    /// Explanation lines for findings that have no samples (performance, plans, DDL, locks).
    #[serde(default)]
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueSample {
    pub session: u32,
    pub seq: u32,
    /// Seconds from the start of the capture.
    pub t_s: f64,
    /// The statement as captured; None when redacted.
    pub sql: Option<String>,
    pub a: String,
    pub b: String,
    pub a_rows: Vec<Vec<String>>,
    pub b_rows: Vec<Vec<String>>,
    /// The first sampled row that differs: A's, then B's.
    pub first_difference: Option<(Vec<String>, Vec<String>)>,
}

impl Issue {
    fn from_group(g: &Group, redact: bool) -> Self {
        let samples = g
            .samples
            .iter()
            .take(SAMPLES)
            .map(|s| {
                let rows = |o: &mr_replay::outcome::Outcome| match o {
                    mr_replay::outcome::Outcome::Rows { sample, .. } => sample.clone(),
                    _ => Vec::new(),
                };
                let mut x = IssueSample {
                    session: s.sid,
                    seq: s.seq,
                    t_s: s.t as f64 / 1e9,
                    sql: Some(s.sql.clone()),
                    a: s.a.brief(),
                    b: s.b.brief(),
                    a_rows: rows(&s.a),
                    b_rows: rows(&s.b),
                    first_difference: s.a.first_difference(&s.b).map(|(a, b)| (a.to_vec(), b.to_vec())),
                };
                if redact {
                    redact::sample(&mut x, &s.a, &s.b);
                }
                x
            })
            .collect();
        Issue {
            class: g.class.name().to_owned(),
            severity: g.severity,
            fingerprint: g.fingerprint.clone(),
            fingerprint_hash: g.fingerprint_hash.clone(),
            count: g.count,
            tables: g.tables.clone(),
            caused_by: g.caused_by.clone(),
            expected: None,
            samples,
            details: Vec::new(),
        }
    }
}

/// Build the report. `generated_at` is an RFC 3339 time, passed in so output is reproducible in tests.
pub fn build(
    summary: &RunSummary,
    run: Option<RunInfo>,
    migration_outcome: Option<&mr_shadow::migrate::Outcome>,
    locks: Option<&mr_locks::LockReport>,
    opts: &Options,
    generated_at: &str,
) -> Report {
    let migration = migration_outcome.map(MigrationInfo::from_outcome);
    let found = findings::all(summary, migration_outcome, locks, &opts.thresholds, opts.redact);
    let divergences = summary.groups.len();
    let mut groups: Vec<Group> = summary.groups.clone();
    groups.extend(found.iter().map(|f| f.group.clone()));
    let matches = expect::apply(&opts.expect, &groups);
    let (mut blocking, mut warnings, mut infos, mut expected) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, (g, why)) in groups.iter().zip(matches).enumerate() {
        let mut issue = Issue::from_group(g, opts.redact);
        if let Some(f) = i.checked_sub(divergences).and_then(|j| found.get(j)) {
            issue.details = f.details.clone();
        }
        if let Some((reason, severity)) = why {
            issue.expected = Some(reason);
            issue.severity = severity;
            expected.push(issue);
            continue;
        }
        match g.severity {
            Severity::Blocking => blocking.push(issue),
            Severity::Warning => warnings.push(issue),
            Severity::Info => infos.push(issue),
        }
    }
    if let Some(m) = migration.as_ref().filter(|m| !m.success) {
        blocking.insert(
            0,
            Issue {
                class: "migration_failed".into(),
                severity: Severity::Blocking,
                fingerprint: m.failure.clone().unwrap_or_else(|| "the migration failed".into()),
                fingerprint_hash: String::new(),
                count: 1,
                tables: Vec::new(),
                caused_by: None,
                expected: None,
                samples: Vec::new(),
                details: Vec::new(),
            },
        );
    }
    let sum = |v: &[Issue]| v.iter().map(|i| i.count).sum::<u64>();
    let totals = Totals {
        blocking_groups: blocking.len(),
        blocking: sum(&blocking),
        warning_groups: warnings.len(),
        warnings: sum(&warnings),
        info_groups: infos.len(),
        infos: sum(&infos),
        expected_groups: expected.len(),
        expected: sum(&expected),
    };
    let c = &summary.counts;
    let verdict = if migration.as_ref().is_some_and(|m| !m.success) {
        Verdict { exit_code: 1, result: "fail".into(), reason: "the migration failed".into() }
    } else if !blocking.is_empty() {
        let all_divergences = blocking.iter().all(|i| !FINDING_CLASSES.contains(&i.class.as_str()));
        let (one, many) = if all_divergences { ("divergence", "divergences") } else { ("issue", "issues") };
        Verdict {
            exit_code: 1,
            result: "fail".into(),
            reason: format!(
                "{} blocking {} ({} executions)",
                blocking.len(),
                plural(blocking.len(), one, many),
                totals.blocking
            ),
        }
    } else if c.replayed == 0 {
        Verdict { exit_code: 3, result: "inconclusive".into(), reason: "nothing was replayed".into() }
    } else if summary.fidelity < opts.fidelity_min {
        Verdict {
            exit_code: 3,
            result: "inconclusive".into(),
            reason: format!(
                "fidelity {:.2} % is below {:.2} % ({} replayer errors)",
                summary.fidelity * 100.0,
                opts.fidelity_min * 100.0,
                c.tool_errors
            ),
        }
    } else {
        let mut reason = "no blocking issues".to_owned();
        if !expected.is_empty() {
            reason.push_str(&format!(", {} expected", expected.len()));
        }
        Verdict { exit_code: 0, result: "pass".into(), reason }
    };
    Report {
        schema_version: SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION").into(),
        generated_at: generated_at.into(),
        run,
        counts: summary.counts.clone(),
        fidelity: summary.fidelity,
        fidelity_min: opts.fidelity_min,
        duration_s: summary.duration_s,
        statements_per_s: summary.statements_per_s,
        first_tool_error: summary.first_tool_error.clone(),
        migration,
        blocking,
        warnings,
        infos,
        expected,
        totals,
        verdict,
        redacted: opts.redact,
        latency: latency_rows(summary, &opts.thresholds),
        plans_worse: summary.plans.len(),
        explain_failures: summary.explain_failures,
        locks: locks.map(|l| mr_locks::LockReport { samples: Vec::new(), ..l.clone() }),
    }
}

/// Classes of findings that are not answer divergences.
const FINDING_CLASSES: &[&str] = &["perf_regression", "plan_regression", "ddl_blocks_writes", "lock_wait"];

fn latency_rows(summary: &RunSummary, t: &Thresholds) -> Vec<LatencyRow> {
    let total_b: f64 = summary.latency.iter().map(|l| l.total_b_ms).sum();
    summary
        .latency
        .iter()
        .take(10)
        .map(|l| LatencyRow {
            fingerprint: l.fingerprint.clone(),
            count: l.count,
            a_p95_ms: l.a.p95,
            b_p95_ms: l.b.p95,
            ratio: l.p95_ratio(),
            delta_s: (l.total_b_ms - l.total_a_ms) / 1e3,
            p_value: l.p_value,
            flagged: perf_verdict(l, total_b, t).is_some(),
        })
        .collect()
}

pub(crate) fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

/// `1234567` → `1,234,567`.
pub(crate) fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Shorten to `max` characters with an ellipsis.
pub(crate) fn clip(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        s.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use mr_replay::outcome::{ColumnInfo, Outcome};
    use mr_replay::summary::Counts;
    use mr_replay::{Class, Group, RunSummary, Sample};

    pub fn rows(cols: &[&str], data: &[&[&str]]) -> Outcome {
        Outcome::Rows {
            columns: cols.iter().map(|c| ColumnInfo { name: (*c).into(), type_code: 253 }).collect(),
            row_count: data.len() as u64,
            ordered: [0; 32],
            unordered: [0; 32],
            warnings: 0,
            sample: data.iter().map(|r| r.iter().map(|v| (*v).to_owned()).collect()).collect(),
            projected: None,
        }
    }

    pub fn error(code: u16, message: &str) -> Outcome {
        Outcome::Error { code, sqlstate: "42S22".into(), message: message.into() }
    }

    pub fn group(class: Class, sql: &str, a: Outcome, b: Outcome, count: u64) -> Group {
        let fingerprint = sql_rewrite::fingerprint(sql, sql_rewrite::Dialect::MySql);
        Group {
            class,
            severity: class.severity(),
            fingerprint_hash: format!("{:016x}", sql_rewrite::fingerprint_hash(&fingerprint)),
            fingerprint,
            count,
            samples: vec![Sample { sid: 1, seq: 2, t: 1_500_000_000, sql: sql.into(), a, b }],
            tables: sql_rewrite::tables(sql, sql_rewrite::Dialect::MySql).all,
            caused_by: None,
        }
    }

    pub fn summary(groups: Vec<Group>) -> RunSummary {
        let divergent: u64 = groups.iter().map(|g| g.count).sum();
        RunSummary {
            mode: "lockstep".into(),
            counts: Counts {
                statements: 1000,
                replayed: 1000,
                identical: 1000 - divergent,
                divergent,
                sessions: 4,
                ..Counts::default()
            },
            fidelity: 1.0,
            blocking: 0,
            warnings: 0,
            infos: 0,
            by_class: Default::default(),
            groups,
            duration_s: 10.0,
            statements_per_s: 100.0,
            first_tool_error: None,
            latency: Vec::new(),
            plans: Vec::new(),
            explain_failures: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use mr_replay::Class;

    #[test]
    fn verdicts() {
        let bad = group(
            Class::ErrorNew,
            "SELECT ref FROM customers WHERE id = 7",
            rows(&["ref"], &[&["C-7"]]),
            error(1054, "Unknown column 'ref' in 'field list'"),
            21,
        );
        let warn = group(
            Class::WarningNew,
            "INSERT INTO orders (total) VALUES (1.25)",
            mr_replay::outcome::Outcome::Ok { affected_rows: 1, last_insert_id: None, warnings: 0 },
            mr_replay::outcome::Outcome::Ok { affected_rows: 1, last_insert_id: None, warnings: 1 },
            4,
        );
        let r = build(&summary(vec![bad.clone(), warn.clone()]), None, None, None, &Options::default(), "t");
        assert_eq!((r.verdict.exit_code, r.totals.blocking, r.totals.warnings), (1, 21, 4));
        assert_eq!(r.blocking[0].samples[0].sql, None, "redacted by default");
        assert_eq!(r.blocking[0].samples[0].a_rows, [["‹text·3›"]]);

        let mut s = summary(vec![warn]);
        assert_eq!(build(&s, None, None, None, &Options::default(), "t").verdict.exit_code, 0);
        s.fidelity = 0.5;
        assert_eq!(build(&s, None, None, None, &Options::default(), "t").verdict.exit_code, 3);

        let opts = Options { redact: false, ..Options::default() };
        let r = build(&summary(vec![bad]), None, None, None, &opts, "t");
        assert_eq!(r.blocking[0].samples[0].sql.as_deref(), Some("SELECT ref FROM customers WHERE id = 7"));
    }
}
