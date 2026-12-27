//! What a shadow answered, reduced to something comparable: result sets become two BLAKE3 hashes over a canonical row
//! encoding, one order-sensitive and one order-insensitive (a sum of row hashes, so equal multisets hash equal).

use mysql::Value;
use serde::{Deserialize, Serialize};

/// MySQL column type codes of approximate numbers.
const MYSQL_TYPE_FLOAT: u8 = 4;
const MYSQL_TYPE_DOUBLE: u8 = 5;
/// Rows kept per result for reports.
const SAMPLE_ROWS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    pub type_code: u8,
}

/// B's result with the columns the migration added left out, to tell an additive change (`SELECT *` gains a column)
/// from a changed result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projected {
    pub columns: Vec<ColumnInfo>,
    #[serde(with = "hex32")]
    pub ordered: [u8; 32],
    #[serde(with = "hex32")]
    pub unordered: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    Ok {
        affected_rows: u64,
        last_insert_id: Option<u64>,
        warnings: u16,
    },
    Rows {
        columns: Vec<ColumnInfo>,
        row_count: u64,
        #[serde(with = "hex32")]
        ordered: [u8; 32],
        #[serde(with = "hex32")]
        unordered: [u8; 32],
        warnings: u16,
        /// The first rows, as text, for reports.
        sample: Vec<Vec<String>>,
        /// Set when the result had columns the migration added.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projected: Option<Box<Projected>>,
    },
    Error {
        code: u16,
        sqlstate: String,
        message: String,
    },
    /// An execution of a prepared statement that failed to prepare on this shadow.
    NotPrepared,
    /// The replayer itself failed (connection lost, protocol error): not the database's answer.
    ToolError {
        message: String,
    },
}

mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(h: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        let text: String = h.iter().map(|b| format!("{b:02x}")).collect();
        s.serialize_str(&text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let text = String::deserialize(d)?;
        let mut out = [0u8; 32];
        if text.len() != 64 {
            return Err(serde::de::Error::custom("expected 64 hex digits"));
        }
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(serde::de::Error::custom)?;
        }
        Ok(out)
    }
}

impl Outcome {
    pub fn is_error(&self) -> bool {
        matches!(self, Outcome::Error { .. })
    }

    /// A database answer (rows or OK), as opposed to an error or a replayer problem: its latency is comparable.
    pub fn is_answer(&self) -> bool {
        matches!(self, Outcome::Ok { .. } | Outcome::Rows { .. })
    }

    pub fn warnings(&self) -> u16 {
        match self {
            Outcome::Ok { warnings, .. } | Outcome::Rows { warnings, .. } => *warnings,
            _ => 0,
        }
    }

    /// One line for reports.
    pub fn brief(&self) -> String {
        match self {
            Outcome::Ok { affected_rows, last_insert_id, warnings } => {
                let mut s = format!("OK, {affected_rows} rows affected");
                if let Some(id) = last_insert_id.filter(|id| *id > 0) {
                    s.push_str(&format!(", last insert id {id}"));
                }
                if *warnings > 0 {
                    s.push_str(&format!(", {warnings} warnings"));
                }
                s
            }
            Outcome::Rows { columns, row_count, .. } => {
                let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
                format!("{row_count} rows ({})", names.join(", "))
            }
            Outcome::Error { code, sqlstate, message } => format!("ERROR {code} ({sqlstate}): {message}"),
            Outcome::NotPrepared => "statement was not prepared (PREPARE failed)".into(),
            Outcome::ToolError { message } => format!("replayer error: {message}"),
        }
    }

    /// The first sampled row that differs between two result sets, for reports.
    pub fn first_difference<'a>(&'a self, other: &'a Outcome) -> Option<(&'a [String], &'a [String])> {
        let (Outcome::Rows { sample: x, .. }, Outcome::Rows { sample: y, .. }) = (self, other) else { return None };
        x.iter().zip(y).find(|(r, s)| r != s).map(|(r, s)| (r.as_slice(), s.as_slice()))
    }

    pub(crate) fn from_mysql_error(e: mysql::Error) -> Result<Outcome, String> {
        match e {
            mysql::Error::MySqlError(e) => Ok(Outcome::Error { code: e.code, sqlstate: e.state, message: e.message }),
            other => Err(other.to_string()),
        }
    }
}

/// Accumulates rows into the two hashes.
pub(crate) struct RowHasher {
    full: Hashes,
    /// Hashes without the hidden columns, once a result set had any.
    projected: Option<(Hashes, Vec<ColumnInfo>)>,
    count: u64,
    buf: Vec<u8>,
    sample: Vec<Vec<String>>,
}

struct Hashes {
    ordered: blake3::Hasher,
    unordered: [u64; 4],
}

impl Hashes {
    fn new() -> Self {
        Hashes { ordered: blake3::Hasher::new(), unordered: [0; 4] }
    }

    fn add(&mut self, encoded: &[u8]) {
        let h = blake3::hash(encoded);
        let bytes = h.as_bytes();
        self.ordered.update(bytes);
        let (chunks, _) = bytes.as_chunks::<8>();
        for (lane, chunk) in self.unordered.iter_mut().zip(chunks) {
            *lane = lane.wrapping_add(u64::from_le_bytes(*chunk));
        }
    }

    fn finish(self) -> ([u8; 32], [u8; 32]) {
        let mut unordered = [0u8; 32];
        for (i, lane) in self.unordered.iter().enumerate() {
            unordered[i * 8..i * 8 + 8].copy_from_slice(&lane.to_le_bytes());
        }
        (*self.ordered.finalize().as_bytes(), unordered)
    }
}

impl RowHasher {
    pub(crate) fn new() -> Self {
        RowHasher { full: Hashes::new(), projected: None, count: 0, buf: Vec::with_capacity(256), sample: Vec::new() }
    }

    /// Start hashing without the columns where `hidden` is true too. Call before the first row; the projection
    /// covers the whole result.
    pub(crate) fn hide(&mut self, columns: &[ColumnInfo], hidden: &[bool]) {
        let (_, kept) = self.projected.get_or_insert_with(|| (Hashes::new(), Vec::new()));
        kept.extend(columns.iter().zip(hidden).filter(|(_, h)| !**h).map(|(c, _)| c.clone()));
    }

    /// Hash one row. `hidden` is empty, or has one flag per column.
    pub(crate) fn add(&mut self, row: &[Value], types: &[u8], hidden: &[bool]) {
        self.buf.clear();
        for (i, v) in row.iter().enumerate() {
            let approx = matches!(types.get(i), Some(&MYSQL_TYPE_FLOAT) | Some(&MYSQL_TYPE_DOUBLE));
            encode(&mut self.buf, v, approx);
        }
        self.full.add(&self.buf);
        if let Some((p, _)) = self.projected.as_mut() {
            self.buf.clear();
            for (i, v) in row.iter().enumerate() {
                if !hidden.get(i).copied().unwrap_or(false) {
                    let approx = matches!(types.get(i), Some(&MYSQL_TYPE_FLOAT) | Some(&MYSQL_TYPE_DOUBLE));
                    encode(&mut self.buf, v, approx);
                }
            }
            p.add(&self.buf);
        }
        self.count += 1;
        if self.sample.len() < SAMPLE_ROWS {
            self.sample.push(row.iter().map(render).collect());
        }
    }

    pub(crate) fn finish(self, columns: Vec<ColumnInfo>, warnings: u16) -> Outcome {
        let (ordered, unordered) = self.full.finish();
        let projected = self.projected.map(|(p, columns)| {
            let (ordered, unordered) = p.finish();
            Box::new(Projected { columns, ordered, unordered })
        });
        Outcome::Rows { columns, row_count: self.count, ordered, unordered, warnings, sample: self.sample, projected }
    }
}

/// Round an approximate number to 9 significant digits (relative tolerance about 1e-9).
fn approx(f: f64) -> String {
    if f == 0.0 || !f.is_finite() { format!("{f}") } else { format!("{f:.8e}") }
}

fn encode(buf: &mut Vec<u8>, v: &Value, approx_number: bool) {
    match v {
        Value::NULL => buf.push(0),
        Value::Bytes(b) => {
            let text = std::str::from_utf8(b).ok().filter(|_| approx_number).and_then(|s| s.trim().parse::<f64>().ok());
            match text {
                Some(f) => {
                    buf.push(5);
                    buf.extend_from_slice(approx(f).as_bytes());
                    buf.push(0);
                }
                None => {
                    buf.push(1);
                    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                    buf.extend_from_slice(b);
                }
            }
        }
        Value::Int(i) => {
            buf.push(2);
            buf.extend_from_slice(&i.to_le_bytes());
        }
        Value::UInt(u) => {
            buf.push(3);
            buf.extend_from_slice(&u.to_le_bytes());
        }
        Value::Float(f) => {
            buf.push(5);
            buf.extend_from_slice(approx(f64::from(*f)).as_bytes());
            buf.push(0);
        }
        Value::Double(f) => {
            buf.push(5);
            buf.extend_from_slice(approx(*f).as_bytes());
            buf.push(0);
        }
        Value::Date(y, mo, d, h, mi, s, us) => {
            buf.push(6);
            buf.extend_from_slice(&y.to_le_bytes());
            buf.extend_from_slice(&[*mo, *d, *h, *mi, *s]);
            buf.extend_from_slice(&us.to_le_bytes());
        }
        Value::Time(neg, d, h, mi, s, us) => {
            buf.push(7);
            buf.push(u8::from(*neg));
            buf.extend_from_slice(&d.to_le_bytes());
            buf.extend_from_slice(&[*h, *mi, *s]);
            buf.extend_from_slice(&us.to_le_bytes());
        }
    }
}

fn render(v: &Value) -> String {
    let s = match v {
        Value::NULL => "NULL".to_owned(),
        Value::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(f) => f.to_string(),
        Value::Date(y, mo, d, h, mi, s, us) => format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}"),
        Value::Time(neg, d, h, mi, s, us) => {
            format!("{}{}:{mi:02}:{s:02}.{us:06}", if *neg { "-" } else { "" }, u32::from(*h) + d * 24)
        }
    };
    if s.chars().count() > 200 { s.chars().take(199).collect::<String>() + "…" } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(data: &[&[&str]], types: &[u8]) -> Outcome {
        let mut h = RowHasher::new();
        for r in data {
            let vals: Vec<Value> = r.iter().map(|s| Value::Bytes(s.as_bytes().to_vec())).collect();
            h.add(&vals, types, &[]);
        }
        let cols = types.iter().enumerate().map(|(i, t)| ColumnInfo { name: format!("c{i}"), type_code: *t }).collect();
        h.finish(cols, 0)
    }

    fn hashes(o: &Outcome) -> ([u8; 32], [u8; 32]) {
        match o {
            Outcome::Rows { ordered, unordered, .. } => (*ordered, *unordered),
            _ => panic!(),
        }
    }

    #[test]
    fn unordered_hash_ignores_row_order_but_not_content() {
        let a = rows(&[&["1", "x"], &["2", "y"]], &[3, 253]);
        let b = rows(&[&["2", "y"], &["1", "x"]], &[3, 253]);
        let c = rows(&[&["1", "x"], &["2", "z"]], &[3, 253]);
        assert_eq!(hashes(&a).1, hashes(&b).1);
        assert_ne!(hashes(&a).0, hashes(&b).0);
        assert_ne!(hashes(&a).1, hashes(&c).1);
        // Duplicates count: {x, x} differs from {x}.
        assert_ne!(hashes(&rows(&[&["x"], &["x"]], &[253])).1, hashes(&rows(&[&["x"]], &[253])).1);
    }

    #[test]
    fn doubles_compare_with_tolerance_and_cells_do_not_run_together() {
        let a = rows(&[&["0.1000000000001"]], &[MYSQL_TYPE_DOUBLE]);
        let b = rows(&[&["0.1"]], &[MYSQL_TYPE_DOUBLE]);
        assert_eq!(hashes(&a), hashes(&b));
        let c = rows(&[&["0.1001"]], &[MYSQL_TYPE_DOUBLE]);
        assert_ne!(hashes(&a), hashes(&c));
        assert_ne!(hashes(&rows(&[&["ab", "c"]], &[253, 253])), hashes(&rows(&[&["a", "bc"]], &[253, 253])));
    }
}
