//! One captured session on one shadow: a connection, its prepared statements, and its clock.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mr_shadow::quote_ident;
use mysql::prelude::{Protocol, Queryable};
use mysql::{Conn, OptsBuilder, Params, QueryResult, Statement, Value};

use crate::outcome::{ColumnInfo, Outcome, RowHasher};

/// Where a shadow listens.
#[derive(Debug, Clone)]
pub struct Target {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// Columns the migration added, as lowercase `schema.table.column`: results are also hashed without them, so a
    /// `SELECT *` that only gained columns can be told apart from a changed result. Empty on A.
    pub added_columns: Arc<HashSet<String>>,
}

/// One step of a session.
#[derive(Debug, Clone)]
pub enum Op {
    Start { db: Option<String>, vars: Vec<(String, String)> },
    InitDb { db: String },
    Query { sql: String, timestamp: Option<f64> },
    Prepare { stmt: u32, sql: String },
    Execute { stmt: u32, params: Vec<Value>, timestamp: Option<f64> },
    Close { stmt: u32 },
}

pub struct ShadowSession {
    target: Target,
    conn: Option<Conn>,
    stmts: HashMap<u32, Statement>,
    /// Set after a replayer error: the session's state is unknown, so the rest of it is not replayed here.
    broken: Option<String>,
    /// The last `SET TIMESTAMP` sent, to skip repeats.
    timestamp: Option<f64>,
}

impl ShadowSession {
    pub fn new(target: Target) -> Self {
        ShadowSession { target, conn: None, stmts: HashMap::new(), broken: None, timestamp: None }
    }

    fn connect(&mut self) -> Result<(), String> {
        let opts = OptsBuilder::new()
            .ip_or_hostname(Some(self.target.host.clone()))
            .tcp_port(self.target.port)
            .user(Some(self.target.user.clone()))
            .pass(Some(self.target.password.clone()))
            .prefer_socket(false)
            .stmt_cache_size(Some(0));
        let mut conn = Conn::new(opts).map_err(|e| format!("cannot connect to shadow {}: {e}", self.target.name))?;
        conn.query_drop("SET NAMES utf8mb4").map_err(|e| e.to_string())?;
        self.conn = Some(conn);
        Ok(())
    }

    fn tool_error(&mut self, message: String) -> Outcome {
        self.broken = Some(message.clone());
        self.conn = None;
        Outcome::ToolError { message }
    }

    /// Run one step. Database errors are outcomes to compare; anything else is a [`Outcome::ToolError`].
    pub fn apply(&mut self, op: &Op) -> Outcome {
        if let Some(why) = &self.broken {
            return Outcome::ToolError { message: format!("session unusable: {why}") };
        }
        if self.conn.is_none()
            && let Err(e) = self.connect()
        {
            return self.tool_error(e);
        }
        let result = match op {
            Op::Start { db, vars } => self.start(db.as_deref(), vars),
            Op::InitDb { db } => self.run_text(&format!("USE {}", quote_ident(db)), None),
            Op::Query { sql, timestamp } => self.run_text(sql, *timestamp),
            Op::Prepare { stmt, sql } => self.prepare(*stmt, sql),
            Op::Execute { stmt, params, timestamp } => self.execute(*stmt, params, *timestamp),
            Op::Close { stmt } => {
                if let (Some(s), Some(conn)) = (self.stmts.remove(stmt), self.conn.as_mut()) {
                    let _ = conn.close(s);
                }
                Ok(Outcome::Ok { affected_rows: 0, last_insert_id: None, warnings: 0 })
            }
        };
        match result {
            Ok(o) => o,
            Err(e) => self.tool_error(e),
        }
    }

    fn conn(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("connected in apply")
    }

    fn start(&mut self, db: Option<&str>, vars: &[(String, String)]) -> Result<Outcome, String> {
        let mut last = Outcome::Ok { affected_rows: 0, last_insert_id: None, warnings: 0 };
        if let Some(db) = db {
            last = self.run_text(&format!("USE {}", quote_ident(db)), None)?;
            if last.is_error() {
                return Ok(last);
            }
        }
        for (name, value) in vars {
            if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                continue;
            }
            let literal = if value.parse::<f64>().is_ok() || matches!(value.as_str(), "ON" | "OFF") {
                value.clone()
            } else {
                mr_shadow::quote_str(value)
            };
            let o = self.run_text(&format!("SET SESSION {name} = {literal}"), None)?;
            if o.is_error() {
                last = o;
            }
        }
        Ok(last)
    }

    /// `SET TIMESTAMP` so `NOW()` and default timestamps match the capture on every shadow.
    fn set_clock(&mut self, timestamp: Option<f64>) -> Result<(), String> {
        if let Some(ts) = timestamp
            && self.timestamp != Some(ts)
        {
            match self.conn().query_drop(format!("SET TIMESTAMP = {ts:.6}")) {
                Ok(()) => self.timestamp = Some(ts),
                Err(e) => Outcome::from_mysql_error(e).map(|_| ())?,
            }
        }
        Ok(())
    }

    fn run_text(&mut self, sql: &str, timestamp: Option<f64>) -> Result<Outcome, String> {
        // A clock change travels with the statement, as a two-statement query: one round trip, not two.
        let clock = timestamp.filter(|ts| self.timestamp != Some(*ts));
        let text = match clock {
            Some(ts) => std::borrow::Cow::Owned(format!("SET TIMESTAMP = {ts:.6}; {sql}")),
            None => std::borrow::Cow::Borrowed(sql),
        };
        let added = Arc::clone(&self.target.added_columns);
        let (outcome, sent) = match self.conn().query_iter(text.as_ref()) {
            Ok(result) => (collect(result, usize::from(clock.is_some()), &added), true),
            Err(e) => (Outcome::from_mysql_error(e), false),
        };
        if !sent {
            // Unknown whether the SET ran: send it again next time.
            self.timestamp = None;
        } else if clock.is_some() {
            self.timestamp = clock;
        }
        outcome
    }

    fn prepare(&mut self, stmt: u32, sql: &str) -> Result<Outcome, String> {
        if let Some(old) = self.stmts.remove(&stmt) {
            let _ = self.conn().close(old);
        }
        match self.conn().prep(sql) {
            Ok(s) => {
                self.stmts.insert(stmt, s);
                Ok(Outcome::Ok { affected_rows: 0, last_insert_id: None, warnings: 0 })
            }
            Err(e) => Outcome::from_mysql_error(e),
        }
    }

    fn execute(&mut self, stmt: u32, params: &[Value], timestamp: Option<f64>) -> Result<Outcome, String> {
        let Some(s) = self.stmts.get(&stmt).cloned() else {
            return Ok(Outcome::NotPrepared);
        };
        self.set_clock(timestamp)?;
        let params = if params.is_empty() { Params::Empty } else { Params::Positional(params.to_vec()) };
        let added = Arc::clone(&self.target.added_columns);
        match self.conn().exec_iter(&s, params) {
            Ok(result) => collect(result, 0, &added),
            Err(e) => Outcome::from_mysql_error(e),
        }
    }
}

/// Read every result set of a response, ignoring the first `skip` (the answers to statements the replayer added).
fn collect<P: Protocol>(
    mut result: QueryResult<'_, '_, '_, P>,
    skip: usize,
    added: &HashSet<String>,
) -> Result<Outcome, String> {
    for _ in 0..skip {
        let Some(set) = result.iter() else { break };
        for row in set {
            if let Err(e) = row {
                return Outcome::from_mysql_error(e);
            }
        }
    }
    let mut hasher: Option<(RowHasher, Vec<ColumnInfo>)> = None;
    let mut affected = 0u64;
    let mut last_insert_id = None;
    let mut warnings = 0u16;
    loop {
        affected += result.affected_rows();
        last_insert_id = result.last_insert_id().or(last_insert_id);
        warnings = warnings.saturating_add(result.warnings());
        let Some(set) = result.iter() else { break };
        let meta = set.columns();
        let columns: Vec<ColumnInfo> = meta
            .as_ref()
            .iter()
            .map(|c| ColumnInfo { name: c.name_str().into_owned(), type_code: c.column_type() as u8 })
            .collect();
        let hidden: Vec<bool> = if added.is_empty() {
            Vec::new()
        } else {
            meta.as_ref()
                .iter()
                .map(|c| {
                    let key = format!("{}.{}.{}", c.schema_str(), c.org_table_str(), c.org_name_str()).to_lowercase();
                    added.contains(&key)
                })
                .collect()
        };
        if columns.is_empty() {
            // An OK packet (e.g. the status of a CALL): its counts were read above.
            for row in set {
                if let Err(e) = row {
                    return Outcome::from_mysql_error(e);
                }
            }
            continue;
        }
        let types: Vec<u8> = columns.iter().map(|c| c.type_code).collect();
        let (h, cols) = hasher.get_or_insert_with(|| (RowHasher::new(), Vec::new()));
        if hidden.contains(&true) {
            h.hide(&columns, &hidden);
        }
        cols.extend(columns);
        for row in set {
            match row {
                Ok(r) => h.add(&r.unwrap(), &types, &hidden),
                Err(e) => return Outcome::from_mysql_error(e),
            }
        }
    }
    Ok(match hasher {
        Some((h, cols)) => h.finish(cols, warnings),
        None => Outcome::Ok { affected_rows: affected, last_insert_id, warnings },
    })
}
