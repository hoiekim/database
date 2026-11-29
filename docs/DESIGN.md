# How it works

A map of the code for whoever changes it next: what each part does, the
rule it keeps, and why it is built that way and not another. The
requirements are in `REQUIREMENTS.md`; the client's contract is in
`CLIENT.md`; the wire protocol is in `PROTOCOL.md`; running it is in
`OPERATIONS.md`; how it compares with Postgres, and why, is in
`PERFORMANCE.md`.

```text
protocol/   values, expressions, queries, the wire format     (no I/O)
client/     the typed async client applications use
clients/    the same client for TypeScript and for Python     (from PROTOCOL.md, not from the Rust)
engine/     storage, transactions, query execution            (no network, no async)
server/     the network server and the `database` command
bench/      the same workloads against this and against Postgres
```

An application holds a `Client`. A request is a Rust value (`Query`, `Insert`,
`TableDef`, ..) encoded into one frame and sent over TCP, or over a Unix
domain socket to a server on the same host. The server decodes it and
calls the engine, which runs it against one database's files and returns
rows.

## What was left out, and what that bought

There is no SQL and no optimizer. A `Query` names the index it reads
and the range of keys; joins are lookups the client spells out; a filter
is applied to whatever the range gives. What a query names is exactly
what runs, so the same request always costs the same, and the executor
is a few hundred lines.

A query that names no way in is the one case where the server chooses:
a range of the primary key or of an index, read off the query's own
filter by a handful of rules, and only where that answers exactly what
reading the whole table would. There are no statistics and no cost
model, and nothing is reordered (see "Choosing a way in").

There is one writer per database at a time. That removes row locks, lock
ordering and deadlocks: whatever is written is written by one
transaction at a time, on the latest committed state. Every `FOR
UPDATE`, `FOR SHARE`, `SKIP LOCKED` and advisory transaction lock an
application takes reduces to "do it in a transaction". The price is that
writes do not run in parallel within one database, and two things keep
that price small. Commits from different connections share a sync. And a
transaction of several requests does not hold the writer's place while
its owner thinks: it runs on a copy beside the writer and takes the
place only to commit (see "Transactions"). `docs/PERFORMANCE.md` shows
what is left of the price, and what could be done.

## Files

A database named `shop` is three kinds of file in the data directory:

```text
shop.db             pages of 8 KiB
shop.wal-0000000007 the log of commits since the last checkpoint
ACCESS              every database's password hash (one file for the server); roles are in each database
LOCK                held while a server has the directory open
```

### Pages (`page.rs`, `store.rs`, `cache.rs`)

The data file is an array of 8 KiB pages, each with a 16-byte header that
holds a CRC of the page. A page that fails its CRC is reported as
corruption, never returned.

Pages 0 and 1 are two copies of the **meta page**: where the catalog and
the free list are, how many pages the file has, which log file continues
from here. A checkpoint writes them alternately, so there is always one
whole meta page that describes a whole, synced state.

**Nothing is overwritten in place.** A change to a page writes a new page
and frees the old one; the parent then changes too, up to the root. A
tree is named by its root page, so an old root still names the tree as
it was. This one rule gives three things:

- **Snapshots for readers.** A reader takes the current catalog, which
  is the set of roots, and reads from it for as long as it likes.
- **Atomic checkpoints.** Until the meta page is switched, the file on
  disk is the previous checkpoint, whole.
- **Cheap rollback.** A transaction that rolls back just drops its pages.

A freed page cannot be reused while anything can still read it. Two
things can: a reader on an older version, and the last checkpoint (if
the machine dies now, recovery starts from it). So the free list keeps
freed pages in two waiting rooms, by the version that freed them, and
releases them when the oldest reader has moved on and a newer checkpoint
is on disk. Pages that were allocated and freed between two checkpoints
never were in a checkpoint and wait for readers only; without that, a
bulk load would grow the file by every intermediate version of every
page it touched.

Pages are held in three places:

- **Private** to a writing transaction: its own new pages, which it may
  still change in place. Past a limit they are written to the file early
  (to pages nothing refers to yet), so a huge transaction does not need
  huge memory.
- **Dirty**: committed, not yet in the data file. The log makes them
  durable; the next checkpoint writes them. When too many wait, the
  committing writer writes them to the file early, so that they can
  leave memory. A dirty page may be freed while that writing is under
  way, and nothing can read it any more; its number is still not given
  out until the writing is over. A fork, or the merging of full-text
  segments, writes its own pages to the file without the write lock: one
  given that number could write it first, and the late write of the old
  page would then stand in the file where the new one should be.
- **The cache**: clean pages read from the file, shared by all databases,
  with a byte budget (`DATABASE_CACHE_MB`, 32 by default) and CLOCK
  eviction. Every query passes through the same few pages at the top of
  each tree, so finding a page there takes no lock that another reader
  could hold: a lookup only reads its part of the cache, and a query
  keeps the upper pages it has met at hand for its next row.

In the server, the memory of a page in any of the three comes from a
pool of page-sized slots (`server/src/memory/pages.rs`), not from the C
library's per-thread pools. A page lives as long as the cache keeps it,
and in those pools it was allocated among the short-lived memory of the
request that read or wrote it; once that was freed, the page still in
use kept the pool around it from shrinking, and under a bulk load the
library's pools held two to three times what was in use. A slot freed
is taken again before more memory is mapped, so the pool holds at most
the most pages that were in use at once, and a trim gives the memory of
free slots beyond 4 MB back to the system.

### Trees (`btree.rs`)

Everything stored is a B+tree of byte-string keys and values: a table is
one (primary key to row), each index is one, the large values of a table
are one. Leaves hold `key, value` cells; branches hold `child page,
lowest key`. Cells are at most a quarter of a page, so a split always
has somewhere to put things. There are no sibling links (copy-on-write
would have to rewrite them); a cursor keeps the path it came down by.

A change to one entry moves the bytes after it within its page, on the
page itself if the writer made the page in this transaction and on one
copy otherwise; a page is taken apart into its cells only when it must
split. Keys that arrive in rising order fill their pages: a full
rightmost page is left as it is and a new one started. A `Builder`
writes a whole tree from sorted entries, each page once.

### Keys (`keys.rs`)

A key is the row's key values written so that comparing bytes compares
the values: integers big-endian with the sign bit flipped, text with a
terminator, decimals as sign, exponent and digits, NULL last, a
descending key as the same bytes inverted. A composite key is the parts
one after another, so a prefix of the values is a prefix of the bytes.
That is what makes a `KeyRange` of prefixes work, on the primary key and
on every index alike.

An index entry's key is the index's key values followed by the primary
key; its value says where the primary key starts. So entries with equal
index keys are distinct and ordered by primary key, any entry leads to
its row, and a unique index is checked by looking for another entry with
the same leading bytes.

### Rows (`row.rs`, `blob.rs`)

A row is its column values in the protocol's encoding, with a count in
front. A row read from disk is kept as bytes, with where each column
starts beside them, and a column is decoded when asked for, so a query
that selects two columns of a wide row pays for two. Reading a row of
up to fifteen columns is one allocation, for its bytes. A number or a
text is made from them each time it is asked for, which costs what
copying a kept value would; only a value that costs more to make (a
document, a list, a large value) is kept once made.

A value too large to share a page with its row (a long text) is moved to
the table's tree of large values, cut into chunks keyed by `(id, chunk
number)`, and the row keeps the id and the length. `octet_length` reads
the length; `left` and `substr_bytes` read only the chunks they need. A
column added to a table with rows is not written to them: a row shorter
than the table's column list reads the new column's fill value.

Reading the start of a large value is still a second descent, of the
tree of large values, for every row: a page of mails with a preview of
each body made fifty. A column can ask to **keep the start in the row**
(`keep_start`): the reference to the value then carries the value's
first bytes, cut after a whole character for a text, and `left`,
`substr` and `substr_bytes` are answered from them when they hold all
that is asked. Three rules keep this from changing anything else:

- The start is a copy. The value is stored whole where it was, a
  reference without a start reads the same, and `check` compares every
  start with the value it belongs to.
- A start takes only the room a row has left. Which values leave a row
  is decided as before, with no start counted; what room the row then
  has goes to the starts, in column order, shortened or left out where
  it is not enough. So a start never pushes another value out of its
  row, and a row with a long key keeps a short one or none.
- A row written again around a value that stays where it is (an update
  of another column) carries the reference over with its start, without
  reading the value. A reference stored without a start (every one
  written before the setting existed, and one written where the row had
  no room) stays without one until the value itself is written again.

A reference with a start has a tag of its own beside the plain one, so
a row stored before reads as it did. The setting travels in the byte
that ended a column's stored definition, once the flag for
`auto_increment` alone: a definition that does not use it is stored,
logged, dumped and sent byte for byte as it was, so files from before
read as they did, and a server from before reads the files of a
database that does not use the setting.

### The log (`wal.rs`)

Every commit appends one record to the log: the **logical** changes of
the transaction (insert this row, update these columns of that key,
create this table), not page images. A record carries a CRC that also
covers the log file's generation and the record's position, so a record
from an older file or a torn write cannot be taken for a valid one.

A commit is acknowledged only after its record is on disk. Commits that
arrive while a sync is running share the next one: whoever finds nobody
syncing does it for all that are waiting ("group commit"). That is why
16 connections each making a durable insert get several times the
throughput of one.

A file that grows with every record makes every sync slow, because the
file system must then commit the file's new length as well as its bytes:
measured here, four times as slow. So a log file that gets a second
record is grown ahead of its records with zeros, in steps that double up
to a megabyte, and most records are written over room the file already
has. A record is never empty, so the zeros end the log for a reader.

A log file is synced whole before the next is begun. The first record
written to a file that follows one with records says so: it is preceded
by a **link**, a record of the log's own that names the place where
those records ended. That is what holds a disk to the rule (see "When
the disk fails"). A file that never gets a record has no link.

Tables marked `volatile` (Postgres' `UNLOGGED`) are not logged; they are
emptied on recovery. Their commits need no fsync.

### Checkpoints and recovery (`store.rs`, `db.rs`)

A checkpoint makes the data file current: under the write lock it takes
the set of dirty pages and starts a new log file (a moment's work); then,
with writers running again, it writes those pages, syncs, writes the
other meta page, syncs, and deletes the old log. One runs when the log
passes 8 MiB or dirty pages pass their limit, and at a clean stop.

Opening a database: read both meta pages and take the newer valid one;
write it again and sync it; empty the volatile tables; replay every log
record after it, stopping at the first record that is incomplete or
fails its CRC; checkpoint. In the newest log file such a record is the
tail a crash tore, and it was never acknowledged. In an older file it is
damage, since a file is synced whole before the next is begun; and so is
an older file that ends anywhere but where the next file's link says it
ended. If commits follow the damage in a later file, the database
refuses to open rather than apply them over the gap. Replay runs the
same functions that executed the statements the first time, so there is
one code path to trust.

The meta page is written again because it may have been read from the
operating system's cache without ever having reached the disk: a
checkpoint whose last sync failed leaves it so. Opening then removes the
log that this checkpoint replaced, which would be the only durable copy
of what the page stands for. If the page was on disk, writing it again
writes what is there, and no tear of that changes anything.

### When the disk fails (`vfs.rs`)

Every read, write, sync, creation, removal and renaming of a file goes
through `Vfs`, and any of them may fail. The rule is that **after a
failure the engine does not guess**:

- A write or a sync that fails under a commit or a checkpoint marks the
  database failed. It takes no more writes, and it declines to check its
  files, since what it holds in memory may be half a commit. Readers go
  on reading the last version that was made durable. A restart reads the
  files and decides from them what was committed.
- A sync that failed is never tried again in the hope that it now
  covers what it did not. The system may have dropped the writes it was
  to make durable, and a second sync would then report success without
  them.
- A data file is made under another name and given its own when it is
  whole and synced, so a crash never leaves a database that cannot be
  opened, which would be a server that cannot start. A drop removes the
  data file before the log, so a crash never leaves a database without
  its last commits.
- A read that fails is not a read that found nothing. Recovery ends by
  deleting: the log it has replayed, and whatever the data file holds
  beyond the checkpoint it started from. So it takes something for
  absent on two grounds only, both of them things it has seen: the
  file's length says the bytes were never written, or the bytes were
  read and do not check. A read that returns an error is neither, since
  the bytes may all be there and the next read may give them. The start
  stops with that error, the log and the checkpoint as they were. Taken
  for the torn end of the log, it would end replay early, and the
  checkpoint that follows replay would delete a log with acknowledged
  commits in it. Taken for a meta page that is not valid, it would
  leave the other copy to be chosen: if that is the older, a checkpoint
  whose log was deleted when the newer was written, and to whose length
  the file would then be cut. Only a file too short to hold a copy is
  without it, and an error on either copy stops the start, since a copy
  that was not read cannot be known to be the older.

What no engine can do is keep its promise on a disk that reports a sync
it has not done. The most that can be had is that the loss is seen. A
log that lost records ends early, which gives the database as it stood
at an earlier commit; or, where a later file was begun on the strength
of the sync that lied, it ends short of the next file's link, and the
database refuses to open if commits follow. A data file is weaker here:
a page that was never written leaves the page that was there before,
whose checksum is good. A read that comes to it is given the rows of
another time. Page checksums catch a page that is torn or absent, and
`check` catches most of the rest; catching all of it would take keeping
each page's checksum in the page that points to it. Two things such a
file can hold are reported as damage rather than followed: a log record
that does not apply to it (a table created twice, say) refuses the
start, and a tree whose pages lead back to one another fails the read
that goes deeper than 64 levels, which no tree grows to.

`engine/tests/recovery.rs` runs a random workload over a simulated file
system that can cut power at any write, keep or drop or tear each
unsynced write independently, and checks after every reopening that the
database holds exactly the acknowledged commits, with every index, the
free list and every page accounted for. Half of its forks have another
transaction commit beside them and are carried over (see "Carrying a
fork over"), so that the cut falls into those commits too.

`engine/tests/faults.rs` is exhaustive where that one is random. A
scripted workload makes every kind of commit (alone, in a group that
shares a sync, as a fork, as forks that commit together and are carried
over or run again, beside a checkpoint at three moments of it, with
large values, to tables that are not logged), changes its schema,
restarts cleanly and not, and ends with a drop, a creation and a restore
over a database. Every operation it made on the disk is kept, so the
disk can be rebuilt as it stood before each one, which is where a
process killed at that step leaves it. Then:

- **The power is cut before every operation**, in each way that leaves
  another disk: nothing lost, everything unsynced lost, the last write
  torn at its sectors (the meta page at every one), only the last write
  kept. A sample of those disks has its recovery cut the same way.
- **The disk fills** at every operation that needs room, and stays full
  through the rest of the workload and a restart.
- **Every operation fails, once.** A sync fails as it does on a real
  system: what it was to make durable is on the disk or is not, and no
  later sync writes it.
- **The disk lies** about every sync of the log, of the data file, or of
  both, from one sync on, and the power is cut at points after that.

After each of the first three the database must hold exactly what its
clients were told, or that and the commits that were under way; while
the disk fails, readers must still see every acknowledged commit, and
nothing may be acknowledged that a restart then takes back. After a
lie, a log must give the database as of some commit or be refused, and a
data file must at least never be blamed on anything but itself, nor
make the engine panic.

One test there stands apart from the workload. It commits rows that
only the log holds, kills the engine and makes reads fail: of the log,
of the data file, of each meta page alone. Each time the engine must
refuse to start, with an I/O error and with the files still there, and
once the disk reads again every commit is back.

## Transactions (`db.rs`, `write.rs`)

A **version** is an immutable catalog: every table's definition, its
tree roots and its counters. The database publishes one version at a
time as current.

- A **reader** pins the current version and reads its trees. It takes no
  lock and blocks nobody.
- A **writer** takes the write lock, copies the catalog, and writes new
  pages. At commit it appends its log record, makes its catalog the next
  version, releases the write lock, waits for the fsync, and only then
  is the version published to readers and the client answered. So a
  commit is visible to no one before it is durable, and to every
  connection once the client hears of it.
- A statement that fails rolls back to the start of the statement: its
  pages are dropped and the catalog restored. Inside an explicit
  transaction the transaction is then poisoned, as in Postgres, unless a
  savepoint was taken.
- `now()` is read once when the transaction begins.

A **fork** is a writer without the write lock: a transaction on a private
copy of the newest durable catalog, running beside the writer and other
forks. It reads as a reader does and writes pages nobody else can reach
(lent to it by the store, and counted free by any checkpoint taken
meanwhile, since a crash ends the fork). To commit it takes the lock. If
no commit was made since it began, its copy is the next version as it
stands. Otherwise it cannot be: its pages build on trees that have moved
on. Then one of two things happens:

- If no commit made since wrote anything the fork read, the fork is
  **carried over**: its changes to rows are made again on the newest
  version, and that is committed. Nothing is run again. See "Carrying a
  fork over" below.
- Otherwise the fork is dropped and its owner (the server, which kept
  the requests) runs them again in an ordinary writer, checking that
  each answers as it did the first time. If all do, the transaction's
  owner was told nothing that is no longer true, and committing the
  second run is the same as having run alone at that moment; if one does
  not, the transaction fails with `Conflict`, having changed nothing.

So that the
second run can answer the same, what a statement draws rather than
derives is kept from the first run and given to the second: random ids,
and the numbers of `auto_increment` counters. Every transaction, a fork
or not, takes those numbers from one count kept beside the tables, which
moves on whether or not the transaction commits, so that no two are
given the same. The clock is the fork's own.

### Carrying a fork over (`touched.rs`, `db.rs`)

Eight connections that move money between different accounts are in
nobody's way, and yet nearly every one of their commits finds another
made beside it. Run again, each would hold every other writer off
while its five statements ran a second time. What decides whether a
second run could answer differently is whether anything the first run
read has changed. So that is what is asked, key by key, and the second
run is made only when the answer is yes or cannot be given.

**What a fork read, and what a commit wrote.** Everything stored is an
entry of a tree, and every statement reads through three functions
(`fetch`, `walk_range`, a search) and a handful of constraint checks.
A fork notes each read as a key or a range of keys of one tree; every
transaction that commits while a fork is open notes each key it puts
or removes. A tree is named by its table's number and its place in the
table (the rows, or the nth index). Two transactions **touch** when a
key one wrote lies in what the other read, or is a key the other wrote.

| What a statement read, to answer or to decide what it wrote | What the fork notes | What changes it, and is noted by the commit that does |
|---|---|---|
| A row by its primary key, there or not | that key, in the table's rows | the key of every row inserted, updated or deleted |
| A range of rows | the range as far as it was read: to its end, or through the last row a limit let it give | the key of a row inserted into the range (a phantom), changed or deleted in it |
| A range of an index | the range of entries, likewise, and the key of each row an entry led to | an entry put or removed: a row inserted or deleted, or updated in a column the index reads |
| Whether a unique key is taken (an insert, an upsert, an update of a keyed column) | every entry that starts with the key's values, whether one was found or not | the entry of a row that takes the key or gives it up |
| Whether the parent of a foreign key exists | the parent's key in its rows, or the entries of its unique index that start with the key | the parent inserted, deleted, or given another key |
| Which rows point at a parent being deleted or given another key | the children whose key starts with the parent's, or the entries of the index on the foreign key, or with neither the whole child table | a child inserted, deleted or pointed elsewhere |
| A full-text search | under the index, every key that starts with the search's leading keys, and the key of each row found | a row put into the index or given other words there, noted under its leading keys and then its primary key (a full-text index has no entry per row to note). A row taken out was read, as a row, by every search it answered |
| The next number of a counter | nothing | nothing: the number is the fork's own, kept from every other transaction whether or not the fork commits, so no two can be given the same. The row it numbers is noted like any other |
| The clock, a random id | nothing: they are the fork's own | |
| A way in chosen for a query that names none ("Choosing a way in") | what that way read, as above: a range of the primary key or of an index, or the whole table | as above. The choice itself rests on the filter, the schema and the table's count of rows, and is not noted: another choice on the newest version reads other keys and answers the same (R-Q23) |
| The schema, and a role's rights | nothing | a commit that changes the schema or a role leaves no keys at all, and no fork open beside it is carried: each is run again. A fork that changed either is not carried itself |

A range that was read to its end and held nothing is noted whole,
which is what makes a row that appears in it later a conflict. A range
that a limit cut short is noted only through the last row given, so
that "the newest 50" is not touched by a row older than those.

Run again, a fork gets all of this for nothing: the second run makes
every check anew on the newest version. Asked by key, each has to be
noted where it is made, and one left out would let a commit through
that had read what another changed. That is what `engine/tests/serial.rs`
is for (see "The tests of it" below). Two things lean the other way. A fork also counts
the keys it wrote as read, so that two writes of one key never pass
each other even if the read that preceded one of them were missed. And
"touched" is never taken for "in conflict": a fork that is not carried
is run again as before, which commits it if its answers are unchanged
(a count that still comes to the same, a column it did not select). So
no transaction conflicts that did not before.

**How the changes are combined.** Two forks each hold their own copies
of the pages they changed, from the leaves up to the root of each
tree, and of the catalog. There were three ways to make one version of
two:

- *Merge the pages.* Walk the two trees and the one they both began
  on, and take from each the subtrees only it changed. Where both
  changed one leaf the cells must be merged, and where either split or
  joined pages the two no longer have the same shape. Even where it
  goes through it writes a new path from the root to each changed leaf,
  as a write does, and the counts and counters the catalog keeps per
  table must be merged apart from the pages. It would save the search
  for the row and the making of its index entries, and it would be a
  second way of writing trees, to be kept true to the first.
- *Make the fork's changes again* on the newest version: the fork
  keeps each change to a row as the log would hold it (insert these
  values, update these columns of that key, delete that key), with the
  changes to tables that are not logged among them, and they are
  applied by `Tx::replay`, the function that replays the log after a
  crash. Each costs one descent and one new path, with no statement
  decoded or evaluated, no row searched for, no constraint checked and
  no answer made and compared. Large values, full-text entries, row
  counts and counters come out right because they are made anew on the
  version they join, not carried as pages.
- *Run the statements again*, as before.

The second is what is done. It costs about what the page merge would
where the merge is at its best, and it adds no code that writes: a
change made at a carry is made by the same function as the same change
replayed from the log. Nothing is checked as the changes are made,
because every check the fork made read keys that are as they were; a
change that does not apply all the same (a row to update that is not
there) means a read was not noted, and the fork is then run again,
which reads everything anew, and `database stats` counts it.

**What order the log gives them.** The order it always gave: one record
for each commit, appended under the write lock in the order of the
versions. A carried fork's record is written by the functions that
make its changes again, on the version it joins, so it is the record
of a transaction that ran alone at that moment, and recovery neither
knows nor needs to know which commits were carried. Commits still
share syncs of the log, and each is still answered only when it is on
disk. The log's format is unchanged.

**Whose keys are kept.** A commit keeps the keys it wrote only if a
fork was open when its transaction began; with none open it keeps
nothing and costs what it did. A fork that begins while such a
transaction is under way finds a commit without keys beside it and is
run again. The keys of the newest 1,024 commits are kept, or a megabyte
of them, and a fork that read more than 4,096 keys and ranges is not
asked about by key: beyond either, a fork is run again.

**What this does not do.** Commits still take the write lock one after
another. What has changed is how long each holds it and how often a
transaction is run twice: a fork that touched no other holds the lock
for its changes alone. Making the changes of two forks at once would
take the page merge above, or trees that more than one writer can
change, which copy-on-write from one root is not.

**The tests of it.** A read left out of what a fork notes would show
as a lost update, or as a state no order of the transactions gives,
rarely and never twice. `engine/tests/serial.rs` looks for it three
ways:

- Random transactions are stepped beside each other on one database, a
  statement at a time in a random order, with statements on their own,
  changes of schema, merges and checkpoints between them; each commits
  as the server commits it (as it stands, carried over, or run again
  and compared). Then those that committed are run one after another,
  in the order of their commits, on a second database: every statement
  must answer there as its transaction was answered, and the two
  databases must end the same, by key and through every index, and the
  same again after a power cut. The transactions are drawn to meet in
  every way of the table above, over few keys or many, and in a
  quarter of the cases to keep to keys of their own, where every one
  of them must be carried. `SERIAL_SEEDS` says how many cases.
- The same with the transactions on four threads, in the order their
  commits took.
- One test for each row of the table, in which two transactions are
  stepped by hand to the interleaving that matters: the one that read
  what the other wrote is not carried, and one beside it that read a
  neighbouring key is.

Each kind of noting was taken out in turn (thirty-four changes to the
code, one at a time), and each made one of these fail.

A statement on its own reads the newest commit, which may still be on
its way to the disk. Whatever it then answers, rows or none or an error
such as a key already taken, rests on that commit, so the answer waits
for it as it would for a commit of its own.

A writer that would wait longer than `lock_wait` gets `LockTimeout`. A
connection that holds a writing transaction open and goes quiet for a
minute has it rolled back, so a stuck client cannot stop all writes. One
that sits on a reading transaction is closed after ten: while a snapshot
is held, no page freed since can be used again.

## Executing requests (`exec.rs`, `eval.rs`, `write.rs`)

A query runs as a pipeline in a fixed order: the rows of the key range;
joins (each a lookup per row so far); `each` (one row per item of a
list); the filter; grouping; ordering; offset and limit; the selected
values. With no `order_by` the pipeline stops as soon as the limit is
reached, which is what makes "the newest 50" cost 50 rows.

A row read by a scan is lent to the rest of the pipeline, never given:
what is kept of it is the values made from it. So a scan copies each
row out of its page into one buffer, which it takes back for the next
row. And where a query reads one table, with no join and no `each`, a
name among the selected items can mean nothing but that table's
column: each item is worked out once for the whole query (`Pick`), a
column by its place, a function that can answer from part of a large
value by the column it reads, and the rest evaluated as written, row
by row.

**What a statement read is counted as it reads**: an entry for each
index entry a range or a tree walk gives and each hit of a search, a
row for each row read from a table, by any path. A statement's cost is
what its way in made the server read, whether the query named that way
or the server chose it. The two counts, and the ways the server chose,
are what `Request::Explain` answers with in place of a query's rows, and
what the server writes to its log beside a statement that took longer
than `DATABASE_SLOW_MS`.

Expressions are a tree (`Expr`) evaluated against a chain of scopes:
the current row, the rows of enclosing joins and queries, the proposed
row of an upsert, the old row of an update. NULL follows SQL's
three-valued logic. Comparing values of different kinds is an error,
except that text is read as a uuid, timestamp, date or decimal when
compared with one, as an untyped SQL literal would be.

Writes find their rows with a query, collect them, then change them one
by one through three functions (`apply_insert`, `apply_update`,
`apply_delete`) that keep the row tree, every index and the large values
in step and add to the log record. Constraints are checked before a row
is written: types and NOT NULL, checks, unique indexes, then foreign
keys; a delete then visits the tables that point at the deleted rows.

## Choosing a way in (`plan.rs`)

A query that names its way in (`key`, `range`, `index`, a walk, a
search, `whole`) is run as written and never second-guessed. A query
that names none, which is what `Query::table` gives until it is
narrowed, has its way in chosen when it runs. The same holds for the
query inside a join, a subquery, an `Insert::from_query`, an `Update`
and a `Delete`: each is a query, and each is looked at on its own.

**A choice never changes what is answered** (R-Q23): the same rows, in
the same order, or the same error, as reading the whole table and
filtering. Three things hold for every choice, and each is what makes
one of those true:

- **The filter is still applied, whole, to every row read.** A chosen
  range decides which rows are read, never which are kept. So a range
  that takes in too much costs time and nothing else, and the rules
  below have only to show that a range leaves out no row the filter
  keeps.
- **Rows are given in primary key order**, the order the whole table is
  read in. A range of the primary key is in that order already. A range
  of an index is read whole first, entries only; the primary keys it
  gives are sorted, and the rows are then read in that order. What
  follows the read (joins, grouping, a sort, which is stable, a limit)
  therefore sees the rows it would have seen. An index read in a
  query's own order is the one exception, below.
- **Nothing that could fail is left unevaluated.** The whole table read
  evaluates the joins and the filter on rows a range never reads, and
  an error there (a text compared with a number, a division by zero) is
  that query's answer. So a way in is chosen only for a query whose
  filter and joins cannot fail on any row, which is decided from the
  types of the columns and the values at hand, by a list of what is
  known not to fail: columns, values, parameters, `now()`; comparisons
  between kinds that compare; `and`, `or`, `not`; `is null`; `in` over a
  list of values; `like` on text; `lower`, `upper`, `trim`, `left`,
  `length` and `octet_length` of text; `try_cast`. Whatever does not read the query's
  own rows (arithmetic on `now()`, a column of an enclosing query) is
  computed once, and if that fails the whole table is read and fails as
  it would have. A query with anything else in its filter (arithmetic
  on a column, a subquery, a JSON function) reads the whole table, as
  it did before there was a choice.

**What "light" means.** The choice is made by rules over the filter as
written and the table's definition. There are no statistics, nothing is
sampled, and nothing is kept between statements: a statement is looked
at each time it runs, with its parameters' values in hand, against the
tables as they are in the version it reads. So a prepared statement
needs no plan kept for it, and an index created or dropped since it was
prepared is simply there or not when it next runs. The one count used
is the table's row count, which the engine keeps anyway (below).

**Which filters a rule can use.** The filter is taken apart at its top
level `and`s into conditions that must all hold. A tree (the primary
key, or an ordered index) fits by its leading key parts:

- **Equality** on a key part: `part = value`, `part is not distinct
  from value`, `part is null`, and `part in (values)`, which gives a
  range per value. Parts are bound from the first on, without a gap.
  Lists on several parts multiply; a part whose list would make more
  than 256 ranges is left to the filter, with the parts after it.
- **A range** on the part after those: `<`, `<=`, `>`, `>=`, from one
  side or both. A range never takes in the entries whose part is NULL,
  on a rising key or a descending one, since no comparison holds for
  them.
- A **value** is whatever is the same for every row of the query: a
  literal, a parameter, `now()`, an enclosing query's column, and
  expressions of those. It is used as a bound only if it is of the
  part's own kind, or a text that reads as it (a uuid, a timestamp, a
  date or a decimal written as text, as a comparison reads it). An
  integer compared with a decimal column compares, but is not used: the
  rule is that the bytes of the bound are the bytes a stored key would
  have. A value that is NULL makes a condition that holds for no row,
  and nothing is read.
- A **key part** is a plain column, or an index's key expression
  written the same way in the filter (`lower(email)`), when its kind is
  one whose keys sort as its values compare: bool, int, decimal, text,
  bytes, uuid, timestamp, date. Floats are left out, because a NaN
  sorts in one place as a key and in another as a value; so are JSON
  and lists.
- A **partial index** is used only if its condition stands in the
  filter, as one of the conditions that must all hold, written as the
  index has it. Nothing is deduced: `n > 5` does not imply `n > 3` here.
- A **unique index** is read like any other; one whose whole key is
  bound is preferred, since it gives one row.

**What is left alone.** `or` at the top of a filter (it is evaluated,
not split into ranges); a multi-valued index (`on_each`); a full-text
index, which has its own way in; a query with `each`; a join that is
not a plain lookup (see below). Each of these reads the whole table as
before.

**When two fit**, the order is fixed, so the same statement on the same
schema with values of the same kinds always takes the same way: a tree
whose whole unique key is bound; then more parts bound by equality;
then a range on the next part, from both sides before one; then the
primary key before an index; then the index defined first.

**An index range given up.** A range of an index is gathered before
any row is read. If it turns out to hold more than a quarter of the
table's rows (and more than 1,024 entries), or more than about a
million entries, it is dropped and the whole table is read: by then
reading in key order is as cheap, and the keys held to be sorted are
bounded. Nothing has been given out at that point, so the answer is
the whole table's by construction.

**Order and limit** (R-Q24). A query with an `order_by`, a `limit` and
no `with_total` reads its whole range and sorts, when its way in is
named. Where none is named, a tree whose key parts, after those bound
by equality, are the `order_by` columns in order is read in its own
order, and the read stops when the page is full: the untuned "newest
50 of a mailbox". It is taken only if all of this holds:

- Every sort key is a plain column of a kind listed above, each with
  the direction and the place for NULLs that the key has, read forwards
  or all backwards.
- Rows that tie on the sort keys come in primary key order, which is
  where a stable sort of the whole table leaves them: the key parts
  after the sort keys must lead with the primary key. Read backwards,
  ties would come reversed, so then there may be none: the sort keys
  and the bound parts must take in the primary key.
- The query has no joins, no `distinct` and no grouping, and what it
  selects cannot fail either: rows past the page are never selected
  now, and the whole table read selects every row before it sorts.
- **No other tree binds more parts by equality.** A narrower range is
  never given up for an order: reading in order stops early only if
  the filter keeps most of what it meets, which rules cannot know, and
  a range that is narrow by equality is bounded whatever the data.

**Joins and subqueries are in scope, each as a query of its own.** The
inner side of a join runs once per row so far, with that row as its
enclosing scope, and a column of the outer row is a value for it: so
`join(Query::table("users").filter(col("users.id").eq(col("s.user_id"))))`
is a lookup by primary key per row, chosen each time it runs. Nothing
is reordered, no join is turned into another kind, and the outer side
is not chosen by what the inner side could do. Choosing per row costs a
look at the filter per row, which is small beside the table read it
replaces. What the *outer* query needs of its joins is only that they
cannot fail on the rows it will no longer read: a join qualifies if
its query is a plain lookup (no joins of its own, a filter that cannot
fail, a named range whose bounds are of the key's kinds, or no way in
named) of a table the statement's role may read; otherwise the outer
query reads its whole table. A role is asked for its right at every
table a statement comes to, before anything is chosen for that table,
so a choice reads nothing its role may not (R-A2).

**Writes are chosen for, by range.** An `Update` or a `Delete` finds
its rows with a query, collects them all, and only then writes
(`Tx::targets`). The query goes through the same function as a read's,
so its rows are the same rows in the same order by the argument above,
and since no row is written until all are found, what is written is
the same (R-W14). The read in an index's own order is not used for
writes: their sort is made in `targets`, not by the query.

**Seeing the choice.** Each choice is noted beside the counts of what
was read: the table and the tree, or the whole table when nothing fit
or a range was given up. `Explain` answers with them in a fifth column,
`way`, and the slow-statement log ends its line with them. A statement
whose way in was named shows that, and is not marked as chosen. A
query that ran its inner side many times shows each distinct choice
once, up to eight.

**It is the default.** A query that names no way in is chosen for
unless it asks otherwise. The case for: the queries it changes are
exactly the ones that read a whole table to keep a few rows, it changes
their cost and never their answer (`engine/tests/planner.rs` runs each
generated statement both ways and compares), and an application gets it
without a new client. The case against: a statement's cost is no longer
read off the statement alone, since it depends on which indexes exist;
and an application that relied on a whole-table read's timing, or on
its failing by deadline, sees that change. Two things answer that. A
query can say it wants the whole table, `Query::whole()` (a way in of
its own on the wire, from protocol version 7), and is then never chosen
for. And a server started with `DATABASE_PLAN=off` chooses for nobody,
which is also how a client of an older protocol version gets the old
behaviour.

## Full-text indexes (`fts.rs`, `text.rs`)

The one index that is not a tree of entries. An entry per word per row
would be hundreds of writes all over a tree for each row. Instead:

- A new or changed row is **pending**: its words and scores are stored
  as they are, and a search reads the pending rows directly.
- When pending rows pass 256 KiB they become a **segment**: for each
  word, the list of rows that hold it, as differences between row
  numbers (two or three bytes a row), written as a tree in one pass.
  Each row's words are stored in order, so the segment is written by
  merging the rows as they lie, with nothing copied out per word.
- Segments of a similar size are **merged** four at a time, so each
  entry is rewritten only as often as the index quadruples. Where no row
  of theirs has died, their lists are joined as stored, not taken apart.
- A row deleted or changed is forgotten (its number no longer leads to
  a row) and its entries are dropped when its segment is next merged,
  or at once when half a segment is dead.
- Segments are **merged beside the writers.** A merge reads nothing but
  segments, which never change once written, so the writer that makes
  one due only says so. A thread of the engine's merges on a version
  held as a reader holds one, into pages lent by the store as a fork's
  are, and takes the write lock only to put the merged tree in place:
  a commit with nothing in the log, which after a crash is simply not
  there (the log's rows are indexed and merged again as it is
  replayed). The tree is put in place only if the segments it read are
  in the index as they were: the same trees, ranges of row numbers and
  counts of dead rows. A tree is only ever replaced, its pages are not
  given out again while the merge holds its version, and a row cannot
  die without its segment's count rising; so equal segments hold
  exactly the rows the merge kept. Otherwise the merge is dropped. A
  writer still merges at once a segment that is mostly dead, and the
  cheapest run of segments once more than 40 have gathered, so that a
  search never meets many. A merge given up on when the engine stops is
  made again when it next opens the database: the thread looks for due
  segments in each database it opens.

A search looks each word up in every segment (a handful), intersects the
lists, and adds the scores. Text is cut into words and, for English,
stemmed by the Porter algorithm, with the same code that `Func::Matches`
and `Func::Headline` use without an index. A text's words are gathered
sorted and packed in one buffer, and a row's words are held in the form
a pending row stores them: nothing is allocated per word.

Cutting text into words needs nothing but the text, so an insert of
more than a few rows can have it done before its turn to write (see
"The server"). Words cut
ahead are used for a row only if the text the row is written with is
the very text they were cut from, compared whole: a default in place of
a text not given, an upsert that writes another text, or a table changed
meanwhile only means that the row is cut again under the turn.

## The server (`server/`)

One process serves every database in the data directory. Each connection
is a task on a small pool of threads (at most four). A frame is a
four-byte length and a payload; a result too large for one frame is sent
as several.

**A request is answered on the thread that read it, when it can be.**
Waking another thread costs more than most requests do: with every
request handed to a thread of its own, a point lookup took 70 µs where
Postgres took 53, and a durable insert 400 µs against 170. So:

- A **read** is tried where it is for a quarter of a millisecond. If it
  has not finished, it is abandoned and begun again on a thread of its
  own, where it may take as long as it likes. A read changes nothing, so
  nothing is lost but that moment; and a slow query cannot hold up the
  connections that share the thread.
- **Writers queue for their turn** at a database without holding a
  thread, in a gate the server keeps per database; whoever has the turn
  finds the engine's own write lock free (but for the moments a
  checkpoint holds it).
- A **brief write** (a few rows inserted, rows updated by key, in a
  small request) is a job for the gate: it runs where it arrives if the
  turn is free, and otherwise whoever holds the turn runs the jobs
  waiting behind it, back to back, before passing it on. Each
  connection then sends its own answer. Between two small writes
  nothing waits for a task to be woken, which costs more than the write.
- Anything else, and every delete not by key, for what it may cascade
  to, takes the turn itself and runs on a thread of its own.
- An **insert of more than 8 rows, or of more than 64 KiB**, that is
  its own transaction, into a table with a full-text index, first has
  its texts cut into words on the connection's own thread, beside
  whoever has the turn (`session/load.rs`). An upsert is one of these:
  its rows that are written as they were sent use the words cut ahead.
  Several connections that load at once then cut
  on as many cores, and take turns only to store rows and the words
  already cut.
- An **optimistic transaction** is a fork (see "Transactions"): its
  statements run without the turn, and the connection keeps each
  request with a digest of its answer and what it drew. Its commit is a
  job like a brief write: attach the fork if nothing was committed
  beside it; carry it over if what was committed touched nothing it
  read; or else run the requests again and compare the digests. A
  transaction asked for something not worth doing twice (a large
  statement, a change of schema) is settled the same way early and
  carries on holding the turn.
- A **commit** writes its log record, passes the turn on, and then
  waits for the disk without holding a thread: if nobody is syncing the
  log it syncs it itself, once, and otherwise it is told by whoever is.
  Only when its version is on disk and published does the client hear.
  A commit that put nothing in the log (it changed only tables that
  need not survive a crash) is published at once. Where the pool has
  one thread (one CPU), the commit that syncs first hands the thread's
  other connections to another thread, and syncs where it is: otherwise
  none of them could read a request or write a record while the sync
  runs, and each commit would take a sync of its own. The hand-over
  happens while the disk works and the CPU would be idle; with more
  threads than one, the others serve meanwhile and nothing is handed
  over.

**What a small request costs is mostly not the engine**: the trip
through the network stack, decoding the request into a tree of
expressions, and for a transaction one round trip per statement. Three
things cut that, each a request kind of its own (`message.rs`):

- A **prepared statement** is kept by the connection, decoded, under a
  number its client chose; run again, the request is that number and
  the values for the statement's parameters (`Expr::Param`), which the
  evaluator reads from its context. Nothing is substituted into the
  tree, so nothing is rebuilt. The client sends the statement with the
  first request that names it on a connection, so preparing is not a
  round trip of its own. A connection keeps 256, letting go of the one
  used longest ago; asked for one it let go it says so, having run
  nothing, and the client sends it again. A session lookup's request
  went from 54,700 instructions in the server to 37,800.
- A **transaction begins with its first statement** (`BeginWith`): one
  request, answered as the statement. If the transaction cannot begin,
  or the statement is refused before it could (it is not a statement,
  or one too large to keep), the connection is left with a dead
  transaction that can only be ended, as after a failed statement, so
  that whatever the client sends next cannot run outside the
  transaction it was meant for. Only a statement the connection no
  longer keeps is answered with nothing begun: the client sends that
  request again.
- A **batch** is a whole transaction in one request, for statements
  that need no answers from each other. It runs as one job in the
  gate, like a brief write: it has the turn while it runs, so there is
  no fork, nothing to compare at a commit and nothing to run twice. A
  statement can carry the number of rows it must affect, and the batch
  is undone if it does not: a condition without a round trip. The
  answer is each statement's result in order, or one error.

A fork run again by the server (see "Transactions") runs each kept
statement with the values it had the first time: they are part of what
the connection keeps of a step.

A connection says which database it wants and proves it with that
database's password (stored as a salted hash; the admin password comes
from the environment and may do anything). The protocol is not
encrypted: the server is meant for a private network, such as the one
between an application's containers.

### Roles (`catalog.rs`, `write.rs`, `exec.rs`, `session/role.rs`)

A database's own password may do anything in it. Beside it a database
may have **roles**: each a name, a password of its own, and rights on
tables (`PROTOCOL.md`, "Roles", has the list of what each statement
needs). Three decisions shape the code.

**Roles are part of the catalog.** A version of the database is its
tables and, with them, who may do what to them. So a change of rights
is a commit like any other: one writer at a time makes it, the log
holds it (one record per role changed, the role whole), it is answered
when it is durable, a reader sees it whole or not at all, a rollback or
a savepoint undoes it with the rest, a checkpoint stores it with the
tables, and a dump carries it. Nothing about rights is kept anywhere
else, so nothing about them can disagree with the tables after a crash:
`engine/tests/faults.rs` changes roles through its workload and
compares them, with the rows, after every cut. The rights held on a
table are removed in the transaction that drops the table, and by
replaying the same record, so a table made later under the same name
is one nobody was granted. A catalog without roles is stored as the
bytes it always was.

**The engine asks, at the table.** A transaction is given the role its
statements run as, and every place where a statement comes to a table
asks whether the role may: `exec::table_of`, through which a query
reads its own table, each table it joins and the table of every
subquery in any of its expressions; the statements `insert`, `update`,
`delete` and `ddl` of a writing transaction; the check of a foreign
key's parent; and, before a delete looks at a row, the tables its rows
can take with them. There is no walk over a statement beforehand that
lists the tables it will touch: such a list would have to be kept true
to every expression that can hold a query, and one that was missed
would be a hole. Asked where the table is opened, a way to a table
that is added later is asked too. The price is that a read is refused
when the statement comes to it: a subquery that no row calls for reads
nothing and is not refused. A delete is not left to that, because what
it removes by cascade should not depend on which rows it finds. The
log's replay and the loading of a dump run as no role, and are asked
nothing. The question is asked before the table is looked for, so the
answer is the same for a table that does not exist. And a refusal names
only tables the role could know of: the one its statement named, and
the ones that table's definition names. A table that points at the
statement's own (which a definition does not say) is named in a refusal
only to a role that holds some right on it.

**The session cannot begin a transaction any other way.** Every
transaction a connection's statements run in is begun through `As`,
the database as that connection may use it, whose `begin_read`,
`begin_write` and `begin_fork` stand in front of the database's own and
give the transaction the connection's role. A statement on its own, a
batch, a bulk load, a prepared statement, an `explain`, a fork run
again at its commit: each begins its transaction there, so none has a
check of its own to forget. A role's rights are those of the version
its transaction is on. For a statement on its own, a batch and an
exclusive transaction that is the newest, so a revoke that was answered
binds them. A reading or an optimistic transaction stays on the version
it began at, and would go on by the rights of that version; so the
session compares the role as it was then with the role as it is, before
each statement, and ends the transaction if what the role holds has
changed. (A role is the same allocation in every version from one
change of it to the next, so the comparison is mostly of two pointers;
where they differ the rights themselves are compared, so that a change
of the role's password alone ends nothing.) An optimistic transaction that
wrote cannot commit past a change of rights in any case: the change is
a commit, so the fork is run again on the newest version, as its role
now is.

A role is named in the greeting's `database`, after a `/` that no
database's name can hold: every client of every protocol version has
that field, so every one can connect as a role, and a server from
before roles answers such a greeting as it answers any database it does
not have. The password sent with a role's name is compared with the
role's alone, the administrator's not at all. A role's password is
stored in the catalog as the database's is stored in `ACCESS`: a salt
and a SHA-256.

A connection that is not a role's pays for none of this but a branch
where a table is opened.

Given a path, the server also listens on a **Unix domain socket**
there. A connection is served the same whichever way it came (the
session is written over any pair of byte streams), and is asked for the
same password; what differs is that the file's permissions decide who
may connect at all, and that each request and answer skip the loopback
network's work: 15 µs of a round trip on macOS, 2 µs on Linux, as
measured (`PERFORMANCE.md`).

Named locks live in the server, per database and name, owned by a
connection and released when it closes.

**Large requests share a memory budget** (`session/budget.rs`). A
request larger than 64 KiB, once its bytes have all come, takes a share
of 4 MiB, counted in its bytes on the wire, before it is decoded, and
gives it back once it is answered; one that finds the budget spent
waits, in the order of arrival, with its bytes in memory as they would
be without the budget. What the budget bounds is the decoding, the
cutting of texts into words and the wait for the turn, where a request
is held twice. Nothing shared is held while the server waits on a
client: the share is taken only after the frame has come, so a client
that sends a large statement slowly, or announces one and goes quiet,
keeps only its own connection waiting; and a dump, which writes to the
client as it goes, gives its share back before it starts. A request of
ordinary size takes nothing and never waits; one larger than the budget
takes all of it and runs alone. A connection that holds the turn between
requests (an exclusive transaction) never waits for the budget, since
whoever holds the budget may be waiting for that turn: it takes what is
free of its share, which may be less than the share or nothing, and
runs. As a large request is answered, the memory it held is
handed back to the system, at most five times a second, rather than
left in the allocator's pool of the thread that decoded it. Only the GNU
C library keeps such pools and is asked to (`memory.rs`); built for any
other, the server has the budget alone.

## Dump and restore (`dump.rs`)

A dump is a stream: a header, then for each database its name and
password hash, each table's definition and rows in batches, its roles
if it has any, and a closing record with counts; every record carries a CRC, and the stream
ends with a count of databases. It is taken from one snapshot per
database, so it is consistent however long it takes and writers are not
held up.

A restore reads the stream into new databases under temporary names,
row by row, rebuilding every index as it goes. The rows are taken as
they were dumped: each record's checksum is verified, but unique keys,
foreign keys and checks are not tested again. Only when the whole stream
has been read and verified are the databases renamed into place. A stream that is cut short or
damaged leaves the server as it was.

## Limits worth knowing

| What | Limit |
|---|---|
| A key (primary or index, all parts together) | 1,900 bytes |
| A value | 256 MiB per request frame |
| One transaction's changes | 1 GiB of log; a larger one fails at commit and must be made in parts |
| Text cut into words for a full-text index | the first 1,000,000 bytes; words over 64 bytes are skipped |
| Nesting of expressions and JSON | 100 levels |
| Writers | one at a time per database; an optimistic transaction runs beside them and takes its turn only to commit, an exclusive one holds it between its requests |
| Text order | by bytes (use `lower()` for case-insensitive order) |
