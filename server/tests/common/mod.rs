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
        // Something else on this machine may hold it.
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no port between {FIRST} and {} is free", FIRST + PORTS);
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
