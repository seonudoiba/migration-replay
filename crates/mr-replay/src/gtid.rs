//! GTID sets, to skip captured transactions the snapshot already holds.
//!
//! MySQL: `uuid:1-5:7-9,uuid2:1-3` (a transaction is `uuid:n`). MariaDB: `domain-server-seq` lists, where a GTID
//! `d-s-n` is covered if the set's entry for domain `d` has a sequence number ≥ n.

use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GtidSet {
    mysql: HashMap<String, Vec<(u64, u64)>>,
    mariadb: HashMap<u32, u64>,
}

impl GtidSet {
    pub fn parse(s: &str) -> GtidSet {
        let mut set = GtidSet::default();
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if let Some((uuid, ranges)) = part.split_once(':') {
                let entry = set.mysql.entry(uuid.to_ascii_lowercase()).or_default();
                for r in ranges.split(':') {
                    let (a, b) = r.split_once('-').unwrap_or((r, r));
                    if let (Ok(a), Ok(b)) = (a.trim().parse(), b.trim().parse()) {
                        entry.push((a, b));
                    }
                }
            } else {
                let fields: Vec<&str> = part.split('-').collect();
                if let [d, _server, n] = fields[..]
                    && let (Ok(d), Ok(n)) = (d.parse::<u32>(), n.parse::<u64>())
                {
                    let e = set.mariadb.entry(d).or_insert(0);
                    *e = (*e).max(n);
                }
            }
        }
        set
    }

    pub fn is_empty(&self) -> bool {
        self.mysql.is_empty() && self.mariadb.is_empty()
    }

    /// Whether the single transaction `gtid` is in the set.
    pub fn contains(&self, gtid: &str) -> bool {
        let gtid = gtid.trim();
        if let Some((uuid, n)) = gtid.split_once(':') {
            let Ok(n) = n.parse::<u64>() else { return false };
            return self
                .mysql
                .get(&uuid.to_ascii_lowercase())
                .is_some_and(|rs| rs.iter().any(|(a, b)| *a <= n && n <= *b));
        }
        let fields: Vec<&str> = gtid.split('-').collect();
        if let [d, _server, n] = fields[..]
            && let (Ok(d), Ok(n)) = (d.parse::<u32>(), n.parse::<u64>())
        {
            return self.mariadb.get(&d).is_some_and(|max| n <= *max);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_sets() {
        let s =
            GtidSet::parse("3E11FA47-71CA-11E1-9E33-C80AA9429562:1-5:7-9,\n4f22bb58-71ca-11e1-9e33-c80aa9429562:1-3");
        assert!(s.contains("3e11fa47-71ca-11e1-9e33-c80aa9429562:5"));
        assert!(!s.contains("3e11fa47-71ca-11e1-9e33-c80aa9429562:6"));
        assert!(s.contains("3e11fa47-71ca-11e1-9e33-c80aa9429562:8"));
        assert!(s.contains("4f22bb58-71ca-11e1-9e33-c80aa9429562:3"));
        assert!(!s.contains("4f22bb58-71ca-11e1-9e33-c80aa9429562:4"));
        assert!(!s.contains("ffffffff-71ca-11e1-9e33-c80aa9429562:1"));
    }

    #[test]
    fn mariadb_sets() {
        let s = GtidSet::parse("0-1-500,1-2-30");
        assert!(s.contains("0-1-500") && s.contains("0-3-10"));
        assert!(!s.contains("0-1-501") && !s.contains("2-1-1"));
        assert!(GtidSet::parse("").is_empty());
    }
}
