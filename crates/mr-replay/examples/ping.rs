//! Round-trip timing against a shadow: `ping HOST PORT USER` with the password in MYSQL_PWD.
use std::time::Instant;

use mysql::prelude::Queryable;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pw = std::env::var("MYSQL_PWD").unwrap_or_default();
    let opts = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(args[1].clone()))
        .tcp_port(args[2].parse().unwrap())
        .user(Some(args[3].clone()))
        .pass(Some(pw))
        .prefer_socket(false);
    for _ in 0..3 {
        let t = Instant::now();
        let mut c = mysql::Conn::new(opts.clone()).unwrap();
        println!("connect {:?}", t.elapsed());
        let t = Instant::now();
        for _ in 0..50 {
            c.query_drop("SELECT 1").unwrap();
        }
        println!("SELECT 1 avg {:?}", t.elapsed() / 50);
        let t = Instant::now();
        for _ in 0..50 {
            let _: Vec<(u64, String)> = c.query("SELECT id, status FROM shop.orders WHERE customer_id = 7").unwrap();
        }
        println!("orders query avg {:?}", t.elapsed() / 50);
    }
}
