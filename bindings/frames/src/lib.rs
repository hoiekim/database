//! The database held in this process, for a client in another language.
//!
//! The TypeScript and Python clients speak the wire protocol
//! (`docs/PROTOCOL.md`) over a socket. Given a `Connection` of this crate
//! in its place, a client writes the same frames and reads the same
//! answers: each frame is decoded into the request it carries and put to
//! a connection of `hoie_database::Embedded`, the one a Rust client of the
//! directory is given, and the responses are encoded back into frames.
//! Nothing above the client's socket changes, and a database that cannot
//! be had is refused as a server refuses it: its connections answer with
//! an error frame, which the client reads as its own `DbError`. The Node
//! and Python modules are this crate, with each language's way of
//! calling it.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hoie_database::{DbError, DbResult, Embedded, ErrorCode, Local, LocalConn, ServerConfig};
use hoie_database_protocol::message::{decode_request, encode_response_onto, Response, MAX_FRAME};
use tokio::sync::RwLock;

fn closed() -> DbError {
    DbError::new(ErrorCode::Unavailable, "the directory was closed: open it again")
}

/// How a directory is opened: what `Embedded::open_with` is given of a
/// server's settings (`docs/OPERATIONS.md`, "The server"), apart from
/// listening, the administrator's password and the limit on an idle
/// transaction, which a directory held in a process has no use for.
/// Each package reads its own way of saying these into this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Memory for cached pages, shared by all the databases, in MB
    /// (`DATABASE_CACHE_MB`).
    pub cache_mb: u64,
    /// Whether a commit waits for the disk. Off, a crash can lose the
    /// last moments of commits (never corrupt them): for tests.
    pub sync: bool,
    /// How long a write that is not in a transaction waits for the
    /// database's write lock.
    pub lock_wait: Duration,
    /// A statement that takes this long or longer is written to the
    /// process's standard error with what it read (`DATABASE_SLOW_MS`).
    /// `None` writes none.
    pub slow_statement: Option<Duration>,
    /// Whether a query that names no way in has one chosen for it
    /// (`DATABASE_PLAN`). Off, it reads its whole table.
    pub plan: bool,
    /// A directory to keep the log in beyond its checkpoints, with bases
    /// of the data files, so that a database can be restored as it stood
    /// at a moment (`DATABASE_ARCHIVE`). `None` keeps none.
    pub archive: Option<PathBuf>,
    /// With an archive: the longest a commit waits before its log file
    /// is copied there; zero leaves it to the ordinary checkpoints
    /// (`DATABASE_ARCHIVE_SECONDS`).
    pub archive_every: Duration,
    /// With an archive: how far back it restores to; zero keeps
    /// everything, for ever (`DATABASE_ARCHIVE_DAYS`).
    pub archive_keep: Duration,
}

/// The longest an archive keeps commits for, short of for ever: what
/// `DATABASE_ARCHIVE_DAYS` takes.
pub const ARCHIVE_KEEP_DAYS: u64 = 36_500;

impl Default for Settings {
    /// A server's defaults, which `Embedded::open` opens with.
    fn default() -> Settings {
        let server = ServerConfig::new("", "");
        Settings {
            cache_mb: (server.cache_bytes >> 20) as u64,
            sync: server.sync,
            lock_wait: server.lock_wait,
            slow_statement: server.slow_statement,
            plan: server.plan,
            archive: server.archive,
            archive_every: server.archive_every,
            archive_keep: server.archive_keep,
        }
    }
}

impl Settings {
    /// The configuration to open `path` with, or why these settings
    /// cannot be: a page cache larger than the machine can address, an
    /// archive with no path or kept longer than `ARCHIVE_KEEP_DAYS`.
    pub fn config(&self, path: PathBuf) -> Result<ServerConfig, String> {
        let cache_bytes = usize::try_from(self.cache_mb).ok().and_then(|mb| mb.checked_mul(1 << 20)).ok_or_else(|| format!("a page cache of {} MB is more than this machine can address", self.cache_mb))?;
        if self.archive.as_ref().is_some_and(|archive| archive.as_os_str().is_empty()) {
            return Err("the archive is an empty path: name a directory, or keep no archive".to_string());
        }
        if self.archive_keep > Duration::from_secs(ARCHIVE_KEEP_DAYS * 24 * 3600) {
            return Err(format!("an archive keeps commits for at most {ARCHIVE_KEEP_DAYS} days, or for ever (zero)"));
        }
        let mut config = ServerConfig::new(path, "");
        config.cache_bytes = cache_bytes;
        config.sync = self.sync;
        config.lock_wait = self.lock_wait;
        config.slow_statement = self.slow_statement;
        config.plan = self.plan;
        config.archive = self.archive.clone();
        config.archive_every = self.archive_every;
        config.archive_keep = self.archive_keep;
        Ok(config)
    }
}

/// A data directory, open in this process.
pub struct Directory(RwLock<Option<Embedded>>);

impl Directory {
    /// Opens the directory at `path` as `Embedded::open` does, from inside
    /// a Tokio runtime of several threads.
    pub async fn open(path: PathBuf) -> std::io::Result<Directory> {
        Ok(Directory(RwLock::new(Some(Embedded::open(path).await?))))
    }

    /// Opens the directory at `path` as `Embedded::open_with` does, with
    /// `settings`. Settings that cannot be are refused as
    /// `InvalidInput`, before anything is opened.
    pub async fn open_with(path: PathBuf, settings: &Settings) -> std::io::Result<Directory> {
        let config = settings.config(path).map_err(|why| std::io::Error::new(std::io::ErrorKind::InvalidInput, why))?;
        Ok(Directory(RwLock::new(Some(Embedded::open_with(config).await?))))
    }

    /// The database `name` as it is now, created if there is none of
    /// that name.
    pub async fn database(&self, name: &str) -> Database {
        let here = self.0.read().await;
        let local = match here.as_ref() {
            Some(here) => here.local(name).await,
            None => Err(closed()),
        };
        Database(Mutex::new(local))
    }

    /// No database: for creating, dropping and listing them.
    pub async fn admin(&self) -> Database {
        let here = self.0.read().await;
        Database(Mutex::new(here.as_ref().map(Embedded::local_admin).ok_or_else(closed)))
    }

    /// `Embedded::tend`: what the engine's threads do elsewhere, done
    /// here between requests, since WebAssembly has no threads.
    #[cfg(target_family = "wasm")]
    pub fn tend(&self) {
        // Only while nobody is opening or closing the directory: then
        // it is tended at the next request.
        if let Ok(here) = self.0.try_read() {
            if let Some(here) = here.as_ref() {
                here.tend();
            }
        }
    }

    /// Writes a last checkpoint, as `Embedded::close` does, and makes no
    /// more databases. The files are let go of once every `Database` and
    /// `Connection` made from this has been let go of as well.
    pub async fn close(&self) -> DbResult<()> {
        match self.0.write().await.take() {
            Some(here) => here.close().await,
            None => Ok(()),
        }
    }
}

/// A database of a directory, or none of them, as it was when it was
/// asked for: if it is dropped, or restored over, its connections are
/// told so, and it is to be asked for again. Or the reason there is no
/// such database, which each of its connections answers with.
pub struct Database(Mutex<DbResult<Arc<dyn Local>>>);

impl Database {
    /// A connection, whose first request is a greeting (`Request::Hello`),
    /// as on a server's socket.
    pub fn connect(&self) -> Connection {
        let slot = match &*self.0.lock().unwrap() {
            Ok(local) => local.connect().map_or_else(Slot::Refused, Slot::Idle),
            Err(refused) => Slot::Refused(refused.clone()),
        };
        Connection(Arc::new(Mutex::new(slot)))
    }

    /// Makes no more connections: the ones asked for after this are
    /// refused. The ones made go on until they close.
    pub fn release(&self) {
        *self.0.lock().unwrap() = Err(closed());
    }
}

/// What a connection is asked, answered as frames.
type Asked<'c> = Pin<Box<dyn Future<Output = std::io::Result<Vec<u8>>> + Send + 'c>>;

enum Slot {
    Idle(Box<dyn LocalConn>),
    /// A request is being answered: the connection is with its answer.
    Busy,
    /// Every request is answered with this.
    Refused(DbError),
    Closed,
}

/// One connection to a database of the directory.
#[derive(Clone)]
pub struct Connection(Arc<Mutex<Slot>>);

impl Connection {
    /// Answers `written`, a request as a client writes it to a socket: a
    /// frame after its four bytes of length. The answer is what a server
    /// writes back, one frame or several, each after its length. An
    /// `Err` is the connection's end, as a socket's error is.
    ///
    /// The future owns what it needs, so that it can be run to its end
    /// apart from whoever asked: a connection whose answer was not waited
    /// for is of no further use, and is closed.
    pub fn call(&self, written: Vec<u8>) -> impl Future<Output = std::io::Result<Vec<u8>>> + Send + 'static {
        self.with(move |conn| Box::pin(async move { answer(conn, &written).await }))
    }

    /// Takes the connection for `ask`, and gives it back once its answer
    /// is in: the frames of `call`, and of `begin_serial`.
    fn with<A>(&self, ask: A) -> impl Future<Output = std::io::Result<Vec<u8>>> + Send + 'static
    where
        A: for<'c> FnOnce(&'c mut dyn LocalConn) -> Asked<'c> + Send + 'static,
    {
        let slot = self.0.clone();
        async move {
            let mut conn = {
                let mut slot = slot.lock().unwrap();
                match std::mem::replace(&mut *slot, Slot::Busy) {
                    Slot::Idle(conn) => conn,
                    other => {
                        let answer = match &other {
                            Slot::Refused(refused) => frames(&[Response::Error(refused.clone())]),
                            Slot::Busy => Err(std::io::Error::other("a request is already being answered on this connection")),
                            _ => Err(std::io::Error::other("the connection was closed")),
                        };
                        *slot = other;
                        return answer;
                    }
                }
            };
            let answer = ask(&mut *conn).await;
            let mut slot = slot.lock().unwrap();
            // Closed while it was answering: the connection ends here.
            if matches!(*slot, Slot::Busy) {
                *slot = Slot::Idle(conn);
            }
            answer
        }
    }

    /// Begins a serial transaction on the connection, as the Rust
    /// client's `serial` does on a database in its process: a writer that
    /// reads the newest commit whether or not it is on disk yet, and whose
    /// commit or rollback is answered only once everything it read is.
    /// `lock_wait` is how long to wait for the write lock. The answer is
    /// what a server would write back to a request that began it: the
    /// frame of `Ok`, or of the error; `call` then takes the
    /// transaction's statements, its commit and its rollback, as frames.
    /// An `Err` is the connection's end, as in `call`.
    pub fn begin_serial(&self, lock_wait: Duration) -> impl Future<Output = std::io::Result<Vec<u8>>> + Send + 'static {
        self.with(move |conn| {
            Box::pin(async move {
                let responses = conn.begin_serial(lock_wait).await.unwrap_or_else(|e| vec![Response::Error(e)]);
                frames(&responses)
            })
        })
    }

    /// Ends the connection, at once or after the request it is
    /// answering: its transaction is rolled back and its named locks are
    /// let go of, as a server does when a socket closes.
    pub fn close(&self) {
        *self.0.lock().unwrap() = Slot::Closed;
    }
}

async fn answer(conn: &mut dyn LocalConn, written: &[u8]) -> std::io::Result<Vec<u8>> {
    let frame = match written.split_first_chunk::<4>() {
        Some((len, frame)) if u32::from_le_bytes(*len) as usize == frame.len() && frame.len() <= MAX_FRAME => frame,
        _ => return Err(std::io::Error::other("a request that is not one whole frame")),
    };
    let responses = match decode_request(frame) {
        Ok((request, timeout_ms)) => conn.call(Box::new(request), Duration::from_millis(timeout_ms)).await.unwrap_or_else(|e| vec![Response::Error(e)]),
        Err(e) => vec![Response::Error(e)],
    };
    frames(&responses)
}

/// The responses as a server writes them: each frame after its length.
fn frames(responses: &[Response]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for response in responses {
        let at = out.len();
        out.extend_from_slice(&[0; 4]);
        out = encode_response_onto(out, response);
        let len = u32::try_from(out.len() - at - 4).map_err(|_| std::io::Error::other("an answer too large for a frame"))?;
        out[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoie_database_protocol::message::{decode_response, encode_request, Admin, Ddl, Request, PROTOCOL_VERSION};
    use hoie_database_protocol::query::Insert;
    use hoie_database_protocol::schema::{ColumnDef, TableDef};
    use hoie_database_protocol::value::Type;

    /// A directory of the test's own, removed when it ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path = std::env::temp_dir().join(format!("hoie-database-frames-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The responses of `answer`, as a client reads them.
    fn responses(answer: &[u8]) -> Vec<Response> {
        let mut out = Vec::new();
        let mut rest = answer;
        while let Some((len, after)) = rest.split_first_chunk::<4>() {
            let len = u32::from_le_bytes(*len) as usize;
            out.push(decode_response(&after[..len]).unwrap());
            rest = &after[len..];
        }
        out
    }

    async fn ask(connection: &Connection, request: Request) -> Vec<Response> {
        let payload = encode_request(&request, 0);
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&payload);
        responses(&connection.call(frame).await.unwrap())
    }

    async fn greeted(database: &Database, name: &str) -> Connection {
        let connection = database.connect();
        let hello = ask(&connection, Request::Hello { version: PROTOCOL_VERSION, database: name.to_string(), password: String::new(), client: String::new() }).await;
        assert!(matches!(hello[..], [Response::Hello { .. }]), "{hello:?}");
        connection
    }

    fn text(responses: &[Response]) -> String {
        match responses {
            [Response::Text(text)] => text.clone(),
            other => panic!("not a text: {other:?}"),
        }
    }

    /// The number in `report` right before `after`, on the line that
    /// begins with `line`.
    fn number_before(report: &str, line: &str, after: &str) -> u64 {
        let line = report.lines().find(|l| l.starts_with(line)).unwrap_or_else(|| panic!("no line {line:?} in {report}"));
        let at = line.find(after).unwrap_or_else(|| panic!("no {after:?} in {line}"));
        line[..at].trim_end().rsplit([' ', ',']).next().unwrap().parse().unwrap()
    }

    #[test]
    fn the_settings_are_a_server_s_until_changed() {
        let server = ServerConfig::new("/d", "");
        let config = Settings::default().config("/d".into()).unwrap();
        assert_eq!((config.cache_bytes, config.sync, config.lock_wait, config.slow_statement, config.plan), (server.cache_bytes, server.sync, server.lock_wait, server.slow_statement, server.plan));
        assert_eq!((config.archive, config.archive_every, config.archive_keep), (server.archive, server.archive_every, server.archive_keep));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_that_cannot_be_are_refused_before_anything_is_opened() {
        let scratch = Scratch::new("refused");
        let longest = Duration::from_secs(ARCHIVE_KEEP_DAYS * 24 * 3600);
        for (settings, why) in [
            (Settings { cache_mb: u64::MAX, ..Settings::default() }, "more than this machine can address"),
            (Settings { archive: Some(PathBuf::new()), ..Settings::default() }, "an empty path"),
            (Settings { archive: Some(scratch.0.join("archive")), archive_keep: longest + Duration::from_millis(1), ..Settings::default() }, "at most 36500 days"),
        ] {
            let refused = Directory::open_with(scratch.0.join("data"), &settings).await.err().expect("settings that cannot be were taken");
            assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput);
            assert!(refused.to_string().contains(why), "{refused}");
            assert!(!scratch.0.exists(), "a directory was made for settings that were refused");
        }
        // The longest there is is taken.
        let settings = Settings { archive: Some(scratch.0.join("archive")), archive_keep: longest, ..Settings::default() };
        Directory::open_with(scratch.0.join("data"), &settings).await.unwrap().close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_directory_is_opened_as_its_settings_say() {
        let scratch = Scratch::new("settings");
        for (sync, cache_mb) in [(false, 3), (true, 5)] {
            let data = scratch.0.join(format!("data-{sync}"));
            let archive = scratch.0.join(format!("archive-{sync}"));
            let settings = Settings { cache_mb, sync, archive: Some(archive.clone()), ..Settings::default() };
            let here = Directory::open_with(data, &settings).await.unwrap();
            let shop = greeted(&here.database("shop").await, "shop").await;
            let table = TableDef::new("items").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]);
            assert_eq!(ask(&shop, Request::Ddl(Ddl::CreateTable { def: table, if_not_exists: false })).await, [Response::Ok]);
            let syncs = |report: &str| number_before(report, "database shop:", "syncs of the log");
            let before = syncs(&text(&ask(&shop, Request::Admin(Admin::Stats)).await));
            for id in 0..5 {
                assert!(matches!(ask(&shop, Request::Insert(Insert::into("items").columns(["id"]).values([id]))).await[..], [Response::Rows { .. }]));
            }
            let report = text(&ask(&shop, Request::Admin(Admin::Stats)).await);
            assert_eq!(number_before(&report, "cache:", "pages"), cache_mb * (1 << 20) / 8192, "{report}");
            // Each commit is synced, or none is.
            let synced = syncs(&report) - before;
            assert_eq!(synced >= 5, sync, "{synced} syncs of the log for five commits, where commits are synced: {sync}");
            assert_eq!(synced == 0, !sync, "{synced} syncs of the log for five commits, where commits are synced: {sync}");
            assert!(report.lines().any(|line| line.starts_with("archive of shop:")), "no archive in {report}");
            drop(shop);
            here.close().await.unwrap();
            // The archive is the directory named.
            assert!(std::fs::read_dir(&archive).unwrap().next().is_some(), "nothing was archived in {}", archive.display());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_serial_transaction_is_begun_on_a_connection_and_ended_by_its_frames() {
        let scratch = Scratch::new("serial");
        let here = Directory::open(scratch.0.clone()).await.unwrap();
        let database = here.database("shop").await;
        let shop = greeted(&database, "shop").await;
        let table = TableDef::new("items").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]);
        assert_eq!(ask(&shop, Request::Ddl(Ddl::CreateTable { def: table, if_not_exists: false })).await, [Response::Ok]);

        let wait = Duration::from_secs(5);
        assert_eq!(responses(&shop.begin_serial(wait).await.unwrap()), [Response::Ok]);
        // It is a transaction, open: a second is refused, and what it
        // writes is seen by nobody else until it commits.
        assert!(matches!(responses(&shop.begin_serial(wait).await.unwrap())[..], [Response::Error(_)]));
        assert!(matches!(ask(&shop, Request::Insert(Insert::into("items").columns(["id"]).values([1]))).await[..], [Response::Rows { .. }]));
        let other = greeted(&database, "shop").await;
        let count = |answer: Vec<Response>| match &answer[..] {
            [Response::Rows { set, .. }] => set.rows.len(),
            other => panic!("not rows: {other:?}"),
        };
        let all = || Request::Query(hoie_database_protocol::query::Query::table("items").whole());
        assert_eq!(count(ask(&other, all()).await), 0);
        assert_eq!(ask(&shop, Request::Commit).await, [Response::Ok]);
        assert_eq!(count(ask(&other, all()).await), 1);
        // And one rolled back leaves nothing.
        assert_eq!(responses(&shop.begin_serial(wait).await.unwrap()), [Response::Ok]);
        assert!(matches!(ask(&shop, Request::Insert(Insert::into("items").columns(["id"]).values([2]))).await[..], [Response::Rows { .. }]));
        assert_eq!(ask(&shop, Request::Rollback).await, [Response::Ok]);
        assert_eq!(count(ask(&other, all()).await), 1);

        // A database there is not is refused as its requests are.
        here.close().await.unwrap();
        let gone = here.database("shop").await.connect();
        assert!(matches!(&responses(&gone.begin_serial(wait).await.unwrap())[..], [Response::Error(e)] if e.code == ErrorCode::Unavailable));
        // A closed connection is the connection's end.
        shop.close();
        assert!(shop.begin_serial(wait).await.is_err());
    }
}
