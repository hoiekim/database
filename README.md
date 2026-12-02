# database

A small database server in Rust, for applications that would otherwise
run a Postgres far larger than they need.

It has no SQL. An application talks to it through a typed client: a
table, a query and a write are values the application builds, and a
query names the index it reads. That is what keeps it small: there is no
parser and no optimizer, and the server does exactly what it is asked.
A query that names no index is the one thing chosen for: the server
reads a range of a key off its filter, by a few fixed rules, where that
is sure to answer what reading the whole table would. The client below is the Rust one; `clients/` has the same
vocabulary for TypeScript and for Python, and `docs/PROTOCOL.md` is the
wire protocol, for writing one in any other language.

```rust
use database_client::*;

let db = Client::connect_url("database://shop:secret@database:5454").await?;

db.create_table_if_not_exists(
    TableDef::new("mails")
        .column(ColumnDef::new("mail_id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(ColumnDef::new("subject", Type::Text).default(""))
        .column(ColumnDef::new("date", Type::Timestamp).default_now())
        .column(ColumnDef::new("read", Type::Bool).default(false))
        .primary_key(["mail_id"])
        .index(IndexDef::new("mails_user_date").on(["user_id"]).on_desc("date").on(["mail_id"])),
).await?;

// The newest 50 mails of a user: 50 index entries read, 50 rows fetched.
let page = db.query(
    Query::table("mails").index("mails_user_date", KeyRange::eq([user_id])).limit(50),
).await?;

// Several statements as one, as if nothing else wrote while it ran.
db.transaction(|tx| async move {
    let unread = tx.query_one(Query::table("mails").index("mails_user_date", KeyRange::eq([user_id]))
        .select("n", count().filter(col("read").eq(false)))).await?.get::<i64>("n")?;
    tx.update(Update::table("users").key([user_id]).set("unread", unread)).await?;
    Ok::<_, DbError>(())
}).await?;
```

## What it does

- **What an ordinary web application asks of Postgres**, written down as
  97 requirements (`docs/REQUIREMENTS.md`), each covered by tests that
  cite it. Tables with defaults, checks and foreign keys; unique,
  partial, expression and multi-valued indexes; joins, subqueries and
  aggregates; upserts and compare-and-swap; JSON; exact decimals; trees;
  full-text search with ranking and excerpts.
- **ACID transactions.** A commit is on disk before the client hears of
  it; a crash at any moment loses no acknowledged commit and keeps no
  part of any other. Readers see a snapshot and never wait; one writer
  commits at a time per database, so there are no row locks and no
  deadlocks. A transaction runs beside other writers until it commits,
  and the client runs it again by itself if one of them changed what it
  had read.
- **Backup and restore**, in place of `pg_dumpall`: `database dump`
  streams every database from a consistent snapshot while the server
  runs; `database restore` loads one, and changes nothing unless the
  whole stream is good.
- **Any moment back.** Given a directory to keep its log in, the server
  copies each log file there before a checkpoint removes it, and
  `database recover` rebuilds a database as it stood at a time or at a
  commit (`docs/OPERATIONS.md`, "Restoring to a moment"). Every page of
  every file is checksummed, and a copy of a data file is taken for the
  archive only if all of its pages check.
- **A cluster, in a build that asks for it** (`--features cluster`):
  several servers behind one address, and databases that are on a
  server only while they are used. One that nobody uses is in the
  archive and costs no server anything; its first connection has it
  restored on the server with the fewest; a server that stops hands
  over all it has, so servers are added and taken away while
  applications run, and no acknowledged commit is lost on the way.
  The three clients connect as they do to one server
  (`docs/OPERATIONS.md`, "A cluster"). It is not a second copy of a
  database in use: a server that is killed keeps its databases until
  it is back.
- **Small.** One process, a 3 MB binary, 3 MB of memory when idle, a
  page cache with a fixed budget, no background work when nothing
  changes. Dependencies: an async runtime, a CRC, a JSON library; and, only in
  a build that asks for TLS (`--features tls`), a TLS library with its
  ciphers.

## What it does not

SQL, a cost-based planner (a query that names no index gets one by
rule, with no statistics; nothing is reordered), stored functions,
views, replication, a database spread over several servers (in a
cluster each database is on one, whole), parallel writers, regular
expressions, collations. `docs/CLIENT.md` ends with the
full list and what to do instead.

## Compared with Postgres

`bench/` runs hot paths common to web applications against this server
and against Postgres 16 on the same data. Both sync every commit to
disk; Postgres gets prepared statements and `shared_buffers=64MB`, this
server its default 32 MB cache. One run on a 4-core machine:

| | this | Postgres 16 |
|---|---:|---:|
| Memory idle | 3.5 MB | 46.0 MB |
| Memory after the run | 45.9 MB | 152.3 MB |
| CPU for the whole run | 58.9 s | 120.6 s |
| Data files on disk | 641 MB | 1,142 MB |

| Workload | this ÷ Postgres |
|---|---:|
| Count over 5,000 rows | 3.08× |
| Flag update by key | 2.53× |
| Full-text search | 2.51× |
| Session lookup (16 connections) | 1.06× |
| Transaction of several requests, all on one row (8 connections) | 0.98× |
| Durable upsert (8 connections) | 0.97× |
| Durable insert (1 connection) | 0.93× |
| Transaction of several requests (8 connections) | 0.91× |
| Durable insert (16 connections) | 0.86× |
| Session lookup (1 connection) | 0.85× |
| Unlogged upsert (8 connections) | 0.80× |
| Bulk load of 100,000 mails | 0.73× |
| Mailbox page: newest 50, with a preview of each body | 0.70× |

It uses a third of the memory and half the CPU and disk, and is faster
where it reads many rows, searches text or updates in place. On point
lookups, durable writes and transactions it is within about a tenth of
Postgres, on either side from run to run. It is **behind** in three
places:

- **A page of mails with a preview of each body** makes a second lookup
  per mail, because large values live outside their rows.
- **A bulk load** is one writer keeping a full-text index current at
  every commit, where Postgres has a process per connection.
- **Unlogged upserts** from many connections are written one at a time,
  each a new version of the database.

`docs/PERFORMANCE.md` has the full table, what was traced and profiled
to explain each gap, what has been done about them so far, and the
options for what is left with what each would cost.

`docs/DURABILITY.md` is the same comparison for what a commit survives:
seventeen faults and promises, each with what it rests on, and six of
them made on both servers on one machine (an insert with its system
calls traced, a kill under load, one bit flipped in the header, in a
page and in the log, a backup of a damaged file). The two are level on
most, this server is ahead where Postgres
16 ships without page checksums, and it is behind in one place:
Postgres with a synchronous standby loses nothing when its disk is
lost, and this server's archive is up to a minute behind.

## Layout

```text
protocol/   values, expressions, queries, the wire format
            fixtures/vectors.json   golden vectors: messages and their bytes
client/     the client Rust applications depend on (`database-client`)
clients/    typescript/       the same client for Node, on node:net alone
            python/           and for Python, on the standard library alone
engine/     pages, trees, the log, transactions, query execution
server/     the server and the `database` command
bench/      the benchmark above
deploy/     kubernetes/       a cluster on Kubernetes: servers, routers, the volume they share
docs/       REQUIREMENTS.md   what the database has to do
            CLIENT.md         the client's contract, and SQL-to-API
            PROTOCOL.md       the wire protocol, byte for byte
            DESIGN.md         how it works and why
            OPERATIONS.md     running it: settings, backup, restore
            PERFORMANCE.md    measurements, their causes, and options
            DURABILITY.md     what a commit survives, beside Postgres, fault by fault
            durability/       the script that makes those faults on both servers
```

## Building and testing

```sh
cargo build --release          # target/release/database
cargo build --release -p database-server --features tls   # the same, able to serve TLS: 2 MB larger
cargo build --release -p database-server --features tls,cluster   # and able to be one of a cluster, or its router
cargo test                     # everything: minutes to build, seconds to run
cargo test --workspace --features database-server/tls,database-bench/tls   # and with TLS
cargo test --workspace --features database-server/tls,database-server/cluster,database-bench/tls   # and as a cluster
CRASH_SEEDS=2000 cargo test -p database-engine --test recovery   # a longer hunt
PLAN_SEEDS=2000 cargo test --release -p database-engine --test planner   # the same for the choice of a way in
FAULT_SCRIPTS=20 cargo test -p database-engine --test faults     # and another
```

The tests, by what they prove:

| | |
|---|---|
| `server/tests/scenario_*.rs` | the requirements as four kinds of application use them (an identity service, a mail store, a document workspace, a personal-finance ledger), against a real server over TCP (236 tests) |
| `server/tests/acid.rs` | atomicity, isolation, once-only races, savepoints, lock and statement timeouts |
| `server/tests/optimistic.rs` | transactions that run beside other writers: committed as they stand, run again, or in conflict; what they were told is what is stored |
| `server/tests/requests.rs` | statements the server keeps and runs with new values; a transaction sent whole as a batch, with conditions; a transaction that begins with its first statement; the Unix socket |
| `server/tests/explain.rs` | what a query read, by every way in, against what it returned, and which way in it took, named or chosen; slow statements in the server's log |
| `engine/tests/planner.rs` | a query that names no way in answers the same whether the server chooses one or reads the whole table: generated tables, indexes and statements, each run both ways and compared, rows, order and errors, and for updates and deletes what they leave; then each rule of the choice on its edges |
| `server/tests/untuned.rs` | the benchmark's statements written without their way in read what the tuned ones read |
| `server/tests/durability.rs` | a server killed with `SIGKILL` under load, six times over, loses nothing acknowledged; one bit flipped in either copy of a stopped server's header loses nothing either; memory stays bounded with data many times the cache |
| `server/tests/tls.rs` | TLS on the TCP port: a client verifies the server by an authority or by the certificate itself and never falls back to the clear; a server that requires TLS refuses a greeting in the clear and says why; a renewed certificate is served without a restart |
| `server/tests/roles.rs` | roles and their rights: for each right, every statement that needs it, sent every way a statement can be sent, is refused a role that lacks only that right, with nothing changed, and answered one that holds it; a revoke binds prepared statements and open transactions; who may grant; roles across a restart and a dump |
| `server/tests/operations.rs` | dump under load, restore, a damaged dump refused, passwords, restarts |
| `server/tests/cluster.rs` | a cluster of real servers and a real router (`--features cluster`): a database let go when it has had no request, though its client is connected, and had back by the next connection, with its rows, indexes, counters and roles, many times over, and not by a connection without its password; one had back from the file its server kept, and from the archive when another server had it since, and never from a file that is no longer the database; databases spread over the servers; one database asked for at two servers at once, and one name created at two at once, each going to one; writers that load a database while the servers that have it stop under them, twice, and find every acknowledged commit and nothing else; a cluster administered as one server; a server killed with `SIGKILL`, back with every commit, then taken from by force, and back again with its copy set aside whole |
| `server/tests/moving.rs` | a database moved between two servers that share nothing: a held database takes no write by any way one comes, and reads go on; a database moves with its rows, counters, roles and password; writers that load a database through its move lose nothing they were told was committed and find nothing they were not; a move that fails leaves both servers as they were; a moved database is still in the archive of the server it left |
| `server/tests/moving_tls.rs` | one certificate for every server and every database's name; `database move` between two servers that require TLS; the router sending a TLS connection on by the name it asks for, without ending it |
| `server/tests/no_cluster.rs` | a server built without the feature does not start as one of a cluster, and answers the requests of one by saying so |
| `engine/tests/faults.rs` | a scripted workload, killed before every operation it makes on the disk, with the power cut each way that differs, and again inside the recoveries; the disk full from each operation on; each operation failing once, a sync by losing what it covered; a disk that lies about its syncs. Nothing acknowledged is lost, and what a lying disk lost is seen as far as checksums can see. A copy of the data file's header damaged at rest loses nothing; a panic inside a commit, or at any operation of a checkpoint, stops the database and a restart holds every commit |
| `engine/tests/archive.rs` | the log kept in an archive, on the simulated disk: the server killed before every operation it makes on the data directory or the archive, the power cut three ways each time; the archive unreachable, full, and failing at each of its operations once; a restore cut before each of its own. Every acknowledged commit is in the archive or in a log file still kept, and a restore to a commit or a time holds exactly the commits made up to it. The archive lets go of what is older than it keeps, and is whole after a kill in the middle of that. No base is taken of a data file with a damaged page, a base that holds one is not restored from, and while none can be taken nothing is removed for its age |
| `engine/tests/faults_archived.rs` | `faults.rs` again, whole, with an archive on the disk that fails |
| `server/tests/archive.rs` | a server process that archives, killed with `SIGKILL` under load four times, then restored to moments in the middle of the load; an archive taken away under a running server and given back; a dropped database restored; a page of a data file damaged where it lies, of which no base is taken and which the archive restores whole |
| `engine/tests/recovery.rs` | a random workload on a simulated disk that loses power at any write, keeping, dropping or tearing each unsynced write, with transactions open beside the writer; after every cut the database equals a model of what was committed and no page is lost |
| `protocol/tests/vectors.rs` | the golden vectors are what the wire format is: 105 messages, each as the bytes this crate writes, and the limits `docs/PROTOCOL.md` states |
| `clients/typescript/test`, `clients/python/tests` | each client writes those same bytes and reads them back, its builders mean what the Rust builders mean, and every kind of request works against a real server (`npm test`; `python -m unittest discover -s tests -t .`) |

## Running

```sh
DATABASE_ADMIN_PASSWORD=... DATABASE_DATA=./data ./target/release/database serve
DATABASE_ADMIN_PASSWORD=... DATABASE_PASSWORD=... ./target/release/database create shop
```

`docs/OPERATIONS.md` has the rest: the container image, backup and
restore, memory.
