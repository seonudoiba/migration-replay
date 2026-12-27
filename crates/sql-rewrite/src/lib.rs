//! SQL fingerprinting and statement classification.
//!
//! A *fingerprint* is a statement with every literal replaced by `?`, comments removed, whitespace collapsed,
//! keywords and unquoted identifiers lowercased, and lists of literals collapsed to `(?+)`. Two executions of the
//! same query with different values share a fingerprint, and so do the prepared form (`id = ?`) and the expanded
//! form a log records (`id = 42`).
//!
//! The fingerprinter is a lexer, not a parser: it never fails, whatever the input, which matters for logs that hold
//! vendor syntax, truncated statements or garbage. Tenant Guard and Migration Replay must use the same function so a
//! fingerprint is identical in both tools.

mod lexer;
mod tables;

pub use lexer::{Token, TokenKind, tokenize};
pub use tables::{Tables, tables};

/// SQL dialect. It changes how double quotes, `#`, `?` and `$` are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Dialect {
    /// MySQL and MariaDB: `"…"` is a string, `` `…` `` an identifier, `#` starts a comment, `?` is a placeholder.
    #[default]
    MySql,
    /// PostgreSQL: `"…"` is an identifier, `$1` a placeholder, `$tag$…$tag$` a string.
    Postgres,
}

/// The normalized text of a statement. See the crate documentation.
pub fn fingerprint(sql: &str, dialect: Dialect) -> String {
    let tokens = tokenize(sql, dialect);
    let mut pieces: Vec<Piece> = Vec::with_capacity(tokens.len());
    for t in &tokens {
        pieces.push(match t.kind {
            TokenKind::Word | TokenKind::PlainQuotedIdent => Piece::Lower(t.start, t.end),
            TokenKind::QuotedIdent => Piece::Raw(t.start, t.end),
            TokenKind::Literal | TokenKind::Placeholder => Piece::Q,
            TokenKind::Punct(p) => Piece::Punct(p),
        });
    }
    while matches!(pieces.last(), Some(Piece::Punct(";"))) {
        pieces.pop();
    }
    let pieces = collapse_lists(pieces);
    join(sql, &pieces)
}

/// A stable 64-bit hash of a fingerprint's text (XXH3).
pub fn fingerprint_hash(fingerprint: &str) -> u64 {
    xxhash_rust::xxh3::xxh3_64(fingerprint.as_bytes())
}

/// What a statement does, judged by its first keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatementKind {
    /// `SELECT`, `SHOW`, `EXPLAIN`, a `WITH` that only reads, …
    Read,
    /// `INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `CALL`, `LOAD`, `COPY`, a `WITH` that writes, …
    Write,
    /// `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `RENAME`, `GRANT`, …
    Ddl,
    /// `BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, …
    Transaction,
    /// `SET`, `USE`, `RESET`, `DISCARD`, …
    Session,
    /// Anything else, including empty input.
    Other,
}

impl StatementKind {
    /// Whether the statement may change data or schema. Used to keep all writes when sampling sessions.
    pub fn is_write(self) -> bool {
        matches!(self, StatementKind::Write | StatementKind::Ddl)
    }
}

/// Classify a statement by its first keyword.
pub fn statement_kind(sql: &str, dialect: Dialect) -> StatementKind {
    let tokens = tokenize(sql, dialect);
    let Some(first) = tokens.iter().find(|t| t.kind == TokenKind::Word) else {
        return StatementKind::Other;
    };
    let word = first.text(sql).as_bytes();
    let mut buf = [0u8; 16];
    if word.len() > buf.len() {
        return StatementKind::Other;
    }
    let lower = &mut buf[..word.len()];
    lower.copy_from_slice(word);
    lower.make_ascii_lowercase();
    match &*lower {
        b"select" | b"show" | b"describe" | b"desc" | b"explain" | b"values" | b"table" | b"help" | b"checksum" => {
            StatementKind::Read
        }
        b"with" => {
            let writes =
                tokens.iter().any(|t| ["insert", "update", "delete", "merge"].iter().any(|w| t.is_word(sql, w)));
            if writes { StatementKind::Write } else { StatementKind::Read }
        }
        b"insert" | b"update" | b"delete" | b"replace" | b"merge" | b"load" | b"call" | b"copy" | b"do"
        | b"handler" | b"upsert" => StatementKind::Write,
        b"create" | b"alter" | b"drop" | b"truncate" | b"rename" | b"comment" | b"grant" | b"revoke" | b"optimize"
        | b"analyze" | b"repair" | b"reindex" | b"cluster" | b"vacuum" | b"refresh" => StatementKind::Ddl,
        b"begin" | b"start" | b"commit" | b"rollback" | b"savepoint" | b"release" | b"xa" | b"end" | b"abort"
        | b"lock" | b"unlock" | b"prepare" | b"execute" | b"deallocate" => StatementKind::Transaction,
        b"set" | b"use" | b"reset" | b"discard" | b"listen" | b"unlisten" | b"notify" | b"flush" | b"kill" => {
            StatementKind::Session
        }
        _ => StatementKind::Other,
    }
}

/// A piece of fingerprint output: a span of the input, or fixed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece {
    /// Input span, written lowercased.
    Lower(usize, usize),
    /// Input span, written as is.
    Raw(usize, usize),
    /// `?`
    Q,
    /// `(?+)`
    List,
    Punct(&'static str),
}

/// Collapse `( ? , ? , … )` to `(?+)`, and runs of `(?+) , (?+) , …` to one `(?+)`.
fn collapse_lists(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
    let mut i = 0;
    while i < pieces.len() {
        if pieces[i] == Piece::Punct("(") {
            let mut j = i + 1;
            let mut ok = false;
            while j < pieces.len() && pieces[j] == Piece::Q {
                j += 1;
                match pieces.get(j) {
                    Some(Piece::Punct(")")) => {
                        ok = true;
                        break;
                    }
                    Some(Piece::Punct(",")) => j += 1,
                    _ => break,
                }
            }
            if ok {
                // Multi-row VALUES: (?+), (?+) → (?+)
                if out.len() >= 2 && out[out.len() - 1] == Piece::Punct(",") && out[out.len() - 2] == Piece::List {
                    out.pop();
                } else {
                    out.push(Piece::List);
                }
                i = j + 1;
                continue;
            }
        }
        out.push(pieces[i]);
        i += 1;
    }
    out
}

fn join(sql: &str, pieces: &[Piece]) -> String {
    let mut s = String::with_capacity(sql.len().min(4096));
    let mut prev: Option<Piece> = None;
    for &p in pieces {
        if let Some(q) = prev {
            let no_space = matches!(p, Piece::Punct("," | ")" | "." | ";")) || matches!(q, Piece::Punct("(" | "."));
            if !no_space {
                s.push(' ');
            }
        }
        match p {
            Piece::Lower(a, b) => {
                let text = &sql[a..b];
                if text.bytes().any(|c| c.is_ascii_uppercase()) {
                    s.extend(text.chars().map(|c| c.to_ascii_lowercase()));
                } else {
                    s.push_str(text);
                }
            }
            Piece::Raw(a, b) => s.push_str(&sql[a..b]),
            Piece::Q => s.push('?'),
            Piece::List => s.push_str("(?+)"),
            Piece::Punct(x) => s.push_str(x),
        }
        prev = Some(p);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(sql: &str) -> String {
        fingerprint(sql, Dialect::MySql)
    }

    #[test]
    fn literals_become_placeholders() {
        assert_eq!(fp("SELECT * FROM t WHERE id = 42"), "select * from t where id = ?");
        assert_eq!(fp("select * from t where name = 'O''Brien'"), "select * from t where name = ?");
        assert_eq!(fp(r#"SELECT * FROM t WHERE a = "x\"y" AND b = 1.5e3"#), "select * from t where a = ? and b = ?");
        assert_eq!(fp("SELECT 0xFF, x'0A', b'01', N'abc'"), "select ?, ?, ?, ?");
    }

    #[test]
    fn prepared_and_expanded_forms_match() {
        assert_eq!(fp("SELECT * FROM t WHERE id = ?"), fp("select *   from t\n where id=7"));
    }

    #[test]
    fn negative_numbers_fold_into_the_literal() {
        assert_eq!(fp("SELECT * FROM t WHERE x = -5"), "select * from t where x = ?");
        assert_eq!(fp("SELECT a - 5 FROM t"), "select a - ? from t");
        assert_eq!(fp("SELECT * FROM t WHERE x IN (-1, 2)"), "select * from t where x in (?+)");
    }

    #[test]
    fn lists_collapse() {
        assert_eq!(fp("SELECT * FROM t WHERE id IN (1,2,3)"), fp("SELECT * FROM t WHERE id IN (9)"));
        assert_eq!(fp("INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y'), (3, 'z')"), "insert into t (a, b) values (?+)");
        assert_eq!(fp("INSERT INTO t VALUES (1, 'x')"), fp("INSERT INTO t VALUES (1,'x'),(2,'y')"));
    }

    #[test]
    fn comments_and_quoting_are_dropped() {
        assert_eq!(
            fp("/* app:checkout */ SELECT `Orders`.id FROM `Orders` -- trailing\n WHERE 1 # mysql comment"),
            "select orders.id from orders where ?"
        );
        assert_eq!(fp("SELECT 1;"), "select ?");
    }

    #[test]
    fn identifiers_with_digits_are_kept() {
        assert_eq!(fp("SELECT c1 FROM t2 WHERE t2.c1 = 3"), "select c1 from t2 where t2.c1 = ?");
    }

    #[test]
    fn postgres_dialect() {
        let pg = |s| fingerprint(s, Dialect::Postgres);
        assert_eq!(pg(r#"SELECT "Name" FROM users WHERE id = $1"#), r#"select "Name" from users where id = ?"#);
        assert_eq!(pg("SELECT $$it's$$, E'a\\'b', '1'::int"), "select ?, ?, ? :: int");
        assert_eq!(pg("SELECT * FROM t WHERE id = $1"), pg("SELECT * FROM t WHERE id = 12"));
    }

    #[test]
    fn never_panics_on_garbage() {
        for s in ["'unterminated", "/* open", "`open", "$$open", "\u{1F600} SELECT", "", "  ", "x'", "--"] {
            let _ = fingerprint(s, Dialect::MySql);
            let _ = fingerprint(s, Dialect::Postgres);
        }
    }

    #[test]
    fn hash_is_stable() {
        let f = fp("SELECT * FROM t WHERE id = 1");
        assert_eq!(fingerprint_hash(&f), fingerprint_hash("select * from t where id = ?"));
    }

    #[test]
    fn kinds() {
        let k = |s| statement_kind(s, Dialect::MySql);
        assert_eq!(k("SELECT 1"), StatementKind::Read);
        assert_eq!(k("(SELECT 1) UNION (SELECT 2)"), StatementKind::Read);
        assert_eq!(k("/* x */ insert into t values (1)"), StatementKind::Write);
        assert_eq!(k("WITH x AS (SELECT 1) UPDATE t SET a = 1"), StatementKind::Write);
        assert_eq!(k("ALTER TABLE t ADD c INT"), StatementKind::Ddl);
        assert_eq!(k("COMMIT"), StatementKind::Transaction);
        assert_eq!(k("SET NAMES utf8mb4"), StatementKind::Session);
        assert_eq!(k(""), StatementKind::Other);
        assert!(k("DELETE FROM t").is_write());
        assert!(!k("SELECT 1").is_write());
    }
}
