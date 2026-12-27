//! The records a traffic file holds.
//!
//! Times: `Header::started_at` is Unix time in nanoseconds; every other `t` is nanoseconds since `started_at`, and
//! `dur` is a duration in microseconds. Session ids (`sid`) are assigned by the capture and are unique within a file,
//! even when the server reuses a connection id.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The current format version, written in every header.
pub const FORMAT_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Engine {
    MySql,
    MariaDb,
    Postgres,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Engine::MySql => "MySQL",
            Engine::MariaDb => "MariaDB",
            Engine::Postgres => "PostgreSQL",
        }
    }

    /// The SQL dialect used to fingerprint this engine's statements.
    pub fn dialect(self) -> sql_rewrite::Dialect {
        match self {
            Engine::MySql | Engine::MariaDb => sql_rewrite::Dialect::MySql,
            Engine::Postgres => sql_rewrite::Dialect::Postgres,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureSource {
    TenantGuard,
    Pcap,
    GeneralLog,
    SlowLog,
    PgLog,
    PerformanceSchema,
}

impl CaptureSource {
    pub fn name(self) -> &'static str {
        match self {
            CaptureSource::TenantGuard => "tenant-guard",
            CaptureSource::Pcap => "pcap",
            CaptureSource::GeneralLog => "general-log",
            CaptureSource::SlowLog => "slow-log",
            CaptureSource::PgLog => "pg-log",
            CaptureSource::PerformanceSchema => "performance-schema",
        }
    }
}

/// Where a snapshot taken for this capture stands, so replay can skip transactions it already holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRef {
    /// A name or path identifying the snapshot.
    pub id: String,
    /// MySQL `gtid_executed`, a binlog `file:position`, or a PostgreSQL snapshot (`xmin:xmax:xip`).
    pub position: String,
}

/// A bound parameter of a prepared statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Null,
    Int(i64),
    UInt(u64),
    Double(f64),
    /// Exact decimal, as text.
    Decimal(String),
    Text(String),
    Bytes(Vec<u8>),
    /// Date, time or timestamp, as the server's text form.
    DateTime(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    /// The protocol's column type code (MySQL `MYSQL_TYPE_*`, PostgreSQL type OID truncated to u32).
    pub type_code: u32,
}

/// What production answered. Log-based sources know less than wire-level ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResultSummary {
    /// The source does not record results (general log).
    Unknown,
    /// Figures from the slow log.
    LogStats {
        rows_sent: Option<u64>,
        rows_examined: Option<u64>,
        lock_time_us: Option<u64>,
    },
    /// A statement that returned no rows.
    Ok {
        affected_rows: u64,
        last_insert_id: u64,
        warnings: u16,
    },
    Error {
        code: u16,
        sqlstate: String,
        message: String,
    },
    /// A result set: its shape and two BLAKE3 hashes over a canonical row encoding, one order-sensitive and one
    /// order-insensitive.
    Rows {
        columns: Vec<Column>,
        row_count: u64,
        ordered_hash: [u8; 32],
        unordered_hash: [u8; 32],
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub version: u16,
    pub engine: Engine,
    pub server_version: String,
    pub source: CaptureSource,
    /// Unix time of the capture's start, in nanoseconds.
    pub started_at: i64,
    pub snapshot_ref: Option<SnapshotRef>,
    pub server_vars: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Record {
    Header(Header),
    SessionStart {
        sid: u32,
        t: u64,
        /// Empty when the capture began after the session connected.
        user: String,
        db: Option<String>,
        /// Character set id, 0 when unknown.
        charset: u16,
        vars: Vec<(String, String)>,
    },
    /// `COM_INIT_DB` / `USE db`.
    InitDb {
        sid: u32,
        seq: u32,
        t: u64,
        db: String,
    },
    Prepare {
        sid: u32,
        seq: u32,
        t: u64,
        stmt: u32,
        sql: String,
    },
    Execute {
        sid: u32,
        seq: u32,
        t: u64,
        dur: u64,
        stmt: u32,
        params: Vec<Value>,
        result: ResultSummary,
    },
    Query {
        sid: u32,
        seq: u32,
        t: u64,
        dur: u64,
        sql: String,
        result: ResultSummary,
    },
    Close {
        sid: u32,
        seq: u32,
        stmt: u32,
    },
    Commit {
        sid: u32,
        seq: u32,
        gtid: Option<String>,
        xid: Option<u64>,
    },
    SessionEnd {
        sid: u32,
        t: u64,
    },
    /// Fingerprint hash → normalized text, for statements seen since the last such record.
    Fingerprints {
        table: Vec<(u64, String)>,
    },
    /// Written by the writer at the end of the file: (time of the block's first record, byte offset of the block).
    Index {
        offsets: Vec<(u64, u64)>,
    },
}

impl Record {
    /// The record's time, for records that carry one.
    pub fn t(&self) -> Option<u64> {
        match self {
            Record::SessionStart { t, .. }
            | Record::InitDb { t, .. }
            | Record::Prepare { t, .. }
            | Record::Execute { t, .. }
            | Record::Query { t, .. }
            | Record::SessionEnd { t, .. } => Some(*t),
            _ => None,
        }
    }

    /// The session the record belongs to.
    pub fn sid(&self) -> Option<u32> {
        match self {
            Record::SessionStart { sid, .. }
            | Record::InitDb { sid, .. }
            | Record::Prepare { sid, .. }
            | Record::Execute { sid, .. }
            | Record::Query { sid, .. }
            | Record::Close { sid, .. }
            | Record::Commit { sid, .. }
            | Record::SessionEnd { sid, .. } => Some(*sid),
            _ => None,
        }
    }
}
