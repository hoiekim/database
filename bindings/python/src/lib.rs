//! The native module of the PyPI package `hoie-database`: `hoie_database_frames` for
//! Python. `python/hoie_database/__init__.py` is what an application imports; it
//! hands these connections to the Python client in place of sockets.
//!
//! The client is synchronous, so each call here blocks its thread until
//! the answer is in, with the interpreter's lock let go of meanwhile: the
//! work runs on a Tokio runtime of the module's own.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use pyo3::exceptions::{PyConnectionError, PyOSError, PyRuntimeError, PyTimeoutError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use tokio::runtime::Runtime;

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("hoie-database").build().expect("the runtime starts"))
}

/// How the message of a setting that cannot be begins, which
/// `hoie_database.open` makes a `DbError` of `INVALID_REQUEST`.
const INVALID_SETTING: &str = "invalid setting of the directory: ";

/// `seconds` as a time, or why it is not one.
fn seconds(seconds: f64, what: &str) -> PyResult<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|_| PyValueError::new_err(format!("{INVALID_SETTING}{what} is not a number of seconds from 0 up: {seconds}")))
}

/// Opens the data directory at `path`, creating it if it is not there,
/// with the settings given (times in seconds); each one not given is a
/// server's default. `hoie_database.open` checks them first.
#[pyfunction]
#[pyo3(signature = (path, cache_mb=None, sync=None, lock_wait=None, slow_statement=None, plan=None, archive=None, archive_every=None, archive_keep=None))]
#[allow(clippy::too_many_arguments)]
fn open(
    py: Python<'_>,
    path: PathBuf,
    cache_mb: Option<u64>,
    sync: Option<bool>,
    lock_wait: Option<f64>,
    slow_statement: Option<f64>,
    plan: Option<bool>,
    archive: Option<PathBuf>,
    archive_every: Option<f64>,
    archive_keep: Option<f64>,
) -> PyResult<Directory> {
    let mut settings = hoie_database_frames::Settings::default();
    settings.cache_mb = cache_mb.unwrap_or(settings.cache_mb);
    settings.sync = sync.unwrap_or(settings.sync);
    if let Some(wait) = lock_wait {
        settings.lock_wait = seconds(wait, "lock_wait")?;
    }
    if let Some(slow) = slow_statement {
        settings.slow_statement = Some(seconds(slow, "slow_statement")?);
    }
    settings.plan = plan.unwrap_or(settings.plan);
    settings.archive = archive;
    if let Some(every) = archive_every {
        settings.archive_every = seconds(every, "archive_every")?;
    }
    if let Some(keep) = archive_keep {
        settings.archive_keep = seconds(keep, "archive_keep")?;
    }
    let opened = py.detach(|| runtime().block_on(hoie_database_frames::Directory::open_with(path, &settings)));
    Ok(Directory {
        inner: opened.map_err(|e| match e.kind() {
            // Settings only the frames could tell cannot be: a `DbError` of
            // `INVALID_REQUEST` by the start of its message.
            std::io::ErrorKind::InvalidInput => PyValueError::new_err(format!("{INVALID_SETTING}{e}")),
            _ => PyOSError::new_err(e.to_string()),
        })?,
    })
}

#[pyclass(frozen)]
struct Directory {
    inner: hoie_database_frames::Directory,
}

#[pymethods]
impl Directory {
    /// The database `name`, created if there is none of that name.
    fn database(&self, py: Python<'_>, name: String) -> Database {
        Database { inner: py.detach(|| runtime().block_on(self.inner.database(&name))) }
    }

    /// No database: for creating, dropping and listing them.
    fn admin(&self, py: Python<'_>) -> Database {
        Database { inner: py.detach(|| runtime().block_on(self.inner.admin())) }
    }

    /// Writes a last checkpoint and makes no more databases. Returns the
    /// error code and message if the checkpoint could not be written.
    fn close(&self, py: Python<'_>) -> Option<(u8, String)> {
        py.detach(|| runtime().block_on(self.inner.close())).err().map(|e| (e.code as u8, e.message))
    }
}

#[pyclass(frozen, weakref)]
struct Database {
    inner: hoie_database_frames::Database,
}

#[pymethods]
impl Database {
    fn connect(&self) -> Connection {
        Connection { inner: self.inner.connect() }
    }

    /// Makes no more connections.
    fn release(&self) {
        self.inner.release();
    }
}

#[pyclass(frozen)]
struct Connection {
    inner: hoie_database_frames::Connection,
}

#[pymethods]
impl Connection {
    /// Answers a request frame, as a client writes it, with the frames a
    /// server would write back; or raises `TimeoutError` once `timeout`
    /// seconds have passed (`None`: no limit). The request then goes on
    /// to its end, and the connection is of no further use.
    #[pyo3(signature = (frame, timeout=None))]
    fn call<'py>(&self, py: Python<'py>, frame: &[u8], timeout: Option<f64>) -> PyResult<Bound<'py, PyBytes>> {
        answered(py, self.inner.call(frame.to_vec()), timeout)
    }

    /// Begins a serial transaction on the connection, waiting up to
    /// `lock_wait_ms` for the write lock: answered with the frame of
    /// `Ok`, or of the error, as `call` answers, and with `timeout` as
    /// there.
    #[pyo3(signature = (lock_wait_ms, timeout=None))]
    fn begin_serial<'py>(&self, py: Python<'py>, lock_wait_ms: u64, timeout: Option<f64>) -> PyResult<Bound<'py, PyBytes>> {
        answered(py, self.inner.begin_serial(Duration::from_millis(lock_wait_ms)), timeout)
    }

    fn close(&self) {
        self.inner.close();
    }
}

/// Waits for `answering`, a request of a connection, as `call` says.
fn answered<'py>(py: Python<'py>, answering: impl std::future::Future<Output = std::io::Result<Vec<u8>>> + Send + 'static, timeout: Option<f64>) -> PyResult<Bound<'py, PyBytes>> {
    let answering = runtime().spawn(answering);
    let patience = timeout.and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    let answer = py.detach(|| {
        runtime().block_on(async {
            match patience {
                Some(patience) => tokio::time::timeout(patience, answering).await.ok(),
                None => Some(answering.await),
            }
        })
    });
    match answer {
        None => Err(PyTimeoutError::new_err("no answer in time")),
        Some(Err(failed)) => Err(PyRuntimeError::new_err(failed.to_string())),
        Some(Ok(Err(e))) => Err(PyConnectionError::new_err(e.to_string())),
        Some(Ok(Ok(answer))) => Ok(PyBytes::new(py, &answer)),
    }
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(open, m)?)?;
    m.add_class::<Directory>()?;
    m.add_class::<Database>()?;
    m.add_class::<Connection>()?;
    Ok(())
}
