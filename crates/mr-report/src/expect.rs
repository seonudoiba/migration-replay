//! Expected changes: divergences the migration's author declares as intended, so the report shows them in their own
//! section and they do not fail the run.
//!
//! ```toml
//! [[expect]]
//! kind = "column_renamed"        # queries still using the old name fail on B: "app must deploy first"
//! table = "orders"
//! from = "customer_ref"
//! to = "customer_id"
//!
//! [[expect]]
//! kind = "fingerprint_errors"
//! fingerprint = "SELECT legacy_flag FROM accounts WHERE id = ?"
//! reason = "column dropped; the code was removed in 4.2"
//! ```
//!
//! A divergence that follows from an expected one (a read that differs because an expected write failed on B) is
//! expected too.

use std::collections::HashSet;

use mr_replay::outcome::Outcome;
use mr_replay::{Class, Group, Severity};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expect {
    /// Statements using the old name fail on B, and `SELECT *` returns the new name.
    ColumnRenamed {
        table: String,
        from: String,
        to: String,
        #[serde(flatten)]
        common: Common,
    },
    /// Statements using the column fail on B, and `SELECT *` loses it.
    ColumnDropped {
        table: String,
        column: String,
        #[serde(flatten)]
        common: Common,
    },
    /// `SELECT *` on the table gains these columns.
    ColumnsAdded {
        table: String,
        columns: Vec<String>,
        #[serde(flatten)]
        common: Common,
    },
    /// Errors (new, changed, or failed prepares) of one statement.
    FingerprintErrors {
        fingerprint: String,
        #[serde(flatten)]
        common: Common,
    },
    /// Any divergence of one statement, or only the classes listed.
    Fingerprint {
        fingerprint: String,
        #[serde(default)]
        classes: Vec<String>,
        #[serde(flatten)]
        common: Common,
    },
    /// Every divergence of statements naming the table (e.g. one written by changed triggers).
    IgnoreTable {
        table: String,
        #[serde(flatten)]
        common: Common,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Common {
    /// Shown in the report.
    #[serde(default)]
    pub reason: Option<String>,
    /// `warning` (default) or `info`: how the expected divergence is labelled. It never fails the run.
    #[serde(default)]
    pub severity: Option<String>,
}

impl Expect {
    fn common(&self) -> &Common {
        match self {
            Expect::ColumnRenamed { common, .. }
            | Expect::ColumnDropped { common, .. }
            | Expect::ColumnsAdded { common, .. }
            | Expect::FingerprintErrors { common, .. }
            | Expect::Fingerprint { common, .. }
            | Expect::IgnoreTable { common, .. } => common,
        }
    }

    /// Problems a config author should hear about (unknown class or severity names).
    pub fn validate(&self) -> Result<(), String> {
        if let Some(s) = &self.common().severity
            && !matches!(s.as_str(), "warning" | "info")
        {
            return Err(format!("expectation severity must be warning or info, not {s:?}"));
        }
        if let Expect::Fingerprint { classes, .. } = self
            && let Some(bad) = classes.iter().find(|c| Class::parse(c).is_none())
        {
            return Err(format!("unknown divergence class {bad:?} in an expectation"));
        }
        Ok(())
    }

    fn severity(&self) -> Severity {
        match self.common().severity.as_deref() {
            Some("info") => Severity::Info,
            _ => Severity::Warning,
        }
    }

    fn describe(&self) -> String {
        let what = match self {
            Expect::ColumnRenamed { table, from, to, .. } => {
                format!("column {table}.{from} renamed to {to}: the application must deploy first")
            }
            Expect::ColumnDropped { table, column, .. } => {
                format!("column {table}.{column} dropped: the application must stop using it first")
            }
            Expect::ColumnsAdded { table, columns, .. } => format!("columns added to {table}: {}", columns.join(", ")),
            Expect::FingerprintErrors { .. } => "errors expected for this statement".into(),
            Expect::Fingerprint { .. } => "divergence expected for this statement".into(),
            Expect::IgnoreTable { table, .. } => format!("table {table} ignored"),
        };
        match &self.common().reason {
            Some(r) => format!("{what} ({r})"),
            None => what,
        }
    }

    fn matches(&self, g: &Group) -> bool {
        let errors = matches!(g.class, Class::ErrorNew | Class::ErrorChanged | Class::PrepareFailed);
        match self {
            Expect::ColumnRenamed { table, from, to, .. } => {
                (errors && names_table(g, table) && unknown_column(g, from))
                    || (g.class == Class::ColumnsChanged
                        && names_table(g, table)
                        && columns_differ_by(g, |a| {
                            a.iter()
                                .map(|c| if c.eq_ignore_ascii_case(from) { to.clone() } else { c.clone() })
                                .collect()
                        }))
            }
            Expect::ColumnDropped { table, column, .. } => {
                (errors && names_table(g, table) && unknown_column(g, column))
                    || (g.class == Class::ColumnsChanged
                        && names_table(g, table)
                        && columns_differ_by(g, |a| {
                            a.iter().filter(|c| !c.eq_ignore_ascii_case(column)).cloned().collect()
                        }))
            }
            Expect::ColumnsAdded { table, columns, .. } => {
                matches!(g.class, Class::ColumnsChanged | Class::ColumnsAdded)
                    && names_table(g, table)
                    && g.samples.iter().all(|s| match (&s.a, &s.b) {
                        (Outcome::Rows { columns: ca, .. }, Outcome::Rows { columns: cb, .. }) => {
                            let kept: Vec<&str> = cb
                                .iter()
                                .map(|c| c.name.as_str())
                                .filter(|n| !columns.iter().any(|x| x.eq_ignore_ascii_case(n)))
                                .collect();
                            kept == ca.iter().map(|c| c.name.as_str()).collect::<Vec<_>>()
                        }
                        _ => false,
                    })
            }
            Expect::FingerprintErrors { fingerprint, .. } => errors && same_statement(g, fingerprint),
            Expect::Fingerprint { fingerprint, classes, .. } => {
                same_statement(g, fingerprint) && (classes.is_empty() || classes.iter().any(|c| c == g.class.name()))
            }
            Expect::IgnoreTable { table, .. } => names_table(g, table),
        }
    }
}

/// The table part of `db.table`, lowercased.
fn bare(table: &str) -> String {
    table.rsplit('.').next().unwrap_or(table).trim_matches('`').to_lowercase()
}

fn names_table(g: &Group, table: &str) -> bool {
    let t = bare(table);
    g.tables.contains(&t)
}

fn same_statement(g: &Group, fingerprint: &str) -> bool {
    g.fingerprint == sql_rewrite::fingerprint(fingerprint, sql_rewrite::Dialect::MySql)
}

/// B's error says the column is unknown (`Unknown column 'x'` or `'t.x'`): MySQL 1054.
fn unknown_column(g: &Group, column: &str) -> bool {
    g.samples.iter().any(|s| match &s.b {
        Outcome::Error { code: 1054, message, .. } => message
            .split('\'')
            .nth(1)
            .and_then(|name| name.rsplit('.').next())
            .is_some_and(|name| name.trim_matches('`').eq_ignore_ascii_case(column)),
        _ => false,
    })
}

/// Every sample's B columns equal `f(A's columns)`.
fn columns_differ_by(g: &Group, f: impl Fn(&[String]) -> Vec<String>) -> bool {
    !g.samples.is_empty()
        && g.samples.iter().all(|s| match (&s.a, &s.b) {
            (Outcome::Rows { columns: ca, .. }, Outcome::Rows { columns: cb, .. }) => {
                let a: Vec<String> = ca.iter().map(|c| c.name.clone()).collect();
                let b: Vec<String> = cb.iter().map(|c| c.name.clone()).collect();
                f(&a).iter().map(|s| s.to_lowercase()).eq(b.iter().map(|s| s.to_lowercase()))
            }
            _ => false,
        })
}

/// For each group, why it is expected and how to label it, or None.
pub fn apply(expects: &[Expect], groups: &[Group]) -> Vec<Option<(String, Severity)>> {
    let mut out: Vec<Option<(String, Severity)>> =
        groups.iter().map(|g| expects.iter().find(|e| e.matches(g)).map(|e| (e.describe(), e.severity()))).collect();
    // Divergences caused by an expected one are expected too.
    let roots: HashSet<(Class, &str)> = groups
        .iter()
        .zip(&out)
        .filter(|(_, why)| why.is_some())
        .map(|(g, _)| (g.class, g.fingerprint_hash.as_str()))
        .collect();
    let follow: Vec<Option<(String, Severity)>> = groups
        .iter()
        .zip(&out)
        .map(|(g, why)| match (&g.caused_by, why) {
            (Some(c), None) if roots.contains(&(c.class, c.fingerprint_hash.as_str())) => Some((
                format!(
                    "follows from an expected divergence ({} on {}: {})",
                    c.class.name(),
                    c.table,
                    crate::clip(&c.fingerprint, 80)
                ),
                Severity::Warning,
            )),
            _ => None,
        })
        .collect();
    for (o, f) in out.iter_mut().zip(follow) {
        if o.is_none() {
            *o = f;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use mr_replay::Cause;

    fn parse(toml_text: &str) -> Vec<Expect> {
        #[derive(Deserialize)]
        struct File {
            expect: Vec<Expect>,
        }
        toml::from_str::<File>(toml_text).unwrap().expect
    }

    #[test]
    fn column_renamed_covers_errors_star_selects_and_their_consequences() {
        let e = parse(
            r#"
            [[expect]]
            kind = "column_renamed"
            table = "shop.customers"
            from = "ref"
            to = "code"
            reason = "release 4.3"
            "#,
        );
        assert!(e[0].validate().is_ok());
        let select = group(
            Class::ErrorNew,
            "SELECT * FROM customers c WHERE c.ref = 'x'",
            rows(&["id", "ref"], &[]),
            error(1054, "Unknown column 'c.ref' in 'where clause'"),
            5,
        );
        let star = group(
            Class::ColumnsChanged,
            "SELECT * FROM customers WHERE id = 1",
            rows(&["id", "ref"], &[]),
            rows(&["id", "code"], &[]),
            3,
        );
        let insert = group(
            Class::ErrorNew,
            "INSERT INTO customers (ref) VALUES ('a')",
            mr_replay::outcome::Outcome::Ok { affected_rows: 1, last_insert_id: Some(9), warnings: 0 },
            error(1054, "Unknown column 'ref' in 'field list'"),
            2,
        );
        let mut count = group(
            Class::ResultMismatch,
            "SELECT COUNT(*) FROM customers",
            rows(&["n"], &[&["3"]]),
            rows(&["n"], &[&["2"]]),
            1,
        );
        count.caused_by = Some(Cause {
            class: Class::ErrorNew,
            fingerprint_hash: insert.fingerprint_hash.clone(),
            fingerprint: insert.fingerprint.clone(),
            table: "customers".into(),
        });
        let other = group(
            Class::ErrorNew,
            "SELECT nope FROM orders",
            rows(&["x"], &[]),
            error(1054, "Unknown column 'nope' in 'field list'"),
            1,
        );
        let r = apply(&e, &[select, star, insert, count, other]);
        assert!(r[0].as_ref().unwrap().0.contains("release 4.3"));
        assert!(r[1].is_some() && r[2].is_some());
        assert!(r[3].as_ref().unwrap().0.starts_with("follows from"));
        assert!(r[4].is_none());
    }

    #[test]
    fn other_kinds() {
        let e = parse(
            r#"
            [[expect]]
            kind = "fingerprint_errors"
            fingerprint = "SELECT legacy FROM accounts WHERE id = 42"

            [[expect]]
            kind = "columns_added"
            table = "invoices"
            columns = ["status"]
            severity = "info"

            [[expect]]
            kind = "ignore_table"
            table = "audit_events"
            "#,
        );
        let legacy = group(
            Class::ErrorNew,
            "select legacy from accounts where id = 7",
            rows(&["legacy"], &[]),
            error(1054, "Unknown column 'legacy' in 'field list'"),
            1,
        );
        let added =
            group(Class::ColumnsChanged, "SELECT * FROM invoices", rows(&["id"], &[]), rows(&["id", "status"], &[]), 1);
        let audit =
            group(Class::ResultMismatch, "SELECT * FROM audit_events", rows(&["id"], &[]), rows(&["id"], &[]), 1);
        let wrong =
            group(Class::ColumnsChanged, "SELECT * FROM invoices", rows(&["id"], &[]), rows(&["status"], &[]), 1);
        let r = apply(&e, &[legacy, added, audit, wrong]);
        assert!(r[0].is_some());
        assert_eq!(r[1].as_ref().unwrap().1, Severity::Info);
        assert!(r[2].is_some());
        assert!(r[3].is_none(), "a column replaced, not added");

        let bad = parse("[[expect]]\nkind = \"fingerprint\"\nfingerprint = \"x\"\nclasses = [\"nope\"]\n");
        assert!(bad[0].validate().is_err());
    }
}
