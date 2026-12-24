//! The program `bench-standard`: the standard workloads the cluster's
//! design is measured by, TPC-C and YCSB (`standard.rs`, `tpcc.rs`,
//! `ycsb.rs`), and a model of a cluster's order (`order.rs`), on the
//! targets of `bench` and on several servers at once.
//!
//! ```text
//! cargo build --release -p hoie-database && cargo build --release -p database-bench
//! target/release/bench-standard --tpcc --only ours,cluster,postgres,cockroach --cluster-binary target/release/database-cluster
//! target/release/bench-standard --ycsb --only ours,postgres
//! target/release/bench-standard --order
//! ```
//!
//! `--tpcc` or `--ycsb` runs that workload on the targets `--only` names
//! (`ours` and `postgres` unless it does): `ours`, `cluster`, `postgres`
//! and `cockroach`, as `bench` has them, and of several servers, each
//! a process on this machine: `sharded` (this server, built with its
//! `cluster` feature and this program with its own: `BENCH_SERVERS`
//! servers, 3 unless set, hold one database of `BENCH_SHARDS` shards, 4
//! unless set) and `cockroaches` (three nodes of CockroachDB as one
//! cluster), and `tidb`, TiDB spoken to by MySQL's protocol (`mysql.rs`):
//! the servers `BENCH_TIDB` names, on machines of their own, or one
//! `tidb-server` on this machine (`start_tidb`). `--order` runs the
//! model of transfers across shards. `--big` runs G1's measurements on
//! a cluster of machines of its own (`big.rs`), and `sharded` is that
//! cluster where `BENCH_ROUTER` names its router (`sharded_elsewhere`).
//!
//! What starts and measures a target is the library's, `bench`'s own
//! (`src/lib.rs`): it is a program of its own so that `bench`, which the
//! benchmark guard runs, holds none of this.

#[cfg(feature = "cluster")]
mod big;
mod mysql;
mod order;
mod standard;
mod tpcc;
mod ycsb;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "cluster")]
use database_client::{Client, Config};
use database_bench::*;

/// What a workload here runs on: `bench`'s targets, and a server that
/// speaks MySQL's protocol (TiDB), which `bench` has no use for.
#[derive(Clone)]
pub enum Target {
    Ours(database_client::Client),
    Pg(Arc<Pg>),
    My(Arc<mysql::My>),
}

impl Target {
    pub fn pg(&self, worker: usize) -> &PgConn {
        match self {
            Target::Pg(pg) => &pg.clients[worker % pg.clients.len()],
            _ => unreachable!("a target that speaks Postgres's protocol"),
        }
    }

    pub fn my(&self, worker: usize) -> &mysql::MyConn {
        match self {
            Target::My(my) => &my.clients[worker % my.clients.len()],
            _ => unreachable!("a target that speaks MySQL's protocol"),
        }
    }
}

/// What the `sharded` target is called: a database split into shards
/// over several servers of a cluster, reached through the cluster's
/// router.
#[cfg(feature = "cluster")]
const SHARDED: &str = "database, sharded";

/// What the `sharded` target is called where its cluster runs on
/// machines of its own (`BENCH_ROUTER`).
#[cfg(feature = "cluster")]
const SHARDED_ELSEWHERE: &str = "database, sharded, on servers of its own";

/// The `sharded` target where `BENCH_ROUTER` names the router of a
/// cluster that runs on machines of their own, started by
/// `bench/cluster/run.sh`: the database `bench` made there, of `shards`
/// shards, if it is not there yet, and a client of it through the
/// router. Nothing is measured of the servers from here, which are not
/// this machine's.
#[cfg(feature = "cluster")]
async fn sharded_elsewhere(shards: u32) -> (Server, Client) {
    let router = std::env::var("BENCH_ROUTER").expect("BENCH_ROUTER");
    let (host, port) = router.rsplit_once(':').expect("BENCH_ROUTER is host:port");
    let port: u16 = port.parse().expect("BENCH_ROUTER is host:port");
    let password = std::env::var("BENCH_ADMIN_PASSWORD").unwrap_or_else(|_| "bench-admin".to_string());
    let admin = Client::connect(Config::new(host, port, "", &password)).await.unwrap_or_else(|e| panic!("the router at {router}: {e}"));
    admin.admin().create_sharded_database_if_not_exists("bench", "bench", shards).await.expect("the database bench");
    let mut config = Config::new(host, port, "bench", "bench");
    config.pool_size = CONNECTIONS;
    let dir = bench_dir("sharded-elsewhere");
    let _ = std::fs::create_dir_all(&dir);
    (Server { child: None, dir, as_postgres: false, cage: None, name: SHARDED_ELSEWHERE }, Client::connect(config).await.expect("the database bench"))
}

/// How many servers the `sharded` target runs: `BENCH_SERVERS`, 3 unless
/// set.
#[cfg(feature = "cluster")]
fn sharded_servers() -> usize {
    std::env::var("BENCH_SERVERS").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(3)
}

/// How many shards its database has: `BENCH_SHARDS`, a power of two, 4
/// unless set.
#[cfg(feature = "cluster")]
fn sharded_shards() -> u32 {
    std::env::var("BENCH_SHARDS").ok().and_then(|n| n.parse().ok()).filter(|n: &u32| n.is_power_of_two()).unwrap_or(4)
}

/// Starts `servers` of this server as one cluster, each a process of
/// its own on this machine, with a router in front of them, makes the
/// database `bench` of `shards` shards, and returns a client that
/// connects to it through the router. `binary` is a server built with
/// the `cluster` feature. The archive and the catalog are directories
/// the servers share.
#[cfg(feature = "cluster")]
async fn start_sharded(binary: &Path, servers: usize, shards: u32, cache_mb: u32) -> (Vec<Server>, Cluster, Client) {
    let shared = bench_dir("sharded-shared");
    let _ = std::fs::remove_dir_all(&shared);
    let log = || match std::env::var_os("BENCH_SERVER_LOG") {
        Some(path) => Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(path).expect("the server's log file")),
        None => Stdio::null(),
    };
    let mut started = Vec::new();
    let mut first = 0;
    for n in 0..servers {
        let dir = bench_dir(&format!("sharded-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        let node = free_port();
        if n == 0 {
            first = node;
        }
        let cage = limits::limits().cage("sharded");
        let child = limits::limits()
            .command(cage.as_ref(), binary)
            .arg("serve")
            .env("DATABASE_DATA", &dir)
            .env("DATABASE_LISTEN", format!("127.0.0.1:{node}"))
            .env("DATABASE_ADMIN_PASSWORD", "bench-admin")
            .env("DATABASE_CACHE_MB", cache_mb.to_string())
            .env("DATABASE_ARCHIVE", shared.join("archive"))
            .env("DATABASE_CLUSTER", shared.join("cluster"))
            .env("DATABASE_NODE", format!("127.0.0.1:{node}"))
            // Nothing is let go but what the benchmark lets go.
            .env("DATABASE_IDLE_SECONDS", "0")
            .env_remove("DATABASE_SOCKET")
            .env_remove("DATABASE_TLS_CERT")
            .env_remove("DATABASE_TLS_KEY")
            .stderr(log())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot run {}: {e}. Build it first: cargo build --release -p hoie-database --features cluster", binary.display()));
        started.push(Server { child: Some(child), dir, as_postgres: false, cage, name: SHARDED });
    }
    let port = free_port();
    let mut router = None;
    for _ in 0..800 {
        // The router is started once every server is in the catalog.
        let listed = std::fs::read_dir(shared.join("cluster").join("nodes")).map_or(0, |nodes| nodes.count());
        if router.is_none() && listed >= servers {
            let child = Command::new(binary)
                .arg("route")
                .env("DATABASE_LISTEN", format!("127.0.0.1:{port}"))
                .env("DATABASE_CLUSTER", shared.join("cluster"))
                .stdout(Stdio::null())
                .stderr(log())
                .spawn()
                .unwrap_or_else(|e| panic!("cannot run {} route: {e}", binary.display()));
            router = Some(child);
        }
        if router.is_some() {
            if let Ok(admin) = Client::connect(Config::new("127.0.0.1", port, "", "bench-admin")).await {
                if admin.admin().create_sharded_database_if_not_exists("bench", "bench", shards).await.is_ok() {
                    let mut config = Config::new("127.0.0.1", port, "bench", "bench");
                    config.pool_size = CONNECTIONS;
                    let cluster = Cluster { router: router.take().unwrap(), node: first, shared };
                    return (started, cluster, Client::connect(config).await.unwrap());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if let Some(mut router) = router {
        let _ = router.kill();
    }
    panic!("the cluster did not come up: is {} built with the cluster feature?", binary.display());
}


/// What the `cockroaches` target is called.
const COCKROACHES: &str = "CockroachDB, three nodes";

/// What each node of `cockroaches` is started with: a member of a
/// cluster of the nodes at `join`, otherwise as `cockroach_args`.
fn cockroaches_args(store: &Path, sql: u16, http: u16, join: &[u16]) -> Vec<String> {
    let join: Vec<String> = join.iter().map(|port| format!("127.0.0.1:{port}")).collect();
    vec!["start".to_string(), "--insecure".to_string(), format!("--store={}", store.display()), format!("--listen-addr=127.0.0.1:{sql}"), format!("--http-addr=127.0.0.1:{http}"), format!("--join={}", join.join(","))]
}

/// Starts three nodes of CockroachDB as one cluster on this machine,
/// each a process with a store of its own, and connects to all three
/// in turn. It keeps three copies of every range, one on each node,
/// which is what it ships with: a commit is on two of the three
/// before it is answered. `None`, with the reason said, if it is not
/// installed or does not come up.
async fn start_cockroaches() -> Option<(Vec<Server>, Pg)> {
    let Some(binary) = family::find("BENCH_COCKROACH", "cockroach") else {
        eprintln!("CockroachDB: no `cockroach` on the PATH and no BENCH_COCKROACH: skipping it");
        return None;
    };
    let ports: Vec<u16> = (0..3).map(|_| free_port()).collect();
    let mut servers = Vec::new();
    for (n, port) in ports.iter().enumerate() {
        let dir = bench_dir(&format!("cockroaches-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let cage = limits::limits().cage("cockroaches");
        let child = limits::limits()
            .command(cage.as_ref(), &binary)
            .args(cockroaches_args(&dir, *port, free_port(), &ports))
            .env("COCKROACH_SKIP_ENABLING_DIAGNOSTIC_REPORTING", "true")
            .stdout(Stdio::null())
            .stderr(match std::env::var_os("BENCH_SERVER_LOG") {
                Some(path) => Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(path).expect("the server's log file")),
                None => Stdio::null(),
            })
            .spawn();
        match spawned_or_said(child, &binary) {
            Some(child) => servers.push(Server { child: Some(child), dir, as_postgres: false, cage, name: COCKROACHES }),
            None => return None,
        }
    }
    // The nodes wait to be told they are a new cluster.
    let mut told = false;
    for _ in 0..100 {
        let init = Command::new(&binary).args(["init", "--insecure", &format!("--host=127.0.0.1:{}", ports[0])]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        if init.is_ok_and(|status| status.success()) {
            told = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !told {
        eprintln!("CockroachDB: three nodes of {} did not become a cluster: skipping it", binary.display());
        return None;
    }
    let targets: Vec<String> = ports.iter().map(|port| format!("host=127.0.0.1 port={port} user=root dbname=defaultdb")).collect();
    for _ in 0..600 {
        let mut up = 0;
        for target in &targets {
            up += usize::from(tokio_postgres::connect(target, tokio_postgres::NoTls).await.is_ok());
        }
        if up == targets.len() {
            let mut clients = Vec::new();
            for n in 0..CONNECTIONS {
                let (client, connection) = tokio_postgres::connect(&targets[n % targets.len()], tokio_postgres::NoTls).await.ok()?;
                tokio::spawn(connection);
                clients.push(Arc::new(PgConn { client, prepared: Default::default() }));
            }
            return Some((servers, Pg { clients, dialect: Dialect::Cockroach, retried: AtomicU64::new(0) }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("CockroachDB: three nodes of {} did not come up: skipping it", binary.display());
    None
}

fn spawned_or_said(spawned: std::io::Result<Child>, binary: &Path) -> Option<Child> {
    match spawned {
        Ok(child) => Some(child),
        Err(e) => {
            eprintln!("CockroachDB: cannot run {}: {e}: skipping it", binary.display());
            None
        }
    }
}

/// What the `tidb` target is called: TiDB where `BENCH_TIDB` says, on
/// machines of its own, or one process of it on this machine.
const TIDB: &str = "TiDB";
const TIDB_HERE: &str = "TiDB, one process";

/// Reaches TiDB for the `tidb` target, by MySQL's protocol: the servers
/// at `BENCH_TIDB` (`host:port` of a TiDB server, or of a balancer in
/// front of several), as `BENCH_TIDB_USER` (`root` unless set) with
/// `BENCH_TIDB_PASSWORD` (none unless set), in a database `bench` made
/// anew. Without `BENCH_TIDB`, one `tidb-server` (`BENCH_TIDB_BINARY`, or
/// on the PATH) started on this machine with its store in memory and
/// on its disk (`unistore`): enough to show the benchmark speaks to it,
/// not a comparison, which wants TiDB's own servers and its stores
/// (TiKV) on the machines the others run on. `None`, with the reason
/// said, if neither can be had.
async fn start_tidb(connections: usize) -> Option<(Server, &'static str, mysql::My)> {
    let user = std::env::var("BENCH_TIDB_USER").unwrap_or_else(|_| "root".to_string());
    let password = std::env::var("BENCH_TIDB_PASSWORD").unwrap_or_default();
    let fresh = async |address: &str| -> Result<mysql::My, mysql::MyError> {
        let first = mysql::MyConn::connect(address, &user, &password, None).await?;
        first.batch_execute("DROP DATABASE IF EXISTS bench").await?;
        mysql::My::connect(address, &user, &password, "bench", connections).await
    };
    if let Ok(address) = std::env::var("BENCH_TIDB") {
        let dir = bench_dir("tidb-elsewhere");
        let _ = std::fs::create_dir_all(&dir);
        return match fresh(&address).await {
            Ok(my) => Some((Server { child: None, dir, as_postgres: false, cage: None, name: TIDB }, TIDB, my)),
            Err(e) => {
                eprintln!("TiDB: cannot reach {address}: {e}: skipping it");
                None
            }
        };
    }
    let Some(binary) = family::find("BENCH_TIDB_BINARY", "tidb-server") else {
        eprintln!("TiDB: no BENCH_TIDB, no `tidb-server` on the PATH and no BENCH_TIDB_BINARY: skipping it");
        return None;
    };
    let dir = bench_dir("tidb");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok()?;
    let port = free_port();
    let cage = limits::limits().cage("tidb");
    let child = limits::limits()
        .command(cage.as_ref(), &binary)
        .args(["-store", "unistore", "-path"])
        .arg(dir.join("store"))
        .args(["-P", &port.to_string(), "-status", &free_port().to_string(), "-host", "127.0.0.1", "-log-file"])
        .arg(dir.join("tidb.log"))
        // What it writes beside its log, its slow queries among them,
        // goes there too.
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(e) => {
            eprintln!("TiDB: cannot run {}: {e}: skipping it", binary.display());
            return None;
        }
    };
    let server = Server { child: Some(child), dir, as_postgres: false, cage, name: TIDB_HERE };
    let address = format!("127.0.0.1:{port}");
    for _ in 0..600 {
        if let Ok(my) = fresh(&address).await {
            return Some((server, TIDB_HERE, my));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("TiDB: {} did not come up: skipping it", binary.display());
    None
}

/// What `--only` may name here.
const TARGETS: [&str; 7] = ["ours", "cluster", "sharded", "postgres", "cockroach", "cockroaches", "tidb"];

/// What is asked of the program: which workload, on which targets, with
/// which servers.
#[derive(Debug, PartialEq)]
struct Asked {
    big: bool,
    tpcc: bool,
    ycsb: bool,
    order: bool,
    only: Option<Vec<String>>,
    binary: PathBuf,
    cluster_binary: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Asked, String> {
    let mut asked = Asked { big: false, tpcc: false, ycsb: false, order: false, only: None, binary: PathBuf::from("target/release/database"), cluster_binary: None };
    let mut i = 0;
    while i < args.len() {
        let value = || args.get(i + 1).filter(|v| !v.is_empty()).cloned().ok_or_else(|| format!("{} expects a value", args[i]));
        match args[i].as_str() {
            "--big" => asked.big = true,
            "--tpcc" => asked.tpcc = true,
            "--ycsb" => asked.ycsb = true,
            "--order" => asked.order = true,
            "--only" => {
                let list: Vec<String> = value()?.split(',').map(|name| name.trim().to_string()).collect();
                if let Some(unknown) = list.iter().find(|name| *name != "all" && !TARGETS.contains(&name.as_str())) {
                    return Err(format!("--only {unknown}: not a target. The targets are {}, or all; several are separated by commas", TARGETS.join(", ")));
                }
                asked.only = Some(list);
                i += 1;
            }
            "--binary" => {
                asked.binary = PathBuf::from(value()?);
                i += 1;
            }
            "--cluster-binary" => {
                asked.cluster_binary = Some(PathBuf::from(value()?));
                i += 1;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    match (asked.tpcc, asked.ycsb, asked.order, asked.big) {
        (true, false, false, false) | (false, true, false, false) | (false, false, true, false) | (false, false, false, true) => Ok(asked),
        _ => Err("one of --tpcc, --ycsb, --order and --big".to_string()),
    }
}

fn main() {
    // Before any thread is started: the limits may move this process to
    // other CPUs than the servers', and its threads go where it is.
    if let Err(why) = limits::Limits::init() {
        eprintln!("{why}");
        std::process::exit(2);
    }
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let asked = match parse(&raw) {
        Ok(asked) => asked,
        Err(why) => {
            eprintln!("{why}");
            std::process::exit(2);
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("the runtime");
    if asked.order {
        return runtime.block_on(async { tokio::task::spawn_blocking(order::order_bench).await.unwrap() });
    }
    if asked.big {
        #[cfg(feature = "cluster")]
        return runtime.block_on(big::big());
        #[cfg(not(feature = "cluster"))]
        {
            eprintln!("--big: this benchmark was built without its `cluster` feature");
            std::process::exit(2);
        }
    }
    // With no --only: this server and Postgres.
    let only = asked.only.clone();
    let wanted = move |name: &str| match &only {
        Some(list) => list.iter().any(|o| o == name || o == "all"),
        None => matches!(name, "ours" | "postgres"),
    };
    let cluster_binary = asked.cluster_binary.clone().unwrap_or_else(|| asked.binary.clone());
    runtime.block_on(standard::standard(asked.tpcc, wanted, asked.binary.clone(), cluster_binary));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_workload_is_run_at_a_time_on_the_targets_named() {
        let s = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let parsed = parse(&s(&["--tpcc", "--only", "cluster,postgres"])).unwrap();
        assert!(parsed.tpcc && !parsed.ycsb);
        assert_eq!(parsed.only, Some(vec!["cluster".to_string(), "postgres".to_string()]));
        assert!(parse(&s(&["--ycsb"])).unwrap().ycsb);
        assert!(parse(&s(&["--order"])).unwrap().order);
        assert!(parse(&s(&["--big"])).unwrap().big);
        assert!(parse(&s(&["--big", "--ycsb"])).is_err());
        assert!(parse(&s(&["--tpcc", "--ycsb"])).is_err());
        assert!(parse(&s(&[])).is_err());
        assert!(parse(&s(&["--tpcc", "--only", "embedded"])).is_err());
        assert_eq!(parse(&s(&["--ycsb", "--cluster-binary", "x"])).unwrap().cluster_binary, Some(PathBuf::from("x")));
        assert_eq!(parse(&s(&["--ycsb", "--only", "tidb"])).unwrap().only, Some(vec!["tidb".to_string()]));
    }
}
