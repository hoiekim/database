# A cluster for big data: the design

**Status: phases 0 to 4 built, and of phase 5 its fan-out, its
scan, on every core of a server and by columns kept apart, its queries
in steps, and its reading of shards where they sleep; the rest
proposed.** What is built is said under
"Phases", phase by phase, with what it measured, and is described as
the code has it in `DESIGN.md` ("A sharded database", "Pages in the
archive", "Copies of a log", "Counting and grouping a whole table", "Columns
kept apart"),
`OPERATIONS.md` and `PROTOCOL.md`. Section 6 says of each of its parts
whether it is built; section 7 says of placement, splits, merges and
moves what is built and what is not.

## Goals

The embedded and server modes are built to be small: one process, a few
megabytes, for an application that would otherwise run a Postgres far
larger than it needs. That stays their rule. The cluster mode is for
the other end:

> **Hold and serve one database larger and busier than any one server,
> with transactions across all of it, and do it faster and in a smaller
> footprint than the distributed databases in common use, measured on
> the same machines.**

`cluster` is its own Cargo feature in the engine, the server and the
client, and a build without it has none of its code. So what the
cluster adds costs the other two modes nothing (G9).

| # | Goal | Today | Target |
|---|---|---|---|
| G1 | **Size.** One database larger than any one server's disk and memory | A database's data file must fit on its server's volume (10 Gi in `deploy/kubernetes/database.yaml`). Taking it up on another server copies all of it: 3.7 s at 980 MB (`PERFORMANCE.md`, "What a cluster costs") | Bounded by the object store, not by a server. Shown at 1 TB on servers whose volumes hold a tenth of it. A shard taken up on another server answers its first request within 500 ms whatever its size, the cold-start target `PERFORMANCE.md` already uses ("Against what a serverless database is asked for") |
| G2 | **Write rate that grows with servers** | One writer per database, on one server. On one 4-core host, 16 databases loaded 695k rows/s against 286k rows/s for one (the analytics study, "Sources") | Writes on one shard: the cluster's total durable write rate at 12 servers is at least 3.2× its rate at 3 (0.8 of linear) |
| G3 | **Transactions across shards**, atomic and serializable | None: no transaction spans two databases | TPC-C at its standard mix, with every consistency condition of its specification holding after the run. Transactions per minute per core at least 2× CockroachDB's and TiDB's, on the same machines and number of servers |
| G4 | **No answered commit lost when a server is lost**, disk and all, and writes go on without a person | The newest commits are on one server's disk until its log reaches the archive (`DATABASE_ARCHIVE_SECONDS`, 60). A killed server's databases wait for it; a lost one is taken back by hand (`database attach --force`) without those commits | Every answered commit is on a majority of three copies. The shards of a server that is killed or lost take writes again on other servers within 10 s, with nobody acting |
| G5 | **A smaller footprint** than the comparators, doing the same work | One node each: the cluster's server and router idle at 4.4 MB together, CockroachDB at 400 MB; binaries of 3.6 MB and 355 MB (`PERFORMANCE.md`, "Against CockroachDB") | At three or more servers under TPC-C: memory per server under load at most 1/4 of the comparators', idle at most 1/10, binary at most 1/10, and disk per warehouse no more than theirs |
| G6 | **Analytics over the whole database** | A query uses one core, at 0.8M rows/s on TPC-H's Q1 (the analytics study) | At least 20M rows/s per core on Q1, on every core of every server that holds the database, the total growing at 0.8 of linear with servers. Every TPC-H answer equal to DuckDB's |
| G7 | **Servers added and removed under load** | Servers come and go while applications run, but placement counts databases, not their size or load, and a busy database stays where it woke (`DESIGN.md`, "A cluster") | A server added takes its share of the load within a minute. No shard refuses writes for more than 1 s while it moves. A database nobody uses still costs no server anything (R-O17) |
| G8 | **One database to the application** | Splitting data is the application's own work, over several databases | One URL and the same three clients. A table names its shard key, or that it is copied to every shard, and nothing else in the application changes. A read on one shard costs what a read costs in today's cluster, within 10%; a write on one shard, that plus one round trip to a follower (section 4) |
| G9 | **Embedded and server modes unchanged** | | A build without `cluster` keeps its binary size, idle memory and CPU per request, as the benchmark guard already checks |

How each target is measured, and against which versions of which
systems, is "How it is measured". The comparators are CockroachDB and
TiDB for transactions, and ClickHouse, DuckDB and Spark for analytics.

### Not goals

- **SQL.** The cluster speaks the same typed protocol as the server.
- **More than one writer inside a shard.** A shard commits one
  transaction at a time, as a database does now; more writers come from
  more shards. This is what keeps a commit cheap ("Six decisions").
- **Order in real time across shards** (strict serializability).
  Transactions are serializable, and a transaction that finished before
  another began may still be ordered after it when they share no shard
  (section 5, "What a reader can count on").
- **Servers in several regions.** Copies are placed on different
  servers, and different zones where servers say their zone, in one
  region.
- **Joins between two large tables on a key neither is split by**, and
  `count(distinct)` across shards: both need rows sent between servers
  (a shuffle).
- **Reads from followers.** A follower keeps the log and nothing else
  (section 4).
- **Exclusive transactions across shards** (`db.exclusive`,
  `db.begin`). They hold a shard's turn between the client's requests,
  and across shards would hold several.

### Who it is for, and the rule for what goes in

Every feature of the server answers one rule: it goes in only if an
application this database serves needs it, or its absence blocks
adoption outright, and it is weighed against what it costs a server that
does not use it.

- **The application** is one whose data or write rate outgrows one
  server, and which today runs a distributed SQL database, or a Postgres
  or MySQL split by hand, for that reason. For it, a cluster without
  transactions across shards, without a second copy of each commit and
  without failover that needs no person, cannot be adopted at all: those
  are outright blocks, and they are what this design adds.
- **What it costs a server that does not use it** is nothing: every part
  is behind the `cluster` feature. What it costs a cluster that does not
  use a part (a database that is not split, say) is measured in the
  phase that builds the part.

Two features close to this design were built before, and declined
under that rule ("Sources"):

- **A standby**, a second server that followed the first. It was
  declined because no application ran a second server, point-in-time
  recovery covered losing data, it had no automatic failover and no
  encrypted stream, and it cost every server about 270 instructions per
  insert unconfigured. What changed: a cluster is many servers by
  definition, and G4 is an outright block for the application above.
  The copies of section 4 fail over by themselves, are encrypted where
  the cluster has a certificate, and exist only in a cluster build. They
  reuse the standby's central decision: a copy of the log is the same
  bytes at the same place in a file of the same number.
- **Parallel commits** inside one database. Declined because commits
  still took the turn one at a time, the rate on four cores did not
  move, and the gain was expected only at 16 cores or more. Nothing has
  changed for it, and this design does not build it: it raises the
  write rate with more shards, each with its one writer.

## Terms

- **Sharded database:** what the application names and connects to.
  It is made of shards.
- **Shard:** one of the databases a sharded database is made of. Each
  is a database as today: one writer, one log, its own files and its
  own history in the archive.
- **Shard key:** the columns that decide which shard a row is in.
- **Reference table:** a table copied whole into every shard.
- **Copy, primary, follower:** each shard's log is kept on three
  servers. The primary runs the shard; each follower keeps the log.
- **Majority:** two of the three copies.
- **Term:** a number kept in a shard's record in the catalog, higher
  for each primary of the shard than for the one before. Every record of
  the shard's log carries the term of the primary that appended it.
- **The order:** a log, per sharded database, of the transactions that
  touch more than one shard. One of its records is an **entry**, at a
  **position**.
- **Layer:** the pages one checkpoint wrote, kept in the object store.
- **Coordinator:** a server that sends the parts of a request to the
  shards and merges what they answer.

## Six decisions

Everything below follows from these.

1. **One writer per shard.** It is what the speed and the footprint
   rest on now: no row locks, no deadlocks, no versions kept per row,
   and a commit that is one record appended to one log. In this
   repository's benchmark the cluster answered 4.0 to 13.1 times as
   many requests a second as CockroachDB, one node each
   (`PERFORMANCE.md`, "Against CockroachDB"). The comparators
   spread a table over servers by giving every row a timestamp, every
   write an intent, and every range of keys its own consensus. Building
   that here would bring those costs with it.
2. **Order first, then run.** A transaction across shards is given a
   place in an order before it runs, and every shard it touches runs its
   part at that place. Each shard keeps its vote in its own log, and the
   outcome is what the votes say, whoever reads them: so no coordinator
   decides it, and none has to survive to tell it. While a shard waits
   for the others' votes it holds only the rows its part touches, never
   its turn (section 5).
3. **A majority holds every answered commit, and no clock decides who
   has a shard.** A timeout says when to look for a new primary;
   promises from a majority decide who it is, and the catalog's one
   operation records it (section 4).
4. **The object store holds the pages, and a server holds what is in
   use.** A server's disk is a cache. Moving a shard, taking one up,
   splitting one and reading one that sleeps then cost what is read,
   not what is stored (section 3).
5. **Clients send each request to its shard, and the router stays a
   pipe.** It reads one name from a connection's first bytes, ends no
   TLS and holds no key, as now (section 2).
6. **All of it is behind `cluster`.** A server on its own, and the
   embedded engine, are what they are now (G9).

## Where it starts

What today's cluster is (`DESIGN.md`, "A cluster"; `OPERATIONS.md`, "A
cluster"), and what of it is kept:

| Today | Kept? |
|---|---|
| A database is whole and on one server, or on none and all in the archive | A **shard** is, and a database is made of shards (section 1) |
| The catalog: a record per database, replaced by a write that fails if the record's number exists (a hard link, or `If-None-Match: *` in an object store) | Kept, and it also keeps each shard's term, primary and followers, and the shard map |
| The router reads the database's name from the first bytes, gives the database to one server if none has it, and copies bytes from then on | Kept, and still a pipe. It sends a connection for a shard to the shard's primary, as it sends one for a database now, and one for a sharded database's own name to any server, spread across them (section 2) |
| A database nobody uses goes to the archive and costs no server anything (R-O17) | Kept, for every shard of every database |
| Taking a database up copies its base and replays its log, in time in proportion to its size | Replaced by pages read as they are needed (section 3) |
| One copy of the newest commits, on the disk of the server that has the database | Replaced by three copies of the log (section 4) |
| Placement by count, with no measure of load | Replaced by placement by load (section 7) |
| `Database::hold`: a flag every writer looks at, which stops writes before a database is let go | Kept, and used to hand a shard's primary over (section 7) |

## The design

### 1. Sharded databases

*For G2 and G8.*

**A sharded database is made of shards.** The application sees one
database: one name, one password, one set of roles, one set of tables.
It is created with a number of shards, a power of two:

```sh
database create shop --shards 64
```

Each shard has a name of a form no user can create: the engine already
keeps names with two dashes in a row for itself
(`check_database_name`). A database not created sharded stays as it is:
one database on one server, as R-O16 and R-O17 say now.

**Every table is either split or copied.**

- A **sharded table** names its shard key: the leading column or
  columns of its primary key. A row is in the shard its shard key's hash
  names.
- A **reference table** is copied whole into every shard. It is for
  small tables that are read beside the others and seldom written:
  TPC-C's items, a list of countries, the plans tenants are on. Reading
  it is local to each shard. Writing it changes every shard at one
  place in the order, with the same values on each (section 5).

**Which shard.** The shard key's values are written as values are on
the wire (`PROTOCOL.md`), in the form their columns store them in, and
hashed with a fixed hash: FNV-1a over those bytes, then mixed, so that
numbers in a row do not share their low bits. Each shard holds the keys
whose hash ends in the low bits of its number. Each shard has its own
number of bits, so one shard can be split in two without the others
(section 7). The bytes are the wire's and not the engine's keys'
(`keys.rs`), as first written here, because every client works the
hash out too, and all three have the wire's form of a value and none
has the engine's. For the same reason a shard key's columns are of the
types whose values have one form on the wire (bool, int, text, bytes,
uuid, timestamp, date), and a statement names a row's shard only where
it gives each of them as a value of its column's type.

**What a table of a sharded database may not do**, each refused when
the table is created:

- **A unique index without the shard key.** With it, two rows that
  agree on the index agree on the shard key, are in one shard, and that
  shard checks the index alone. Without it, every insert would have to
  ask every shard.
- **A foreign key that crosses shards.** A sharded table may point at a
  table split by the same key, with that key among the foreign key's
  columns, or at a reference table. A reference table may point only at
  reference tables.
- **An `auto_increment` counter dealt from one sequence.** Each shard
  deals numbers by stride: the shard whose low *d* bits are *b* gives
  *b* + 1, *b* + 1 + 2<sup>*d*</sup>, *b* + 1 + 2·2<sup>*d*</sup>, and so
  on, the numbers one more than those whose low *d* bits are *b*. So
  numbers start at 1, as they do now, are unique across the database,
  and rise within each shard, not across shards. When a shard is split,
  each half deals from its own stride, starting above the highest number
  the shard had given.
- **An `auto_increment` column in a shard key.** Which shard a row is in
  has to be known to whoever sends the row, so its shard key is given
  with it: an id the application makes, or a random one.
- **An `auto_increment` column in a reference table.** Its numbers would
  have to be the same on every shard. But a shard's counter also skips
  the numbers it gave to transactions that did not commit (an insert
  that failed, a fork that conflicted), and those differ from shard to
  shard. A reference table's rows take keys the application gives, or
  random ids, which are the same on every shard (section 5).
- **A volatile table.** What a transaction across shards writes is
  made on each shard from that shard's log (section 5), and a volatile
  table's rows are in no log.

**Rows written together should share a key.** The database does not
check this, but an application's speed depends on it. A transaction on
one shard costs what a transaction costs now; one across shards costs
section 5. About 11% of TPC-C's transactions touch two warehouses
("Sources"); split by warehouse over many shards, nearly all of those
touch two shards (G3).

### 2. Routing

*For G2, G5 and G8.*

**The shard map** holds the shards and their hash bits, each table's
shard key or that it is a reference table, and a version. The shards
and their bits are in the catalog, in the sharded database's record,
beside the records that say where each shard is. How each table is
split is kept by each shard with the table itself, so that a table and
its key are made, and dropped, in one commit of the shard: kept in the
catalog apart from the tables, as first written here, one could be
changed without the other by a server that died between the two. The
map changes only at a place in the order (section 5), so every shard
changes it at once, and its version is that place.

**A client sends each request to its shard.** A client connects as now,
with the database's name and password. The server it reaches says in its
welcome that the database is sharded, and gives the client the map when
it asks. From then on:

- **A request that names its shard** goes on a connection to that
  shard, through the router, which reads the shard's name as it reads a
  database's now. These are: a query whose range fixes the shard key, by
  the primary key or by an index that begins with it; one that names no
  way in whose filter gives the shard key one value, and fails on no
  row (section 6, "Skipping shards"); an insert whose rows all fall in
  one shard; an update or delete by key or by such a filter; and a
  batch of such statements for one shard. A query inside such a statement
  (a join, a query in an expression) must itself read a reference table
  or name the same shard; else it goes to a coordinator. Such a request costs what it costs now (G8).
- **Anything else** goes to a **coordinator**, which is any server of
  the cluster: a connection with the sharded database's own name is
  sent by the router to any server, spread across them. The coordinator
  sends each shard its part, merges the answers (section 6), and appends
  to the order what has to be atomic (section 5).

**The router learns one thing.** Today, when a connection names a
database, the router gives the database to one server if none has it and
sends every connection for it there; a connection for no database goes
to the first server that answers (`placed` and `route` in `route.rs`). A
shard is routed the same way, to the primary its record names. A
sharded database's own name, whose record says it is sharded, is not
given to a server: each connection for it goes to the server the router
has sent the fewest such connections to lately, counted as it now counts
the databases it has just placed (`Recent`). It still reads one name,
ends no TLS and holds no key.

**A shard refuses a request for a key that is not its own**, and says
which version of the map it has. The client reads the map again and
sends the request again. A request refused this way was not carried
out.

**What a client learns** is the hash, the map, to read the map again
when refused, and to carry a transaction that touches several shards:
its time, from the first shard it touches to each of the others
(section 5), and each shard's ticket for its sealed part to a
coordinator at commit. Fan-out, merging and ordering are done by the
server, so they are written once and not in every client. A client that
knows none of this still has the whole database: it sends everything
to a coordinator, which sends each statement on and carries the
client's transactions as a client would, on connections of its own to
the shards, at the price of that hop. Every client learns it: the Rust
client and the clients in the other seven languages alike.

### 3. Pages in the object store

*For G1, G5 and G7. Section 4 depends on it.*

Today a database is a data file on its server's volume. The archive
holds what restores it: a **base**, a whole copy of the data file, and
the log since, which is logical (`DESIGN.md`, "The archive"). Taking it
up elsewhere copies the base and replays the log, so it costs time in
proportion to the database's size.

**Each checkpoint writes a layer.** Between two checkpoints the engine
knows which pages changed, and writes them to the data file at the
checkpoint, or earlier when there are too many (`DESIGN.md`,
"Checkpoints and recovery"). In a cluster, each checkpoint also writes
the pages that changed since the one before to the archive, as one
object: the pages, each packed by itself (section 6), and after them
an index of which pages the object holds and where each lies. A base
followed by its layers, in order, is every page of the shard as of
each checkpoint. A page is read from the newest layer that holds it,
or else from the base.

**A shard's data file becomes a cache.** A shard taken up on a server
starts with no pages. A page is read from the object store the first
time it is asked for, checked against its checksum as every page is
read now, and kept on the server's disk. Pages a writer changes are
written to the local file at checkpoints, as now. A page that has not
changed since its layer may be dropped when the server's disk budget for
cached pages is full, the least recently used first. So a shard is
bounded by the object store, and a server's disk by its budget.

**Taking a shard up costs what its first queries read.** A shard that is
let go ends with a checkpoint whose layer is written. A server that
takes it up reads the layers' indexes and nothing else before the
first request: within 500 ms whatever the shard's size (G1). What it
reads is six bytes for each page changed since the newest base, so
the bound is on that and not on the shard: a history that has gone
long without a base, on a shard most of which has changed, takes
longer, and the remedy is the base.

**Layers are put together as they pile up.** One layer for each
checkpoint would be thousands between two bases, and whoever takes the
shard up reads every index. So sixteen layers of a kind in a row are
written again as one, which holds each page once, and removed: a
history then holds a few dozen however long it runs, and each page is
written to the archive a few times over, not once for every sixteen
checkpoints. That bounds how many layers there are, and not what they
hold: a page that every checkpoint writes is in every layer of
sixteen, and under TPC-C a shard's layers came to hold it nearly
twice. So once a shard's layers hold more than one and a half times
the pages it has, they are all written again as one, each page once.
Each layer's name says how many pages it holds, so nothing is read to
know. The pages then take at most one and a half times the shard in
the store, for at most two more copies of each page a checkpoint
writes. A base is still made by the server that has the shard,
from its own file, when the newest is as old as the archive keeps
(`DATABASE_ARCHIVE_DAYS`); making one from the last base and the
layers after it, in the store and away from any server, as first
written here, is not built, and a shard whose pages are mostly not on
its server pays for a base by reading them. Restoring to a moment
works as it does now: a base, then the log; or, for a history with no
base yet, the pages it was taken up with.

**A shard taken up is a new history that carries the old one on.**
First written here as one history that servers hand on. But the rule
that keeps two servers from writing one history (`DESIGN.md`, "The
archive": a database restored is a new history, under a new uuid) is
what a takeover needs too (section 4): what a server that was thought
dead still writes must land where nobody reads it. So a history names
the one it carries on and the log file of it that it begins at, and
its pages are its own layers' and, under them, that one's as of then.

**A layer is never changed once written.** So a query reads a shard
that no server has, as of its last checkpoint, straight from the store,
without taking it up (section 6). And a shard is split without its
pages being copied (section 7).

**What it costs.** One object is written per checkpoint per shard. A
checkpoint runs when the log passes 8 MiB, after five quiet seconds,
and when the shard is let go. The first read of each page after a shard
moves is a request to the store, tens of milliseconds on S3; the cache
is for every read after that. With the archive in a directory rather
than a store, the same objects are files, as the archive's are now.

**What it does not change:** the log, the rule that a log file leaves a
server only once the archive has it, recovery after a crash, and the
embedded and server modes, which keep their data file as now.

### 4. A replicated log, and failover

*For G4.* Built as this section says, which is not as it was first
written: see "Why not Raft's log" at its end.

**Every shard's log is kept on three servers.** The shard's primary
sends what it has synced to two **followers**, each on another server.
A follower writes it to its own copy of the log file, the same bytes
at the same place in a file of the same number, syncs, and says how
far it has. A commit is published to readers, and answered, once it is
on a majority: the primary's disk and one follower's. Commits share
these waits as they share syncs now, so the rate stays the same, and
each commit waits one round trip more.

**A follower keeps the log and nothing else.** It has no data file, no
page cache and no queries. The shard's pages are in the object store
(section 3), so a follower needs only what was committed since the last
layer. That is what makes three copies cheap: the data is kept once in
the object store (which keeps copies of its own) and cached by one
server. A design of whole copies keeps it three times on disk and in
three caches (G5).

**A history's log has one writer.** A server that takes a shard over
does not go on writing the log it took. It applies that log to the
pages the object store holds and begins a history of its own, as a
server that takes up any database does (section 3), and the log it
writes from then on is that history's. So every copy of a history's
log is a beginning of the one log its primary wrote: the longest copy
holds all the others, and two copies never differ in what they hold at
a place.

**Terms.** A shard's record in the catalog names its primary, its
followers and its term. The term is a field of the record, not the
record's own number, which goes up by one with every record as now.
Every message from a primary carries its term, and a copy refuses
whatever comes in a term older than one it has promised. The log's
records carry no term: there is nothing in a history's log for one to
tell apart.

**Taking over.** A follower that hears nothing from the primary for
three seconds becomes a candidate:

1. It takes a term higher than the record's and than any it has
   promised, keeps it on its disk, and asks the shard's other copies,
   the primary among them, to promise it and to say where their logs
   end. A copy promises a term only if it is higher than every term it
   has promised before, only for the history whose log it holds, and
   not while it has itself heard from the primary lately; it keeps the
   promise on its disk. Once it has promised, it refuses what comes in
   older terms. A primary promises only while no follower answers it,
   and having promised commits nothing more in its term.
2. With promises from a majority of the servers that hold the log,
   itself included, it takes the longest log among them, and copies
   what it lacks from the copy that has it. Without a majority, as
   when two candidates split the copies between them or a copy does
   not answer, it waits a while of its own and starts again at step 1,
   with a higher term.
3. It writes the shard's next record in the catalog, naming itself
   primary, with its term. The record is made only if no record of that
   number exists, so of two candidates that got this far one writes it
   and the other stops.
4. It takes the shard up from the newest layer and the log it holds,
   as a new history whose first layer holds what that log changed, and
   writes the record that names the history. From then on it serves,
   and sends its own log to the other two.

**Between step 3 and step 4** the candidate has the record and not yet
the shard: the log is being replayed and a layer written, which takes
a second or several. Three things hold meanwhile.

- *It answers nobody from what it has.* The files it makes are a copy
  of the shard that becomes the shard with step 4's record, and not
  before: until then the record can still give the shard to another
  server, and the copy then goes. A greeting for the shard waits for
  the record, and what is left in an order is not finished from a copy
  of the order.
- *It gives no other server its word.* It is itself a copy that hears
  from no primary, and a second candidate that asked it then would be
  promised, and would write the next record over step 3's. So from
  before it writes step 3's record until step 4 is done, it answers a
  request for a promise with `Unavailable`, and a candidate that is
  told so stops there, whatever the others would promise: the server
  that has the record is at work. If that server dies at it, it
  answers nothing, and the others decide as for any server that is
  lost.
- *It reads the old history as of one checkpoint*, the newest there
  was when it began. The old primary may be alive, or back: it hands
  its files to the archive under the old history, a checkpoint's pages
  among them, at any moment (below). A page read from that checkpoint,
  among pages of the one before, would be of another moment than
  theirs. A log file the archive has whole by then is taken from
  there, and holds what the copies hold and what the old primary wrote
  after: the same log, further on.

A copy that the record gives to another server after all, which only
an administrator's force does now, goes from the server with the
history that was made for it. The history it carried on is not ended
with it: that one is the shard's, and whoever has the shard reads its
pages.

**A layer waits for the majority.** A log file is ended only once all
of it is on a majority, and a checkpoint's pages are of commits in
ended files. Otherwise a primary could store pages that hold a commit
the next primary does not have.

**Why no answered commit is lost.** A commit is answered only by the
server the record names, with the history the record names, and every
answered commit is on a majority of the three copies of its history's
log. Any majority that
promises a later term includes a copy that has it, and the longest log
among them has all that any of them has, so step 2 takes a log that
has it. From the promises on, the old primary can add nothing that
counts: neither the candidate nor the copy that promised takes its
records, and with one copy it has no majority. It may lead again only
by writing the next record itself, in a term past the promise, and
then the candidate's record in step 3 is not made: the catalog lets
one of the two through.

**The old primary**, alive but cut off, cannot answer another commit.
When it reaches a copy again it learns of the later term, reads the
catalog, and stops serving the shard: from then it answers nobody from
what it has, on a connection it had or on a new one, whoever asks.
Until then a read it answers is of the shard as it was when it was cut
off, since nothing here expires with time ("Leases for failover",
under what was rejected). What it holds of the old history beyond what
the new primary took was never answered, or seen by a reader. It hands
its files to the archive under the old history at once, and becomes a
follower of the new one. If it was in the middle of a commit, that
commit is not made and the shard has stopped there, as after a disk
error: its files are handed over when the server next starts, and
nobody is answered from them meanwhile. It removes nothing from the
old history in the object store once the shard is another's: the new
history reads the old one's pages as of the moment it began, until it
has a base of its own (section 3).

**A primary that starts again** after a stop may hold, at the end of
its log, a commit that no follower has and nobody was answered for.
It serves once a follower has all its log held, or after three seconds
without one: a reader is not shown what a takeover would not have.

**No clock decides who has a shard.** A timeout starts a candidate, and
the wait of step 2 keeps two candidates from splitting the copies
again and again; the promises decide, and the catalog records it. A
candidate that starts too early, against a primary that was only slow,
takes a term the old primary then cannot write in: the shard moves, and
no commit is lost or answered twice. This keeps the part of today's
rule that matters for safety: "no clock and no timeout decides who has
a database" (`OPERATIONS.md`, "The shared directory"). It gives up the
part G4 cannot live with, for the shards: that a dead server's
databases wait for it.

**What a takeover costs:** the wait before a candidate starts (three
seconds, and up to half as much again so that two do not start
together), one round of promises, one record in the catalog, the
replay of the log since the newest layer (about one checkpoint's
worth, since a checkpoint runs once the log passes 8 MiB), one layer
written, and reads from the object store until the cache is warm. The
target is writes again within 10 s (G4).

**Each shard's three copies are on three servers.** The stream between
them is encrypted where the cluster has a certificate, and servers
prove themselves to each other as `database move` does now: the
administrator's password, under TLS, to a server that shows exactly the
certificate the servers share (`OPERATIONS.md`, "Moving a database to
another server").

**Who has copies.** The parts of a sharded database made in a cluster
of three servers or more. A database that is not sharded has none, and
pays nothing for any of this: its commits wait for its own disk, as
they did (G9, and the figures of `PERFORMANCE.md`, "What a cluster
costs").

**A copy that is lost is replaced.** A follower that has not answered
the primary for a while (`DATABASE_REPLACE_SECONDS`, 30) counts as
lost; the catalog does not mark it, since a killed server's file stays
there and one stopped in good order is often back at once. The primary
chooses another server that takes a connection, and sends it its log
from the oldest file it has, which is all a copy needs since the pages
are in the object store. Meanwhile a commit waits for a majority of
both sets of copies, the record's and the one it is to name; once the
new follower has all that was answered before it began, one write of
the shard's record names it in place of the lost one, and a commit
waits for the new set alone. A takeover at the same moment writes the
same record number, and the catalog lets one of the two through. A
primary that has lost both followers replaces both, since every commit
it answered is on its disk. In a test of five servers, each a process
on one machine, with `DATABASE_REPLACE_SECONDS` at 2 and the database
written to all the while, every shard was on three servers again 5.6
to 6.5 s after one was killed and its volume removed; the shard's own
server then lost as well, the shard took writes again on the follower
in place of the first and the one left in 3.4 to 4.0 s, with every
answered commit (five runs each; `PERFORMANCE.md`, "When a server is
lost for good").

**The last copy, on purpose.** A follower whose primary and other
follower are both lost holds no majority, and its copy may lack a
commit the two held. It never takes the shard up on its own. `database
last-copy` says, for each shard, which of its three servers answer and
what taking it up from the one copy left would lose, and with `--yes`
writes into the shard's record that this record may be taken up from
one copy; any later record says it no more. The follower then takes
the shard over without a promise and chooses two new followers.

**Copies by zone.** Each server says its zone in its file in the
catalog (`DATABASE_ZONE`), and a shard's followers are chosen one at a
time in a zone none of its copies is in yet, where there is one. So
with servers in three zones every shard's three copies are in three,
and a shard whose copies share a zone, made before the third zone's
servers came, gives one of them to a server there as a lost one is
replaced, and only there: a copy is not moved within the zones it has.

**What is not built.** A copy is replaced when its server is silent,
not when its disk is slow or full; and a shard of a cluster of three
servers that loses one has nobody to give the copy to.

**Why not Raft's log.** This section first proposed Raft's rule: each
record carries the term it was appended in, a candidate takes the log
whose last record has the highest term, a new primary cuts from the
other copies whatever differs from its own, and a record of an earlier
term counts only once a record of the new term follows it (Figure 8
of Raft's paper). All of that exists because Raft's new leader goes on
appending to the log it inherited, so logs can fork. Here section 3
already makes a database on another server a history of its own, with
its own log, and the object store already holds the pages a log is
applied to. Taking over as a new history means a history's log never
forks, and the rules that keep forked logs apart are not needed: a
copy is a prefix, the longest wins, and what was taken is in the
object store, under the new history, before the catalog names it.
What it costs is a layer written at each takeover, and that the old
primary's unanswered tail is kept in the archive under the old history
and not cut away.

### 5. Transactions across shards

*For G3.*

A transaction that touches one shard commits on that shard as now, and
waits for nothing in this section. A transaction that touches several is
first given a place in the **order**, and every shard it touches runs
its part at that place. Every shard runs the same entries in the same
order, so no two of them are ordered one way on one shard and the other
way on another, and nothing is locked to prevent it. The shards then
decide the outcome among themselves, each keeping its vote in its own
log, and no coordinator decides for them. While they wait for each
other's votes, each holds the rows its part touches and lets its turn
go. This follows Calvin
("Sources"), which asks two things of a database, and this engine
already has both:

- **Each shard commits one transaction at a time** (the write turn,
  `DESIGN.md`, "The server").
- **A transaction's work is known before it is run.** A batch is sent
  whole. An optimistic transaction's requests are kept by the server,
  each with a digest of its answer and with what it drew (random ids,
  counter values), so that it can be run again at commit
  (`DESIGN.md`, "Transactions").

**The order.** Each sharded database has one, kept as a database of
its own: one writer, and three copies of its log (section 4). It is a
database like any other, with two tables, and appending an entry is a
commit of it: entries are small, and many share one sync. An entry
holds:

- its position, one more than the last;
- the shards it touches, and for each, the position of the last entry
  that touched that shard, so that a shard brought an entry knows
  whether it missed one before it;
- its time, which `now()` reads on every shard as the shard runs its
  part: for an optimistic transaction, the time fixed when the
  transaction began ("What a reader can count on"), and for a batch, the
  time the order gave the entry;
- the role its statements run as;
- each shard's part: a batch's statements for that shard, or the
  ticket under which the shard keeps an optimistic transaction's
  requests, with their digests and what they drew ("An optimistic
  transaction's part").

An entry stays in the order until every shard it touches has recorded
its outcome and the server that put it there has heard it, which then
takes it out: the order holds what is in flight, and each shard's log
holds what was done.

**An optimistic transaction's part.** The transaction begins on each
shard its statements come to, as a fork there, and at its commit each
shard **seals** its part: ends the fork without committing it and keeps
its requests, each with a digest of its answer and with what it drew,
under a ticket it gave the client when the transaction began there. The
client gives the tickets to a coordinator, which puts them in one entry,
in the same round trip as the seals: a shard brought the entry before
its part is sealed waits for the seal while the transaction is open on
its connection, and votes no once it has ended unsealed. The parts were first written
here as bytes the shard seals and the client carries, kept by the order,
so that a new primary could run them. Kept by the shard, nothing a
client could alter has to be trusted (the role the requests run as, what
they drew), and the statements cross the network once and not four
times. The price is that a shard which has lost them, by a restart or
after a minute, votes no: the entry does not commit, and the client runs
the transaction again, as it does after any conflict.

**A statement that reads another shard.** A statement may read rows of
another shard than the one it writes: a New-Order's order line, written
on the shard of the warehouse that orders, holds text from the stock row
of the warehouse that supplies it. Sent as one statement of a batch it
is refused. The application reads the row first, in an optimistic
transaction across the two shards: the shard that was read then votes on
what it was read, and the value goes to the shard that writes in the
statement itself. Having the coordinator take such a statement apart,
and one shard send another what it read before the other runs, as first
written here, would spare the application that; it is not built, since
the transaction it would serve already has a way.

**Running an entry.** Whoever puts an entry in the order then carries it
to the shards: the coordinator, or, if that server dies or cannot reach
a shard, the server of a shard on which somebody waits for the entry,
or, if nobody does, the server that has the order, which looks every
little while for entries that have been in it too long. Each brings the
entry to the primary of each shard it touches, as the catalog names it,
and again to a new primary until the shard has recorded the entry's
outcome. Each shard takes its entries in order of position, and a shard
brought an entry before the one before it waits for that one, and, if it
runs none for a while (200 ms), says so and is brought that one first:

1. **Run.** When the shard has run every earlier entry, it takes its
   turn and runs its part. For a batch, it runs the statements in order.
   For an optimistic transaction, it runs the requests it kept again and
   compares each answer's digest with the one recorded: taking the
   fork's writes as they stood where nothing was committed since, as a
   server does for a transaction of one database, is not built, since
   the fork's reads and writes were not noted as a part's are. The shard's
   **vote** is yes if every statement succeeded, every digest matched
   and every `expect` it can check alone was met. A statement sent to
   every shard (below) has its `expect` checked on the sum, so the vote
   carries the number of rows it affected here.
2. **Vote, and let the turn go.** It appends one record that names the
   entry's position and holds its vote, what the part answered, what the
   part wrote, as a transaction's record in the log holds its writes,
   and the rows it read and wrote: their keys, the runs of keys it read
   through, or, for a statement that reads otherwise (by an index, by a
   filter), its tables. The part's writes are not made, and the turn
   passes on at once. Those rows are **set aside** until the outcome: a
   commit of the shard's own that would write one of them waits until
   then, and so does a later entry whose part would write one of them,
   or read one this entry is about to write. A commit that only reads
   them reads them as they were, and comes before the entry in the
   shard's order. Once a majority of the shard's copies has the record,
   and with it every commit before it, the shard answers whoever brought
   the entry with its vote.
3. **Decide.** When whoever brought the entry has every shard's vote,
   the outcome is what they say: the entry commits if all are yes and
   every sum is as expected. It tells each shard, which takes its turn
   and appends a record of the outcome. If the entry committed, the
   shard makes the writes its vote holds, as it makes a transaction's
   from the log after a crash: on rows no commit has written since,
   because they were set aside. Either way the rows are let go.

The coordinator answers the client once every shard's record of the
outcome is on a majority of its copies. So a commit is on disk, on every
shard it touched, before the client hears of it. A shard holds its turn,
per entry, for running its part once and for making its writes, and
never across a sync or a message to another server.

**Who decides.** Nobody: the outcome is a function of the votes, and
each vote is in its shard's log before anyone hears it. Whoever brought
the entry reads the votes and tells the shards what they add up to; if
it dies between the two, the next to bring the entry is given the same
votes again and tells the same outcome, and a shard that already has
the outcome says so, which settles it for the rest. A shard keeps what
its part answered with an outcome that committed, for as long as it
keeps the outcome: so the entry's own server, if another settled the
entry before it heard every vote, is given each shard's answers when it
asks again, and answers its client what the statements did, as it would
have. For that the entry stays in the order when another settles it on
the way to a later one: a shard lets go of the outcomes of entries that
have left the order, and of no other. Votes were first
written here as sent by each shard to the others. Carried by whoever
brings the entry, they take 2*n* messages for *n* shards where that
took *n*², a shard never has to find another shard, and nothing new has
to survive a failure, since whoever brings the entry holds nothing that
is not in a log.

**The part is run once.** Section 5 first had a shard run its part to
vote and again to write. What the part wrote the first time is instead
kept with the vote and made at the outcome. It is the same writes, since
nothing the part read or wrote can have changed in between; the shard
does the work of the statements once instead of twice; and a new primary
needs nothing but its log to finish an entry it voted on.

**Why the turn is let go.** Section 5 first had a shard hold its turn
from running its part until the outcome, through the sync of its vote
and the exchange of votes. Measured on a model of it built on the engine
(`PERFORMANCE.md`, "Transactions across shards: what the order costs a
shard"), with transactions of New-Order's weight and 250 µs between
servers, a shard then kept 0.47 of its commit rate when 11% of
transactions crossed shards, and 0.62 at best with votes grouped, sent
before their sync, and run ahead of waiting commits. With the turn let
go it kept 0.80 on the same day, and 0.87 in runs of their own. Without
votes at all it kept 0.93, but votes cannot go: nearly any part can
fail where the others succeed (a key taken, a decimal past its
precision, an `expect` not met), and each shard knows that only of its
own.

**A reference table stays the same on every shard.** A write to it is
an entry, run on every shard at the same place and on the same rows,
and everything it draws is the same on each. Its `now()` is the entry's
time. Its random ids are drawn, in the order its statements run, from a
seed every shard makes alike of the entry's position, its time and the
statement's number; in an optimistic transaction they are the ones its
first run drew, which travel in the entry and are given again on every
shard. It has no counter (section 1). A write to a sharded table draws
its random ids on its own shard, as now: no other shard has its rows.

**Why a vote survives a failure.** A shard gives its vote only once a
majority of its copies has it. So the copy that takes over after a
failure (section 4) has the vote, with what the part answered and
wrote and the rows it set aside: they are in its log, and in its
catalog from the next checkpoint on, as its roles are. As soon as it
has replayed its log those rows are set aside again, so that no commit
of its own writes one of them before the outcome; and whoever brings
the entry again is given the same vote. If the entry committed, the new
primary makes the writes the vote holds, on rows nobody has written
since. A primary that is cut off from its copies, once a majority has
promised a newer term, cannot get its vote onto a majority, so it gives
none. No outcome rests on a vote cast on state that a newer primary has
since changed. That is what lets an entry wait for a vote rather than
for a server.

**When something fails.**

- **A shard's primary dies before it votes:** the entry's other shards
  may have voted, and then hold the rows their parts set aside until the
  new primary votes, which section 4 bounds at 10 s. Their turns are
  not held: their other commits go on. If the new primary's log has
  the old primary's vote, as it does whenever a majority had it, it
  gives that vote, as above. If not, nobody was given the vote, and
  the new primary runs the entry as any primary does. This is the one
  place where a failure on one server stops writes on another, and only
  writes to rows an entry in flight with it set aside.
- **Whoever brought the entry dies**, between the entry's commit in the
  order and the last shard's record of its outcome: the entry is still
  in the order. The first who waits for one of its rows more than a
  second after it came to the shard has the server of that shard bring it
  again, so that writes to those rows wait for about that long, where
  the order and the entry's other shards are on servers that are up.
  Whoever brings a later entry to a shard that has not run this one
  brings it too. Both leave it in the order, and the server that has the
  order takes it out once it has been there a while (ten seconds),
  having brought it again if nobody had. A server that is not dead, and
  asks a shard only after those ten seconds, may find the outcome gone:
  it then tells its client that it is not known.
- **A primary is cut off from its copies:** they take over without it
  (section 4), and once they have promised a newer term it can get no
  vote onto a majority, so it gives none. The entry is the new
  primary's, as in the case above.
- **The order's server dies:** its log has three copies, and a new
  primary carries on from the last entry a majority has. An entry that
  no majority had was brought to no shard.
- **The client goes:** the entry is decided all the same. As with any
  request whose connection broke after it was sent, the client cannot
  know the outcome (`Connection`).

**What goes through the order.**

- A batch whose statements fall on more than one shard.
- The commit of an optimistic transaction that read or wrote more than
  one shard. A shard it only read votes on its reads, and writes
  nothing.
- A write that does not name its shard (an update by a filter that does
  not fix the shard key): sent to every shard, atomically.
- A write to a reference table: every shard.
- A change of schema, or of roles: every shard, so the change happens
  at one place for all of them.
- A query across shards that asks for one moment: each shard takes its
  snapshot at the entry's place instead of running a part, with no turn
  and no vote.

**What does not:** anything on one shard. Lone statements, batches,
optimistic and exclusive transactions on one shard commit as now. An
exclusive transaction across shards is refused (see "Not goals").

**What a reader can count on.** Every transaction, on one shard or
several, is serializable. The serial order is each shard's own order of
commits, with every entry at its place in all of them at once. An
optimistic transaction may see its shards at different moments while it
runs, since each shard's fork begins when the transaction first touches
that shard. What it was told is checked at one place at commit, so it
commits only if all of it is true there. Otherwise it fails with
`Conflict` and the client runs it again, as now. Its clock reads the
same throughout, on every shard (R-X7): the first shard it touches fixes
`now()` as the transaction begins, the client sends that time with its
first request to each other shard, whose fork reads it, and the entry
carries it to step 2. What is not promised is order in real time across
shards (see "Not goals").

**What it costs.** A transaction across shards waits for its entry to
be committed in the order (one sync, shared, plus a follower's), for
its parts to run, for each shard's vote to reach a majority of its
copies and whoever brought the entry, for the outcome to reach each
shard, and for its record there: in the model, a median of 2.6 to
3.4 ms at full load, on one machine, at 250 µs a hop. Each shard runs
its part once in its turn, and makes its writes in another. What it
keeps of its commit rate, measured on the model
with transactions of New-Order's weight and 250 µs between servers:
0.87 at TPC-C's share of 11% across shards, 0.75 at 25% and 0.55 at
half (`PERFORMANCE.md`). How the real shards do is measured in phases 1
and 2.

### 6. Reading the whole database

*For G6, and G5 for disk.*

The analytics study ("Sources") measured on this engine that the
executor, not the row format, bounds a scan. A prototype scan of the
same files ran TPC-H's Q1 and Q6 together at 20 to 22M rows/s on one
core, where the executor reads 0.8M. It also found that a scan cut into
key ranges uses every core of one database as well as data split into
16 databases does. Built here:

- **A specialized scan** for whole-table and key-range scans whose
  filter, groups and aggregates read plain columns. Built
  (`engine/src/fast.rs`; `DESIGN.md`, "Counting and grouping a whole
  table"), and not as first written here: no closure is compiled for
  an expression and called for a row. A row's columns are walked by
  steps made once for the query, each step taken for every row of a
  leaf before the next, and what they keep is worked out a thousand
  rows at a time: an expression is a register of floats filled by one
  loop, a condition a list of true, false or unknown, a row's group
  the bytes of its group columns as one number. A first version that
  walked each row by itself, column after column, read 10M rows a
  second; this reads 19 to 20M.
  Anything else falls back to the executor: decided once for the
  query, and again for any row that holds what the scan does not
  read, when the executor runs the query from its beginning. Every
  generated query is run both ways and the answers compared
  (`engine/tests/scan.rs`), as `engine/tests/planner.rs` compares the
  way in the server chooses against reading the whole table. Sums are
  added in the order the rows are read, so the two agree to the last
  bit of a float, for a table read as one run (next).
- **A parallel scan inside one shard:** the key range cut at the
  separators of the tree's upper levels into runs that threads take
  from a queue, all reading one pinned version. Built (`fast.rs`,
  `btree::cuts`; `DESIGN.md`, "Counting and grouping a whole table"),
  with two things settled that this did not say.

  *What the runs come to.* Each thread adds up its runs by themselves
  and the runs' groups are put together at the end, so a sum of floats
  is the sum of the runs' sums, and not the rows added one by one: the
  two differ in the last bits. What was kept is that the answer is one
  answer: the runs are cut by the tree's shape alone, at most 64 of
  them, never by how many threads there are, and are put together in
  their order, so a query answers the same on any machine, by any
  number of threads, every time. R-O26 says so now, where it said that
  the scan's answer was the executor's to the last bit. That could
  have been kept by having one thread do all the adding, in the rows'
  order, while the others read: but the adding and the finding of each
  row's group are 125 of a row's 560 instructions, so one thread doing
  them for all would hold the query to four or five cores' worth
  however many there were. (That is a count of instructions, not a
  measurement of such a scan, which was not built.) A sum of integers
  is exact either way, and where it could have passed the greatest
  integer on its way, in whatever order, the scan leaves the query to
  the executor, which says so.

  *Who gives way.* This said the number of threads a query takes
  would shrink while other requests run. Nothing here counts the
  requests that run, and a count kept for this would be written by
  every request of every server (G9). The threads that help are
  instead made for the query, one for each other core, and run at a
  lower priority than the threads that answer requests, so the
  system's scheduler gives those the cores first. On Linux; elsewhere
  they run as any thread. Not measured: what a point lookup waits
  while a scan runs.
- **Columns kept apart** of the rows of a table that is scanned. Built
  (`engine/src/columns.rs`; `DESIGN.md`, "Columns kept apart"). It was
  an open question here, as columns *in place* of rows for data no
  longer written. What was built is a second copy, made of the leaves
  that two scans have found unchanged and of the columns they asked
  for, and found by the leaves' page numbers, which name the same bytes
  for as long as anything can reach them. So the data file, the log,
  its copies and a take-up are what they were, and a row that changes
  is read from its leaf from then on. It costs a copy of what is
  scanned: 9 parts in a hundred of the rows' bytes for the columns of
  TPC-H's first and sixth queries. They are on the server, and in the
  archive beside the layers, so that a shard that moves, or sleeps, is
  scanned by them as well. A core reads the first query through four
  servers at 45.7 to 47.0M rows a second, where it read 19.0 to 19.1M
  (`PERFORMANCE.md`, "Columns kept apart").

  *What else was tried.* Where each row's first column that is read
  begins, kept for each leaf, with the rows as they are: the first query
  at 20.1 and 21.5M a core through four servers against 17.2 and 17.4M,
  at the edge of what G6 asks and no further, since the rows' memory is
  still waited for.
- **Fan-out across shards,** by the coordinator (section 2), with
  these merge rules. Built, but for the join's refusal, which is
  wider than the table says (`PROTOCOL.md`, "A sharded database"):

  | In the query | Each shard runs | The coordinator |
  |---|---|---|
  | no grouping and no aggregates | the query | concatenates; with `order_by` and `limit`, takes each shard's first `offset + limit` rows, merges them in order, then applies `offset` |
  | `count`, `sum` | the same | adds |
  | `min`, `max` | the same | takes the least, the greatest |
  | `avg` | `sum` and the count of non-null values | divides |
  | `group_by` | the groups | merges by group key, then applies `having`, `order_by` and `limit` |
  | `join` | the query | correct only against a reference table, or a table split by the same key and joined on it; any other join is refused |
  | a query in an expression that reads every shard | what it has of each key, first | puts those together and sends them with the query ("A query answered in steps", below), or refuses it |
  | an aggregate with `distinct` | refused | needs a shuffle ("Not goals") |

- **Skipping shards:** by the shard key. A query that names no way in,
  whose filter gives each column of the shard key one value and
  otherwise only compares columns of its table with values of their
  types, runs on that key's shard alone, sent there by the coordinator
  and by every client that routes; its shard refuses it for a key that
  is not its own, as it does a range of another's keys. Such a filter
  fails on no row, so the rows it leaves out on other shards change no
  answer; one that could fail on a row (arithmetic, a cast, a value of
  another type) is still asked of every shard, which reads its whole
  table as one database would. And a query by keys of several shards
  is asked of those shards alone, each for its own keys.

  *As first written,* each shard was to keep the least and greatest
  value of each column, written with each layer, and the coordinator
  to skip a shard that cannot match: "for data split by time, most of
  them". Not built, because a table is split by a hash of its key
  (section 1), never by ranges of it: every shard holds keys from all
  over the range of every column, data split by time included, so each
  shard's least and greatest are about the table's own, and would skip
  a shard only for a query that matches no row anywhere. Kept per page
  or per layer within a shard, such bounds could spare a scan its
  pages: that is open ("Open questions", "Bounds within a shard").
- **A query answered in steps.** A query inside an expression may read
  rows of every shard, where the shard that runs the outer query has
  only its own. It is not sent there: the coordinator answers it
  first. Built (`server/src/session/steps.rs`; `DESIGN.md`, "A query
  answered in steps"), for two kinds:
  - **One that stands alone** is asked of every shard by the rules
    above, and its value or list put in its place. A query over the
    rows of another, `each` over a `list_of`, is this.
  - **One that counts, adds up or looks for the rows of a key** the
    outer query gives it, by a column its table is not split by, is
    asked once for all the keys: the coordinator reads which keys the
    outer query may ask for, asks each shard what it has of each, puts
    those together as it does the groups of any query, and sends the
    result with the outer query, as a small table each shard looks its
    keys up in.

  So what crosses the servers is keys and one row for each, and the
  outer query's own filters keep them few. No table's rows do, and
  what would need them to is refused as before: a join of two split
  tables on another key ("Not goals"), an inner query that compares
  other than by `=`, one that gives a list for each row, and one inside
  a write or a transaction.

  *What the coordinator holds* is those keys, the row for each, and what
  the shards answer before it is put together, up to `DATABASE_STEPS_MB`
  (64) for one query. A shard is told its share of what is left with each step, and
  refuses an answer that is larger before it is sent, so the memory is
  bounded whatever the query asks for; the application is told
  (`InvalidRequest`) that the inner queries come to too much. Each shard
  is sent a copy of the keys, to no more shards at once than fit in as
  much memory again. What that is at TPC-H's sizes is in
  `PERFORMANCE.md` ("TPC-H's other queries"). What the whole query
  answers is not held to it, as no query's is.

  *What a reader can count on.* Every step finds a shard at one
  version, in one reading transaction, so within a shard the inner and
  the outer query see the same rows; and every step goes by one map, the
  query begun again if a shard is split, merged or moved meanwhile.
  Between shards it is as for any
  query outside a batch: each at its newest commit when the query first
  came to it, so a write across shards may be seen on one and not on
  another, by every step alike ("The default, outside a transaction",
  below). In a batch every step of every query finds all the shards at the
  batch's one moment: each shard begins its reading transaction at the
  batch's place in the order. Under writes that pass every place the
  batch is given, eight times, it is refused as a conflict, where a
  batch without steps falls back to a vote. Such a transaction is held
  by a server, so a shard that sleeps is taken up for it.
- **TPC-H's queries.** With `orders` and `lineitem` split by the
  order's key and the other six tables reference tables, all twenty-two
  of the benchmark's queries are answered as DuckDB answers them
  (`PERFORMANCE.md`, "TPC-H's other queries"). Seventeen are within
  section 1's rules: every join is on the order's key or to a reference
  table. Q11 is asked in two statements, its subquery first,
  because the executor works an uncorrelated subquery in a `having` out
  again for each group; Q16's `not in` a list of suppliers is a join to
  the supplier that leaves them out, and Q18's `in` the orders of large
  quantities a `having` of its own groups, which are each one order:
  the same rows. The other five are answered in steps:
  - **Q17** compares a line with the average of its part's lines. The
    coordinator reads which parts the query's filters leave, about one
    in a thousand, has each shard add up and count the lines of those,
    and sends the average of each part with the query.
  - **Q20** is the same by part and supplier, for the pairs its parts
    leave, in a list that the outer query over the suppliers is given.
  - **Q22** asks whether a customer has orders: each shard says which of
    the customers the other conditions leave it has orders of.
  - **Q13** groups the customers by how many orders each has: each
    shard counts its orders of each customer, and one shard, which has
    all the customers, groups them by the sums. It is asked as a
    grouping by that count, where the benchmark writes a left join and
    a table in `from`: the same rows.
  - **Q15** wants the suppliers whose revenue is the greatest. The
    greatest is asked of the rows of the grouping by supplier (`each`
    over a `list_of`), and the groups that have it by a `having`. A
    stored view is not needed.

  This said that no query of the protocol groups the rows that a
  grouping gave, on one database or on many. One does: `each` over the
  `list_of` a grouping. Q13 and Q15 asked so of one database, built
  without `cluster`, are DuckDB's answers. What was missing was a sharded
  database's answer to it, so nothing was added to the protocol a
  client speaks or to a build without `cluster`.
- **Shards that sleep are read where they are,** from their layers in
  the object store, without being taken up. A query across 10,000
  sleeping tenants does not wake 10,000 shards. Built
  (`engine/src/asleep.rs`, `server/src/asleep.rs`; `DESIGN.md`, "Shards
  that sleep, and one moment across shards"). The server that answers
  for the database reads the catalog's record of a shard it does not
  find awake; if no server has the shard, it opens the shard's newest
  pages in the archive, its layers over its base and through every
  history it carries on, as a data file that is only read, and runs the
  shard's part of the query on them with the executor any database
  runs it with, as the connection's role. Nothing is written: no data
  file, no history, no record. The shard map and the tables, which the
  server reads of the first shard, are read the same way. A history
  whose log holds commits after its newest pages, which a shard let go
  in the ordinary way never has, is taken up as before.

  *How far it reads before it is cheaper to take the shard up,* which
  this left open: not by size. A query reads the same pages either way,
  one request each the first time, and taking a shard up adds the
  requests that open its history, writes to the catalog, and a
  checkpoint when it is let go again. What makes taking it up cheaper
  is reading it again: read where it lies, each query reads its pages
  from the store again, where taken up the server keeps them. So a
  shard is read where it lies once in the time a server keeps a
  database nobody uses (`DATABASE_IDLE_SECONDS`), and a query that
  comes to it again within that time takes it up. Measured against the
  stand-in store of the tests (`PERFORMANCE.md`, "A query over shards
  that sleep"): a count over 64 sleeping shards answered in 35 to 41
  ms with 785 to 789 requests of the store and none of them taken up,
  where `main` took each up to answer it, in 306 to 330 ms and 3,074
  requests.
- **One moment for the whole query** when asked, through the order
  (section 5). Without it, each shard is read at its newest commit.
  Built (`order::moment`; `PROTOCOL.md`, "One moment across shards"),
  for a batch of queries, which is how a client asks for one moment, as
  it did before; as section 5 has it: an entry of the order that touches
  the shards the queries read, and that no later entry waits for, since
  it writes nothing; each shard answers from a version of its own at the entry's
  place, with no turn and no vote. A version is at that place once
  every entry before it that touched the shard has its outcome there
  and while no entry after it has committed there, which a shard knows
  from the newest entry it has seen commit (`aside::Shard::committed`).
  A shard past the place is given another, eight times at most, and
  then the queries run as a batch that writes does, with votes. As
  first written a query was to ask for it; a batch of queries already
  promised one moment, and of one query is enough, so no request was
  added. Measured on one machine, three servers and four shards
  (`PERFORMANCE.md`, "Queries at one moment"): a batch of two queries
  over every shard in a median of 0.89 to 1.00 ms, where it took 3.29
  to 3.35 ms as an entry with votes, and the two on their own 0.34 to
  0.37 ms; with four writers moving money between the shards, 2.54 to
  2.84 ms against 4.91 to 5.62 ms, and the writers made a quarter more
  transfers meanwhile, since the reads set nothing aside. In the test
  of it, each of 20 such batches found every transfer whole, while 1 to
  8 of as many queries on their own, in three runs, found one torn.

  *The default, outside a transaction,* which "Open questions" asked:
  each shard at its newest commit, and one moment when asked, by a
  batch. One moment
  costs a commit of the order for each request, synced and sent to the
  order's followers (section 4), where a query at each shard's newest
  commit writes nothing anywhere; a count over a whole database, the
  query section 6 is for, would wait for that commit every time, and a
  query over shards that sleep would need them awake to say where they
  are in the order. What the default gives up is that a write across
  shards may be seen on one shard and not yet on another, as the
  figure above shows; a batch of queries does not.
- **Packed pages and a packed log in the archive.** A layer's pages
  are packed, each by itself, by the packing the engine has for large
  values (`pack.rs`), and so are the archive's log files, in blocks of
  64 KiB. On TPC-C's pages that is a ratio of 1.7, packed at 630 MB a
  second, and on its log of 1.35, at 230. With a shard's layers
  written again as one once they hold it half over again (section 3),
  it brings the disk of three servers under CockroachDB's (G5;
  `PERFORMANCE.md`, "A sharded database on three servers"). As first
  written this was zstd,
  in layers and in the local cache, on the study's figure of 848 MB
  compressed to 376 MB, a ratio of 2.3. A general compressor does do
  better on these pages (zlib's deflate about 2.0 on the same ones),
  but it is a dependency in every cluster build, and the goal is met
  without one. And the local cache is not packed: a data file is pages
  at the places their numbers give, written in place, and packed pages
  of different lengths would need a map from page to place and the
  room management that goes with one, which is another storage layout
  ("Open questions").

### 7. Placement and growth

*For G7, and G5.*

**Servers say what they carry.** The file each server keeps in the
catalog says how many databases it has, and how many requests a second
it answers, where that has changed by an eighth since it last said;
under ten it says none. It also says, of each shard it has, how many
bytes the shard holds and how many transactions a second it commits,
where either has changed by an eighth: splits and merges read those.
As first written it was also to say its cores, memory and disk budget.
Requests are what placement turned out to need, and a server's own
count, with nothing to read from the system; the rest is not said until
something reads it.

**Placement by load.** The server that answers the most requests, where
that is a tenth more than the servers do on average, gives the one
that answers the fewest its busiest databases: each one that leaves
what it has given nearer to what takes it down to the average, and the
other no further up than that; or, where each is asked too much for
that, the one that leaves the busier of the two the least busy. It
gives only what leaves the other asked a sixth less at least than it
was, or loads that vary a little would have databases go back and
forth. Only the busiest gives, so two servers
do not give to one at once and take it past the average between them;
and it gives nothing more until the server it gave to has said what it
answers since, nor does that server give it away for a minute, so
nothing is given back and forth. For that minute it counts the other
as asked at least what it was before and what it gave it: one that has
just taken a database up from a store has answered little of it yet,
and says so. A server asked
under two hundred requests a second gives nothing and reads nothing of
the others for this. As first written a shard was to go to the server
with the most room for its measured load: with requests the only
measure, room is how far a server is below the average, which is what
is built. A shard's primary and followers are on different servers, in
three zones where the cluster has servers in three (section 4).

**Moving a shard.** As first written, a follower was to be added on
the server a shard moves to, and to take over as in section 4 without
waiting for a timeout: no archive in the way. As built, a shard whose
log other servers keep moves so (`cluster::hand_over`). The server it
goes to is made a follower, in place of one, if it is not (section 4's
replacement of a copy), while the shard answers; then the shard is
held (`Database::hold`), that server is waited for until it has the
last commit, and one write of the record gives it the shard in the next
term, with the old server among the followers. It takes the shard up as
a server that takes one over does, from the archive's pages and the
log it kept, and the old one's copy goes to the archive after the
record is written. Nothing of the log goes to the archive while writes
wait. A shard with no copies of its log (a cluster of fewer than three
servers, or `DATABASE_COPIES=1`) moves through the archive as any
database does: its pages go there while it answers, then it is held,
what was written meanwhile goes too, and the record gives it to the
other server in the same write that frees it, so a client that greets
the old server in between is sent on and nothing takes it up there
again; 24 to 42 ms with the archive a local directory (`PERFORMANCE.md`,
"A server added under load"). In an object store the taking up waits on
six requests of the archive one after another, and the catalog's few,
made at once where they can be: against a store that takes 20 ms a
request, a database let go is taken up and answers in about a third of
a second ("What a cluster costs"). Moved by the log, against the same
stand-in, a shard refuses writes for 440 to 456 ms (404 to 752 ms to a
server that kept none of its log), and through the archive for 515 to
541 ms (`PERFORMANCE.md`, "A move by the log"). What is left is the other server taking the shard up from the
archive's pages.

**Splitting a shard.** A shard with *d* bits splits into two with
*d* + 1, on the server that has it (`server/src/split.rs`):

1. The shard checkpoints, and both halves are taken up from the
   archive's pages as of that checkpoint (`Engine::take_up_at`), each
   told the shard it is now and its bits. No page is copied: a half
   reads the shard's layers as any server that takes a database up does,
   and its history carries the shard's on.
2. Each half removes the other's rows, two thousand to a transaction,
   and is given what the shard committed since the checkpoint, from the
   shard's log (`Engine::read_log_since`), but for the rows of the other
   half's keys (`Tx::replay_held`), up to a thousand of the shard's
   commits to one transaction of its own. This is done again while the
   shard goes on taking writes, until what is left is under 64 commits,
   or no fewer than the time before.
3. Once no transaction across shards the shard voted on is waiting for
   its outcome, the shard is held (`Database::hold`), the halves are
   given its last commits, and one write of the database's record is the
   split: the halves' bits, the map's next version, and the histories the
   halves' records are to name. Writes wait only for this step. Until the
   record is written the shard answers as before, and a split that stops
   on the way leaves the database as it was; from then on a client that
   sends a key to the shard that no longer holds it is told `WrongShard`
   and reads the map again.
4. The halves' records are written, by the server that split the shard
   or by whichever server is first asked for a half, the shard's file
   goes, and placement may give either half to another server.

As first written the halves were to start from the map's change and
remove the other's rows afterwards. As built the removing comes before
it, so the time a split takes grows with the shard's size, and the time
writes wait does not. The disk for the rows that moved is counted twice
until each half has removed the other's. A shard splits alone, so a
large or busy one splits without the others.

**Splits by themselves.** As first written, placement was to split a
shard for its size or its rate of commits. As built, a server splits
one where a shard of its database has been past either
(`DATABASE_SPLIT_MB`, 1024; `DATABASE_SPLIT_COMMITS`, 5,000 a second)
at two of its looks in a row: not that shard, but the next in the
order `database shard` splits them in, the one of fewest bits and of
those the lowest number, and only where the hot shard is one of the
fewest bits. So every number below the count is a shard, and every map
is one that every client reads already. A key's hash spreads rows over
the shards by the keys each holds, and the shards of fewest bits hold
twice the others' and are the first a spread load makes hot; a shard
of more bits that is hot is so for a few keys, which no split spreads,
and it splits nothing. A database made with one shard is so split as
its load grows, and each split's halves may go to the servers added,
as any shard is given. The server that has the next shard splits it,
asked by the one whose shard is hot where they differ.

**Merging two shards.** Two shards are made one as a split is undone:
the last shard and the one it was split from, which differs from it in
its highest bit, where both hold a quarter of `DATABASE_SPLIT_MB` or
less and commit a quarter of `DATABASE_SPLIT_COMMITS` or less, the last
for a minute of looks, and no sooner than a minute after the server
that merges them saw the database's map change. Merged, they hold half
of what splits a shard at most, which must double before it is split
again: the margin against splitting and merging back and forth. The
minute is a margin in time: shards just split are quiet while their
writers wait on a split or a move of another shard, and are not merged
back for it. Where the two are on different servers, the last is given
to the other's first, which keeps the other there and merges them after
a look of its own. On that server the
merged shard is taken up from the sibling's pages as of a checkpoint,
told it has a bit fewer, and given the last's rows, which are copied:
the one step of a merge that grows with a shard, and a shard is merged
only small. Both shards' commits since are given to it as a split
gives a half the shard's, until few are left. Then, once neither has a
transaction across shards in the order, both are held, it is given
their last commits, and one write of the database's record is the
merge: the map's next version, without the last shard. As first
written, writes were to wait for only that write; as built they also
wait for the last commits, as at a split. A client with a map from
before the merge that asks for the shard that is gone is answered, at
any server, that the rows are no shard's there (`WrongShard`), reads
the map again, and goes on.

**Making a database sharded where it is.** A database that is not
sharded is made one without a dump (`database shard`, `Admin` 25 in
`PROTOCOL.md`). Each of its tables is given the columns it is split by,
the first of its primary key, or none for a reference table; a table
that breaks a rule of section 1 is refused by name, with nothing
changed. The database then becomes a sharded database of one shard under
the same name and address, made as a split makes a half: shard 0 taken
up from the archive's pages of a checkpoint of the database and told its
tables' keys, the database's order made, shard 0 given what the database
committed since, the database held for its last commits, and one write
of the record that makes it sharded. Then its shards are split, the one
of fewest bits first, one at a time, until it has as many as were asked.
Asked again after a server was killed in the middle, it carries on from
where the database is.

**A server on its own joins a cluster.** A server that was on its own
is started again as a server of a cluster with its directory as it is
(`OPERATIONS.md`, "From one process to a sharded database"). Each of
its databases is entered in the catalog as its own, with no dump and no
restore; its first checkpoint hands the archive every page it has, and
its log goes there as it is written, while it serves. Its data file is
then the cache of the archive's pages that the database's server keeps
(section 3), one that holds every page. A database whose name the
cluster has, or had, is not served: it is handed to the archive whole,
under its own history, from where `database recover` restores it under
another name.

**What stays one-way.** A sharded database does not become one that is
not: merged down to one shard, it is a sharded database of one shard,
and becomes one that is not only by its rows read out and written to a
new database. A server of a cluster does not become a server on
its own with its directory as it is: one that stops hands its databases
to the archive, and a server on its own started on its directory has
none of them. A database leaves the cluster by `database recover
<name>` on a server on its own whose `DATABASE_ARCHIVE` is the
cluster's, built with the `cluster` feature, which restores every page
of it from the archive; or by a dump.

**Many shards per server.** Each busy database can now hold up to 4 MB
of committed pages waiting for their checkpoint, and as much again while
the checkpoint writes them (`OPERATIONS.md`, "Memory"). At 64 busy shards
that would be 512 MB, so in a cluster this becomes one budget per
server, shared by its shards.

**Memory follows the container.** Where `DATABASE_CACHE_MB` is not
set, a server in a cluster sizes its page cache from the memory limit of
its container, and resizes it when the limit changes. So a server that
is given more memory in place uses it.

**Servers come and go as now.** A server that stops hands its primaries
over first. One that starts takes shards as placement gives them. A
database nobody uses still goes to the archive, every copy lets go, and
it costs no server anything (R-O17).

### 8. Access

- **One password and one set of roles** per sharded database, kept in
  its record in the catalog, which already holds the password's hash
  and each role's. Every shard checks a connection against that record
  before it does anything else, as a server checks a connection to a
  database it does not have now.
- **Changes to roles go through the order** (section 5), so every shard
  changes at one place. The first shard's server writes them to the
  record, as the shard has them once the change is made.
- **Rights per table are checked by each shard for its part,** as a
  server checks them now. The coordinator holds no rights of its own: it
  sends each part as the connection's role.
- **Servers prove themselves to each other** as `database move` does
  (section 4).

### 9. Operations

The names here are to be settled in each phase.

- **Commands:** `create --shards`, `where` (each shard, its primary, its
  followers and its term), `split`, and `move` of a shard.
- **Settings:** how many copies (three by default), a server's zone, and
  its disk budget for cached pages.
- **Backup and restore.** The archive holds every shard's base, layers
  and log, and the order's log. Each shard's log names the position of
  every entry it ran, so a moment of the whole database is a position in
  the order. Restoring a sharded database to a moment restores every
  shard to the same position. A dump of a sharded database reads every
  shard at one place in the order.
- **Upgrades:** one server at a time, each handing its primaries over
  before it stops.

### 10. How it is shown correct

- **A simulation, from a seed.** Servers, routers, the order and the
  object store run in one process, over a simulated network and the
  simulated disk the engine's fault tests use now (`MemVfs`). Messages
  are dropped, delayed and reordered, servers are killed and disks lost,
  each chosen from a seed, as `CRASH_SEEDS` chooses crashes now. Every
  run checks four things: that no answered commit is lost; that the
  history of reads and writes is serializable, by a checker over what
  the run read and wrote; that no two primaries of one shard answer in
  one term; and that every shard an entry touched recorded the same
  outcome for it.
- **Real servers**, killed with `SIGKILL` under load, with every
  answered commit counted afterwards, as `server/tests/cluster.rs` does
  now.
- **TPC-C's consistency conditions** checked after every benchmark run.

## What it costs

| | Server on its own, embedded | Cluster, database not sharded | Cluster, sharded database |
|---|---|---|---|
| Code, binary, idle memory | nothing (G9) | the cluster build's; measured in each phase | the same |
| A commit on one shard | nothing | one round trip to a follower (section 4) | the same |
| A transaction across shards | | | the order's commit, two round trips to each shard, each shard's vote written to a majority, and the outcome's record on each; each shard runs its part once, and holds the rows it touches, not its turn, until the outcome (section 5) |
| Disk | nothing | pages in the object store, packed, at most one and a half times over; a cache on the server; the log on three servers until its layer is written, and packed in the archive | the same |
| A server lost | | writes again elsewhere within 10 s | the same; writes to the rows an entry in flight with it set aside wait about a second, or, where that entry touches a shard it had, about a second past its takeover |

## How it is measured

- **Machines.** Three, six and twelve servers of one size (four cores
  and 16 GB each, to begin), and machines of their own for the clients.
  Every system runs on the same machines, at the same number of copies:
  one copy until phase 4, three from then on.
- **Comparators.** CockroachDB and TiDB for TPC-C and YCSB. ClickHouse,
  DuckDB (on one server, its own setting) and Spark for TPC-H. Each
  version is named with its figures, as `PERFORMANCE.md` names
  CockroachDB 26.4.2 now.
- **Workloads.**
  - **TPC-C** at its standard mix, warehouses split by shard key, and
    its consistency conditions checked after each run (G3).
  - **YCSB** workloads A (half reads, half updates), B (mostly reads),
    C (reads only) and F (read, modify, write), for writes and reads on
    one shard (G2, G8).
  - **TPC-H** at scale factors 10 and 100, and the analytics study's
    queries, for scans (G6).
  - **A server killed, and a server lost with its disk**, under TPC-C:
    time until writes resume, and every answered commit counted (G4).
  - **Servers added and removed** under load: time until load is even,
    and the longest any shard refused writes (G7).
- **Figures.** Throughput per core, latency at the median and the 99th
  percentile, memory per server idle and at its peak, binary size, disk
  per warehouse or per row, and CPU for the run (G5).
- **Where.** Targets in `bench/`, as the comparisons with CockroachDB
  and rqlite are now. The runs of G1 and G2 on several machines are
  `bench/cluster/run.sh`, which starts the servers, the routers and
  the clients over ssh and keeps the archive and the catalog in S3;
  their machines are described in `PERFORMANCE.md` with their figures. Their
  limits go into `bench/thresholds.json` once their spread from run to
  run is known.

## Phases

Each phase is built, measured and reviewed on its own, and is useful
without those after it.

| Phase | Builds | Done when |
|---|---|---|
| 0 | **Measuring where it stands.** TPC-C and YCSB targets in `bench/`, run against CockroachDB and TiDB on three servers, with today's cluster holding each database whole | The figures are in `PERFORMANCE.md` |
| 1 | **Shards** (sections 1 and 2): sharded databases, the shard map, routing in the Rust client, fan-out of reads, and the order for batches: batches across shards, writes that do not name their shard, reference tables, and changes of schema and roles | G2 met, G8 in the Rust client and through a coordinator in the others, G9 holds |
| 2 | **Transactions** (section 5): optimistic transactions across shards, and reads at one moment | TPC-C runs and its consistency conditions hold; G3 measured at one copy |
| 3 | **Pages in the object store** (section 3): layers, the data file as a cache, cheap moves and reading shards that sleep | G1 met |
| 4 | **Copies** (section 4): the replicated log and failover | G4 met; G3 and G5 measured at three copies |
| 5 | **Analytics** (section 6): the specialized and parallel scans, merging, skipping, packed pages and log | G6 met; G5's disk |
| 6 | **Placement and growth** (section 7) and routing in the clients of the other languages | G7 met; G8 met in every client, for its statements and its transactions |

**Phase 0, as built.** `bench-standard --tpcc` runs TPC-C at its
standard mix and checks its twelve consistency conditions after the
run; `bench-standard --ycsb` runs YCSB's workloads A, B, C and F. Each has targets for this
server, the cluster's router in front of it, Postgres and a single
node of CockroachDB, and their first figures, one node each on one
machine, are in `PERFORMANCE.md` ("TPC-C and YCSB, one node each").
`bench-standard` speaks MySQL's protocol to TiDB too (the target
`tidb`): TPC-C, with its twelve conditions holding after the run, and
YCSB ran against one TiDB process on one machine, as a check of the
client and not a comparison (`PERFORMANCE.md`, "TiDB, spoken to by the
benchmark"). What is left is the run the table names: three servers
against CockroachDB and TiDB.

**Phases 1 and 2, as built.** A sharded database is made by `database
create --shards`, its tables by `create_sharded_table` and
`create_reference_table`, and it answers as one database through every
server and every client (`DESIGN.md`, "A sharded database";
`PROTOCOL.md`, "A sharded database"). What differs from the first
writing of this design is said where it differs, in sections 1, 2 and
5: the order is a database of the cluster and not a log of its own;
whoever brings an entry gathers the votes and tells the outcome, so no
shard asks another; a shard runs its part once, keeps what it would
write with its vote, and sets the rows aside rather than hold its
turn; a transaction's part stays sealed on its shard and travels as a
ticket. Queries sent as one batch read every shard they touch at one
place in the order, as any batch across shards runs: each shard votes
on what it read. Since phase 5 a batch of queries alone is spared that,
as section 5 hoped: each shard reads a snapshot at the entry's place,
with no turn and no vote (section 6, "One moment for the whole query"). A
reading transaction reads each shard as of when it came to it. Left
for a later phase: routing in the clients other than the Rust one
(phase 6). G2, which phase 1 is done when, is not yet shown: on one machine
the servers share its cores and its disk, and YCSB A stays flat from
one shard to eight. The run that shows it, YCSB A and F on three
servers of their own and on twelve, with clients on machines of their
own and the log on three copies, is `bench/cluster/run.sh` (`g2 3`,
`g2 12`, then `ratio`, which prints the durable writes a second of
each and the one against the other), checked at a small scale on one
machine and not made, for want of the machines (`PERFORMANCE.md`, "On
machines of their own").

**Phase 3, as built.** Section 3, as it now reads: a layer for each
checkpoint, put together sixteen at a time; a data file that is a
cache of them under `DATABASE_PAGES_MB`; a database taken up by
another server as a history that carries the old one on, with no page
copied (`DESIGN.md`, "Pages in the archive"). Measured
(`PERFORMANCE.md`, "What a cluster costs"): a database woken on a
server that has none of it answers its first request in 5 to 11 ms
from a megabyte to 4.8 GB, where it took 3.7 s at a gigabyte; one of
4.8 GB is served by servers that keep 400 MB of it. G1's terabyte was
not run, for want of the disk. In an object store a wake asks the store
what it can at once ("Pages in the archive" of `DESIGN.md`): it waits
on 17 requests one after another, however large the database and
however many histories it was carried through, where it made 40 to 69
in turn. Against the tests' stand-in for a store, with each request
held 20 ms, a database woken on a server that has none of it answers
its first request in 357 to 360 ms in the middle of five wakes, from a
megabyte to 980 MB, where it took 0.8 to 1.4 s (`PERFORMANCE.md`, "In
an object store"). G1 itself is not yet shown: its terabyte, on
servers of their own whose volumes hold a tenth of it, with the
archive in S3, is the run that `bench/cluster/run.sh g1` makes
(`PERFORMANCE.md`, "On machines of their own"), and it has not been
made, for want of the machines. Compressed pages are phase 5's, and
so is reading a shard that sleeps where it lies (section 6).

**Phase 4, as built.** Section 4, as it now reads, which is not Raft's
log: a server that takes a shard over begins a history of its own, so
a history's log has one writer and its copies never differ (the
section's last paragraph says why). The parts of a sharded database
made in a cluster of three servers or more have their log on three;
`DATABASE_COPIES=1` keeps it on one. Measured on one machine, every
server a process (`PERFORMANCE.md`, "A sharded database on three
servers"): TPC-C at 53,104 New-Orders a minute with the log on three
servers against 65,122 on one, 20,793 for each busy core against
CockroachDB's 1,358 on three nodes; a killed server's shards taking
writes again in 3.5 to 4.6 s under load, with every answered commit.
And for a server lost for good, disk and all: a follower that does not
answer is replaced by another server, with nobody acting, and a second
loss after that still leaves a majority; a shard left with one copy is
taken up from it only when an operator says so (`database last-copy`),
which says what it risks first; and a shard's copies go to three zones
where there are three (R-O30, R-O31; section 4).

**Phase 5, as built so far.** Of section 6's parts: A query that
counts or groups over a sharded database reads every shard and
answers as one database does (section 6's table of merge rules;
R-O25). And a query that counts or groups reads its rows where they
lie, on every core of its server (R-O26): TPC-H's first query over six
million rows at 18.6 to 21.0M rows a second on one core and 68 to 79M
on four, where the executor reads 0.7 to 0.8M, and its sixth at 20.0
to 22.4M and 77 to 81M against 2.4 to 2.5M (`PERFORMANCE.md`, "A query
that reads a whole table"). That is G6's figure for a core, at its
edge, on each core of one server. And what the archive holds is
packed, a layer's pages and the log files, with a shard's layers put
together when they hold it half over again (R-O23): three servers
under TPC-C then hold 0.94 of CockroachDB's bytes for the same
warehouses, where they held 1.43 times (`PERFORMANCE.md`, "A sharded
database on three servers"), which is G5's disk. Shards are skipped
by the shard key (section 6), not by each column's bounds. TPC-H's
eight tables are made, `orders` and `lineitem` split by the order's
key, and all twenty-two of its queries are answered as DuckDB answers
them, five of them in steps (R-O37; section 6, "A query answered in
steps"; `PERFORMANCE.md`, "TPC-H's other queries"). Through the servers a core
read two thirds of what the engine's scan reads; measured, that was
not the fan-out but a checkpoint of the load measured beside it, a
machine's memory shared by every server and the wait for the slowest
shard, and above all the scan's own speed. The scan is faster: on a
slower machine than the one above, the first query at 16.3 to 18.5M
rows a second on a thread, against `main`'s 12.4 to 16.8M; and there
four servers each held to a core of its own read the first
query at 51.4 to 67.7M rows a second, 12.9 to 16.9M a core, against
`main`'s 10.2 to 14.6M; one server of a core reads it at what the
engine's own scan reads on a thread, 17.2 to 17.9M in four runs of
five; 0.90 of linear in the middle of five runs, where G6 asks 0.8
(`PERFORMANCE.md`, "A query over the servers of a sharded database").
What was left was the scan's: half of it the walk along each row past
the columns a query does not read. So the columns that scans read are
kept a second time, apart (section 6, "Columns kept apart"; R-O36):
from them a core reads the first query through one server, two and
four at 45.7 to 50.2M rows a second, against `main`'s 18.4 to 20.0M in
the same minutes, and four servers at 0.91 of linear or better. G6's
20M a core is met so on one machine, for a table that two queries have
found as it is; on servers of their own it was not measured. And
shards that sleep are read where they lie, from their pages in the
archive, and taken up only when read again within
the time a server keeps a database nobody uses (section 6): a count
over 64 sleeping shards in 35 to 41 ms and about 790 requests of the
stand-in store, with none taken up, against 306 to 330 ms and 3,074
requests taking
each up (`PERFORMANCE.md`, "A query over shards that sleep").

**Phase 6, as built so far.** Section 7's placement by load: servers
say how many requests a second they answer, and the busiest gives the
least busy its busiest databases (R-O27). Measured on one machine,
every server a process (`PERFORMANCE.md`, "A server added under
load"): a fourth server added to three under a write load on a
database of eight shards is given its first shard 0.1 to 5.0 s after
it starts, answers a fifth of the rows in 9.9 to 14.7 s, which is
G7's share within a minute, and ends with two of the eight; each of
the two shards that move refuses writes for 24 to 42 ms, where G7
asks under a second, and no shard moves more than once (measured when
every move went through the archive, a local directory). In an object
store held to 20 ms a request, a move refuses writes for 404 to 752 ms
by the log and 515 to 541 ms through the archive (section 7). And growing in
place (section 7): a server on its own joins a cluster with its
directory as it is (R-O28), and a database of the cluster is made
sharded where it is and its shards split (R-O29), with every answered
commit kept, also with a server killed in the middle. Writes wait 13
to 27 ms for the join and at most 103 to 221 ms for each split, at 10
MB as at 1 GB (`PERFORMANCE.md`, "Growing in place"). And shards split
and merged by themselves (section 7; R-O34): a server says what each
shard it has holds and commits, a shard is split past 1 GB or 5,000
commits a second, and two small, quiet ones are merged. Measured
(`PERFORMANCE.md`, "Shards split and merged by themselves"): a database
made with one shard, under eight writers on one server, split to 16
shards in 136 s, the first split 17 s after the load began; three
servers added afterwards each answered a fifth of the rows or more
21.8 to 22.1 s after they were added, which is G7's share within a
minute whatever the shards a database began with; no writer waited
more than 139 to 196 ms over the run; and two shards merged while
written to, writes waiting at most 131 to 142 ms at 10 MB and 302 to
326 ms at 250 MB, with every answered commit kept. And routing in every client: the TypeScript, Python, Go, Java,
C#, Swift and C++ clients read the map as the Rust client does and send
a statement for one shard straight to it by the same rules, each ported
with the same cases as tests and shown against a cluster to reach that
shard alone. A read so sent is the request the Rust client sends, and
costs the shard's server what it does. Their transactions are run on
the shards as the Rust client runs them: begun on each shard a
statement comes to, with that statement in the same round trip
(`Shard::BeginWith`), the savepoints that stand given to a shard reached
later, committed on one shard there or sealed on every shard and
committed by the database in one round trip, and run again as the Rust client's are, up to 24 runs;
each client has the Rust client's cases as tests and one against a
cluster that shows a transaction's statements reaching their shards
alone and committing on all of them or on none. G8 is met in every
client (`PERFORMANCE.md`, "A transaction across shards in each
client"). And moves by a follower that takes over (section 7; R-O35):
measured against the stand-in store holding each request 20 ms, writes
are refused for 440 to 456 ms, and for 515 to 541 ms through the
archive.

What the first figures say for the phases after:

- **Across shards**, measured before phase 1 on a model of section 5:
  holding a shard's turn through the votes halved its commit rate at
  TPC-C's share across shards; letting the turn go kept 0.80 to 0.87 of
  it, and section 5 is written that way now. TPC-C sent as batches, the
  shape an entry of the order takes, does 2.3 times the New-Orders a
  busy core of the same transactions sent a statement at a time, on one
  server, with nothing run twice (`PERFORMANCE.md`). Together, about
  36,000 New-Orders a minute for each busy core across shards against
  CockroachDB's 2,052 on one node, where G3 asks for twice. Not yet on
  several machines, nor with copies.

- **Against CockroachDB**, one node each, this server does 5.3 times
  its New-Orders and 8.7 times its New-Orders for each busy core,
  where G3 asks for 2 on three servers; with memory a 22nd of its at
  most and a 119th idle, and a binary a 109th, where G5 asks for a
  quarter, a tenth and a tenth. CockroachDB's rows take 0.37 of the
  disk, 0.77 with its log, one node each: G5's disk was not met then,
  and is on three servers since phase 5 packed what the archive holds.
- **Against Postgres** it does 0.65 of the New-Orders, because the
  write turn is held four fifths of the time and half of that runs
  forks again: a fork is taken as it stands only if nothing at all was
  committed since it began, and from 16 terminals something always
  was. Nearly all of that half is the forks' writes done a second time;
  a prototype that left out their reads instead was slower
  (`PERFORMANCE.md`). A shard runs its own transactions by the same
  rule, so under TPC-C a shard's commit rate is its turn's, and the
  way past it is the one decision 1 takes: more shards, a turn each.

The order puts sharding first because it raises the write rate on its
own (G2). Copies come after pages, because a follower that keeps only
the log needs the pages in the object store. Where a shard has one
copy, in a cluster of fewer than three servers or one told to keep
one, "a majority" in section 5 is the shard's own disk, and a server
that dies while an entry is in flight with it holds the rows that
entry's other shards set aside until it is back, as it holds its own
databases. Phase 5's scans touch only the engine and can be built
beside the others; its packed pages need phase 3.

## What changes in the other documents

What they say now stays true until the phase that changes it:

| Where | What it says now | Changed by |
|---|---|---|
| `README.md`, "What it does not" | replication; "a database spread over several servers (in a cluster each database is on one, whole)" | phase 1 (spread), phase 4 (replication) |
| `README.md`, "What it does" | "It is not a second copy of a database in use: a server that is killed keeps its databases until it is back" | phase 4 |
| `docs/REQUIREMENTS.md`, "What is left out" | replication; "in a cluster (R-O16) each database is on one server, whole, and no query or transaction spans two" | phase 1 (queries), phase 2 (transactions), phase 4 (replication). New requirements are added with the tests that cite them |
| `docs/DESIGN.md`, "A cluster" | "A database is whole, and on one server"; "Nothing is leased and nothing times out"; "What is not there" | phases 1, 3 and 4 |
| `docs/OPERATIONS.md`, "When a server dies" | a killed server's databases wait for it | phase 4 |
| `docs/PERFORMANCE.md` | the comparisons with CockroachDB, rqlite and Aurora DSQL, one node each; TPC-C and YCSB, one node each (phase 0) | every phase, with its figures |

## Alternatives considered

- **Ranges with consensus per range, write intents and timestamps**, as
  CockroachDB, TiDB and YugabyteDB split tables. It gives the most
  flexible splitting and transactions without an order. It costs, on
  every write, an intent to write and resolve, a timestamp, and a round
  of consensus per range touched, and it keeps whole copies on three
  servers. Those are the costs decision 1 keeps out, and the source of
  the footprint G5 is set against.
- **Two-phase commit**, as Citus and TiDB commit across nodes. Each
  shard would prepare, keeping its vote in its log as step 2 does, and
  then wait for a coordinator's decision, which would have to be kept
  somewhere that survives the coordinator; if the coordinator dies, a
  prepared shard waits until the decision can be found. Ordering first
  keeps the shard's durable vote, and has no decision to keep: the
  outcome is what the votes say, so any server can read them again and
  finish the entry, and the order says which entries are unfinished
  (section 5, "Who decides"). What a prepared shard holds is the same
  in both: the rows its part touches, set aside until the outcome,
  since holding its one writer instead was measured to halve its rate
  (section 5, "Why the turn is let go").
- **Everything through the order**, as Calvin itself does, single-shard
  transactions included. That would be simpler, but every transaction
  would pay the order's latency. Here only transactions across shards
  do.
- **Splitting by hand only**, the analytics study's design C as it
  stands: a client that knows the shards and merges their answers, with
  no transaction across them. It is phase 1 without the order, and does
  not meet G3.
- **The log written to the object store before each answer**, in place
  of followers. It needs no followers, but each commit would wait for a
  request to the store, tens of milliseconds on S3, where a follower in
  the same datacenter answers in the time of its own sync and one round
  trip. The archive still
  receives the log, as now, after the answer.
- **Followers with whole copies**, as the declined standby kept. A
  takeover would need no reads from the store, but every shard's pages
  would be kept three times, on disk and in memory (G5).
- **A coordinator in the router.** The router would have to end TLS,
  hold the servers' key and read passwords. The coordinator is a server
  instead, which already does all three.
- **Leases for failover**, a primary's right to its shard expiring with
  time. Safety would then depend on clocks keeping time. Here a timeout
  only starts a candidate, and promises decide (section 4).

## Open questions

- **What a part sets aside.** Rows by key, runs of keys, the values a
  unique index must not hold twice, and whole tables where a statement
  reads by an index or a filter (section 5, step 2). A table set aside
  stops every write to it on that shard until the outcome, so a
  statement across shards that reads by a filter costs the shard more
  than one by key. Setting aside the runs of an index a statement read
  through, in place of its table, would narrow that, and is not built.
  A commit of the shard's own finds that it would write a row set aside
  as it writes it: the commit is then undone, waits for the outcome,
  and runs again. That is so for a statement on its own and for a
  batch. An optimistic transaction is told `Conflict`, as it is of any
  commit made beside it, and its client runs it again; a statement of
  an exclusive transaction is told the same, since the transaction
  holds the turn the entry needs for its outcome, and cannot wait.
- **Writes done twice.** A fork that commits after other commits is run
  again in the turn, its writes included (section 5, step 1;
  `DESIGN.md`, "Transactions"). Under TPC-C at 16 terminals that is
  nearly every fork, and the writes run again are about two fifths of
  the turn (`PERFORMANCE.md`, "TPC-C and YCSB, one node each"). Leaving
  out the reads of a run again was tried and does not help: those run
  took a twentieth of what the writes took, and deciding which to leave
  out cost more than leaving them out saved. What would help is taking
  the fork's writes onto the newest version without running them again,
  as the rows they made rather than as statements: what an entry's part
  now does at its outcome (section 5, "The part is run once"), where the
  rows it read were set aside meanwhile. For a fork nothing was, so it
  is safe only where nothing a written value came from has changed
  since: open.
- **Compression:** the engine's own packing meets G5 for the archive's
  pages and log (section 6). Open: whether a general compressor's 2.0
  on the same pages, against 1.7, is worth a library in a cluster
  build; and pages packed on a server's own disk, which needs a data
  file that is not pages at their places.
- **Columns in place of rows**, for data no longer written: a copy
  apart is built (section 6), and rows are what is stored, at 848 MB
  against Parquet's 146 with zstd in the analytics study. Rows that are
  columns alone would save that, at the cost of a second format under
  every read by key, recovery and a restore.
- **Bounds within a shard:** the least and greatest value of each
  column, per page or per layer, so that a scan under a filter leaves
  out pages that cannot match. They skip nothing across shards, which
  hold keys from all over every column (section 6, "Skipping shards"),
  and pay within one only where rows arrive in the order of the column
  filtered on, as rows by time do; kept up by every write.
- **Connections:** a client keeps a pool per shard it uses. One
  connection per server, carrying requests for every shard on it, would
  take fewer, at the cost of a change to the protocol.
- **The protocol.** New requests, answers and errors, and a new version,
  numbered when each phase is built, against what `main` has then.

## Sources

- The analytics study, with its measurements, harness and designs A to
  F: <https://github.com/hoiekim/database/issues/79>.
- The declined standby: <https://github.com/hoiekim/database/pull/22>.
- The declined parallel commits: <https://github.com/hoiekim/database/pull/23>.
- The rule for what goes in, and the roadmap's section 4:
  <https://github.com/hoiekim/database/issues/3>.
- Calvin: A. Thomson, T. Diamond, S.-C. Weng, K. Ren, P. Shao and
  D. J. Abadi, "Calvin: Fast Distributed Transactions for Partitioned
  Database Systems", SIGMOD 2012.
- Raft: D. Ongaro and J. Ousterhout, "In Search of an Understandable
  Consensus Algorithm", USENIX ATC 2014.
- TPC-C: the TPC's "TPC Benchmark C Standard Specification", revision
  5.11. In New-Order, each of 5 to 15 order lines is supplied by
  another warehouse one time in a hundred, which puts about 10% of
  New-Order transactions across warehouses. In Payment, 15% of
  customers belong to another warehouse. New-Order is at most 45% of
  the mix and Payment at least 43%, so about 11% of all transactions
  touch two warehouses.
