//! Rough throughput check: `cargo run --release -p sql-rewrite --example fp_bench`.
use std::time::Instant;

fn main() {
    let sql = "SELECT o.id, o.total FROM orders o JOIN items i ON i.order_id = o.id WHERE o.customer_id = 123456 AND i.sku IN (17, 99, 7)";
    let n = 200_000;
    let t = Instant::now();
    let mut total = 0usize;
    for _ in 0..n {
        total += sql_rewrite::tokenize(sql, sql_rewrite::Dialect::MySql).len();
    }
    let lex = t.elapsed();
    let t = Instant::now();
    for _ in 0..n {
        total += sql_rewrite::fingerprint(sql, sql_rewrite::Dialect::MySql).len();
    }
    let fp = t.elapsed();
    println!(
        "tokenize {:.2} µs, fingerprint {:.2} µs ({total})",
        lex.as_secs_f64() * 1e6 / n as f64,
        fp.as_secs_f64() * 1e6 / n as f64
    );
}
