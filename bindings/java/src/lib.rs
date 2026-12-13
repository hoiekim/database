//! The native library of the Maven package `io.github.hoiekim:database`:
//! `hoie_database_frames` for Java, through the Java Native Interface. The
//! class `io.github.hoiekim.database.Native` declares these functions;
//! `io.github.hoiekim.database.Embedded` is what an application uses, and
//! it hands these connections to the Java client in place of sockets.
//!
//! The client is synchronous, so each call here blocks its thread until
//! the answer is in: the work runs on a Tokio runtime of the library's own.
//!
//! A directory, a database and a connection are each handed to Java as a
//! `jlong`, the address of a box this library made. Java frees each one
//! exactly once, when nothing in Java can use it any more, and calls
//! nothing on it after that; until then every function here may be called
//! on it from any thread at once, as the types of `hoie_database_frames`
//! allow.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use hoie_database_frames::{Connection, Database, Directory};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JByteArray, JClass, JString};
use jni::strings::{JNIStr, JNIString};
use jni::sys::jlong;
use jni::{jni_str, Env, EnvUnowned};
use tokio::runtime::Runtime;

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("hoie-database").build().expect("the runtime starts"))
}

/// Puts `value` in a box for Java to hold.
fn hand<T>(value: T) -> jlong {
    Box::into_raw(Box::new(value)) as jlong
}

/// What `hand` made, still held by Java.
///
/// # Safety
///
/// `handle` is what `hand` returned for a `T`, and Java has not freed it.
unsafe fn held<'a, T>(handle: jlong) -> &'a T {
    unsafe { &*(handle as *const T) }
}

/// Lets go of what `hand` made.
///
/// # Safety
///
/// `handle` is what `hand` returned for a `T`, freed this once, and used
/// by nothing after.
unsafe fn free<T>(handle: jlong) {
    drop(unsafe { Box::from_raw(handle as *mut T) });
}

/// Throws a new exception of `class` with `message`, which Java sees when
/// the native method returns.
fn throw(env: &mut Env<'_>, class: &JNIStr, message: impl AsRef<str>) -> jni::errors::Result<()> {
    env.throw_new(class, JNIString::from(message.as_ref()))
}

/// Runs `work`, which needs nothing of Java's, as a native method's body:
/// a panic in it is thrown to Java as a `RuntimeException`, since it
/// cannot unwind into the JVM.
fn plain<'caller, T: Default>(unowned: &mut EnvUnowned<'caller>, work: impl FnOnce() -> T) -> T {
    unowned.with_env(|_| -> jni::errors::Result<T> { Ok(work()) }).resolve::<ThrowRuntimeExAndDefault>()
}

/// Opens the data directory at `path`, creating it if it is not there. An
/// `IOException` if it cannot be opened, as when another process holds it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_open<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, path: JString<'caller>) -> jlong {
    unowned
        .with_env(|env| -> jni::errors::Result<jlong> {
            let path = PathBuf::from(path.try_to_string(env)?);
            match runtime().block_on(Directory::open(path)) {
                Ok(directory) => Ok(hand(directory)),
                Err(e) => throw(env, jni_str!("java/io/IOException"), e.to_string()).map(|()| 0),
            }
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

/// The database `name` as it is now, created if there is none of that
/// name; or, if it cannot be had, one whose connections answer why.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_database<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, directory: jlong, name: JString<'caller>) -> jlong {
    unowned
        .with_env(|env| -> jni::errors::Result<jlong> {
            let name = name.try_to_string(env)?;
            // SAFETY: Java holds the directory until it frees it.
            let directory = unsafe { held::<Directory>(directory) };
            Ok(hand(runtime().block_on(directory.database(&name))))
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

/// No database: for creating, dropping and listing them.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_admin<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, directory: jlong) -> jlong {
    // SAFETY: Java holds the directory until it frees it.
    let directory = unsafe { held::<Directory>(directory) };
    plain(&mut unowned, || hand(runtime().block_on(directory.admin())))
}

/// Writes a last checkpoint and makes no more databases. Null if that was
/// done; otherwise the error's code, a space and its message.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_close<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, directory: jlong) -> JString<'caller> {
    unowned
        .with_env(|env| -> jni::errors::Result<JString<'caller>> {
            // SAFETY: Java holds the directory until it frees it.
            let directory = unsafe { held::<Directory>(directory) };
            match runtime().block_on(directory.close()) {
                Ok(()) => Ok(JString::null()),
                Err(e) => env.new_string(format!("{} {}", e.code as u8, e.message)),
            }
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_freeDirectory<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, directory: jlong) {
    // SAFETY: Java frees each directory once, when nothing uses it.
    plain(&mut unowned, || unsafe { free::<Directory>(directory) })
}

/// A connection, whose first request is a greeting, as on a server's
/// socket.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_connect<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, database: jlong) -> jlong {
    // SAFETY: Java holds the database until it frees it.
    let database = unsafe { held::<Database>(database) };
    plain(&mut unowned, || hand(database.connect()))
}

/// Makes no more connections: the ones asked for after this are refused.
/// The ones made go on until they close.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_release<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, database: jlong) {
    // SAFETY: Java holds the database until it frees it.
    let database = unsafe { held::<Database>(database) };
    plain(&mut unowned, || database.release())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_freeDatabase<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, database: jlong) {
    // SAFETY: Java frees each database once, when nothing uses it.
    plain(&mut unowned, || unsafe { free::<Database>(database) })
}

/// Answers a request frame, as a client writes it, with the frames a
/// server would write back; or throws `SocketTimeoutException` once
/// `timeout_nanos` have passed (0 or less: no limit). The request then
/// goes on to its end, and the connection is of no further use. An
/// `IOException` is the connection's end, as a socket's error is.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_call<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    connection: jlong,
    frame: JByteArray<'caller>,
    timeout_nanos: jlong,
) -> JByteArray<'caller> {
    unowned
        .with_env(|env| -> jni::errors::Result<JByteArray<'caller>> {
            let written = env.convert_byte_array(&frame)?;
            // SAFETY: Java holds the connection until it frees it.
            let connection = unsafe { held::<Connection>(connection) };
            let answering = runtime().spawn(connection.call(written));
            let patience = u64::try_from(timeout_nanos).ok().filter(|&nanos| nanos > 0).map(Duration::from_nanos);
            let answer = runtime().block_on(async {
                match patience {
                    Some(patience) => tokio::time::timeout(patience, answering).await.ok(),
                    None => Some(answering.await),
                }
            });
            let failed = match answer {
                Some(Ok(Ok(answer))) => return env.byte_array_from_slice(&answer),
                None => {
                    // The request goes on to its end, and the connection ends
                    // with it: its transaction is rolled back and its named
                    // locks are let go of, and it answers nothing more.
                    connection.close();
                    throw(env, jni_str!("java/net/SocketTimeoutException"), "no answer in time")
                }
                Some(Err(failed)) => throw(env, jni_str!("java/lang/IllegalStateException"), failed.to_string()),
                Some(Ok(Err(e))) => throw(env, jni_str!("java/io/IOException"), e.to_string()),
            };
            failed.map(|()| JByteArray::null())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

/// Ends the connection, at once or after the request it is answering: its
/// transaction is rolled back and its named locks are let go of, as a
/// server does when a socket closes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_closeConnection<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, connection: jlong) {
    // SAFETY: Java holds the connection until it frees it.
    let connection = unsafe { held::<Connection>(connection) };
    plain(&mut unowned, || connection.close())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_hoiekim_database_Native_freeConnection<'caller>(mut unowned: EnvUnowned<'caller>, _class: JClass<'caller>, connection: jlong) {
    // SAFETY: Java frees each connection once, when nothing uses it.
    plain(&mut unowned, || unsafe { free::<Connection>(connection) })
}
