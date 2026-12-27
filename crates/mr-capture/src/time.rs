//! Timestamps as MySQL and MariaDB write them in their logs.

use chrono::{DateTime, NaiveDate, NaiveDateTime};

/// How to read timestamps that carry no time zone.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimeOptions {
    /// Offset of the server's local time from UTC, in seconds, for formats without a zone (MariaDB and MySQL 5.6
    /// `YYMMDD HH:MM:SS`, and MySQL 5.7+ with `log_timestamps = SYSTEM` on older builds). Default: UTC.
    pub local_offset_secs: i32,
}

/// Parse `2024-01-10T14:02:00.123456Z`, `2024-01-10T14:02:00.123456+01:00` or `2024-01-10T14:02:00.123456`
/// (no zone: local). Returns Unix nanoseconds.
pub(crate) fn parse_iso(s: &str, opts: TimeOptions) -> Option<i64> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp_nanos_opt();
    }
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    local_to_ns(naive, opts)
}

/// Parse MariaDB / MySQL 5.6 `240110 14:02:00` or `240110  9:02:00` (space-padded hour). Returns Unix nanoseconds.
pub(crate) fn parse_compact(s: &str, opts: TimeOptions) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once(char::is_whitespace)?;
    let time = time.trim();
    if date.len() != 6 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let yy: i32 = date[0..2].parse().ok()?;
    let mm: u32 = date[2..4].parse().ok()?;
    let dd: u32 = date[4..6].parse().ok()?;
    let mut parts = time.split(':');
    let h: u32 = parts.next()?.trim().parse().ok()?;
    let mi: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let naive = NaiveDate::from_ymd_opt(2000 + yy, mm, dd)?.and_hms_opt(h, mi, sec)?;
    local_to_ns(naive, opts)
}

fn local_to_ns(naive: NaiveDateTime, opts: TimeOptions) -> Option<i64> {
    let utc = naive.and_utc().timestamp_nanos_opt()?;
    Some(utc - i64::from(opts.local_offset_secs) * 1_000_000_000)
}

/// Whether `s` starts with an ISO-like `YYYY-MM-DDTHH:MM:SS`.
pub(crate) fn looks_iso(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_forms() {
        let o = TimeOptions::default();
        let z = parse_iso("2024-01-10T14:02:00.123456Z", o).unwrap();
        assert_eq!(parse_iso("2024-01-10T15:02:00.123456+01:00", o), Some(z));
        assert_eq!(parse_iso("2024-01-10T14:02:00.123456", o), Some(z));
        assert_eq!(z % 1_000_000_000, 123_456_000);
        let east = TimeOptions { local_offset_secs: 3600 };
        assert_eq!(parse_iso("2024-01-10T15:02:00.123456", east), Some(z));
    }

    #[test]
    fn compact_forms() {
        let o = TimeOptions::default();
        let a = parse_compact("240110 14:02:00", o).unwrap();
        assert_eq!(parse_iso("2024-01-10T14:02:00Z", o), Some(a));
        let b = parse_compact("240110  9:02:00", o).unwrap();
        assert_eq!(a - b, 5 * 3600 * 1_000_000_000);
        assert!(parse_compact("hello world", o).is_none());
    }
}
