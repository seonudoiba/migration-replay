//! End-to-end tests of the `mreplay` binary: import a log, inspect and export the traffic file.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn mreplay(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mreplay")).args(args).output().expect("run mreplay")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mreplay-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stdout(o: &Output) -> String {
    assert!(
        o.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn import_inspect_export_general_log() {
    let dir = temp_dir("general");
    let mrt = dir.join("traffic.mrt");
    let log = fixture("general.log");

    let out = mreplay(&[
        "import",
        "--from",
        "general-log",
        log.to_str().unwrap(),
        "-o",
        mrt.to_str().unwrap(),
        "--exclude-user",
        "repl",
        "--exclude-user",
        "monitor",
        "--json",
    ]);
    let report: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    // SET NAMES, 2 × customer_ref SELECT, 2 × Execute, UPDATE; monitor's SELECT 1 is filtered.
    assert_eq!(report["statements_written"], 6);
    assert_eq!(report["filtered"]["user"], 1);
    assert_eq!(report["sessions_written"], 2);
    assert!(!dir.join("traffic.mrt.partial").exists());

    let out = mreplay(&["inspect", mrt.to_str().unwrap(), "--json"]);
    let stats: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(stats["engine"], "MySQL");
    assert_eq!(stats["server_version"], "8.0.40");
    assert_eq!(stats["source"], "general-log");
    assert_eq!(stats["statements"], 6);
    assert_eq!(stats["writes"], 1);
    assert_eq!(stats["sessions"], 2);
    assert_eq!(stats["sessions_without_connect"], 1, "thread 14 connected before the log began");
    assert_eq!(stats["fingerprint_count"], 4);
    let top = &stats["top_fingerprints"][0];
    assert_eq!(top["count"], 2);
    assert_eq!(stats["databases"]["shop"], 5);

    let text = stdout(&mreplay(&["inspect", mrt.to_str().unwrap()]));
    assert!(text.contains("Statements    6 · 16.7 % writes"), "{text}");
    assert!(text.contains("select * from orders where customer_ref = ?"), "{text}");

    let jsonl = dir.join("traffic.jsonl");
    stdout(&mreplay(&["export", mrt.to_str().unwrap(), "--jsonl", "-o", jsonl.to_str().unwrap()]));
    let lines: Vec<serde_json::Value> =
        std::fs::read_to_string(&jsonl).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(lines[0].get("Header").is_some());
    let update = lines
        .iter()
        .find_map(|l| l.get("Query").filter(|q| q["sql"].as_str().unwrap().starts_with("UPDATE")))
        .expect("UPDATE exported");
    assert_eq!(update["sql"], "UPDATE orders\n   SET status = 'paid'\n WHERE id = 42");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn bad_input_exits_with_code_2() {
    let dir = temp_dir("bad");
    let not_traffic = dir.join("x.mrt");
    std::fs::write(&not_traffic, b"definitely not a traffic file").unwrap();
    let out = mreplay(&["inspect", not_traffic.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("bad magic"));

    let empty = dir.join("empty.log");
    std::fs::write(&empty, b"").unwrap();
    let out =
        mreplay(&["import", "--from", "slow-log", empty.to_str().unwrap(), "-o", dir.join("o.mrt").to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!dir.join("o.mrt").exists());
    assert!(!dir.join("o.mrt.partial").exists());
    std::fs::remove_dir_all(&dir).ok();
}
