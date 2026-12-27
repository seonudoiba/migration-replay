//! Capture sources for Migration Replay.
//!
//! Each source turns its input into a stream of [`CaptureEvent`]s in start-time order; [`Importer`] turns events
//! into a traffic file, applying filters and sampling. Sources in this version:
//!
//! * [`general_log`]: the MySQL 5.7/8.x and MariaDB general query log (`log_output = FILE`).
//! * [`slow_log`]: the MySQL and MariaDB slow query log, with `long_query_time = 0` for full capture.
//!
//! Log sources record prepared statements with their parameters already expanded into the text, so they produce
//! `Query` records only.

pub mod general_log;
mod import;
pub mod slow_log;
mod time;

pub use import::{ImportOptions, ImportReport, Importer, SourceInfo};
pub use time::TimeOptions;

use mr_traffic::ResultSummary;

/// One thing that happened on the server, with an absolute time in Unix nanoseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    Connect { thread: u64, t_ns: i64, user: String, db: Option<String> },
    Quit { thread: u64, t_ns: i64 },
    InitDb { thread: u64, t_ns: i64, db: String },
    Query { thread: u64, t_ns: i64, dur_us: u64, sql: String, result: ResultSummary, user: Option<String> },
}

impl CaptureEvent {
    pub fn t_ns(&self) -> i64 {
        match self {
            CaptureEvent::Connect { t_ns, .. }
            | CaptureEvent::Quit { t_ns, .. }
            | CaptureEvent::InitDb { t_ns, .. }
            | CaptureEvent::Query { t_ns, .. } => *t_ns,
        }
    }

    pub fn thread(&self) -> u64 {
        match self {
            CaptureEvent::Connect { thread, .. }
            | CaptureEvent::Quit { thread, .. }
            | CaptureEvent::InitDb { thread, .. }
            | CaptureEvent::Query { thread, .. } => *thread,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("traffic file: {0}")]
    Traffic(#[from] mr_traffic::TrafficError),
    #[error("line {line}: {message}")]
    Parse { line: u64, message: String },
    #[error("the input holds no statements")]
    Empty,
}

pub type Result<T> = std::result::Result<T, CaptureError>;
