//! `mysql://user:password@host:port/database`

use std::fmt;

use crate::{Result, ShadowError};

#[derive(Clone, PartialEq, Eq)]
pub struct Dsn {
    pub user: String,
    pub password: Option<String>,
    pub host: String,
    pub port: u16,
    pub database: Option<String>,
}

impl Dsn {
    /// Parse `mysql://` or `mariadb://` URLs. User and password may be percent-encoded.
    pub fn parse(s: &str) -> Result<Dsn> {
        let bad =
            |why: &str| ShadowError::Invalid(format!("bad DSN ({why}); expected mysql://user:password@host:port/db"));
        let rest = s
            .strip_prefix("mysql://")
            .or_else(|| s.strip_prefix("mariadb://"))
            .ok_or_else(|| bad("scheme must be mysql:// or mariadb://"))?;
        let rest = rest.split(['?', '#']).next().unwrap_or("");
        let (auth, hostpart) = match rest.rsplit_once('@') {
            Some((a, h)) => (Some(a), h),
            None => (None, rest),
        };
        let (user, password) = match auth {
            Some(a) => match a.split_once(':') {
                Some((u, p)) => {
                    (decode(u).ok_or_else(|| bad("user"))?, Some(decode(p).ok_or_else(|| bad("password"))?))
                }
                None => (decode(a).ok_or_else(|| bad("user"))?, None),
            },
            None => ("root".to_owned(), None),
        };
        let (hostport, database) = match hostpart.split_once('/') {
            Some((h, d)) => (h, (!d.is_empty()).then(|| d.trim_end_matches('/').to_owned())),
            None => (hostpart, None),
        };
        let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or_else(|| bad("unclosed ["))?;
            (h.to_owned(), after.strip_prefix(':'))
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_owned(), Some(p)),
                None => (hostport.to_owned(), None),
            }
        };
        if host.is_empty() {
            return Err(bad("no host"));
        }
        let port = match port {
            Some(p) => p.parse().map_err(|_| bad("port"))?,
            None => 3306,
        };
        Ok(Dsn { user, password, host, port, database })
    }

    /// The host as seen from inside a container: the Docker host's loopback becomes `host.docker.internal`.
    pub fn container_host(&self) -> &str {
        match self.host.as_str() {
            "localhost" | "127.0.0.1" | "::1" => "host.docker.internal",
            h => h,
        }
    }
}

/// Shown without the password.
impl fmt::Display for Dsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        write!(f, "mysql://{}@{}:{}", self.user, host, self.port)?;
        if let Some(db) = &self.database {
            write!(f, "/{db}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Dsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Dsn({self})")
    }
}

fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_dsn() {
        let d = Dsn::parse("mysql://app:p%40ss%3Aword@db.internal:3307/shop?ssl-mode=REQUIRED").unwrap();
        assert_eq!(d.user, "app");
        assert_eq!(d.password.as_deref(), Some("p@ss:word"));
        assert_eq!(d.host, "db.internal");
        assert_eq!(d.port, 3307);
        assert_eq!(d.database.as_deref(), Some("shop"));
        assert_eq!(d.to_string(), "mysql://app@db.internal:3307/shop");
        assert!(!format!("{d:?}").contains("ss"));
    }

    #[test]
    fn defaults_and_loopback() {
        let d = Dsn::parse("mariadb://127.0.0.1").unwrap();
        assert_eq!((d.user.as_str(), d.port, d.database.as_deref(), d.password.as_deref()), ("root", 3306, None, None));
        assert_eq!(d.container_host(), "host.docker.internal");
        let v6 = Dsn::parse("mysql://u@[::1]:3310/x").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 3310));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(Dsn::parse("postgres://x@y/z").is_err());
        assert!(Dsn::parse("mysql://u@h:notaport/db").is_err());
        assert!(Dsn::parse("mysql://u@/db").is_err());
    }
}
