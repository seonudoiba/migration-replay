//! Snapshots of a production database, shadow copies in Docker, and the migration step.
//!
//! Everything goes through the `docker` CLI: the MySQL client tools (`mysql`, `mysqldump`, or the `mariadb-*` ones)
//! run inside the same image as the shadows, so the host needs only Docker, and the client always matches the server.
//!
//! * [`snapshot`]: dump production with its replication position and the server variables that matter.
//! * [`shadow`]: restore the snapshot once, then clone the data volume for every further shadow.
//! * [`migrate`]: run the migration against a shadow, logging what it executed and diffing the schema.
//! * [`probe`]: which ALTER algorithm and lock each DDL statement needs.

pub mod client;
pub mod docker;
pub mod dsn;
pub mod migrate;
pub mod probe;
pub mod schema;
pub mod shadow;
pub mod snapshot;
pub(crate) mod tsv;
pub mod version;

pub use client::{Client, Endpoint};
pub use docker::Docker;
pub use dsn::Dsn;
pub use shadow::{Shadow, ShadowSet};
pub use snapshot::Manifest;
pub use version::{Flavor, ServerVersion};

#[derive(Debug, thiserror::Error)]
pub enum ShadowError {
    #[error("cannot run docker ({0}); is Docker installed, running and on PATH?")]
    DockerMissing(String),
    #[error("`docker {command}` failed: {message}")]
    Docker { command: String, message: String },
    #[error("{program} failed: {message}")]
    Client { program: String, message: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("timed out: {0}")]
    Timeout(String),
}

pub type Result<T> = std::result::Result<T, ShadowError>;

/// A random alphanumeric secret for shadow passwords. Shadows listen on 127.0.0.1 only and are disposable, so a hash
/// of the time, the process id and an address is enough; no extra dependency.
pub(crate) fn random_secret() -> String {
    let marker = 0u8;
    let seed = format!(
        "{:?}{}{:p}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default(),
        std::process::id(),
        &marker
    );
    let a = xxhash_rust::xxh3::xxh3_128(seed.as_bytes());
    let b = xxhash_rust::xxh3::xxh3_128_with_seed(seed.as_bytes(), 0x6d72_6570_6c61_7900);
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bits = [a, b];
    let mut s = String::with_capacity(32);
    for _ in 0..32 {
        let i = (bits[0] % ALPHABET.len() as u128) as usize;
        s.push(ALPHABET[i] as char);
        bits[0] /= ALPHABET.len() as u128;
        if bits[0] == 0 {
            bits.swap(0, 1);
        }
    }
    s
}

/// Quote a MySQL identifier with backticks.
pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Quote a MySQL string literal.
pub fn quote_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_differ_and_are_alphanumeric() {
        let a = random_secret();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = random_secret();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("we`ird"), "`we``ird`");
        assert_eq!(quote_str(r"it's \ ok"), r"'it''s \\ ok'");
    }
}
