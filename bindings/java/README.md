# kim.hoie:database

A small database with a typed client and no SQL, held in the
application's own process, where an application would otherwise embed
SQLite. The client is the one of `kim.hoie:database-client`,
which connects to the database's server; here it is given a data
directory the application holds itself, and nothing else changes: the
same statements, transactions and answers, and a commit on disk before
it is answered. Java 17 or later.

```xml
<dependency>
  <groupId>kim.hoie</groupId>
  <artifactId>database</artifactId>
  <version>0.1.9</version>
</dependency>
```

```java
import io.github.hoiekim.database.Embedded;
import io.github.hoiekim.database.client.*;
import java.nio.file.Path;
import java.util.List;

try (Embedded here = Embedded.open(Path.of("data"))) {   // the directory a server would be given
    Client db = here.database("shop");                   // a Client of database-client; the database is created if it is not there
    db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.INT))
            .column(new ColumnDef("name", Type.TEXT)).primaryKey(List.of("id")));
    db.insert(Insert.into("items").set("id", 1).set("name", "nut"));
    Rows items = db.query(Query.table("items").whole());
}
```

The package depends on `kim.hoie:database-client`, whose
classes are the vocabulary: its README and `docs/CLIENT.md` in the
repository describe it, and this package changes only where the
client's requests go.

## The directory

- `Embedded.open(path)` opens the databases in the directory, creating
  it if it is not there and recovering each database as a server does
  when it starts. `Embedded.open(path, new Settings().withCacheMb(64))`
  opens it with a server's settings (`docs/OPERATIONS.md`), each its
  default where it is not set: `withCacheMb` (32), `withSync` (true),
  `withLockWait` (30 seconds; a write that is not in a transaction),
  `withSlowStatement` (none; statements this slow are written to
  standard error with what they read), `withPlan` (true), `withArchive`
  (none; a directory to keep the log in, for restoring to a moment),
  `withArchiveEvery` (60 seconds) and `withArchiveKeep` (7 days, at most
  `Settings.ARCHIVE_KEEP_DAYS`; zero for ever). A setting that cannot be
  is an `IllegalArgumentException`, and nothing is opened.
- `here.database(name)` is a client of the database `name`, which is
  created if there is none; `here.database(name, config ->
  config.withPoolSize(2))` changes the client's settings, of which the
  pool size, the statement timeout, the lock wait and the optimistic runs
  are used. The client
  is of the database as it is now: if the database is dropped, or
  restored over, the client is told so with `UNAVAILABLE`; ask again.
- `here.admin()` is a client on no database, for creating, dropping and
  listing databases and restoring.
- A client's `serial(work)` here begins a serial transaction: an
  exclusive one that does not first wait for the commits before it to
  reach the disk, and whose outcome is given only once they and its own
  have (`docs/CLIENT.md`). Over a server it is `exclusive`.
- `here.close()` writes a checkpoint of every database and closes the
  clients made from it; so does the end of a try-with-resources block.
  Not calling it loses nothing: what was committed is in the log, and the
  next opening replays it, as after a crash.

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it, and `open` throws
  `IOException`. A server may serve the directory afterwards, and it may
  be held again after that.
- **Whoever holds the directory is its administrator.** There are no
  passwords to give and no roles to connect as. A database created here
  has no password; a server started on the directory later serves it to
  the administrator alone until it is given one.
- **A dump is taken from a server** (`database dump`), not through
  `admin().dump`, which is refused.
- **A transaction left open is never timed out.** It is the
  application's own to end.

Each of the client's connections is a connection of the directory in
place of a socket: the client writes the frames it would write to a
server, and the native library answers them as the server would, in
this process, on threads of its own. A call blocks its thread until the
answer is in, and other threads run meanwhile. What it spares an
application is a server to run. The Rust crate `hoie-database` spares a
request the encoding and the other thread as well: a query on its own
is answered on the thread that asked.

What the native library holds for a database or a connection is let go
of when the Java object that holds it can no longer be reached; the
files are let go of when the directory is closed and the clients made
from it have ended their transactions and let go of their locks.

## Platforms

The jar carries the native library for Linux (x86-64 and ARM64) and for
macOS (x86-64 and ARM64), and copies the one for the platform it runs
on to a temporary file to load it. Elsewhere, build the library from
the repository (`cargo build --release --manifest-path
bindings/Cargo.toml -p hoie-database-java`) and name its file with the
system property `hoie.database.library`, or put its directory on
`java.library.path`; the property is looked at first, then the jar,
then the path.

## Building and testing

The library is Rust, in `src/lib.rs` (with `../frames`, which the Node
and Python modules share); `src/main/java` is the Java around it. The
client is built first, and installed where Maven finds it.

```sh
(cd clients/java && mvn install -DskipTests)
cargo build --manifest-path bindings/Cargo.toml -p hoie-database-java
cd bindings/java
mvn verify   # src/test: what a directory held in this process does that a server does not
cd ../../clients/java && DATABASE_TEST_EMBEDDED=1 mvn verify   # the client's own suite, against a directory held in its process
```

The tests load the library from `bindings/target/debug`; `mvn verify
-Dnative.library.dir=<directory>` names another. A jar to publish carries
each platform's library under `native/<platform>/` here, which `mvn
package` puts in the jar: `native/linux-x86_64/libhoie_database_jni.so`,
`native/linux-aarch64/libhoie_database_jni.so`,
`native/macos-x86_64/libhoie_database_jni.dylib` and
`native/macos-aarch64/libhoie_database_jni.dylib`, each the
`--release` build of that platform.
