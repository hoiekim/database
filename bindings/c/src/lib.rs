//! The library `hoie_database_embedded`: `hoie_database_frames` for C, and
//! for every language that calls C. `include/hoie_database.h` declares
//! it; the clients in Go, C#, Swift and C++ hand its connections to
//! themselves in place of sockets, as the Node and Python modules do.
//!
//! Each call blocks the thread that made it until its answer is in. The
//! work runs on a Tokio runtime of the library's own, so a caller needs
//! none, and may call from any number of threads.
//!
//! Every function takes what it is given as C gives it: a handle made by
//! this library, or null, and text that ends with a zero byte. A handle
//! is the caller's to free once, with the function named for it; until
//! then it may be used from any thread. A function that can fail returns
//! a status and, if `error` is not null, writes there a message the
//! caller frees with `hoie_db_string_free`.

use std::ffi::{c_char, c_int, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::runtime::Runtime;

/// The call did what it was asked.
pub const HOIE_DB_OK: c_int = 0;
/// The call failed: `error` says why.
pub const HOIE_DB_FAILED: c_int = 1;
/// No answer came within the time the caller gave.
pub const HOIE_DB_TIMED_OUT: c_int = 2;
/// The directory could not write its last checkpoint: `code` is the
/// error's code, as the wire protocol numbers it.
pub const HOIE_DB_REFUSED: c_int = 3;

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("hoie-database").build().expect("the runtime starts"))
}

/// A data directory, open in this process.
pub struct HoieDbDirectory(hoie_database_frames::Directory);
/// A database of a directory, or none of them, as it was when asked for.
pub struct HoieDbDatabase(hoie_database_frames::Database);
/// One connection to a database of a directory.
pub struct HoieDbConnection(hoie_database_frames::Connection);

/// Writes `text` where `out` points, if it points anywhere. A zero byte
/// in it, which C text cannot hold, is written as U+FFFD.
unsafe fn tell(out: *mut *mut c_char, text: &str) {
    if !out.is_null() {
        let text = CString::new(text.replace('\0', "\u{FFFD}")).expect("no zero byte is left");
        *out = text.into_raw();
    }
}

/// Runs `f`, and a panic in it as a failure: a panic must not unwind into
/// the caller's frames, which are not Rust's.
unsafe fn guarded<T>(error: *mut *mut c_char, failed: T, f: impl FnOnce() -> Result<T, String>) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(done)) => done,
        Ok(Err(why)) => {
            tell(error, &why);
            failed
        }
        Err(_) => {
            tell(error, "the library failed inside: this is a bug");
            failed
        }
    }
}

unsafe fn text<'a>(given: *const c_char, what: &str) -> Result<&'a CStr, String> {
    if given.is_null() {
        return Err(format!("{what} is null"));
    }
    Ok(CStr::from_ptr(given))
}

/// The path C gives as text: its bytes, where paths are bytes.
fn path_of(given: &CStr, what: &str) -> Result<PathBuf, String> {
    #[cfg(unix)]
    {
        let _ = what;
        Ok(PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(given.to_bytes())))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(given.to_str().map_err(|_| format!("{what} is not UTF-8"))?))
    }
}

/// Opens the data directory at `path`, creating it if it is not there
/// and recovering each database, as a server does when it starts. One
/// process has a directory at a time. Null if it cannot be opened.
///
/// # Safety
///
/// `path` is null or text that ends with a zero byte; `error` is null or
/// points to where a message may be written.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_open(path: *const c_char, error: *mut *mut c_char) -> *mut HoieDbDirectory {
    hoie_db_open_with(path, ptr::null(), error)
}

/// How a directory is opened, as a server's settings say it
/// (`docs/OPERATIONS.md`): its `size` set by the caller, filled with a
/// server's defaults by `hoie_db_settings_default`, then changed where the
/// caller likes.
///
/// Fields are only ever added at the end. A caller built with fewer than
/// this library has is read for those it has, the rest being a server's
/// defaults; one built with more is read for this library's alone.
#[repr(C)]
pub struct HoieDbSettings {
    /// `sizeof(HoieDbSettings)` as the caller was built with it, set by
    /// the caller: the library writes and reads no byte past it.
    pub size: usize,
    /// Memory for cached pages, shared by every database, in MB.
    pub cache_mb: u64,
    /// Nonzero: a commit waits for the disk. Zero is for tests: a crash
    /// can then lose the last moments of commits, never corrupt them.
    pub sync: c_int,
    /// How long a write that is not in a transaction waits for the
    /// database's write lock, in milliseconds.
    pub lock_wait_ms: u64,
    /// A statement that takes this many milliseconds or more is written
    /// to standard error with what it read; negative writes none.
    pub slow_ms: i64,
    /// Nonzero: a query that names no way in has one chosen for it.
    /// Zero: it reads its whole table.
    pub plan: c_int,
    /// A directory to keep the log in beyond its checkpoints, so that a
    /// database can be restored as it stood at a moment; null keeps none.
    pub archive: *const c_char,
    /// With an archive: the longest a commit waits before its log file
    /// is copied there, in milliseconds; 0 leaves it to the ordinary
    /// checkpoints.
    pub archive_every_ms: u64,
    /// With an archive: how far back it restores to, in milliseconds;
    /// 0 keeps everything, for ever. At most 36500 days.
    pub archive_keep_ms: u64,
}

/// The size of the settings of the library's first version, which every
/// caller's are at least: they end with `archive_keep_ms`, whatever is
/// added after it.
const FIRST_SETTINGS_SIZE: usize = std::mem::offset_of!(HoieDbSettings, archive_keep_ms) + std::mem::size_of::<u64>();

/// A server's defaults, as `HoieDbSettings` of `size` bytes: the bytes
/// between the fields are zeros.
fn defaults(size: usize) -> HoieDbSettings {
    let given = hoie_database_frames::Settings::default();
    let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    // SAFETY: every field is a number or a pointer, for which zeros are a
    // value; then each is written.
    let mut settings: HoieDbSettings = unsafe { std::mem::zeroed() };
    settings.size = size;
    settings.cache_mb = given.cache_mb;
    settings.sync = c_int::from(given.sync);
    settings.lock_wait_ms = millis(given.lock_wait);
    settings.slow_ms = given.slow_statement.map_or(-1, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    settings.plan = c_int::from(given.plan);
    settings.archive = ptr::null();
    settings.archive_every_ms = millis(given.archive_every);
    settings.archive_keep_ms = millis(given.archive_keep);
    settings
}

/// The caller's `size` of the settings at `settings`, or why it cannot be.
///
/// # Safety
///
/// `settings` points to at least a `size_t`.
unsafe fn size_of_settings(settings: *const HoieDbSettings) -> Result<usize, String> {
    let size = ptr::addr_of!((*settings).size).read_unaligned();
    if size < FIRST_SETTINGS_SIZE {
        return Err(format!("the settings are {size} bytes, fewer than any version of them has ({FIRST_SETTINGS_SIZE}): set size to sizeof(HoieDbSettings) before hoie_db_settings_default"));
    }
    Ok(size)
}

/// Fills the caller's `settings` with a server's defaults, which
/// `hoie_db_open` opens with: a 32 MB page cache, every commit synced, 30
/// seconds' wait for the write lock, no statement logged, queries
/// planned, no archive. Only the fields within the caller's `size`, which
/// it keeps, are written. `HOIE_DB_FAILED`, with nothing written, if
/// `settings` is null or its `size` is less than any version of them has.
///
/// # Safety
///
/// `settings` is null or points to `size` bytes, `size` being its first
/// field.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_settings_default(settings: *mut HoieDbSettings) -> c_int {
    if settings.is_null() {
        return HOIE_DB_FAILED;
    }
    let Ok(size) = size_of_settings(settings) else {
        return HOIE_DB_FAILED;
    };
    let filled = defaults(size);
    let len = size.min(std::mem::size_of::<HoieDbSettings>());
    ptr::copy_nonoverlapping(ptr::addr_of!(filled).cast::<u8>(), settings.cast::<u8>(), len);
    HOIE_DB_OK
}

/// The settings C gives, as the frames' crate has them: what is past the
/// caller's `size` is a server's default.
///
/// # Safety
///
/// `given` points to `size` bytes, `size` being its first field.
unsafe fn settings_of(given: *const HoieDbSettings) -> Result<hoie_database_frames::Settings, String> {
    let size = size_of_settings(given)?;
    let mut read = defaults(size);
    let len = size.min(std::mem::size_of::<HoieDbSettings>());
    ptr::copy_nonoverlapping(given.cast::<u8>(), ptr::addr_of_mut!(read).cast::<u8>(), len);
    let archive = match read.archive.is_null() {
        true => None,
        false => Some(path_of(CStr::from_ptr(read.archive), "the archive's path")?),
    };
    Ok(hoie_database_frames::Settings {
        cache_mb: read.cache_mb,
        sync: read.sync != 0,
        lock_wait: Duration::from_millis(read.lock_wait_ms),
        slow_statement: u64::try_from(read.slow_ms).ok().map(Duration::from_millis),
        plan: read.plan != 0,
        archive,
        archive_every: Duration::from_millis(read.archive_every_ms),
        archive_keep: Duration::from_millis(read.archive_keep_ms),
    })
}

/// Opens the data directory at `path` as `hoie_db_open` does, with
/// `settings` (null: a server's defaults). Settings that cannot be, such
/// as an archive kept longer than 36500 days, are refused before anything
/// is opened, with a message that begins "invalid setting of the
/// directory: ". Null if it cannot be opened.
///
/// # Safety
///
/// `path` is null or text that ends with a zero byte; `settings` is null
/// or points to `size` bytes of settings, `size` being its first field,
/// whose `archive` is null or text that ends with a zero byte; `error` is null
/// or points to where a message may be written.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_open_with(path: *const c_char, settings: *const HoieDbSettings, error: *mut *mut c_char) -> *mut HoieDbDirectory {
    guarded(error, ptr::null_mut(), || {
        let path = path_of(text(path, "the path")?, "the path")?;
        let settings = match settings.is_null() {
            false => settings_of(settings),
            true => Ok(hoie_database_frames::Settings::default()),
        };
        let settings = settings.and_then(|settings| settings.config(path.clone()).map(|_| settings)).map_err(|why| format!("invalid setting of the directory: {why}"))?;
        let opened = runtime().block_on(hoie_database_frames::Directory::open_with(path, &settings)).map_err(|e| e.to_string())?;
        Ok(Box::into_raw(Box::new(HoieDbDirectory(opened))))
    })
}

/// The database `name` of the directory, created if there is none of
/// that name. A database that cannot be had is still a handle: each of
/// its connections answers with the reason, as a server's error. Null
/// only if `directory` or `name` is.
///
/// # Safety
///
/// `directory` is null or a handle of `hoie_db_open` not yet freed;
/// `name` is null or text that ends with a zero byte.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_database(directory: *const HoieDbDirectory, name: *const c_char, error: *mut *mut c_char) -> *mut HoieDbDatabase {
    guarded(error, ptr::null_mut(), || {
        let directory = directory.as_ref().ok_or("the directory is null")?;
        let name = text(name, "the name")?.to_str().map_err(|_| "the name is not UTF-8".to_string())?;
        Ok(Box::into_raw(Box::new(HoieDbDatabase(runtime().block_on(directory.0.database(name))))))
    })
}

/// No database: for creating, dropping and listing them, and restoring.
/// Null only if `directory` is.
///
/// # Safety
///
/// `directory` is null or a handle of `hoie_db_open` not yet freed.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_admin(directory: *const HoieDbDirectory, error: *mut *mut c_char) -> *mut HoieDbDatabase {
    guarded(error, ptr::null_mut(), || {
        let directory = directory.as_ref().ok_or("the directory is null")?;
        Ok(Box::into_raw(Box::new(HoieDbDatabase(runtime().block_on(directory.0.admin())))))
    })
}

/// Writes a checkpoint of every database, so that the next opening has
/// nothing to replay, and makes no more databases. `HOIE_DB_REFUSED`, with
/// the error's code in `code`, if the checkpoint could not be written.
/// The files are let go of once every handle made from the directory has
/// been freed.
///
/// # Safety
///
/// `directory` is null or a handle of `hoie_db_open` not yet freed; `code`
/// and `error` are each null or point to where a value may be written.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_close(directory: *const HoieDbDirectory, code: *mut u8, error: *mut *mut c_char) -> c_int {
    guarded(error, HOIE_DB_FAILED, || {
        let directory = directory.as_ref().ok_or("the directory is null")?;
        match runtime().block_on(directory.0.close()) {
            Ok(()) => Ok(HOIE_DB_OK),
            Err(refused) => {
                if !code.is_null() {
                    *code = refused.code as u8;
                }
                tell(error, &refused.message);
                Ok(HOIE_DB_REFUSED)
            }
        }
    })
}

/// Frees a directory. It does not close it: what was committed is in the
/// log, and the next opening replays it.
///
/// # Safety
///
/// `directory` is null or a handle of `hoie_db_open` not yet freed, and is
/// not used again.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_directory_free(directory: *mut HoieDbDirectory) {
    if !directory.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(directory))));
    }
}

/// A connection to the database, whose first request is a greeting, as
/// on a server's socket. Null only if `database` is.
///
/// # Safety
///
/// `database` is null or a handle of `hoie_db_database` or `hoie_db_admin`
/// not yet freed.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_connect(database: *const HoieDbDatabase) -> *mut HoieDbConnection {
    match database.as_ref() {
        Some(database) => catch_unwind(AssertUnwindSafe(|| Box::into_raw(Box::new(HoieDbConnection(database.0.connect()))))).unwrap_or(ptr::null_mut()),
        None => ptr::null_mut(),
    }
}

/// Makes no more connections: the ones asked for after this are refused.
/// The ones made go on until they close.
///
/// # Safety
///
/// `database` is null or a handle of `hoie_db_database` or `hoie_db_admin`
/// not yet freed.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_database_release(database: *const HoieDbDatabase) {
    if let Some(database) = database.as_ref() {
        let _ = catch_unwind(AssertUnwindSafe(|| database.0.release()));
    }
}

/// Frees a database. Its connections go on.
///
/// # Safety
///
/// `database` is null or a handle of `hoie_db_database` or `hoie_db_admin`
/// not yet freed, and is not used again.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_database_free(database: *mut HoieDbDatabase) {
    if !database.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(database))));
    }
}

/// Answers a request as a client writes it to a socket, `len` bytes from
/// `frame`: one whole frame, its four bytes of length (little-endian)
/// first. The answer is what
/// a server writes back, one frame or several, each after its length: it
/// is written to `answer` and `answer_len`, and freed with
/// `hoie_db_bytes_free`. `HOIE_DB_FAILED` is the connection's end, as a
/// socket's error is.
///
/// `timeout_ms` is how long to wait, 0 for as long as it takes. Past it
/// the call returns `HOIE_DB_TIMED_OUT`: the request goes on to its end,
/// and the connection is of no further use, as a socket whose answer was
/// not read is not.
///
/// # Safety
///
/// `connection` is null or a handle of `hoie_db_connect` not yet freed;
/// `frame` points to `len` bytes, or is null when `len` is 0; `answer`,
/// `answer_len` and `error` are each null or point to where a value may
/// be written.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_call(
    connection: *const HoieDbConnection,
    frame: *const u8,
    len: usize,
    timeout_ms: u64,
    answer: *mut *mut u8,
    answer_len: *mut usize,
    error: *mut *mut c_char,
) -> c_int {
    guarded(error, HOIE_DB_FAILED, || {
        let connection = connection.as_ref().ok_or("the connection is null")?;
        let written = match (frame.is_null(), len) {
            (_, 0) => Vec::new(),
            (true, _) => return Err("the frame is null".into()),
            (false, len) => std::slice::from_raw_parts(frame, len).to_vec(),
        };
        answered(connection, connection.0.call(written), timeout_ms, answer, answer_len, error)
    })
}

/// Begins a serial transaction on the connection: a writer that reads the
/// newest commit whether or not it is on disk yet, and whose commit or
/// rollback is answered only once everything it read is. What a client
/// that has a `serial` method does on a connection of this library, where
/// over a socket it begins an exclusive transaction: see `serial` in the
/// Rust client. The connection must have been greeted, and hold no
/// transaction.
///
/// `lock_wait_ms` is how long to wait for the database's write lock. The
/// answer is what a server would write back to a request that began the
/// transaction, as `hoie_db_call` gives it: the frame of `Ok`, or of the
/// error. The transaction's statements, its commit and its rollback are
/// then sent with `hoie_db_call`. `timeout_ms` and every status are as in
/// `hoie_db_call`.
///
/// # Safety
///
/// As `hoie_db_call`'s, without the frame.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_begin_serial(
    connection: *const HoieDbConnection,
    lock_wait_ms: u64,
    timeout_ms: u64,
    answer: *mut *mut u8,
    answer_len: *mut usize,
    error: *mut *mut c_char,
) -> c_int {
    guarded(error, HOIE_DB_FAILED, || {
        let connection = connection.as_ref().ok_or("the connection is null")?;
        answered(connection, connection.0.begin_serial(Duration::from_millis(lock_wait_ms)), timeout_ms, answer, answer_len, error)
    })
}

/// Waits for `answering`, a request of `connection`, up to `timeout_ms`
/// (0: as long as it takes), and writes its answer where `hoie_db_call`
/// does.
unsafe fn answered(
    connection: &HoieDbConnection,
    answering: impl std::future::Future<Output = std::io::Result<Vec<u8>>> + Send + 'static,
    timeout_ms: u64,
    answer: *mut *mut u8,
    answer_len: *mut usize,
    error: *mut *mut c_char,
) -> Result<c_int, String> {
    if answer.is_null() || answer_len.is_null() {
        return Err("nowhere to write the answer".into());
    }
    let answering = runtime().spawn(answering);
    let answered = runtime().block_on(async {
        match timeout_ms {
            0 => Some(answering.await),
            ms => tokio::time::timeout(Duration::from_millis(ms), answering).await.ok(),
        }
    });
    match answered {
        None => {
            connection.0.close();
            tell(error, "no answer in time");
            Ok(HOIE_DB_TIMED_OUT)
        }
        Some(Err(failed)) => Err(failed.to_string()),
        Some(Ok(Err(e))) => Err(e.to_string()),
        Some(Ok(Ok(bytes))) => {
            let bytes = bytes.into_boxed_slice();
            *answer_len = bytes.len();
            *answer = Box::into_raw(bytes).cast::<u8>();
            Ok(HOIE_DB_OK)
        }
    }
}

/// Ends the connection, at once or after the request it is answering:
/// its transaction is rolled back and its named locks are let go of, as a
/// server does when a socket closes.
///
/// # Safety
///
/// `connection` is null or a handle of `hoie_db_connect` not yet freed.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_connection_close(connection: *const HoieDbConnection) {
    if let Some(connection) = connection.as_ref() {
        let _ = catch_unwind(AssertUnwindSafe(|| connection.0.close()));
    }
}

/// Frees a connection, and closes it.
///
/// # Safety
///
/// `connection` is null or a handle of `hoie_db_connect` not yet freed, and
/// is not used again.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_connection_free(connection: *mut HoieDbConnection) {
    if !connection.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let connection = Box::from_raw(connection);
            connection.0.close();
        }));
    }
}

/// Frees an answer of `hoie_db_call`.
///
/// # Safety
///
/// `bytes` is null or an answer of `hoie_db_call` not yet freed, and `len`
/// is the length written with it.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_bytes_free(bytes: *mut u8, len: usize) {
    if !bytes.is_null() {
        drop(Box::from_raw(ptr::slice_from_raw_parts_mut(bytes, len)));
    }
}

/// Frees a message this library wrote.
///
/// # Safety
///
/// `text` is null or a message this library wrote, not yet freed.
#[no_mangle]
pub unsafe extern "C" fn hoie_db_string_free(text: *mut c_char) {
    if !text.is_null() {
        drop(CString::from_raw(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn taken(message: *mut c_char) -> String {
        let text = CStr::from_ptr(message).to_string_lossy().into_owned();
        hoie_db_string_free(message);
        text
    }

    #[test]
    fn a_handle_that_is_null_is_refused_and_not_followed() {
        unsafe {
            let mut error = ptr::null_mut();
            assert!(hoie_db_open(ptr::null(), &mut error).is_null());
            assert_eq!(taken(error), "the path is null");
            assert!(hoie_db_database(ptr::null(), c"shop".as_ptr(), &mut error).is_null());
            assert_eq!(taken(error), "the directory is null");
            assert!(hoie_db_connect(ptr::null()).is_null());
            let (mut answer, mut len) = (ptr::null_mut(), 0);
            assert_eq!(hoie_db_call(ptr::null(), ptr::null(), 0, 0, &mut answer, &mut len, &mut error), HOIE_DB_FAILED);
            assert_eq!(taken(error), "the connection is null");
            assert!(answer.is_null());
            // Freeing null is nothing.
            hoie_db_directory_free(ptr::null_mut());
            hoie_db_database_free(ptr::null_mut());
            hoie_db_connection_free(ptr::null_mut());
            hoie_db_bytes_free(ptr::null_mut(), 0);
            hoie_db_string_free(ptr::null_mut());
        }
    }
}
