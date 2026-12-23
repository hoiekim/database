//! `--big`: G1 of `docs/SCALING.md`, one database larger than any one
//! server, on a cluster that runs on machines of its own and keeps its
//! archive in an object store (`bench/cluster/run.sh` starts one, and
//! `docs/PERFORMANCE.md`, "On machines of their own", says how).
//!
//! ```text
//! BENCH_ROUTER=10.0.0.10:5433 BENCH_SERVERS_AT=10.0.0.1:5432,10.0.0.2:5432,10.0.0.3:5432 \
//! BENCH_BIG_GB=1000 BENCH_SHARDS=64 target/release/bench-standard --big
//! ```
//!
//! It makes the sharded database `big` and its table `rows` (a number
//! and a kilobyte of text, split by the number), loads `BENCH_BIG_GB`
//! gigabytes of rows into it (unless `BENCH_BIG_LOADED=1`), and then:
//!
//! - **a take-up**: each of `BENCH_BIG_WAKES` shards (3 unless set) is
//!   let go by the server that has it, and is woken by a connection to
//!   it through the router that reads a row: the time from the
//!   connection to the row, which is G1's first request. The server it
//!   wakes on has none of it: the servers run with `DATABASE_WARM_MB=0`;
//! - **random reads**: 2,000 rows by their number, from all over the
//!   database, the first time and again;
//! - **a full count** of the rows, which reads every shard on every
//!   server.
//!
//! `BENCH_SERVERS_AT` lists the servers' addresses, to which the
//! request that lets a shard go is sent; `BENCH_ADMIN_PASSWORD` is their
//! administrator's password (`bench-admin` unless set).

use std::time::{Duration, Instant};

use database_client::*;

use crate::{mix, CONNECTIONS};

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

const ROW_BYTES: usize = 1000;
const PER_INSERT: i64 = 500;
const PASSWORD: &str = "big";

fn table() -> TableDef {
    TableDef::new("rows").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"])
}

fn split(address: &str) -> (String, u16) {
    let (host, port) = address.rsplit_once(':').unwrap_or_else(|| panic!("{address}: not host:port"));
    (host.to_string(), port.parse().unwrap_or_else(|_| panic!("{address}: not host:port")))
}

async fn connect(address: &str, database: &str, password: &str, pool: usize) -> Client {
    let (host, port) = split(address);
    let mut config = Config::new(&host, port, database, password);
    config.pool_size = pool;
    Client::connect(config).await.unwrap_or_else(|e| panic!("{database} at {address}: {e}"))
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

/// Lets `name` go from whichever of `servers` has it.
async fn let_go(servers: &[String], admin_password: &str, name: &str) {
    let mut refused = Vec::new();
    for server in servers {
        let admin = connect(server, "", admin_password, 1).await;
        match admin.admin().detach(name).await {
            Ok(()) => return,
            Err(e) => refused.push(format!("{server}: {e}")),
        }
    }
    panic!("no server let {name} go: {}", refused.join("; "));
}

pub async fn big() {
    let router = std::env::var("BENCH_ROUTER").expect("BENCH_ROUTER: the router's host:port");
    let servers: Vec<String> = std::env::var("BENCH_SERVERS_AT").expect("BENCH_SERVERS_AT: the servers' host:port, separated by commas").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let admin_password = std::env::var("BENCH_ADMIN_PASSWORD").unwrap_or_else(|_| "bench-admin".to_string());
    let gigabytes: f64 = env_or("BENCH_BIG_GB", 1.0);
    let shards: u32 = env_or("BENCH_SHARDS", 4);
    let wakes: u32 = env_or::<u32>("BENCH_BIG_WAKES", 3).min(shards);
    let connections: usize = env_or("BENCH_CONNECTIONS", CONNECTIONS);
    let rows = (gigabytes * 1e9) as i64 / ROW_BYTES as i64;
    println!("\n## One database larger than a server: {gigabytes} GB in {rows} rows of {ROW_BYTES} B, {shards} shards, {} servers\n", servers.len());

    let admin = connect(&router, "", &admin_password, 1).await;
    admin.admin().create_sharded_database_if_not_exists("big", PASSWORD, shards).await.expect("the database big");
    let db = connect(&router, "big", PASSWORD, connections).await;
    if std::env::var("BENCH_BIG_LOADED").is_ok_and(|v| v == "1") {
        println!("Loaded already.");
    } else {
        db.create_sharded_table(table(), ["id"]).await.expect("the table rows");
        let next = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
        let from = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..connections {
            let (db, next) = (db.clone(), next.clone());
            tasks.push(tokio::spawn(async move {
                let body = "x".repeat(ROW_BYTES - 8);
                loop {
                    let first = next.fetch_add(PER_INSERT, std::sync::atomic::Ordering::Relaxed);
                    if first >= rows {
                        return;
                    }
                    let mut insert = Insert::into("rows").columns(["id", "body"]);
                    for id in first..(first + PER_INSERT).min(rows) {
                        // Rows that differ, as rows do: a page of them packs
                        // to what such a page packs to, not to nothing.
                        insert = insert.values([Value::Int(id + 1), Value::Text(format!("{:08x}{}", mix(id as u64) as u32, &body))]);
                    }
                    db.insert(insert).await.expect("a part of the load");
                }
            }));
        }
        let mut said = Instant::now();
        while !tasks.iter().all(|task| task.is_finished()) {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if said.elapsed() > Duration::from_secs(60) {
                let done = next.load(std::sync::atomic::Ordering::Relaxed).min(rows);
                eprintln!("loaded {done} of {rows} rows, {:.0} MB a second", done as f64 * ROW_BYTES as f64 / 1e6 / from.elapsed().as_secs_f64());
                said = Instant::now();
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        let took = from.elapsed().as_secs_f64();
        println!("| Load | {took:.0} s | {:.0} MB a second |", rows as f64 * ROW_BYTES as f64 / 1e6 / took);
    }

    println!("\n| | time |\n|---|---:|");
    let mut woken = Vec::new();
    for n in 0..wakes {
        let name = format!("big--{n}");
        let_go(&servers, &admin_password, &name).await;
        let from = Instant::now();
        let shard = connect(&router, &name, PASSWORD, 1).await;
        let read = shard.query(Query::table("rows").whole().limit(1)).await.expect("a row of the shard");
        let took = from.elapsed();
        assert_eq!(read.len(), 1, "{name} holds rows");
        println!("| {name} let go, then connected to and a row read | {} |", ms(took));
        woken.push(took);
    }
    if !woken.is_empty() {
        println!("| A shard taken up and its first request answered, the median of {} | {} |", woken.len(), ms(median(woken)));
    }
    for what in ["the first time", "again"] {
        let from = Instant::now();
        for n in 0..2000u64 {
            let id = 1 + (mix(n ^ 0xB16) % rows as u64) as i64;
            assert!(db.get("rows", [id]).await.expect("a read").is_some(), "row {id}");
        }
        println!("| 2,000 rows by their number, from all over it, {what} | {:.2} ms each |", from.elapsed().as_secs_f64() * 1000.0 / 2000.0);
    }
    let from = Instant::now();
    let counted = db.query(Query::table("rows").planned().select("n", count())).await.expect("the count");
    println!("| Every row counted | {:.1} s |", from.elapsed().as_secs_f64());
    assert_eq!(counted.first().and_then(|row| row.get::<i64>("n").ok()), Some(rows), "every row there");
}
