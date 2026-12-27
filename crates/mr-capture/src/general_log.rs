//! The MySQL / MariaDB general query log.
//!
//! Formats read:
//!
//! ```text
//! MySQL 5.7, 8.x   2024-01-10T14:02:00.123456Z\t   12 Query\tSELECT 1
//! MariaDB, 5.6     240110 14:02:00\t   12 Query\tSELECT 1
//!                  \t\t   12 Query\tSELECT 2          (same second as the line before)
//! ```
//!
//! A statement that spans lines continues until the next entry. Server start banners are skipped, and the server
//! version is taken from them. `Execute` entries hold the statement with its parameters expanded, so they become
//! queries; `Prepare`, `Close stmt` and other protocol commands are counted and skipped.

use std::collections::BTreeMap;
use std::io::BufRead;

use mr_traffic::ResultSummary;

use crate::time::{TimeOptions, looks_iso, parse_compact, parse_iso};
use crate::{CaptureEvent, Result};

/// Commands the server writes, longest first so `Binlog Dump GTID` wins over `Binlog Dump`.
const COMMANDS: &[&str] = &[
    "Binlog Dump GTID",
    "Reset Connection",
    "Delayed insert",
    "Register Slave",
    "Register Replica",
    "Binlog Dump",
    "Change user",
    "Close stmt",
    "Connect Out",
    "Field List",
    "Processlist",
    "Reset stmt",
    "Set option",
    "Statistics",
    "Table Dump",
    "Long Data",
    "Create DB",
    "Shutdown",
    "Drop DB",
    "Execute",
    "Init DB",
    "Prepare",
    "Refresh",
    "Connect",
    "Daemon",
    "Debug",
    "Fetch",
    "Query",
    "Sleep",
    "Clone",
    "Error",
    "Kill",
    "Ping",
    "Quit",
    "Time",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeneralLogStats {
    pub lines: u64,
    pub entries: u64,
    /// Entries of commands that do not become events, by command.
    pub skipped: BTreeMap<String, u64>,
    /// Lines before the first entry that are neither entries nor banners.
    pub stray_lines: u64,
    /// `Connect` entries for refused logins.
    pub failed_connects: u64,
}

struct Entry {
    t_ns: i64,
    thread: u64,
    command: &'static str,
    arg: String,
}

/// Reads a general log and yields events.
pub struct GeneralLogReader<R: BufRead> {
    input: R,
    time: TimeOptions,
    line_no: u64,
    pending: Option<Entry>,
    last_ts: Option<i64>,
    eof: bool,
    buf: Vec<u8>,
    server_version: Option<String>,
    stats: GeneralLogStats,
}

impl<R: BufRead> GeneralLogReader<R> {
    pub fn new(input: R, time: TimeOptions) -> Self {
        GeneralLogReader {
            input,
            time,
            line_no: 0,
            pending: None,
            last_ts: None,
            eof: false,
            buf: Vec::new(),
            server_version: None,
            stats: GeneralLogStats::default(),
        }
    }

    /// The server version from the log's banner, once one has been read.
    pub fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    pub fn stats(&self) -> &GeneralLogStats {
        &self.stats
    }

    /// The next complete entry, or None at the end.
    fn next_entry(&mut self) -> Result<Option<Entry>> {
        loop {
            if self.eof {
                return Ok(self.pending.take());
            }
            self.buf.clear();
            let n = self.input.read_until(b'\n', &mut self.buf)?;
            if n == 0 {
                self.eof = true;
                continue;
            }
            self.line_no += 1;
            self.stats.lines += 1;
            // Borrowed unless the line holds invalid UTF-8.
            let text = String::from_utf8_lossy(&self.buf);
            let line = text.trim_end_matches(['\n', '\r']);

            if let Some(version) = banner_version(line) {
                self.server_version = Some(version);
                if let Some(done) = self.pending.take() {
                    return Ok(Some(done));
                }
                continue;
            }
            if is_banner(line) {
                continue;
            }
            match parse_entry(line, self.time, self.last_ts) {
                Some(entry) => {
                    self.last_ts = Some(entry.t_ns);
                    self.stats.entries += 1;
                    if let Some(done) = self.pending.replace(entry) {
                        return Ok(Some(done));
                    }
                }
                None => match self.pending.as_mut() {
                    Some(p) => {
                        p.arg.push('\n');
                        p.arg.push_str(line);
                    }
                    None => {
                        if !line.trim().is_empty() {
                            self.stats.stray_lines += 1;
                        }
                    }
                },
            }
        }
    }

    fn event_for(&mut self, e: Entry) -> Option<CaptureEvent> {
        let Entry { t_ns, thread, command, arg } = e;
        match command {
            "Query" | "Execute" => Some(CaptureEvent::Query {
                thread,
                t_ns,
                dur_us: 0,
                sql: arg,
                result: ResultSummary::Unknown,
                user: None,
            }),
            "Init DB" => Some(CaptureEvent::InitDb { thread, t_ns, db: arg.trim().to_owned() }),
            "Quit" => Some(CaptureEvent::Quit { thread, t_ns }),
            "Connect" => match parse_connect(&arg) {
                Some((user, db)) => Some(CaptureEvent::Connect { thread, t_ns, user, db }),
                None => {
                    self.stats.failed_connects += 1;
                    None
                }
            },
            other => {
                *self.stats.skipped.entry(other.to_owned()).or_default() += 1;
                None
            }
        }
    }
}

impl<R: BufRead> Iterator for GeneralLogReader<R> {
    type Item = Result<CaptureEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.next_entry() {
                Err(e) => return Some(Err(e)),
                Ok(None) => return None,
                Ok(Some(entry)) => {
                    if let Some(ev) = self.event_for(entry) {
                        return Some(Ok(ev));
                    }
                }
            }
        }
    }
}

fn parse_entry(line: &str, time: TimeOptions, last_ts: Option<i64>) -> Option<Entry> {
    let (t_ns, rest) = if looks_iso(line) {
        let (ts, rest) = line.split_once('\t')?;
        (parse_iso(ts, time)?, rest)
    } else if line.len() > 7 && line.as_bytes()[..6].iter().all(u8::is_ascii_digit) && line.as_bytes()[6] == b' ' {
        let (ts, rest) = line.split_once('\t')?;
        (parse_compact(ts, time)?, rest)
    } else {
        (last_ts?, line.strip_prefix("\t\t")?)
    };

    let rest = rest.trim_start_matches(' ');
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let thread: u64 = rest[..digits].parse().ok()?;
    let rest = rest[digits..].strip_prefix(' ')?;
    let command = COMMANDS
        .iter()
        .copied()
        .find(|c| rest.starts_with(c) && matches!(rest.as_bytes().get(c.len()), None | Some(b'\t')))?;
    let arg = rest[command.len()..].strip_prefix('\t').unwrap_or("").to_owned();
    Some(Entry { t_ns, thread, command, arg })
}

/// `app@localhost on shop using TCP/IP` → ("app", Some("shop")). `Access denied …` → None.
fn parse_connect(arg: &str) -> Option<(String, Option<String>)> {
    let arg = arg.trim();
    if arg.starts_with("Access denied") || arg.is_empty() {
        return None;
    }
    let (user, rest) = arg.split_once('@')?;
    let db = rest
        .split_once(" on ")
        .map(|(_, after)| after.split(" using ").next().unwrap_or("").trim().to_owned())
        .filter(|d| !d.is_empty());
    Some((user.trim().to_owned(), db))
}

/// `/usr/sbin/mysqld, Version: 8.0.35 (MySQL Community Server - GPL). started with:` → "8.0.35".
/// MariaDB writes `… Version: 10.11.6-MariaDB-log (MariaDB Server). started with:`.
pub(crate) fn banner_version(line: &str) -> Option<String> {
    if !line.ends_with("started with:") {
        return None;
    }
    let after = line.split_once("Version: ")?.1;
    let version = after.split_whitespace().next()?;
    let mut v = version.to_owned();
    if after.contains("MariaDB") && !v.contains("MariaDB") {
        v.push_str("-MariaDB");
    }
    Some(v)
}

pub(crate) fn is_banner(line: &str) -> bool {
    line.starts_with("Tcp port:") || (line.starts_with("Time ") && line.contains(" Id ") && line.contains("Command"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(log: &str) -> (Vec<CaptureEvent>, GeneralLogStats, Option<String>) {
        let mut r = GeneralLogReader::new(log.as_bytes(), TimeOptions::default());
        let evs: Vec<CaptureEvent> = r.by_ref().map(|e| e.unwrap()).collect();
        (evs, r.stats().clone(), r.server_version().map(str::to_owned))
    }

    const MYSQL8: &str = "/usr/sbin/mysqld, Version: 8.0.35 (MySQL Community Server - GPL). started with:\n\
Tcp port: 3306  Unix socket: /var/run/mysqld/mysqld.sock\n\
Time                 Id Command    Argument\n\
2024-01-10T14:02:00.000100Z\t   12 Connect\tapp@10.0.0.5 on shop using TCP/IP\n\
2024-01-10T14:02:00.000200Z\t   12 Query\tSET NAMES utf8mb4\n\
2024-01-10T14:02:00.000300Z\t   12 Prepare\tSELECT * FROM orders WHERE id = ?\n\
2024-01-10T14:02:00.000400Z\t   12 Execute\tSELECT * FROM orders WHERE id = 42\n\
2024-01-10T14:02:00.000500Z\t   12 Close stmt\t\n\
2024-01-10T14:02:00.000600Z\t   13 Query\tSELECT o.id,\n       o.total\n  FROM orders o\n WHERE o.status = 'paid'\n\
2024-01-10T14:02:00.000700Z\t   12 Init DB\treports\n\
2024-01-10T14:02:00.000800Z\t   14 Connect\tAccess denied for user 'x'@'10.0.0.9' (using password: YES)\n\
2024-01-10T14:02:00.000900Z\t   12 Quit\t\n";

    #[test]
    fn mysql8_log() {
        let (evs, stats, version) = events(MYSQL8);
        assert_eq!(version.as_deref(), Some("8.0.35"));
        assert_eq!(evs.len(), 6, "{evs:#?}");
        assert!(
            matches!(&evs[0], CaptureEvent::Connect { thread: 12, user, db: Some(db), .. } if user == "app" && db == "shop")
        );
        assert!(matches!(&evs[2], CaptureEvent::Query { sql, .. } if sql == "SELECT * FROM orders WHERE id = 42"));
        match &evs[3] {
            CaptureEvent::Query { thread, sql, .. } => {
                assert_eq!(*thread, 13);
                assert_eq!(sql, "SELECT o.id,\n       o.total\n  FROM orders o\n WHERE o.status = 'paid'");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&evs[4], CaptureEvent::InitDb { db, .. } if db == "reports"));
        assert!(matches!(&evs[5], CaptureEvent::Quit { thread: 12, .. }));
        assert_eq!(stats.skipped.get("Prepare"), Some(&1));
        assert_eq!(stats.skipped.get("Close stmt"), Some(&1));
        assert_eq!(stats.failed_connects, 1);
        assert!(evs.windows(2).all(|w| w[0].t_ns() <= w[1].t_ns()));
    }

    #[test]
    fn mariadb_log() {
        let log = "/usr/sbin/mariadbd, Version: 10.11.6-MariaDB-log (MariaDB Server). started with:\n\
240110 14:02:00\t     5 Connect\tapp@localhost on  using Socket\n\
\t\t     5 Query\tSELECT 1\n\
240110 14:02:01\t     5 Query\tSELECT 2\n\
\t\t     5 Quit\t\n";
        let (evs, _, version) = events(log);
        assert_eq!(version.as_deref(), Some("10.11.6-MariaDB-log"));
        assert_eq!(evs.len(), 4);
        assert!(matches!(&evs[0], CaptureEvent::Connect { db: None, .. }));
        assert_eq!(evs[1].t_ns(), evs[0].t_ns());
        assert_eq!(evs[2].t_ns() - evs[1].t_ns(), 1_000_000_000);
    }

    #[test]
    fn statement_text_with_tabs_and_crlf() {
        let log = "2024-01-10T14:02:00.000100Z\t    7 Query\tSELECT 'a\tb'\r\n2024-01-10T14:02:00.000200Z\t    7 Query\tSELECT 2\r\n";
        let (evs, _, _) = events(log);
        assert!(matches!(&evs[0], CaptureEvent::Query { sql, .. } if sql == "SELECT 'a\tb'"));
        assert_eq!(evs.len(), 2);
    }
}
