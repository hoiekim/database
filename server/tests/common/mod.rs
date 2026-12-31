//! What every test file starts from: a server of its own on a free port,
//! with an empty data directory that is removed afterwards.
//!
//! With `DATABASE_TEST_EMBEDDED` set in the environment there is no
//! server: the directory is opened in the test's own process
//! (`Embedded`), and the clients a test is given are clients of that. A
//! test written against a server then proves the same of a database an
//! application holds itself, so long as it asks for its clients here and
//! not by address.
#![allow(dead_code)]

#[cfg(feature = "objects")]
pub mod store;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub use database_client::*;
use hoie_database::{Embedded, Server, ServerConfig};

#[global_allocator]
static ALLOCATOR: hoie_database::memory::Allocator = hoie_database::memory::Allocator;

pub const ADMIN_PASSWORD: &str = "admin-password";
pub const PASSWORD: &str = "test-password";

/// A port for a server that has to be told its port before it starts:
/// one of a cluster, whose address is in its settings, or one started
/// as a process of its own.
///
/// Not one the system gives out when asked for any (`bind` to port 0).
/// Those it also gives to every connection a client makes and to every
/// other server the tests start, so a port asked for and given up could
/// be someone else's by the time the server bound it, and the server
/// then did not start ("Address already in use"). These are below the
/// range the system gives from (32768 up on Linux, 49152 up on macOS):
/// nothing takes one unasked. Each is given once in a process, and a
/// process begins where its number puts it, so that two test binaries
/// running at once do not walk the same ports.
pub fn free_port() -> u16 {
    const FIRST: u32 = 20_000;
    const PORTS: u32 = 10_000;
    static GIVEN: AtomicU32 = AtomicU32::new(0);
    for _ in 0..PORTS {
        let port = (FIRST + (std::process::id().wrapping_mul(7919).wrapping_add(GIVEN.fetch_add(1, Ordering::Relaxed))) % PORTS) as u16;
        // Something else on this machine may listen there. Asked by a
        // connection, and not by listening there a moment: a process
        // another test starts in that moment has the listener too, until
        // it runs its own program, and the port is taken for as long.
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            return port;
        }
    }
    panic!("no port between {FIRST} and {} is free", FIRST + PORTS);
}

/// Has `server` make a checkpoint of all its databases, `a` to `d`, and
/// `c` go by `go` in the middle of it: once `a` has its checkpoint, so
/// that the server has set out, and while a writer of `b` keeps it from
/// getting further. Fails unless the checkpoint of all is answered as
/// made, and `d`, which comes after `c`, has one.
pub async fn a_checkpoint_of_all_while_one_goes<F: std::future::Future<Output = DbResult<()>>>(server: &TestServer, go: impl FnOnce() -> F) -> DbResult<()> {
    // The number of the log file a database writes to: a checkpoint
    // that has something to write begins the next.
    let log = |name: &str| {
        let begins = format!("{name}.wal-");
        std::fs::read_dir(server.dir.path()).unwrap().filter_map(|file| file.unwrap().file_name().to_str()?.strip_prefix(&begins)?.parse::<u64>().ok()).max().expect("a database has a log file")
    };
    let mut clients = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let client = server.client(name).await;
        client.create_table(TableDef::new("t").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await?;
        clients.push(client);
    }
    let (a, d) = (log("a"), log("d"));
    let writer = clients[1].begin().await?;
    let administrator = server.admin().await;
    let all = tokio::spawn(async move { administrator.admin().checkpoint().await });
    for _ in 0..3000 {
        if log("a") > a {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(log("a") > a && log("d") == d && !all.is_finished(), "the checkpoint of all waits for the writer of `b`");
    go().await?;
    assert!(!all.is_finished());
    writer.rollback().await?;
    all.await.unwrap()?;
    assert!(log("d") > d, "what comes after the one that went has no checkpoint");
    Ok(())
}

/// A directory under the system's temporary one, removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let path = std::env::temp_dir().join(format!("database-test-{}-{n}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct TestServer {
    pub server: Option<Server>,
    /// In the server's place, where the tests run without one.
    pub here: Option<Embedded>,
    pub dir: TempDir,
    pub port: u16,
}

/// Whether the tests hold their databases in their own process.
pub fn embedded() -> bool {
    std::env::var_os("DATABASE_TEST_EMBEDDED").is_some()
}

/// Fails unless hundreds connect to `addr` though none of them is
/// accepted yet, as when an application's every process starts at once:
/// one the system has no room for is not refused, but hears nothing and
/// tries again a second later. Whoever listens there must accept nobody
/// meanwhile. No more are tried than the system lets wait.
#[cfg(target_os = "linux")]
pub fn hundreds_connect_before_any_is_accepted(addr: std::net::SocketAddr) {
    let most: usize = std::fs::read_to_string("/proc/sys/net/core/somaxconn").unwrap().trim().parse().unwrap();
    let mut held = Vec::new();
    for n in 1..=most.min(400) {
        held.push(std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(20)).unwrap_or_else(|e| panic!("connection {n} waits for the others to be accepted: {e}")));
    }
}

/// Whether a test that needs a server has none, and so nothing to run
/// against: one that connects by address, as a second process of the
/// application would, or that is about what only a server does (its
/// patience with a connection that has gone quiet). Such a test asks
/// this first, and passes without running where the answer is yes.
pub fn needs_a_server() -> bool {
    embedded()
}

impl TestServer {
    /// A server on an empty data directory. Commits do not wait for the
    /// disk: the tests that are about durability start their own.
    pub async fn start() -> TestServer {
        TestServer::start_with(TempDir::new(), |_| {}).await
    }

    /// A server on the given directory, which may hold databases from an
    /// earlier run, with its settings adjusted by `configure`.
    pub async fn start_with(dir: TempDir, configure: impl FnOnce(&mut ServerConfig)) -> TestServer {
        let mut config = ServerConfig::new(dir.path(), ADMIN_PASSWORD);
        config.sync = false;
        configure(&mut config);
        if embedded() {
            let here = Embedded::open_with(config).await.expect("the directory opens");
            return TestServer { server: None, here: Some(here), dir, port: 0 };
        }
        let server = Server::start(config).await.expect("server starts");
        let port = server.addr().port();
        TestServer { server: Some(server), here: None, dir, port }
    }

    /// Stops the server cleanly and hands back its directory, to start
    /// another on it.
    pub async fn restart_dir(mut self) -> TempDir {
        if let Some(server) = self.server.take() {
            server.stop().await;
        }
        if let Some(here) = self.here.take() {
            here.close().await.expect("the directory closes");
        }
        self.dir
    }

    pub fn url(&self, database: &str) -> String {
        assert!(self.here.is_none(), "this test reaches its server by address, and there is none: it is not one to run with DATABASE_TEST_EMBEDDED");
        format!("database://{database}:{PASSWORD}@127.0.0.1:{}", self.port)
    }

    /// A client with the administrator's password, on no database.
    pub async fn admin(&self) -> Client {
        if let Some(here) = &self.here {
            return here.admin();
        }
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}", self.port)).await.expect("admin connects")
    }

    /// A client on the named database, which is created if it is not
    /// there yet.
    pub async fn client(&self, database: &str) -> Client {
        self.admin().await.admin().create_database_if_not_exists(database, PASSWORD).await.expect("database is created");
        if let Some(here) = &self.here {
            return here.database(database).await.expect("the database opens");
        }
        Client::connect_url(&self.url(database)).await.expect("client connects")
    }

    pub async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.stop().await;
        }
        if let Some(here) = self.here.take() {
            here.close().await.expect("the directory closes");
        }
    }

    /// A client on an existing database with settings of the test's own.
    pub async fn client_with(&self, database: &str, configure: impl FnOnce(&mut Config)) -> Client {
        if let Some(here) = &self.here {
            let mut config = Config::new("", 0, database, "");
            configure(&mut config);
            return here.database_with(database, config).await.expect("the database opens");
        }
        let mut config = Config::from_url(&self.url(database)).expect("valid url");
        configure(&mut config);
        Client::connect(config).await.expect("client connects")
    }
}

/// A fresh server and a client on an empty database named `test`.
pub async fn fresh() -> (TestServer, Client) {
    let server = TestServer::start().await;
    let client = server.client("test").await;
    (server, client)
}

/// The values of one column, for comparing against a list.
pub fn column<T: FromValue>(rows: &Rows, name: &str) -> Vec<T> {
    rows.iter().map(|row| row.get::<T>(name).expect("column has the expected type")).collect()
}

pub fn uuid(n: u128) -> Uuid {
    Uuid(n.to_be_bytes())
}

/// A timestamp from RFC 3339 text.
pub fn ts(text: &str) -> Timestamp {
    Timestamp::parse(text).expect("valid timestamp")
}

/// Restores `dump`, the dump of the databases `names`, through `admin`,
/// and cuts the restore off after the last of the dump has been sent and
/// taken, before its end is asked for: the client lets go of the restore
/// and its connection, as one that is cancelled or cut off does. Waits
/// until the restore's loader has ended, which it shows by the
/// half-built database under its temporary name, in `dir`, being gone:
/// put in place or removed. Then asserts that it was removed: no data
/// file of `names` is in `dir`. A restore put in place renames its data
/// file to the database's name before it removes the rest of the
/// temporary one, so one that was kept has that file by then, though it
/// may not yet be in the server's list of databases.
pub async fn restore_cut_off_before_its_end(admin: &Client, dump: &[u8], dir: &Path, names: &[&str]) {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    /// The dump, then nothing ever again: no end of the stream. Says so
    /// when it is asked for more after the dump, which the client does
    /// only once the server has taken every piece of it.
    struct ThenNothing<'a> {
        dump: &'a [u8],
        all_sent: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl AsyncRead for ThenNothing<'_> {
        fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
            if !self.dump.is_empty() {
                let n = self.dump.len().min(buf.remaining());
                buf.put_slice(&self.dump[..n]);
                self.dump = &self.dump[n..];
                return Poll::Ready(Ok(()));
            }
            if let Some(all_sent) = self.all_sent.take() {
                let _ = all_sent.send(());
            }
            Poll::Pending
        }
    }

    let restoring = || std::fs::read_dir(dir).unwrap().any(|file| file.unwrap().file_name().to_string_lossy().contains("--restoring"));
    // Waits, within a bound, for the loader to have done what is asked.
    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    let (all_sent, sent) = tokio::sync::oneshot::channel();
    let mut input = ThenNothing { dump, all_sent: Some(all_sent) };
    let admin = admin.admin();
    // On the heap, so that dropping it lets go of the restore itself.
    let mut restore = Box::pin(admin.restore(&mut input, false));
    tokio::select! {
        ended = &mut restore => panic!("the restore ended though its end was never asked for: {ended:?}"),
        _ = sent => {}
    }
    until("the restore never began its database", &restoring).await;
    // Cut off.
    drop(restore);
    // The half-built database is put in place or removed: either way it
    // is no longer under its temporary name.
    until("the restore's loader never ended", || !restoring()).await;
    for name in names {
        assert!(!dir.join(format!("{name}.db")).exists(), "a restore cut off was kept: {name}.db is in {}", dir.display());
    }
}
