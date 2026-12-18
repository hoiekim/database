//! The WebAssembly module of the npm package `@hoie/database-wasm`:
//! `hoie_database_frames` built for WASI (`wasm32-wasip1`), with functions
//! that JavaScript, or any host of WASI, can call. `lib/index.ts` is what
//! an application imports under Node, on Node's WASI; `lib/browser.ts`
//! what a page imports, which runs the module in a worker on a WASI of
//! the package's own (`lib/wasi.ts`). Each hands these connections to the
//! TypeScript client in place of sockets, as `@hoie/database` hands its
//! own.
//!
//! WebAssembly has one thread, the host's, and the module runs only while
//! the host is in one of its functions. A request is begun with
//! `hoie_db_call`, and taken up with `hoie_db_poll` until it is answered:
//! most are answered in their first poll, and one that waits (for a named
//! lock, or for its turn to write) waits while the host goes on and
//! sends other connections' requests, which may be what it waits for.
//! Between them the module makes the checkpoints and merges that the
//! engine's threads make elsewhere.
//!
//! What is handed over is a number: a directory's, a database's, a
//! connection's or a request's, 0 for none. Bytes go in through memory
//! the host asks for with `hoie_db_alloc`, and come back in the module's
//! out buffer, read with `hoie_db_out_ptr` and `hoie_db_out_len` until the
//! next call. A call that fails returns 0, or for `hoie_db_poll` and
//! `hoie_db_close` a code that is not `OK`, with its reason, UTF-8, in
//! the out buffer.

// Built for anything but WebAssembly, the module is empty: the engine
// there has threads of its own, and `bindings/node` is the package.
#![cfg(target_family = "wasm")]

use std::cell::RefCell;
use std::collections::HashMap;

use std::time::Duration;

use hoie_database_frames::{Connection, Database, Directory, Settings};

/// Answered.
pub const OK: u32 = 0;
/// Failed: the out buffer holds why.
pub const FAILED: u32 = 1;
/// `hoie_db_close` only: the directory closed, but its last checkpoint
/// was refused. The out buffer holds the error's code, four bytes
/// little-endian, then its message.
pub const REFUSED: u32 = 2;
/// `hoie_db_poll` only: the request is not answered yet. Poll it again
/// later: after another request, or after a moment.
pub const PENDING: u32 = 3;

/// How many times the runtime gives its tasks a turn when the host is in
/// the module: enough for a request that waits for nothing to be
/// answered, and for others that were woken to go as far as they can.
const TURNS: usize = 32;

type Answer = std::io::Result<Vec<u8>>;

#[derive(Default)]
struct Held {
    runtime: Option<tokio::runtime::Runtime>,
    next: u32,
    directories: HashMap<u32, Directory>,
    databases: HashMap<u32, Database>,
    connections: HashMap<u32, Connection>,
    calls: HashMap<u32, tokio::task::JoinHandle<Answer>>,
    out: Vec<u8>,
}

impl Held {
    fn id(&mut self) -> u32 {
        // 0 is none; a module would run out of memory long before the
        // numbers came round.
        self.next = self.next.wrapping_add(1).max(1);
        self.next
    }

    fn runtime(&mut self) -> &tokio::runtime::Runtime {
        self.runtime.get_or_insert_with(|| tokio::runtime::Builder::new_current_thread().enable_time().build().expect("a runtime of one thread"))
    }

    fn fail(&mut self, why: impl ToString) -> u32 {
        self.out = why.to_string().into_bytes();
        0
    }
}

thread_local! {
    static HELD: RefCell<Held> = RefCell::default();
}

/// Runs `f` with what the module holds. Never around `block_on`: what
/// is held is borrowed once at a time.
fn held<T>(f: impl FnOnce(&mut Held) -> T) -> T {
    HELD.with(|held| f(&mut held.borrow_mut()))
}

/// Runs `fut` to its end on the module's runtime, taken out of what is
/// held while it runs.
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    let runtime = held(|held| {
        held.runtime();
        held.runtime.take().unwrap()
    });
    let output = runtime.block_on(fut);
    held(|held| held.runtime = Some(runtime));
    output
}

/// The bytes the host put at `ptr`, `len` of them.
///
/// # Safety
/// `ptr` is from `hoie_db_alloc(len)`, or `len` is 0.
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(ptr, len)
    }
}

/// Gives the runtime's tasks their turns, the requests under way among
/// them, then does what every open directory leaves to be done between
/// requests.
fn drive() {
    block_on(async {
        for _ in 0..TURNS {
            // Each yield lets every task that is ready run, and the
            // runtime look at its timers, before this goes on.
            tokio::task::yield_now().await;
            // Nothing more to wait for once every request is answered.
            if held(|held| held.calls.values().all(tokio::task::JoinHandle::is_finished)) {
                break;
            }
        }
    });
    held(|held| {
        for directory in held.directories.values() {
            directory.tend();
        }
    });
}

/// `len` bytes of memory for the host to write into, to be given back
/// with `hoie_db_free`.
#[no_mangle]
pub extern "C" fn hoie_db_alloc(len: usize) -> *mut u8 {
    let mut bytes = std::mem::ManuallyDrop::new(Vec::<u8>::with_capacity(len.max(1)));
    bytes.as_mut_ptr()
}

/// Gives back memory from `hoie_db_alloc(len)`.
///
/// # Safety
/// `ptr` is from `hoie_db_alloc(len)` and not given back already.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_free(ptr: *mut u8, len: usize) {
    drop(Vec::from_raw_parts(ptr, 0, len.max(1)));
}

/// Where the last call's answer, or its reason for failing, is.
#[no_mangle]
pub extern "C" fn hoie_db_out_ptr() -> *const u8 {
    held(|held| held.out.as_ptr())
}

/// How many bytes the last call's answer, or its reason, is.
#[no_mangle]
pub extern "C" fn hoie_db_out_len() -> usize {
    held(|held| held.out.len())
}

/// Opens the data directory at `path`, as the module sees it under WASI,
/// creating it if it is not there, with a server's settings. Its number,
/// or 0.
///
/// # Safety
/// `path` is `path_len` bytes from `hoie_db_alloc`.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_open(path: *const u8, path_len: usize) -> u32 {
    open(bytes(path, path_len), Settings::default())
}

/// The same with settings (see `hoie_database_frames::Settings`): times
/// in milliseconds, a negative `slow_ms` for none, an `archive` of no
/// bytes for none, and the archive's path as the module sees it. Settings
/// that cannot be are refused before anything is opened, with
/// "invalid setting of the directory: " and why.
///
/// # Safety
/// `path` is `path_len` bytes from `hoie_db_alloc`, and `archive`
/// `archive_len` of them.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn hoie_db_open_with(
    path: *const u8,
    path_len: usize,
    cache_mb: f64,
    sync: u32,
    lock_wait_ms: f64,
    slow_ms: f64,
    plan: u32,
    archive: *const u8,
    archive_len: usize,
    archive_every_ms: f64,
    archive_keep_ms: f64,
) -> u32 {
    let archive = match std::str::from_utf8(bytes(archive, archive_len)) {
        Ok("") => None,
        Ok(archive) => Some(archive.into()),
        Err(_) => return held(|held| held.fail("invalid setting of the directory: the archive's path is not UTF-8")),
    };
    let settings = (|| -> Result<Settings, String> {
        if !(cache_mb >= 0.0 && cache_mb.fract() == 0.0 && cache_mb < u64::MAX as f64) {
            return Err(format!("cacheMb is not a whole number of megabytes from 0 up: {cache_mb}"));
        }
        Ok(Settings {
            cache_mb: cache_mb as u64,
            sync: sync != 0,
            lock_wait: millis(lock_wait_ms, "lockWait")?,
            slow_statement: if slow_ms < 0.0 { None } else { Some(millis(slow_ms, "slowStatement")?) },
            plan: plan != 0,
            archive,
            archive_every: millis(archive_every_ms, "archiveEvery")?,
            archive_keep: millis(archive_keep_ms, "archiveKeep")?,
        })
    })();
    match settings {
        Ok(settings) => open(bytes(path, path_len), settings),
        Err(why) => held(|held| held.fail(format!("invalid setting of the directory: {why}"))),
    }
}

/// `ms` milliseconds, or why they are not a time.
fn millis(ms: f64, what: &str) -> Result<Duration, String> {
    Duration::try_from_secs_f64(ms / 1000.0).map_err(|_| format!("{what} is not a number of seconds from 0 up: {}", ms / 1000.0))
}

fn open(path: &[u8], settings: Settings) -> u32 {
    let path = match std::str::from_utf8(path) {
        Ok(path) => path.to_string(),
        Err(_) => return held(|held| held.fail("the path is not UTF-8")),
    };
    match block_on(Directory::open_with(path.into(), &settings)) {
        Ok(directory) => held(|held| {
            let id = held.id();
            held.directories.insert(id, directory);
            id
        }),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => held(|held| held.fail(format!("invalid setting of the directory: {e}"))),
        Err(e) => held(|held| held.fail(e)),
    }
}

/// The database `name` of the directory, created if there is none of
/// that name. A database that cannot be had is still given a number: its
/// connections answer with why. 0 only for a directory there is not.
///
/// # Safety
/// `name` is `name_len` bytes from `hoie_db_alloc`.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_database(directory: u32, name: *const u8, name_len: usize) -> u32 {
    let name = String::from_utf8_lossy(bytes(name, name_len)).into_owned();
    database(directory, Some(name))
}

/// No database: for creating, dropping and listing them.
#[no_mangle]
pub extern "C" fn hoie_db_admin(directory: u32) -> u32 {
    database(directory, None)
}

fn database(directory: u32, name: Option<String>) -> u32 {
    // Taken out while it is waited on, so that nothing is held then.
    let Some(here) = held(|held| held.directories.remove(&directory)) else {
        return held(|held| held.fail("no such directory"));
    };
    let database = block_on(async {
        match &name {
            Some(name) => here.database(name).await,
            None => here.admin().await,
        }
    });
    held(|held| {
        held.directories.insert(directory, here);
        let id = held.id();
        held.databases.insert(id, database);
        id
    })
}

/// Writes a last checkpoint of the directory's databases and makes no
/// more: `OK`, or `REFUSED` with the error in the out buffer, or `FAILED`
/// for a directory there is not. Its databases and connections, and the
/// ones asked of it after this, answer that it was closed. The files are
/// let go of once its number, and every database and connection made
/// from it, have been freed.
#[no_mangle]
pub extern "C" fn hoie_db_close(directory: u32) -> u32 {
    let Some(here) = held(|held| held.directories.remove(&directory)) else {
        held(|held| held.fail("no such directory"));
        return FAILED;
    };
    let closed = block_on(here.close());
    held(|held| held.directories.insert(directory, here));
    match closed {
        Ok(()) => OK,
        Err(refused) => held(|held| {
            let mut out = (refused.code as u32).to_le_bytes().to_vec();
            out.extend_from_slice(refused.message.as_bytes());
            held.out = out;
            REFUSED
        }),
    }
}

/// Lets go of the directory's number. Closed or not, its files are let
/// go of once every database and connection made from it has been freed
/// as well; not closed, its next opening replays its log, as after a
/// crash.
#[no_mangle]
pub extern "C" fn hoie_db_directory_free(directory: u32) {
    held(|held| held.directories.remove(&directory));
}

/// A connection to the database, whose first request is a greeting, as
/// on a server's socket. 0 for a database there is not.
#[no_mangle]
pub extern "C" fn hoie_db_connect(database: u32) -> u32 {
    held(|held| match held.databases.get(&database).map(Database::connect) {
        Some(connection) => {
            let id = held.id();
            held.connections.insert(id, connection);
            id
        }
        None => held.fail("no such database"),
    })
}

/// Makes no more connections to the database: the ones made go on.
#[no_mangle]
pub extern "C" fn hoie_db_database_release(database: u32) {
    held(|held| {
        if let Some(database) = held.databases.get(&database) {
            database.release();
        }
    });
}

/// Lets go of the database's number. Its connections go on.
#[no_mangle]
pub extern "C" fn hoie_db_database_free(database: u32) {
    held(|held| held.databases.remove(&database));
}

/// Begins to answer one whole request frame, its four bytes of length
/// (little-endian) first, as a client writes it to a socket: the
/// request's number, for `hoie_db_poll`, or 0 for a connection there is
/// not.
///
/// # Safety
/// `frame` is `frame_len` bytes from `hoie_db_alloc`.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_call(connection: u32, frame: *const u8, frame_len: usize) -> u32 {
    let written = bytes(frame, frame_len).to_vec();
    let Some(call) = held(|held| held.connections.get(&connection).map(|connection| connection.call(written))) else {
        return held(|held| held.fail("no such connection"));
    };
    held(|held| {
        let call = held.runtime().spawn(call);
        let id = held.id();
        held.calls.insert(id, call);
        id
    })
}

/// Begins a serial transaction on the connection, waiting up to
/// `lock_wait_ms` for the write lock: a request's number, as
/// `hoie_db_call` gives it, whose answer is the frame of `Ok` or of the
/// error, or 0 for a connection there is not.
#[no_mangle]
pub extern "C" fn hoie_db_begin_serial(connection: u32, lock_wait_ms: f64) -> u32 {
    let Ok(lock_wait) = millis(lock_wait_ms, "the lock wait") else {
        return held(|held| held.fail(format!("a lock wait of {lock_wait_ms} ms")));
    };
    let Some(call) = held(|held| held.connections.get(&connection).map(|connection| connection.begin_serial(lock_wait))) else {
        return held(|held| held.fail("no such connection"));
    };
    held(|held| {
        let call = held.runtime().spawn(call);
        let id = held.id();
        held.calls.insert(id, call);
        id
    })
}

/// Takes the requests under way as far as they go, and then says where
/// the request `call` is: `OK` with the frames a server would write back
/// in the out buffer, `FAILED` with why when the connection has ended,
/// or `PENDING`. Once answered, its number is let go of.
#[no_mangle]
pub extern "C" fn hoie_db_poll(call: u32) -> u32 {
    if !held(|held| held.calls.contains_key(&call)) {
        held(|held| held.fail("no such request"));
        return FAILED;
    }
    drive();
    if !held(|held| held.calls[&call].is_finished()) {
        return PENDING;
    }
    let handle = held(|held| held.calls.remove(&call).expect("looked at above"));
    let answer = block_on(handle).unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    held(|held| match answer {
        Ok(answer) => {
            held.out = answer;
            OK
        }
        Err(e) => {
            held.fail(e);
            FAILED
        }
    })
}

/// Ends the connection: its transaction is rolled back and its named
/// locks are let go of, as a server does when a socket closes.
#[no_mangle]
pub extern "C" fn hoie_db_connection_close(connection: u32) {
    held(|held| {
        if let Some(connection) = held.connections.get(&connection) {
            connection.close();
        }
    });
}

/// Ends the connection, if it has not ended, and lets go of its number.
#[no_mangle]
pub extern "C" fn hoie_db_connection_free(connection: u32) {
    if let Some(connection) = held(|held| held.connections.remove(&connection)) {
        connection.close();
    }
}
