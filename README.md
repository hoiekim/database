# database

A small database server in Rust, for applications that would otherwise
run a Postgres far larger than they need. An application can also hold
it in its own process, with no server at all, where it would otherwise
embed SQLite: the same client, the same files, the same promises.

It has no SQL. An application talks to it through a typed client: a
table, a query and a write are values the application builds, and every
query, update and delete must name a way in (`key`, `range`, `index`,
`search`, `ancestors`/`descendants`, or an explicit `.whole()` /
`.planned()`) before it compiles. That is what keeps it small and
prevents accidental full-table scans: there is no parser and no
optimizer, and the server does exactly what it is asked. When you first
add a client to an application, also add the recommended review rule in
`docs/CLIENT.md` ("Preventing accidental full-table scans") so
`.whole()`, `.planned()`, and unbounded `KeyRange::all()` on large
tables are caught in review. The client below is the Rust one; `clients/` holds it and the same
vocabulary for TypeScript, Python, Go, Java, C#, C++ and Swift. Each is
published where its language looks for packages:
`hoie-database-client` on [crates.io](https://crates.io/crates/hoie-database-client)
and [PyPI](https://pypi.org/project/hoie-database-client/),
`@hoie/database-client` on [npm](https://www.npmjs.com/package/@hoie/database-client),
`kim.hoie:database-client` on Maven Central,
`Hoie.Database.Client` on NuGet, and the Go, Swift and C++ clients from
this repository's tags. Each has a README in its directory that says how
it is installed and used. `docs/PROTOCOL.md` is the wire protocol, for writing one
in any other language.

```rust
use hoie_database_client::*;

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
  116 requirements (`docs/REQUIREMENTS.md`), each covered by tests that
  cite it. Tables with defaults, checks and foreign keys; unique,
  partial, expression and multi-valued indexes; joins, subqueries and
  aggregates; upserts and compare-and-swap; JSON; exact decimals; trees;
  full-text search with ranking and excerpts; totals per group kept by
  every write, read in the time of the groups and not of their rows
  (summary indexes).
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
  copies each log file there before a checkpoint lets it go, and
  `database recover` rebuilds a database as it stood at a time or at a
  commit (`docs/OPERATIONS.md`, "Restoring to a moment"). Every page of
  every file is checksummed, and a copy of a data file is taken for the
  archive only if all of its pages check.
- **A server, or a library.** `Embedded::open("./data")` gives an
  application the client it would have connected with, on a directory it
  holds itself: a request is then a call, with nothing encoded and no
  socket crossed, and a query is answered on the thread that asked. A
  server can serve the same directory afterwards. The library is
  `hoie-database` on [crates.io](https://crates.io/crates/hoie-database).
  The same for Node and Python, under the TypeScript and Python clients,
  is `@hoie/database` on [npm](https://www.npmjs.com/package/@hoie/database)
  and `hoie-database` on [PyPI](https://pypi.org/project/hoie-database/).
  For Go, C#, C++ and Swift it is a C library (`bindings/c`) under each
  language's client, for Java a module of its own, and for Node on any
  platform and for a browser's page a WebAssembly build
  (`bindings/wasm`).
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
- **A database larger or busier than one server, in the same build**:
  a sharded database is one database to an application, with its
  tables split by a key over shards that are databases of the cluster,
  each with a writer of its own; a transaction may touch several, and
  commits on all of them or on none. A server need not hold all of a
  database it has: the pages are in the archive, and it keeps as many
  as it is told to. In a cluster of three servers or more, each
  shard's log is on three, a commit is answered once two have it, and
  a killed server's shards are taken over by the others in seconds
  with nobody acting; a copy lost for good is replaced by another
  server, and the three copies go to three zones where there are three
  (`docs/OPERATIONS.md`, "A sharded database";
  `docs/SCALING.md`).
- **An object store in place of a shared disk, in a build that asks for
  it** (`--features objects`): the archive, and a cluster's catalog,
  kept in S3 or what speaks as it does, so that a cluster's servers
  share nothing but the network (`docs/OPERATIONS.md`, "In an object
  store"). It adds no dependency.
- **Small.** One process and one binary of 3.2 MB; under 4 MB of memory
  when idle and 12 kB more for each open connection; a page cache with
  a fixed budget; no thread that wakes while nothing is asked of it.
  Dependencies: an async runtime, a CRC, and the shortest digits of a
  float for JSON's text, the rest of JSON being its own; and, only in
  a build that asks for TLS (`--features tls`), a TLS library with its
  ciphers.

## What it does not

SQL, a cost-based planner (a query that names no index gets one by
rule, with no statistics; nothing is reordered), stored functions,
views, replication that answers queries, a database spread over
several servers outside a build with the `cluster` feature (there a
sharded database is), parallel writers within a database or a shard,
regular expressions, collations. `docs/CLIENT.md` ends with the
full list and what to do instead.

## Compared with Postgres

`bench/` runs hot paths common to web applications against this server
and against Postgres 16 on the same data. Both sync every commit to
disk; Postgres gets prepared statements and `shared_buffers=64MB`, this
server its default 32 MB cache. Six runs of each on a 4-core machine,
the medians:

| | this | Postgres 16 |
|---|---:|---:|
| Memory idle, the benchmark connected (to Postgres, by 16 processes) | 3.7 MB | 46.0 MB |
| Memory after the run | 51 MB | 158 MB |
| CPU for the whole run | 59 s | 138 s |
| Data files on disk | 940 MB | 1,163 MB |

| Workload | this ÷ Postgres |
|---|---:|
| Transaction sent whole, all on one row (8 connections) | 6.26× |
| Full-text search | 4.46× |
| Flag update by key | 2.46× |
| Count over 5,000 rows | 2.38× |
| Bulk insert of JSON documents, the log archived (4 connections) | 1.55× |
| Bulk load of 100,000 mails | 1.50× |
| Mailbox page: newest 50, with a preview of each body | 1.31× |
| Transaction of several requests, all on one row (8 connections) | 1.24× |
| Session lookup (1 connection) | 1.14× |
| Transaction sent whole (8 connections) | 1.14× |
| Durable upsert (8 connections) | 1.13× |
| Transaction of several requests (8 connections) | 1.12× |
| Session lookup (16 connections) | 1.03× |
| Durable insert (16 connections) | 1.00× |
| Unlogged upsert (8 connections) | 1.00× |
| Durable insert (1 connection) | 0.93× |

The bulk insert of JSON documents was measured apart, in three runs of
each on another 4-core machine, on servers that archive their log: rows of 9 kB of JSON, a
hundred to a statement, with a foreign key and `ON CONFLICT DO
NOTHING`. Its 99th percentile is 0.80× Postgres's, 0.82× and 0.19× in
the guard's last two runs on the continuous build's machine, and 0.48×
on the first 4-core machine with its disk held to 100 MB of writes a
second.

It uses a third of the memory and less than half the CPU, and is
faster where it reads many rows, searches text, updates in place or
loads in bulk. On point lookups, durable writes and transactions it is
level with Postgres or a little ahead: runs differ by a tenth on those,
so a ratio between 0.9× and 1.1× says level and not which is ahead. A
lone durable insert, the one row under 1×, is the disk's sync on both.
Three things its design pays for, each measured and explained in the
file below:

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

## Compared with SQLite

The same benchmark runs seven of its workloads against SQLite embedded in
the benchmark's process (WAL, `synchronous=FULL`), beside this database
held in the same process (`Embedded`) and beside this server. Medians
of five runs (three of SQLite) on the 4-core machine, operations a
second; the last row, measured apart on another 4-core machine, of
three runs of each, the two
held in the process each in a benchmark of its own:

| Workload | this, embedded | SQLite | embedded ÷ SQLite | this, server |
|---|---:|---:|---:|---:|
| Session lookup (1 thread) | 313,378 | 254,010 | 1.23× | 22,191 |
| Session lookup (16) | 915,657 | 166,673 | 5.5× | 97,438 |
| Durable insert (1) | 8,142 | 8,331 | 0.98× | 5,856 |
| Durable insert (16) | 36,643 | 7,616 | 4.8× | 31,673 |
| Transaction of several statements (8) | 18,048 | 6,826 | 2.6× | 8,215 |
| The same, all on one row (8) | 5,775 | 6,826 | 0.85× | 2,205 |
| The same, as a serial transaction | 21,894 | (6,826) | 3.2× | |
| Bulk insert, 100 JSON documents a statement (4) | 312 | 195 | 1.60× | 137 |

A server cannot be level with a library on a lookup: of the 42 µs one
takes through the server, 2 are the engine's and the rest the way
there and back. Held in the application's process it is ahead of
SQLite on five of the seven, most where several threads read or commit
at once, and level with it on a lone durable insert, which is the
disk's sync on both. On the bulk insert of JSON documents its 99th
percentile is 0.68× SQLite's here, level with it on a disk held to 100
MB of writes a second (0.97×), and was ahead of it on the
continuous build's machine in the guard's last two runs (0.64× and
0.85×, after 2.07× in the run before them). It is behind on transactions that queue
for one row, where each waits for the disk's sync of the one before
it, as SQLite's do, and costs more beside that sync.
`serial` transactions, which tell their caller nothing before it is on
disk but let the code inside read the newest commit, share those syncs.
`docs/PERFORMANCE.md`, "The SQLite family", has what was measured and
why.

What each takes besides time, on the first six workloads:

| | this, embedded | SQLite | this, server | Postgres 16 |
|---|---:|---:|---:|---:|
| What it adds to a program; or what is installed | 2.4 MB | 2.0 MB | 3.2 MB | 48 MB |
| Memory when idle, nothing connected | 3.5 MB | 2.8 MB | 2.8 MB | 26 MB |
| Most memory held during the workloads | 17 MB | 52 MB | 15 MB | 66 MB |
| CPU for a lookup | 3.2 µs | 4.0 µs | 24.5 µs | 31.9 µs |
| CPU for a transaction of several statements | 107 µs | 58 µs | 193 µs | 230 µs |
| Data on disk afterwards | 6.2 MB | 4.0 MB | 6.3 MB | 30 MB, and 32 MB of log |
| Wakes when nothing is asked | never | never | never | nine or ten times a second |

For the two embedded columns, memory when idle is of a small program
that holds the database open, and the rows after it are of the whole
benchmark process, its client included; the two servers' leave their
clients out. SQLite is the smaller on disk and in an application's
binary, and cheaper for a transaction's statements. It held three times
the memory this database did: each of its connections has a page cache
of its own, where this database has one cache with one budget.
`docs/PERFORMANCE.md`, "Footprint", has how each figure was taken.

## Layout

```text
protocol/   values, expressions, queries, the wire format
            fixtures/vectors.json   golden vectors: messages and their bytes
clients/    rust/             the client Rust applications depend on (`hoie-database-client`)
            typescript/       the same client for Node, on node:net alone
            python/           and for Python, on the standard library alone
            go/ java/ csharp/ cpp/ swift/   and for those languages, each on its standard library
engine/     pages, trees, the log, transactions, query execution
server/     the server and the `database` command; `Embedded`, the same
            without a network, for an application to hold (`hoie-database`)
bindings/   node/, python/   `Embedded` under the TypeScript and Python clients
                             (`@hoie/database`, `hoie-database`); frames/, what all share
            c/               the same as a C library, with go/, csharp/, cpp/, swift/ on it
            java/            the same for Java, a module of its own
            wasm/            the same built for WebAssembly, for Node and browsers (`@hoie/database-wasm`)
bench/      the benchmark above
deploy/     kubernetes/       a cluster on Kubernetes: servers, routers, the volume they share
docs/       REQUIREMENTS.md   what the database has to do
            CLIENT.md         the client's contract, and SQL-to-API
            PROTOCOL.md       the wire protocol, byte for byte
            DESIGN.md         how it works and why
            SCALING.md        a proposed design: the cluster for big data
            OPERATIONS.md     running it: settings, backup, restore
            PERFORMANCE.md    measurements, their causes, and options
            DURABILITY.md     what a commit survives, beside Postgres, fault by fault
            durability/       the script that makes those faults on both servers
            incidents/        production incidents, their causes, and the fixes and tests they left behind
            UPGRADING.md      which server a client needs, and what each release asks of an application
            RELEASING.md      publishing the packages: a release, its checks, a new package
```

## Building and testing

```sh
cargo build --release          # target/release/database
cargo build --release -p hoie-database --features tls   # the same, able to serve TLS: 1.7 MB larger
cargo build --release -p hoie-database --features tls,cluster   # and able to be one of a cluster, or its router
cargo test                     # everything: minutes to build, seconds to run
cargo test --workspace --features hoie-database/tls,database-bench/tls   # and with TLS
cargo test --workspace --features hoie-database/tls,hoie-database/cluster,database-bench/tls   # and as a cluster
cargo test -p hoie-database --features tls,cluster,objects   # and with what a cluster shares kept in an object store
DATABASE_TEST_EMBEDDED=1 cargo test -p hoie-database --test scenario_ledger --test acid   # a server's tests, with no server: the directory held in the test's process
CRASH_SEEDS=2000 cargo test -p hoie-database-engine --test recovery   # a longer hunt
PLAN_SEEDS=2000 cargo test --release -p hoie-database-engine --test planner   # the same for the choice of a way in
FAULT_SCRIPTS=20 cargo test -p hoie-database-engine --test faults     # and another
SUMMARY_SEEDS=200 cargo test -p hoie-database-engine --test summary   # and one for summary indexes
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
| `engine/tests/summary.rs` | a summary index gives what the grouped query over the rows gives, after random inserts, updates that move rows between groups, deletes, rolled-back transactions, an index made over rows already there, and a restart; the newest of a group leaving gives the next newest; what it cannot keep exact is refused; a group's room is what the docs state, to the byte; `check` names the index it finds damaged. The table every crash and fault test writes (`engine/tests/common`) has one, with a sum of decimals of several scales, so each power cut, failed disk, replay and restore is checked against it too |
| `server/tests/untuned.rs` | the benchmark's statements written without their way in read what the tuned ones read |
| `server/tests/embedded.rs` | the database held in the application's own process: a client of the directory does what a client of a server does, on a runtime of several threads or of one; transactions from many tasks, of every kind, lose nothing; what it commits is there when the directory is opened again, by the application or by a server; one process has the directory at a time; a restore let go of before its end keeps nothing; a client in another language, handed its connections in place of sockets, is answered in the version of the protocol it greets with. (In `server/src/embedded.rs` itself, on a disk whose syncs a test holds open and fails: a serial transaction's caller hears nothing before the commit it read is on disk, and hears of the disk, not of what the transaction made of that commit, if it never is.) And with `DATABASE_TEST_EMBEDDED=1` the four scenario files, `acid.rs` and `optimistic.rs` run against a directory held this way instead of a server (249 tests) |
| `server/tests/durability.rs` | a server killed with `SIGKILL` under load, six times over, loses nothing acknowledged; one bit flipped in either copy of a stopped server's header loses nothing either; memory stays bounded with data many times the cache |
| `server/tests/tls.rs` | TLS on the TCP port: a client verifies the server by an authority or by the certificate itself and never falls back to the clear; a server that requires TLS refuses a greeting in the clear and says why; a renewed certificate is served without a restart |
| `server/tests/roles.rs` | roles and their rights: for each right, every statement that needs it, sent every way a statement can be sent, is refused a role that lacks only that right, with nothing changed, and answered one that holds it; a revoke binds prepared statements and open transactions; who may grant; roles across a restart and a dump |
| `server/tests/operations.rs` | dump under load, restore, a damaged dump refused, a restore cut off before its end keeps nothing, passwords, restarts |
| `server/tests/cluster.rs` | a cluster of real servers and a real router (`--features cluster`): a database let go when it has had no request, though its client is connected, and had back by the next connection, with its rows, indexes, counters and roles, many times over, and not by a connection without its password; one had back from the file its server kept, and from the archive when another server had it since, and never from a file that is no longer the database; databases spread over the servers; one database asked for at two servers at once, and one name created at two at once, each going to one; writers that load a database while the servers that have it stop under them, twice, and find every acknowledged commit and nothing else; a database not woken by a role without its password, nor by a name no database could have; a cluster administered as one server; a server killed with `SIGKILL`, back with every commit, then taken from by force, and back again with its copy set aside whole; a database taken up by another server without being copied, from the pages it is asked for. A sharded database: its shards made as databases and spread over the servers; one database to whoever connects, by any server, with statements sent on to their shards, read over all of them in order, and written across them on all or on none; a row a transaction across shards has set aside waited for, and no other; a transaction across shards that its server abandoned finished by the server that has the order, and sooner, by the server of the shard, for whatever waits for a row it holds, its own server if that is only slow still told what it did; one that is finished answered what it did though it cannot be taken out of the order; money moved between shards by many at once neither lost nor made, and transactions that read and write across shards serializable; queries that count and group asked of a sharded database and of a plain one with the same rows, and answered alike; a transaction sealed on a shard committed there by who sealed it and by nobody else, and one with a statement that failed committing nothing, through a server or by the client that knows the shards; a role told nothing of a table it holds no right on, in the shard map or by how a statement on it is refused, which is as for a table that is not there; a write that one server sends on to another run once, though its answer is lost between them, and a read asked again; the server that has a shard killed with `SIGKILL` while a writer runs, twice, each shard taking writes again on another server within ten seconds with every answered commit, and no server having taken a shard up for nothing; a server held still, in the middle of a commit or not, that goes on to find a shard taken over and answers nobody from the copy it has; a server that keeps a shard's log lost for good under a write load, every shard on three servers again with nobody acting, then the shard's own server lost too and the shard taken over by the follower in place of the first and the one left, with every answered commit; a server whose two followers are both lost giving their copies to others, with every commit it answered; the copies of every shard in three zones once a server of a third zone is there, and as a database is made; and not moved again and again when the only server of a zone is lost; and a shard left with one copy not taken up from it until an operator says so, the command saying first what it risks and changing nothing, and then the shard taking writes again with all that copy held; a server asked far more than another giving it databases until the two are asked about as much, with none given back, also where the other is slow to say what it answers, and every answered write there afterwards; and a database given to the server that answers the fewest requests, which has the most databases, and not to the one that has fewest. (In `server/src/cluster.rs` itself: a record read a moment ago known for the newest by the one after it, and the newest read where one was made since; the busiest server giving what brings it and the other nearest the average, alone, and nothing where it is not the busiest, not a tenth above the average or asked under two hundred requests a second; a server saying what it answers only where that has changed by an eighth, and nothing under ten a second; a server that does not look listed among the servers and not among those that say what they answer; nothing more given until the server given to has said what it answers since, or a minute has gone by, and a database given to a server not given away by it for a minute; a server that takes no connection, as one that was killed and is listed still, passed over for the next; followers chosen in zones none of a shard's copies is in, and a copy that shares a zone given where a zone has none; a server's zone said beside what it answers; and that a shard's one copy may be taken up alone said of one record only. In `server/src/follow.rs`: while a follower is replaced, a commit waiting for a majority of the copies the record names and of those it is to name. And on servers a test holds still in the middle of taking a database up: a greeting waits until the record gives the database to the server, and is told where it is if the record gives it to another, whose copy then goes with its own history and not the one it carried on; a server that is taking a database up promises it to no other, and is not taken from by the servers that keep its log, from before it writes the record that gives it the database; and what is left in an order is not finished from an order that is being taken up; and with requests that wait at a shard holding every connection to it, a transaction across shards told its outcome there, and one the shard missed brought to it.) And growing in place: a server on its own that joins a cluster with its directory as it is, also killed as it begins and started again, every write it answered there and its database then taken up by another server from the archive alone; a database made sharded where it is, of four shards, while it is written to, refused by name, with nothing changed, for a table left out or split by columns that are not the first of its primary key, its reference table whole on every shard, and asked again as it is; and with the server that has it killed at five moments of it and asked again until it is done, every answered write there once, in the shard its key says, and no row whose removal was answered; and clients whose shard map is from before a split reading, changing, removing and counting rows by their key, each reaching the row it names. And growing by itself: a database of one shard under a load that grows split with nobody asking, and its shards given to the servers added afterwards, each answering a share of its writes; and two shards that hold and commit little, on two servers, merged while they are written to, with every answered row there, a client whose map is from before the merge going on, and the shard that is gone refusing each statement as no shard of the map. And a shard moved by its log (with the archive and the catalog in the stand-in store): to a server that kept its log, and to one that kept none of it and is given it first, with every answered write there; and a query over every shard read in the moment such a move, or the take-over of a shard whose server is lost, has the record name the server that takes it up and that server has yet to: every answered row read, with the commits only the log's copies hold, none in the archive. (In `server/src/cluster.rs` itself: the shard split being the next in order, and only for a hot one of the fewest bits; the shards merged being the last and the one it was split from; splits and merges by themselves leaving every number below the count a shard and each key in one; a shard split past either figure and merged under a quarter of both; what a server says of its shards read as it was said; and a server given a shard that was asked more before it was split counted no busier than the server that gave it, which goes on giving to another.) |
| `engine/tests/scan.rs` | a query that counts or groups, its rows read where they lie (`--features cluster`): generated tables of every type of column, with NULLs, floats whose sum depends on their order, values kept outside their rows and rows written before a column was added, and queries of every shape, each run by the scan and by the executor and compared to the last bit and the text of an error, and where sums of floats do not depend on their order also read cut into runs, by one thread and by three; a table read in runs answering the same by however many threads, and as the rows do but for the rounding of its sums of floats; a sum of integers that passes the greatest on its way said so of a table read in runs; then what the scan leaves to the executor, one at a time. (In `engine/src/btree.rs` and `fast.rs` themselves: a tree cut into runs that hold each of its entries once, and a query's own runs cut at the keys inside them.) |
| `engine/tests/layers.rs` | a database's pages in the archive (`--features cluster`): taken up by another engine from the pages it is asked for, across the histories that carried it on, and restored to a moment from them; a server that keeps no more pages than it may; a stop before the archive has a checkpoint's pages; layers put together as they pile up; a history carried on restored to its first moments after that, with a copy of the other's log applied or without; a history carried on from its pages and a copy of its log, with no copy of the database written for it, by a server that keeps few pages, while the server that had it still writes to the archive and may remove nothing from it; a copy of the log with a gap before it refused; a history its last server writes another checkpoint of while it is taken up, taken up as of one checkpoint; each layer of the history carried on opened once to take a database up and once more by the database it then is, and not again for what is read from it; layers that hold a database half over again written as one, each page once, at the same checkpoint whether or not the server was stopped meanwhile, and a small database's left as they are; log files kept packed in the archive of a server that keeps its pages there, and as they were written by one that does not, and read as the same log. (In `engine/src/layer.rs` and `engine/src/packed.rs` themselves: a layer's pages packed each by itself and read as they were, and its name saying how many it holds; a damaged layer not taken for a whole one; layers put together holding each page once as the newest of them kept it, the others staying where they may not go; few pages held twice left alone; layers of any kind put together once they hold too much; a checkpoint's layer written twice read as the one that holds more; a packed file read as the file it was made from, from any byte to any other; one written in order and no file until it is finished; a damaged one not read as a whole one.) (In `engine/src/cached.rs` itself, on a data file a test holds still in the middle of a read or of a write: no page is let go under a read that began while every page was here; a write finds room for its page, and what a page written in part held, though pages were let go as it began; a page is not read from the file before its write is in it, nor taken for here when its write failed; and a block of bits that was never written says that none of its pages is here.) And a log read on from a checkpoint while it is written to, as a split catches its halves up: what its file is given past where the file ended when the read began, and the file begun after it, read too, each commit once. And a history taken up through four servers, whose file that names the history it carries on names every one under it, and is read alike when that file names nothing, as an earlier build wrote it, or what is not there. |
| `server/tests/moving.rs` | a database moved between two servers that share nothing: a held database takes no write by any way one comes, and reads go on; a database moves with its rows, counters, roles and password; writers that load a database through its move lose nothing they were told was committed and find nothing they were not; a move that fails leaves both servers as they were; a move whose connection to the destination is lost says what to look at, since the end of the restore may have reached it; a moved database is still in the archive of the server it left |
| `server/tests/moving_tls.rs` | one certificate for every server and every database's name; `database move` between two servers that require TLS; the router sending a TLS connection on by the name it asks for, without ending it |
| `server/tests/objects.rs` | an object store in place of a shared directory (`--features objects`), against a stand-in the tests run and can make fail, or a real store the environment names: what is asked of a store, and one writer of many taking a key that is free; a file of the archive an object once it has its name and nothing before, in one part and in several, and read back as written; a store that is busy asked again, one that made a write and lost the answer not taken for another's, and one that knows nothing of conditions refused; a server's archive kept in a store, checked whole, restored to a moment and after a drop; and a file read as far ahead as its reading asks, whole where it is small, its end fetched with its beginning, and a listing that stops at a name asking for no page past it. Built with `cluster` as well, `cluster.rs` keeps the archive and the catalog of every one of its clusters in a store |
| `server/tests/no_objects.rs` | a server built without the feature does not take a place in an object store for a directory: it does not start, and says how it is built with |
| `server/tests/no_cluster.rs` | a server built without the feature does not start as one of a cluster, and answers the requests of one by saying so |
| `engine/tests/faults.rs` | a scripted workload, killed before every operation it makes on the disk, with the power cut each way that differs, and again inside the recoveries; the disk full from each operation on; each operation failing once, a sync by losing what it covered; a disk that lies about its syncs. Nothing acknowledged is lost, and what a lying disk lost is seen as far as checksums can see. A copy of the data file's header damaged at rest loses nothing; a panic inside a commit, or at any operation of a checkpoint, stops the database and a restart holds every commit |
| `engine/tests/archive.rs` | the log kept in an archive, on the simulated disk: the server killed before every operation it makes on the data directory or the archive, the power cut three ways each time; the archive unreachable, full, and failing at each of its operations once; a restore cut before each of its own. Every acknowledged commit is in the archive or in a log file still kept, and a restore to a commit or a time holds exactly the commits made up to it. The archive lets go of what is older than it keeps, and is whole after a kill in the middle of that. No base is taken of a data file with a damaged page, a base that holds one is not restored from, and while none can be taken nothing is removed for its age. With `cluster`: a database let go is whole in the archive and in the file its server kept, and is the one that was held, never another that took its name meanwhile |
| `engine/tests/faults_archived.rs` | `faults.rs` again, whole, with an archive on the disk that fails |
| `server/tests/archive.rs` | a server process that archives, killed with `SIGKILL` under load four times, then restored to moments in the middle of the load; an archive taken away under a running server and given back; a dropped database restored; a page of a data file damaged where it lies, of which no base is taken and which the archive restores whole |
| `engine/tests/recovery.rs` | a random workload on a simulated disk that loses power at any write, keeping, dropping or tearing each unsynced write, with transactions open beside the writer; after every cut the database equals a model of what was committed and no page is lost |
| in `engine/src/engine.rs`, `server/src/lib.rs` and `server/src/session.rs` | a server nothing is asked of wakes for nothing: the thread that makes checkpoints and the task that hands freed memory back each look only while there is something to look for, and are woken by the commit or the request that gives them something; a connection's task, and what a statement allocates in an application that holds the database, stay the size they were made |
| `protocol/tests/vectors.rs` | the golden vectors are what the wire format is: 112 messages, each as the bytes this crate writes, and the limits `docs/PROTOCOL.md` states |
| `clients/typescript/test`, `clients/python/tests` | each client writes those same bytes and reads them back, its builders mean what the Rust builders mean, and every kind of request works against a real server (`npm test`; `python -m unittest discover -s tests -t .`); and with `DATABASE_TEST_EMBEDDED=1`, against a directory held in the test's process by `@hoie/database` or `hoie-database`, but for what only a server has |
| `clients/{go,java,csharp,cpp,swift}` | the same for each of those clients: the golden vectors, the builders, and every kind of request against a real server; and with `DATABASE_TEST_EMBEDDED=1`, against a directory held in the test's process by the package in `bindings/` of that language. The TypeScript client's suite also runs with `DATABASE_TEST_EMBEDDED=wasm` and `=wasm-browser`, against `@hoie/database-wasm` under Node's WASI and as a browser's page runs it. Each README says how |
| `bindings/node/test`, `bindings/python/tests` | the packages `@hoie/database` and `hoie-database`: a client of the directory is the language's client, and its owner; what was committed is there when the directory is opened again, after a close or after a process that ended without one; one process has the directory at a time; closing it ends the clients made from it; a database dropped is gone for the clients that held it (`bindings/node/README.md`, `bindings/python/README.md`) |

## Running

```sh
DATABASE_ADMIN_PASSWORD=... DATABASE_DATA=./data ./target/release/database serve
DATABASE_ADMIN_PASSWORD=... DATABASE_PASSWORD=... ./target/release/database create shop
```

`docs/OPERATIONS.md` has the rest: the container image, backup and
restore, memory.
