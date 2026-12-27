//! Running the MySQL client tools inside containers.
//!
//! Passwords travel in the `MYSQL_PWD` environment variable: `docker -e MYSQL_PWD` copies it from the docker CLI's own
//! environment, so it never appears on a command line.

use std::io::Write;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use crate::docker::Docker;
use crate::tsv::{self, Row};
use crate::{Result, ShadowError};

/// Marker row separating the results of [`Client::query_sections`].
const SECTION: &str = "__mreplay_section__";

#[derive(Debug, Clone)]
pub enum Endpoint {
    /// A shadow: `docker exec` into the container and connect over its own loopback.
    Container(String),
    /// Another server: `docker run --rm` the image and connect to `host:port`.
    Remote { image: String, host: String, port: u16 },
}

#[derive(Debug, Clone)]
pub struct Client<'a> {
    pub docker: &'a Docker,
    pub endpoint: Endpoint,
    /// `mysql` or `mariadb`.
    pub program: String,
    pub user: String,
    pub password: String,
    pub database: Option<String>,
}

impl<'a> Client<'a> {
    /// Docker arguments that run `program` against this endpoint, followed by `extra`.
    fn args(&self, program: &str, extra: &[String]) -> Vec<String> {
        let mut a: Vec<String> = match &self.endpoint {
            Endpoint::Container(c) => {
                vec!["exec".into(), "-i".into(), "-e".into(), "MYSQL_PWD".into(), c.clone(), program.into()]
            }
            Endpoint::Remote { image, .. } => vec![
                "run".into(),
                "--rm".into(),
                "-i".into(),
                "--add-host=host.docker.internal:host-gateway".into(),
                "-e".into(),
                "MYSQL_PWD".into(),
                image.clone(),
                program.into(),
            ],
        };
        let (host, port) = match &self.endpoint {
            Endpoint::Container(_) => ("127.0.0.1".to_owned(), 3306),
            Endpoint::Remote { host, port, .. } => (host.clone(), *port),
        };
        a.extend([format!("--host={host}"), format!("--port={port}"), format!("--user={}", self.user)]);
        a.extend(extra.iter().cloned());
        a
    }

    /// Start `program` (a client tool in the image) with the given standard input and output.
    pub fn spawn(&self, program: &str, extra: &[String], stdin: Stdio, stdout: Stdio) -> Result<Child> {
        self.docker
            .command()
            .args(self.args(program, extra))
            .env("MYSQL_PWD", &self.password)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ShadowError::DockerMissing(e.to_string()))
    }

    /// Run SQL (one or more statements) and return the rows of the last result.
    pub fn query(&self, sql: &str) -> Result<Vec<Row>> {
        let mut extra = vec!["-N".into(), "-B".into(), "--default-character-set=utf8mb4".into()];
        if let Some(db) = &self.database {
            extra.push(db.clone());
        }
        let mut child = self.spawn(&self.program, &extra, Stdio::piped(), Stdio::piped())?;
        let written = {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            stdin.write_all(sql.as_bytes()).and_then(|()| stdin.write_all(b"\n"))
        };
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(ShadowError::Client { program: self.program.clone(), message: clean_stderr(&out.stderr) });
        }
        written?;
        Ok(tsv::parse(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Run several statements in one client session (one `docker exec`) and return each one's rows. `sections[i]`
    /// is the result of `queries[i]`; a query may be several statements, of which the last result counts.
    pub fn query_sections<S: AsRef<str>>(&self, queries: &[S]) -> Result<Vec<Vec<Row>>> {
        let mut sql = String::new();
        for q in queries {
            sql.push_str("SELECT '");
            sql.push_str(SECTION);
            sql.push_str("';\n");
            sql.push_str(q.as_ref().trim().trim_end_matches(';'));
            sql.push_str(";\n");
        }
        let rows = self.query(&sql)?;
        let mut sections: Vec<Vec<Row>> = Vec::with_capacity(queries.len());
        for r in rows {
            if r.len() == 1 && r[0].as_deref() == Some(SECTION) {
                sections.push(Vec::new());
            } else if let Some(last) = sections.last_mut() {
                last.push(r);
            }
        }
        if sections.len() != queries.len() {
            return Err(ShadowError::Invalid(format!("expected {} results, got {}", queries.len(), sections.len())));
        }
        Ok(sections)
    }

    /// Run SQL, ignoring any result.
    pub fn execute(&self, sql: &str) -> Result<()> {
        self.query(sql).map(|_| ())
    }

    /// Wait until the server accepts TCP connections and answers a query. A shadow's entrypoint first runs a
    /// temporary server without networking to initialize the data directory, so this waits for the real one.
    pub fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        let container = match &self.endpoint {
            Endpoint::Container(c) => Some(c.clone()),
            Endpoint::Remote { .. } => None,
        };
        loop {
            let err = match self.query("SELECT 1") {
                Ok(_) => return Ok(()),
                Err(e) => e,
            };
            if let Some(c) = &container
                && !self.docker.running(c)
            {
                return Err(ShadowError::Invalid(format!(
                    "container {c} stopped while starting. Its log ends with:\n{}",
                    self.docker.logs_tail(c, 25)
                )));
            }
            if start.elapsed() > timeout {
                return Err(ShadowError::Timeout(format!("server not ready after {}s: {err}", timeout.as_secs())));
            }
            std::thread::sleep(Duration::from_millis(1000));
        }
    }
}

/// Client error output, without the noise the tools print on every run.
pub(crate) fn clean_stderr(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    let kept: Vec<&str> = s
        .lines()
        .filter(|l| !l.contains("Using a password on the command line") && !l.contains("Deprecated program name"))
        .collect();
    let joined = kept.join("\n");
    let joined = joined.trim();
    if joined.chars().count() > 2000 {
        joined.chars().take(1999).collect::<String>() + "…"
    } else {
        joined.to_owned()
    }
}
