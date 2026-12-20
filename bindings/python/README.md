# hoie-database

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `hoie-database-client`, which connects to the
database's server; here it is given a data directory the application
holds itself, and nothing else changes: the same statements,
transactions and answers, and a commit on disk before it is answered.
Python 3.9 or later.

```sh
pip install hoie-database
```

```python
import hoie_database
from hoie_database import ColumnDef, Insert, Query, TableDef, Type

with hoie_database.open("./data") as here:      # the directory a server would be given
    db = here.database("shop")          # a ``Client`` of hoie-database-client; the database is created if it is not there
    db.create_table_if_not_exists(
        TableDef("items").column(ColumnDef("id", Type.INT)).column(ColumnDef("name", Type.TEXT)).primary_key(["id"])
    )
    db.insert(Insert.into("items").set("id", 1).set("name", "nut"))
    items = db.query(Query.table("items").whole())
```

The package exports everything `hoie_database_client` does, and `hoie_database.open`
(which `from hoie_database import *` leaves out, so as not to hide the built-in
`open`). The client's README and `docs/CLIENT.md` in the repository
describe the vocabulary; this package changes only where the client's
requests go.

## The directory

- `hoie_database.open(path, *, cache_mb=None, sync=None, lock_wait=None,
  slow_statement=None, plan=None, archive=None, archive_every=None,
  archive_keep=None)` opens the databases in the directory, creating it
  if it is not there and recovering each database as a server does when
  it starts. The keywords are a server's settings (`docs/OPERATIONS.md`),
  each its default where it is `None`: a 32 MB page cache, every commit
  synced, 30 seconds' wait for the write lock (a write that is not in a
  transaction), no statement logged as slow (one this slow is written to
  standard error with what it read), queries planned, and no archive (a
  directory to keep the log in, for restoring to a moment), copied to
  within 60 seconds and kept 7 days (at most 36500; 0 for ever). Times
  are in seconds. A setting that cannot be is a `DbError` of
  `INVALID_REQUEST`, and nothing is opened.
- `here.database(name, *, pool_size=None, statement_timeout=None,
  lock_wait=None, optimistic_runs=None)` is a client of the database
  `name`, which is created if there is none; the settings are a
  `Config`'s, each its default where it is `None` (`optimistic_runs` is
  how many times `transaction` runs its work beside other writers before
  it takes the write lock, 2 unless set). The client is of the
  database as it is now: if the database is dropped, or restored over,
  the client is told so with `UNAVAILABLE`; ask again.
- `here.admin()` is a client on no database, for creating, dropping and
  listing databases and restoring.
- A client's `serial(work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `exclusive`.
- `here.close()` writes a checkpoint of every database and closes the
  clients made from it; so does the end of a `with` block. Not calling it
  loses nothing: what was committed is in the log, and the next opening
  replays it, as after a crash.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `open` raises
  `OSError`. A server may serve the directory afterwards, and it may be
  held again after that.
- **Whoever holds the directory is its administrator.** There are no
  passwords to give and no roles to connect as. A database created here
  has no password; a server started on the directory later serves it to
  the administrator alone until it is given one.
- **A dump is taken from a server** (`database dump`), not through
  `admin.dump`, which is refused.
- **A transaction left open is never timed out.** It is the
  application's own to end.

Each of the client's connections is a connection of the directory in
place of a socket: the client writes the frames it would write to a
server, and the native module answers them as the server would, in this
process, on threads of its own. A call blocks its thread with the
interpreter's lock let go of, so other threads run meanwhile. What it
spares an application is a server to run. The Rust crate `hoie-database` spares
a request the encoding and the other thread as well: a query on its own
is answered on the thread that asked.

## Platforms

Wheels are built for Linux (manylinux, x86-64 and ARM64) and for macOS
(x86-64 and ARM64), each one for every Python from 3.9 on. Elsewhere pip
builds the module from the source distribution, which needs Rust.

## Building and testing

The module is Rust, in `src/` (with `../frames`, which the Node module
shares); `python/hoie_database` is the Python around it.

```sh
cd bindings/python
pip install maturin
maturin build --release --out dist && pip install --no-deps dist/hoie_database-*.whl
PYTHONPATH=../../clients/python python -m unittest discover -s tests -t .   # tests/: what a directory held in this process does that a server does not
cd ../../clients/python && DATABASE_TEST_EMBEDDED=1 python -m unittest discover -s tests -t .   # the client's own suite, against a directory held in its process
```
