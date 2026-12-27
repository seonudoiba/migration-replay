//! The Migration Replay replayer: runs captured traffic against shadow A (baseline) and shadow B (migrated) and
//! compares every answer.
//!
//! * [`analysis`]: per-statement facts (clock use, volatile functions, ordering, catalog queries).
//! * [`session`]: a captured session on one shadow, with prepared statements and the captured clock.
//! * [`outcome`]: answers reduced to comparable form (ordered and multiset hashes of result sets).
//! * [`compare`]: the divergence classes.
//! * [`engine`]: the `lockstep`, `sessions` and `max` modes, and the cut against the snapshot.
//! * [`summary`]: counts, fidelity, divergences grouped by fingerprint.
//! * [`load`]: traffic against one shadow at its captured pace, for the lock analysis.

pub mod analysis;
pub mod compare;
pub mod engine;
pub mod gtid;
pub mod load;
pub mod outcome;
pub mod session;
pub mod summary;

pub use compare::{Class, Severity};
pub use engine::{Cut, Mode, ReplayOptions, replay};
pub use gtid::GtidSet;
pub use session::Target;
pub use summary::{Cause, Group, RunSummary, Sample};

#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("traffic file: {0}")]
    Traffic(#[from] mr_traffic::TrafficError),
    #[error("{0}")]
    Worker(String),
}

pub type Result<T> = std::result::Result<T, ReplayError>;
