//! Which tables a statement names, found from the tokens around `FROM`, `JOIN`, `INTO`, `UPDATE` and `TABLE`.
//!
//! Like the fingerprinter this is a lexer heuristic, not a parser: it is used to group divergences (a write that
//! diverged, then reads of the same table) and to match expectations, where an occasional miss only changes how a
//! report is grouped.

use crate::lexer::{Token, TokenKind, tokenize};
use crate::{Dialect, StatementKind, statement_kind};

/// Tables named by a statement, lowercased, without the schema, in order of first appearance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tables {
    /// The table an `INSERT`, `REPLACE`, `UPDATE` or `DELETE` writes (or that DDL changes).
    pub written: Option<String>,
    /// Every table named, the written one included.
    pub all: Vec<String>,
}

/// Words that cannot be a table name where one is expected (`FROM (SELECT …`, `INSERT INTO t SELECT …`).
const NOT_TABLES: &[&str] = &[
    "select",
    "dual",
    "lateral",
    "where",
    "set",
    "values",
    "value",
    "on",
    "using",
    "ignore",
    "low_priority",
    "delayed",
    "high_priority",
    "quick",
    "if",
    "exists",
    "not",
    "only",
    "temporary",
    "unnest",
    "json_table",
];

fn ident(sql: &str, t: &Token) -> Option<String> {
    match t.kind {
        TokenKind::Word => {
            let w = t.text(sql);
            (!w.starts_with('@') && !NOT_TABLES.iter().any(|n| w.eq_ignore_ascii_case(n))).then(|| w.to_lowercase())
        }
        TokenKind::PlainQuotedIdent => Some(t.text(sql).to_lowercase()),
        TokenKind::QuotedIdent => {
            let w = t.text(sql);
            Some(w.get(1..w.len().saturating_sub(1)).unwrap_or(w).to_owned())
        }
        _ => None,
    }
}

/// A possibly qualified name at `i` (`t`, `db.t`): the table part and the index after it.
fn table_at(sql: &str, tokens: &[Token], mut i: usize) -> Option<(String, usize)> {
    let mut name = ident(sql, tokens.get(i)?)?;
    i += 1;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Punct(".")) {
        let Some(next) = tokens.get(i + 1).and_then(|t| ident(sql, t)) else { break };
        name = next;
        i += 2;
    }
    Some((name, i))
}

/// The tables a statement names. See the module documentation.
pub fn tables(sql: &str, dialect: Dialect) -> Tables {
    let tokens = tokenize(sql, dialect);
    let kind = statement_kind(sql, dialect);
    let mut out = Tables::default();
    let push = |out: &mut Tables, name: String| {
        if !out.all.contains(&name) {
            out.all.push(name);
        }
    };
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let is = |w: &str| t.is_word(sql, w);
        let list = is("from");
        if list || is("join") || is("into") || is("update") || is("table") {
            let mut j = i + 1;
            // `UPDATE LOW_PRIORITY t`, `INSERT IGNORE INTO t`, `DROP TABLE IF EXISTS t`
            while tokens
                .get(j)
                .is_some_and(|t| ["low_priority", "ignore", "if", "exists", "only"].iter().any(|w| t.is_word(sql, w)))
            {
                j += 1;
            }
            let mut first = true;
            while let Some((name, after)) = table_at(sql, &tokens, j) {
                let writes_here = first
                    && out.written.is_none()
                    && match kind {
                        StatementKind::Write => {
                            is("into") || is("update") || (is("from") && first_word(sql, &tokens, "delete"))
                        }
                        StatementKind::Ddl => is("table"),
                        _ => false,
                    };
                if writes_here {
                    out.written = Some(name.clone());
                }
                push(&mut out, name);
                first = false;
                j = after;
                if !list {
                    break;
                }
                // `FROM a x, b AS y`: skip an alias, continue after a comma.
                if tokens.get(j).is_some_and(|t| t.is_word(sql, "as")) {
                    j += 1;
                }
                if tokens.get(j).is_some_and(|t| t.kind == TokenKind::Word && ident(sql, t).is_some())
                    && !tokens.get(j).is_some_and(|t| is_clause(sql, t))
                {
                    j += 1;
                }
                if tokens.get(j).is_some_and(|t| t.kind == TokenKind::Punct(",")) {
                    j += 1;
                } else {
                    break;
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

fn first_word(sql: &str, tokens: &[Token], w: &str) -> bool {
    tokens.iter().find(|t| t.kind == TokenKind::Word).is_some_and(|t| t.is_word(sql, w))
}

/// Words that start the next clause rather than being an alias.
fn is_clause(sql: &str, t: &Token) -> bool {
    [
        "where",
        "join",
        "inner",
        "left",
        "right",
        "cross",
        "natural",
        "straight_join",
        "on",
        "using",
        "group",
        "order",
        "limit",
        "having",
        "union",
        "for",
        "lock",
        "window",
        "into",
        "set",
        "partition",
        "force",
        "use",
        "ignore",
    ]
    .iter()
    .any(|w| t.is_word(sql, w))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(sql: &str) -> (Option<String>, Vec<String>) {
        let x = tables(sql, Dialect::MySql);
        (x.written, x.all)
    }

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn reads() {
        assert_eq!(t("SELECT * FROM orders WHERE id = 1"), (None, v(&["orders"])));
        assert_eq!(
            t("select * from shop.`Orders` o join customers c on c.id = o.cid"),
            (None, v(&["orders", "customers"]))
        );
        assert_eq!(t("SELECT 1 FROM a x, b AS y, c WHERE 1"), (None, v(&["a", "b", "c"])));
        assert_eq!(t("SELECT * FROM (SELECT id FROM t) s"), (None, v(&["t"])));
        assert_eq!(t("SELECT 1"), (None, v(&[])));
        assert_eq!(t("SELECT 1 FROM dual"), (None, v(&[])));
    }

    #[test]
    fn writes() {
        assert_eq!(t("INSERT INTO orders (a) VALUES (1)"), (Some("orders".into()), v(&["orders"])));
        assert_eq!(
            t("INSERT IGNORE INTO shop.orders SELECT * FROM tmp"),
            (Some("orders".into()), v(&["orders", "tmp"]))
        );
        assert_eq!(
            t("UPDATE low_priority orders o JOIN c ON 1 SET a = 1"),
            (Some("orders".into()), v(&["orders", "c"]))
        );
        assert_eq!(t("DELETE FROM orders WHERE id = ?"), (Some("orders".into()), v(&["orders"])));
        assert_eq!(t("REPLACE INTO `t` VALUES (1)"), (Some("t".into()), v(&["t"])));
        assert_eq!(t("ALTER TABLE orders ADD COLUMN x INT"), (Some("orders".into()), v(&["orders"])));
    }
}
