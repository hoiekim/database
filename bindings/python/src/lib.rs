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

use pyo3::exceptions::{PyConnectionError, PyOSError, PyRuntimeError, PyTimeoutError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use tokio::runtime::Runtime;

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("hoie-database").build().expect("the runtime starts"))
}

/// Opens the data directory at `path`, creating it if it is not there.
#[pyfunction]
fn open(py: Python<'_>, path: PathBuf) -> PyResult<Directory> {
    let opened = py.detach(|| runtime().block_on(hoie_database_frames::Directory::open(path)));
    Ok(Directory { inner: opened.map_err(|e| PyOSError::new_err(e.to_string()))? })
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
        let answering = runtime().spawn(self.inner.call(frame.to_vec()));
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

    fn close(&self) {
        self.inner.close();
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
