//! The Migration Replay traffic file (`.mrt`).
//!
//! # Layout
//!
//! ```text
//! magic          8 bytes   "MRTRAFF\x01"
//! block*                   data blocks, the first holding the Header record first
//! index block              one block holding a single Record::Index
//! trailer       16 bytes   u64 LE byte offset of the index block · "MRTINDEX"
//!
//! block          u32 LE compressed length · u32 LE raw length · zstd frame
//! raw block      (u32 LE record length · postcard-encoded Record)*
//! ```
//!
//! Blocks hold a few thousand records each, so a reader can seek to a time through the index without decompressing
//! the file from its start, and a damaged block loses only its own records.

mod reader;
mod record;
mod stats;
mod writer;

pub use reader::{Records, TrafficReader};
pub use record::{CaptureSource, Column, Engine, FORMAT_VERSION, Header, Record, ResultSummary, SnapshotRef, Value};
pub use stats::{FingerprintStat, StatsBuilder, TrafficStats};
pub use writer::{TrafficWriter, WriterOptions};

pub(crate) const MAGIC: &[u8; 8] = b"MRTRAFF\x01";
pub(crate) const TRAILER_MAGIC: &[u8; 8] = b"MRTINDEX";
pub(crate) const TRAILER_LEN: u64 = 16;
/// Refuse blocks larger than this when reading (a corrupt length must not allocate gigabytes).
pub(crate) const MAX_BLOCK: u32 = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum TrafficError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("encoding error: {0}")]
    Encode(#[from] postcard::Error),
    #[error("not a traffic file (bad magic)")]
    BadMagic,
    #[error("the file has no index; it was not finished (the capture may have been interrupted)")]
    Unfinished,
    #[error("traffic file format version {0} is newer than this tool supports ({FORMAT_VERSION})")]
    UnsupportedVersion(u16),
    #[error("the first record must be a Header")]
    MissingHeader,
    #[error("corrupt traffic file: {0}")]
    Corrupt(String),
}

pub type Result<T> = std::result::Result<T, TrafficError>;
