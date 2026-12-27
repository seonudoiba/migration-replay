//! Server versions, and what they mean for images and client tools.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavor {
    MySql,
    MariaDb,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerVersion {
    pub flavor: Flavor,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub raw: String,
}

impl ServerVersion {
    /// Parse `@@version`: `8.0.40`, `8.0.40-0ubuntu0.22.04.1`, `5.7.44-log`, `10.11.6-MariaDB-1:10.11.6+maria~ubu2204`.
    pub fn parse(raw: &str) -> Option<ServerVersion> {
        let raw = raw.trim();
        let flavor = if raw.to_ascii_lowercase().contains("mariadb") { Flavor::MariaDb } else { Flavor::MySql };
        let numeric = raw.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()?;
        let mut parts = numeric.split('.').map(|p| p.parse::<u32>());
        let major = parts.next()?.ok()?;
        let minor = parts.next()?.ok()?;
        let patch = parts.next().and_then(|p| p.ok()).unwrap_or(0);
        Some(ServerVersion { flavor, major, minor, patch, raw: raw.to_owned() })
    }

    fn at_least(&self, major: u32, minor: u32, patch: u32) -> bool {
        (self.major, self.minor, self.patch) >= (major, minor, patch)
    }

    /// The official Docker image for this exact version.
    pub fn image(&self) -> String {
        match self.flavor {
            Flavor::MySql => format!("mysql:{}.{}.{}", self.major, self.minor, self.patch),
            Flavor::MariaDb => format!("mariadb:{}.{}.{}", self.major, self.minor, self.patch),
        }
    }

    /// The command-line client inside that image.
    pub fn client(&self) -> &'static str {
        match self.flavor {
            Flavor::MariaDb if self.at_least(10, 5, 0) => "mariadb",
            _ => "mysql",
        }
    }

    pub fn dump(&self) -> &'static str {
        match self.flavor {
            Flavor::MariaDb if self.at_least(10, 5, 0) => "mariadb-dump",
            _ => "mysqldump",
        }
    }

    /// mysqldump options that record the replication position (as a comment) consistently with the dump.
    pub fn position_flags(&self) -> Vec<String> {
        match self.flavor {
            Flavor::MySql if self.at_least(8, 0, 26) => vec!["--source-data=2".into()],
            Flavor::MySql => vec!["--master-data=2".into()],
            Flavor::MariaDb => vec!["--master-data=2".into(), "--gtid".into()],
        }
    }
}

/// Guess the client tools of an image from its tag, for images given by the user (`mysql:8.4`, `mariadb:11`).
pub fn version_from_image(image: &str) -> Option<ServerVersion> {
    let (repo, tag) = image.rsplit_once(':')?;
    let flavor = if repo.to_ascii_lowercase().contains("mariadb") { Flavor::MariaDb } else { Flavor::MySql };
    let numeric = tag.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()?;
    let mut parts = numeric.split('.').map(|p| p.parse::<u32>().ok());
    let major = parts.next().flatten()?;
    // `mariadb:11` or `mysql:8`: assume a recent minor (only the client tool names depend on it).
    let minor = parts.next().flatten().unwrap_or(4);
    let patch = parts.next().flatten().unwrap_or(0);
    Some(ServerVersion { flavor, major, minor, patch, raw: tag.to_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_versions() {
        let v = ServerVersion::parse("8.0.40-0ubuntu0.22.04.1").unwrap();
        assert_eq!((v.flavor, v.major, v.minor, v.patch), (Flavor::MySql, 8, 0, 40));
        assert_eq!(v.image(), "mysql:8.0.40");
        assert_eq!(v.position_flags(), ["--source-data=2"]);
        let old = ServerVersion::parse("5.7.44-log").unwrap();
        assert_eq!(old.position_flags(), ["--master-data=2"]);
        assert_eq!(old.client(), "mysql");
    }

    #[test]
    fn mariadb_versions() {
        let v = ServerVersion::parse("10.11.6-MariaDB-1:10.11.6+maria~ubu2204").unwrap();
        assert_eq!(v.flavor, Flavor::MariaDb);
        assert_eq!(v.image(), "mariadb:10.11.6");
        assert_eq!((v.client(), v.dump()), ("mariadb", "mariadb-dump"));
        let old = ServerVersion::parse("10.4.32-MariaDB").unwrap();
        assert_eq!((old.client(), old.dump()), ("mysql", "mysqldump"));
        assert!(ServerVersion::parse("garbage").is_none());
    }

    #[test]
    fn images() {
        assert_eq!(version_from_image("mariadb:11").unwrap().client(), "mariadb");
        assert_eq!(version_from_image("mysql:8.0.40").unwrap().patch, 40);
        assert!(version_from_image("mysql").is_none());
    }
}
