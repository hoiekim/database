# hoie_database_embedded

The database held in the application's own process, for C and for every
language that calls C: one library, `hoie_database_embedded`, and one
header, `include/hoie_database.h`. It answers the frames of the wire
protocol (`docs/PROTOCOL.md`) as the database's server would, on a data
directory the application holds itself, and with a commit on disk
before it is answered.

The library is what the clients in Go, C#, Swift and C++ of this
repository hold a database in their process with: each hands the
library's connections to itself in place of sockets, and nothing above
that changes. A C program has the library alone. It writes each request
in the protocol's bytes and reads each answer, with no builders, values
or errors made for it; a C++ program has the client of `clients/cpp` on
it instead, through `bindings/cpp`.

```c
#include <hoie_database.h>

char *error = NULL;
HoieDbDirectory *directory = hoie_db_open("./data", &error);   /* the directory a server would be given */
if (directory == NULL) {
    fprintf(stderr, "%s\n", error);
    hoie_db_string_free(error);
    return 1;
}
HoieDbDatabase *shop = hoie_db_database(directory, "shop", &error);   /* created if it is not there */
HoieDbConnection *connection = hoie_db_connect(shop);

uint8_t *answer;
size_t answer_len;
/* `hello`: a frame of the protocol, its four bytes of length first. */
if (hoie_db_call(connection, hello, hello_len, 10000, &answer, &answer_len, &error) == HOIE_DB_OK) {
    /* ... read the answer's frames ... */
    hoie_db_bytes_free(answer, answer_len);
}

hoie_db_connection_free(connection);
hoie_db_database_free(shop);
hoie_db_close(directory, NULL, NULL);
hoie_db_directory_free(directory);
```

## The functions

- `hoie_db_open(path, &error)` opens the databases in the directory,
  creating it if it is not there and recovering each database as a
  server does when it starts; NULL, with a message, if it cannot.
  `hoie_db_open_with(path, &settings, &error)` opens it with a server's
  settings (`docs/OPERATIONS.md`): a `HoieDbSettings` whose `size` the
  caller sets to `sizeof settings`, filled with their defaults by
  `hoie_db_settings_default(&settings)`, then changed where the caller
  likes: `cache_mb` (32), `sync` (1), `lock_wait_ms` (30000;
  a write that is not in a transaction), `slow_ms` (-1, none; statements
  this slow are written to standard error with what they read), `plan`
  (1), `archive` (NULL, none; a directory to keep the log in, for
  restoring to a moment), `archive_every_ms` (60000) and
  `archive_keep_ms` (7 days, at most 36500; 0 for ever). Settings that
  cannot be are refused before anything is opened, with a message that
  begins `invalid setting of the directory: `. Fields are only ever added
  at the end of `HoieDbSettings`, and the library writes and reads none
  past the caller's `size`: a program built against this header goes on
  working with a later library.
- `hoie_db_database(directory, name, &error)` is the database `name`,
  created if there is none, as its owner. One that cannot be had (a name
  no database may have, say) is still a handle: its connections answer
  the greeting with the reason, as a server's error. It is the database
  as it is now: if it is dropped, or restored over, its connections are
  told so with `Unavailable`, and it is to be asked for again.
  `hoie_db_admin(directory, &error)` is no database, for creating,
  dropping and listing them and restoring.
- `hoie_db_connect(database)` is a connection, whose first request is a
  greeting (`hello`), as on a server's socket.
- `hoie_db_call(connection, frame, len, timeout_ms, &answer, &answer_len,
  &error)` sends one request and waits for its answer. `frame` is one
  whole frame as a client writes it to a socket: the four bytes of its
  length, little-endian, and the payload; anything else ends the
  connection. The answer is what a server writes back, one frame or
  several, each after its length: a query's rows may come in several,
  every frame but the last marked so. `timeout_ms` is how long to wait,
  0 for as long as it takes; past it the call returns
  `HOIE_DB_TIMED_OUT`, the request goes on to its end, and the
  connection is closed. `HOIE_DB_FAILED` is the connection's end, as a
  socket's error is.
- `hoie_db_begin_serial(connection, lock_wait_ms, timeout_ms, &answer,
  &answer_len, &error)` begins a serial transaction on the connection:
  an exclusive one that reads the newest commit whether or not it is on
  disk yet, and whose commit or rollback is answered only once
  everything it read is. It is what a client's `serial` does on a
  connection of the library, where over a socket it begins an exclusive
  transaction (`docs/CLIENT.md`). The answer is the frame of `Ok`, or of
  the error, that a server would write back to a request that began it;
  its statements, commit and rollback are then sent with `hoie_db_call`.
- `hoie_db_connection_close(connection)` ends a connection, at once or
  after the request it is answering: its transaction is rolled back and
  its named locks are let go of, as a server does when a socket closes.
  `hoie_db_database_release(database)` makes no more connections of a
  database; the ones made go on until they close.
- `hoie_db_close(directory, &code, &error)` writes a checkpoint of every
  database, so that the next opening has nothing to replay, and makes no
  more databases. It returns `HOIE_DB_REFUSED`, with the error's code as
  the protocol numbers it in `code`, if the checkpoint could not be
  written. Not calling it loses nothing: what was committed is in the
  log, and the next opening replays it, as after a crash.

## Freeing

Every handle is freed once, with the function named for it:
`hoie_db_directory_free`, `hoie_db_database_free`,
`hoie_db_connection_free` (which closes the connection too). A message
written to `error` is freed with `hoie_db_string_free`, and an answer
with `hoie_db_bytes_free(answer, answer_len)`, given the length that was
written with it. Freeing a handle does not free what was made from it: a
database's connections go on after the database is freed, and a
directory's databases after the directory is. The directory's files are
let go of, so that another process may open it, once the directory is
closed and every handle made from it is freed.

## Threads

Every function blocks the thread that called it until it is done, and
may be called from any thread; a handle may be used from any thread
until it is freed. The work runs on threads of the library's own, so a
caller needs none, and many threads may each have a connection of their
own and call at once. One connection answers one request at a time, as
a socket does.

A process that has used the library has those threads running, so a
`fork()` of it gives a child without them: a child that is to use the
library starts afresh (`exec`).

## What differs from a server

- **One process has a directory at a time.** While this one holds it,
  another process, or a server, cannot open it: `hoie_db_open` fails
  with a message that says it is in use. A server may serve the
  directory afterwards, and it may be held again after that.
- **Whoever holds the directory is its administrator.** A greeting's
  password is not checked, and there are no roles to connect as. A
  database created here has no password; a server started on the
  directory later serves it to the administrator alone until it is
  given one.
- **A dump is taken from a server** (`database dump`); the request is
  refused here.
- **A transaction left open is never timed out.** It is the
  application's own to end.

## Building and linking

The library is Rust, built with Cargo from the repository:

```sh
cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml
```

`bindings/target/release` then holds it twice: as
`libhoie_database_embedded.a`, to link into a program, and as
`libhoie_database_embedded.so` (`.dylib` on macOS), to load at run time.
Linked statically, it needs some of the system's libraries beside it,
which `cargo rustc --release -p hoie-database-c --manifest-path
bindings/Cargo.toml --crate-type staticlib -- --print native-static-libs`
lists for the system it runs on. On Linux:

```sh
cc -I bindings/c/include app.c bindings/target/release/libhoie_database_embedded.a -lpthread -ldl -lm -lrt -lutil
```

Each release has it built, for Linux (x86-64 and arm64, glibc 2.28 or
later) and macOS (arm64 and x86-64): the GitHub release
`embedded-c-v<version>` of the repository holds
`hoie-database-embedded-<version>-<platform>.tar.gz`, a directory with
`include/hoie_database.h` and `lib/libhoie_database_embedded.a`. The
platforms are `linux-x64-gnu`, `linux-arm64-gnu`, `darwin-arm64` and
`darwin-x64`.

```sh
curl -fsSL https://github.com/hoiekim/database/releases/download/embedded-c-v0.1.10/hoie-database-embedded-0.1.10-linux-x64-gnu.tar.gz | tar -xz
cc -I hoie-database-embedded-0.1.10-linux-x64-gnu/include app.c \
    hoie-database-embedded-0.1.10-linux-x64-gnu/lib/libhoie_database_embedded.a -lpthread -ldl -lm -lrt -lutil
```

## Tests

`tests/embedded.c` is a C program that uses the library as above: it
opens a directory, greets its administrator with the golden vector
`request.hello.admin` of `protocol/fixtures/vectors.json`, creates and
lists a database in the protocol's bytes, checks that bytes which are
not one frame end the connection and that a second opening of the
directory is refused, and closes and frees everything, then opens the
directory again to find what was created there.

```sh
cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml
cmake -S bindings/c/tests -B bindings/c/tests/build -DHOIE_DATABASE_SANITIZE=ON   # AddressSanitizer and UndefinedBehaviorSanitizer
cmake --build bindings/c/tests/build
ctest --test-dir bindings/c/tests/build --output-on-failure
```
