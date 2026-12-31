//! The database server: listens on a TCP port, under TLS if it is given a
//! certificate, and on a Unix domain socket if it is given one, and serves the requests of
//! `hoie-database-protocol` from the databases in its data directory.
//!
//! One task per connection reads a request, runs it on a blocking thread
//! (the engine does its own I/O and never awaits), and writes the answer.
//! A connection's transaction lives in its session between requests and
//! is rolled back if the connection ends first.

// Built for WebAssembly, which has no sockets, the parts for listening,
// for sessions over sockets and for the access checks that go with them
// are unused: the database is held in the process there (bindings/wasm).
#![cfg_attr(target_family = "wasm", allow(dead_code, unused_imports))]

mod access;
#[cfg(feature = "cluster")]
mod asleep;
#[cfg(feature = "cluster")]
pub mod cluster;
#[cfg(feature = "cluster")]
mod follow;
#[cfg(feature = "cluster")]
mod order;
#[cfg(feature = "cluster")]
pub mod route;
#[cfg(feature = "cluster")]
mod shards;
#[cfg(feature = "cluster")]
mod split;
#[cfg(feature = "objects")]
pub mod objects;
mod embedded;
mod gate;
pub mod memory;
mod session;
#[cfg(feature = "tls")]
mod tls;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use database_engine::db::Options;
use database_engine::engine::{Engine, EngineOptions};
use database_engine::store::Limits;
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(not(target_family = "wasm"))]
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{watch, Notify};

/// Runs `f`, which waits on the disk or on another thread, where it holds
/// up no task: on a thread of the runtime's pool for such work. Built for
/// WebAssembly there are no threads for that pool, and the runtime has
/// one thread: `f` then runs as a task of its own on it, and holds it
/// until it is done, which is all the waiting there can be.
pub(crate) fn spawn_blocking<F, T>(f: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(not(target_family = "wasm"))]
    return tokio::task::spawn_blocking(f);
    #[cfg(target_family = "wasm")]
    return tokio::spawn(async move { f() });
}

pub use access::sha256;
pub use database_client::*;
pub use embedded::Embedded;

/// The certificate a server shows, and whether it insists on TLS.
#[derive(Clone, Debug)]
pub struct TlsConfig {
    /// A PEM file: the server's certificate, followed by those of the
    /// authorities between it and the one clients trust, if any.
    pub certificate: PathBuf,
    /// A PEM file: the certificate's private key.
    pub key: PathBuf,
    /// Whether a connection over TCP in the clear is still served. Off,
    /// it is refused in its greeting: every password and row on the
    /// network is then encrypted. On is for the days in which clients
    /// are moved to TLS one by one.
    pub plain: bool,
}

impl TlsConfig {
    /// TLS required of every connection over TCP.
    pub fn new(certificate: impl Into<PathBuf>, key: impl Into<PathBuf>) -> TlsConfig {
        TlsConfig { certificate: certificate.into(), key: key.into(), plain: false }
    }
}

// The allocator is the process's to choose: the server binary, its tests
// and the bench make `memory::Allocator` theirs, and an application that
// holds the database chooses its own.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: memory::Allocator = memory::Allocator;

/// How a server is started.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Where the databases' files live. Created if absent.
    pub data_dir: PathBuf,
    /// The address to listen on. Port 0 picks a free one.
    pub listen: SocketAddr,
    /// A Unix domain socket to listen on as well, for clients on the same
    /// host: a request and its answer then skip the network stack. Who
    /// may connect is decided by the file's permissions, and then by the
    /// password, as on TCP. Not on systems without such sockets.
    pub socket: Option<PathBuf>,
    /// The certificate to serve TLS with on the TCP listener, and whether
    /// connections in the clear are still taken there. `None` serves TCP
    /// in the clear alone. The Unix domain socket is never encrypted:
    /// what goes through it does not leave the host. A server built
    /// without the `tls` feature does not start when given one: it does
    /// not serve in the clear what it was asked to encrypt.
    pub tls: Option<TlsConfig>,
    /// The password for administering: creating and dropping databases,
    /// dumping, restoring. Must not be empty for `Server::start`; not read
    /// by `Embedded`.
    pub admin_password: String,
    /// Memory for cached pages, in bytes, shared by all databases.
    pub cache_bytes: usize,
    /// Whether a commit waits for the disk. Turning it off makes a crash
    /// able to lose the last moments of commits (never to corrupt), and
    /// is meant for tests.
    pub sync: bool,
    /// How long a lone write waits for the database's write lock.
    pub lock_wait: Duration,
    /// How long a connection may sit on an open writing transaction
    /// without sending anything before the server rolls it back and
    /// closes the connection. It holds every other writer up meanwhile.
    pub idle_transaction: Duration,
    /// A statement that takes this long or longer is written to the
    /// server's log (standard error) with what it read: see
    /// `session::slow`. `None` logs none.
    pub slow_statement: Option<Duration>,
    /// A directory to keep the log in beyond its checkpoints, with
    /// bases of the data files, so that a database can be restored as
    /// it stood at a moment: see `database_engine::archive`. `None`
    /// keeps no log, and a commit then costs what it costs without.
    pub archive: Option<PathBuf>,
    /// With an archive: how long a commit may wait in the data
    /// directory before a checkpoint is made to copy its log file
    /// there. Zero leaves checkpoints to come when they otherwise would.
    pub archive_every: Duration,
    /// With an archive: how far back it restores to. What is older is
    /// removed from it. Zero keeps everything, for ever.
    pub archive_keep: Duration,
    /// Whether a query that names no way in has one chosen for it. Where
    /// not, such a query reads its whole table.
    pub plan: bool,
    /// Makes the server one of a cluster: its databases come to it when
    /// they are asked for and leave it when they are not. It needs an
    /// archive, which the cluster's servers share, and a build with the
    /// `cluster` feature.
    pub cluster: Option<ClusterConfig>,
    /// How the object store is reached, if the archive or the catalog is
    /// named as one (`s3://<bucket>/<prefix>`). `None`: as the
    /// environment says.
    pub objects: Option<ObjectsConfig>,
}

/// How a store is reached, apart from the bucket: what the environment
/// says (`ObjectsConfig::from_env`), or what a test says.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ObjectsConfig {
    /// `http://host:port` or `https://host`, of a store that is not
    /// Amazon's: the bucket is then the first part of the path. `None`:
    /// Amazon's, in `region`.
    pub endpoint: Option<String>,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    /// With temporary credentials.
    pub session_token: Option<String>,
    /// A file of the certificate authorities to trust for `https`, in
    /// place of the system's.
    pub ca: Option<PathBuf>,
}

/// Without the key, which a configuration that is printed must not show.
impl std::fmt::Debug for ObjectsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectsConfig").field("endpoint", &self.endpoint).field("region", &self.region).field("access_key", &self.access_key).field("ca", &self.ca).finish_non_exhaustive()
    }
}

impl ObjectsConfig {
    /// As the environment says, by the names every tool of the interface
    /// reads: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
    /// `AWS_SESSION_TOKEN`, `AWS_REGION`; and `DATABASE_OBJECTS_ENDPOINT`
    /// and `DATABASE_OBJECTS_CA`, which are this server's.
    pub fn from_env() -> ObjectsConfig {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        ObjectsConfig {
            endpoint: var("DATABASE_OBJECTS_ENDPOINT"),
            region: var("AWS_REGION").or_else(|| var("AWS_DEFAULT_REGION")).unwrap_or_else(|| "us-east-1".to_string()),
            access_key: var("AWS_ACCESS_KEY_ID").unwrap_or_default(),
            secret_key: var("AWS_SECRET_ACCESS_KEY").unwrap_or_default(),
            session_token: var("AWS_SESSION_TOKEN"),
            ca: var("DATABASE_OBJECTS_CA").map(PathBuf::from),
        }
    }
}

/// Refuses a place named as an object store's by a build that has none
/// in it, where it would otherwise be taken for a directory of that name.
pub(crate) fn refuse_objects(place: &std::path::Path, variable: &str) -> std::io::Result<()> {
    if cfg!(not(feature = "objects")) && place.to_str().is_some_and(|place| place.starts_with("s3://")) {
        return Err(std::io::Error::other(format!("{variable} names an object store, and this server was built without `objects`: build it with `cargo build --release -p hoie-database --features objects`, with `tls` as well for a store reached over https")));
    }
    Ok(())
}

/// What a server is told to be one of a cluster.
#[derive(Clone, Debug)]
pub struct ClusterConfig {
    /// The catalog: a directory every server and router of the cluster
    /// mounts, or `s3://<bucket>/<prefix>` (`ServerConfig::objects`).
    pub dir: PathBuf,
    /// This server's address as the others and the routers reach it:
    /// `host:port`.
    pub node: String,
    /// How long a database may have no connection before it is let go
    /// to the archive. Zero: never by itself.
    pub idle: Duration,
    /// How many bytes of databases this server has let go it keeps the
    /// files of, to have them back without reading the archive if it is
    /// the next to be asked for them. Zero: none.
    pub warm: u64,
    /// How long a transaction across shards may be in its database's
    /// order before the server that has the order carries it to its
    /// shards itself and takes it out: for so long, whoever put it there
    /// can still be told what came of it. One that somebody waits for is
    /// finished sooner, and stays in the order until then.
    #[cfg(feature = "cluster")]
    pub settle_after: Duration,
    /// How many bytes of its databases' pages this server keeps on its
    /// disk, of those the archive also holds: past that, the pages not
    /// read lately are let go, and read from the archive when they are
    /// next asked for. Zero: all of them.
    #[cfg(feature = "cluster")]
    pub pages: u64,
    /// Whether the columns that queries over whole tables read are kept
    /// a second time, apart from the rows, on this server's disk and in
    /// the archive.
    #[cfg(feature = "cluster")]
    pub columns: bool,
    /// How long a server that keeps a copy of a database's log hears
    /// nothing from the server that has the database before it asks the
    /// other copies to let it take the database over.
    #[cfg(feature = "cluster")]
    pub lead_after: Duration,
    /// On how many servers the log of each part of a sharded database
    /// made by this server is kept, the one that has the part among
    /// them: 3 where the cluster has that many, or 1 for its own only.
    #[cfg(feature = "cluster")]
    pub copies: u8,
    /// How often this server looks at how many requests a second it
    /// answers, says so to the cluster where that has changed, and
    /// gives some of its databases to the server that answers the
    /// fewest where it answers far more than the others. Zero: never,
    /// and what it says it answers is nothing.
    #[cfg(feature = "cluster")]
    pub balance: Duration,
    /// A shard of a sharded database that holds this many bytes or more
    /// is split, at this server's looks (`balance`); and two that each
    /// hold a quarter of it or less, and commit a quarter of
    /// `split_commits` or less, are merged. Zero: never by its size.
    #[cfg(feature = "cluster")]
    pub split_bytes: u64,
    /// A shard that commits this many transactions a second or more is
    /// split, as for `split_bytes`. Zero: never by its commits.
    #[cfg(feature = "cluster")]
    pub split_commits: u64,
    /// A server that answers fewer requests a second than this gives no
    /// database away for having more to do than another (200). Not an
    /// operator's setting: a test of placement sets it low, so that what
    /// it checks does not hang on how fast the machine answers.
    #[cfg(feature = "cluster")]
    pub worth_balancing: u64,
    /// How long a server waits, once the record gives it a database it
    /// is to take over from the copy of its log it kept (moved to it by
    /// its log, or its server lost), before it takes it up: none. Not an
    /// operator's setting: a test holds that moment open, to show what is
    /// answered meanwhile.
    #[cfg(feature = "cluster")]
    pub hold_take_up: Duration,
    /// The zone this server is in, as the cluster tells servers apart
    /// by what they fail with (a building, a rack, a cloud's zone): the
    /// copies of a part's log go to as many zones as there are, up to
    /// three. Empty: none said.
    #[cfg(feature = "cluster")]
    pub zone: String,
    /// How long a server that keeps a copy of the log of a part this
    /// server has goes without answering before another is given the
    /// copy in its place.
    #[cfg(feature = "cluster")]
    pub replace_after: Duration,
    /// How many bytes one query answered in steps may hold on the
    /// server it was asked of: the keys, and what each came to, of the
    /// queries inside it (`docs/SCALING.md`, section 6). One that would
    /// hold more is refused.
    #[cfg(feature = "cluster")]
    pub steps: u64,
}

impl ClusterConfig {
    pub fn new(dir: impl Into<PathBuf>, node: &str) -> ClusterConfig {
        ClusterConfig {
            dir: dir.into(),
            node: node.to_string(),
            idle: Duration::from_secs(300),
            warm: 1 << 30,
            #[cfg(feature = "cluster")]
            settle_after: Duration::from_secs(10),
            #[cfg(feature = "cluster")]
            pages: 0,
            #[cfg(feature = "cluster")]
            columns: true,
            #[cfg(feature = "cluster")]
            lead_after: Duration::from_secs(3),
            #[cfg(feature = "cluster")]
            copies: 3,
            #[cfg(feature = "cluster")]
            balance: Duration::from_secs(5),
            #[cfg(feature = "cluster")]
            split_bytes: 1 << 30,
            #[cfg(feature = "cluster")]
            split_commits: 5_000,
            #[cfg(feature = "cluster")]
            worth_balancing: 200,
            #[cfg(feature = "cluster")]
            hold_take_up: Duration::ZERO,
            #[cfg(feature = "cluster")]
            zone: String::new(),
            #[cfg(feature = "cluster")]
            replace_after: Duration::from_secs(30),
            #[cfg(feature = "cluster")]
            steps: 64 << 20,
        }
    }
}

impl ServerConfig {
    pub fn new(data_dir: impl Into<PathBuf>, admin_password: &str) -> ServerConfig {
        ServerConfig {
            data_dir: data_dir.into(),
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            socket: None,
            tls: None,
            admin_password: admin_password.to_string(),
            cache_bytes: 32 * 1024 * 1024,
            sync: true,
            lock_wait: Duration::from_secs(30),
            idle_transaction: Duration::from_secs(60),
            slow_statement: None,
            archive: None,
            archive_every: Duration::from_secs(60),
            archive_keep: Duration::from_secs(7 * 24 * 3600),
            plan: true,
            cluster: None,
            objects: None,
        }
    }
}

pub(crate) struct State {
    pub engine: Engine,
    pub access: Mutex<access::Access>,
    pub config: ServerConfig,
    /// The certificate for TLS, if the server was given one.
    #[cfg(feature = "tls")]
    pub tls: Option<Arc<tls::Tls>>,
    /// This server's part in a cluster, if it is one of several.
    #[cfg(feature = "cluster")]
    pub cluster: Option<cluster::Cluster>,
    /// Named locks: the database and name, and the connection holding it.
    pub locks: Mutex<HashMap<(String, String), u64>>,
    pub lock_freed: Notify,
    /// The connections being served. Kept apart from the rest, so that a
    /// connection's task can say it is done after it has let go of
    /// everything else: see `connect`.
    pub open: Arc<Open>,
    /// Connections accepted, ever: each one's number.
    pub connections: AtomicU64,
    /// Requests received, ever: counted with `count_request`.
    pub requests: AtomicU64,
    /// How a request wakes the task that hands freed memory back, while
    /// that rests: see `tidy`.
    pub(crate) rest: Arc<Rest>,
    /// The same for the task that lets go of the code a server of a
    /// cluster ran, once it is asked nothing for a moment (`settling`).
    #[cfg(all(target_os = "linux", feature = "cluster"))]
    pub(crate) settle: Arc<Rest>,
    /// Each database's queue of writers.
    pub gates: Mutex<HashMap<String, Arc<gate::Gate>>>,
    /// Optimistic transactions that wrote, by how their commit went: the
    /// copy they ran on became the next version as it stood; they were
    /// run again on a newer version and answered the same; or they were
    /// run again and did not, and so failed with a conflict.
    pub forks: [AtomicU64; 3],
}

impl State {
    /// Opens the data directory and recovers every database in it: what
    /// a server does before it listens, and all that an application
    /// which holds the databases in its own process (`embedded.rs`) has
    /// done for it.
    pub(crate) async fn open(config: ServerConfig) -> std::io::Result<Arc<State>> {
        // What a database holds outside the cache is kept in proportion
        // to it: an eighth in committed pages waiting to be written, a
        // quarter in the pages of an open transaction.
        let cache_pages = config.cache_bytes / database_engine::page::PAGE_SIZE;
        let limits = Limits { max_dirty: (cache_pages / 8).max(64), max_private: (cache_pages / 4).max(128) };
        let options = EngineOptions { cache_bytes: config.cache_bytes, db: Options { sync: config.sync, limits, archive_every: config.archive_every, archive_keep: config.archive_keep, plan: config.plan, ..Options::default() }, archive: config.archive.clone(), ..EngineOptions::default() };
        #[cfg_attr(not(any(feature = "objects", feature = "cluster")), allow(unused_mut))]
        let mut options = options;
        // A server of a cluster gives the archive each checkpoint's
        // pages, so that another server takes a database up without
        // copying it, and none keeps more of one than it may.
        #[cfg(feature = "cluster")]
        if let Some(cluster) = &config.cluster {
            options.db.layers = Some(Arc::new(database_engine::cached::Budget::new(cluster.pages)));
            options.db.columns = cluster.columns;
        }
        if let Some(archive) = &config.archive {
            refuse_objects(archive, "DATABASE_ARCHIVE")?;
            #[cfg(feature = "objects")]
            if let Some((bucket, prefix)) = objects::location_of(archive) {
                let store = Arc::new(objects::Objects::open(&config.objects.clone().unwrap_or_else(ObjectsConfig::from_env), &bucket)?);
                options.archive = Some(prefix.into());
                options.archive_vfs = Some(Arc::new(objects::ObjectVfs::new(store)));
            }
        }
        let dir = config.data_dir.clone();
        // Recovery reads and writes files: keep it off the async threads.
        let engine = crate::spawn_blocking(move || Engine::open(&dir, options)).await.map_err(std::io::Error::other)?.map_err(|e| std::io::Error::other(e.to_string()))?;
        let access = access::Access::load(&config.data_dir)?;
        #[cfg(feature = "tls")]
        let tls = match &config.tls {
            Some(tls) => Some(Arc::new(tls::Tls::open(tls.clone())?)),
            None => None,
        };
        #[cfg(not(feature = "tls"))]
        if config.tls.is_some() {
            return Err(std::io::Error::other(
                "this server was built without TLS and will not serve in the clear what it was asked to encrypt: build it with `cargo build --release -p hoie-database --features tls`, or start it without a certificate",
            ));
        }
        #[cfg(not(feature = "cluster"))]
        if config.cluster.is_some() {
            return Err(std::io::Error::other("this server was built without `cluster` and cannot be one of several: build it with `cargo build --release -p hoie-database --features cluster`, or start it without DATABASE_CLUSTER"));
        }
        #[cfg(feature = "cluster")]
        let cluster = match &config.cluster {
            Some(_) if config.archive.is_none() => return Err(std::io::Error::other("a server of a cluster keeps its databases in the archive the cluster shares: set DATABASE_ARCHIVE")),
            Some(cluster) => Some(cluster::Cluster::open_in(cluster, config.objects.as_ref(), &config.data_dir)?),
            None => None,
        };
        #[cfg_attr(not(any(feature = "tls", feature = "cluster")), allow(unused_mut))]
        let mut state = State::of(engine, access, config);
        #[cfg(feature = "tls")]
        {
            state.tls = tls;
        }
        #[cfg(feature = "cluster")]
        {
            state.cluster = cluster;
        }
        Ok(Arc::new(state))
    }

    /// The state of a server around an engine that is already open, with
    /// no certificate: what `open` makes, and what a test makes of an
    /// engine on a disk of its own.
    pub(crate) fn of(engine: Engine, access: access::Access, config: ServerConfig) -> State {
        State {
            engine,
            access: Mutex::new(access),
            config,
            #[cfg(feature = "tls")]
            tls: None,
            #[cfg(feature = "cluster")]
            cluster: None,
            locks: Mutex::new(HashMap::new()),
            lock_freed: Notify::new(),
            open: Arc::default(),
            connections: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            rest: Arc::default(),
            #[cfg(all(target_os = "linux", feature = "cluster"))]
            settle: Arc::default(),
            gates: Mutex::new(HashMap::new()),
            forks: Default::default(),
        }
    }
}

impl State {
    /// Counts a request, and wakes the task that hands freed memory
    /// back if it rests (`tidy`).
    ///
    /// The count is written and then the task's rest read, and the task
    /// says that it rests and then reads the count: so of a request and
    /// a task that meet, at least one sees the other.
    #[inline]
    pub(crate) fn count_request(&self) {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.rest.resting.load(Ordering::SeqCst) {
            self.rest.stir();
        }
        #[cfg(all(target_os = "linux", feature = "cluster"))]
        if self.settle.resting.load(Ordering::SeqCst) {
            self.settle.stir();
        }
    }
}

/// What the task that hands freed memory back and the requests that
/// wake it have between them. The task has a share in this and none in
/// the state.
#[derive(Default)]
pub(crate) struct Rest {
    /// Set by the task before it rests, and cleared by whoever wakes it.
    resting: AtomicBool,
    wake: Notify,
    /// How many times the task has looked at the count of requests.
    looks: AtomicU64,
}

impl Rest {
    #[cold]
    fn stir(&self) {
        if self.resting.swap(false, Ordering::SeqCst) {
            self.wake.notify_one();
        }
    }
}

/// How often freed memory is handed back while requests arrive.
const TIDY_EVERY: Duration = Duration::from_secs(5);

/// While requests arrive, and once more after they stop, memory that was
/// freed is handed back to the system. With no requests this does
/// nothing, and wakes for nothing: once it has looked and found that
/// none came since it last did, it rests on no timer until one is
/// counted (`State::count_request`). It ends when it is told to stop, or
/// when whoever could tell it has gone. It holds no share in the state
/// it looks at, so that whoever lets go of the state last has let go of
/// the data directory with it, at once.
pub(crate) fn tidy(state: &Arc<State>, stopping: &watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
    tidy_every(state, stopping, TIDY_EVERY)
}

fn tidy_every(state: &Arc<State>, stopping: &watch::Receiver<bool>, every: Duration) -> tokio::task::JoinHandle<()> {
    let (rest, state, mut stopping) = (state.rest.clone(), Arc::downgrade(state), stopping.clone());
    tokio::spawn(async move {
        let requests = || state.upgrade().map(|state| state.requests.load(Ordering::SeqCst));
        let mut seen = 0;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = stopping.changed() => return,
            }
            rest.looks.fetch_add(1, Ordering::Relaxed);
            let Some(now) = requests() else { return };
            if now != seen {
                seen = now;
                let _ = crate::spawn_blocking(memory::trim).await;
                continue;
            }
            // Nothing was asked since the last look, and what was free
            // then has been handed back: there is nothing to look for
            // until something is asked.
            rest.resting.store(true, Ordering::SeqCst);
            match requests() {
                None => return,
                // One came between the look and the word that the task
                // rests, and may not have seen the word.
                Some(now) if now != seen => {
                    rest.resting.store(false, Ordering::SeqCst);
                    continue;
                }
                Some(_) => {}
            }
            tokio::select! {
                _ = rest.wake.notified() => {}
                _ = stopping.changed() => return,
            }
        }
    })
}

/// How long a server of a cluster is asked nothing before it lets go of
/// the code it ran meanwhile (`settling`).
#[cfg(all(target_os = "linux", feature = "cluster"))]
const QUIET: Duration = Duration::from_millis(200);

/// Once a server of a cluster has been asked nothing for `QUIET`, it
/// lets go of the code it ran since it last did (`memory::settle_again`),
/// as it does once it has started: an idle server holds only what it
/// runs from then on, which comes back from the system's copy of its
/// file. With no request it rests, on no timer, until one is counted,
/// as `tidy` does.
#[cfg(all(target_os = "linux", feature = "cluster"))]
pub(crate) fn settling(state: &Arc<State>, stopping: &watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
    let (rest, state, mut stopping) = (state.settle.clone(), Arc::downgrade(state), stopping.clone());
    tokio::spawn(async move {
        let requests = || state.upgrade().map(|state| state.requests.load(Ordering::SeqCst));
        let Some(mut seen) = requests() else { return };
        loop {
            // Rests until a request is counted after the last look.
            rest.resting.store(true, Ordering::SeqCst);
            match requests() {
                None => return,
                Some(now) if now != seen => rest.resting.store(false, Ordering::SeqCst),
                Some(_) => {
                    tokio::select! {
                        _ = rest.wake.notified() => {}
                        _ = stopping.changed() => return,
                    }
                }
            }
            // Then until one moment goes by with none.
            loop {
                let Some(before) = requests() else { return };
                tokio::select! {
                    _ = tokio::time::sleep(QUIET) => {}
                    _ = stopping.changed() => return,
                }
                let Some(now) = requests() else { return };
                if now == before {
                    seen = now;
                    memory::settle_again();
                    break;
                }
            }
        }
    })
}

/// How many connections are being served, and a way to be told when one
/// ends.
#[derive(Default)]
pub(crate) struct Open {
    count: AtomicU64,
    closed: Notify,
}

/// One connection's share of the count, given back when it is dropped:
/// so also if serving the connection panics.
struct Serving(Arc<Open>);

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Ordering::Relaxed);
        self.0.closed.notify_waiters();
    }
}

/// A running server. (Built for WebAssembly, there is none: nothing can
/// listen there, and the database is held in the process.)
#[cfg(not(target_family = "wasm"))]
pub struct Server {
    addr: SocketAddr,
    socket: Option<PathBuf>,
    stop: watch::Sender<bool>,
    state: Arc<State>,
    /// The tasks that accept connections, and the one that tidies memory:
    /// all end when the server is told to stop.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Serves one accepted connection on a task of its own.
#[cfg(not(target_family = "wasm"))]
fn connect<R, W>(state: &Arc<State>, stopping: &watch::Receiver<bool>, reader: R, writer: W)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let id = state.connections.fetch_add(1, Ordering::Relaxed) + 1;
    let (state, stopping) = (state.clone(), stopping.clone());
    state.open.count.fetch_add(1, Ordering::Relaxed);
    let serving = Serving(state.open.clone());
    tokio::spawn(async move {
        // Dropped last, after the connection has let go of the server's
        // state: whoever waits for the count to reach nothing (`stop`)
        // may then take it that nothing of the connections is left, the
        // hold on the data directory included.
        let _serving = serving;
        session::serve(Box::new(reader), Box::new(writer), state, id, stopping, None).await;
    });
}

/// How long a connection has to say what it is and, if it is TLS, to
/// finish the handshake: as long as it has for its greeting.
#[cfg(feature = "tls")]
const HANDSHAKE_PATIENCE: Duration = Duration::from_secs(10);

#[cfg(feature = "tls")]
fn tls_required() -> database_protocol::error::DbError {
    database_protocol::error::DbError::new(
        database_protocol::error::ErrorCode::AccessDenied,
        "this server takes connections over TCP only under TLS, and this one came in the clear: turn TLS on in the client",
    )
}

/// Serves one connection accepted over TCP by a server that has a
/// certificate: under TLS if that is how the connection begins, and
/// otherwise in the clear, or not at all where TLS is required.
#[cfg(feature = "tls")]
fn connect_tls(state: &Arc<State>, stopping: &watch::Receiver<bool>, tls: &Arc<tls::Tls>, stream: tokio::net::TcpStream) {
    let id = state.connections.fetch_add(1, Ordering::Relaxed) + 1;
    let (state, stopping, tls) = (state.clone(), stopping.clone(), tls.clone());
    state.open.count.fetch_add(1, Ordering::Relaxed);
    let serving = Serving(state.open.clone());
    // The handshake waits on the client, so it is the connection's own
    // task that makes it: the listener goes on accepting.
    tokio::spawn(async move {
        let _serving = serving;
        // In the clear where that is not served, the greeting is still
        // read, so that the refusal is the answer to it: a frame the
        // client reads, where a closed connection would tell it nothing.
        let refusal = (!tls.plain_allowed()).then(tls_required);
        match tokio::time::timeout(HANDSHAKE_PATIENCE, tls::begins(stream)).await {
            Ok(Some(tls::Begins::Handshake(stream))) => {
                let Ok(Ok(stream)) = tokio::time::timeout(HANDSHAKE_PATIENCE, tls.acceptor().accept(stream)).await else { return };
                let (reader, writer) = tokio::io::split(stream);
                session::serve(Box::new(reader), Box::new(writer), state, id, stopping, None).await;
            }
            Ok(Some(tls::Begins::Plain(stream))) => {
                let (reader, writer) = stream.into_split();
                session::serve(Box::new(reader), Box::new(writer), state, id, stopping, refusal).await;
            }
            Ok(Some(tls::Begins::PlainRead(stream))) => {
                let (reader, writer) = tokio::io::split(stream);
                session::serve(Box::new(reader), Box::new(writer), state, id, stopping, refusal).await;
            }
            // It closed, or it has had its time.
            Ok(None) | Err(_) => {}
        }
    });
}

/// Listens on `address`, and lets as many connections wait to be
/// accepted as the system allows (on Linux `net.core.somaxconn`, 4,096
/// unless it is set). `TcpListener::bind` lets 128: when more than that
/// connect at once, the system drops the rest, and each tries again only
/// a second later. The Unix socket has the system's own number as it is.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn listen(address: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = if address.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    // As `TcpListener::bind` does: a server that starts again has its
    // address back at once. Elsewhere another program could take it too.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    socket.listen(i32::MAX as u32)
}

/// Binds the Unix socket at `path`. A socket file left by a server that
/// is gone is removed first; one that still answers is somebody's.
#[cfg(unix)]
fn bind_socket(path: &Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::FileTypeExt;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(std::io::Error::other(format!("{} exists and is not a socket", path.display())));
        }
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, format!("another server is listening on {}", path.display())));
        }
        std::fs::remove_file(path)?;
    }
    tokio::net::UnixListener::bind(path)
}

#[cfg(not(target_family = "wasm"))]
impl Server {
    /// Opens the data directory, recovers every database in it, and
    /// starts accepting connections.
    pub async fn start(config: ServerConfig) -> std::io::Result<Server> {
        if config.admin_password.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the administrator's password must not be empty"));
        }
        let state = State::open(config).await?;
        let config = &state.config;
        let listener = listen(config.listen)?;
        let addr = listener.local_addr()?;
        #[cfg(unix)]
        let unix = match &config.socket {
            Some(path) => Some((bind_socket(path)?, path.clone())),
            None => None,
        };
        #[cfg(not(unix))]
        if config.socket.is_some() {
            return Err(std::io::Error::other("this system has no Unix domain sockets"));
        }
        let socket = config.socket.clone();
        // Before the first connection: what is in the directory is this
        // server's by the cluster's record, or is made so, or is not served.
        #[cfg(feature = "cluster")]
        if state.cluster.is_some() {
            let beginning = state.clone();
            crate::spawn_blocking(move || cluster::begin(&beginning)).await.map_err(std::io::Error::other)?.map_err(|e| std::io::Error::other(e.message))?;
        }
        let (stop, stopping) = watch::channel(false);
        let mut tasks = vec![tidy(&state, &stopping)];
        #[cfg(all(target_os = "linux", feature = "cluster"))]
        if state.cluster.is_some() {
            tasks.push(settling(&state, &stopping));
        }
        let (accept_state, accept_stopping) = (state.clone(), stopping.clone());
        tasks.push(tokio::spawn(async move {
            let mut stopped = accept_stopping.clone();
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    _ = stopped.changed() => return,
                };
                let Ok((stream, _)) = accepted else {
                    // Out of file descriptors, most likely: wait for some
                    // to be given back rather than spin.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                // Requests are small and each waits for its answer:
                // never hold one back to send it with the next.
                let _ = stream.set_nodelay(true);
                #[cfg(feature = "tls")]
                if let Some(tls) = &accept_state.tls {
                    connect_tls(&accept_state, &accept_stopping, tls, stream);
                    continue;
                }
                let (reader, writer) = stream.into_split();
                connect(&accept_state, &accept_stopping, reader, writer);
            }
        }));
        #[cfg(unix)]
        if let Some((listener, path)) = unix {
            let (accept_state, accept_stopping) = (state.clone(), stopping.clone());
            tasks.push(tokio::spawn(async move {
                let mut stopped = accept_stopping.clone();
                loop {
                    let accepted = tokio::select! {
                        accepted = listener.accept() => accepted,
                        _ = stopped.changed() => break,
                    };
                    let Ok((stream, _)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let (reader, writer) = stream.into_split();
                    connect(&accept_state, &accept_stopping, reader, writer);
                }
                // Nobody listens any more: the name is free again.
                drop(listener);
                let _ = std::fs::remove_file(&path);
            }));
        }
        Ok(Server { addr, socket, stop, state, tasks })
    }

    /// The address the server listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The Unix domain socket the server listens on as well, if any.
    pub fn socket(&self) -> Option<&Path> {
        self.socket.as_deref()
    }

    /// Stops accepting, lets requests in flight finish, writes a final
    /// checkpoint and closes the files.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        // Its own tasks are waited for: when this returns nothing of the
        // server is left that could hold the data directory, and another
        // may be started on it at once.
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        // Connections end after the request they are on. Give them a
        // moment, then checkpoint whatever is committed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.state.open.count.load(Ordering::Relaxed) > 0 && tokio::time::Instant::now() < deadline {
            let closed = self.state.open.closed.notified();
            let _ = tokio::time::timeout(Duration::from_millis(50), closed).await;
        }
        // One of a cluster lets its databases go, for the others to take up.
        #[cfg(feature = "cluster")]
        cluster::end(&self.state).await;
        let state = self.state.clone();
        let _ = crate::spawn_blocking(move || state.engine.checkpoint_all()).await;
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        // Dropped without `stop`: a commit, or a split or merge the
        // server began by itself, that waits for its log to be kept on
        // followers is refused rather than left waiting on servers gone
        // with this one. After `stop`, what it had is let go already.
        #[cfg(feature = "cluster")]
        if let Some(cluster) = &self.state.cluster {
            cluster.following.abandon();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_engine::vfs::MemVfs;
    use std::path::Path;

    // R-O5: a server nothing is asked of wakes for nothing. The task
    // that hands freed memory back looks while requests arrive, once
    // more after the last, and then not again until the next.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_task_that_hands_memory_back_rests_until_a_request_is_counted() {
        let engine = Engine::open_with(Arc::new(MemVfs::new()), Path::new("/data"), EngineOptions::default(), None).unwrap();
        let access = access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, ServerConfig::new("/data", "")));
        let (stop, stopping) = watch::channel(false);
        let every = Duration::from_millis(20);
        let task = tidy_every(&state, &stopping, every);
        let looks = || state.rest.looks.load(Ordering::Relaxed);
        // Waits until the task rests, and returns how often it has
        // looked by then.
        let rests = || async {
            let started = std::time::Instant::now();
            while !state.rest.resting.load(Ordering::SeqCst) {
                assert!(started.elapsed() < Duration::from_secs(20), "the task goes on looking though nothing is asked");
                tokio::time::sleep(every / 4).await;
            }
            looks()
        };

        // Nothing asked: one look, and it rests. Ten of its intervals
        // later it has not looked again.
        let looked = rests().await;
        tokio::time::sleep(10 * every).await;
        assert_eq!(looks(), looked);

        // A request wakes it. It looks, hands back what the request
        // freed, looks once more, and rests.
        state.count_request();
        assert!(!state.rest.resting.load(Ordering::SeqCst));
        let again = rests().await;
        assert!(again >= looked + 2, "{again} looks after a request, {looked} before it");
        tokio::time::sleep(10 * every).await;
        assert_eq!(looks(), again);

        // Told to stop while it rests, it ends.
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(20), task).await.expect("the task ends when told to stop").unwrap();
    }
}
