//! The MySQL algorithm probe (design section 14.1): which `ALGORITHM` and `LOCK` each `ALTER TABLE` of the migration
//! needs.
//!
//! MySQL decides from the table definition, not its data, whether an `ALTER` can run `INSTANT`, `INPLACE` without
//! locks, or only as a table copy. So each statement is tried, with explicit `ALGORITHM` and `LOCK` clauses from the
//! cheapest to the most blocking, on an empty copy of the table as it was before the migration. The first form MySQL
//! accepts is what it picks for the statement as written. The time the statement took on the full-size shadow is
//! its duration.
//!
//! `CREATE INDEX` and `DROP INDEX` are probed as the equivalent `ALTER TABLE … ADD INDEX` / `DROP INDEX`. Statements
//! that rename the table are not probed (renames are instant). Foreign keys are left out of the copies (their names
//! must be unique in a schema), so a statement that drops one is reported as not probed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sql_rewrite::{Dialect, Token, TokenKind, tokenize};

use crate::client::Client;
use crate::migrate::LoggedStatement;
use crate::tsv::text;
use crate::{Result, ShadowError, quote_ident, quote_str};

/// Prefix of the empty table copies; they are dropped when the probe ends.
pub const PROBE_PREFIX: &str = "_mreplay_probe_";

/// What a table looked like before the migration.
#[derive(Debug, Clone, Default)]
pub struct TableBefore {
    pub create: String,
    pub rows: Option<u64>,
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    /// Index of the statement in the migration's statement list.
    pub statement: usize,
    pub sql: String,
    /// `database.table`.
    pub table: String,
    /// The cheapest algorithm MySQL accepted: `INSTANT`, `INPLACE` or `COPY`. None if the probe could not run.
    pub algorithm: Option<String>,
    /// The least restrictive lock accepted with it: `NONE`, `SHARED` or `EXCLUSIVE` (None for `INSTANT`).
    pub lock: Option<String>,
    /// `ALGORITHM=…` / `LOCK=…` clauses the statement itself has, e.g. `ALGORITHM=COPY`.
    pub written: Vec<String>,
    /// Forms MySQL refused before the accepted one, with its reason.
    pub rejected: Vec<String>,
    /// Why the probe could not run.
    pub error: Option<String>,
    /// How long the statement took during the migration (approximate, from the general log).
    pub duration_s: f64,
    /// Before the migration, from `information_schema` (estimates).
    pub table_rows: Option<u64>,
    pub table_bytes: Option<u64>,
}

impl Probe {
    /// The algorithm and lock the statement runs with: the probe's, unless the statement asks for something stricter.
    pub fn effective(&self) -> (Option<&str>, Option<&str>) {
        let written = |key: &str| {
            self.written.iter().find_map(|w| w.strip_prefix(key)).filter(|v| !v.eq_ignore_ascii_case("DEFAULT"))
        };
        let rank_alg = |a: &str| ["INSTANT", "INPLACE", "COPY"].iter().position(|x| x.eq_ignore_ascii_case(a));
        let rank_lock = |l: &str| ["NONE", "SHARED", "EXCLUSIVE"].iter().position(|x| x.eq_ignore_ascii_case(l));
        let alg = match (self.algorithm.as_deref(), written("ALGORITHM=")) {
            (Some(p), Some(w)) if rank_alg(w) > rank_alg(p) => Some(w),
            (p, _) => p,
        };
        let lock = match (self.lock.as_deref(), written("LOCK=")) {
            (p, Some(w)) if p.is_none_or(|p| rank_lock(w) > rank_lock(p)) => Some(w),
            (p, _) => p,
        };
        (alg, lock)
    }

    /// Writes to the table wait while the statement runs (a table copy, or a shared or exclusive lock).
    pub fn blocks_writes(&self) -> bool {
        match self.effective() {
            (Some(a), _) if a.eq_ignore_ascii_case("COPY") => true,
            (_, Some(l)) => l.eq_ignore_ascii_case("SHARED") || l.eq_ignore_ascii_case("EXCLUSIVE"),
            _ => false,
        }
    }

    /// Reads wait too (an exclusive lock).
    pub fn blocks_reads(&self) -> bool {
        matches!(self.effective(), (_, Some(l)) if l.eq_ignore_ascii_case("EXCLUSIVE"))
    }
}

/// The forms tried, cheapest first.
const ATTEMPTS: &[(&str, Option<&str>)] = &[
    ("INSTANT", None),
    ("INPLACE", Some("NONE")),
    ("INPLACE", Some("SHARED")),
    ("INPLACE", Some("EXCLUSIVE")),
    ("COPY", Some("SHARED")),
    ("COPY", Some("EXCLUSIVE")),
];

/// Errors that mean "not with this algorithm or lock": try the next form.
/// 1845/1846/1847: operation not supported (with reason); 1800: unknown algorithm (INSTANT before MySQL 8.0).
const REJECTIONS: &[u32] = &[1800, 1845, 1846, 1847];

/// Queries that read every base table's definition and size, run before the migration. `tables` are
/// `database.table` keys of the schema read in the same batch.
pub fn before_queries<'a>(tables: impl Iterator<Item = &'a str>, databases: &[String]) -> Vec<String> {
    let dbs = databases.iter().map(|d| quote_str(d)).collect::<Vec<_>>().join(", ");
    let mut q = vec![format!(
        "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_ROWS, DATA_LENGTH + INDEX_LENGTH FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA IN ({}) AND TABLE_TYPE = 'BASE TABLE'",
        if dbs.is_empty() { "NULL".to_owned() } else { dbs }
    )];
    for t in tables {
        if let Some((db, name)) = t.split_once('.') {
            q.push(format!("SHOW CREATE TABLE {}.{}", quote_ident(db), quote_ident(name)));
        }
    }
    q
}

/// Reads the result of [`before_queries`].
pub fn tables_before<'a>(
    tables: impl Iterator<Item = &'a str>,
    sections: &[Vec<crate::tsv::Row>],
) -> BTreeMap<String, TableBefore> {
    let mut out: BTreeMap<String, TableBefore> = BTreeMap::new();
    for (t, s) in tables.zip(sections.iter().skip(1)) {
        if let Some(r) = s.first() {
            out.insert(t.to_lowercase(), TableBefore { create: text(r, 1), ..Default::default() });
        }
    }
    for r in sections.first().into_iter().flatten() {
        let key = format!("{}.{}", text(r, 0), text(r, 1)).to_lowercase();
        if let Some(t) = out.get_mut(&key) {
            t.rows = text(r, 2).parse().ok();
            t.bytes = text(r, 3).parse().ok();
        }
    }
    out
}

/// A DDL statement the probe understands.
#[derive(Debug, Clone, PartialEq)]
struct Ddl {
    schema: Option<String>,
    table: String,
    /// The statement as `ALTER TABLE {} <specs>` with the table to fill in, without ALGORITHM/LOCK clauses.
    template: String,
    /// The ALGORITHM/LOCK clauses it had.
    written: Vec<String>,
    /// It has specifications besides ALGORITHM/LOCK (so a comma goes before the probe's clauses).
    has_specs: bool,
}

fn unquote(t: &Token, sql: &str) -> String {
    let s = t.text(sql);
    match t.kind {
        // The lexer's range for a plain backtick name already leaves the backticks out.
        TokenKind::QuotedIdent if s.len() >= 2 => s[1..s.len() - 1].replace("``", "`").replace("\"\"", "\""),
        _ => s.to_owned(),
    }
}

/// Where a token starts in the source, including the opening backtick of a plain quoted name.
fn start_of(t: &Token) -> usize {
    if t.kind == TokenKind::PlainQuotedIdent { t.start - 1 } else { t.start }
}

fn is_name(t: &Token) -> bool {
    matches!(t.kind, TokenKind::Word | TokenKind::PlainQuotedIdent | TokenKind::QuotedIdent)
}

/// `name` or `schema.name` at `i`: (schema, table, index after it).
fn table_name(tokens: &[Token], sql: &str, i: usize) -> Option<(Option<String>, String, usize)> {
    let first = tokens.get(i).filter(|t| is_name(t))?;
    if tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Punct("."))
        && let Some(second) = tokens.get(i + 2).filter(|t| is_name(t))
    {
        return Some((Some(unquote(first, sql)), unquote(second, sql), i + 3));
    }
    Some((None, unquote(first, sql), i + 1))
}

/// Remove top-level `ALGORITHM [=] x` and `LOCK [=] x` from `sql[from..]`; returns the rest and the clauses.
fn strip_options(sql: &str, tokens: &[Token], from: usize) -> (String, Vec<String>) {
    let mut cut: Vec<(usize, usize)> = Vec::new();
    let mut written = Vec::new();
    let mut depth = 0i32;
    let mut i = from;
    while i < tokens.len() {
        let t = &tokens[i];
        match t.kind {
            TokenKind::Punct("(") => depth += 1,
            TokenKind::Punct(")") => depth -= 1,
            _ => {}
        }
        let key = ["ALGORITHM", "LOCK"].into_iter().find(|k| t.is_word(sql, k));
        if depth == 0
            && let Some(key) = key
        {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|x| x.kind == TokenKind::Punct("=")) {
                j += 1;
            }
            let values: &[&str] = if key == "LOCK" {
                &["NONE", "SHARED", "EXCLUSIVE", "DEFAULT"]
            } else {
                &["INSTANT", "INPLACE", "COPY", "NOCOPY", "DEFAULT"]
            };
            if let Some(v) = tokens.get(j).filter(|v| values.iter().any(|w| v.is_word(sql, w))) {
                written.push(format!("{key}={}", v.text(sql).to_ascii_uppercase()));
                let (mut start, mut end) = (t.start, v.end);
                // Take one adjacent comma with it.
                if i > from && tokens[i - 1].kind == TokenKind::Punct(",") {
                    start = tokens[i - 1].start;
                } else if tokens.get(j + 1).is_some_and(|x| x.kind == TokenKind::Punct(",")) {
                    end = tokens[j + 1].end;
                }
                cut.push((start, end));
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    let start = tokens.get(from).map_or(sql.len(), start_of);
    let mut out = String::new();
    let mut pos = start;
    for (s, e) in cut {
        out.push_str(&sql[pos..s]);
        pos = e;
    }
    out.push_str(&sql[pos..]);
    (out.trim().trim_end_matches(';').trim().to_owned(), written)
}

/// Parse an `ALTER TABLE`, `CREATE INDEX` or `DROP INDEX`. Err(why) for one the probe skips.
fn parse(sql: &str) -> std::result::Result<Option<Ddl>, String> {
    let tokens = tokenize(sql, Dialect::MySql);
    let w = |i: usize, word: &str| tokens.get(i).is_some_and(|t| t.is_word(sql, word));
    let ddl = |schema, table, rest: String, written: Vec<String>, prefix: &str| {
        let has_specs = !rest.is_empty();
        let template = if prefix.is_empty() {
            format!("ALTER TABLE {{}} {rest}")
        } else {
            format!("ALTER TABLE {{}} {prefix} {rest}")
        };
        Some(Ddl {
            schema,
            table,
            template: template.trim_end().to_owned(),
            written,
            has_specs: has_specs || !prefix.is_empty(),
        })
    };
    if w(0, "ALTER") {
        let mut i = 1;
        while ["ONLINE", "OFFLINE", "IGNORE"].iter().any(|x| w(i, x)) {
            i += 1;
        }
        if !w(i, "TABLE") {
            return Ok(None);
        }
        let Some((schema, table, next)) = table_name(&tokens, sql, i + 1) else { return Ok(None) };
        for (k, t) in tokens.iter().enumerate().skip(next) {
            let after = tokens.get(k + 1);
            if t.is_word(sql, "RENAME")
                && !after.is_some_and(|a| ["COLUMN", "INDEX", "KEY"].iter().any(|x| a.is_word(sql, x)))
            {
                return Err("renames the table (instant)".into());
            }
            if t.is_word(sql, "FOREIGN") && tokens[..k].iter().rev().take(3).any(|p| p.is_word(sql, "DROP")) {
                return Err("drops a foreign key (foreign keys are not copied to the probe table)".into());
            }
        }
        let (rest, written) = strip_options(sql, &tokens, next);
        return Ok(ddl(schema, table, rest, written, ""));
    }
    if w(0, "CREATE") {
        let mut i = 1;
        let mut kind = String::new();
        while ["UNIQUE", "FULLTEXT", "SPATIAL"].iter().any(|x| w(i, x)) {
            kind.push_str(&tokens[i].text(sql).to_ascii_uppercase());
            kind.push(' ');
            i += 1;
        }
        if !w(i, "INDEX") {
            return Ok(None);
        }
        let Some(on) = (i + 1..tokens.len()).find(|&k| w(k, "ON")) else { return Ok(None) };
        let name_part = sql[start_of(&tokens[i + 1])..tokens[on].start].trim();
        let Some((schema, table, next)) = table_name(&tokens, sql, on + 1) else { return Ok(None) };
        let (rest, written) = strip_options(sql, &tokens, next);
        return Ok(ddl(schema, table, rest, written, &format!("ADD {kind}INDEX {name_part}")));
    }
    if w(0, "DROP") && w(1, "INDEX") {
        let Some(on) = (2..tokens.len()).find(|&k| w(k, "ON")) else { return Ok(None) };
        let name_part = sql[start_of(&tokens[2])..tokens[on].start].trim();
        let Some((schema, table, next)) = table_name(&tokens, sql, on + 1) else { return Ok(None) };
        let (rest, written) = strip_options(sql, &tokens, next);
        return Ok(ddl(schema, table, rest, written, &format!("DROP INDEX {name_part}")));
    }
    Ok(None)
}

/// `CREATE TABLE` text for an empty copy named `name`: foreign keys and the AUTO_INCREMENT counter left out.
fn copy_definition(create: &str, name: &str) -> Option<String> {
    let open = create.find('(')?;
    let close = create.rfind(')')?;
    let body = &create[open + 1..close];
    let lines: Vec<&str> = body
        .split('\n')
        .map(|l| l.trim().trim_end_matches(','))
        .filter(|l| !l.is_empty() && !l.to_ascii_uppercase().contains("FOREIGN KEY"))
        .collect();
    let tail: String = create[close + 1..]
        .split_whitespace()
        .filter(|p| !p.to_ascii_uppercase().starts_with("AUTO_INCREMENT="))
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!("CREATE TABLE {name} (\n  {}\n) {tail}", lines.join(",\n  ")))
}

fn error_code(message: &str) -> Option<u32> {
    let rest = &message[message.find("ERROR ")? + 6..];
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// The useful part of a client error: after `ERROR 1846 (0A000) at line 1: `.
fn error_text(message: &str) -> String {
    let line = message.lines().find(|l| l.contains("ERROR ")).unwrap_or(message);
    match line.find("): ").or_else(|| line.find(": ")) {
        Some(i) => {
            let s = line[i..].trim_start_matches([')', ':', ' ']);
            s.strip_prefix("at line 1: ").unwrap_or(s).to_owned()
        }
        None => line.to_owned(),
    }
}

/// Probe every DDL statement in `statements` with `client` (root on the migrated shadow). `default_db` is the schema
/// of unqualified names.
pub fn run(
    client: &Client<'_>,
    statements: &[LoggedStatement],
    before: &BTreeMap<String, TableBefore>,
    default_db: &str,
    log: &mut dyn FnMut(String),
) -> Result<Vec<Probe>> {
    let mut probes = Vec::new();
    // Probe tables already made, by `db.table`: later statements on the same table run against the same copy, which
    // has every earlier change applied.
    let mut copies: BTreeMap<String, String> = BTreeMap::new();
    let mut made: Vec<String> = Vec::new();
    let result = (|| -> Result<()> {
        for (idx, s) in statements.iter().enumerate().filter(|(_, s)| s.kind == "ddl") {
            let parsed = parse(&s.sql);
            let Ok(Some(ddl)) = &parsed else {
                if let Err(why) = parsed {
                    probes.push(skipped(idx, s, String::new(), why));
                }
                continue;
            };
            let db = ddl.schema.clone().unwrap_or_else(|| default_db.to_owned());
            let key = format!("{db}.{}", ddl.table).to_lowercase();
            let mut p = skipped(idx, s, format!("{db}.{}", ddl.table), String::new());
            p.error = None;
            p.written = ddl.written.clone();
            let Some(t) = before.get(&key) else {
                p.error = Some("the table did not exist before the migration".into());
                probes.push(p);
                continue;
            };
            p.table_rows = t.rows;
            p.table_bytes = t.bytes;
            let copy = match copies.get(&key) {
                Some(c) => c.clone(),
                None => {
                    let name =
                        format!("{}.{}", quote_ident(&db), quote_ident(&format!("{PROBE_PREFIX}{}", made.len())));
                    let Some(def) = copy_definition(&t.create, &name) else {
                        p.error = Some("could not read the table definition".into());
                        probes.push(p);
                        continue;
                    };
                    if let Err(e) = client.execute(&format!("DROP TABLE IF EXISTS {name}; {def}")) {
                        p.error = Some(format!("could not create the probe table: {}", error_text(&e.to_string())));
                        probes.push(p);
                        continue;
                    }
                    made.push(name.clone());
                    copies.insert(key.clone(), name.clone());
                    name
                }
            };
            log(format!("probing {}", crate::migrate::one_line(&s.sql, 80)));
            let base = ddl.template.replacen("{}", &copy, 1);
            for (alg, lock) in ATTEMPTS {
                let mut clause = format!("ALGORITHM={alg}");
                if let Some(l) = lock {
                    clause.push_str(&format!(", LOCK={l}"));
                }
                let sql = if ddl.has_specs { format!("{base}, {clause}") } else { format!("{base} {clause}") };
                match client.execute(&sql) {
                    Ok(()) => {
                        p.algorithm = Some((*alg).to_owned());
                        p.lock = lock.map(str::to_owned);
                        break;
                    }
                    Err(ShadowError::Client { message, .. })
                        if error_code(&message).is_some_and(|c| REJECTIONS.contains(&c)) =>
                    {
                        p.rejected.push(format!("{clause}: {}", error_text(&message)));
                    }
                    Err(ShadowError::Client { message, .. }) => {
                        p.error = Some(error_text(&message));
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
            if p.algorithm.is_none() && p.error.is_none() {
                p.error = Some("MySQL refused every algorithm".into());
            }
            probes.push(p);
        }
        Ok(())
    })();
    if !made.is_empty() {
        let drop = format!("DROP TABLE IF EXISTS {}", made.join(", "));
        if let Err(e) = client.execute(&drop) {
            log(format!("warning: could not drop the probe tables: {e}"));
        }
    }
    result.map(|()| probes)
}

fn skipped(idx: usize, s: &LoggedStatement, table: String, why: String) -> Probe {
    Probe {
        statement: idx,
        sql: s.sql.clone(),
        table,
        algorithm: None,
        lock: None,
        written: Vec::new(),
        rejected: Vec::new(),
        error: Some(why),
        duration_s: s.approx_s,
        table_rows: None,
        table_bytes: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_alters_and_index_statements() {
        let d = parse("ALTER TABLE shop.`orders` ADD COLUMN status VARCHAR(20), ALGORITHM=COPY, LOCK = SHARED;")
            .unwrap()
            .unwrap();
        assert_eq!((d.schema.as_deref(), d.table.as_str()), (Some("shop"), "orders"));
        assert_eq!(d.template, "ALTER TABLE {} ADD COLUMN status VARCHAR(20)");
        assert_eq!(d.written, ["ALGORITHM=COPY", "LOCK=SHARED"]);

        let d = parse("alter table orders algorithm=inplace, modify total decimal(14,2)").unwrap().unwrap();
        assert_eq!(d.template, "ALTER TABLE {} modify total decimal(14,2)");
        assert_eq!(d.written, ["ALGORITHM=INPLACE"]);

        let d = parse("CREATE UNIQUE INDEX idx_ref ON customers (ref) LOCK=NONE").unwrap().unwrap();
        assert_eq!(d.template, "ALTER TABLE {} ADD UNIQUE INDEX idx_ref (ref)");
        let d = parse("CREATE INDEX `idx_s` ON `orders` (`status`)").unwrap().unwrap();
        assert_eq!(d.template, "ALTER TABLE {} ADD INDEX `idx_s` (`status`)");
        let d = parse("DROP INDEX idx_status ON orders").unwrap().unwrap();
        assert_eq!(d.template, "ALTER TABLE {} DROP INDEX idx_status");

        assert!(parse("ALTER TABLE orders RENAME TO orders_old").is_err());
        assert!(parse("ALTER TABLE orders RENAME COLUMN a TO b").unwrap().is_some());
        assert!(parse("ALTER TABLE orders DROP FOREIGN KEY fk_c").is_err());
        assert_eq!(parse("CREATE TABLE x (id INT)").unwrap(), None);
    }

    #[test]
    fn copies_leave_out_foreign_keys() {
        let create = "CREATE TABLE `orders` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `cid` int,\n  PRIMARY KEY (`id`),\n  \
                      CONSTRAINT `fk_c` FOREIGN KEY (`cid`) REFERENCES `customers` (`id`)\n) ENGINE=InnoDB \
                      AUTO_INCREMENT=200001 DEFAULT CHARSET=utf8mb4";
        let c = copy_definition(create, "`shop`.`_mreplay_probe_0`").unwrap();
        assert_eq!(
            c,
            "CREATE TABLE `shop`.`_mreplay_probe_0` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `cid` int,\n  \
             PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
        );
    }

    #[test]
    fn errors_and_effective_algorithm() {
        let m = "ERROR 1846 (0A000) at line 1: ALGORITHM=INSTANT is not supported. Reason: Need to rebuild the table \
                 to change column type. Try ALGORITHM=COPY/INPLACE.";
        assert_eq!(error_code(m), Some(1846));
        assert!(error_text(m).starts_with("ALGORITHM=INSTANT is not supported. Reason: Need to rebuild"));

        let mut p = skipped(
            0,
            &LoggedStatement { at_s: 0.0, connection: 1, kind: "ddl".into(), approx_s: 3.0, sql: String::new() },
            "shop.orders".into(),
            String::new(),
        );
        p.algorithm = Some("INPLACE".into());
        p.lock = Some("NONE".into());
        assert!(!p.blocks_writes());
        p.written = vec!["ALGORITHM=COPY".into()];
        assert_eq!(p.effective(), (Some("COPY"), Some("NONE")));
        assert!(p.blocks_writes(), "as written it copies the table");
        p.written = vec!["LOCK=EXCLUSIVE".into()];
        assert!(p.blocks_reads());
    }
}
