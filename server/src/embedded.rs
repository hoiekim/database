//! The database in the application's own process.
//!
//! A server answers over a socket, and for a small request the socket is
//! most of the cost: the request is encoded, written, read by another
//! process whose thread must first be woken, decoded, answered, and the
//! answer makes the same trip back. Measured beside the engine's own
//! work for a lookup by key, that trip was nineteen parts in twenty
//! (`docs/PERFORMANCE.md`, "The SQLite family"). A library that the
//! application calls has none of it, which is the whole of what an
//! embedded database such as SQLite has over any server.
//!
//! So the server can be held instead of connected to. `Embedded` opens a
//! data directory as a server does, with the same recovery, the same
//! log and the same rule that a commit is on disk before it is answered,
//! and gives out `Client`s that are the client an application already
//! has: the same statements, transactions and batches, the same
//! answers. What differs is below the client. A request is handed to a
//! session as the value it is, never as bytes, and the session is the
//! one a connection has in the server (`session.rs`), so a transaction
//! means here exactly what it means there. A query that is its own
//! transaction does not go even that far: it is run on the calling
//! thread and answered before the call returns.
//!
//! One process has a directory at a time: a server and an application
//! that embeds, or two applications, are kept apart by the directory's
//! lock, as two servers are.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use database_client::{Answer, Client, Config, Local, LocalConn};
use database_engine::db::Database;
use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Request, Response};
use database_protocol::query::Query;
use database_protocol::value::Value;
use tokio::sync::watch;

use crate::session::{Session, QUICK};
use crate::{ServerConfig, State};

/// The databases of one data directory, open in this process.
///
/// ```ignore
/// let here = Embedded::open("./data").await?;
/// let db = here.database("shop").await?;      // a `database_client::Client`
/// db.create_table_if_not_exists(TableDef::new("items")..).await?;
/// let rows = db.execute(&by_name, ["nut"]).await?;
/// drop(db);
/// here.close().await?;
/// ```
pub struct Embedded {
    state: Arc<State>,
    stop: watch::Sender<bool>,
    tidy: tokio::task::JoinHandle<()>,
}

impl Embedded {
    /// Opens the databases in `data_dir`, creating the directory if it
    /// is not there and recovering each database, with a server's
    /// defaults: a 32 MB page cache, every commit synced.
    ///
    /// Called from inside a Tokio runtime, which is also where the
    /// clients are used: of any number of threads, or of one.
    pub async fn open(data_dir: impl Into<PathBuf>) -> std::io::Result<Embedded> {
        Embedded::open_with(ServerConfig::new(data_dir, "")).await
    }

    /// Opens as `config` says. What it says of listening (the address,
    /// the socket, TLS) and the administrator's password is not read:
    /// nothing listens, and whoever holds this is the administrator.
    pub async fn open_with(config: ServerConfig) -> std::io::Result<Embedded> {
        let config = ServerConfig { tls: None, socket: None, ..config };
        let state = State::open(config).await?;
        let (stop, stopping) = watch::channel(false);
        let tidy = crate::tidy(&state, &stopping);
        Ok(Embedded { state, stop, tidy })
    }

    /// A client of the database `name`, as its owner. The database is
    /// created if there is none of that name. (It then has no password:
    /// a server later started on the directory serves it to nobody but
    /// the administrator until it is given one, with `database create`
    /// or `Admin::set_password`.)
    ///
    /// The client is cheap to clone and to share between tasks, as one
    /// connected to a server is. It is a client of this database as it
    /// is now: if the database is dropped, or restored over, ask again.
    pub async fn database(&self, name: &str) -> DbResult<Client> {
        self.database_with(name, Config::new("", 0, name, "")).await
    }

    /// `database`, with a configuration of the caller's: how long a
    /// statement may take, how long a write waits for its turn, how
    /// often a transaction runs beside the others before it runs alone.
    pub async fn database_with(&self, name: &str, config: Config) -> DbResult<Client> {
        let database = match self.state.engine.database(name) {
            Ok(database) => database,
            Err(_) => {
                let (state, name) = (self.state.clone(), name.to_string());
                // Creating one writes and syncs files.
                tokio::task::spawn_blocking(move || match state.engine.create_database(&name) {
                    Ok(database) => Ok(database),
                    // Another caller made it meanwhile.
                    Err(e) => state.engine.database(&name).map_err(|_| e.into_db()),
                })
                .await
                .map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??
            }
        };
        Ok(Client::local(Arc::new(Here::new(self.state.clone(), name, Some(database))), config))
    }

    /// A client on no database, for what is about all of them: listing,
    /// creating and dropping databases, restoring, the archive.
    pub fn admin(&self) -> Client {
        Client::local(Arc::new(Here::new(self.state.clone(), "", None)), Config::new("", 0, "", ""))
    }

    /// The names of the databases in the directory.
    pub fn databases(&self) -> Vec<String> {
        self.state.engine.names()
    }

    /// Writes a checkpoint of every database, so that the next opening
    /// has nothing to replay. The files are closed when the last client
    /// made from this has been dropped as well: drop them first.
    ///
    /// Not calling this loses nothing: what was committed is in the log,
    /// and the next opening replays it, as after a crash.
    pub async fn close(mut self) -> DbResult<()> {
        let _ = self.stop.send(true);
        let _ = (&mut self.tidy).await;
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || state.engine.checkpoint_all().map_err(|e| e.into_db())).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?
    }
}

impl Drop for Embedded {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Connections that hold nothing, kept for whoever asks next. They are
/// kept in several lists, and a thread goes to the same one each time:
/// one list for all would be a lock every request of every thread takes.
#[repr(align(64))]
#[derive(Default)]
struct Idle(Mutex<Vec<Box<dyn LocalConn>>>);

const IDLE_LISTS: usize = 16;
/// The most connections one list keeps.
const IDLE_KEPT: usize = 8;

/// The list a thread goes to.
fn near_list() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static NEAR: usize = NEXT.fetch_add(1, Ordering::Relaxed) % IDLE_LISTS;
    }
    NEAR.try_with(|near| *near).unwrap_or(0)
}

/// A database of this process, or none of them, as a client is given it.
struct Here {
    state: Arc<State>,
    name: String,
    database: Option<Arc<Database>>,
    idle: Box<[Idle]>,
    /// The prepared queries that have proved too long to be tried where
    /// they are asked: a bit for each, many to a bit. A query is tried
    /// for a moment on the calling thread and begun again elsewhere if
    /// it is not done; one that is never done in that moment would pay
    /// for the try each time it is run, a quarter of a millisecond for
    /// nothing. A statement marked here goes straight to a session.
    /// (One that shares its bit with such a statement does too, and
    /// loses a little by it: a session costs a short query more than
    /// the calling thread does.) Only read on a query's way: a mark is
    /// set the first time a statement proves long.
    ///
    /// The marks are forgotten every second, and each statement is then
    /// tried once more: a query can be long once without being a long
    /// query (its pages were not in memory yet, the machine was busy),
    /// and one such moment must not cost it the short way for good.
    long: Box<[AtomicU64]>,
    /// The second, counted from the first look, in which the marks were
    /// last forgotten.
    long_since: AtomicU64,
}

/// 4,096 bits.
const LONG_WORDS: usize = 64;

impl Here {
    fn new(state: Arc<State>, name: &str, database: Option<Arc<Database>>) -> Here {
        Here { state, name: name.to_string(), database, idle: (0..IDLE_LISTS).map(|_| Idle::default()).collect(), long: (0..LONG_WORDS).map(|_| AtomicU64::new(0)).collect(), long_since: AtomicU64::new(0) }
    }

    /// Whether the statement with this mark is known to be long, as of
    /// this second.
    fn is_long(&self, (word, bit): (usize, u64)) -> bool {
        if self.long[word].load(Ordering::Relaxed) & bit == 0 {
            return false;
        }
        static FIRST: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let second = FIRST.get_or_init(Instant::now).elapsed().as_secs();
        if self.long_since.swap(second, Ordering::Relaxed) == second {
            return true;
        }
        for word in self.long.iter() {
            word.store(0, Ordering::Relaxed);
        }
        false
    }

    /// Where the mark of the prepared statement `id` is.
    fn mark_of(id: u64) -> (usize, u64) {
        let h = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52;
        ((h >> 6) as usize % LONG_WORDS, 1 << (h & 63))
    }
}

/// A session, as a connection the client holds.
struct Conn(Session);

impl LocalConn for Conn {
    fn call(&mut self, request: Request, timeout: Duration) -> Answer<'_> {
        Box::pin(self.0.local_call(request, timeout))
    }

    fn holds_nothing(&self) -> bool {
        self.0.holds_nothing()
    }

    fn begin_serial(&mut self, lock_wait: Duration) -> Answer<'_> {
        Box::pin(self.0.begin_serial(lock_wait))
    }
}

impl Local for Here {
    fn at_once(&self, request: Request, timeout: Duration) -> Result<DbResult<Response>, Request> {
        let Some(database) = &self.database else { return Err(request) };
        // A statement that is to be logged if slow is timed, described
        // and logged by a session, as every other is.
        if self.state.config.slow_statement.is_some() {
            return Err(request);
        }
        let (query, params, mark): (&Query, &[Value], Option<(usize, u64)>) = match &request {
            Request::Query(query) => (query, &[], None),
            Request::Prepared { id, statement: Some(statement), params } => match &**statement {
                Request::Query(query) => (query, params, Some(Here::mark_of(*id))),
                _ => return Err(request),
            },
            _ => return Err(request),
        };
        // Known to take longer than it is tried for here.
        if mark.is_some_and(|mark| self.is_long(mark)) {
            return Err(request);
        }
        if database.is_retired() {
            return Ok(Err(DbError::new(ErrorCode::Unavailable, format!("database {:?} was dropped or replaced: ask for it again", self.name))));
        }
        // Tried for a moment, as a server tries a read on the thread
        // that received it: this thread may be one that other tasks of
        // the application wait for. A query that proves long is begun
        // again by a session, which moves those tasks elsewhere first.
        let quick = Instant::now() + QUICK;
        if !timeout.is_zero() && timeout <= QUICK {
            return Err(request);
        }
        match database.query_once(None, query, params, Some(quick)).0 {
            Ok(set) => Ok(Ok(Response::Rows { set, more: false })),
            Err(database_engine::error::Error::Db(e)) if e.code == ErrorCode::Timeout => {
                if let Some((word, bit)) = mark {
                    self.long[word].fetch_or(bit, Ordering::Relaxed);
                }
                Err(request)
            }
            Err(e) => Ok(Err(e.into_db())),
        }
    }

    fn connect(&self) -> DbResult<Box<dyn LocalConn>> {
        if let Some(conn) = self.idle[near_list()].0.lock().unwrap().pop() {
            return Ok(conn);
        }
        Ok(Box::new(Conn(Session::local(self.state.clone(), self.name.clone(), self.database.clone()))))
    }

    fn release(&self, conn: Box<dyn LocalConn>) {
        let mut idle = self.idle[near_list()].0.lock().unwrap();
        if idle.len() < IDLE_KEPT {
            idle.push(conn);
        }
    }
}
