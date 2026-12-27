//! What the replayer needs to know about a statement before running and comparing it.

use sql_rewrite::{Dialect, StatementKind, Token, TokenKind, fingerprint, fingerprint_hash, statement_kind, tokenize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Analysis {
    pub fingerprint: String,
    pub hash: u64,
    pub kind: StatementKind,
    /// Reads the clock (`NOW()`, `CURDATE()`, …): run after `SET TIMESTAMP` to the captured time.
    pub uses_time: bool,
    /// Results depend on something A and B cannot share (`RAND()`, `UUID()`, `SYSDATE()`, locks, sleeps): compare
    /// only the shape (columns, row count, error or not).
    pub volatile: bool,
    /// Has a top-level `ORDER BY`: compare rows in order; otherwise as a multiset.
    pub ordered: bool,
    /// `SHOW`, `EXPLAIN`, catalog queries: they differ by design after a migration, so they are not replayed.
    pub excluded: bool,
}

const TIME_FUNCTIONS: &[&str] = &[
    "now",
    "current_timestamp",
    "curdate",
    "curtime",
    "current_date",
    "current_time",
    "localtime",
    "localtimestamp",
    "unix_timestamp",
    "utc_date",
    "utc_time",
    "utc_timestamp",
];

const VOLATILE_FUNCTIONS: &[&str] = &[
    "uuid",
    "uuid_short",
    "uuid_to_bin",
    "random_bytes",
    "connection_id",
    "sleep",
    "benchmark",
    "get_lock",
    "release_lock",
    "release_all_locks",
    "is_free_lock",
    "is_used_lock",
    "master_pos_wait",
    "source_pos_wait",
];

const CATALOG_SCHEMAS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];

pub fn analyze(sql: &str, sysdate_is_now: bool) -> Analysis {
    let tokens = tokenize(sql, Dialect::MySql);
    let word = |t: &Token, w: &str| t.is_word(sql, w);
    let next_is = |i: usize, p: &'static str| tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Punct(p));

    let mut uses_time = false;
    let mut volatile = false;
    let mut ordered = false;
    let mut catalog = false;
    let mut depth: i32 = 0;
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            TokenKind::Punct("(") => depth += 1,
            TokenKind::Punct(")") => depth -= 1,
            TokenKind::Word => {
                if TIME_FUNCTIONS.iter().any(|f| word(t, f)) {
                    uses_time = true;
                }
                if word(t, "sysdate") {
                    if sysdate_is_now {
                        uses_time = true;
                    } else {
                        volatile = true;
                    }
                }
                if VOLATILE_FUNCTIONS.iter().any(|f| word(t, f)) && next_is(i, "(") {
                    volatile = true;
                }
                // RAND() is volatile, RAND(42) is not.
                if word(t, "rand")
                    && next_is(i, "(")
                    && tokens.get(i + 2).is_some_and(|x| x.kind == TokenKind::Punct(")"))
                {
                    volatile = true;
                }
                if depth == 0 && word(t, "order") && tokens.get(i + 1).is_some_and(|x| word(x, "by")) {
                    ordered = true;
                }
                if CATALOG_SCHEMAS.iter().any(|s| word(t, s)) && next_is(i, ".") {
                    catalog = true;
                }
            }
            TokenKind::PlainQuotedIdent => {
                let name = t.text(sql);
                if CATALOG_SCHEMAS.iter().any(|s| name.eq_ignore_ascii_case(s)) && next_is(i, ".") {
                    catalog = true;
                }
            }
            _ => {}
        }
    }
    let first = tokens.iter().find(|t| t.kind == TokenKind::Word);
    let excluded = catalog
        || first.is_some_and(|t| ["show", "describe", "desc", "explain", "help", "analyze"].iter().any(|w| word(t, w)));
    let fp = fingerprint(sql, Dialect::MySql);
    Analysis {
        hash: fingerprint_hash(&fp),
        fingerprint: fp,
        kind: statement_kind(sql, Dialect::MySql),
        uses_time,
        volatile,
        ordered,
        excluded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_and_volatile_functions() {
        let a = analyze("INSERT INTO t (at) VALUES (NOW())", false);
        assert!(a.uses_time && !a.volatile && a.kind.is_write());
        assert!(analyze("SELECT RAND() FROM t", false).volatile);
        assert!(!analyze("SELECT RAND(42) FROM t", false).volatile);
        assert!(analyze("SELECT UUID()", false).volatile);
        assert!(!analyze("SELECT uuid FROM t", false).volatile, "a column called uuid is not the function");
        assert!(analyze("SELECT SYSDATE()", false).volatile);
        let s = analyze("SELECT SYSDATE()", true);
        assert!(s.uses_time && !s.volatile);
    }

    #[test]
    fn ordering_is_top_level_only() {
        assert!(analyze("SELECT * FROM t ORDER BY id LIMIT 5", false).ordered);
        assert!(!analyze("SELECT * FROM (SELECT * FROM t ORDER BY id LIMIT 5) x", false).ordered);
        assert!(!analyze("SELECT `order` FROM t", false).ordered);
    }

    #[test]
    fn catalog_and_show_are_excluded() {
        assert!(analyze("SHOW TABLES", false).excluded);
        assert!(analyze("SELECT * FROM information_schema.COLUMNS", false).excluded);
        assert!(analyze("SELECT * FROM `mysql`.user", false).excluded);
        assert!(!analyze("SELECT mysql FROM t", false).excluded);
        assert!(!analyze("SELECT * FROM orders", false).excluded);
    }
}
