//! End-to-end test of milestones M1 and M2 against real MySQL containers: snapshot → shadow up → replay (A vs B
//! identical) → migrate → replay (a divergence) → shadow down.
//!
//! Needs Docker and pulls `mysql:8.0.40` (override with MREPLAY_TEST_IMAGE). Skipped unless MREPLAY_DOCKER_TESTS=1:
//!
//! ```sh
//! MREPLAY_DOCKER_TESTS=1 cargo test -p mreplay --test docker -- --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn enabled() -> bool {
    std::env::var("MREPLAY_DOCKER_TESTS").is_ok_and(|v| v == "1")
}

fn image() -> String {
    std::env::var("MREPLAY_TEST_IMAGE").unwrap_or_else(|_| "mysql:8.0.40".into())
}

fn docker(args: &[&str]) -> Output {
    Command::new("docker").args(args).stdin(Stdio::null()).output().expect("run docker")
}

fn mreplay(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_mreplay"))
        .args(args)
        .current_dir(dir)
        .env("MYSQL_PWD", "prodpw")
        .stdin(Stdio::null())
        .output()
        .expect("run mreplay");
    eprintln!(
        "$ mreplay {}\n{}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Removes the production container and any shadows when the test ends, pass or fail.
struct Cleanup {
    prod: String,
    dir: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_mreplay")).args(["shadow", "down"]).current_dir(&self.dir).output();
        let _ = docker(&["rm", "-f", "-v", &self.prod]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Run SQL as root in the production container.
fn prod_sql(prod: &str, sql: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("docker")
        .args(["exec", "-i", "-e", "MYSQL_PWD=prodpw", prod, "mysql", "-h127.0.0.1", "-uroot", "-N", "-B"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(sql.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A small traffic file: plain queries, a prepared statement with parameters, writes with NOW() and LAST_INSERT_ID,
/// volatile functions, an error on both sides, a catalog query, and two sessions contending for one row lock.
fn write_traffic(path: &Path) {
    use mr_traffic::{CaptureSource, Engine, Header, Record, ResultSummary, TrafficWriter, Value};
    let started_at = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let mut w = TrafficWriter::new(std::fs::File::create(path).unwrap()).unwrap();
    w.write(&Record::Header(Header {
        version: mr_traffic::FORMAT_VERSION,
        engine: Engine::MySql,
        server_version: "8.0.40".into(),
        source: CaptureSource::GeneralLog,
        started_at,
        snapshot_ref: None,
        server_vars: Default::default(),
    }))
    .unwrap();
    let mut t = 0u64;
    let mut seq = 0u32;
    let mut next = || {
        t += 1_000_000;
        seq += 1;
        (seq, t)
    };
    let query = |w: &mut TrafficWriter<std::fs::File>, sid: u32, sql: &str, next: &mut dyn FnMut() -> (u32, u64)| {
        let (seq, t) = next();
        w.write(&Record::Query { sid, seq, t, dur: 0, sql: sql.into(), result: ResultSummary::Unknown }).unwrap();
    };
    for sid in 1..=3 {
        let (_, t) = next();
        let vars = vec![("sql_mode".to_owned(), "STRICT_TRANS_TABLES".to_owned())];
        w.write(&Record::SessionStart { sid, t, user: "app".into(), db: Some("shop".into()), charset: 0, vars })
            .unwrap();
    }
    for sql in [
        "SELECT * FROM customers WHERE ref = 'C-3'",
        "SELECT COUNT(*), SUM(total), AVG(total) FROM orders",
        "SELECT id, status FROM orders WHERE customer_id = 7",
        "SELECT id FROM orders WHERE customer_id = 7 ORDER BY id DESC LIMIT 3",
        "INSERT INTO orders (customer_id, status, total) VALUES (3, 'new', 9.50)",
        "SELECT LAST_INSERT_ID()",
        "UPDATE orders SET total = total + 1 WHERE customer_id = 4",
        "SELECT NOW(), CURDATE()",
        "SELECT RAND(), UUID()",
        "SHOW TABLES",
        "SELECT no_such_column FROM orders",
    ] {
        query(&mut w, 1, sql, &mut next);
    }
    let (s, t1) = next();
    w.write(&Record::Prepare {
        sid: 1,
        seq: s,
        t: t1,
        stmt: 1,
        sql: "SELECT id, total FROM orders WHERE customer_id = ? AND status = ?".into(),
    })
    .unwrap();
    for (c, status) in [(5u64, "paid"), (6, "new"), (7, "sent")] {
        let (s, t1) = next();
        let params = vec![Value::UInt(c), Value::Text(status.into())];
        w.write(&Record::Execute { sid: 1, seq: s, t: t1, dur: 0, stmt: 1, params, result: ResultSummary::Unknown })
            .unwrap();
    }
    // Session 3 waits for session 2's row lock until session 2 commits.
    query(&mut w, 2, "BEGIN", &mut next);
    query(&mut w, 2, "UPDATE orders SET status = 'sent' WHERE id = 10", &mut next);
    query(&mut w, 3, "UPDATE orders SET status = 'paid' WHERE id = 10", &mut next);
    query(&mut w, 2, "SELECT status FROM orders WHERE id = 10", &mut next);
    query(&mut w, 2, "COMMIT", &mut next);
    query(&mut w, 3, "SELECT status FROM orders WHERE id = 10", &mut next);
    for sid in 1..=3 {
        let (_, t) = next();
        w.write(&Record::SessionEnd { sid, t }).unwrap();
    }
    w.finish().unwrap();
}

fn summary(dir: &Path, run: &str) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(run).join("summary.json")).unwrap()).unwrap()
}

#[test]
fn snapshot_shadows_and_migrate() {
    if !enabled() {
        eprintln!("skipped: set MREPLAY_DOCKER_TESTS=1 to run");
        return;
    }
    let id = std::process::id();
    let dir = std::env::temp_dir().join(format!("mreplay-docker-test-{id}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let prod = format!("mreplay-test-prod-{id}");
    let _cleanup = Cleanup { prod: prod.clone(), dir: dir.clone() };
    let image = image();

    let out = docker(&[
        "run",
        "-d",
        "--name",
        &prod,
        "-e",
        "MYSQL_ROOT_PASSWORD=prodpw",
        "-p",
        "127.0.0.1::3306",
        &image,
        "--gtid-mode=ON",
        "--enforce-gtid-consistency=ON",
        "--sql-mode=STRICT_TRANS_TABLES,ONLY_FULL_GROUP_BY",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let start = Instant::now();
    loop {
        let ok = docker(&["exec", "-e", "MYSQL_PWD=prodpw", &prod, "mysql", "-h127.0.0.1", "-uroot", "-e", "SELECT 1"]);
        if ok.status.success() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(600), "production container did not start");
        std::thread::sleep(Duration::from_secs(2));
    }
    prod_sql(
        &prod,
        "CREATE DATABASE shop; USE shop; SET SESSION cte_max_recursion_depth = 100000;
         CREATE TABLE customers (id INT UNSIGNED AUTO_INCREMENT PRIMARY KEY, ref VARCHAR(20) NOT NULL UNIQUE);
         CREATE TABLE orders (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, customer_id INT UNSIGNED NOT NULL,
           status VARCHAR(20) NOT NULL, total DECIMAL(12,2) NOT NULL,
           CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers (id));
         INSERT INTO customers (ref) WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
           SELECT CONCAT('C-', i) FROM n;
         INSERT INTO orders (customer_id, status, total) WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
           SELECT 1 + (i % 50), ELT(1 + (i % 3), 'new', 'paid', 'sent'), i % 97 FROM n;",
    );
    let port = String::from_utf8_lossy(&docker(&["port", &prod, "3306/tcp"]).stdout)
        .lines()
        .next()
        .and_then(|l| l.rsplit_once(':').map(|(_, p)| p.trim().to_owned()))
        .expect("published port");
    let checksum = prod_sql(&prod, "SELECT COUNT(*), SUM(total) FROM shop.orders");

    // Snapshot
    let dsn = format!("mysql://root@127.0.0.1:{port}/shop");
    let out = mreplay(&dir, &["snapshot", "--dsn", &dsn, "-o", "snap", "--image", &image]);
    assert!(out.status.success());
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("snap/snapshot.json")).unwrap()).unwrap();
    assert!(manifest["position"]["gtid_executed"].as_str().is_some_and(|g| g.contains(':')), "{manifest}");
    assert_eq!(manifest["server_vars"]["sql_mode"], "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES");

    // Shadows
    let (a, b) = (format!("t{id}a"), format!("t{id}b"));
    let out = mreplay(&dir, &["shadow", "up", "--snapshot", "snap", "--name", &a, "--name", &b]);
    assert!(out.status.success());
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(".mreplay/shadows.json")).unwrap()).unwrap();
    let root_pw = state["root_password"].as_str().unwrap().to_owned();
    for name in [&a, &b] {
        let c = format!("mreplay-{name}");
        let out = docker(&[
            "exec",
            "-e",
            &format!("MYSQL_PWD={root_pw}"),
            &c,
            "mysql",
            "-h127.0.0.1",
            "-uroot",
            "-N",
            "-B",
            "-e",
            "SELECT COUNT(*), SUM(total) FROM shop.orders; SELECT @@sql_mode;",
        ]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.starts_with(&checksum), "shadow {name} data differs from production: {text}");
        assert!(text.contains("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES"), "sql_mode not synced on {name}: {text}");
    }

    // Replay before any migration: A and B are identical, so every statement must match.
    write_traffic(&dir.join("t.mrt"));
    let out = mreplay(&dir, &["run", "--traffic", "t.mrt", "--a", &a, "--b", &b, "-o", "run/r1"]);
    assert_eq!(out.status.code(), Some(0));
    let s = summary(&dir, "run/r1");
    assert_eq!(s["counts"]["statements"], 21, "{s}");
    assert_eq!(s["counts"]["excluded"], 1, "{s}");
    assert_eq!(s["counts"]["replayed"], 20, "{s}");
    assert_eq!(s["counts"]["identical"], 20, "{s}");
    assert_eq!(s["counts"]["tool_errors"], 0, "{s}");
    assert_eq!(s["groups"].as_array().unwrap().len(), 0, "{s}");

    // A migration that works, on b
    std::fs::write(
        dir.join("ok.sql"),
        "ALTER TABLE orders MODIFY status VARCHAR(32) NOT NULL DEFAULT 'new', ADD INDEX idx_status (status);\n\
         CREATE TABLE order_events (id BIGINT AUTO_INCREMENT PRIMARY KEY, order_id BIGINT UNSIGNED NOT NULL);\n",
    )
    .unwrap();
    let out = mreplay(&dir, &["migrate", "--shadow", &b, "--sql-file", "ok.sql", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let changes: Vec<String> = outcome[0]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            format!("{} {} {}", c["kind"].as_str().unwrap(), c["object"].as_str().unwrap(), c["name"].as_str().unwrap())
        })
        .collect();
    assert_eq!(
        changes,
        ["changed column shop.orders.status", "added index shop.orders.idx_status", "added table shop.order_events"]
    );
    assert_eq!(outcome[0]["counts"]["ddl"], 2);
    assert!(dir.join(format!("run/migrate/{b}/schema-diff.txt")).exists());

    // A migration that breaks a query, on b: the replay finds it and exits 1.
    std::fs::write(dir.join("rename.sql"), "ALTER TABLE customers RENAME COLUMN ref TO code;\n").unwrap();
    let out = mreplay(&dir, &["migrate", "--shadow", &b, "--sql-file", "rename.sql"]);
    assert_eq!(out.status.code(), Some(0));
    let out = mreplay(&dir, &["run", "--traffic", "t.mrt", "--a", &a, "--b", &b, "-o", "run/r2"]);
    assert_eq!(out.status.code(), Some(1));
    let s = summary(&dir, "run/r2");
    assert_eq!(s["blocking"], 1, "{s}");
    let g = &s["groups"][0];
    assert_eq!(g["class"], "error_new", "{s}");
    assert_eq!(g["fingerprint"], "select * from customers where ref = ?", "{s}");
    assert_eq!(g["samples"][0]["b"]["code"], 1054, "{s}");
    assert_eq!(s["counts"]["identical"], 19, "{s}");

    // A migration that fails, on a: exit code 1, and the change made before the error is still reported.
    std::fs::write(dir.join("bad.sql"), "ALTER TABLE orders ADD COLUMN note TEXT;\nSELECT * FROM missing_table;\n")
        .unwrap();
    let out = mreplay(&dir, &["migrate", "--shadow", &a, "--sql-file", "bad.sql", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome[0]["success"], false);
    assert!(outcome[0]["failure"].as_str().unwrap().contains("missing_table"));
    assert_eq!(outcome[0]["changes"][0]["name"], "shop.orders.note");

    // Down
    let out = mreplay(&dir, &["shadow", "down"]);
    assert!(out.status.success());
    assert!(!docker(&["inspect", &format!("mreplay-{a}")]).status.success());
    assert!(!dir.join(".mreplay/shadows.json").exists());
}
