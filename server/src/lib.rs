//! The database server: listens on a TCP port, under TLS if it is given a
//! certificate, and on a Unix domain socket if it is given one, and serves the requests of
//! `database-protocol` from the databases in its data directory.
//!
//! One task per connection reads a request, runs it on a blocking thread
//! (the engine does its own I/O and never awaits), and writes the answer.
//! A connection's transaction lives in its session between requests and
//! is rolled back if the connection ends first.

mod access;
#[cfg(feature = "cluster")]
pub mod cluster;
#[cfg(feature = "cluster")]
pub mod route;
mod gate;
pub mod memory;
mod session;
#[cfg(feature = "tls")]
mod tls;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use database_engine::db::Options;
use database_engine::engine::{Engine, EngineOptions};
use database_engine::store::Limits;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify};

pub use access::sha256;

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

/// Blocks the size of a page from a pool of their own (`memory`), in the
/// server and in its tests alike.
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
    /// dumping, restoring.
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
}

/// What a server is told to be one of a cluster.
#[derive(Clone, Debug)]
pub struct ClusterConfig {
    /// The catalog: a directory every server and router of the cluster
    /// mounts.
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
}

impl ClusterConfig {
    pub fn new(dir: impl Into<PathBuf>, node: &str) -> ClusterConfig {
        ClusterConfig { dir: dir.into(), node: node.to_string(), idle: Duration::from_secs(300), warm: 1 << 30 }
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
    /// Requests received, ever.
    pub requests: AtomicU64,
    /// Each database's queue of writers.
    pub gates: Mutex<HashMap<String, Arc<gate::Gate>>>,
    /// Optimistic transactions that wrote, by how their commit went: the
    /// copy they ran on became the next version as it stood; they were
    /// run again on a newer version and answered the same; or they were
    /// run again and did not, and so failed with a conflict.
    pub forks: [AtomicU64; 3],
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

/// A running server.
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
        session::serve(reader, writer, state, id, stopping, None).await;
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
                session::serve(reader, writer, state, id, stopping, None).await;
            }
            Ok(Some(tls::Begins::Plain(stream))) => {
                let (reader, writer) = stream.into_split();
                session::serve(reader, writer, state, id, stopping, refusal).await;
            }
            Ok(Some(tls::Begins::PlainRead(stream))) => {
                let (reader, writer) = tokio::io::split(stream);
                session::serve(reader, writer, state, id, stopping, refusal).await;
            }
            // It closed, or it has had its time.
            Ok(None) | Err(_) => {}
        }
    });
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

impl Server {
    /// Opens the data directory, recovers every database in it, and
    /// starts accepting connections.
    pub async fn start(config: ServerConfig) -> std::io::Result<Server> {
        // What a database holds outside the cache is kept in proportion
        // to it: an eighth in committed pages waiting to be written, a
        // quarter in the pages of an open transaction.
        let cache_pages = config.cache_bytes / database_engine::page::PAGE_SIZE;
        let limits = Limits { max_dirty: (cache_pages / 8).max(64), max_private: (cache_pages / 4).max(128) };
        let options = EngineOptions { cache_bytes: config.cache_bytes, db: Options { sync: config.sync, limits, archive_every: config.archive_every, archive_keep: config.archive_keep, plan: config.plan, ..Options::default() }, archive: config.archive.clone(), ..EngineOptions::default() };
        let dir = config.data_dir.clone();
        // Recovery reads and writes files: keep it off the async threads.
        let engine = tokio::task::spawn_blocking(move || Engine::open(&dir, options)).await.map_err(std::io::Error::other)?.map_err(|e| std::io::Error::other(e.to_string()))?;
        let access = access::Access::load(&config.data_dir)?;
        #[cfg(feature = "tls")]
        let tls = match &config.tls {
            Some(tls) => Some(Arc::new(tls::Tls::open(tls.clone())?)),
            None => None,
        };
        #[cfg(not(feature = "tls"))]
        if config.tls.is_some() {
            return Err(std::io::Error::other(
                "this server was built without TLS and will not serve in the clear what it was asked to encrypt: build it with `cargo build --release -p database-server --features tls`, or start it without a certificate",
            ));
        }
        #[cfg(not(feature = "cluster"))]
        if config.cluster.is_some() {
            return Err(std::io::Error::other("this server was built without `cluster` and cannot be one of several: build it with `cargo build --release -p database-server --features cluster`, or start it without DATABASE_CLUSTER"));
        }
        #[cfg(feature = "cluster")]
        let cluster = match &config.cluster {
            Some(_) if config.archive.is_none() => return Err(std::io::Error::other("a server of a cluster keeps its databases in the archive the cluster shares: set DATABASE_ARCHIVE")),
            Some(cluster) => Some(cluster::Cluster::open(cluster)?),
            None => None,
        };
        let listener = TcpListener::bind(config.listen).await?;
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
        let state = Arc::new(State {
            engine,
            access: Mutex::new(access),
            config,
            #[cfg(feature = "tls")]
            tls,
            #[cfg(feature = "cluster")]
            cluster,
            locks: Mutex::new(HashMap::new()),
            lock_freed: Notify::new(),
            open: Arc::default(),
            connections: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            gates: Mutex::new(HashMap::new()),
            forks: Default::default(),
        });
        // Before the first connection: what is in the directory is this
        // server's by the cluster's record, or is made so, or is not served.
        #[cfg(feature = "cluster")]
        if state.cluster.is_some() {
            let beginning = state.clone();
            tokio::task::spawn_blocking(move || cluster::begin(&beginning)).await.map_err(std::io::Error::other)?.map_err(|e| std::io::Error::other(e.message))?;
        }
        let (stop, stopping) = watch::channel(false);
        // While requests arrive, and once more after they stop, memory
        // that was freed is handed back to the system. An idle server
        // does nothing here.
        let mut tasks = Vec::new();
        let (tidy_state, mut tidy_stop) = (state.clone(), stopping.clone());
        tasks.push(tokio::spawn(async move {
            let mut seen = 0;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = tidy_stop.changed() => return,
                }
                let now = tidy_state.requests.load(Ordering::Relaxed);
                if now != seen {
                    seen = now;
                    let _ = tokio::task::spawn_blocking(memory::trim).await;
                }
            }
        }));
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
        let _ = tokio::task::spawn_blocking(move || state.engine.checkpoint_all()).await;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}
