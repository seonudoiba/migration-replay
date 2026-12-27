//! Output of `mysql -N -B`: tab-separated, with `\t`, `\n`, `\\`, `\0` escaped and NULL written as `NULL`.

pub type Row = Vec<Option<String>>;

pub fn parse(out: &str) -> Vec<Row> {
    out.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).filter(|l| !l.is_empty()).map(row).collect()
}

fn row(line: &str) -> Row {
    line.split('\t').map(|f| if f == "NULL" { None } else { Some(unescape(f)) }).collect()
}

fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('b') => out.push('\u{8}'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Field `i` of a row as text (NULL and missing become "").
pub fn text(row: &Row, i: usize) -> String {
    row.get(i).cloned().flatten().unwrap_or_default()
}

/// Field `i` of a row, None for NULL or missing.
pub fn opt(row: &Row, i: usize) -> Option<String> {
    row.get(i).cloned().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_escapes_and_nulls() {
        let rows = parse("a\\tb\tNULL\tline\\nbreak\n\\\\x\t\t1\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![Some("a\tb".into()), None, Some("line\nbreak".into())]);
        assert_eq!(rows[1], vec![Some("\\x".into()), Some(String::new()), Some("1".into())]);
        assert_eq!(text(&rows[0], 1), "");
        assert_eq!(opt(&rows[0], 9), None);
    }
}
