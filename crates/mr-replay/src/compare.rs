//! A's and B's outcomes for one statement → a divergence class, if they differ.

use serde::{Deserialize, Serialize};

use crate::analysis::Analysis;
use crate::outcome::Outcome;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    ErrorNew,
    PrepareFailed,
    ResultMismatch,
    ColumnsChanged,
    RowsAffectedMismatch,
    ErrorChanged,
    WarningNew,
    IdDrift,
    ErrorFixed,
    UnstableOrder,
    /// B's result has extra columns that the migration added, and is otherwise the same.
    ColumnsAdded,
    /// B is significantly slower for a fingerprint (set by the report from latency statistics).
    PerfRegression,
    /// B's EXPLAIN plan is worse: a full scan, a lost index, a new filesort (set after the replay).
    PlanRegression,
    /// A migration statement blocks writes to its table while it runs (from the algorithm probe).
    DdlBlocksWrites,
    /// Sessions waited for locks the migration held while traffic ran (from the lock analysis).
    LockWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocking,
    Warning,
    Info,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Severity::Blocking => "blocking",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }

    pub fn parse(name: &str) -> Option<Severity> {
        [Severity::Blocking, Severity::Warning, Severity::Info].into_iter().find(|s| s.name() == name)
    }
}

impl Class {
    pub fn severity(self) -> Severity {
        match self {
            Class::ErrorNew
            | Class::PrepareFailed
            | Class::ResultMismatch
            | Class::ColumnsChanged
            | Class::RowsAffectedMismatch => Severity::Blocking,
            Class::ErrorChanged | Class::WarningNew | Class::IdDrift => Severity::Warning,
            Class::ErrorFixed | Class::UnstableOrder | Class::ColumnsAdded => Severity::Info,
            // The report raises these to blocking past its thresholds.
            Class::PerfRegression | Class::PlanRegression | Class::DdlBlocksWrites | Class::LockWait => {
                Severity::Warning
            }
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Class::ErrorNew => "error_new",
            Class::PrepareFailed => "prepare_failed",
            Class::ResultMismatch => "result_mismatch",
            Class::ColumnsChanged => "columns_changed",
            Class::RowsAffectedMismatch => "rows_affected_mismatch",
            Class::ErrorChanged => "error_changed",
            Class::WarningNew => "warning_new",
            Class::IdDrift => "id_drift",
            Class::ErrorFixed => "error_fixed",
            Class::UnstableOrder => "unstable_order",
            Class::ColumnsAdded => "columns_added",
            Class::PerfRegression => "perf_regression",
            Class::PlanRegression => "plan_regression",
            Class::DdlBlocksWrites => "ddl_blocks_writes",
            Class::LockWait => "lock_wait",
        }
    }

    /// Every class, for parsing names.
    pub const ALL: [Class; 15] = [
        Class::ErrorNew,
        Class::PrepareFailed,
        Class::ResultMismatch,
        Class::ColumnsChanged,
        Class::RowsAffectedMismatch,
        Class::ErrorChanged,
        Class::WarningNew,
        Class::IdDrift,
        Class::ErrorFixed,
        Class::UnstableOrder,
        Class::ColumnsAdded,
        Class::PerfRegression,
        Class::PlanRegression,
        Class::DdlBlocksWrites,
        Class::LockWait,
    ];

    pub fn parse(name: &str) -> Option<Class> {
        Class::ALL.into_iter().find(|c| c.name() == name)
    }
}

/// Compare outcomes. `prepare` is true for a PREPARE. Replayer errors on either side are not divergences (they lower
/// fidelity instead), so they return None.
pub fn compare(an: &Analysis, prepare: bool, a: &Outcome, b: &Outcome) -> Option<Class> {
    use Outcome::*;
    match (a, b) {
        (ToolError { .. }, _) | (_, ToolError { .. }) => None,
        (NotPrepared, NotPrepared) => None,
        (NotPrepared, _) => Some(Class::ErrorFixed),
        (_, NotPrepared) => Some(Class::PrepareFailed),
        (Error { code: x, .. }, Error { code: y, .. }) => (x != y).then_some(Class::ErrorChanged),
        (Error { .. }, _) => Some(Class::ErrorFixed),
        (_, Error { .. }) => Some(if prepare { Class::PrepareFailed } else { Class::ErrorNew }),
        (
            Ok { affected_rows: ra, last_insert_id: ia, warnings: wa },
            Ok { affected_rows: rb, last_insert_id: ib, warnings: wb },
        ) => {
            if ra != rb {
                Some(Class::RowsAffectedMismatch)
            } else if ia != ib && !an.volatile {
                Some(Class::IdDrift)
            } else if wb > wa {
                Some(Class::WarningNew)
            } else {
                None
            }
        }
        (Rows { .. }, Ok { .. }) | (Ok { .. }, Rows { .. }) => Some(Class::ColumnsChanged),
        (
            Rows { columns: ca, row_count: na, ordered: oa, unordered: ua, warnings: wa, .. },
            Rows { columns: cb, row_count: nb, ordered: ob, unordered: ub, warnings: wb, projected: pb, .. },
        ) => {
            if ca != cb {
                // Only the columns the migration added are new: compare the rest.
                let Some(p) = pb.as_deref().filter(|p| p.columns == *ca) else { return Some(Class::ColumnsChanged) };
                Some(if na != nb || (!an.volatile && p.unordered != *ua) {
                    Class::ResultMismatch
                } else if !an.volatile && an.ordered && p.ordered != *oa {
                    Class::UnstableOrder
                } else {
                    Class::ColumnsAdded
                })
            } else if an.volatile {
                (na != nb).then_some(Class::ResultMismatch)
            } else if ua != ub {
                Some(Class::ResultMismatch)
            } else if an.ordered && oa != ob {
                Some(Class::UnstableOrder)
            } else if wb > wa {
                Some(Class::WarningNew)
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::analyze;
    use crate::outcome::ColumnInfo;

    fn ok(rows: u64, id: Option<u64>) -> Outcome {
        Outcome::Ok { affected_rows: rows, last_insert_id: id, warnings: 0 }
    }

    fn rows(names: &[&str], n: u64, ordered: u8, unordered: u8) -> Outcome {
        Outcome::Rows {
            columns: names.iter().map(|c| ColumnInfo { name: (*c).into(), type_code: 253 }).collect(),
            row_count: n,
            ordered: [ordered; 32],
            unordered: [unordered; 32],
            warnings: 0,
            sample: vec![],
            projected: None,
        }
    }

    fn err(code: u16) -> Outcome {
        Outcome::Error { code, sqlstate: "42S22".into(), message: "x".into() }
    }

    #[test]
    fn errors() {
        let an = analyze("SELECT customer_ref FROM orders", false);
        assert_eq!(compare(&an, false, &rows(&["customer_ref"], 1, 1, 1), &err(1054)), Some(Class::ErrorNew));
        assert_eq!(compare(&an, true, &ok(0, None), &err(1054)), Some(Class::PrepareFailed));
        assert_eq!(compare(&an, false, &ok(0, None), &Outcome::NotPrepared), Some(Class::PrepareFailed));
        assert_eq!(compare(&an, false, &err(1054), &err(1054)), None);
        assert_eq!(compare(&an, false, &err(1054), &err(1146)), Some(Class::ErrorChanged));
        assert_eq!(compare(&an, false, &err(1054), &ok(0, None)), Some(Class::ErrorFixed));
        let tool = Outcome::ToolError { message: "lost".into() };
        assert_eq!(compare(&an, false, &tool, &err(1)), None);
    }

    #[test]
    fn rows_and_writes() {
        let unordered = analyze("SELECT a FROM t", false);
        let ordered = analyze("SELECT a FROM t ORDER BY a", false);
        let volatile = analyze("SELECT RAND() AS a FROM t", false);
        assert_eq!(compare(&unordered, false, &rows(&["a"], 2, 1, 9), &rows(&["a"], 2, 2, 9)), None, "multiset equal");
        assert_eq!(
            compare(&ordered, false, &rows(&["a"], 2, 1, 9), &rows(&["a"], 2, 2, 9)),
            Some(Class::UnstableOrder)
        );
        assert_eq!(
            compare(&unordered, false, &rows(&["a"], 2, 1, 9), &rows(&["a"], 2, 1, 8)),
            Some(Class::ResultMismatch)
        );
        assert_eq!(
            compare(&unordered, false, &rows(&["a"], 2, 1, 9), &rows(&["b"], 2, 1, 9)),
            Some(Class::ColumnsChanged)
        );
        assert_eq!(compare(&volatile, false, &rows(&["a"], 2, 1, 9), &rows(&["a"], 2, 3, 7)), None, "shape only");
        assert_eq!(
            compare(&volatile, false, &rows(&["a"], 2, 1, 9), &rows(&["a"], 3, 1, 9)),
            Some(Class::ResultMismatch)
        );
        // B gained a column the migration added; the rest is equal, or not.
        let mut added = rows(&["a", "new"], 2, 5, 5);
        if let Outcome::Rows { projected, .. } = &mut added {
            *projected = Some(Box::new(crate::outcome::Projected {
                columns: vec![ColumnInfo { name: "a".into(), type_code: 253 }],
                ordered: [1; 32],
                unordered: [9; 32],
            }));
        }
        assert_eq!(compare(&unordered, false, &rows(&["a"], 2, 1, 9), &added), Some(Class::ColumnsAdded));
        assert_eq!(compare(&unordered, false, &rows(&["a"], 2, 1, 8), &added), Some(Class::ResultMismatch));
        assert_eq!(compare(&unordered, false, &rows(&["b"], 2, 1, 9), &added), Some(Class::ColumnsChanged));
        let w = analyze("UPDATE t SET a = 1", false);
        assert_eq!(compare(&w, false, &ok(3, None), &ok(2, None)), Some(Class::RowsAffectedMismatch));
        assert_eq!(compare(&w, false, &ok(1, Some(5)), &ok(1, Some(6))), Some(Class::IdDrift));
        assert_eq!(compare(&w, false, &ok(1, Some(5)), &ok(1, Some(5))), None);
    }
}
