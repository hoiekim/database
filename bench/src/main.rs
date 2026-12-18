//! The same workloads against this database and against Postgres, and
//! some of them against the SQLite family.
//!
//! ```text
//! cargo build --release
//! cargo run --release -p database-bench            # this and Postgres, side by side
//! cargo run --release -p database-bench -- --only ours
//! cargo run --release -p database-bench --features sqlite -- --only ours,sqlite,rqlite,libsql
//! ```
//!
//! Each server runs as its own process on its own empty directory under
//! `BENCH_DIR` (default: the system's temporary directory), with commits
//! synced to disk. Postgres is started as a small deployment would run
//! it (`shared_buffers=64MB`), as the user `postgres` when the benchmark
//! runs as root. The workloads are hot paths common to web applications:
//! a session lookup, a durable insert, a rate-limit upsert, a mailbox
//! page, a flag update, a small transaction, a filtered count, a search.
//!
//! `--only` takes the targets to run, by name and separated by commas:
//! `ours`, `embedded` (this database held in the benchmark's own process,
//! as an application can hold it: every workload, through the same
//! client), `postgres`, `cockroach` (a single node of CockroachDB, asked
//! what Postgres is asked, less what it has no way to run: see
//! `start_cockroach`), `sqlite` (embedded, see `sqlite.rs`), `rqlite`
//! and `libsql` (servers, see `family.rs`), or `all`. The SQLite family
//! runs the session lookup, the durable insert and the transfers.
//! `limits.rs` runs each server on a few CPUs and under a memory limit.
//!
//! What is printed: operations per second and latency for each workload,
//! then what each server cost: memory, CPU time, and disk.
//!
//! Both clients prepare each statement once per connection and send its
//! values after that. `BENCH_SOCKET=1` has both servers listen on a Unix
//! domain socket and both clients connect through it, as an application
//! on the server's own host could. `BENCH_TLS=1` has this server serve
//! TLS and its client connect under it (both built with their `tls`
//! feature: `--features hoie-database/tls,database-bench/tls`), with the certificate of
//! `BENCH_TLS_CERT` and `BENCH_TLS_KEY` (default: the tests' own, in
//! `protocol/fixtures/tls`, found from the repository's root). Postgres
//! is not given TLS: the setting is for comparing this server with
//! itself. `--connections` measures what a connection costs instead of
//! running the workloads (`connections.rs`). `--tpcc` and `--ycsb` run
//! those two standard workloads instead (`standard.rs`, `tpcc.rs`,
//! `ycsb.rs`), on `ours`, `cluster`, `postgres` and `cockroach`, and on
//! two targets of several servers, each a process on this machine:
//! `sharded` (this server, built with its `cluster` feature and the
//! benchmark with its own: `BENCH_SERVERS` servers, 3 unless set, hold
//! one database of `BENCH_SHARDS` shards, 4 unless set) and
//! `cockroaches` (three nodes of CockroachDB as one cluster).
//! `--accounts` measures what one user's account list costs over the
//! rows and from a summary index (`accounts.rs`).

mod accounts;
mod connections;
mod documents;
mod family;
mod http;
mod limits;
mod order;
#[cfg(feature = "sqlite")]
mod sqlite;
mod standard;
mod tpcc;
mod ycsb;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use database_client::*;
use tokio_postgres::types::ToSql;

/// The server's allocator, for the database held in this process
/// (`Embedded`), as the server binary has it.
#[global_allocator]
static ALLOCATOR: database_server::memory::Allocator = database_server::memory::Allocator;

use limits::limits;

const USERS: i64 = 20;
const MAILS_PER_USER: i64 = 5_000;
const SESSIONS: i64 = 20_000;
/// Connections each server is given: as many as the busiest workload uses.
const CONNECTIONS: usize = 16;

// ------------------------------------------------------------ processes

fn pids_of(root: u32) -> Vec<u32> {
    // The server process and every descendant: Postgres forks a process
    // per connection and several helpers.
    let mut all = vec![root];
    let mut at = 0;
    while at < all.len() {
        let parent = all[at];
        at += 1;
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{parent}/task")) {
            for task in tasks.flatten() {
                if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
                    all.extend(children.split_whitespace().filter_map(|c| c.parse::<u32>().ok()));
                }
            }
        }
    }
    all
}

/// Memory the processes hold, counting shared pages once (PSS), in bytes.
fn memory(root: u32) -> u64 {
    pids_of(root)
        .iter()
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok())
        .filter_map(|text| text.lines().find(|l| l.starts_with("Pss:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()))
        .sum::<u64>()
        * 1024
}

/// CPU seconds the server and every process it has ever reaped used.
fn cpu_seconds(root: u32) -> f64 {
    let ticks: u64 = pids_of(root)
        .iter()
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok())
        .map(|stat| {
            // Fields after the command name, which may hold spaces.
            let rest: Vec<&str> = stat.rsplit_once(')').map_or("", |(_, r)| r).split_whitespace().collect();
            let field = |n: usize| rest.get(n - 3).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            // utime, stime, and the same of children waited for.
            field(14) + field(15) + field(16) + field(17)
        })
        .sum();
    ticks as f64 / 100.0
}

/// The bytes of the files under `dir`, as (data, log): the write-ahead
/// log is counted apart, because Postgres keeps its used segments to
/// write over again (up to a gigabyte, as it is configured here) while
/// this server keeps one file of its log at a checkpoint and deletes the
/// rest.
fn disk_bytes(dir: &Path) -> (u64, u64) {
    let (mut data, mut log) = (0, 0);
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if meta.is_dir() {
                // What CockroachDB says of itself, kept in its store's
                // directory (the one with Pebble's `CURRENT`): not data,
                // and not a log a commit waits for.
                if name == "logs" && dir.join("CURRENT").exists() {
                    continue;
                }
                let (d, l) = disk_bytes(&entry.path());
                if name == "pg_wal" {
                    log += d + l;
                } else {
                    data += d;
                    log += l;
                }
            } else if name.contains(".wal-") || name.ends_with("-wal") || name == "raft.db" || is_pebble_log(&name) || (name.starts_with("wal-") && dir.components().any(|part| part.as_os_str() == "followed")) {
                // This server's log, SQLite's, rqlite's Raft log, the
                // log of CockroachDB's store, and the copy a server of
                // a cluster keeps of another's log.
                log += meta.len();
            } else {
                data += meta.len();
            }
        }
    }
    (data, log)
}

/// Whether a file is a write-ahead log of Pebble, the store under
/// CockroachDB: a number and `.log`, as `000004.log`. Its Raft log is
/// written through it, and it has no other.
fn is_pebble_log(name: &str) -> bool {
    name.strip_suffix(".log").is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

struct Server {
    /// `None` for embedded SQLite, which runs in this process.
    child: Option<Child>,
    dir: PathBuf,
    as_postgres: bool,
    /// The memory cgroup the server runs in, if it runs under a limit.
    /// Removed after the server has stopped.
    cage: Option<limits::Cage>,
    name: &'static str,
}

impl Server {
    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            // Asked to stop first, so that a server run under a profiler
            // can write what it gathered; killed if it does not.
            let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
            for _ in 0..600 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        // Said here too, because a run whose server was killed ends in
        // a panic about a lost connection and never reaches its report.
        if let Some(kills) = self.cage.as_ref().map(limits::Cage::kills).filter(|k| *k > 0) {
            eprintln!("{}: killed {kills} time(s) for going over its memory limit", self.name);
        }
        if self.as_postgres {
            let _ = Command::new("runuser").args(["-u", "postgres", "--", "rm", "-rf"]).arg(&self.dir).status();
        } else if !keep() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// A port for a server that is told its port before it starts. Not one
/// the system gives when asked for any (`bind` to port 0): those it also
/// gives to every connection the benchmark makes, so one asked for and
/// given up could be taken again before the server bound it. These are
/// below the range the system gives from (32768 up on Linux, 49152 up
/// on macOS), each is given once, and a run begins where its process's
/// number puts it. The same as `free_port` of `server/tests/common`.
fn free_port() -> u16 {
    const FIRST: u32 = 20_000;
    const PORTS: u32 = 10_000;
    static GIVEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    for _ in 0..PORTS {
        let port = (FIRST + (std::process::id().wrapping_mul(7919).wrapping_add(GIVEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed))) % PORTS) as u16;
        // Something else on this machine may hold it.
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no port between {FIRST} and {} is free", FIRST + PORTS);
}

/// `BENCH_KEEP=1` leaves this server's data where it is when the run
/// ends and starts the next run from it, loaded as it is: to try a
/// change on the reading workloads without loading the mails each time.
fn keep() -> bool {
    std::env::var_os("BENCH_KEEP").is_some()
}

/// `BENCH_SOCKET=1`: both servers are reached through a Unix domain
/// socket instead of TCP on the loopback address.
fn through_socket() -> bool {
    std::env::var_os("BENCH_SOCKET").is_some()
}

/// `BENCH_TLS=1`: the certificate and key this server serves TLS with,
/// and its client takes the server by.
fn tls_files() -> Option<(PathBuf, PathBuf)> {
    std::env::var_os("BENCH_TLS")?;
    let file = |name: &str, default: &str| std::env::var_os(name).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(default));
    Some((file("BENCH_TLS_CERT", "protocol/fixtures/tls/server.pem"), file("BENCH_TLS_KEY", "protocol/fixtures/tls/server.key")))
}

fn bench_dir(name: &str) -> PathBuf {
    let base = std::env::var("BENCH_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    if keep() && name == "ours" {
        return base.join("database-bench-ours-kept");
    }
    base.join(format!("database-bench-{name}-{}", std::process::id()))
}

async fn start_ours(binary: &Path, cache_mb: u32) -> (Server, Client) {
    start_ours_in(binary, cache_mb, "ours", false).await
}

/// `start_ours`, in the directory `bench_dir(name)` says. With `archive`
/// the data are in its `data` and the archive is its `archive`, and
/// nothing of it is kept for the next run.
async fn start_ours_in(binary: &Path, cache_mb: u32, name: &str, archive: bool) -> (Server, Client) {
    let dir = bench_dir(name);
    if !keep() || archive {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let (data, archived) = if archive { (dir.join("data"), Some(dir.join("archive"))) } else { (dir.clone(), None) };
    let socket = through_socket().then(|| dir.with_extension("sock"));
    let tls = tls_files();
    let secured = |mut config: Config| {
        config.socket = socket.clone();
        if config.socket.is_none() {
            config.tls = tls.as_ref().map(|(certificate, _)| Tls::certificate(certificate));
        }
        config
    };
    let port = free_port();
    let cage = limits().cage("ours");
    let child = limits()
        .command(cage.as_ref(), binary)
        .arg("serve")
        .env("DATABASE_DATA", &data)
        .envs(archived.iter().map(|archive| ("DATABASE_ARCHIVE", archive)))
        .env("DATABASE_LISTEN", format!("127.0.0.1:{port}"))
        .env("DATABASE_ADMIN_PASSWORD", "bench-admin")
        .env("DATABASE_CACHE_MB", cache_mb.to_string())
        .envs(socket.iter().map(|socket| ("DATABASE_SOCKET", socket)))
        .envs(tls.iter().flat_map(|(certificate, key)| [("DATABASE_TLS_CERT", certificate), ("DATABASE_TLS_KEY", key)]))
        // BENCH_SERVER_LOG=file keeps what the server says.
        .stderr(match std::env::var_os("BENCH_SERVER_LOG") {
            Some(path) => Stdio::from(std::fs::File::create(path).expect("the server's log file")),
            None => Stdio::null(),
        })
        .spawn()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}. Build it first: cargo build --release", binary.display()));
    let server = Server { child: Some(child), dir, as_postgres: false, cage, name: "database" };
    for _ in 0..200 {
        let admin = secured(Config::new("127.0.0.1", port, "", "bench-admin"));
        if let Ok(admin) = Client::connect(admin).await {
            admin.admin().create_database_if_not_exists("bench", "bench").await.unwrap();
            let mut config = secured(Config::new("127.0.0.1", port, "bench", "bench"));
            config.pool_size = CONNECTIONS;
            return (server, Client::connect(config).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the database server did not come up");
}

/// What the `cluster` target is called: this server as one of a cluster
/// (of one), reached through the cluster's router.
const CLUSTER: &str = "database, through a cluster's router";
/// The database `FIRST_REQUEST` connects to: small, and no other
/// workload's, so that letting it go disturbs none of them.
const FIRST_DATABASE: &str = "first";

/// The router of the `cluster` target, and what its server shares with
/// it. Stopped and removed when dropped.
struct Cluster {
    router: Child,
    /// The server's own port, for what is said to it and not through the
    /// router.
    node: u16,
    shared: PathBuf,
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = self.router.kill();
        let _ = self.router.wait();
        let _ = std::fs::remove_dir_all(&self.shared);
    }
}

/// Whether `binary` is a server built with the `cluster` feature: one
/// that is not says so of any command of a cluster's.
fn has_cluster(binary: &Path) -> bool {
    let said = Command::new(binary).arg("where").env_remove("DATABASE_CLUSTER").stdout(Stdio::null()).output();
    said.is_ok_and(|out| !String::from_utf8_lossy(&out.stderr).contains("--features cluster"))
}

/// Starts this server as the one server of a cluster, with a router in
/// front of it, and returns a client that connects through the router:
/// every request of every workload then takes the way a cluster's do.
/// `binary` is a server built with the `cluster` feature. The archive and
/// the catalog are directories beside the server's own.
async fn start_cluster(binary: &Path, cache_mb: u32) -> (Server, Cluster, Client) {
    let dir = bench_dir("cluster");
    let shared = bench_dir("cluster-shared");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&shared);
    let (node, port) = (free_port(), free_port());
    let log = || match std::env::var_os("BENCH_SERVER_LOG") {
        Some(path) => Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(path).expect("the server's log file")),
        None => Stdio::null(),
    };
    let cage = limits().cage("cluster");
    let child = limits()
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
    let server = Server { child: Some(child), dir, as_postgres: false, cage, name: CLUSTER };
    // The router is started once the server has made the catalog.
    let mut router = None;
    for _ in 0..400 {
        if router.is_none() && shared.join("cluster").join("nodes").is_dir() {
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
                if admin.admin().create_database_if_not_exists("bench", "bench").await.is_ok() {
                    let mut config = Config::new("127.0.0.1", port, "bench", "bench");
                    config.pool_size = CONNECTIONS;
                    let cluster = Cluster { router: router.take().unwrap(), node, shared };
                    return (server, cluster, Client::connect(config).await.unwrap());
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

/// What the `sharded` target is called: a database split into shards
/// over several servers of a cluster, reached through the cluster's
/// router.
#[cfg(feature = "cluster")]
const SHARDED: &str = "database, sharded";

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
        let cage = limits().cage("sharded");
        let child = limits()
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

/// Measures `FIRST_REQUEST`: connections made one after another to a
/// small database of the server `client` is of, each timed from before
/// it connects until it has read a row. `before` is run ahead of each
/// and is not timed.
async fn first_requests(client: &Client, before: &mut dyn FnMut()) -> Timing {
    let of = |database: &str, password: &str| {
        let mut config = client.config().clone();
        (config.database, config.password, config.pool_size) = (database.to_string(), password.to_string(), 1);
        config
    };
    let admin = Client::connect(of("", "bench-admin")).await.expect("the server's administrator");
    admin.admin().create_database_if_not_exists(FIRST_DATABASE, "bench").await.expect("a database to connect to");
    drop(admin);
    let db = Client::connect(of(FIRST_DATABASE, "bench")).await.expect("the database to connect to");
    // As it may be already, where data is kept from an earlier run.
    db.create_table_if_not_exists(TableDef::new("rows").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await.expect("its table");
    db.insert(Insert::into("rows").set("id", 1).on_conflict_do_nothing()).await.expect("its row");
    drop(db);
    eprintln!("{FIRST_REQUEST}");
    let mut took = Vec::with_capacity(FIRST_REQUESTS);
    for _ in 0..FIRST_REQUESTS {
        before();
        let from = Instant::now();
        let db = Client::connect(of(FIRST_DATABASE, "bench")).await.expect("a connection");
        assert!(db.get("rows", [1]).await.expect("the row").is_some());
        took.push(from.elapsed());
    }
    Timing::of(took.len() as u64, took.iter().sum::<Duration>().as_secs_f64(), took)
}

struct Pg {
    clients: Vec<Arc<PgConn>>,
    dialect: Dialect,
    /// Transfers run again because the server asked for it: see
    /// `run_workload`.
    retried: AtomicU64,
}

/// Which server speaks Postgres's protocol to a `Pg`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Dialect {
    Postgres,
    Cockroach,
}

/// One connection to Postgres. Each statement is prepared the first time
/// the connection runs it and reused after, as a driver with a statement
/// cache does: Postgres then parses and plans it once.
struct PgConn {
    client: tokio_postgres::Client,
    prepared: std::sync::Mutex<std::collections::HashMap<String, tokio_postgres::Statement>>,
}

impl PgConn {
    async fn prepared(&self, sql: &str) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        if let Some(statement) = self.prepared.lock().unwrap().get(sql) {
            return Ok(statement.clone());
        }
        let statement = self.client.prepare(sql).await?;
        self.prepared.lock().unwrap().insert(sql.to_string(), statement.clone());
        Ok(statement)
    }

    async fn query(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
        self.client.query(&self.prepared(sql).await?, params).await
    }

    async fn query_one(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<tokio_postgres::Row, tokio_postgres::Error> {
        self.client.query_one(&self.prepared(sql).await?, params).await
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, tokio_postgres::Error> {
        self.client.execute(&self.prepared(sql).await?, params).await
    }

    async fn batch_execute(&self, sql: &str) -> Result<(), tokio_postgres::Error> {
        self.client.batch_execute(sql).await
    }
}

async fn start_postgres() -> Option<(Server, Pg)> {
    start_postgres_in("postgres", false).await
}

/// `start_postgres`, in the directory `bench_dir(name)` says, with its
/// log archived to `archive` there if `archive` (see `documents`).
async fn start_postgres_in(name: &str, archive: bool) -> Option<(Server, Pg)> {
    let bin = ["/usr/lib/postgresql/16/bin", "/usr/lib/postgresql/17/bin", "/opt/homebrew/opt/postgresql@16/bin", "/usr/local/opt/postgresql@16/bin", "/usr/local/bin", "/usr/bin"].iter().map(Path::new).find(|d| d.join("initdb").exists())?;
    let root = std::fs::read_to_string("/proc/self/status").map(|s| s.lines().any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(1) == Some("0"))).unwrap_or(false);
    let dir = bench_dir(name);
    // `limited` is the memory cgroup to run in, for the server itself:
    // what prepares its directory runs under no limit.
    let run = |program: &Path, args: &[&str], limited: Option<Option<&limits::Cage>>| -> Command {
        // Postgres refuses to run as root.
        let first = if root { Path::new("runuser") } else { program };
        let mut c = match limited {
            Some(cage) => limits().command(cage, first),
            None => Command::new(first),
        };
        if root {
            c.args(["-u", "postgres", "--"]).arg(program);
        }
        c.args(args);
        c
    };
    let _ = run(Path::new("rm"), &["-rf", dir.to_str()?], None).status();
    std::fs::create_dir_all(&dir).ok()?;
    if root {
        Command::new("chown").arg("postgres").arg(&dir).status().ok()?;
    }
    let data = dir.join("data");
    let archived = dir.join("archive");
    if archive {
        run(Path::new("mkdir"), &[archived.to_str()?], None).status().ok()?;
    }
    let init = run(&bin.join("initdb"), &["-D", data.to_str()?, "--auth=trust", "--no-sync", "-E", "UTF8", if cfg!(target_os = "macos") { "--locale=C" } else { "--locale=C.UTF-8" }], None).stdout(Stdio::null()).stderr(Stdio::null()).status().ok()?;
    if !init.success() {
        return None;
    }
    let port = free_port();
    let cage = limits().cage("postgres");
    let child = run(
        &bin.join("postgres"),
        &["-D", data.to_str()?, "-p", &port.to_string(), "-c", "listen_addresses=127.0.0.1", "-c", "shared_buffers=64MB", "-c", "unix_socket_directories=", "-c", "max_connections=100"],
        Some(cage.as_ref()),
    )
    // Its socket, when it is to be reached through one, goes in its own
    // directory, which the user it runs as owns. (Of a setting given
    // twice, the last holds.)
    .args(through_socket().then(|| ["-c".to_string(), format!("unix_socket_directories={}", dir.display())]).into_iter().flatten())
    // On macOS Postgres's default sync leaves the write in the drive's
    // cache, while this server's (F_FULLFSYNC) does not: ask it for the same.
    .args(cfg!(target_os = "macos").then(|| ["-c".to_string(), "wal_sync_method=fsync_writethrough".to_string()]).into_iter().flatten())
    .args(archive.then(|| ["-c".to_string(), "archive_mode=on".to_string(), "-c".to_string(), format!("archive_command={}", documents::pg_archive_command(&archived))]).into_iter().flatten())
    .stderr(Stdio::null())
    .spawn()
    .ok()?;
    let server = Server { child: Some(child), dir, as_postgres: root, cage, name: "Postgres 16" };
    let user = if root { "postgres".to_string() } else { std::env::var("USER").unwrap_or_else(|_| "postgres".to_string()) };
    let host = if through_socket() { server.dir.to_str()?.to_string() } else { "127.0.0.1".to_string() };
    let target = format!("host={host} port={port} user={user} dbname=postgres");
    for _ in 0..200 {
        if tokio_postgres::connect(&target, tokio_postgres::NoTls).await.is_ok() {
            let mut clients = Vec::new();
            // As many connections as the busiest workload uses.
            for _ in 0..CONNECTIONS {
                let (client, connection) = tokio_postgres::connect(&target, tokio_postgres::NoTls).await.ok()?;
                tokio::spawn(connection);
                clients.push(Arc::new(PgConn { client, prepared: Default::default() }));
            }
            return Some((server, Pg { clients, dialect: Dialect::Postgres, retried: AtomicU64::new(0) }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// What the `cockroach` target is called.
const COCKROACH: &str = "CockroachDB, a single node";

/// What `cockroach` is started with: one node that is its own cluster,
/// without TLS or passwords, as the other servers here are run. Nothing
/// else is set: its cache, its memory for queries and its synced Raft
/// log are the ones it ships with.
fn cockroach_args(store: &Path, sql: u16, http: u16) -> Vec<String> {
    vec!["start-single-node".to_string(), "--insecure".to_string(), format!("--store={}", store.display()), format!("--listen-addr=127.0.0.1:{sql}"), format!("--http-addr=127.0.0.1:{http}")]
}

/// Starts a single node of CockroachDB (`cockroach start-single-node
/// --insecure`) on an empty store under `BENCH_DIR`, and connects to it
/// as to Postgres, whose protocol it speaks. The program is the one
/// `BENCH_COCKROACH` names, or `cockroach` on the `PATH`. `None`, with
/// the reason said, if it is not installed or does not come up.
///
/// It is asked what Postgres is asked, in the same words, but for what
/// it has no way to run: see `create_pg_schema` and `left_out_of`. One
/// node replicates to no one: what is measured is its SQL layer, its
/// store and a Raft log of one member, not what agreement between
/// several nodes costs.
async fn start_cockroach() -> Option<(Server, Pg)> {
    let Some(binary) = family::find("BENCH_COCKROACH", "cockroach") else {
        eprintln!("CockroachDB: no `cockroach` on the PATH and no BENCH_COCKROACH: skipping it");
        return None;
    };
    if through_socket() {
        eprintln!("CockroachDB: reached over TCP on the loopback address, though BENCH_SOCKET is set");
    }
    let dir = bench_dir("cockroach");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok()?;
    let port = free_port();
    let cage = limits().cage("cockroach");
    let spawned = limits()
        .command(cage.as_ref(), &binary)
        .args(cockroach_args(&dir, port, free_port()))
        // A benchmark's node reports nothing about itself to its makers.
        .env("COCKROACH_SKIP_ENABLING_DIAGNOSTIC_REPORTING", "true")
        .stdout(Stdio::null())
        // BENCH_SERVER_LOG=file keeps what the server says, after what
        // a target before this one said.
        .stderr(match std::env::var_os("BENCH_SERVER_LOG") {
            Some(path) => Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(path).expect("the server's log file")),
            None => Stdio::null(),
        })
        .spawn();
    let child = match spawned {
        Ok(child) => child,
        Err(e) => {
            eprintln!("CockroachDB: cannot run {}: {e}: skipping it", binary.display());
            return None;
        }
    };
    let server = Server { child: Some(child), dir, as_postgres: false, cage, name: COCKROACH };
    let target = format!("host=127.0.0.1 port={port} user=root dbname=defaultdb");
    // A new store takes a few seconds to become a cluster.
    for _ in 0..600 {
        if tokio_postgres::connect(&target, tokio_postgres::NoTls).await.is_ok() {
            let mut clients = Vec::new();
            for _ in 0..CONNECTIONS {
                let (client, connection) = tokio_postgres::connect(&target, tokio_postgres::NoTls).await.ok()?;
                tokio::spawn(connection);
                clients.push(Arc::new(PgConn { client, prepared: Default::default() }));
            }
            return Some((server, Pg { clients, dialect: Dialect::Cockroach, retried: AtomicU64::new(0) }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("CockroachDB: {} did not come up: skipping it", binary.display());
    None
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
        let cage = limits().cage("cockroaches");
        let child = limits()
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

// ------------------------------------------------------------- measuring

struct Timing {
    ops: u64,
    seconds: f64,
    p50: Duration,
    p95: Duration,
    p99: Duration,
    /// The longest operation.
    max: Duration,
    /// CPU seconds the target used while the workload ran: its server's
    /// processes, or for a target inside the benchmark the benchmark's
    /// own, which then counts the client's work with the database's.
    cpu: Option<f64>,
    /// For a workload that writes rows in bulk: the rows its operations
    /// sent, and the bytes of their values.
    moved: Option<(u64, u64)>,
}

impl Timing {
    /// `ops` operations over `seconds`, with the time each that was
    /// timed took, in any order.
    fn of(ops: u64, seconds: f64, mut latencies: Vec<Duration>) -> Timing {
        latencies.sort();
        let at = |part: usize| latencies.get(latencies.len() * part / 100).or(latencies.last()).copied().unwrap_or_default();
        Timing { ops, seconds, p50: at(50), p95: at(95), p99: at(99), max: latencies.last().copied().unwrap_or_default(), cpu: None, moved: None }
    }
}

/// CPU seconds this process has used, in its own threads alone. Nothing
/// where the system has no `/proc` to read them from: what is not
/// counted is then left out, and not reported as none used.
fn own_cpu() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest: Vec<&str> = stat.rsplit_once(')').map_or("", |(_, r)| r).split_whitespace().collect();
    let field = |n: usize| rest.get(n - 3).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    Some((field(14) + field(15)) as f64 / 100.0)
}

/// `cpu_seconds` of a server, or nothing where it cannot be read: see
/// `own_cpu`.
fn server_cpu(root: u32) -> Option<f64> {
    std::fs::metadata(format!("/proc/{root}/stat")).is_ok().then(|| cpu_seconds(root))
}

/// The CPU used between two readings, if both were had.
fn cpu_between(before: Option<f64>, now: Option<f64>) -> Option<f64> {
    before.zip(now).map(|(before, now)| now - before)
}

/// What `/proc/self/status` says of this process's memory, in bytes:
/// what it holds now (`VmRSS`), or the most it has held (`VmHWM`).
fn own_memory(what: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with(what))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? * 1024)
}

/// Waits until a server has gone quiet: until it uses at most a
/// fiftieth of a CPU over half a second (one 10 ms tick, as `/proc`
/// counts CPU time), or for a minute at most. Before a workload on one CPU
/// (`limits::OneCpu`): what the server still does from before would
/// take that CPU from it, and be counted with it. After the mails are
/// loaded this server checkpoints and merges its search index, and the
/// session lookup on one connection, which comes next, was counted 22 to
/// 65 µs of CPU a lookup on the continuous build, against 6.5 µs alone.
async fn quiet(root: u32) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let before = server_cpu(root);
        tokio::time::sleep(Duration::from_millis(500)).await;
        if cpu_between(before, server_cpu(root)).is_none_or(|used| used < 0.015) {
            return;
        }
    }
    eprintln!("the server was still busy after a minute: the workload runs beside it");
}

/// Runs a workload and notes the CPU that `cpu` counts across it, where
/// it can be counted.
async fn with_cpu<F: std::future::Future<Output = Timing>>(cpu: impl Fn() -> Option<f64>, workload: F) -> Timing {
    let before = cpu();
    let mut timing = workload.await;
    timing.cpu = cpu_between(before, cpu());
    timing
}

static EXACT_WORKLOADS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Not one of `WORKLOADS`, which are statements sent over connections
/// that stay: this is what a connection itself costs, to the first row it
/// reads. Against a server on its own the database is there. Through a
/// cluster's router it was let go just before, and its server kept its
/// file: the connection is what wakes it. Measured of this server alone,
/// in both of those ways, and compared between them.
const FIRST_REQUEST: &str = "connect and read a row; in a cluster, of a database asleep in the file its server kept";
/// How many connections `FIRST_REQUEST` is measured over.
const FIRST_REQUESTS: usize = 30;

fn is_known_workload(name: &str) -> bool {
    name == BULK_LOAD || name == FIRST_REQUEST || name == documents::DOCUMENTS || WORKLOADS.iter().any(|(workload, _, _)| *workload == name)
}

fn selected_with(exact: &[String], env_filter: Option<&str>, name: &str) -> bool {
    if !exact.is_empty() {
        return exact.iter().any(|wanted| wanted == name);
    }
    match env_filter {
        Some(words) => words.split(',').any(|word| name.contains(word.trim())),
        None => true,
    }
}

/// Whether a workload is to run. `--workload <exact name>` (repeatable)
/// matches exact names; otherwise `BENCH_WORKLOADS="transfer,upsert"` runs
/// only those whose name holds one of the words, to study a few without
/// waiting for the rest. The mails are then loaded only if one of them
/// reads mails.
fn selected(name: &str) -> bool {
    let exact = EXACT_WORKLOADS.get().map(Vec::as_slice).unwrap_or(&[]);
    let env_filter = std::env::var("BENCH_WORKLOADS").ok();
    selected_with(exact, env_filter.as_deref(), name)
}

const BULK_LOAD: &str = "bulk load: 100,000 mails of 4 kB, 250 per statement (4 connections)";
/// The workloads that read the mails.
const ON_MAILS: [usize; 4] = [6, 7, 9, 10];

/// Runs `op(worker, n)` from `workers` tasks for `total` operations.
async fn measure<F, Fut>(workers: usize, total: u64, op: F) -> Timing
where
    F: Fn(usize, u64) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let op = Arc::new(op);
    let next = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let mut tasks = Vec::new();
    for worker in 0..workers {
        let (op, next) = (op.clone(), next.clone());
        tasks.push(tokio::spawn(async move {
            let mut latencies = Vec::new();
            loop {
                let n = next.fetch_add(1, Ordering::Relaxed);
                if n >= total {
                    return latencies;
                }
                let at = Instant::now();
                op(worker, n).await;
                latencies.push(at.elapsed());
            }
        }));
    }
    let mut latencies = Vec::new();
    for task in tasks {
        latencies.extend(task.await.unwrap());
    }
    Timing::of(total, started.elapsed().as_secs_f64(), latencies)
}

fn scramble(n: u64) -> u64 {
    n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 17
}

/// A well-mixed number for each `n`: what a workload picks its rows by.
/// (`scramble` steps evenly, so numbers cut from it repeat in a pattern:
/// good enough to make data of, not to choose rows at random.)
fn mix(n: u64) -> u64 {
    let mut z = n.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn token(n: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    for i in 0..4u64 {
        out.extend_from_slice(&scramble(n as u64 * 4 + i + 1).to_le_bytes());
    }
    out
}

fn user_id(n: i64) -> Uuid {
    Uuid((0x1000_0000_0000_0000_0000_0000_0000_0000u128 + n as u128).to_be_bytes())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// What a workload's operation is about, from its well-mixed number `r`:
// here once, so that every target is asked for the same rows.

/// The session a lookup asks for.
fn session_of(r: u64) -> i64 {
    (r % SESSIONS as u64) as i64
}

/// The event a durable insert writes: its actor, its action, its detail.
fn event(r: u64) -> (String, &'static str, String) {
    (format!("usr_{}", r % 1000), "login.ok", format!(r#"{{"device":"d{}","ip":"10.0.0.{}"}}"#, r % 50, r % 250))
}

/// The accounts a transfer moves money between: two picked at random
/// (workload 8), or, to see transactions that are in each other's way,
/// always into the same one (workload 11). `None` when it picked the
/// same account twice, and so has nothing to do.
fn transfer_between(index: usize, r: u64) -> Option<(i64, i64)> {
    let (from, to) = if index == 8 { ((r % 1000) as i64, ((r >> 10) % 1000) as i64) } else { ((1 + r % 999) as i64, 0) };
    (from != to).then_some((from, to))
}

fn mail_id(user: i64, n: i64) -> Uuid {
    Uuid((0x2000_0000_0000_0000_0000_0000_0000_0000u128 + ((user as u128) << 64) + scramble(n as u64) as u128).to_be_bytes())
}

const BASE_DATE: i64 = 1_700_000_000_000_000;
const WORDS: &[&str] = &["invoice", "meeting", "report", "holiday", "payment", "update", "question", "delivery", "schedule", "account", "welcome", "reminder"];

fn subject(n: i64) -> String {
    format!("{} about the {} number {n}", WORDS[n as usize % 12], WORDS[(n as usize / 12) % 12])
}

/// About 4 kB of text: mostly words from a vocabulary of 5,000, so that a
/// search for two of them finds a handful of a user's mails, not all.
fn body(n: i64) -> String {
    let mut out = String::with_capacity(4200);
    let mut k = n as u64;
    while out.len() < 4000 {
        k = scramble(k + 1);
        if k % 16 == 0 {
            out.push_str(WORDS[((k >> 8) % 12) as usize]);
        } else {
            out.push_str(&format!("term{}", (k >> 8) % 5000));
        }
        out.push(' ');
    }
    out
}

// --------------------------------------------------------------- schemas

async fn setup_ours(db: &Client) -> DbResult<()> {
    db.create_table(
        TableDef::new("users").column(ColumnDef::new("user_id", Type::Uuid)).column(ColumnDef::new("username", Type::Text)).column(ColumnDef::new("disabled", Type::Bool).default(false)).primary_key(["user_id"]).unique("users_username", ["username"]),
    )
    .await?;
    db.create_table(
        TableDef::new("sessions")
            .column(ColumnDef::new("id", Type::Text))
            .column(ColumnDef::new("user_id", Type::Uuid))
            .column(ColumnDef::new("token_hash", Type::Bytes))
            .column(ColumnDef::new("expires_at", Type::Timestamp))
            .primary_key(["id"])
            .unique("sessions_token", ["token_hash"])
            .foreign_key(["user_id"], "users", OnDelete::Cascade),
    )
    .await?;
    db.create_table(
        TableDef::new("events")
            .column(ColumnDef::new("id", Type::Int).auto_increment())
            .column(ColumnDef::new("at", Type::Timestamp).default_now())
            .column(ColumnDef::new("actor", Type::Text))
            .column(ColumnDef::new("action", Type::Text))
            .column(ColumnDef::new("detail", Type::Json))
            .primary_key(["id"]),
    )
    .await?;
    for (name, volatile) in [("throttle", false), ("throttle_volatile", true)] {
        let def = TableDef::new(name).column(ColumnDef::new("key", Type::Text)).column(ColumnDef::new("window_start", Type::Timestamp)).column(ColumnDef::new("hits", Type::Int)).primary_key(["key"]);
        db.create_table(if volatile { def.volatile() } else { def }).await?;
    }
    db.create_table(
        TableDef::new("mails")
            .column(ColumnDef::new("mail_id", Type::Uuid))
            .column(ColumnDef::new("user_id", Type::Uuid))
            .column(ColumnDef::new("subject", Type::Text))
            .column(ColumnDef::new("date", Type::Timestamp))
            .column(ColumnDef::new("from_text", Type::Text))
            .column(ColumnDef::new("read", Type::Bool).default(false))
            .column(ColumnDef::new("saved", Type::Bool).default(false))
            // The mailbox page shows the first 200 characters of each
            // body: they stay in the row, and the page reads no body.
            .column(ColumnDef::new("text", Type::Text).keep_start(256))
            .column(ColumnDef::new("updated", Type::Timestamp).default_now())
            .primary_key(["mail_id"])
            .index(IndexDef::new("mails_user_date").on(["user_id"]).on_desc("date").on(["mail_id"]))
            .index(IndexDef::new("mails_search").on(["user_id"]).full_text(TextConfig::English, [(col("subject"), 1.0), (col("text"), 0.4)])),
    )
    .await?;
    db.create_table(TableDef::new("accounts").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::decimal(15, 2))).primary_key(["id"])).await?;
    db.create_table(TableDef::new("ledger").column(ColumnDef::new("id", Type::Int).auto_increment()).column(ColumnDef::new("from_id", Type::Int)).column(ColumnDef::new("to_id", Type::Int)).column(ColumnDef::new("amount", Type::decimal(15, 2))).primary_key(["id"])).await?;
    Ok(())
}

/// The tables of Postgres, a statement each. The mails are apart: see
/// `pg_mails`.
const PG_SCHEMA: [&str; 7] = [
    "CREATE TABLE users (user_id uuid PRIMARY KEY, username text NOT NULL UNIQUE, disabled boolean NOT NULL DEFAULT false)",
    "CREATE TABLE sessions (id text PRIMARY KEY, user_id uuid NOT NULL REFERENCES users ON DELETE CASCADE, token_hash bytea NOT NULL UNIQUE, expires_at timestamptz NOT NULL)",
    "CREATE TABLE events (id bigserial PRIMARY KEY, at timestamptz NOT NULL DEFAULT now(), actor text NOT NULL, action text NOT NULL, detail jsonb NOT NULL)",
    "CREATE TABLE throttle (key text PRIMARY KEY, window_start timestamptz NOT NULL, hits bigint NOT NULL)",
    PG_UNLOGGED,
    "CREATE TABLE accounts (id bigint PRIMARY KEY, balance numeric(15,2) NOT NULL)",
    "CREATE TABLE ledger (id bigserial PRIMARY KEY, from_id bigint NOT NULL, to_id bigint NOT NULL, amount numeric(15,2) NOT NULL)",
];

/// The table of the unlogged upsert: one whose rows no commit waits for.
const PG_UNLOGGED: &str = "CREATE UNLOGGED TABLE throttle_volatile (key text PRIMARY KEY, window_start timestamptz NOT NULL, hits bigint NOT NULL)";

/// The mails and their indexes: with what the search reads (a weighted
/// vector of each mail, kept by the server, and an index of them), or
/// without, for a server that cannot keep it.
fn pg_mails(search: bool) -> Vec<String> {
    let vector = ",\n  search_vector tsvector GENERATED ALWAYS AS (setweight(to_tsvector('english', subject), 'A') || setweight(to_tsvector('english', text), 'B')) STORED";
    let mut statements = vec![
        format!(
            "CREATE TABLE mails (mail_id uuid PRIMARY KEY, user_id uuid NOT NULL, subject text NOT NULL, date timestamptz NOT NULL, from_text text NOT NULL,\n  \
             read boolean NOT NULL DEFAULT false, saved boolean NOT NULL DEFAULT false, text text NOT NULL, updated timestamptz NOT NULL DEFAULT now(){})",
            if search { vector } else { "" }
        ),
        "CREATE INDEX mails_user_date ON mails (user_id, date DESC, mail_id)".to_string(),
    ];
    if search {
        statements.push("CREATE INDEX mails_search ON mails USING gin (search_vector)".to_string());
    }
    statements
}

/// The index of the unlogged upsert and of the search among `WORKLOADS`.
const UNLOGGED_UPSERT: usize = 5;
const SEARCH: usize = 10;

/// What a target was not asked, and why: said under its figures.
#[derive(Default)]
struct LeftOut {
    /// Workloads, by their index.
    workloads: Vec<(usize, String)>,
    /// Why the load of the mails is not timed, if it is not.
    load: Option<String>,
}

/// Creates the tables, each statement on its own. Postgres is given all
/// of them. CockroachDB is given what it can keep:
///
/// - no unlogged table. It reads the word and makes an ordinary table,
///   so the unlogged upsert would be the durable one under another name;
/// - the mails with their search vector if it takes them, and without if
///   it refuses (it had no `setweight` and no `||` of two vectors when
///   this was written). Without, there is no search to run, and its load
///   of the mails indexes no text, which the others' does: that load is
///   then not timed against theirs.
async fn create_pg_schema(pg: &Pg) -> LeftOut {
    let conn = &pg.clients[0];
    let mut left_out = LeftOut::default();
    for statement in PG_SCHEMA {
        if pg.dialect == Dialect::Cockroach && statement == PG_UNLOGGED {
            left_out.workloads.push((UNLOGGED_UPSERT, "it has no unlogged table: it reads `UNLOGGED` and makes an ordinary one".to_string()));
            continue;
        }
        conn.batch_execute(statement).await.unwrap();
    }
    let mut refused = None;
    if pg.dialect == Dialect::Cockroach {
        for statement in pg_mails(true) {
            if let Err(why) = conn.batch_execute(&statement).await {
                refused = Some(said(&why));
                conn.batch_execute("DROP TABLE IF EXISTS mails").await.unwrap();
                break;
            }
        }
    }
    if pg.dialect == Dialect::Postgres || refused.is_some() {
        for statement in pg_mails(refused.is_none()) {
            conn.batch_execute(&statement).await.unwrap();
        }
    }
    if let Some(why) = refused {
        left_out.workloads.push((SEARCH, format!("it refused the weighted search vector the search reads: {why}")));
        left_out.load = Some(format!("its mails were loaded with no text indexed for search ({why}), so their load is not timed against loads that index it"));
    }
    left_out
}

/// What a server said in refusing a statement: its own message.
fn said(error: &tokio_postgres::Error) -> String {
    error.as_db_error().map_or_else(|| error.to_string(), |db| db.message().to_string())
}

/// What a workload asks a server that speaks Postgres's protocol: the
/// statements it prepares. None for a workload of this database alone.
fn pg_statements(index: usize) -> Vec<String> {
    let all = |statements: &[&str]| statements.iter().map(|s| s.to_string()).collect();
    match index {
        0 | 1 => all(&[PG_SESSION]),
        2 | 3 => all(&[PG_EVENT]),
        4 => vec![pg_upsert("throttle")],
        UNLOGGED_UPSERT => vec![pg_upsert("throttle_volatile")],
        6 => all(&[PG_MAILBOX]),
        7 => all(&[PG_FLAG]),
        8 | 11 => all(&[PG_HOLD, PG_DEBIT, PG_CREDIT, PG_LEDGER]),
        9 => all(&[PG_COUNT]),
        SEARCH => all(&[PG_SEARCH]),
        12 | 13 => all(&[PG_TRANSFER]),
        _ => Vec::new(),
    }
}

/// Has CockroachDB prepare what each workload that is to run would ask
/// it, and leaves out the ones it refuses a statement of, with what it
/// said: a dialect's difference is then a line under the figures and not
/// a run that stops halfway. Nothing is run and no row is touched.
/// Postgres is not asked: every statement here was written for it.
async fn left_out_of(pg: &Pg, left_out: &mut LeftOut) {
    if pg.dialect != Dialect::Cockroach {
        return;
    }
    for (index, (workload, _, _)) in WORKLOADS.iter().enumerate() {
        if !selected(workload) || left_out.workloads.iter().any(|(left, _)| *left == index) {
            continue;
        }
        for statement in pg_statements(index) {
            if let Err(why) = pg.clients[0].client.prepare(&statement).await {
                left_out.workloads.push((index, format!("it refused a statement of it: {}", said(&why))));
                break;
            }
        }
    }
}

const PG_SESSION: &str = "SELECT s.id, u.username FROM sessions s JOIN users u ON u.user_id = s.user_id WHERE s.token_hash = $1 AND s.expires_at > now() AND NOT u.disabled";
const PG_EVENT: &str = "INSERT INTO events (actor, action, detail) VALUES ($1, $2, $3::text::jsonb)";
const PG_MAILBOX: &str = "SELECT mail_id, subject, date, from_text, read, saved, left(text, 200) FROM mails WHERE user_id = $1::text::uuid ORDER BY date DESC, mail_id LIMIT 50";
const PG_FLAG: &str = "UPDATE mails SET read = true, updated = now() WHERE mail_id = $1::text::uuid";
const PG_HOLD: &str = "SELECT balance::text FROM accounts WHERE id IN ($1, $2) ORDER BY id FOR UPDATE";
const PG_DEBIT: &str = "UPDATE accounts SET balance = balance - 1 WHERE id = $1";
const PG_CREDIT: &str = "UPDATE accounts SET balance = balance + 1 WHERE id = $1";
const PG_LEDGER: &str = "INSERT INTO ledger (from_id, to_id, amount) VALUES ($1, $2, 1)";
const PG_COUNT: &str = "SELECT count(*), count(*) FILTER (WHERE NOT read) FROM mails WHERE user_id = $1::text::uuid";
const PG_SEARCH: &str = "SELECT mail_id, subject, ts_rank(search_vector, q) AS rank FROM mails, plainto_tsquery('english', $2) q WHERE user_id = $1::text::uuid AND search_vector @@ q ORDER BY rank DESC LIMIT 20";

fn pg_upsert(table: &str) -> String {
    format!(
        "INSERT INTO {table} AS t (key, window_start, hits) VALUES ($1, now(), 1) ON CONFLICT (key) DO UPDATE SET \
         window_start = CASE WHEN t.window_start <= now() - interval '60 seconds' THEN now() ELSE t.window_start END, \
         hits = CASE WHEN t.window_start <= now() - interval '60 seconds' THEN 1 ELSE t.hits + 1 END RETURNING hits"
    )
}

/// The transfer transaction, statement by statement: the rows locked in
/// id order first, so that two transfers never wait on each other.
async fn pg_transfer(pg: &PgConn, from: i64, to: i64) -> Result<(), tokio_postgres::Error> {
    let (low, high) = (from.min(to), from.max(to));
    let params: [&(dyn ToSql + Sync); 2] = [&low, &high];
    pg.batch_execute("BEGIN").await?;
    pg.query(PG_HOLD, &params).await?;
    pg.execute(PG_DEBIT, &[&from]).await?;
    pg.execute(PG_CREDIT, &[&to]).await?;
    pg.execute(PG_LEDGER, &[&from, &to]).await?;
    pg.batch_execute("COMMIT").await
}

// ---------------------------------------------------------------- the two

#[derive(Clone)]
enum Target {
    Ours(Client),
    Pg(Arc<Pg>),
}

impl Target {
    fn pg(&self, worker: usize) -> &PgConn {
        match self {
            Target::Pg(pg) => &pg.clients[worker % pg.clients.len()],
            Target::Ours(_) => unreachable!(),
        }
    }
}

fn pg_uuid(u: Uuid) -> String {
    u.to_string()
}

/// Creates what is not this database's own to create and loads the
/// users, the sessions and the accounts. Returns what the target is not
/// asked.
async fn load(target: &Target) -> LeftOut {
    match target {
        Target::Ours(db) => {
            let mut users = Insert::into("users").columns(["user_id", "username"]);
            for u in 0..USERS {
                users = users.values([val(user_id(u)), val(format!("user{u}"))]);
            }
            db.insert(users).await.unwrap();
            for chunk in 0..SESSIONS / 500 {
                let mut insert = Insert::into("sessions").columns(["id", "user_id", "token_hash", "expires_at"]);
                for n in chunk * 500..(chunk + 1) * 500 {
                    insert = insert.values([val(format!("ses_{n:08}")), val(user_id(n % USERS)), val(token(n)), val(Timestamp(BASE_DATE * 2))]);
                }
                db.insert(insert).await.unwrap();
            }
            let mut accounts = Insert::into("accounts").columns(["id", "balance"]);
            for id in 0..1000 {
                accounts = accounts.values([val(id), val(1000)]);
            }
            db.insert(accounts).await.unwrap();
            LeftOut::default()
        }
        Target::Pg(server) => {
            let pg = target.pg(0);
            let mut left_out = create_pg_schema(server).await;
            for u in 0..USERS {
                pg.execute("INSERT INTO users (user_id, username) VALUES ($1::text::uuid, $2)", &[&pg_uuid(user_id(u)), &format!("user{u}")]).await.unwrap();
            }
            for chunk in 0..SESSIONS / 500 {
                let ids: Vec<String> = (chunk * 500..(chunk + 1) * 500).map(|n| format!("ses_{n:08}")).collect();
                let users: Vec<String> = (chunk * 500..(chunk + 1) * 500).map(|n| pg_uuid(user_id(n % USERS))).collect();
                let tokens: Vec<Vec<u8>> = (chunk * 500..(chunk + 1) * 500).map(token).collect();
                pg.execute(
                    "INSERT INTO sessions (id, user_id, token_hash, expires_at) SELECT i, u::uuid, t, now() + interval '10 years' FROM unnest($1::text[], $2::text[], $3::bytea[]) AS x(i, u, t)",
                    &[&ids, &users, &tokens],
                )
                .await
                .unwrap();
            }
            pg.execute("INSERT INTO accounts SELECT g, 1000 FROM generate_series(0, 999) g", &[]).await.unwrap();
            left_out_of(server, &mut left_out).await;
            left_out
        }
    }
}

/// Loads the mails: the bulk-load workload. `BENCH_LOAD_PART=10` loads a
/// tenth of them, to study the load itself: the workloads that read the
/// mails expect them all.
async fn load_mails(target: &Target) -> Timing {
    let part = std::env::var("BENCH_LOAD_PART").ok().and_then(|n| n.parse::<u64>().ok()).filter(|n| *n > 0).unwrap_or(1);
    let total = (USERS * MAILS_PER_USER / 250) as u64 / part;
    let target = target.clone();
    measure(4, total, move |worker, chunk| {
        let target = target.clone();
        async move {
            let rows: Vec<(i64, i64)> = (chunk as i64 * 250..(chunk as i64 + 1) * 250).map(|n| (n % USERS, n / USERS)).collect();
            match &target {
                Target::Ours(db) => {
                    let mut insert = Insert::into("mails").columns(["mail_id", "user_id", "subject", "date", "from_text", "text"]);
                    for (u, n) in &rows {
                        insert = insert.values([val(mail_id(*u, *n)), val(user_id(*u)), val(subject(*n)), val(Timestamp(BASE_DATE + n * 60_000_000)), val(format!("Sender {n} <sender{n}@example.com>")), val(body(*n))]);
                    }
                    db.insert(insert).await.unwrap();
                }
                Target::Pg(_) => {
                    let ids: Vec<String> = rows.iter().map(|(u, n)| pg_uuid(mail_id(*u, *n))).collect();
                    let users: Vec<String> = rows.iter().map(|(u, _)| pg_uuid(user_id(*u))).collect();
                    let subjects: Vec<String> = rows.iter().map(|(_, n)| subject(*n)).collect();
                    let offsets: Vec<f64> = rows.iter().map(|(_, n)| (BASE_DATE / 1_000_000 + n * 60) as f64).collect();
                    let from: Vec<String> = rows.iter().map(|(_, n)| format!("Sender {n} <sender{n}@example.com>")).collect();
                    let bodies: Vec<String> = rows.iter().map(|(_, n)| body(*n)).collect();
                    target
                        .pg(worker)
                        .execute(
                            "INSERT INTO mails (mail_id, user_id, subject, date, from_text, text) SELECT i::uuid, u::uuid, s, to_timestamp(d), f, b FROM unnest($1::text[], $2::text[], $3::text[], $4::float8[], $5::text[], $6::text[]) AS x(i, u, s, d, f, b)",
                            &[&ids, &users, &subjects, &offsets, &from, &bodies],
                        )
                        .await
                        .unwrap();
                }
            }
        }
    })
    .await
}

/// This server's statements, each prepared once: a connection is sent
/// one the first time it runs it and its values after that, as the
/// Postgres client above does with its statements.
struct Statements {
    session: Prepared,
    event: Prepared,
    /// On the durable table and on the volatile one.
    upsert: [Prepared; 2],
    mailbox: Prepared,
    flag: Prepared,
    account: Prepared,
    debit: Prepared,
    /// The debit of a transfer sent whole: only from an account that is
    /// not overdrawn, which the transaction tests after reading it.
    debit_if_funded: Prepared,
    credit: Prepared,
    ledger: Prepared,
    count: Prepared,
    search: Prepared,
}

fn statements() -> &'static Statements {
    static STATEMENTS: std::sync::OnceLock<Statements> = std::sync::OnceLock::new();
    STATEMENTS.get_or_init(|| {
        let upsert = |table: &str| {
            let expired = col("window_start").le(now() - seconds(60));
            Prepared::new(
                Insert::into(table)
                    .columns(["key", "window_start", "hits"])
                    .values([param(0), now(), val(1)])
                    .on_conflict_update(PRIMARY)
                    .update("window_start", when(expired.clone(), now(), col("window_start")))
                    .update("hits", when(expired, 1, col("hits") + 1))
                    .returning(["hits"]),
            )
        };
        Statements {
            session: Prepared::new(
                Query::table("sessions")
                    .alias("s")
                    .index("sessions_token", KeyRange::eq([param(0)]))
                    .join(Query::table("users").alias("u").key([col("s.user_id")]).filter(col("u.disabled").eq(false)))
                    .filter(col("s.expires_at").gt(now()))
                    .select("id", col("s.id"))
                    .select("username", col("u.username")),
            ),
            event: Prepared::new(Insert::into("events").columns(["actor", "action", "detail"]).values([param(0), param(1), param(2)])),
            upsert: [upsert("throttle"), upsert("throttle_volatile")],
            mailbox: Prepared::new(Query::table("mails").index("mails_user_date", KeyRange::eq([param(0)])).limit(50).columns(["mail_id", "subject", "date", "from_text", "read", "saved"]).select("preview", col("text").left(200))),
            flag: Prepared::new(Update::table("mails").key([param(0)]).set("read", true).set("updated", now())),
            account: Prepared::new(Query::table("accounts").key([param(0)])),
            debit: Prepared::new(Update::table("accounts").key([param(0)]).set("balance", col("balance") - 1)),
            debit_if_funded: Prepared::new(Update::table("accounts").key([param(0)]).filter(col("balance").ge(0)).set("balance", col("balance") - 1)),
            credit: Prepared::new(Update::table("accounts").key([param(0)]).set("balance", col("balance") + 1)),
            ledger: Prepared::new(Insert::into("ledger").columns(["from_id", "to_id", "amount"]).values([param(0), param(1), val(1)])),
            count: Prepared::new(Query::table("mails").index("mails_user_date", KeyRange::eq([param(0)])).select("total", count()).select("unread", count().filter(col("read").eq(false)))),
            search: Prepared::new(Query::table("mails").search("mails_search", [param(0)], param(1)).select("mail_id", col("mail_id")).select("subject", col("subject")).select("rank", Expr::Rank).order_by(Expr::Rank.desc()).limit(20)),
        }
    })
}

/// A transfer in one statement, for Postgres: what the batch is to this
/// server. The rows are locked in id order first, so that two transfers
/// never wait on each other; the debit happens only to an account that
/// is not overdrawn, and the rest only if the debit did.
const PG_TRANSFER: &str = "WITH held AS (SELECT id FROM accounts WHERE id IN ($1, $2) ORDER BY id FOR UPDATE), \
     debit AS (UPDATE accounts SET balance = balance - 1 WHERE id = $1 AND balance >= 0 AND (SELECT count(*) FROM held) = 2 RETURNING id), \
     credit AS (UPDATE accounts SET balance = balance + 1 WHERE id = $2 AND EXISTS (SELECT 1 FROM debit) RETURNING id) \
     INSERT INTO ledger (from_id, to_id, amount) SELECT $1, $2, 1 WHERE EXISTS (SELECT 1 FROM credit)";

type Workload = (&'static str, usize, u64);

/// The workloads: name, connections, operations.
const WORKLOADS: &[Workload] = &[
    ("session lookup with user (1 connection)", 1, 20_000),
    ("session lookup with user (16 connections)", 16, 60_000),
    ("durable insert (1 connection)", 1, 2_000),
    ("durable insert (16 connections)", 16, 16_000),
    ("rate-limit upsert, durable (8 connections)", 8, 8_000),
    ("rate-limit upsert, unlogged (8 connections)", 8, 40_000),
    ("mailbox page: newest 50 of 5,000 (4 connections)", 4, 8_000),
    ("flag update by key (4 connections)", 4, 6_000),
    ("transfer transaction: 2 reads, 3 writes (8 connections)", 8, 6_000),
    ("count unread of a user's 5,000 mails (4 connections)", 4, 800),
    ("full-text search, top 20 (4 connections)", 4, 2_000),
    (
        "transfer transaction, all into one account (8 connections)",
        8,
        6_000,
    ),
    ("transfer sent whole, as one request (8 connections)", 8, 6_000),
    ("transfer sent whole, all into one account (8 connections)", 8, 6_000),
    // The transfer transaction again, statement by statement, as
    // `Client::serial` runs it: for this database alone, and of use
    // where it is held in the benchmark's process (over a connection
    // such a transaction is an exclusive one).
    ("transfer in a serial transaction, all into one account (8 connections)", 8, 6_000),
];

/// The workloads only this database has a way to run.
const OURS_ALONE: [usize; 1] = [14];

/// The connections and operations of a workload in this run.
fn sized(index: usize) -> (usize, u64) {
    let (name, mut workers, mut total) = WORKLOADS[index];
    // BENCH_CONNECTIONS=1 runs every workload on that many connections.
    if let Some(n) = std::env::var("BENCH_CONNECTIONS")
        .ok()
        .and_then(|n| n.parse().ok())
    {
        workers = n;
    }
    // BENCH_REPEAT="mailbox:20" runs the workloads whose name holds
    // "mailbox" twenty times as long, to study one under a profiler.
    if let Some((what, times)) = std::env::var("BENCH_REPEAT").ok().as_deref().and_then(|spec| spec.split_once(':')) {
        if name.contains(what) {
            total *= times.parse::<u64>().unwrap_or(1);
        }
    }
    (workers, total)
}

async fn run_workload(target: &Target, index: usize) -> Timing {
    let (workers, total) = sized(index);
    let target = target.clone();
    measure(workers, total, move |worker, n| {
        let target = target.clone();
        async move {
            let r = mix(n + 7 * index as u64);
            let st = statements();
            match index {
                0 | 1 => {
                    let hash = token(session_of(r));
                    match &target {
                        Target::Ours(db) => {
                            assert_eq!(db.execute(&st.session, [hash]).await.unwrap().len(), 1);
                        }
                        Target::Pg(_) => {
                            let rows = target
                                .pg(worker)
                                .query(PG_SESSION, &[&hash])
                                .await
                                .unwrap();
                            assert_eq!(rows.len(), 1);
                        }
                    }
                }
                2 | 3 => {
                    let (actor, action, detail) = event(r);
                    match &target {
                        Target::Ours(db) => {
                            let json: Json = detail.parse().unwrap();
                            db.execute(&st.event, [Value::from(actor), Value::from(action), Value::from(json)]).await.unwrap();
                        }
                        Target::Pg(_) => {
                            target.pg(worker).execute(PG_EVENT, &[&actor, &action, &detail]).await.unwrap();
                        }
                    }
                }
                4 | 5 => {
                    let table = if index == 4 { "throttle" } else { "throttle_volatile" };
                    let key = format!("ip:10.0.{}.{}:login", r % 20, r % 250);
                    match &target {
                        Target::Ours(db) => {
                            db.execute(&st.upsert[index - 4], [key]).await.unwrap();
                        }
                        Target::Pg(_) => {
                            target.pg(worker).query(&pg_upsert(table), &[&key]).await.unwrap();
                        }
                    }
                }
                6 => {
                    let user = user_id((r % USERS as u64) as i64);
                    match &target {
                        Target::Ours(db) => {
                            assert_eq!(db.execute(&st.mailbox, [user]).await.unwrap().len(), 50);
                        }
                        Target::Pg(_) => {
                            let rows = target
                                .pg(worker)
                                .query(PG_MAILBOX, &[&pg_uuid(user)])
                                .await
                                .unwrap();
                            assert_eq!(rows.len(), 50);
                        }
                    }
                }
                7 => {
                    let id = mail_id((r % USERS as u64) as i64, ((r >> 8) % MAILS_PER_USER as u64) as i64);
                    match &target {
                        Target::Ours(db) => {
                            assert_eq!(db.execute(&st.flag, [id]).await.unwrap().affected(), 1);
                        }
                        Target::Pg(_) => {
                            assert_eq!(target.pg(worker).execute(PG_FLAG, &[&pg_uuid(id)]).await.unwrap(), 1);
                        }
                    }
                }
                8 | 11 => {
                    let Some((from, to)) = transfer_between(index, r) else { return };
                    match &target {
                        Target::Ours(db) => {
                            db.transaction(|tx| async move {
                                let a: Decimal = tx.execute(&st.account, [from]).await?.one()?.get("balance")?;
                                let _b: Decimal = tx.execute(&st.account, [to]).await?.one()?.get("balance")?;
                                if a.is_negative() {
                                    return Ok(());
                                }
                                tx.execute(&st.debit, [from]).await?;
                                tx.execute(&st.credit, [to]).await?;
                                tx.execute(&st.ledger, [from, to]).await?;
                                Ok::<_, DbError>(())
                            })
                            .await
                            .unwrap();
                        }
                        Target::Pg(server) => {
                            // Run again when the server says to, as an
                            // application of CockroachDB must: its
                            // transactions are serializable, and one
                            // that cannot be is refused with this code
                            // and not made to wait. The time of every
                            // try is the operation's. Postgres, at its
                            // own default of read committed, never asks.
                            let pg = target.pg(worker);
                            while let Err(why) = pg_transfer(pg, from, to).await {
                                assert_eq!(why.code(), Some(&tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE), "a transfer: {why}");
                                pg.batch_execute("ROLLBACK").await.unwrap();
                                server.retried.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
                9 => {
                    let user = user_id((r % USERS as u64) as i64);
                    match &target {
                        Target::Ours(db) => {
                            assert_eq!(db.execute(&st.count, [user]).await.unwrap().one().unwrap().get::<i64>("total").unwrap(), MAILS_PER_USER);
                        }
                        Target::Pg(_) => {
                            let row = target.pg(worker).query_one(PG_COUNT, &[&pg_uuid(user)]).await.unwrap();
                            assert_eq!(row.get::<_, i64>(0), MAILS_PER_USER);
                        }
                    }
                }
                14 => {
                    let Some((from, to)) = transfer_between(11, mix(n + 7 * 11)) else { return };
                    let Target::Ours(db) = &target else { unreachable!("run against this database alone") };
                    db.serial(|tx| async move {
                        let a: Decimal = tx.execute(&st.account, [from]).await?.one()?.get("balance")?;
                        let _b: Decimal = tx.execute(&st.account, [to]).await?.one()?.get("balance")?;
                        if a.is_negative() {
                            return Ok(());
                        }
                        tx.execute(&st.debit, [from]).await?;
                        tx.execute(&st.credit, [to]).await?;
                        tx.execute(&st.ledger, [from, to]).await?;
                        Ok::<_, DbError>(())
                    })
                    .await
                    .unwrap();
                }
                12 | 13 => {
                    // The same transfers, between the same accounts, as
                    // one request: see `Client::batch`.
                    let s = mix(n + 7 * if index == 12 { 8 } else { 11 });
                    let (from, to) = if index == 12 { ((s % 1000) as i64, ((s >> 10) % 1000) as i64) } else { ((1 + s % 999) as i64, 0) };
                    if from == to {
                        return;
                    }
                    match &target {
                        Target::Ours(db) => {
                            let transfer = Batch::new().add_prepared(&st.debit_if_funded, [from]).expect(1).add_prepared(&st.credit, [to]).expect(1).add_prepared(&st.ledger, [from, to]);
                            db.batch(transfer).await.unwrap();
                        }
                        Target::Pg(_) => {
                            assert_eq!(target.pg(worker).execute(PG_TRANSFER, &[&from, &to]).await.unwrap(), 1);
                        }
                    }
                }
                _ => {
                    let user = user_id((r % USERS as u64) as i64);
                    let words = format!("term{} term{}", r % 5000, (r >> 16) % 5000);
                    match &target {
                        Target::Ours(db) => {
                            assert!(db.execute(&st.search, [Value::from(user), Value::from(words)]).await.unwrap().len() <= 20);
                        }
                        Target::Pg(_) => {
                            let rows = target
                                .pg(worker)
                                .query(PG_SEARCH, &[&pg_uuid(user), &words])
                                .await
                                .unwrap();
                            assert!(rows.len() <= 20);
                        }
                    }
                }
            }
        }
    })
    .await
}

struct Report {
    name: String,
    /// The memory and CPU figures are `None` for what has no process of
    /// its own to measure: embedded SQLite runs inside the benchmark.
    idle_memory: Option<u64>,
    memory: Option<u64>,
    /// The most memory held at any moment of the run.
    peak: Option<u64>,
    cpu: Option<f64>,
    disk: (u64, u64),
    /// `None` for what was not run.
    load: Option<Timing>,
    timings: Vec<Option<Timing>>,
    /// `FIRST_REQUEST`, where it was measured.
    first_request: Option<Timing>,
    /// `documents::DOCUMENTS`, where it was measured: on a server of its
    /// own, with its log archived where the target has a way to keep it.
    documents: Option<Timing>,
    /// What the figures do not say: operations that gave up, a workload
    /// that did not complete, a server killed for its memory.
    notes: Vec<String>,
}

/// What a server's process cost, measured while it still runs.
struct Cost {
    memory: u64,
    peak: u64,
    cpu: f64,
    notes: Vec<String>,
}

fn cost(server: &Server, pid: u32, peak: limits::Peak) -> Cost {
    let (memory, peak, cpu) = (memory(pid), peak.most(), cpu_seconds(pid));
    let mut notes = Vec::new();
    if let Some(cage) = &server.cage {
        let kills = cage.kills();
        if kills > 0 {
            notes.push(format!("{}: killed {kills} time(s) for going over its memory limit", server.name));
        }
    } else if let Some(limit) = limits().memory().filter(|limit| peak > *limit) {
        notes.push(format!("{}: held {} at most, over the limit of {} that was asked for and could not be enforced", server.name, mb(peak), mb(limit)));
    }
    Cost { memory, peak, cpu, notes }
}

/// `before_first` is what is done ahead of each connection of
/// `FIRST_REQUEST`, for a target it is measured of: nothing, or letting
/// the database go. `None`: not measured of this target.
async fn run(name: &'static str, server: Server, target: Target, loaded: bool, before_first: Option<&mut dyn FnMut()>) -> Report {
    let pid = server.pid().expect("a server of its own");
    // What the server holds before it has done anything.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let idle_memory = memory(pid);
    let peak = limits::Peak::watch(pid);
    // After the server's idle memory is read, and under the same watch
    // as everything else: a wake's memory is the run's.
    let first_request = match (&target, before_first) {
        (Target::Ours(client), Some(before)) if selected(FIRST_REQUEST) => Some(first_requests(client, before).await),
        _ => None,
    };
    let mails = selected(BULK_LOAD) || ON_MAILS.iter().any(|index| selected(WORKLOADS[*index].0));
    let mut left_out = LeftOut::default();
    let load = if loaded {
        None
    } else {
        eprintln!("{name}: loading");
        left_out = load(&target).await;
        if mails {
            // Loaded either way, for the workloads that read the mails.
            Some(with_cpu(|| server_cpu(pid), load_mails(&target)).await).filter(|_| left_out.load.is_none())
        } else {
            None
        }
    };
    let mut timings = Vec::new();
    for (index, (workload, _, _)) in WORKLOADS.iter().enumerate() {
        if !selected(workload) || (OURS_ALONE.contains(&index) && !matches!(target, Target::Ours(_))) || left_out.workloads.iter().any(|(left, _)| *left == index) {
            timings.push(None);
            continue;
        }
        eprintln!("{name}: {workload}");
        let alone = if sized(index).0 == 1 {
            quiet(pid).await;
            limits().one_cpu()
        } else {
            None
        };
        timings.push(Some(with_cpu(|| server_cpu(pid), run_workload(&target, index)).await));
        drop(alone);
    }
    let mut cost = cost(&server, pid, peak);
    cost.notes.extend(left_out_notes(name, &left_out, mails, selected));
    if let Target::Pg(pg) = &target {
        let retried = pg.retried.load(Ordering::Relaxed);
        if retried > 0 {
            cost.notes.push(format!("{name}: {retried} transfer(s) were run again because the server asked for it, and are counted as one operation each, with the time of every try"));
        }
    }
    // Let each write what it buffers before the files are measured.
    match &target {
        Target::Ours(db) => {
            if std::env::var_os("BENCH_DETAILS").is_some() {
                eprintln!(
                    "{name}: {}",
                    db.admin()
                        .stats()
                        .await
                        .unwrap()
                        .trim_end()
                        .replace('\n', "; ")
                );
            }
            db.admin().checkpoint().await.unwrap()
        }
        // CockroachDB has no checkpoint to ask for: what its store has
        // not yet written into its data files is in its log, and both
        // are measured as they are.
        Target::Pg(pg) if pg.dialect == Dialect::Cockroach => {}
        Target::Pg(_) => {
            target.pg(0).batch_execute("CHECKPOINT").await.unwrap();
            // BENCH_DETAILS=1 shows how Postgres stores the mails: how
            // much of a body stays in its row, and what each part weighs.
            if std::env::var_os("BENCH_DETAILS").is_some() {
                let sizes = "SELECT pg_relation_size('mails')::float8, (pg_table_size('mails') - pg_relation_size('mails'))::float8, pg_relation_size('mails_search')::float8, pg_relation_size('mails_user_date')::float8, \
                             (SELECT avg(octet_length(text))::float8 FROM mails), (SELECT avg(pg_column_size(text))::float8 FROM mails), (SELECT avg(pg_column_size(search_vector))::float8 FROM mails)";
                let row = target.pg(0).query_one(sizes, &[]).await.unwrap();
                let mb = |i: usize| row.get::<_, f64>(i) / 1_048_576.0;
                // An average over no mails is NULL: none are loaded
                // where the workloads chosen do not read them.
                let average = |i: usize| row.get::<_, Option<f64>>(i).unwrap_or(0.0);
                eprintln!(
                    "{name}: mails heap {:.0} MB, out-of-row (TOAST) {:.0} MB, search index {:.0} MB, date index {:.0} MB; a body is {:.0} bytes and takes {:.0} stored; a search vector takes {:.0}",
                    mb(0),
                    mb(1),
                    mb(2),
                    mb(3),
                    average(4),
                    average(5),
                    average(6)
                );
            }
        }
    }
    let disk = disk_bytes(&server.dir);
    // CockroachDB sets aside a file of nothing in a new store, to delete
    // when its disk is full: counted with its data, since the disk is
    // taken, and said, since it is no data.
    if let Ok(ballast) = std::fs::metadata(server.dir.join("auxiliary").join("EMERGENCY_BALLAST")) {
        cost.notes.push(format!("{name}: {} of its data files is the ballast it sets aside in a new store, and holds no data", mb(ballast.len())));
    }
    drop(target);
    drop(server);
    Report { name: name.to_string(), idle_memory: Some(idle_memory), memory: Some(cost.memory), peak: Some(cost.peak), cpu: Some(cost.cpu), disk, load, timings, first_request, documents: None, notes: cost.notes }
}

/// What is said under the figures of what a target was not asked: each
/// workload that was chosen and left out, and the load if it was run.
fn left_out_notes(name: &str, left_out: &LeftOut, mails: bool, selected: impl Fn(&str) -> bool) -> Vec<String> {
    let mut notes: Vec<String> = left_out.workloads.iter().filter(|(index, _)| selected(WORKLOADS[*index].0)).map(|(index, why)| format!("{name}: \"{}\" was not run: {why}", WORKLOADS[*index].0)).collect();
    notes.extend(left_out.load.iter().filter(|_| mails).map(|why| format!("{name}: {why}")));
    notes
}

// ------------------------------------------------- in the same process

/// Runs every workload against this database held in the benchmark's own
/// process (`database_server::Embedded`), through the client the server
/// is asked through: the same statements, prepared the same way, from
/// the same tasks. There is no process of its own to measure, as with
/// embedded SQLite.
async fn run_embedded(name: &str, server: &Server, here: database_server::Embedded, target: Target) -> Report {
    let mails = selected(BULK_LOAD) || ON_MAILS.iter().any(|index| selected(WORKLOADS[*index].0));
    // The database is open and has answered nothing yet.
    let idle_memory = own_memory("VmRSS:");
    let started = own_cpu();
    eprintln!("{name}: loading");
    load(&target).await;
    let load = if mails { Some(with_cpu(own_cpu, load_mails(&target)).await) } else { None };
    let mut timings = Vec::new();
    for (index, (workload, _, _)) in WORKLOADS.iter().enumerate() {
        if !selected(workload) {
            timings.push(None);
            continue;
        }
        eprintln!("{name}: {workload}");
        timings.push(Some(with_cpu(own_cpu, run_workload(&target, index)).await));
    }
    let (memory, peak, cpu) = (own_memory("VmRSS:"), own_memory("VmHWM:"), cpu_between(started, own_cpu()));
    if let Target::Ours(db) = &target {
        if std::env::var_os("BENCH_DETAILS").is_some() {
            eprintln!("{name}: {}", db.admin().stats().await.unwrap().trim_end().replace('\n', "; "));
        }
        db.admin().checkpoint().await.unwrap();
    }
    let disk = disk_bytes(&server.dir);
    drop(target);
    here.close().await.expect("the embedded database: its last checkpoint");
    Report { name: name.to_string(), idle_memory, memory, peak, cpu, disk, load, timings, first_request: None, documents: None, notes: vec![INSIDE.to_string()] }
}

/// Said under the figures of a target that runs inside the benchmark.
const INSIDE: &str = "A target that runs inside the benchmark has no process of its own: its memory and CPU are the benchmark's, client included, and the most memory held is the most since the benchmark started. To compare two such targets, run each alone (`--only embedded`, then `--only sqlite`)";

// ------------------------------------------------- documents, archived

/// Runs `documents::DOCUMENTS` against this server, on one of its own
/// started with an archive, and says what that server held.
async fn documents_ours(binary: &Path, report: &mut Report) {
    let (server, client) = start_ours_in(binary, 32, "ours-documents", true).await;
    documents::setup_ours(&client).await.unwrap();
    let pid = server.pid().expect("a server of its own");
    let peak = limits::Peak::watch(pid);
    eprintln!("{}: {}", report.name, documents::DOCUMENTS);
    report.documents = Some(with_cpu(|| server_cpu(pid), documents::run_ours(&client)).await);
    let cost = cost(&server, pid, peak);
    report.notes.push(format!("{}: the documents were inserted into a server of its own, started with an archive, which held {} at most", report.name, mb(cost.peak)));
    report.notes.extend(cost.notes);
}

/// `documents_ours`, for this database held in the benchmark's process.
async fn documents_embedded(report: &mut Report) {
    let dir = bench_dir("embedded-documents");
    let _ = std::fs::remove_dir_all(&dir);
    let config = database_server::ServerConfig { cache_bytes: 32 * 1024 * 1024, archive: Some(dir.join("archive")), ..database_server::ServerConfig::new(dir.join("data"), "") };
    let here = database_server::Embedded::open_with(config).await.expect("the embedded database: its directory");
    let client = here.database("bench").await.expect("the embedded database");
    documents::setup_ours(&client).await.unwrap();
    eprintln!("{}: {}", report.name, documents::DOCUMENTS);
    report.documents = Some(with_cpu(own_cpu, documents::run_ours(&client)).await);
    report.notes.push(format!("{}: the documents were inserted into a database of its own, opened with an archive", report.name));
    drop(client);
    here.close().await.expect("the embedded database: its last checkpoint");
    if !keep() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// `documents_ours`, for Postgres: a server of its own, with its log
/// archived (`archive_mode=on`).
async fn documents_postgres(report: &mut Report) {
    let Some((server, pg)) = start_postgres_in("postgres-documents", true).await else {
        report.notes.push(format!("{}: \"{}\" was not run: the server with an archive did not start", report.name, documents::DOCUMENTS));
        return;
    };
    documents::setup_pg(&pg.clients[0]).await;
    let pid = server.pid().expect("a server of its own");
    let peak = limits::Peak::watch(pid);
    eprintln!("{}: {}", report.name, documents::DOCUMENTS);
    report.documents = Some(with_cpu(|| server_cpu(pid), documents::run_pg(Arc::new(pg))).await);
    let cost = cost(&server, pid, peak);
    report.notes.push(format!("{}: the documents were inserted into a server of its own, started with its log archived, which held {} at most", report.name, mb(cost.peak)));
    report.notes.extend(cost.notes);
}

// ------------------------------------------------------ the SQLite family

/// The workloads the SQLite family runs: the ones it was first compared
/// on. The others need what was not written for it (full-text search
/// set up three ways, the mails loaded three ways).
const FAMILY: [usize; 6] = [0, 1, 2, 3, 8, 11];

#[derive(Clone)]
enum Family {
    /// rqlite or libSQL's server.
    Remote(Arc<family::Remote>),
    /// SQLite in this process, and how its writers reach it.
    #[cfg(feature = "sqlite")]
    Embedded(Arc<sqlite::Embedded>, sqlite::Writers),
}

impl Family {
    /// Whether a workload is run against this member of the family.
    #[cfg_attr(not(feature = "sqlite"), allow(unused_variables))]
    fn runs(&self, index: usize) -> bool {
        match self {
            // Not after a request has failed or gone unanswered.
            Family::Remote(remote) => remote.failure().is_none(),
            #[cfg(feature = "sqlite")]
            Family::Embedded(_, sqlite::Writers::Shared) => true,
            // A connection each differs from one shared connection only
            // where several workers write.
            #[cfg(feature = "sqlite")]
            Family::Embedded(_, sqlite::Writers::Each) => sized(index).0 > 1 && !matches!(index, 0 | 1),
        }
    }
}

/// Runs one workload. Returns its timing, if it completed, and what
/// there is to say beside the timing.
async fn run_family_workload(family: &Family, index: usize) -> (Option<Timing>, Option<String>) {
    let (workers, total) = sized(index);
    let name = WORKLOADS[index].0;
    match family {
        Family::Remote(remote) => {
            remote.fresh().await;
            let asked = remote.clone();
            let timing = measure(workers, total, move |worker, n| {
                let remote = asked.clone();
                async move {
                    if remote.failure().is_some() {
                        return;
                    }
                    let r = mix(n + 7 * index as u64);
                    let done = match index {
                        0 | 1 => remote.session(worker, &hex(&token(session_of(r)))).await,
                        2 | 3 => {
                            let (actor, _, detail) = event(r);
                            remote.insert(worker, &actor, &detail).await
                        }
                        _ => match transfer_between(index, r) {
                            Some((from, to)) => remote.transfer(worker, from, to).await,
                            None => Ok(()),
                        },
                    };
                    if let Err(why) = done {
                        remote.fail(why);
                    }
                }
            })
            .await;
            match remote.failure() {
                Some(why) => (None, Some(format!("{}: \"{name}\" did not complete, and nothing after it was run: {why}", remote.kind().name()))),
                None => (Some(timing), None),
            }
        }
        #[cfg(feature = "sqlite")]
        Family::Embedded(db, writers) => {
            let each = *writers == sqlite::Writers::Each;
            // A quarter of the operations: where a sync is slow, writers
            // that wait on each other's locks take minutes over these.
            let total = if each { (total / 4).max(1) } else { total };
            let (db, writers) = (db.clone(), *writers);
            let (timing, gave_up) = tokio::task::spawn_blocking(move || db.run(index, workers, total, writers)).await.unwrap();
            let note = each.then(|| format!("SQLite (a connection each): \"{name}\" ran {total} operations, of which {gave_up} gave up after waiting {} s for another connection's write lock", sqlite::BUSY.as_secs()));
            (Some(timing), note)
        }
    }
}

/// Runs the family's workloads against one member of it. `server` is
/// its process, or for embedded SQLite only its directory.
async fn run_family(name: &str, server: &Server, family: &Family) -> Report {
    let pid = server.pid();
    if pid.is_some() {
        // What the server holds before it has done anything.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A member with no process of its own is measured as the benchmark
    // is: see `INSIDE`.
    let idle_memory = pid.map(memory).or_else(|| own_memory("VmRSS:"));
    let peak = pid.map(limits::Peak::watch);
    let started = own_cpu();
    let mut notes = Vec::new();
    match family {
        Family::Remote(remote) => {
            eprintln!("{name}: loading");
            if let Err(why) = remote.load().await {
                remote.fail(why.clone());
                notes.push(format!("{name}: the load did not complete, and nothing after it was run: {why}"));
            }
        }
        // Loaded when it was created.
        #[cfg(feature = "sqlite")]
        Family::Embedded(..) => {}
    }
    let mut timings: Vec<Option<Timing>> = WORKLOADS.iter().map(|_| None).collect();
    for index in FAMILY {
        let workload = WORKLOADS[index].0;
        if !selected(workload) || !family.runs(index) {
            continue;
        }
        eprintln!("{name}: {workload}");
        // Held by the benchmark itself, a member has no connection to
        // put on one CPU with it.
        let alone = match pid {
            Some(pid) if sized(index).0 == 1 => {
                quiet(pid).await;
                limits().one_cpu()
            }
            _ => None,
        };
        let before = pid.map_or_else(own_cpu, server_cpu);
        let (mut timing, note) = run_family_workload(family, index).await;
        if let Some(timing) = &mut timing {
            timing.cpu = cpu_between(before, pid.map_or_else(own_cpu, server_cpu));
        }
        drop(alone);
        timings[index] = timing;
        notes.extend(note);
    }
    let cost = pid.zip(peak).map(|(pid, peak)| cost(server, pid, peak));
    #[cfg(feature = "sqlite")]
    if let Family::Embedded(db, _) = family {
        db.checkpoint().expect("SQLite: a checkpoint");
    }
    let disk = disk_bytes(&server.dir);
    let (memory, peak, cpu) = match &cost {
        Some(cost) => (Some(cost.memory), Some(cost.peak), Some(cost.cpu)),
        None => {
            if !notes.iter().any(|note| note == INSIDE) {
                notes.push(INSIDE.to_string());
            }
            (own_memory("VmRSS:"), own_memory("VmHWM:"), cpu_between(started, own_cpu()))
        }
    };
    notes.extend(cost.into_iter().flat_map(|c| c.notes));
    Report { name: name.to_string(), idle_memory, memory, peak, cpu, disk, load: None, timings, first_request: None, documents: None, notes }
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

/// Operations a second: to one decimal place where there are few.
fn rate(per_second: f64) -> String {
    if per_second < 100.0 {
        format!("{per_second:.1}")
    } else {
        format!("{per_second:.0}")
    }
}

/// Seconds of CPU as microseconds, to one decimal place where few.
fn micros_of(seconds: f64) -> String {
    let micros = seconds * 1e6;
    if micros < 100.0 {
        format!("{micros:.1} µs")
    } else if micros < 10_000.0 {
        format!("{micros:.0} µs")
    } else {
        format!("{:.1} ms", micros / 1000.0)
    }
}

fn micros(d: Duration) -> String {
    if d.as_micros() >= 10_000 {
        format!("{:.1} ms", d.as_secs_f64() * 1000.0)
    } else {
        format!("{} µs", d.as_micros())
    }
}

fn print(reports: &[Report]) {
    for line in limits().describe() {
        println!("{line}");
        println!();
    }
    let header: Vec<String> = reports.iter().flat_map(|r| [format!("{} ops/s", r.name), "p50".to_string(), "p99".to_string()]).collect();
    println!("| Workload | {} |", header.join(" | "));
    println!("|---|{}", "---:|".repeat(header.len()));
    let row = |name: &str, pick: &dyn Fn(&Report) -> Option<&Timing>| {
        if reports.iter().all(|r| pick(r).is_none()) {
            return;
        }
        let cells: Vec<String> = reports
            .iter()
            .flat_map(|r| match pick(r) {
                Some(t) => [rate(t.ops as f64 / t.seconds), micros(t.p50), micros(t.p99)],
                None => ["-".to_string(), "-".to_string(), "-".to_string()],
            })
            .collect();
        println!("| {name} | {} |", cells.join(" | "));
    };
    row(BULK_LOAD, &|r| r.load.as_ref());
    row(documents::DOCUMENTS, &|r| r.documents.as_ref());
    for (index, (name, _, _)) in WORKLOADS.iter().enumerate() {
        row(name, &|r| r.timings[index].as_ref());
    }
    row(FIRST_REQUEST, &|r| r.first_request.as_ref());
    // What each operation cost the target in CPU, where that was counted.
    if reports.iter().any(|r| r.load.iter().chain(&r.documents).chain(r.timings.iter().flatten()).any(|t| t.cpu.is_some())) {
        println!();
        println!("| CPU per operation | {} |", reports.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(" | "));
        println!("|---|{}", "---:|".repeat(reports.len()));
        let cpu_row = |name: &str, pick: &dyn Fn(&Report) -> Option<&Timing>| {
            if reports.iter().all(|r| pick(r).is_none()) {
                return;
            }
            let cells: Vec<String> = reports.iter().map(|r| pick(r).and_then(|t| Some(micros_of(t.cpu? / t.ops.max(1) as f64))).unwrap_or_else(|| "-".to_string())).collect();
            println!("| {name} | {} |", cells.join(" | "));
        };
        cpu_row(BULK_LOAD, &|r| r.load.as_ref());
        cpu_row(documents::DOCUMENTS, &|r| r.documents.as_ref());
        for (index, (name, _, _)) in WORKLOADS.iter().enumerate() {
            cpu_row(name, &|r| r.timings[index].as_ref());
        }
    }
    // What a bulk insert moved, and how long its slowest statements took.
    if reports.iter().any(|r| r.documents.is_some()) {
        println!();
        println!("| {} | rows/s | MB/s of JSON | p50 | p95 | p99 | longest |", documents::DOCUMENTS);
        println!("|---|---:|---:|---:|---:|---:|---:|");
        for (report, timing) in reports.iter().filter_map(|r| Some((r, r.documents.as_ref()?))) {
            let (rows, bytes) = timing.moved.unwrap_or_default();
            println!("| {} | {} | {:.1} | {} | {} | {} | {} |", report.name, rate(rows as f64 / timing.seconds), bytes as f64 / 1_048_576.0 / timing.seconds, micros(timing.p50), micros(timing.p95), micros(timing.p99), micros(timing.max));
        }
    }
    println!();
    // A dash where there is no process of the target's own to measure.
    let cells = |pick: &dyn Fn(&Report) -> Option<String>| reports.iter().map(|r| pick(r).unwrap_or_else(|| "-".to_string())).collect::<Vec<_>>().join(" | ");
    println!("| | {} |", reports.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(" | "));
    println!("|---|{}", "---:|".repeat(reports.len()));
    println!("| Memory when idle, before any request | {} |", cells(&|r| r.idle_memory.map(mb)));
    println!("| Memory after the run | {} |", cells(&|r| r.memory.map(mb)));
    println!("| Most memory held during the run | {} |", cells(&|r| r.peak.map(mb)));
    println!("| CPU time for the whole run | {} |", cells(&|r| r.cpu.map(|cpu| format!("{cpu:.1} s"))));
    println!("| Data files on disk after a checkpoint | {} |", cells(&|r| Some(mb(r.disk.0))));
    println!("| Log files on disk after a checkpoint | {} |", cells(&|r| Some(mb(r.disk.1))));
    let notes: Vec<&String> = reports.iter().flat_map(|r| &r.notes).collect();
    if !notes.is_empty() {
        println!();
        for note in notes {
            println!("- {note}");
        }
    }
}

fn timing_json(name: &str, timing: &Timing) -> serde_json::Value {
    let ops_per_sec = if timing.seconds > 0.0 { timing.ops as f64 / timing.seconds } else { 0.0 };
    let cpu_us_per_op = timing.cpu.map(|cpu| cpu * 1e6 / timing.ops.max(1) as f64);
    serde_json::json!({
        "name": name,
        "ops": timing.ops,
        "seconds": timing.seconds,
        "ops_per_sec": ops_per_sec,
        "p50_us": timing.p50.as_secs_f64() * 1e6,
        "p95_us": timing.p95.as_secs_f64() * 1e6,
        "p99_us": timing.p99.as_secs_f64() * 1e6,
        "max_us": timing.max.as_secs_f64() * 1e6,
        "cpu_seconds": timing.cpu,
        "cpu_us_per_op": cpu_us_per_op,
        "rows_per_sec": timing.moved.filter(|_| timing.seconds > 0.0).map(|(rows, _)| rows as f64 / timing.seconds),
        "mib_per_sec": timing.moved.filter(|_| timing.seconds > 0.0).map(|(_, bytes)| bytes as f64 / 1_048_576.0 / timing.seconds),
    })
}

fn reports_json(reports: &[Report]) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = reports
        .iter()
        .map(|report| {
            let mut workloads = Vec::new();
            if let Some(load) = &report.load {
                workloads.push(timing_json(BULK_LOAD, load));
            }
            if let Some(timing) = &report.documents {
                workloads.push(timing_json(documents::DOCUMENTS, timing));
            }
            for (index, (name, _, _)) in WORKLOADS.iter().enumerate() {
                if let Some(timing) = report.timings.get(index).and_then(Option::as_ref) {
                    workloads.push(timing_json(name, timing));
                }
            }
            if let Some(timing) = &report.first_request {
                workloads.push(timing_json(FIRST_REQUEST, timing));
            }
            serde_json::json!({
                "name": report.name,
                "idle_memory_bytes": report.idle_memory,
                "memory_bytes": report.memory,
                "peak_memory_bytes": report.peak,
                "cpu_seconds": report.cpu,
                "disk_data_bytes": report.disk.0,
                "disk_log_bytes": report.disk.1,
                "workloads": workloads,
                "notes": report.notes,
            })
        })
        .collect();
    serde_json::json!({ "reports": entries })
}

struct CliArgs {
    only: Option<Vec<String>>,
    binary: PathBuf,
    /// The server built with the `cluster` feature, for the `cluster`
    /// target: `binary`, if none is named.
    cluster_binary: Option<PathBuf>,
    connections: bool,
    /// `--tpcc` or `--ycsb`: that workload instead of the others.
    tpcc: bool,
    /// `--order`: the model of transfers across shards (`order.rs`).
    order: bool,
    ycsb: bool,
    /// `--accounts`: one user's account list, over the rows and from a
    /// summary index (`accounts.rs`).
    accounts: bool,
    json: Option<PathBuf>,
    workloads: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut only = None;
    let mut binary = PathBuf::from("target/release/database");
    let mut cluster_binary = None;
    let mut connections = false;
    let (mut tpcc, mut ycsb, mut order) = (false, false, false);
    let mut accounts = false;
    let mut json = None;
    let mut workloads = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--only" => {
                let value = args.get(i + 1).ok_or_else(|| "--only expects a comma-separated list of targets".to_string())?;
                let list: Vec<String> = value.split(',').map(|name| name.trim().to_string()).collect();
                if let Some(unknown) = list.iter().find(|name| *name != "all" && !TARGETS.contains(&name.as_str())) {
                    return Err(format!("--only {unknown}: not a target. The targets are {}, or all; several are separated by commas", TARGETS.join(", ")));
                }
                only = Some(list);
                i += 2;
            }
            "--binary" => {
                let value = args.get(i + 1).filter(|v| !v.is_empty()).ok_or_else(|| "--binary expects a path".to_string())?;
                binary = PathBuf::from(value);
                i += 2;
            }
            "--cluster-binary" => {
                let value = args.get(i + 1).filter(|v| !v.is_empty()).ok_or_else(|| "--cluster-binary expects a path".to_string())?;
                cluster_binary = Some(PathBuf::from(value));
                i += 2;
            }
            "--connections" => {
                connections = true;
                i += 1;
            }
            "--tpcc" => {
                tpcc = true;
                i += 1;
            }
            "--ycsb" => {
                ycsb = true;
                i += 1;
            }
            "--order" => {
                order = true;
                i += 1;
            }
            "--accounts" => {
                accounts = true;
                i += 1;
            }
            "--json" => {
                let value = args.get(i + 1).filter(|v| !v.is_empty()).ok_or_else(|| "--json expects a file path".to_string())?;
                json = Some(PathBuf::from(value));
                i += 2;
            }
            "--workload" => {
                let value = args.get(i + 1).ok_or_else(|| "--workload expects an exact workload name".to_string())?;
                if !is_known_workload(value) {
                    return Err(format!("--workload {value:?}: not a workload name"));
                }
                workloads.push(value.clone());
                i += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if tpcc && ycsb {
        return Err("--tpcc and --ycsb are run one at a time".to_string());
    }
    Ok(CliArgs { only, binary, cluster_binary, connections, accounts, tpcc, order, ycsb, json, workloads })
}

/// What `--only` may name.
const TARGETS: [&str; 10] = ["ours", "embedded", "cluster", "sharded", "postgres", "cockroach", "cockroaches", "sqlite", "rqlite", "libsql"];

fn main() {
    // Before any thread is started: the limits may move this process to
    // other CPUs than the servers', and its threads go where it is.
    if let Err(why) = limits::Limits::init() {
        eprintln!("{why}");
        std::process::exit(2);
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("the runtime").block_on(bench());
}

async fn bench() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_args(&raw) {
        Ok(cli) => cli,
        Err(why) => {
            eprintln!("{why}");
            std::process::exit(2);
        }
    };
    if !cli.workloads.is_empty() {
        let _ = EXACT_WORKLOADS.set(cli.workloads);
    }
    // With no --only: this server and Postgres, on every workload.
    let wanted = |name: &str| match &cli.only {
        Some(list) => list.iter().any(|o| o == name || o == "all"),
        None => matches!(name, "ours" | "postgres"),
    };
    if cli.connections {
        return connections::connections(&cli.binary).await;
    }
    if cli.accounts {
        return accounts::accounts(&cli.binary).await;
    }
    if cli.order {
        return tokio::task::spawn_blocking(order::order_bench).await.unwrap();
    }
    if cli.tpcc || cli.ycsb {
        let cluster_binary = cli.cluster_binary.clone().unwrap_or_else(|| cli.binary.clone());
        return standard::standard(cli.tpcc, wanted, cli.binary.clone(), cluster_binary).await;
    }
    let mut reports = Vec::new();
    if selected(documents::DOCUMENTS) {
        // Counted once here, and not while any target's CPU is.
        documents::moved();
    }
    if wanted("ours") {
        let (server, client) = start_ours(&cli.binary, 32).await;
        // Data kept from an earlier run is used as it is.
        let loaded = !client.describe().await.unwrap().is_empty();
        if !loaded {
            setup_ours(&client).await.unwrap();
        }
        let mut report = run("database", server, Target::Ours(client), loaded, Some(&mut || {})).await;
        if selected(documents::DOCUMENTS) {
            documents_ours(&cli.binary, &mut report).await;
        }
        reports.push(report);
    }
    // Skipped, as a target that is not installed is, where the server
    // that was built cannot be one of a cluster.
    let cluster_binary = cli.cluster_binary.as_ref().unwrap_or(&cli.binary);
    if wanted("cluster") && !has_cluster(cluster_binary) {
        eprintln!("cluster: skipped: {} was built without the cluster feature. Build one with `cargo build --release -p hoie-database --features cluster` and name it with --cluster-binary", cluster_binary.display());
    } else if wanted("cluster") {
        let binary = cluster_binary;
        let (server, cluster, client) = start_cluster(binary, 32).await;
        setup_ours(&client).await.unwrap();
        // Let go before each connection, by the server's own command, and
        // not timed: the connection that follows is.
        {
            let (binary, node) = (binary.clone(), cluster.node);
            let mut let_go = move || {
                let done = Command::new(&binary).args(["detach", FIRST_DATABASE]).env("DATABASE_LISTEN", format!("127.0.0.1:{node}")).env("DATABASE_ADMIN_PASSWORD", "bench-admin").env_remove("DATABASE_SOCKET").env_remove("DATABASE_TLS_CERT").stdout(Stdio::null()).status();
                assert!(done.is_ok_and(|status| status.success()), "the cluster's server did not let the database go");
            };
            reports.push(run(CLUSTER, server, Target::Ours(client), false, Some(&mut let_go)).await);
        }
        drop(cluster);
    }
    if wanted("embedded") {
        let dir = bench_dir("embedded");
        let _ = std::fs::remove_dir_all(&dir);
        let server = Server { child: None, dir: dir.clone(), as_postgres: false, cage: None, name: "database, embedded" };
        if limits().memory().is_some() {
            eprintln!("database, embedded: it runs inside the benchmark, on its CPUs and under no memory limit");
        }
        let config = database_server::ServerConfig { cache_bytes: 32 * 1024 * 1024, ..database_server::ServerConfig::new(&dir, "") };
        let here = database_server::Embedded::open_with(config).await.expect("the embedded database: its directory");
        let client = here.database("bench").await.expect("the embedded database");
        setup_ours(&client).await.unwrap();
        let mut report = run_embedded("database, embedded", &server, here, Target::Ours(client)).await;
        drop(server);
        if selected(documents::DOCUMENTS) {
            documents_embedded(&mut report).await;
        }
        reports.push(report);
    }
    if wanted("postgres") {
        match start_postgres().await {
            Some((server, pg)) => {
                let mut report = run("Postgres 16", server, Target::Pg(Arc::new(pg)), false, None).await;
                if selected(documents::DOCUMENTS) {
                    documents_postgres(&mut report).await;
                }
                reports.push(report);
            }
            None => eprintln!("Postgres is not installed here, or would not start: skipping it"),
        }
    }
    if wanted("cockroach") {
        // Said by `start_cockroach` when it is skipped.
        if let Some((server, pg)) = start_cockroach().await {
            reports.push(run(COCKROACH, server, Target::Pg(Arc::new(pg)), false, None).await);
        }
    }
    if wanted("sqlite") {
        #[cfg(feature = "sqlite")]
        {
            let dir = bench_dir("sqlite");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("SQLite: its directory");
            let server = Server { child: None, dir: dir.clone(), as_postgres: false, cage: None, name: "SQLite" };
            if limits().memory().is_some() {
                eprintln!("SQLite: embedded, so it runs inside the benchmark, on its CPUs and under no memory limit");
            }
            eprintln!("SQLite: loading");
            let db = Arc::new(tokio::task::spawn_blocking(move || sqlite::Embedded::create(&dir)).await.unwrap().expect("SQLite: the load"));
            for (name, writers) in [("SQLite (one write connection)", sqlite::Writers::Shared), ("SQLite (a connection each)", sqlite::Writers::Each)] {
                let mut report = run_family(name, &server, &Family::Embedded(db.clone(), writers)).await;
                if writers == sqlite::Writers::Shared && selected(documents::DOCUMENTS) {
                    eprintln!("{name}: {}", documents::DOCUMENTS);
                    let dir = server.dir.clone();
                    report.documents = Some(with_cpu(own_cpu, async move { tokio::task::spawn_blocking(move || sqlite::documents(&dir)).await.unwrap().expect("SQLite: the documents") }).await);
                    report.notes.push(format!("{name}: the documents were inserted into a file of their own; SQLite has no log to keep for restoring to a moment, and kept none"));
                }
                reports.push(report);
            }
        }
        #[cfg(not(feature = "sqlite"))]
        eprintln!("SQLite: not in this build: cargo build --release -p database-bench --features sqlite");
    }
    for (name, kind) in [("rqlite", family::Kind::Rqlite), ("libsql", family::Kind::Libsql)] {
        if wanted(name) {
            if let Some((server, remote)) = family::start(kind).await {
                reports.push(run_family(kind.name(), &server, &Family::Remote(Arc::new(remote))).await);
            }
        }
    }
    if reports.is_empty() {
        eprintln!("nothing was run");
        std::process::exit(1);
    }
    print(&reports);
    if let Some(path) = &cli.json {
        let body = serde_json::to_string_pretty(&reports_json(&reports)).expect("serializing benchmark JSON");
        if let Err(why) = std::fs::write(path, format!("{body}\n")) {
            eprintln!("could not write {}: {why}", path.display());
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A workload's CPU is left out where the system gives no reading of
    // it (there is no `/proc` to read), and is not reported as none
    // used: the table prints `-` for a cell that has none.
    #[tokio::test]
    async fn a_workload_s_cpu_is_left_out_where_it_cannot_be_read() {
        let ran = || async { Timing::of(4, 1.0, vec![Duration::ZERO; 4]) };
        assert_eq!(with_cpu(|| None, ran()).await.cpu, None);
        // Where it can be read, it is what was used between the reading
        // before the workload and the one after.
        let used = std::cell::Cell::new(1.0);
        let reading = || {
            used.set(used.get() + 0.5);
            Some(used.get())
        };
        assert_eq!(with_cpu(reading, ran()).await.cpu, Some(0.5));
        // One reading without the other is none.
        assert_eq!(cpu_between(Some(1.0), None), None);
        assert_eq!(cpu_between(None, Some(1.0)), None);
        #[cfg(target_os = "linux")]
        assert!(own_cpu().is_some() && server_cpu(std::process::id()).is_some());
    }

    #[test]
    fn exact_workload_selection_distinguishes_names_with_commas() {
        let contended = "transfer transaction, all into one account (8 connections)";
        let uncontended = "transfer transaction: 2 reads, 3 writes (8 connections)";
        let exact = vec![contended.to_string()];
        assert!(selected_with(&exact, None, contended));
        assert!(!selected_with(&exact, None, uncontended));
        assert!(!selected_with(&exact, Some("transfer"), uncontended));
        // Without exact names, BENCH_WORKLOADS substring selection still works.
        assert!(selected_with(&[], Some("transfer,upsert"), uncontended));
        assert!(!selected_with(&[], Some("upsert"), uncontended));
        assert!(selected_with(&[], None, uncontended));
    }

    #[test]
    fn parse_args_validates_flags_and_workloads() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let parsed = parse_args(&s(&[
            "--only",
            "ours,postgres",
            "--binary",
            "/tmp/db",
            "--json",
            "/tmp/out.json",
            "--workload",
            BULK_LOAD,
            "--workload",
            "transfer transaction, all into one account (8 connections)",
        ]))
        .expect("valid arguments");
        assert_eq!(parsed.only.as_deref(), Some(&["ours".to_string(), "postgres".to_string()][..]));
        assert_eq!(parsed.binary, PathBuf::from("/tmp/db"));
        assert_eq!(parsed.json, Some(PathBuf::from("/tmp/out.json")));
        assert_eq!(parsed.workloads.len(), 2);

        assert_eq!(parsed.cluster_binary, None);
        let parsed = parse_args(&s(&["--only", "ours,cluster", "--cluster-binary", "target/release/database-cluster", "--workload", FIRST_REQUEST])).unwrap();
        assert_eq!(parsed.cluster_binary.as_deref(), Some(Path::new("target/release/database-cluster")));
        assert_eq!(parsed.workloads, [FIRST_REQUEST]);
        assert!(parse_args(&s(&["--cluster-binary"])).is_err());
        assert!(parse_args(&s(&["--json"])).is_err());
        assert!(parse_args(&s(&["--workload"])).is_err());
        assert!(parse_args(&s(&["--workload", "no such workload"])).is_err());
        assert!(parse_args(&s(&["--only", "nosuch"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        // CockroachDB is a target of its own, beside any other.
        let parsed = parse_args(&s(&["--only", "cluster,cockroach"])).unwrap();
        assert_eq!(parsed.only.as_deref(), Some(&["cluster".to_string(), "cockroach".to_string()][..]));
        assert!(parse_args(&s(&["--only", "cockroachdb"])).is_err());
        // TPC-C and YCSB, one at a time, on the targets named.
        let parsed = parse_args(&s(&["--tpcc", "--only", "cluster,postgres"])).unwrap();
        assert!(parsed.tpcc && !parsed.ycsb);
        assert!(parse_args(&s(&["--ycsb"])).unwrap().ycsb);
        assert!(parse_args(&s(&["--tpcc", "--ycsb"])).is_err());
    }

    #[test]
    fn cockroach_is_started_as_one_insecure_node_on_its_own_store_and_ports() {
        let args = cockroach_args(Path::new("/var/tmp/bench/store"), 26001, 26002);
        assert_eq!(args, ["start-single-node", "--insecure", "--store=/var/tmp/bench/store", "--listen-addr=127.0.0.1:26001", "--http-addr=127.0.0.1:26002"]);
    }

    // Every workload but this database's own has statements for a server
    // that speaks Postgres's protocol: they are what CockroachDB is
    // asked to prepare before it is asked to run any.
    #[test]
    fn every_shared_workload_has_its_postgres_statements() {
        for (index, (name, _, _)) in WORKLOADS.iter().enumerate() {
            assert_eq!(pg_statements(index).is_empty(), OURS_ALONE.contains(&index), "{name}");
        }
        assert!(WORKLOADS[UNLOGGED_UPSERT].0.contains("unlogged") && pg_statements(UNLOGGED_UPSERT)[0].contains("throttle_volatile"));
        assert!(WORKLOADS[SEARCH].0.contains("search") && pg_statements(SEARCH)[0].contains("search_vector"));
        assert!(PG_SCHEMA.contains(&PG_UNLOGGED));
    }

    #[test]
    fn the_mails_are_made_with_the_search_vector_or_without_any_of_it() {
        let with = pg_mails(true);
        assert_eq!(with.len(), 3);
        assert!(with[0].contains("search_vector tsvector GENERATED ALWAYS AS") && with[2].contains("USING gin (search_vector)"));
        let without = pg_mails(false);
        assert_eq!(without.len(), 2);
        assert!(without.iter().all(|statement| !statement.contains("search") && !statement.contains("tsvector")));
        // The same table and the same other index either way.
        assert_eq!(with[0].replace(&with[0][with[0].find(",\n  search_vector").unwrap()..with[0].len() - 1], ""), without[0]);
        assert_eq!(with[1], without[1]);
    }

    #[test]
    fn what_was_left_out_is_said_only_of_what_was_chosen() {
        let left_out = LeftOut { workloads: vec![(SEARCH, "it refused".to_string())], load: Some("its mails were loaded with no text indexed".to_string()) };
        let notes = left_out_notes("CockroachDB", &left_out, true, |_| true);
        assert_eq!(notes, [format!("CockroachDB: \"{}\" was not run: it refused", WORKLOADS[SEARCH].0), "CockroachDB: its mails were loaded with no text indexed".to_string()]);
        // A workload that was not chosen is not spoken of.
        let other = WORKLOADS[0].0;
        assert_eq!(left_out_notes("CockroachDB", &left_out, true, |name| name == other), ["CockroachDB: its mails were loaded with no text indexed".to_string()]);
        // The load is not spoken of where no mails were loaded.
        assert_eq!(left_out_notes("CockroachDB", &left_out, false, |_| true).len(), 1);
        assert!(left_out_notes("Postgres 16", &LeftOut::default(), true, |_| true).is_empty());
    }

    // CockroachDB's store: its log is Pebble's numbered files, and the
    // text it logs about itself is neither data nor log.
    #[test]
    fn a_cockroach_store_is_measured_as_data_and_log_without_its_text_logs() {
        assert!(is_pebble_log("000004.log") && !is_pebble_log("cockroach.log") && !is_pebble_log(".log") && !is_pebble_log("000004.sst"));
        let dir = std::env::temp_dir().join(format!("database-bench-test-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        for (file, bytes) in [("CURRENT", 16), ("000005.sst", 1000), ("000004.log", 300), ("logs/cockroach.log", 5000)] {
            std::fs::write(dir.join(file), vec![0u8; bytes]).unwrap();
        }
        assert_eq!(disk_bytes(&dir), (1016, 300));
        // A directory of that name anywhere else is counted.
        std::fs::remove_file(dir.join("CURRENT")).unwrap();
        assert_eq!(disk_bytes(&dir), (6000, 300));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reports_json_serializes_timings_and_optional_metrics() {
        let mut timings: Vec<Option<Timing>> = WORKLOADS.iter().map(|_| None).collect();
        timings[0] = Some(Timing { cpu: Some(0.5), ..Timing::of(20_000, 2.0, vec![Duration::from_micros(40), Duration::from_micros(120)]) });
        let report = Report {
            name: "database".to_string(),
            idle_memory: Some(4 * 1024 * 1024),
            memory: Some(50 * 1024 * 1024),
            peak: Some(55 * 1024 * 1024),
            cpu: Some(10.5),
            disk: (1000, 200),
            load: Some(Timing::of(100_000, 4.0, vec![Duration::from_millis(8), Duration::from_millis(12)])),
            timings,
            first_request: None,
            documents: Some(Timing { moved: Some((25_000, 200 * 1_048_576)), ..Timing::of(250, 10.0, (1..=100).map(Duration::from_millis).collect()) }),
            notes: vec!["note".to_string()],
        };
        let json = reports_json(&[report]);
        let r = &json["reports"][0];
        assert_eq!(r["name"], "database");
        assert_eq!(r["idle_memory_bytes"], 4 * 1024 * 1024);
        assert_eq!(r["disk_data_bytes"], 1000);
        assert_eq!(r["disk_log_bytes"], 200);
        let workloads = r["workloads"].as_array().unwrap();
        assert_eq!(workloads.len(), 3);
        assert_eq!(workloads[0]["name"], BULK_LOAD);
        assert_eq!(workloads[0]["ops_per_sec"], 25_000.0);
        assert!(workloads[0]["cpu_us_per_op"].is_null());
        assert!(workloads[0]["rows_per_sec"].is_null() && workloads[0]["mib_per_sec"].is_null());
        assert_eq!(workloads[1]["name"], documents::DOCUMENTS);
        assert_eq!(workloads[1]["ops_per_sec"], 25.0);
        assert_eq!((workloads[1]["rows_per_sec"].as_f64(), workloads[1]["mib_per_sec"].as_f64()), (Some(2_500.0), Some(20.0)));
        // Of the hundred statements' times: the 51st, the 96th, the
        // 100th, and the longest.
        assert_eq!((workloads[1]["p50_us"].as_f64(), workloads[1]["p95_us"].as_f64(), workloads[1]["p99_us"].as_f64(), workloads[1]["max_us"].as_f64()), (Some(51_000.0), Some(96_000.0), Some(100_000.0), Some(100_000.0)));
        assert_eq!(workloads[2]["name"], WORKLOADS[0].0);
        assert_eq!(workloads[2]["ops_per_sec"], 10_000.0);
        assert_eq!(workloads[2]["cpu_us_per_op"], 25.0);
    }

    #[test]
    fn a_timing_s_percentiles_are_of_the_times_it_was_given_in_any_order() {
        let mut times: Vec<Duration> = (1..=200).map(Duration::from_millis).collect();
        times.reverse();
        let timing = Timing::of(200, 1.0, times);
        assert_eq!((timing.p50, timing.p95, timing.p99, timing.max), (Duration::from_millis(101), Duration::from_millis(191), Duration::from_millis(199), Duration::from_millis(200)));
        // None timed: zeros, and not a panic.
        let none = Timing::of(0, 1.0, Vec::new());
        assert_eq!((none.p50, none.max), (Duration::ZERO, Duration::ZERO));
    }
}
