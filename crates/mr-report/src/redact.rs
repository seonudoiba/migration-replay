//! Redaction of report samples: statement text is dropped (the fingerprint stays) and each value becomes its kind and
//! length, so a report can be shared without the data it was built from. Error messages are kept.

use mr_replay::outcome::Outcome;

use crate::IssueSample;

/// MySQL column types, by kind.
fn kind(type_code: u8) -> &'static str {
    match type_code {
        0..=5 | 8 | 9 | 13 | 16 | 246 => "num",
        7 | 10..=12 | 14 | 17..=19 => "time",
        245 => "json",
        _ => "text",
    }
}

fn value(v: &str, type_code: u8) -> String {
    if v == "NULL" {
        return v.to_owned();
    }
    match kind(type_code) {
        "text" | "json" => format!("‹{}·{}›", kind(type_code), v.chars().count()),
        k => format!("‹{k}›"),
    }
}

fn rows(rows: &mut [Vec<String>], o: &Outcome) {
    let types: Vec<u8> = match o {
        Outcome::Rows { columns, .. } => columns.iter().map(|c| c.type_code).collect(),
        _ => Vec::new(),
    };
    for row in rows {
        for (i, v) in row.iter_mut().enumerate() {
            *v = value(v, types.get(i).copied().unwrap_or(253));
        }
    }
}

pub fn sample(s: &mut IssueSample, a: &Outcome, b: &Outcome) {
    s.sql = None;
    rows(&mut s.a_rows, a);
    rows(&mut s.b_rows, b);
    if let Some((ra, rb)) = s.first_difference.as_mut() {
        // Which cells differ survives redaction: a reviewer still sees that `total` changed, not to what.
        let differs: Vec<bool> = (0..ra.len().max(rb.len())).map(|i| ra.get(i) != rb.get(i)).collect();
        rows(std::slice::from_mut(ra), a);
        rows(std::slice::from_mut(rb), b);
        for r in [ra, rb] {
            for (v, d) in r.iter_mut().zip(&differs) {
                if *d {
                    v.push_str(" ≠");
                }
            }
        }
    }
}
