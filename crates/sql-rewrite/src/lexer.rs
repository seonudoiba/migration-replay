//! A forgiving SQL lexer: it never fails, and anything it does not recognize becomes punctuation or is skipped.
//! Tokens are byte ranges into the input, so lexing allocates only the token vector.

use crate::Dialect;

/// What a token is. Text is not copied: [`Token`] holds a byte range into the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// A keyword, unquoted identifier or variable (`@x`, `@@sql_mode`). Compare case-insensitively.
    Word,
    /// A MySQL backtick identifier around a plain name (`` `orders` ``): fingerprinted as the bare name.
    PlainQuotedIdent,
    /// Any other quoted identifier; fingerprinted with its quotes and case.
    QuotedIdent,
    /// A string, number, hex, bit or dollar-quoted literal.
    Literal,
    /// `?` (MySQL) or `$n` (PostgreSQL).
    Placeholder,
    /// An operator or punctuation, up to three characters.
    Punct(&'static str),
}

/// A token: its kind and its byte range in the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The token's source text.
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.start..self.end]
    }

    /// Whether this is a word equal to `w` (ASCII case-insensitive).
    pub fn is_word(&self, sql: &str, w: &str) -> bool {
        self.kind == TokenKind::Word && self.text(sql).eq_ignore_ascii_case(w)
    }
}

/// Words after which a `-` or `+` is a sign, not a binary operator.
const SIGN_CONTEXT_WORDS: &[&str] = &[
    "select", "where", "and", "or", "not", "values", "set", "by", "on", "when", "then", "else", "in", "like",
    "between", "is", "return", "returns", "limit", "offset", "having", "case", "if", "interval", "as", "default",
    "exists", "any", "all", "some", "to", "from", "regexp", "div", "mod", "xor",
];

const PUNCT3: &[&str] = &["<=>", "->>", "!~*"];
const PUNCT2: &[&str] =
    &["<=", ">=", "<>", "!=", "||", "&&", "::", ":=", "->", "<<", ">>", "~*", "!~", "@>", "<@", "?|", "?&", "#>", "=>"];
const PUNCT1: &str = "(),;.=<>+-*/%^&|~!:[]{}@#?$\\";

/// Split SQL into tokens. Comments and whitespace are dropped.
pub fn tokenize(sql: &str, dialect: Dialect) -> Vec<Token> {
    let b = sql.as_bytes();
    let n = b.len();
    let mut out: Vec<Token> = Vec::with_capacity(n / 4 + 4);
    let mut i = 0;
    let tok = |kind, start, end| Token { kind, start, end };

    while i < n {
        let c = b[i];
        let next = b.get(i + 1).copied();

        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Comments
        if c == b'-' && next == Some(b'-') {
            // MySQL needs whitespace (or the end) after `--`: `1--1` is arithmetic. PostgreSQL does not.
            let after = b.get(i + 2).copied();
            if dialect == Dialect::Postgres || after.is_none_or(|a| a.is_ascii_whitespace()) {
                i = skip_to_eol(b, i);
                continue;
            }
        }
        if c == b'#' && dialect == Dialect::MySql {
            i = skip_to_eol(b, i);
            continue;
        }
        if c == b'/' && next == Some(b'*') {
            i = match find(b, i + 2, b"*/") {
                Some(end) => end + 2,
                None => n,
            };
            continue;
        }

        // Prefixed strings: x'..', b'..', n'..', e'..' (PostgreSQL escape strings).
        if matches!(c, b'x' | b'X' | b'b' | b'B' | b'n' | b'N' | b'e' | b'E') && next == Some(b'\'') {
            let backslash = dialect == Dialect::MySql || matches!(c, b'e' | b'E');
            let start = i;
            i = skip_quoted(b, i + 1, b'\'', backslash);
            push_literal(&mut out, sql, start, i);
            continue;
        }

        // Strings and quoted identifiers
        if c == b'\'' {
            let start = i;
            i = skip_quoted(b, i, b'\'', dialect == Dialect::MySql);
            push_literal(&mut out, sql, start, i);
            continue;
        }
        if c == b'"' {
            let start = i;
            i = skip_quoted(b, i, b'"', dialect == Dialect::MySql);
            match dialect {
                Dialect::MySql => push_literal(&mut out, sql, start, i),
                Dialect::Postgres => out.push(tok(TokenKind::QuotedIdent, start, i)),
            }
            continue;
        }
        if c == b'`' {
            let start = i;
            i = skip_quoted(b, i, b'`', false);
            let closed = i - start >= 2 && b[i - 1] == b'`';
            let inner = if closed { &b[start + 1..i - 1] } else { &b[start + 1..i] };
            let plain = closed
                && !inner.is_empty()
                && inner.iter().all(|x| x.is_ascii_alphanumeric() || *x == b'_' || *x == b'$');
            if plain {
                out.push(tok(TokenKind::PlainQuotedIdent, start + 1, i - 1));
            } else {
                out.push(tok(TokenKind::QuotedIdent, start, i));
            }
            continue;
        }

        // PostgreSQL $1 placeholders and $tag$ … $tag$ strings
        if c == b'$' && dialect == Dialect::Postgres {
            if next.is_some_and(|d| d.is_ascii_digit()) {
                let start = i;
                i += 1;
                while i < n && b[i].is_ascii_digit() {
                    i += 1;
                }
                out.push(tok(TokenKind::Placeholder, start, i));
                continue;
            }
            if let Some(end_tag) = dollar_tag(b, i) {
                let start = i;
                let tag = &b[i..end_tag];
                i = match find(b, end_tag, tag) {
                    Some(close) => close + tag.len(),
                    None => n,
                };
                push_literal(&mut out, sql, start, i);
                continue;
            }
        }

        if c == b'?' && dialect == Dialect::MySql {
            out.push(tok(TokenKind::Placeholder, i, i + 1));
            i += 1;
            continue;
        }

        // Numbers
        let starts_number =
            c.is_ascii_digit() || (c == b'.' && next.is_some_and(|d| d.is_ascii_digit()) && !after_operand(&out));
        if starts_number {
            let start = i;
            i = skip_number(b, i);
            push_literal(&mut out, sql, start, i);
            continue;
        }

        // Words and variables
        if is_word_start(c) {
            let start = i;
            while i < n && is_word_byte(b[i]) {
                i += 1;
            }
            out.push(tok(TokenKind::Word, start, i));
            continue;
        }
        if c == b'@' {
            let start = i;
            let mut j = i + 1;
            if j < n && b[j] == b'@' {
                j += 1;
            }
            if j < n && matches!(b[j], b'\'' | b'"' | b'`') {
                // @'quoted' user variable
                i = skip_quoted(b, j, b[j], false);
                out.push(tok(TokenKind::Word, start, i));
                continue;
            }
            if j < n && is_word_byte(b[j]) {
                while j < n && (is_word_byte(b[j]) || b[j] == b'.') {
                    j += 1;
                }
                i = j;
                out.push(tok(TokenKind::Word, start, i));
                continue;
            }
            // A bare `@` is an operator (PostgreSQL `@>` is matched below).
        }

        // Punctuation
        let rest = &b[i..];
        if let Some(p) = PUNCT3.iter().find(|p| rest.starts_with(p.as_bytes())) {
            out.push(tok(TokenKind::Punct(p), i, i + 3));
            i += 3;
            continue;
        }
        if let Some(p) = PUNCT2.iter().find(|p| rest.starts_with(p.as_bytes())) {
            out.push(tok(TokenKind::Punct(p), i, i + 2));
            i += 2;
            continue;
        }
        if let Some(pos) = PUNCT1.bytes().position(|p| p == c) {
            out.push(tok(TokenKind::Punct(&PUNCT1[pos..pos + 1]), i, i + 1));
            i += 1;
            continue;
        }
        // Anything else (stray control bytes): skip the whole UTF-8 character.
        i = (i + utf8_len(c)).min(n);
        while i < n && !sql.is_char_boundary(i) {
            i += 1;
        }
    }
    out
}

/// Push a literal, folding a preceding sign into it when the sign is unary.
fn push_literal(out: &mut Vec<Token>, sql: &str, start: usize, end: usize) {
    let mut start = start;
    if let Some(Token { kind: TokenKind::Punct(p), start: sign_start, .. }) = out.last().copied()
        && (p == "-" || p == "+")
    {
        let before = out.len().checked_sub(2).map(|k| out[k]);
        let unary = match before.map(|t| t.kind) {
            None => true,
            Some(TokenKind::Punct(q)) => q != ")" && q != "]",
            Some(TokenKind::Word) => {
                let w = before.expect("some").text(sql);
                SIGN_CONTEXT_WORDS.iter().any(|k| k.eq_ignore_ascii_case(w))
            }
            Some(_) => false,
        };
        if unary {
            out.pop();
            start = sign_start;
        }
    }
    out.push(Token { kind: TokenKind::Literal, start, end });
}

/// Whether the last token ends an operand (so a following `.` is member access, not a decimal point).
fn after_operand(out: &[Token]) -> bool {
    matches!(
        out.last().map(|t| t.kind),
        Some(
            TokenKind::Word
                | TokenKind::PlainQuotedIdent
                | TokenKind::QuotedIdent
                | TokenKind::Literal
                | TokenKind::Placeholder
                | TokenKind::Punct(")")
        )
    )
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

fn utf8_len(first: u8) -> usize {
    match first {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

fn skip_to_eol(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i] != b'\n' {
        i += 1;
    }
    i
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from > b.len() {
        return None;
    }
    b[from..].windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

/// Skip a quoted run starting at the opening quote `b[i]`. A doubled quote is an escaped quote; with `backslash`,
/// `\x` escapes too. Returns the index just past the closing quote, or the end of input.
fn skip_quoted(b: &[u8], i: usize, quote: u8, backslash: bool) -> usize {
    let mut j = i + 1;
    while j < b.len() {
        let c = b[j];
        if backslash && c == b'\\' {
            j += 2;
            continue;
        }
        if c == quote {
            if b.get(j + 1) == Some(&quote) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    b.len()
}

/// `$tag$` or `$$` at `i`: returns the index just past the opening tag.
fn dollar_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    if j < b.len() && b[j] == b'$' {
        // A tag may not start with a digit ($1 is a placeholder, handled before).
        if j > i + 1 && b[i + 1].is_ascii_digit() {
            return None;
        }
        Some(j + 1)
    } else {
        None
    }
}

fn skip_number(b: &[u8], mut i: usize) -> usize {
    let n = b.len();
    if b[i] == b'0' && i + 1 < n && matches!(b[i + 1], b'x' | b'X' | b'b' | b'B') {
        let hex = matches!(b[i + 1], b'x' | b'X');
        let mut j = i + 2;
        while j < n && (if hex { b[j].is_ascii_hexdigit() } else { matches!(b[j], b'0' | b'1') }) {
            j += 1;
        }
        if j > i + 2 {
            return j;
        }
    }
    while i < n && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < n && b[i] == b'.' {
        i += 1;
        while i < n && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < n && matches!(b[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < n && matches!(b[j], b'+' | b'-') {
            j += 1;
        }
        if j < n && b[j].is_ascii_digit() {
            while j < n && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    // `1abc` is an identifier in MySQL; swallow trailing word bytes so it stays one token.
    while i < n && is_word_byte(b[i]) {
        i += 1;
    }
    i
}
