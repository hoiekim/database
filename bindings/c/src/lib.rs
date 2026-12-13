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
    guarded(error, ptr::null_mut(), || {
        let path = text(path, "the path")?;
        #[cfg(unix)]
        let path = PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path.to_bytes()));
        #[cfg(not(unix))]
        let path = PathBuf::from(path.to_str().map_err(|_| "the path is not UTF-8".to_string())?);
        let opened = runtime().block_on(hoie_database_frames::Directory::open(path)).map_err(|e| e.to_string())?;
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
        if answer.is_null() || answer_len.is_null() {
            return Err("nowhere to write the answer".into());
        }
        let written = match (frame.is_null(), len) {
            (_, 0) => Vec::new(),
            (true, _) => return Err("the frame is null".into()),
            (false, len) => std::slice::from_raw_parts(frame, len).to_vec(),
        };
        let answering = runtime().spawn(connection.0.call(written));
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
    })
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
