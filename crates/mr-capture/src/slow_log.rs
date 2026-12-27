//! The MySQL / MariaDB slow query log. With `long_query_time = 0` it records every statement, with its duration,
//! lock time, rows sent and rows examined.
//!
//! ```text
//! # Time: 2024-01-10T14:02:00.123456Z                  (MariaDB, MySQL 5.6: 240110 14:02:00)
//! # User@Host: app[app] @ localhost []  Id:    12
//! # Thread_id: 12  Schema: shop  QC_hit: No             (MariaDB)
//! # Query_time: 0.000213  Lock_time: 0.000002 Rows_sent: 1  Rows_examined: 1
//! use shop;
//! SET timestamp=1704895320;
//! SELECT * FROM t WHERE id = 5;
//! ```
//!
//! The server writes an entry when a statement *finishes*, so entries are not in start order. The reader computes
//! each statement's start (see [`SlowTime`]) and sorts the events by it; the whole log is held in memory while doing
//! so.

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;

use mr_traffic::ResultSummary;

use crate::general_log::{banner_version, is_banner};
use crate::time::{TimeOptions, looks_iso, parse_compact, parse_iso};
use crate::{CaptureEvent, Result};

/// What the `# Time:` line means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlowTime {
    /// The time the entry was written, at the statement's end: start = time − Query_time.
    #[default]
    End,
    /// The statement's start time.
    Start,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SlowLogOptions {
    pub time: TimeOptions,
    pub slow_time: SlowTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlowLogStats {
    pub lines: u64,
    pub entries: u64,
    /// `# administrator command: …` entries other than Quit, by command.
    pub admin_commands: BTreeMap<String, u64>,
    /// Entries with no time at all (no `# Time:` before them and no `SET timestamp`).
    pub untimed: u64,
}

/// The parsed log: events in start order.
#[derive(Debug, Clone, Default)]
pub struct SlowLog {
    pub events: Vec<CaptureEvent>,
    pub stats: SlowLogStats,
    pub server_version: Option<String>,
}

#[derive(Default)]
struct Entry {
    time_ns: Option<i64>,
    set_timestamp_s: Option<i64>,
    user: Option<String>,
    thread: Option<u64>,
    schema: Option<String>,
    use_db: Option<String>,
    query_time_us: Option<u64>,
    lock_time_us: Option<u64>,
    rows_sent: Option<u64>,
    rows_examined: Option<u64>,
    sql: String,
    started: bool,
}

/// Read a whole slow log.
pub fn read_slow_log<R: BufRead>(mut input: R, opts: SlowLogOptions) -> Result<SlowLog> {
    let mut log = SlowLog::default();
    let mut current_time: Option<i64> = None;
    let mut entry = Entry::default();
    let mut thread_db: HashMap<u64, String> = HashMap::new();
    let mut buf = Vec::new();
    // (start, insertion order, event) so the sort is stable and cheap to compare.
    let mut timed: Vec<(i64, u64, CaptureEvent)> = Vec::new();
    let mut order = 0u64;

    let mut finish = |entry: Entry, timed: &mut Vec<(i64, u64, CaptureEvent)>, stats: &mut SlowLogStats| {
        let sql = entry.sql.trim();
        if !entry.started || sql.is_empty() {
            return;
        }
        stats.entries += 1;
        let thread = entry.thread.unwrap_or(0);
        let dur_us = entry.query_time_us.unwrap_or(0);
        let start = match (entry.time_ns, opts.slow_time) {
            (Some(t), SlowTime::End) => Some(t - dur_us as i64 * 1_000),
            (Some(t), SlowTime::Start) => Some(t),
            (None, _) => entry.set_timestamp_s.map(|s| s * 1_000_000_000),
        };
        let Some(start) = start else {
            stats.untimed += 1;
            return;
        };

        if let Some(cmd) = sql.strip_prefix("# administrator command:") {
            let cmd = cmd.trim().trim_end_matches(';').trim();
            if cmd == "Quit" {
                timed.push((start, order, CaptureEvent::Quit { thread, t_ns: start }));
                order += 1;
            } else {
                *stats.admin_commands.entry(cmd.to_owned()).or_default() += 1;
            }
            return;
        }

        let db = entry.use_db.or(entry.schema).filter(|d| !d.is_empty());
        if let Some(db) = db
            && thread_db.get(&thread) != Some(&db)
        {
            thread_db.insert(thread, db.clone());
            timed.push((start, order, CaptureEvent::InitDb { thread, t_ns: start, db }));
            order += 1;
        }

        let sql = sql.strip_suffix(';').unwrap_or(sql).trim_end().to_owned();
        timed.push((
            start,
            order,
            CaptureEvent::Query {
                thread,
                t_ns: start,
                dur_us,
                sql,
                result: ResultSummary::LogStats {
                    rows_sent: entry.rows_sent,
                    rows_examined: entry.rows_examined,
                    lock_time_us: entry.lock_time_us,
                },
                user: entry.user,
            },
        ));
        order += 1;
    };

    loop {
        buf.clear();
        if input.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        log.stats.lines += 1;
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);

        if let Some(v) = banner_version(line) {
            log.server_version = Some(v);
            finish(std::mem::take(&mut entry), &mut timed, &mut log.stats);
            continue;
        }
        if is_banner(line) {
            continue;
        }
        if let Some(ts) = line.strip_prefix("# Time:") {
            finish(std::mem::take(&mut entry), &mut timed, &mut log.stats);
            let ts = ts.trim();
            current_time =
                if looks_iso(ts) { parse_iso(ts, opts.time) } else { parse_compact(ts, opts.time) }.or(current_time);
            continue;
        }
        if let Some(rest) = line.strip_prefix("# User@Host:") {
            finish(std::mem::take(&mut entry), &mut timed, &mut log.stats);
            entry.started = true;
            entry.time_ns = current_time;
            let rest = rest.trim();
            entry.user = rest.split('[').next().map(|u| u.trim().to_owned()).filter(|u| !u.is_empty());
            if let Some((_, id)) = rest.rsplit_once("Id:") {
                entry.thread = id.split_whitespace().next().and_then(|x| x.parse().ok());
            }
            continue;
        }
        if entry.started && entry.sql.is_empty() {
            if let Some(rest) = line.strip_prefix("# ") {
                if rest.starts_with("administrator command:") {
                    entry.sql.push_str(line);
                    continue;
                }
                read_fields(rest, &mut entry);
                continue;
            }
            let lower = line.trim().to_ascii_lowercase();
            if let Some(ts) = lower.strip_prefix("set timestamp=") {
                entry.set_timestamp_s = ts.trim_end_matches(';').trim().parse().ok();
                continue;
            }
            if lower.starts_with("use ") && lower.ends_with(';') {
                let db = line.trim()[4..].trim_end_matches(';').trim().trim_matches('`');
                entry.use_db = Some(db.to_owned());
                continue;
            }
        }
        if entry.started {
            if !entry.sql.is_empty() {
                entry.sql.push('\n');
            }
            entry.sql.push_str(line);
        }
    }
    finish(std::mem::take(&mut entry), &mut timed, &mut log.stats);

    timed.sort_by_key(|(start, order, _)| (*start, *order));
    log.events = timed.into_iter().map(|(_, _, e)| e).collect();
    Ok(log)
}

/// `Query_time: 0.000213  Lock_time: 0.000002 Rows_sent: 1` and MariaDB's `Thread_id: 5  Schema: shop`.
fn read_fields(rest: &str, entry: &mut Entry) {
    let mut words = rest.split_whitespace();
    while let Some(key) = words.next() {
        let Some(key) = key.strip_suffix(':') else { continue };
        let Some(value) = words.next() else { break };
        match key {
            "Query_time" => entry.query_time_us = seconds_to_us(value),
            "Lock_time" => entry.lock_time_us = seconds_to_us(value),
            "Rows_sent" => entry.rows_sent = value.parse().ok(),
            "Rows_examined" => entry.rows_examined = value.parse().ok(),
            "Thread_id" => entry.thread = value.parse().ok(),
            "Schema" => entry.schema = Some(value.to_owned()),
            _ => {}
        }
    }
}

fn seconds_to_us(s: &str) -> Option<u64> {
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    let whole: u64 = whole.parse().ok()?;
    let mut frac6 = frac.chars().take(6).collect::<String>();
    while frac6.len() < 6 {
        frac6.push('0');
    }
    let frac: u64 = frac6.parse().ok()?;
    Some(whole * 1_000_000 + frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MYSQL8: &str = "/usr/sbin/mysqld, Version: 8.0.35 (MySQL Community Server - GPL). started with:\n\
Tcp port: 3306  Unix socket: /var/run/mysqld/mysqld.sock\n\
Time                 Id Command    Argument\n\
# Time: 2024-01-10T14:02:00.500000Z\n\
# User@Host: app[app] @ localhost []  Id:    12\n\
# Query_time: 0.400000  Lock_time: 0.000002 Rows_sent: 1  Rows_examined: 1000\n\
use shop;\n\
SET timestamp=1704895320;\n\
SELECT * FROM orders\n WHERE status = 'paid';\n\
# Time: 2024-01-10T14:02:00.200000Z\n\
# User@Host: app[app] @ localhost []  Id:    13\n\
# Query_time: 0.000100  Lock_time: 0.000000 Rows_sent: 0  Rows_examined: 0\n\
SET timestamp=1704895320;\n\
UPDATE orders SET status = 'sent' WHERE id = 4;\n\
# Time: 2024-01-10T14:02:00.600000Z\n\
# User@Host: app[app] @ localhost []  Id:    12\n\
# Query_time: 0.000010  Lock_time: 0.000000 Rows_sent: 0  Rows_examined: 0\n\
SET timestamp=1704895320;\n\
# administrator command: Quit;\n";

    #[test]
    fn mysql8_slow_log_sorted_by_start() {
        let log = read_slow_log(MYSQL8.as_bytes(), SlowLogOptions::default()).unwrap();
        assert_eq!(log.server_version.as_deref(), Some("8.0.35"));
        let e = &log.events;
        assert_eq!(e.len(), 4, "{e:#?}");
        // Thread 12's SELECT started at .100 (ended .500 after 0.4 s), before thread 13's UPDATE at .1999.
        assert!(matches!(&e[0], CaptureEvent::InitDb { thread: 12, db, .. } if db == "shop"));
        match &e[1] {
            CaptureEvent::Query { thread: 12, sql, dur_us, result, user, .. } => {
                assert_eq!(sql, "SELECT * FROM orders\n WHERE status = 'paid'");
                assert_eq!(*dur_us, 400_000);
                assert_eq!(user.as_deref(), Some("app"));
                assert_eq!(
                    *result,
                    ResultSummary::LogStats { rows_sent: Some(1), rows_examined: Some(1000), lock_time_us: Some(2) }
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&e[2], CaptureEvent::Query { thread: 13, .. }));
        assert!(matches!(&e[3], CaptureEvent::Quit { thread: 12, .. }));
        assert!(e.windows(2).all(|w| w[0].t_ns() <= w[1].t_ns()));
    }

    #[test]
    fn mariadb_slow_log() {
        let log = "# Time: 240110 14:02:00\n\
# User@Host: app[app] @ localhost []\n\
# Thread_id: 5  Schema: shop  QC_hit: No\n\
# Query_time: 0.000213  Lock_time: 0.000002  Rows_sent: 1  Rows_examined: 1\n\
# Rows_affected: 0  Bytes_sent: 60\n\
SET timestamp=1704895320;\n\
SELECT 1;\n\
# User@Host: app[app] @ localhost []\n\
# Thread_id: 5  Schema: shop  QC_hit: No\n\
# Query_time: 0.000100  Lock_time: 0.000000  Rows_sent: 1  Rows_examined: 1\n\
SELECT 2;\n";
        let log = read_slow_log(log.as_bytes(), SlowLogOptions::default()).unwrap();
        // One InitDb for the schema (not repeated), two queries; the second has no `# Time:` and inherits it.
        assert_eq!(log.events.len(), 3, "{:#?}", log.events);
        assert!(matches!(&log.events[0], CaptureEvent::InitDb { thread: 5, .. }));
        assert!(matches!(&log.events[2], CaptureEvent::Query { sql, .. } if sql == "SELECT 2"));
    }

    #[test]
    fn seconds_parse() {
        assert_eq!(seconds_to_us("0.000213"), Some(213));
        assert_eq!(seconds_to_us("12.5"), Some(12_500_000));
        assert_eq!(seconds_to_us("3"), Some(3_000_000));
        assert_eq!(seconds_to_us("x"), None);
    }
}
