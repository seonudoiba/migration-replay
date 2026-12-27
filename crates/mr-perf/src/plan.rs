//! EXPLAIN plans (design section 13.2): `EXPLAIN FORMAT=JSON` on A and B, reduced to what matters per table, and
//! the ways B's plan is worse.
//!
//! Costs, conditions and other volatile fields are dropped: the summary keeps each table's access type, index and
//! estimated rows per scan, and whether the query sorts in a file or uses a temporary table. Conditions can hold
//! values from the statement, so they are never part of the summary.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanTable {
    /// The table's name or alias in the query.
    pub table: String,
    /// `const`, `eq_ref`, `ref`, `range`, `index`, `ALL`, …
    pub access: String,
    pub key: Option<String>,
    /// Estimated rows examined per scan.
    pub rows: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub tables: Vec<PlanTable>,
    pub filesort: bool,
    pub temporary: bool,
}

impl PlanSummary {
    /// One line: `orders ref idx_status ~120 rows; customers eq_ref PRIMARY ~1 rows; filesort`.
    pub fn line(&self) -> String {
        let mut parts: Vec<String> = self
            .tables
            .iter()
            .map(|t| {
                let mut s = format!("{} {}", t.table, t.access);
                if let Some(k) = &t.key {
                    s.push_str(&format!(" {k}"));
                }
                if let Some(r) = t.rows {
                    s.push_str(&format!(" ~{} rows", thousands(r)));
                }
                s
            })
            .collect();
        if self.filesort {
            parts.push("filesort".into());
        }
        if self.temporary {
            parts.push("temporary table".into());
        }
        parts.join("; ")
    }
}

/// How B's plan for a statement is worse than A's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanDiff {
    pub fingerprint_hash: String,
    pub fingerprint: String,
    /// One per change, e.g. `orders: ref → ALL (full table scan)`.
    pub reasons: Vec<String>,
    /// Estimated rows of the largest table B scans in full where A did not.
    pub new_full_scan_rows: Option<f64>,
    pub a: PlanSummary,
    pub b: PlanSummary,
}

fn access_rank(a: &str) -> Option<usize> {
    const ORDER: &[&str] = &[
        "system",
        "const",
        "eq_ref",
        "ref",
        "fulltext",
        "ref_or_null",
        "index_merge",
        "unique_subquery",
        "index_subquery",
        "range",
        "index",
        "ALL",
    ];
    ORDER.iter().position(|x| x.eq_ignore_ascii_case(a))
}

fn walk(v: &Value, out: &mut PlanSummary) {
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(t)) = m.get("table")
                && let Some(name) = t.get("table_name").and_then(Value::as_str)
            {
                let rows = t
                    .get("rows_examined_per_scan")
                    .or_else(|| t.get("rows"))
                    .and_then(|r| r.as_f64().or_else(|| r.as_str().and_then(|s| s.parse().ok())));
                out.tables.push(PlanTable {
                    table: name.to_owned(),
                    access: t.get("access_type").and_then(Value::as_str).unwrap_or("?").to_owned(),
                    key: t.get("key").and_then(Value::as_str).map(str::to_owned),
                    rows,
                });
            }
            for (k, x) in m {
                match (k.as_str(), x) {
                    ("using_filesort", Value::Bool(true)) | ("filesort", Value::Object(_)) => out.filesort = true,
                    ("using_temporary_table", Value::Bool(true)) | ("temporary_table", Value::Object(_)) => {
                        out.temporary = true
                    }
                    _ => {}
                }
                walk(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
        _ => {}
    }
}

/// Reduce an `EXPLAIN FORMAT=JSON` document (MySQL or MariaDB).
pub fn summarize(plan: &Value) -> PlanSummary {
    let mut s = PlanSummary::default();
    walk(plan, &mut s);
    s
}

/// What got worse from `a` to `b`. Empty when nothing did.
pub fn diff(a: &PlanSummary, b: &PlanSummary) -> (Vec<String>, Option<f64>) {
    let mut reasons = Vec::new();
    let mut full_scan: Option<f64> = None;
    for tb in &b.tables {
        let Some(ta) = a.tables.iter().find(|t| t.table == tb.table) else { continue };
        let (ra, rb) = (access_rank(&ta.access), access_rank(&tb.access));
        if let (Some(ra), Some(rb)) = (ra, rb)
            && rb > ra
        {
            let what = match tb.access.as_str() {
                "ALL" => " (full table scan)",
                "index" => " (full index scan)",
                _ => "",
            };
            let key = match (&ta.key, &tb.key) {
                (Some(k), None) => format!(", index {k} no longer used"),
                (Some(x), Some(y)) if x != y => format!(", index {y} instead of {x}"),
                _ => String::new(),
            };
            reasons.push(format!("{}: {} → {}{what}{key}", tb.table, ta.access, tb.access));
            if tb.access.eq_ignore_ascii_case("ALL") {
                let rows = tb.rows.unwrap_or(0.0);
                full_scan = Some(full_scan.map_or(rows, |r: f64| r.max(rows)));
            }
        } else if ta.key.is_some() && tb.key.is_some() && ta.key != tb.key && rb == ra {
            reasons.push(format!(
                "{}: index {} instead of {}",
                tb.table,
                tb.key.as_deref().unwrap_or_default(),
                ta.key.as_deref().unwrap_or_default()
            ));
        }
        if let (Some(x), Some(y)) = (ta.rows, tb.rows)
            && y >= 100.0
            && y >= 10.0 * x.max(1.0)
        {
            reasons.push(format!("{}: ~{} rows examined per scan (was ~{})", tb.table, thousands(y), thousands(x)));
        }
    }
    if b.filesort && !a.filesort {
        reasons.push("new filesort".into());
    }
    if b.temporary && !a.temporary {
        reasons.push("new temporary table".into());
    }
    (reasons, full_scan)
}

fn thousands(x: f64) -> String {
    let s = format!("{:.0}", x.max(0.0));
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_and_diffs_mysql_plans() {
        let a: Value = serde_json::from_str(
            r#"{"query_block":{"select_id":1,"ordering_operation":{"using_filesort":false,"nested_loop":[
                {"table":{"table_name":"o","access_type":"ref","key":"idx_status","rows_examined_per_scan":120,
                  "attached_condition":"(`shop`.`o`.`status` = 'paid')"}},
                {"table":{"table_name":"c","access_type":"eq_ref","key":"PRIMARY","rows_examined_per_scan":1}}]}}}"#,
        )
        .unwrap();
        let b: Value = serde_json::from_str(
            r#"{"query_block":{"select_id":1,"ordering_operation":{"using_filesort":true,"nested_loop":[
                {"table":{"table_name":"o","access_type":"ALL","rows_examined_per_scan":199850}},
                {"table":{"table_name":"c","access_type":"eq_ref","key":"PRIMARY","rows_examined_per_scan":1}}]}}}"#,
        )
        .unwrap();
        let (sa, sb) = (summarize(&a), summarize(&b));
        assert_eq!(sa.line(), "o ref idx_status ~120 rows; c eq_ref PRIMARY ~1 rows");
        assert!(!sa.line().contains("paid"), "conditions are left out");
        let (reasons, full) = diff(&sa, &sb);
        assert_eq!(
            reasons,
            [
                "o: ref → ALL (full table scan), index idx_status no longer used",
                "o: ~199,850 rows examined per scan (was ~120)",
                "new filesort"
            ]
        );
        assert_eq!(full, Some(199_850.0));
        assert_eq!(diff(&sa, &sa), (Vec::new(), None));
    }
}
