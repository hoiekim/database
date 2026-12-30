# How it works

A map of the code for whoever changes it next: what each part does, the
rule it keeps, and why it is built that way and not another. The
requirements are in `REQUIREMENTS.md`; the client's contract is in
`CLIENT.md`; the wire protocol is in `PROTOCOL.md`; running it is in
`OPERATIONS.md`; how it compares with Postgres, and why, is in
`PERFORMANCE.md` for speed and in `DURABILITY.md` for what a commit
survives.

```text
protocol/   values, expressions, queries, the wire format     (no I/O)
clients/    rust/: the typed async client applications use;
            typescript/, python/: the same client in those languages   (from PROTOCOL.md, not from the Rust)
engine/     storage, transactions, query execution            (no network, no async)
server/     the network server and the `database` command; and the server
            without a network, for an application to hold (`Embedded`)
bindings/   `Embedded` for Node and for Python, under the clients of those languages
bench/      the same workloads against this and against Postgres
deploy/     kubernetes/: a cluster of servers and its routers
```

An application holds a `Client`. A request is a Rust value (`Query`, `Insert`,
`TableDef`, ..) encoded into one frame and sent over TCP, in the clear
or under TLS, or over a Unix domain socket to a server on the same host. The server decodes it and
calls the engine, which runs it against one database's files and returns
rows.

## What was left out, and what that bought

There is no SQL and no optimizer. A `Query` names the index it reads
and the range of keys; joins are lookups the client spells out; a filter
is applied to whatever the range gives. What a query names is exactly
what runs, so the same request always costs the same, and the executor
is about a thousand lines.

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

A database named `shop` is two kinds of file in the data directory,
beside two that the whole server keeps:

```text
shop.db             pages of 8 KiB
shop.wal-0000000007 the log of commits since the last checkpoint
shop.wal-spare      a log file a checkpoint let go of, as zeros: the next one begun
ACCESS              every database's password hash (one file for the server); roles are in each database
LOCK                held while a server has the directory open
```

### Pages (`page.rs`, `store.rs`, `cache.rs`)

The data file is an array of 8 KiB pages, each with a 16-byte header that
holds a CRC of the page. A page that fails its CRC is reported as
corruption, never returned.

Pages 0 and 1 are two copies of the **meta page**: where the catalog and
the free list are, how many pages the file has, which log file continues
from here. A checkpoint writes one, syncs, and then writes the other, so
there is always one whole meta page that describes a whole, synced
state, and between checkpoints both describe the same one (see
"Checkpoints and recovery" for why both).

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
  committing writer writes those that have waited longest to the file
  early, until half as many are left, so that they can leave memory:
  once it has let go of the write lock and of the server's turn, so
  that the next writer does not wait for it (`Database::write_out`).
  Those that came last are the ones the next statement is likeliest to
  copy again, as it does the leaves of a table filled at random keys:
  written out, each copy was a write, where the checkpoint writes the
  last of them once. A dirty page may be freed while that writing is under
  way, and nothing can read it any more; its number is still not given
  out until the writing is over. A fork, or the merging of full-text
  segments, writes its own pages to the file without the write lock: one
  given that number could write it first, and the late write of the old
  page would then stand in the file where the new one should be.
- **The cache**: clean pages read from the file, shared by all databases,
  with a byte budget (`DATABASE_CACHE_MB`, 32 by default) and CLOCK
  eviction. Every query passes through the same few pages at the top of
  each tree, so finding a page there takes no lock that another reader
  could hold: a lookup only reads its part of the cache.

**A thread keeps the pages it read last** (`near.rs`): thirty-two of
them, a quarter of a megabyte at most, between its queries. Finding a
page in the shared cache waits for nobody, but it writes: the lock of
that part of the cache is taken and let go, and a share in the page is
taken and given back. Each of those is a write to memory that every
reading thread writes to, for the same few pages at the top of each
tree, and a cache line that several processors write in turn moves
between them each time. Measured, two threads together looked up fewer
rows a second than one did alone (`PERFORMANCE.md`, "The SQLite
family"). A page a thread has kept is read with no write that another
thread sees. A branch is kept as a copy of the thread's own, because
even the count of who shares a page is such a write, made by every scan
that descends through it; a leaf is kept as the share it was read with.

What is kept is still the page for as long as its number names that
page. A page is never changed once committed, so its number can come to
name other bytes only by being freed and given out again, and each time
any number is, the process counts it. A thread lets go of all it keeps
when that count has moved since it last looked. A reader holds a
version while it reads, and no page its version can reach is given out
meanwhile: so what a thread kept under a number was read before that
number could be given out, and the count moves before it is. Under
writes the count moves with nearly every commit and little is found
there, but the top of a written tree is a new page with every commit
anyway; this is for the reading between writes, and beside the writes
to other trees.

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
copy otherwise; an entry replaced by one of the same size (a branch's
child that moved, most rows written again) moves nothing else. A page
is taken apart into its cells only when it must split. Keys that arrive
in rising order fill their pages: a full rightmost page is left as it
is and a new one started. A `Builder` writes a whole tree from sorted
entries, each page once.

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

A large JSON document is **packed** where that makes it an eighth
smaller or more (`pack.rs`): LZ77 as LZ4 does it, each run of four
bytes or more that occurred in the last 64 kB replaced by how far back
it was and how long it is. A document's keys repeat, and so do its
words: the benchmark's documents of 9 kB pack to about two fifths. The
reference to a packed value has a tag of its own and carries the bytes
it takes in the tree beside its length, so a row stored before reads
as it did. A packed value is read whole and unpacked, as a document is
read whole anyway, to be parsed. A text is never packed: `left`,
`substr_bytes` and a start kept in the row (below) read only the bytes
they need of it, which a packed value could not give them.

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

A row inserted with a packed document is logged with the document as
it was stored, packed, in a record of its own kind that recovery
unpacks into the same row. The log, and the archive that copies it,
are then smaller by as much as the data file is.

A log that is kept in an archive (see "The archive") **stamps** its
records: each begins with a byte no change begins with and the time of
its commit, never earlier than the record before it says, whatever the
clock does meanwhile. A log that is not kept has no stamps and is
written as it was before there were any.

### Checkpoints and recovery (`store.rs`, `db.rs`)

A checkpoint makes the data file current: under the write lock it takes
the set of dirty pages and starts a new log file (a moment's work); then,
with writers running again, it writes those pages, syncs, writes one
meta page, syncs, writes the other, syncs, and lets go of the old log,
or, where the log is kept, copies it to the archive first (see "The
archive"). One file let go of is kept, written over with zeros, to
begin the log again at the next checkpoint; any other is deleted. One
runs when the log passes 8 MiB, when the database has
been quiet for five seconds after a write, with an archive once a commit
has waited `DATABASE_ARCHIVE_SECONDS` to be copied, at a clean stop, and,
after a wait, when the archive refused a log file or a base, whether or
not anything was committed since. Dirty pages past their limit are
written out early, without a checkpoint.

**A checkpoint's pages reach the disk as they are written, a megabyte
at a time.** Each stretch of the data file is sent to the disk once a
megabyte of it has been written (`File::write_back`: Linux's
`sync_file_range`, as Postgres's `checkpoint_flush_after`), with any
pages written out early that lie in it, and the sync after the last
finds little left. Written whole and then synced, a checkpoint was one
long write that every commit's sync of the log waited behind: on a disk
of 100 MB a second, up to 94 ms each. The archive's copies of log files
and bases are sent the same way. Failing to send is failing to write,
whatever the sync after it says: the data file takes no more writes, as
after any failed one, and a copy to the archive fails.

**One thread of the engine makes them, for every database, and sleeps
when there is none to make.** While some database holds commits that
are not yet in its data file, the thread looks four times a second
whether a checkpoint has come due for it: its log grown long, five
seconds gone by since its last commit, or, with an archive, its commits'
time to be copied there. A database with nothing committed since its
last checkpoint has none to wait for. When that is all of them the
thread waits to be told otherwise, and a database tells it at three
moments: its first commit since a checkpoint, the commit that takes its
log past 8 MiB, and when its archive refuses something that is to be
offered again. The second is so that a log written fast is checkpointed
at that size and not at what it reaches by the thread's next look: a
bulk insert wrote four times as much in a quarter second, and the
checkpoint's writes, all at once, held up the syncs of the commits
beside them. Between those nothing comes due that the thread is not
already looking for, so a server nobody writes to wakes for nothing
(R-O5). It did not always: the thread used to look every quarter
second whatever had happened, which was four wake-ups a second for as
long as the server ran. Where the
archive forgets histories that ended long ago, the thread also wakes
once in ten minutes to look for them.

**Both meta pages hold the newest checkpoint.** The first to be written
is the one whose turn it is, so that a write of it cut short leaves the
checkpoint before in the other, whole, with the log that leads on from
it still there. Only when that page is on disk is the other written, and
nothing of the checkpoint before is let go of until both are: not its
pages, and not its log. The second write is what a damaged page asks
for. A meta page's fields lie in its first sector, so a write torn at
its sectors leaves the old page or the new one, whole; a page that reads
and does not check is a sector the power failed in the middle of, or a
page damaged where it lay, perhaps long after. With the checkpoint
before left in the other page, a start could not tell the two apart, and
for the second it would take a checkpoint whose log was removed when the
newer one was made: the database as it stood then, cut back to that
length, with every commit since missing and nothing said. (A server
stopped in good order is exactly that case: its log holds nothing, and
one flipped bit in one page was then enough. `engine/tests/faults.rs`,
`a_header_copy_damaged_at_rest_loses_no_commit`.) With both pages the
same checkpoint, either may be damaged and the other is the truth.

Opening a database: read both meta pages and take the newer valid one;
write it again to both, the one it was read from first, each synced;
empty the volatile tables; replay every log
record after it, stopping at the first record that is incomplete or
fails its CRC; checkpoint. In the newest log file such a record is the
tail a crash tore, and it was never acknowledged. In an older file it is
damage, since a file is synced whole before the next is begun; and so is
an older file that ends anywhere but where the next file's link says it
ended. If commits follow the damage in a later file, the database
refuses to open rather than apply them over the gap. Replay runs the
same functions that executed the statements the first time, so there is
one code path to trust.

A record of the newest file that the disk damaged after it was synced
reads as a torn tail does, and the acknowledged commits after it are
then let go of with it. Nothing in the file tells the two apart (a
group of commits that share a sync can be torn in its middle and whole
at its end), and Postgres ends its recovery at such a record in the
same way. What the start does is say so, with how many bytes lie beyond
the record and how many of them were written to: a torn tail is a
record or a few, and more than that is a reason to restore from the
archive.

The meta page is written again because it may have been read from the
operating system's cache without ever having reached the disk: a
checkpoint whose last sync failed leaves it so. Opening then removes the
log that this checkpoint replaced, which would be the only durable copy
of what the page stands for. If the page was on disk, writing it again
writes what is there. The other page is then written too: it may hold
the checkpoint before (the stop came between the two writes, or the
file was last written by a build that left it so), or not check. A
start that finds a page that does not check says which in the server's
log, since a disk that damaged that page may have damaged others. It
says one thing more, for the one case this does not cover: a file last
checkpointed by a build that wrote the two pages in turn has the
checkpoint before in its other page, and if the newer page was the one
damaged, this start is from the older, as any start of such a file
was. Nothing in the file says which build wrote it last, so the line
says to compare the database with its archive or a dump. After this
start the file's pages are alike and the case is closed.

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
- A panic is a failure like any other. Between a commit's record
  reaching the log and the commit becoming the version the next writer
  builds on, and all through a checkpoint, the files and what the
  database holds in memory say different things. An error there marks
  the database failed; so does a panic that passes through (`db.rs`,
  `Critical`), whatever raised it. Left running, the database would take
  the next commit on the version before and log it after a record that
  version does not hold; and where the two cannot both apply (a client
  that tried its insert again), no start could replay the log. Postgres
  draws the same line: a server process that dies takes every other
  down with it, and the cluster starts again from its log. The thread
  that makes every database's checkpoints goes on to the others. A
  panic under the log's own sync stops the log as a sync that failed
  does (it is not synced again, by a commit or by the checkpoint that
  would begin its next file), and the commits that waited on that sync
  are let go of, not left waiting for one that nobody is making.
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
free list and every page accounted for.

`engine/tests/faults.rs` is exhaustive where that one is random. A
scripted workload makes every kind of commit (alone, in a group that
shares a sync, as a fork, beside a checkpoint at three moments of it,
with large values, to tables that are not logged), changes its schema,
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

### The archive (`archive.rs`)

The log is what was done to the database, in order; the data file is
only where that had got to at the last checkpoint. Keeping the log is
therefore keeping every state the database was ever in, and that is all
restoring to a moment needs. Three things are kept, in a directory the
operator names, one subdirectory for each **history** (a database's
name and its data file's uuid):

- **Log files**, each copied before the checkpoint that passed it
  removes it. A copy is the file's header and the records that check,
  followed by a **seal**: a time, read when the next file was begun,
  that no commit in the file was made after and none in a later file
  before. The seals are how the archive knows up to what time it is
  everything that was committed, which the time of its last commit
  would not say.
- **Bases.** The log is logical, so it applies to one thing only: the
  data file it was logged against, as it stood where the log begins. A
  base is that file as of a checkpoint, with a trailer that says which
  log file continues from it, a time no commit in it was made after,
  and a CRC of its bytes. It is copied while the server runs, with
  that database's checkpoints held off and nothing else: a checkpoint's
  pages are never written again before the next checkpoint, so the
  bytes read are that checkpoint whatever transactions write meanwhile
  to pages it does not name. **Every page the checkpoint names is
  checked as it is copied**, and a page that is not the one that was
  written stops the base: a copy of a damaged file would be a damaged
  base under a good checksum of its own, to be restored from, and in
  time the reason the bases before it are removed. While no base can be
  taken, nothing is removed from the archive for its age: what it holds
  is then the only whole copy, and the log is logical, so a base from
  before the damage and the log since make every page again.
- Nothing else. There is no index of the archive and no state beside
  it: what a history holds is what its directory lists.

**The rule the archive is written by: a log file leaves the data
directory only when its copy is whole in the archive.** A copy is
written under another name, synced, renamed, and its directory synced,
and only then is the original removed. If any of that fails the
original stays, and the next checkpoint begins the copy again from it.
Every acknowledged commit is therefore in the archive or in a log file
of the data directory, at every instant, including the instants of a
crash; and an archive that cannot be written costs room in the data
directory and nothing else. A copy whose directory sync failed is taken
back out of the directory, as well as that can be done, and the
database keeps its own count of what the archive has taken and believes
a listing no further than that: a directory may show a file that a
power cut would take back.

**A base is written only where the log files lead to it or begin with
it.** The newest base in a history is then always one that every log
file there is before, or follows without a gap, so that a server that
starts needs only the directory's listing to know which file the
archive lacks next. A base that was asked for is written after the log
files before it, not before them: written first, a crash between the
two would leave a base that the files still in the data directory seem
to precede, and they would be removed as covered. (`archive.rs` in
`engine/tests` found this by killing the engine at every step.)
Where nothing in the archive leads to the log the database now has (its
first start with an archive, an archive that was emptied, a server run
without one for a while), a base is written first and the archive
begins again from it.

**What is old goes.** The archive keeps what restores the last while (a
week by default) and removes the rest itself; an archive that only
grew would in the end be the reason a disk filled. Removing needs a
base to remove up to, so a database whose newest base is as old as the
archive keeps is given a new one at its next checkpoint, and then
everything from before the newest base that is itself that old goes.
The bases go first and the directory is synced before any log file
does: a power cut keeps or loses each unsynced removal on its own, and
a log file missing after a base that is still there would be a hole,
where log files left before the oldest base are only litter, removed
the next time round. (The test that kills the engine at each of these
steps found the first order tried, oldest file first, to leave exactly
that hole.) A history whose database was dropped or replaced is marked
as ended and removed whole once it ended that long ago; one that nobody
marked is left alone, since it may be another server's.

**Restoring is recovery.** `Engine::recover_database` copies a base
into the data directory under a temporary name, and after it copies of
the archived log files, the last one cut after the commit the moment
names: after the last commit stamped no later than a time, or the one
whose record ends at a position. Then it opens that as a database.
Opening replays the log over the checkpoint with the code that replays
after a crash, checks each file against the next one's link in the same
way, and ends with a checkpoint. The file is then given a new uuid
(`Store::rebrand`: the same checkpoint written once more, under the
new identity, to one copy of the header and then the other) and renamed into place as
a loaded dump is. So a restore has no way of applying a log that
recovery does not have, and what is left by a restore that is killed is
swept by the next start like any database that was being built.

The new uuid is what keeps two futures of one past apart. After a
restore to a moment, the database's next log file has the number of one
the old history may also have, with other commits in it. Under one
identity the archive would hold two files of one name, or a chain that
changes history half way. Under two, each history is whole by itself,
and the old one can be restored from again.

What a restore refuses is what it could not make exact: a base it
cannot check, a base that holds a damaged page (one written before
bases were checked as they were taken: its own checksum is of the bytes
it was given), a file that is missing or damaged or does not end where
the next says it did, and a time after the last seal, where the archive
cannot know what the database went on to commit.

`engine/tests/archive.rs` holds this to the disk's faults as
`faults.rs` holds the engine: the data directory and the archive on one
simulated disk, the engine killed before each operation it makes on
either and the power cut three ways, the archive unreachable, full, and
failing at each of its operations once, and a restore killed before
each of its own. After each, the database holds what was acknowledged,
the archive after one more checkpoint is whole, and it restores the
table as it stood at commits made before the kill. `faults.rs` itself
runs a second time with an archive on the failing disk
(`faults_archived.rs`).

### Pages in the archive (`layer.rs`, `cached.rs`, `packed.rs`)

Only in a build with `cluster`, and only for an engine told to
(`Options::layers`, which a server of a cluster sets). The archive of
the log restores a database by copying a base and replaying what
follows, which costs in proportion to the database. For a database to
move between servers at the cost of what is then read from it, and to
be larger than the volume of the server that has it, the archive is
also given the pages themselves.

**A layer is what one checkpoint wrote.** Whatever is written to the
data file passes through `Cached`, which stands between the store and
the file and notes the number of each page written. When a checkpoint
has handed its log files to the archive, the pages noted since the
last layer are written there as one file: the pages, then their
numbers, ascending and under a checksum. A base and the layers after
it are every page as of each of those checkpoints, and a page is read
from the newest layer that holds it, or from the base (`Pages`).
Sixteen layers of a kind in a row are written again as one and
removed, so a history holds a few dozen however long it runs, and
whoever opens it reads that many indexes: six bytes for each page
changed since the base, and no page.

**A layer's pages are packed, each by itself**, by the packing a large
value gets (`pack.rs`): one page is then read without the others. A
page is about two thirds full and what fills it repeats, so packed it
takes 0.6 of its bytes, measured on the pages of the TPC-C run in
`PERFORMANCE.md` ("A sharded database on three servers"), at 630 MB a
second to pack and 1,100 to unpack on that machine. A page that
packing does not save a sixteenth of is kept as it is. So a layer is
its pages, each as long as it packed to; then their numbers and how
many bytes each takes; and a checksum of those and of the layer's
head. They follow the pages because a page's length is known once it
is packed, and a layer is written from its first byte to its last, as
an object store takes it. Whoever opens a layer reads its head and its
end, and adds lengths up to find a page. A packed page that does not
unpack is said to be damaged where it is read: what comes of it would
not be a page for the page's own checksum to speak of. The data file
on the server's disk is not packed: its pages are written where they
lie, each at the place its number gives.

**Layers that hold the database half over again are put together into
one.** A layer of sixteen checkpoints holds a page once for the
sixteen, but a page that every checkpoint writes is in every such
layer, and under TPC-C a shard came to be in the archive nearly twice.
A layer's name says how many pages it holds, so a checkpoint knows from
the names it lists anyway how many the history's layers hold between
them, a page counted once for each layer that has it; nothing is read
for it, and nothing is kept from one checkpoint to the next. Once that
is more than one and a half times the pages the data file has, and 16
MiB of pages, all are written again as one, each page as the newest
layer that has it keeps it, with nothing unpacked. The archive's pages
then take one and a half times the database at most. What that costs
is writing: each page a checkpoint gives the archive is copied there
twice more, at the worst, where every page is written equally often.

**The log files of such an archive are packed as well** (`packed.rs`),
in blocks of 64 KiB, each by itself, with what says where the blocks
are at the file's end, as in a layer. With the pages in layers the log
is the larger part of what the archive holds, and it is read only to
restore a database or to carry a history on; packed it takes three
quarters of its bytes. Whoever reads a log file from the archive is
given it as the file it was copied from (`packed::unpacked`), so what
replays one or copies it back reads as before. Only an engine told to
keep its pages in layers writes its log files so: its archive is one
that a build without `cluster` cannot use anyway. Any build with
`cluster` reads both, and tells them apart by their first eight bytes.

**A page noted as changed is one until a layer that holds it is in
the archive whole.** A page written while a layer is being copied is
noted again after its write, so that a copy that caught half of it is
followed by one that has all. A layer that cannot be written leaves
its pages noted, and the next holds them too. So does a page past the
end of the checkpoint the layer is of: commits go on while the archive
is given a checkpoint's files, and pages of theirs may be written to
the data file early. A base ends where its checkpoint ends, and a layer
is read no further, so such a page stays noted for the next layer
(`Cached::changed`): the next checkpoint finds it written already, and
would not write it again. One before that end, which was free at the
checkpoint and has been given out since, is in the base or the layer as
it was written, or is noted again if it was written later. What the archive is
known to hold is kept beside the data file, in `<name>.pages`, as the
number of the log file that follows the newest checkpoint whose pages
are all there. While every page of the file is here, that is written
and not synced: lost in a power cut, it costs the archive a base it
may already have had. Once a page may be missing it is how the page is
found again, and is synced before any page goes.

**A power cut loses the last write of that and does not tear it.** It is
written over itself in place, so it is 512 bytes with a checksum, a
sector, which is written whole or not at all: the data file's header
relies on the same. Where it does not check all the same, it is not
taken to say that pages are missing. The data file is read through: if
every page its checkpoint names is there, as it was written, the file is
whole (`Named::all_in`). Else the server does not start, and says which
files to move away and how the database is had from the archive.

**A data file that lacks pages is never on disk under its name without
what says so.** The two are renamed one after the other, as a database is
taken up, let go with its file kept, had back or restored in its place,
and a power cut may keep either rename and not the other. So the
directory is synced between the two: `<name>.pages` has its name before
the data file has its own, and loses it after. What is left beside a
data file it is not of names another history than the file's header,
and is not read (`Told::is_of`): that data file is one just restored,
and is found to be whole as above.

**The data file is then a cache.** A page that has not changed since
its layer may be absent from this server's disk: a hole in the file,
and a bit beside it that says so. `Cached` brings such a page from the
archive when the store asks for it, and writes it where it belongs.
When the engine's databases hold more pages than it may keep
(`Budget`, `DATABASE_PAGES_MB`), pages that are in the archive and
were not read lately are let go: their bits are cleared and synced,
and then their holes are made. The order is what makes a bit true: a
bit that says a page is here is on disk only after the page, and is
cleared on disk before the page goes. A bit lost in a power cut costs
one read from the archive. Bits that do not read as they were written
say nothing of any page, and none is then taken for here. The bits
are kept in blocks, and only a block whose bits changed is written: a
block that was passed over, in a file whose later block was written,
is zeros there, and says that none of its pages is here. A block of
bits is written over itself in place too, and has no second copy: one
that a cut tears does not check, and costs what the bits save, since
the whole file is then filled again. The first bits a file is given are
synced before the file says to go by them, and a file that is to
be filled again says so, synced, before its bits and then its pages go:
at no moment does the disk hold a file that lacks pages and is not
known to, or one that seems to be as of the archive's newest pages
while the log after them is still to be had from there.

**Pages are let go before a read or a write, or after it, and not
under it.** Whoever lets pages go holds the file's gate alone;
every read holds it shared from before it looks whether pages may be
missing until it has read, also while every page is here, since that
can end at any moment. A write holds it from before it looks until
its bytes are in the file, and where pages may be missing it also
holds the right to fill them (`filling`), which a reader needs to
bring a page from the archive: so the reader waits, finds the page
here and reads what was written, and cannot write the archive's page
over it. The page is marked as here after the write and not before,
so that it is never read from the file before it is in it, and is not
taken for here if the write fails. What a write does before the gate
(bringing a page it writes only part of, making room in the bits) it
checks again under it, and does again if pages were let go between.

**A database is taken up as a new history that carries the old one
on** (`Engine::take_up`). The data file is made with no page; the
header is brought, given a uuid of its own (`Store::rebrand`), and
written to the archive as the first layer of the new history, beside
a file that names the history it carries on and where. Its pages are
its own layers' and, under them, the old history's as of that point.
The old history's layers are opened once for all of that, and the
database it then is reads them as they were opened, with its first
layer as it was written: none is opened again.

**A take-up asks the store what it can at once** (`Pages::open_listed`,
`at_once`). In an object store each listing and each file opened is a
request, of tens of milliseconds, and a take-up made them one after
another: 40 for a database carried through two histories, about 0.8 s
at 20 ms a request. Now the file that names the history carried on
also holds, a line each, every history under that one and the log file
each is read as of, so whoever takes the database up next lists them
all at once, whatever the chain's length; every layer and the base of
all of them are then opened at once, a layer's head and its index
together where the layer may be longer than what a first read fetches
(`Vfs::open_with_tail`; its name says how long it can be); the
take-up's listings stop at the log files, whose names sort after the
others' (`Archive::list_pages`), and the log files after the pages are
looked for by name, two at a time. (`Pages::open` lists the first
history whole: a read where it lies asks those log files whether any
commit follows the pages.) And the
three files of the new history are written at once; and what the
archive holds of the new history's log is read after the first request
is answered, by the engine's checkpoints, since there is no log file
here to give it. A file that names nothing more, as an earlier build
wrote it, is followed a history at a time, as before; what one names
is only where to look, and the listings decide which histories are
read. So a take-up waits on six requests one after another in
the archive, whatever the database's size and history.

**At once only where the store is slow** (`Vfs::slow`). What is made
at once runs on threads, one for each request, and a thread costs more
than a request that is answered in the same machine: against the tests'
store, which answers in the process, reading 64 shards where they lie
took a third longer on threads. So the store keeps how long its
requests have taken lately (an average that weighs the newest an
eighth), and they are made at once only while that is a millisecond or
more; a disk, and a store that answers sooner, have them made one after
another, and the file that names the histories under the one carried
on is then not read, since it saves only time.

So the invariant of the archive stands, that a database on another
server is another history: whatever the server that had it may still
write to the old one is not read. A history that has commits in its
log after its newest pages is not taken up this way but restored
whole, as before; unless the server that takes it up kept a copy of
that log ("Copies of a log"), which is then applied to the pages as a
recovery applies a log, and what it changed is the new history's first
layer (`Engine::take_up_with`). A history is given a base of its own
when one is next due, and the ones it carried on are then marked as
ended.

**A base has the number of its checkpoint, also in a quiet database.**
A base is numbered by the log file being written, which may be later
than the one the data file's checkpoint names: each checkpoint that is
asked for closes the log file, though nothing was committed and no page
is written. So before a base is written of a database with no commit
since its checkpoint, the data file is given the base's number
(`Store::renumber_checkpoint`): the header alone is written, both its
copies, as a checkpoint writes them. The base, the layers after it, the
log and what a shard is split from (`Database::checkpoint_layered`)
then speak of one checkpoint by one number.

A server that is in no cluster leaves the older number in its data file,
and so in the base. Its archive may be taken up in a cluster: whoever
does gives the new data file the base's number (`Store::renumber`), and
reads the log from there, since the files between held nothing and may
have been removed with all else from before the base.

**A log with a file missing is not one that ends there.** Whoever takes
a database up from its pages reads the archive's log files after them
until one is not there. The names of those from there on are listed as
well, and where one comes after the file that is missing, the database
is not taken up: the commits in that file would be left out, and nobody
told. Nor is a shard split without them (`Engine::read_log_since`). The
listing is one request more in an object store, made at the same time as
the first two files are asked for, so a take-up waits no longer for it
(`Archive::logs_from`).

Until it has that base, the new history is its first layer and what
follows it. Its log begins at the file after that layer
(`Listing::next`): the file the pages were taken at, or a later one
where a copy of the log was applied, whose commits are in the layer and
in no file of the new history's log. So its checkpoints go on by
layers from the first, and none writes a base for want of a log file
the history never had. And the first layer is not put together with
those after it (`Archive::merge_layers`): over the old history's
pages it is the database as the new history began, which a restore to
any moment of it starts from and then applies its log to. Put together
with those after it, it would be the database as of the last of them.

**What carries a history on reads the files it found.** The old
history's pages are read as of one checkpoint, fixed when the new one
began, for as long as the new one has no base. The server that had the
old history may be alive and not know: it may add to it, which is not
read, but must not remove what is. So a database whose log is kept
elsewhere removes from the archive only after asking whether the
cluster still gives it the database (`Database::tidy_archive_if`). It
asks after it has written what stands in for the files it would
remove, a merged layer or a base, so whoever takes the history up
after a yes finds that file and reads it, and not the ones that go. A
server that finds a database given away while it was down hands its
files to the archive and removes nothing.

**A server that stops between a checkpoint and its layer** starts
with a data file whose last checkpoint the archive does not hold.
With every page here, that costs a base at the next checkpoint, and
until the archive has it no page is let go of (`Cached::keep_all`):
which pages the last checkpoint wrote is not known any more. With
pages missing, the pages that are here cannot be told from the
archive's older ones by the bits alone, so all are forgotten: the file
is opened as of the archive's newest pages, the log files from there
on are had from the archive where this server has let them go, each
given its name once it is whole, and recovery applies them
(`Database::cached`).

## Transactions (`db.rs`, `write.rs`)

A **version** is an immutable catalog: every table's definition, its
tree roots and its counters. The database publishes one version at a
time as current.

- A **reader** pins the current version and reads its trees. It takes no
  lock and blocks nobody, nor is it held up by other readers: beginning
  to read writes to no memory that another reader writes to. Which
  version a reader holds it says in a slot of its own, one of
  sixty-four, each on a cache line to itself (`Store::pin`): it writes
  the version it saw and looks again, and if that is still the
  published one, whoever looks for the oldest version held from then on
  finds the slot, while whoever looked before had read a published
  version no newer than this one. (If the version has moved on, the
  hold is made again on the new one.) The version itself, the catalog,
  a thread takes from what it read last when that is still the newest,
  through a handle of its own, so that not even the count of who holds
  the catalog is written by two threads. A reader past the
  sixty-fourth, or the fifth of one thread, takes the lock and is
  counted in a map, as every reader once was. Before this, every read
  took three locks that every other read took (the version, the hold,
  and the hold let go), and readers queued for them.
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
on. The fork is dropped and its owner (the server, which kept the
requests) runs them again in an ordinary writer, checking that each
answers as it did the first time. If all do, the transaction's owner was
told nothing that is no longer true, and committing the second run is
the same as having run alone at that moment; if one does not, the
transaction fails with `Conflict`, having changed nothing. So that the
second run can answer the same, what a statement draws rather than
derives is kept from the first run and given to the second: random ids,
and the numbers of `auto_increment` counters. Every transaction, a fork
or not, takes those numbers from one count kept beside the tables, which
moves on whether or not the transaction commits, so that no two are
given the same. The clock is the fork's own.

A statement on its own reads the newest commit, which may still be on
its way to the disk. Whatever it then answers, rows or none or an error
such as a key already taken, rests on that commit, so the answer waits
for it as it would for a commit of its own.

A writer that would wait longer than `lock_wait` gets `LockTimeout`. A
connection that holds the write lock in a transaction and goes quiet for
a minute is closed and the transaction rolled back, so a stuck client
cannot stop all writes. One that sits on a reading or an optimistic
transaction, or on one the server has already ended, is closed after ten
minutes: while a snapshot is held, no page freed since can be used
again.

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

The assignments of an update, or of an upsert's update, are evaluated
against the row one after the other, as written, with one exception: a
`when(..)` condition that several of them repeat is evaluated once for
the row. Every assignment sees the same row, the same proposed values
and the same clock, so the condition holds or fails alike each time;
one that draws a random id or reads a table is evaluated each time, as
written. A rate limit's upsert (`when(expired, now(), ..)` for the
start of its window, `when(expired, 1, ..)` for its count) tests its
window once.

Writes find their rows with a query, collect them, then change them one
by one through three functions (`apply_insert`, `apply_update`,
`apply_delete`) that keep the row tree, every index and the large values
in step and add to the log record. Constraints are checked before a row
is written: types and NOT NULL, checks, unique indexes, then foreign
keys; a delete then visits the tables that point at the deleted rows.

## Choosing a way in (`plan.rs`)

A query that names its way in (`key`, `range`, `index`, a walk, a
search, `whole`) is run as written and never second-guessed. A query
marked `.planned()` names no way in on the wire, and has its way in
chosen when it runs. The same holds for the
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
`join(Query::table("users").planned().filter(col("users.id").eq(col("s.user_id"))))`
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

## Counting and grouping a whole table (`fast.rs`)

*In a build with `cluster`.*

The executor reads a row as values: each column a query needs is made
a `Value`, each expression worked out into another, and a row's group
found by a key built of them. That is about 1.2 µs a row, which is
nothing for a page of rows and nearly all the time there is for a query
that adds up a table. `fast.rs` reads such a query's rows where they
lie in their pages, and gives `exec::aggregate` the groups with what
their aggregates came to, in the order the executor would have made
them. The executor then finishes the query as it finishes any: so
`having`, the order, the cut and the total have one implementation,
and so does a group of no rows.

**It takes only what it is sure to read as the executor does.** One
table with no join and no `each`, read whole or by runs of its primary
key in key order: the way in the query names, or the one chosen for it
(`plan.rs`), which is then noted as chosen. A filter, and filters of
aggregates, made of `and`, `or`, `not`, `is null`, a column of
booleans, and comparisons of a column of integers, dates, timestamps or
booleans with a value or a column of its kind, and of floats, with
`+ - *` and integers among them, which the executor works out in
floats too. Groups by columns of integers, text, booleans, dates,
timestamps and uuids. `count`; `sum` and `avg` of such floats and of a
column of integers; `min` and `max` of those and of a column of dates
or timestamps. Everything else is the executor's: a text compared, a
decimal summed, an aggregate over distinct values, a group by a float
(whose zero and minus zero are one group and two encodings), a part of
an entry of the order, which notes what it reads as it reads. So is a
query in a transaction that was told to choose nothing
(`Options::plan`), which is how the two are compared. And so is any
*row* that holds, at or before a column the query reads, what the scan
does not read: a value kept outside its row, a tag the column's type
does not write, or nothing, in a row written before the column was
added. The scan then answers `None` in the middle, having done nothing
that shows, and the executor runs the query from its beginning.

**The same answer.** A sum of floats depends on the order they are
added in, so the scan adds each group's values in the order the rows
are read, as the executor does; a sum begins at minus zero, the one
float any other can be added to and come out itself; a sum of integers
that overflows is the executor's own error; a comparison with nothing
on a side is unknown, and `and`, `or` and `not` of unknowns are what
they are there. `engine/tests/scan.rs` runs generated queries both ways
and compares every answer and error as text. Of a table that is one
run (below) the two are the same to the last bit. Of a table read in
runs they are the same but for the rounding of a sum of floats, which
is then the sum of the runs' sums.

**On every core.** A table whose tree is three levels deep or more is
cut into runs where its upper branches divide (`btree::cuts`): at most
64, each whole subtrees. The thread that answers the query and as many
more as the machine has other cores each take the next run nobody has,
read it into groups of their own (`fast::read_runs`), and the runs'
groups are put together in the runs' order (`Groups::add`): a group is
found by its key or added after those there are, so the groups stand
in the order of their first rows as the executor has them; counts are
added, the better of two least or greatest kept, sums added. The
threads that help are made for the query and end with it, at a lower
priority than the threads that answer requests (on Linux), and read
the pages of the version the query holds (`Pages::shared`): a
transaction that writes, whose pages are its own, reads its tables on
its own thread.

The runs are a matter of the tree's shape and of nothing else: not of
how many threads there are, which only decides who reads which. So a
query's answer is the same on a machine of one core and of sixty-four,
and from one time to the next. What it is not, for a table large
enough to be cut, is the rows' sum of floats added one by one to the
last bit, which is what the executor gives and what `DATABASE_PLAN=off`
still does.

A sum of integers has one more thing to keep. Added row by row it
fails when it passes the greatest integer on its way, though what
follows would bring it back; the runs' sums added together could pass
it where the rows did not, or not pass it where they did. Each sum
therefore also adds up the sizes of its values (`Sofar::SumI::far`): if
those come to no more than the greatest integer, no order of adding
could have passed it, and the runs' sums are the answer. If they come
to more, the scan answers nothing and the executor adds the rows.

**A leaf at a time, a column at a time.** The branches above a run say
which leaves hold it (`btree::leaves`), and which of them may hold
rows of another run as well: only in those is a row's key compared
with the run's ends. `btree::entries` gives where each row of a leaf
lies in its page. A leaf is some hundred lines of memory nothing has touched
lately, so the scan asks the processor for the leaf ahead while it
reads the one before, a part before each step of the walk below and
not all at once: a processor follows only so many such asks, and one
past them waits until one is done, with nothing else done meanwhile.
They are asked into the second level of its cache, and the first is
left to the batch. Leaves are
read past what a thread keeps at hand for its next lookup
(`Pages::page_once`; `near.rs`), which a reader of every leaf would
only fill and empty. The walk along a row, from its first column to
the last the query reads, is made once for the query as a list of
steps from the table's columns (`Op`): so many integers stepped over,
floats side by side kept, a text that is part of the key. Each step is
taken for every row of the leaf before the next step, so a column is
read in a loop that does nothing else, by what it is known to be, and
by what a row holds there only where that is something else. Numbers
of several bytes are read eight bytes at once, with no loop
(`number`), and up to four integers, dates or timestamps side by side
that the query steps over are stepped over together, from 32 bytes
looked at at once (`past_numbers`, on x86-64): a tag and a number's
last byte are the bytes without their high bit, so four columns end
at the eighth of those, and the first, third, fifth and seventh must
each be the column's tag, or those columns are walked one at a time. A
row's end is asked once, after the last step: every
column takes a byte at least, so a walk along more columns than a row
has ends past it.

**A thousand rows at a time.** What the steps keep goes into a batch:
a list of floats or integers for each column read, and a list that
says which rows have nothing there, written only where that is so.
Each expression of floats is a register filled from those before it by
one loop over the batch, and what a query writes twice is one register
(`price * (1 - discount)` in two of its sums). Each condition is a list
of false, unknown or true, in that order, so that `and` is the least of
its parts and `or` the greatest. A row's key is the bytes of its group
columns as one number of sixteen bytes, with their count, and a key
longer than that is kept by its bytes; the key of the row before is
looked at first, then the few groups there are, then a table of them.
The rows a filter does not keep are given the group that is none,
which every list of what is kept has a place for, so that no loop asks
of each row whether it is kept. The sums of floats that take every row
are added up together, row by row: a sum goes on only when its last
row of the same group has been added, and five sums in five loops wait
five times.

## Columns kept apart (`columns.rs`)

*In a build with `cluster`, on a server of a cluster
(`Options::columns`, `DATABASE_COLUMNS`).*

Half of what the scan above spends on a wide row is the walk past the
columns the query does not read, and much of the rest is waiting for
the memory of all of them. So of a table that is scanned, the columns
the scans read are kept a second time, each by itself. A **segment**
holds them for the rows of up to 256 leaves that lie side by side, and
the scan reads a segment where it would read those leaves.

**The rows stay the truth**, and nothing here can change an answer.
That rests on what the store promises already: a leaf is never changed
in place, and its page number names the same bytes, in every version
that reaches it, until the number is given out again, which happens
once no reader and no checkpoint can reach the leaf. So what was made of
a leaf is found by the leaf's number, and stands until the store says
that the number is free or given out (`Columns::forget`, from
`Store::release` and `Store::take_page`). No version, transaction or
log record knows of columns. A row that is changed is in a leaf of a
new number, which no segment holds: a scan reads that leaf's rows, and
the columns of the leaves beside it, in the order the leaves lie. So it
adds up the same values in the same order as without columns, and
comes to the same floats to the last bit.

**What is made, and when.** Nothing, for a table no scan reads, so a
database that is only written to and looked up in pays an atomic write
for each page number and no more. A scan notes the leaves it read as
rows (`Columns::note`) and the columns it asked for. What two scans
have found unchanged, and asked for, is due. Once a sixty-fourth of
what a scan read is, it asks for `Database::make_columns`, which runs
on a thread of the engine's that is there only while it has something
to make, one database at a time, at the lower priority of the scan's
own helpers. It holds a version of the database for 64 segments at a
time. Leaves are taken in runs: those a segment holds and those after
it up to the next, cut at 256. A run is made columns of (again) when
an eighth of it is due, so that for each leaf written about eight are
read again at the most; and a segment is let go of once fewer than half
of its leaves stand. A table of fewer than 64 leaves is left alone, and
so is a query that reads a few leaves by a range of keys.

**How a column is kept** is chosen for each segment by its values
(`Form`): floats of at most 256 values by a byte each that says which;
floats that are hundredths, as prices are, as whole numbers of four
bytes, and only where dividing gives back every float to the last bit;
others in eight bytes; whole numbers, dates and timestamps as what
they are more than the segment's least, in one byte, two or four;
texts and uuids of at most 256 values and 64 bytes by a byte each.
Which are missing is a bit for each row. A text of more values is kept
only as there or not, since the scan reads a text only to group by it,
and a column that some row was written before is not kept: its rows
are the executor's to read. Such a query reads the leaves' rows.

**On the server**, columns lie in a file of blocks of a page's size,
each under a checksum, read through the page cache under a number of
their own: so they share the cache's budget, and a scan of columns
takes a fraction of the cache a scan of rows does. The file has no
name: it is removed as soon as it is opened, so whatever becomes of the
server, no start has one to look at. Where `DATABASE_PAGES_MB` bounds
what the server keeps, columns count against it and take a quarter of
it at most: past that, those the archive holds and nobody read lately
are let go. What is held in memory beside the cache is each segment's
leaves and where their rows begin, the values its columns' bytes name,
and four bytes for each page of the data file.

**In the archive**, beside the database's layers, where it has them:

```text
columns-<16 digits>                   the segments made at one time
columns-map-<checkpoint>-<n>          which of them stand, as of a checkpoint
```

A file of segments holds each column packed by itself (`pack.rs`), or
as it is where packing saves less than a sixteenth, and at its end an
index: the leaves, their rows, and where each column lies under what
checksum. A **map** names the files whose segments stand as of a
checkpoint, and the leaves of them that do not. One is written with
each checkpoint's layer or base while the database has columns, and
when new ones are made. Files no map needs any more are removed then,
if the database may still tidy its history (`tidy_archive_if`); and a
file most of whose leaves are gone has what is left of it written into
a new one, so the archive holds about twice the columns that stand at
the most.

**Why a map is true of its checkpoint whenever it is written before the
next.** It says that a leaf's number names the rows the columns were
made of. A number that the checkpoint's pages use is not given out
again until a later checkpoint is whole; one that it does not use is
reached by no reader of it, whatever the map says. So a map may name
leaves written after the checkpoint too, and leave out leaves given
back since.

**Who reads them.** `Pages::open` finds the newest map of a history or
of the ones it carries on. A database taken up reads nothing of its
columns for that: the first scan of a table of some size reads the map
and the files' indexes (`Columns::ready`), and then the columns it asks
for, at once where the store is slow (`at_once`), and keeps them. So
does one whose server was started again, where the archive holds its
last checkpoint. A leaf is left out if its number was given out since
the database was opened, or if a layer of a later checkpoint than the
map's holds it: that one may be another leaf. (A layer that was put
together of checkpoints before and after the map's cannot say which,
and then more is left out than need be.) A query over a database that
sleeps (`asleep.rs`) reads columns the same way, and keeps none. When a
history is given a base of its own, and is about to need the ones it
carries on no more, what it reads of their columns is written into its
own files first.

**What cannot be kept or read costs speed and nothing else.** A disk
with no room, an archive that refuses, a file that is gone or gives
back other bytes than were written: the leaves' rows are read, from
where in the segment the scan had come to, the segment is let go of,
and it is made again when scans ask for it. None of it is an error of
the database's, holds up a write, or stops a checkpoint.

`engine/tests/columns.rs` changes a database in every way there is,
checkpoints it, cuts its power, hands it over, gives it bases, reads it
where it lies, and damages each file, and compares each answer with the
executor's, which reads rows.

**An archive without them, and a server that knows nothing of them.**
A history written before columns were kept has none, and is read, moved
and failed over as before: columns come with the first scans. A server
of a build from before passes the files over, as it does any name it
does not know, reads the rows, and writes no map; a server that keeps
columns, given the database after that, leaves out every leaf written
meanwhile by the rule above. Files that no server tidies go with their
history. Nothing is converted either way.

**What is not there.** A shard that is split, or merged with another,
has its columns made anew: a half removes the other's rows and a
merged shard is given them, and with a hash of the key that changes
nearly every leaf. Nor are there columns of decimals, or a
sum of them: the scan reads neither. A dump holds none.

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
- **Merging gives way to requests when it is only tidying up.** Merges
  are urgent while writers make segments due or searches meet them, and
  then each follows the last at once. Otherwise what is due is a backlog
  that nothing adds to, as a bulk load leaves. Then, after a merge during
  which the server's other threads spent more than a tenth of its time
  waiting for a CPU (as the kernel counts it in
  `/proc/self/task/*/schedstat`), the thread pauses before the next for
  nineteen times what the merge cost: its CPU time, and its disk traffic
  counted at 128 MiB a second. For as long as requests keep coming,
  tidying up takes at most a twentieth of the CPU and of the disk. The
  pause ends early when a commit leaves segments due, when a search meets
  them, or when the other threads have used less than a tenth of a CPU
  for a tenth of a second. It falls between merges and never inside one,
  because a merge holds the version it reads and with it every page
  freed meanwhile: durable inserts beside merges paused from within grew
  the file by 15,000 to 20,000 pages a second. Where cores are idle
  nobody waits for one, and merges follow one another as they always
  did. Elsewhere than on Linux the counts are not there, and merging
  never gives way.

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

## Summary indexes (`summary.rs`)

A grouped aggregate over an index range costs what the range holds: the
mail application's account list, one user's 14,914 mails counted per
address, read 14,914 entries and 14,914 rows. By the server's own
measure it took about 103 ms on a developer's machine, and about a
second on one shared vCPU (`PERFORMANCE.md`, "One user's account
list"). Where that time went, measured by taking the query apart in
the process that holds the database (one user, 2-60 KB bodies, 32 MB
cache):

| what the query does | ms |
|---|---:|
| reads the entries and the rows, counts them | 15 |
| and tests three flags | 20 |
| and makes the address lists out of four JSON columns | 69 |
| and groups by address | 78 |
| and counts and finds the newest date, sorted | 93 |
| and keeps the owner's domains (`ilike`) | 105 |

A page cache of 2 MB in place of 32 added 16 ms: the time is the work
done per row, half of it parsing JSON. Reading fewer rows (an index
that carries the columns) would take away the first and third lines and
leave the grouping, about a third. A faster path per row (the
specialized scan of the analytics design) leaves out JSON and lists by
design. Either way the cost still grows with the user's mail, on every
account list and every IMAP `LIST`.

So the database keeps the answer. A **summary index** is declared as
an index is, with keys, an optional filter, and totals:

```rust
IndexDef::new("mails_accounts")
    .on(["user_id"])
    .on_each(recipient_addresses())
    .filter(col("expunged").eq(false).and(col("draft").eq(false)).and(col("is_spam").eq(false)))
    .summary(["user_id", "address"], [
        ("count", count()),
        ("unread", count().filter(col("read").eq(false))),
        ("latest", max(col("date"))),
    ])
```

It holds one entry per group: what
`Query::table(t).whole().filter(f).each(..).group_by(keys)` would count, kept
by every write in the same transaction as the rows. A query reads it
by naming it, as it names any index, and gets one row per group in key
order, with the keys and the totals as its columns; filter, sort,
limit, joins and even grouping again apply to those rows as to any.
A read costs the groups in its range, not the rows under them.

- **Totals** are `count()`, `count(x)`, `sum(x)`, `min(x)` and `max(x)`,
  each with an optional `.filter(..)`. A count or a sum is added to and
  taken from. A sum takes integers and decimals only: a sum of floats
  depends on the order it is added in, and taking a value back out does
  not restore it. A decimal sum answers at the largest scale of the
  decimals it holds, as a query would, so it keeps how many it holds of
  each scale, each count in an entry of its own beside the group's
  (`02 <total> <group> <scale>`): when the last decimal of the largest
  scale goes, the next largest is the last of those entries.
- **A minimum or a maximum cannot be taken back** from its value alone,
  and is not kept in the group's entry. For each, the index keeps a
  **member** per row and group, ordered by the value (descending for a
  maximum), in a part of its tree that a read of the groups never passes
  through; a read of a group seeks its first member, and that is the
  best. A member holds the value itself when it is 64 bytes or less, and
  a longer one is read from the member's row. When a row leaves, its
  member goes, and the next best is simply first.
- **Sizes, decided once, by the keys.** A group's entry holds its keys
  twice (in its key, and beside it as values), its count of rows, and
  each total: a count's varint; a sum's count, its 16 bytes, its scale
  and its count of decimals; a minimum's or maximum's count and kind.
  Only the counts grow as rows come, so the most an entry can take is
  known when the group is made: each count at the longest a varint is,
  10 bytes. That is what decides whether a group fits, once, at the
  write that would make it; a group that would not is refused then with
  `KeyTooLong`, and once made no write to it is refused for its size.
  Per total that is at most 10 bytes for a count, 37 for a sum and 11
  for a minimum or maximum, so the 32 totals an index can keep take at
  most 1,184, and a group with no keys always fits (a compile-time
  assertion in `summary.rs` holds it). For one text key of n bytes, 128
  or more, the group fits while n <= (2,020 - T) / 2, T being those
  bytes summed over the totals: about 1,000 bytes, less 5 for each
  count, minimum or maximum and 19 for each sum. That a sum's counts of
  scales are entries of their own is what keeps this small: kept in the
  group's entry, the room for all 31 scales a decimal can have would
  have been 341 bytes a sum, and six sums would have left no room for a
  group at all. A member's key is its group's keys, its value and the
  row's key, held to the 1,900 bytes of any key; a row leaving takes its
  member away and never makes an entry longer.
- **An update that changes no column the keys and filter read** leaves
  the row in its groups: only its totals are worked out again, and each
  group's entry is read and written once.
- **A group with no rows left is removed.** Every group counts its rows,
  whatever totals it has.
- **Nothing chooses a summary index**, and it is never the way an update
  or a delete finds its rows: its rows are groups.
- **Durability comes with the log as it is.** The log holds logical
  changes, and recovery replays them through the same writes that keep
  every index, so a replayed commit moves the summary exactly as it did
  the first time. Creating one is logged as an index is, and replayed
  by building it from the rows. `check` counts every row in again by
  the same steps the writes take and compares: it holds the groups'
  entries it expects, and looks each member up in the tree as it is made
  and counts it, without holding it.
- **A group's row is made from its entry**, through a table of the
  index's own (the keys under their names, then the totals), so the
  rest of the pipeline reads it as it reads any row. A summary with no
  keys has one group while the table has rows and none when it has
  none, where a grouped query with no keys always gives one row.
- **The kind is new in the files and on the wire.** A catalog that has
  a summary index is one a server from before cannot read, as with
  `keep_start`; a database that has none is stored as it was. A client
  of a protocol version before 10 is described its tables without them.
- **For the proposed cluster (`SCALING.md`) and the analytics design**,
  nothing of this is built yet, and the plan is that a shard would keep
  its own summary, as it keeps its other indexes, and the totals of a
  group split across shards would merge by the analytics design's rules
  (counts and sums add, minima and maxima compare).

What it costs is a write: each row written changes its groups' entries,
and one member per minimum or maximum, as an index entry would. A
server that has no summary index pays nothing measurable for the kind
(`PERFORMANCE.md`, "One user's account list").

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
  its own transaction, into a table with a full-text index or of JSON
  documents, first has its texts cut into words, and its documents put
  in stored order, written as they are stored and packed, on the
  connection's own thread, beside whoever has the turn
  (`session/load.rs`). An upsert is one of these: its rows that are
  written as they were sent use the words cut ahead. Several
  connections that load at once then do that work on as many cores,
  and take turns only to store rows, the words already cut and the
  documents already made. What was made ahead is used for a row only
  where the row's value is what it was made of.
- An **optimistic transaction** is a fork (see "Transactions"): its
  statements run without the turn, and the connection keeps each
  request with a digest of its answer and what it drew. Its commit is a
  job like a brief write: attach the fork if nothing was committed
  beside it, or else run the requests again and compare the digests. A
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

**An open connection is a task, and a task is as large as the most a
request may hold across a wait.** That is how the runtime lays a task
out: room for every value alive across each point where it may wait,
whether or not the request in hand goes that way. So what a request
holds while it waits is kept small, and what only a rare request holds
is put behind a pointer when it comes up (a bulk load, an explanation,
an administrator's request, a fork settled early):

- A request and a transaction are behind pointers, and are handed on
  as those. A request is some seven hundred bytes whatever it asks,
  and carried by value it lay once in each call it passed through.
- Engine work that blocks is called, not awaited (`session::in_place`),
  so the task keeps room for neither the work nor its outcome.
- A write's job is handed to the gate before the wait for its outcome
  begins, and the wait keeps neither the statement nor its answer.

The task is 2.7 kB where it was 5.0, and an open connection costs the
server 11.6 kB where it cost 13.9, most of it the 8 KiB it reads its
socket into (`PERFORMANCE.md`, "Footprint"). A test holds the task to
its size (`a_connection_s_task_stays_small`).

A connection says which database it wants and proves it with that
database's password (stored as a salted hash; the admin password comes
from the environment and may do anything).

**TLS is below the protocol** (`server/src/tls.rs`, `clients/rust/src/tls.rs`).
Given a certificate and its key, the server serves TLS 1.3 on its TCP
port; the frames inside are the same frames, and the session is written
over any pair of byte streams, so nothing above the listener knows.
The choices, and why:

- **One port.** A connection's first three bytes say what it is: a TLS
  handshake begins `16 03` and a third byte that is not zero, and a
  greeting in the clear begins with its length, under 16,384, whose
  third byte is zero. So a server that still takes both needs no second
  port, and one that requires TLS can read a greeting that came in the
  clear and answer it with the reason, where a failed handshake would
  show an old client only a closed connection. It reads the greeting
  and does not look inside: no password is compared. The server never
  asks twice whether more bytes have come: it waits for the first, and
  only if that is `16` reads the other two, to be read again by whoever
  then serves the connection. A connection that sends less than it
  takes to tell costs a waiting task until its ten seconds are over,
  and no processor time.
- **Required unless told otherwise.** With a certificate, TCP in the
  clear is refused. `DATABASE_TLS=optional` serves both, for the days
  in which clients are moved over. A server with no certificate is as
  it always was.
- **The files are read again when they change.** Their time and length
  are looked at when a connection arrives, at most once a second, and
  a change has them read again. A pair that cannot be used (unreadable,
  or a certificate with the other's key, which is what half a renewal
  looks like) leaves the server on the one it has, with a line in its
  log. Connections already open keep the session they made.
- **A client verifies, always.** By the system's authorities, by a
  file of them, or by the certificate being the one in a file it
  holds. That last way takes no authority's word and compares no name:
  it is how the server's own commands know the server beside them, from
  the file it was started with, whatever name that certificate is for.
- **TLS 1.3 alone, rustls, `ring`.** rustls is the one dependency this
  took; it is built without TLS 1.2, which no client here needs, and
  with `ring` for its ciphers, the smaller of the two libraries it can
  use. What that costs is in `PERFORMANCE.md`, "What TLS costs". The
  plain listener and the Unix socket take none of the cost: their
  connections never enter this code.
- **A cargo feature, off unless asked for.** rustls and its ciphers
  are 2 MB of a binary that was 3.4, so they are compiled in only by
  `--features tls`, in the server and in the Rust client alike, and an
  ordinary build is the size it was. The settings are read by every
  build, so that asking for TLS of one that lacks it is an error and
  never a connection in the clear: such a server does not start when
  given a certificate, and such a client connects to nothing.

The session's two halves of a TLS stream share it through a lock, which
nothing contends for: a connection reads a request and then writes its
answer. A response is flushed after it is written, since TLS may hold
the end of a frame in its own buffer; on a socket the flush is nothing.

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
answer is the same for a table that does not exist. `Describe` shows a
role only the tables it holds some right on, leaving out foreign keys
to tables it holds none on. A refusal names the table its statement
named, or the parent of a foreign key checked by a write; a table that
points at the statement's own is named in a refusal only to a role that
holds some right on it.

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

**The name of a connection's database is not looked up for each
statement.** A connection outlives neither a dropped database nor one
restored over; it used to find out by asking the engine, under the lock
that guards its list of databases, whether the name was still this
database's, for every statement of every connection. A database that is
dropped or replaced now says so itself (`Database::is_retired`), and a
statement asks it.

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

## In the application's own process (`embedded.rs`)

For a small request, the server is not what is slow: the way to it is.
A lookup by key is two microseconds of the engine's work, and forty-odd
from the client's call to its return when a socket lies between, with a
thread to wake on each side of it (`PERFORMANCE.md`, "The SQLite
family"). No socket is fast enough to change that, a Unix one included.
A library the application calls has none of it, and that, not a faster
engine, is what an embedded database has over a server.

So the server can be held as well as connected to. `Embedded` opens a
data directory as `Server` does (`State::open`: the same recovery, the
same log, the same rule that a commit is on disk before it is
answered) and listens on nothing. It gives out `Client`s, the type an
application already has, so that everything written against a server's
client runs against the directory unchanged. What differs is below the
client, and it is three things.

- **A request is a call.** The client is given the database as a `Local`
  (two traits the client's crate defines and the server's implements,
  since the server's crate depends on the client's and not the other way
  round). Where it would write a frame, it hands the request to a
  connection that is a **session**: the very type a connection has in
  the server (`session.rs`), entered below the socket
  (`Session::local_call`). Nothing is encoded or decoded, and nothing is
  copied either: a request is some seven hundred bytes whatever it asks,
  so it is put behind a pointer where the client builds it and is handed
  on as that, through the client, the connection and the session. What
  answers is a task's worth of state the connection allocates for each
  call, since the client cannot name its type; it is under a kilobyte,
  which the system's allocator gives out and takes back from a list the
  calling thread keeps for itself (`a_connection_s_task_stays_small`).
  So a transaction is here what it is there, by the same code: a fork
  that is committed as it stands or run again, an exclusive transaction
  that holds the turn, a batch that is one job, the commit that syncs
  for the others. The suites that hold the server to its requirements
  run against this as they stand (`DATABASE_TEST_EMBEDDED`, in
  `server/tests/common`).
- **A query on its own is answered where it is asked** (`Local::at_once`,
  `Database::query_once`): on the calling thread, with no session, no
  task and nothing to wait for, before the call returns. It is tried
  for a quarter of a millisecond, as the server tries a read on the
  thread that received it, and one that proves longer is begun again
  through a session, which first moves the thread's other tasks
  elsewhere where the runtime has threads to move them to.
- **Sessions are kept by thread, not in one pool.** A statement that
  writes, and every transaction, takes a session and gives it back, and
  one list of idle sessions would be a lock that every such request of
  every thread takes. There are sixteen lists, and a thread goes to its
  own.

A prepared statement is the client's own value, shared and never
decoded: a session in this process keeps none, and is given the
statement with each request.

What an embedded database does not have is what only a server needs.
There is no password: whoever holds the directory is its administrator.
There is no patience with an idle connection: a transaction left open
is the application's own, to end. A dump is a stream over a connection
and is not offered; `database dump` against a server on the directory
takes one. The data directory is one process's at a time, by the lock a
server takes on it. And the allocator stays the application's: the
server's (`memory.rs`, which keeps pages in a pool of their own) is the
binary's choice, not the crate's, and an application that embeds makes
it its own with `#[global_allocator]` and `hoie_database::memory::Allocator`,
or keeps the one it has.

**Runtimes of one thread.** A server's runtime always has several, and
the session moves a thread's other tasks away before it blocks
(`block_in_place`). An application may call from a runtime whose one
thread is the caller's own, which has nowhere to move them and refuses
to be asked. There the session simply blocks (`session::in_place`): the
tasks wait, as they would for any other work of that thread.

### Node and Python (`bindings/`)

The TypeScript and Python clients are the wire protocol written again
in each language, and it is the protocol they are held to, not the
Rust. So an application in Node or Python holds the directory through
its own client, and the native module under it speaks frames:
`Embedded::local` gives the database as the Rust client is given it,
and each of the client's connections, where it would be a socket, is a
connection of that `Local` (`bindings/frames`). A frame the client
writes is decoded into its request and put to the connection; the
responses are encoded back into the frames a server writes; the
client reads them as it reads a socket. Its builders, codec, pool and
transactions are the ones it has against a server, and only the
transport differs (`Transport` in each client's `conn`).

The one thing a socket carries that a local connection did not take is
the greeting, and it matters: a client in another language may speak
an older version of the protocol than the server (one built before a
version it does not know), and a session answers in the version it was
greeted with (`as_spoken_by`, and the columns of
an `Explain`). So a local connection takes a `Hello` as a server's
does, and answers in its version from then on; it asks no password,
since whoever holds the directory is its administrator, and refuses a
greeting that names another database than its own, or a role. A
database that cannot be had is refused the same way a server refuses
it: each connection of it answers with an error frame, which the
client reads as its own error, code and all.

Each module runs the calls on a Tokio runtime of its own: Node's
promises resolve on its event loop, and Python's calls block their
thread with the interpreter's lock let go of. The modules are a
workspace of their own, so the server's lock file and image hold
nothing of Node-API or PyO3.

### Serial transactions (`Session::begin_serial`)

Transactions that all change one row are in each other's way in any
database, and each needs what the one before it wrote. An exclusive
transaction shows its owner what it reads, so everything it can read
must be on disk first: it begins by waiting for the sync of the commit
before it, holding the turn, and a queue of such transactions moves at
one sync apiece. That is also what SQLite does, and what Postgres does
with its row locks; where the owner is across a network it is the best
there is.

In one process the owner can be made part of the transaction instead.
`Client::serial` runs a closure that, by its contract, does nothing but
talk to the database through the transaction it is given. Such a
transaction begins on the newest commit as it stands, on disk or not,
and its owner, the caller, is told nothing until all of that is on
disk: its value when it commits, its error when it does not, the
rollback when it rolls back. The session keeps the version the
transaction began on (`rests_on`), and a commit that wrote nothing, a
commit that failed and a rollback each wait for that version, as a
commit that wrote waits for its own, which is later in the log. A crash
then takes back nothing anyone outside the closure was told. And if
the wait itself fails, because the disk did, the caller is told that
and nothing else: not the value the closure returned, and not its
error either (`Client::serial` gives the rollback's failure in the
error's place), since both were made of a commit that may never have
been. `embedded.rs` holds this to a disk whose syncs of the log a test
can hold open and fail: each of the three ways such a transaction ends
is answered only once the commit it read is on disk, and none is
answered with its own outcome when the disk refuses that commit. The
transactions follow each other as fast as they run, and share the
syncs, as statements on their own and batches always have (a statement
on its own reads the newest commit too, and its answer waits). It is
asked for by name and never chosen for anyone: `transaction` and
`exclusive` are what they were.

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
has been read and verified, and the client has said it is the end
(`RestoreEnd`), are the databases renamed into place. A stream that is
cut short or damaged, or a connection that ends before that word, even
after the last byte of the dump, leaves the server as it was.

## A cluster (`server/src/cluster.rs`, `server/src/route.rs`)

Several servers, and databases that are on one of them at a time or on
none. The server was built as one process on one directory, and a
server on its own stays exactly that: everything here is behind a cargo
feature, `cluster`, in the engine, the client and the server, and a
build without it has none of the code, not a branch of it
(`engine/Cargo.toml`). What follows is what the feature adds.

**A database is whole, and on one server.** One table's rows divided
among servers by key was not built. A query over two keys would read
two servers, and a transaction would either span them, which takes a
commit protocol between them and a failure of its own, or be limited
to rows that happen to live together. Everything this server promises
rests on one writer and one log per database, and a database that is
on one server keeps all of it. So a cluster is many databases, each
small enough for one server, and the question it answers is not how to
split a database but **which server has it now**.

**The archive is where a database lives; a server is where it is
used.** The archive already held what restores a database: a copy of
its data file and the log since (`archive.rs`), and already let several
servers keep theirs in one directory. A cluster's servers share it.
Letting a database go is then a checkpoint that hands the archive the
last of its log, and removing the files (`Engine::detach_database`);
taking one up is `recover_database` to the archive's end. No new
storage format, no new copy path, and the proofs of the archive
(`engine/tests/archive.rs`) are the proofs of this. What it costs is
that waking a database reads all of it, and that it carries on as a new
history with a base of its own, written at its first checkpoint: time
and bytes in proportion to its size, where a design with pages fetched
on demand would pay for what is touched. It was chosen for being
already proved; `PERFORMANCE.md` has what it costs.

**Letting go holds the database first** (`Database::hold`): a flag
every writer looks at once it has the write lock, set by a holder that
has it. A writer that got the lock first has written its record before
the hold returns; one that gets it after finds the flag and writes
nothing. Then everything committed is made durable, then the
checkpoint hands it over, then the files go. Without the hold a commit
could land between the checkpoint and the removal, acknowledged and
gone. The same hold is what `database move` rests on, between two
servers that share nothing.

**What opens a database is in its record as it was changed last.** The
record holds the database's password and its roles', so that a
connection is refused before anything is woken for it. Whoever lets a
database go reads the roles once everything committed is durable, and
writes them with the record that says it went; a change of the roles
then finds the database gone, and has nothing left to note. One that is
noted while the database stays reads the record before the roles: a
change made in between has written the record after that one, and the
stale write is refused. It does not wait for the database's turn
(`Cluster::turn`), as a merge of shards has the turn while it waits for
the order to be rid of that same change. The database's own password is
not in its files, so it is changed in the turn, and a restore or a
recovery puts a database and its password in place in one. That of a
sharded database goes to its record first and then to its shards: a
split or a merge gives what it makes the password of the record it
replaces, and fails if that is no longer the newest.

The roles of a sharded database are in its record as its first shard has
them, and the server that has that shard writes them there
(`note_shard`): when the shard records the outcome of a change, before
that is answered, and when the shard is taken up. The changes of one
role by several servers then end in the record as they end in the order,
whichever of the servers hears last that its own is made; and one whose
server is lost is in the record once whoever finishes it from the order
has told the first shard its outcome.

**A server keeps the file of what it lets go** (`detach_database`
with `keep`, `resume_database`). Reading a database back from the
archive costs in proportion to its size, and the commonest waking is
of a database that slept a while on a cluster whose servers did not
change. So the data file is not removed but renamed to a name that is
no database's, with its emptied log file. It is then, to the byte,
what the archive holds as that history. If the next server asked for
the database is the one that kept it, and the cluster's record still
names that history, nothing was committed anywhere since: the file is
renamed back and opened as after a stop in good order, and the
database carries on as the same history, with no base copied either
way. If the record names another history, some server had it
meanwhile, and the file is removed unread. The record is what decides,
never the file's presence or age. What is kept is bounded
(`DATABASE_WARM_MB`), the oldest going first; and the record says
which server kept the file (`last`), so that the router asks it first.
A file is kept only if nobody reads it, since it is written again once
the database is back, and pages that were free for a new database may
be ones an old reader is still to come to. That is looked at once the
database can no longer be looked up here (`detach_database_with`): a
reader is counted before it looks the database up, and so is either
seen or finds it gone. A file that is not kept is removed by its name,
and whoever has it open reads it to the end.

**Idle is no request, not no connection.** An application's pool keeps
connections for as long as it runs, so a database judged by its
connections never sleeps. Each connection counts its requests into
one counter of its database; when a database comes to a server, one
task is started for it, which sleeps `DATABASE_IDLE_SECONDS`, looks at
the counter, and lets the database go if it has not moved. A database
that is used costs one atomic add a request and one look every five
minutes; a server with no database has no task at all. An
administrator's dump or check is on a connection to no database, and is
counted for each database it is of (`Cluster::reading`), which is not
idle until it ends. When a
database goes, its connections are closed by the server rather than
left to be told at their next request: a closed connection is found
by the check every client makes of one that has sat idle, before it
sends anything, so the application sees a slow request where it would
have seen a failed one; and a connection that held a named lock gives
it up there and then, where left open it would hold on one server a
lock that the database's next server knows nothing of.

**The catalog is files, and its one operation is a hard link.** Who
has a database must be decided once, by servers and routers that can
all die at any moment. The usual answer is a consensus store, which is
a second system to run, or the cluster manager's API, which is a
client library in a workspace that counts its dependencies
(`Cargo.toml`). The cluster already depends on a shared file system
for the archive, so the catalog is on it too. A database's state is a
file `<name>/<epoch>`; the next state is written beside it under
another name and linked to `<epoch + 1>`, and `link` fails if that
exists. That is a compare-and-swap with a full record as its value,
and it is the whole protocol (`Catalog::swap`). Whoever loses reads
what the winner wrote and does as it says.

A drop is decided so too (`drop_held`). The server that has the database
swaps the record for one that says it was dropped, and only then
removes the files and ends the history: a server that finds the record
gives the database to another touches neither the record nor what the
archive holds of it, since the other may have taken it by force and be
reading there. It hands its own copy over instead, as whatever finds
itself taken over does. If the archive then does not take the last of
the log, the record is put back and the database stays.

The link decides only while the record it follows is still there, and
records cannot be kept for ever: a database that sleeps and wakes all
day makes hundreds. So the last 64 are kept (`KEPT`), where one would
do for reading: a record goes once one 64 after it is there, and the
newest never goes. A server that read a record, took its time over a
large restore and then links the next, finds the name taken if anyone
decided meanwhile, up to 64 decisions later. Further behind than that
the name it links was freed, and the link succeeds; it then finds the
newest record 64 or more after its own, which is so only of a name
that was freed, removes what it linked and reports that it lost. That
holds whatever it read before, also that the database had no record at
all, where a look for the record before its own would have nothing to
look for. A reader is never misled meanwhile, since the name is far
below the newest. Removing after one newer record, as this first did,
let such a link stand: two servers could each believe the database
theirs.

Nothing is leased and nothing times out, on purpose. A lease lets
another server take over when its holder is silent, and is exactly as
safe as the clocks and the silence are what they seem. Here a record
names its server until that server, or an administrator, says
otherwise. The price is that a dead server's databases wait for it.
That price is paid anyway: their last commits are on its disk.

**A record says whether its server has taken the database up**
(`loaded`). A router gives a database to a server by writing a record,
before that server has heard of it; the server restores it when the
greeting arrives. Until `loaded` is set the database is still all in
the archive, so a router whose chosen server does not answer may give
it to another, and nothing is lost. Once it is set, only that server
knows the database's last commits, and nobody else may have it.

**The router reads a connection's first bytes and nothing else.** It
has to know the database before it can choose a server, and under TLS
the greeting that names it is encrypted. Ending TLS at the router
would put the servers' key in it, show it every password, and encrypt
everything twice. But TLS itself sends one name in the clear before
anything else: the one the client asks the server to prove. So the
database goes there, `db-<name>.<the cluster's domain>`, which the
three clients already let an application set (`tls_name`), and which a
wildcard certificate covers for every database. The router parses that
one field (`named_in`), and from then on is `copy_bidirectional`. It
adds a hop to every request, which `PERFORMANCE.md` measures; a
redirect that sent the client on to the server directly would save it,
and would put knowledge of the cluster into three clients.

**Who may wake a database** is decided at the server, not the router:
the router cannot read a password under TLS and should not be trusted
with one in the clear. The server checks the greeting's password
against the record (`admit`) before it does anything a peer could make
it pay for: before the name has an entry in any table, before a turn
is waited for, before a record is written and before the archive is
read. So what the record holds is all that proves a connection to a
server that does not have the database: the hash of the database's
password, and each role's, written to the record when a role is
changed and again as the database is let go (`note`). A server that
has it not, and is not to, then answers a role as it does the owner:
`Unavailable`, to connect again through the router. A name that could
be no database's is not looked up at all. What a connection without a
password can cost is the router's one record, which gives the database
to a server that then does nothing.

**A server that comes back checks what it has against the catalog**
(`cluster::begin`). A database the record gives to it is its own. One
the cluster has no record of is entered, which is how a single server
becomes the first of a cluster. One the record gives to another server
was taken by force while this one was away: its copy holds commits the
other line does not, so it is neither served nor thrown away. It is
handed to the archive as its own history and its files removed. Both
lines then exist, and which to keep is a person's decision. So is one
the record gives to this server to be taken up from another history,
from which nothing was answered yet: the file of a shard it was
splitting when it stopped, whose name the record gives to a half. The
file holds the other half's keys as well, and served as the half it
would take writes of them from a server that sends by the map before
the split. Each record is read again until what is done with the
file is what the record says then, since another server may finish a
split or take a shard over meanwhile: a record that comes to give the
database to another server while the file is noted is a copy to hand
to the archive, not an error that stops the start.

**Scaling is stopping and starting servers.** A server that stops
lets go of everything, so no database is tied to a server that is
going; a server that starts has nothing, and is the one with the
fewest. A router places a database that no server has by count.

**And servers give away what they are asked too much of**
(`cluster::balancing`). Every few seconds (`DATABASE_BALANCE_SECONDS`)
a server counts how many requests each of its databases was asked
since it last looked, and says in its file how many it answers a
second, where that has changed by an eighth; under ten a second it
says none, and a server asked under two hundred reads nothing of the
others (`ClusterConfig::worth_balancing`, which no setting of the
server's changes: the tests of placement set it low and pace their
load, so that what they check is what placement does with that load,
whatever the machine's speed). The server that answers the most, where that is a tenth more
than the servers do on average, gives the one that answers the fewest
its busiest databases (`to_give`): each that leaves what it has given
nearer to what takes it down to the average, and the other no further
up than that. Where none does, it gives the one that leaves the busier
of the two the least busy: a few busy databases among many servers are
each asked far more than the average, and would else stay together
beside servers asked nothing. Either way it gives only what leaves the
other asked a sixth less at least than it was itself. What a server
says of itself may be an eighth behind, and loads vary: without that,
two servers near each other changed places again and again. In a
simulation of clusters of 3 to 12 servers (loads that vary by a tenth
from look to look, half an hour, a look every five seconds, 90 runs of
databases asked the same), a database went back to a server that had
had it 1.8 times a run, where it was 8.9 by the rule before this; with
loads that vary by a twentieth, once in a hundred runs, where it was
2.6 times in each. Loads that vary by a fifth still move databases.
Only the busiest gives, so two do not give to one server
at once and take it past the average between them: the busiest of
those with something to give, as a server whose every database stays
where it is (given to it a moment ago, or one of two to be merged)
says so in its file (`keeps all`, `Catalog::keeping`), and would else
keep every other from giving while the least asked is given nothing; and it gives
nothing more until the server it gave to has said what it answers
since (`waits`), so what it gives is never given back at the next
look. For a minute after, it counts the other as asked what it was
asked before and what it gave it together, at the least
(`with_given`): what a server says it answers is over the moments
before it says it, and one that has just taken a database up, from a
store above all, has answered little of it yet, and would be given
more than its share. But never as busier than the giver is now: it
gave no further than the average, and what a shard was asked when it
was given can be more than it is asked since, once it was split there
and its halves are counted apart; a server counted busier than its
giver would keep the giver from giving to any other. Nor does the server it gave to give it away for a minute
(`Cluster::came`, `staying`): what the two say they answer lags, and
the one given a database may read as the busier for a moment. Giving is letting go (`let_go_to`): the database's pages go to
the archive first, while it answers; then it is held, what was written
meanwhile goes too, and the record gives it to the other server in the
same write that frees it. A client that greets this server for it in
between is sent there, so it is not taken up here again; and the
server it is given to is asked for it at once. A writer in the middle
of a transaction is waited for 200 ms and no longer: the database
stays, and is looked at again.

**A database whose log other servers keep is given by its log**
(`cluster::hand_over`), not through the archive. If the server it is
given to keeps none of its log, it is made a follower first, in place
of one, while the database answers (`Following::replace`, which waits
until it has the log). Then the database is held, its last commits
synced, and the server it goes to waited for until it says it has the
log as far as this server's disk does (`Following::until_kept_by`, two
seconds at most); one swap of the record gives it the database in the
next term, with this server among the followers in its place. From
there this server is deposed for it: nobody is answered from its copy,
and its commits wait for no follower (`hand_over`, as for one taken
over). The server it went to is asked for it at once, and takes it up
as a server that takes a database over does, from the archive's pages
and the copy of the log it kept (`Engine::take_up_with`), as a history
of its own; the old one's file is handed to the archive after the
record is written, under the history the new one carries on. Nothing
of the log goes to the archive while writes wait, which in an object
store were requests one after another. An error before the record is
written releases the database where it is, and it is given through the
archive instead; a writer in the middle of a transaction is waited for
200 ms as above, and the database stays.

What is measured is requests, not processor: a server's own count,
with nothing to read from the system. A request that costs much more
than another counts the same, and a server that clients are slow to
reach counts what they get through. A server that is not told to look
(`DATABASE_BALANCE_SECONDS=0`) says nothing of what it answers, and is
neither given databases nor counted in the average.

The count is each server's own word: the file a server says it is
there with also says how many databases it has, written again when
that changes, and a router reads those files. It first counted for
itself, by reading every database's record at each placement, which
grew with the cluster and, in an object store, was most of what a wake
cost. A server says what it has only once it has it, so a router also
counts what it gave each server in the last ten seconds
(`Recent`): several databases woken in a row do not all go to the
server that had fewest when the first was.

**A sharded database is databases, and a record that names them.**
`SCALING.md` splits a database over several servers into shards, each a
database with one writer. In the catalog it is a record with no files
and no server of its own, holding how many low bits of a key's hash
each shard holds and the version of its shard map; and for each shard,
and for the order its transactions across shards go through, a
database of the cluster under a name no client can give (`<name>--<n>`,
`<name>--order`: two dashes, which `check_database_name` refuses and
`check_stored_name` lets the engine keep in a cluster build). So a
shard is placed, woken, let go, archived and moved as any database is,
with no code of its own for any of it. The record is made first, so
that of two servers asked for the same name one makes it, and a part
that cannot be made undoes the rest. The server that makes them has
every part's turn (`Cluster::turn`) until all are let go: making many
may take longer than a database may sit idle, and the watch for idle
ones would otherwise let go of a part its maker is still to let go of.
What answers for the database is "A sharded database", below.

**What is not there.** A second copy of a database in use, and so any
takeover that loses nothing, for a database that is not sharded: the
parts of a sharded one have it ("Copies of a log"). Load-aware
placement, which `SCALING.md` proposes.

## A sharded database (`server/src/order.rs`, `session/across.rs`, `session/shard.rs`, `engine/src/aside.rs`)

All of it is behind the `cluster` feature, in the protocol, the engine,
the server and the Rust client: a build without it has none of this
code. `SCALING.md` gives the reasons; this is what is built.

**Which shard a row is in** is the hash of its shard key, the leading
columns of its primary key, as their values are written on the wire
(`protocol/src/shard.rs`, and `PROTOCOL.md` for the function). The
server, the shards and the clients work it out alike. Each shard's
catalog keeps its number, how many bits of a hash are its own, the
version of the map and, for each table, the columns of its shard key
(`aside::Shard`, stored with the catalog in a form of its own, so a
database that is no shard is stored as it always was). A shard refuses
a row whose key is another's (`WrongShard`), which is how a client or a
server with an old map finds out.

**Any server answers for the database** (`session/across.rs`). A
connection that greets with its name is held by a server that has none
of its files. It reads the map from the shards, and sends each
statement to the shard it is for, as the connection's role
(`Shard::As`); a query that names no shard to all of them, and puts the
rows together. A transaction of the connection is begun on each shard
it comes to, over a connection the server keeps to that shard. A client
that knows the shards (every client in `clients/`) does the same itself
and saves the hop.

**A server knows of the database what the connection's role may.**
The map and the tables it goes by are read from the first shard as
the role (`shards::sharded`), and kept for each role apart: the
tables the role holds a right on, as `Describe` gives them. The
shards hold the rights and check them; the server holds none, but
what it does with a statement depends on what it knows of the
statement's tables, and it would otherwise answer differently for a
table that is not there and for one the role may not touch, which a
role is not to be told apart (R-A2). With a view of its own for each
role the two are the same to it. A statement that names a table
outside the view, after the view was read again, is not the server's
to refuse: the first shard is asked it, in a transaction that is
undone, and says what a database says, that the table is not there
or, to a role without the right, only that it may not. Inside a
transaction of the connection the statement is refused as one that
names no shard, alike for both.

**What is sent on is sent once, unless it only reads.** A shard that
is not where the server thought says so before it runs anything, and
the request is sent to where it is now (`Peers::ask`, `ask_once`). A
connection to a shard that breaks under a request leaves it unknown
whether the request was run. One that only reads is sent again
(`across::only_reads`: a query, an explain, a describe, a batch of
those). Anything else is not: whoever asked is answered `Connection`,
as a client of the shard would be, and a write is never run twice. The
same holds for the entry a transaction across shards is given in the
order, which is one insert: sent again, it would be a second entry and
the transaction would be run for each. If its answer is lost the
client is told the outcome is not known, and the entry, if it was
made, is finished by the server that has the order. What the servers
send each other about an entry is sent again freely, since each of
those requests leaves things as they are when it was run before: a
shard runs an entry once whoever brings it, an outcome told twice is
the same outcome, and a row deleted by its key is gone either way.

**A query that counts or groups** is not sent to the shards as it is.
Each is asked for its groups, with the group's keys, the parts of the
query that hold no aggregate, and what each aggregate came to on that
shard, an average as its sum and its count
(`exec::asked_of_each_shard`). The server that was asked puts the
groups of all the shards together by their keys, adding, taking the
least or the greatest, joining lists, and then finishes the query with
the code that finishes it on one database (`exec::of_shards`, which
ends in the same `groups_out`): `having`, the order, the cut and the
total are worked out once, over all the groups, by the one
implementation of each. What a group selects outside its aggregates is
taken from the first shard that had rows of it. An aggregate over
distinct values is refused, since a value on two shards would be
counted by both.

**A write on several shards is an entry of the order**
(`server/src/order.rs`). The order is a database like any other,
`<name>--order`, with a table of entries numbered by `auto_increment`:
appending one is a commit to it, and its number is the entry's
**position**. Whoever appended it carries each shard its part
(`Shard::Run`). A shard runs its part in its turn, once: what the part
would write is kept in a record of the shard's log (the vote) and
undone, the rows it read and wrote are **set aside**, and the shard
answers yes or no. With every answer in, the outcome is told to each
shard (`Shard::Decide`), which then writes what it kept, or drops it,
in another turn. No shard waits for another while it holds its turn,
and no shard asks another anything. A shard runs the entries that
touch it in the order of their positions: each part names the entry
before it for that shard, and a shard that has not run that one says
so and is brought it first. Whoever brings it may settle it before its
author has every answer. If it committed, each shard gives its author
the vote it cast, answers and all, which it keeps with the outcome; so
the client is told what its statements did. If not, its author hears
from the shards only that it did not commit, without the refusal that
made it so. Nothing of
it took effect, and its author runs it again as a new entry, eight
times at the most, as its client would, so that the client hears the
refusal or the commit and not a conflict it did not cause. A
transaction sealed on its shards is told `Conflict` instead: its
client runs it again, with what it read.

**What waits at a shard holds up nothing it waits for.** A part that is
not next, or that would touch a row set aside, waits at its shard, and
the server that brought it keeps a connection there meanwhile. A server
keeps eight to each shard for what it brings there and sends on, however
many writes wait, and the rest wait their turn for one. The outcomes
that let the others go on are told over eight more
(`Cluster::deciding`), and entries a shard has missed are brought over
another eight (`Cluster::missed`), so neither waits behind them. A shard
says that it has missed an entry once it has run none for 200 ms: one
with a long row of entries to run is only busy, and to bring it again
those that wait there would make it slower. And it says so to the first
of the entries that wait there alone (`Turns::is_first`), which then
brings what is missing before it: were each to bring all it misses, a
shard that stood still for a moment would be brought the same entries by
every one of them, and stand still for that. One that is not next learns
so without the shard's turn, since each that waits looks again at every
vote and outcome.

**What is set aside** (`engine/src/aside.rs`) is spans of keys: the
rows a part wrote, and the ranges it read. Until the outcome, readers
see those rows as they were. A write that would change one, or put a
row into a range that was read, is refused inside the engine
(`Error::Aside`) and waits outside the turn for that entry's outcome,
then runs again. An optimistic transaction of the shard's own is run
again in its turn at commit, as always, and waits the same way where
that run meets a row set aside; a writer that keeps the turn across
requests (an exclusive transaction) takes it only once nothing is set
aside, and no further entry is voted on while it waits.

**An optimistic transaction across shards** begins on each shard with
one clock, and each shard gives it a ticket as it begins there. At
commit each shard **seals** its part: ends it without committing, and
keeps its requests under that ticket. The entry appended to the order
names the tickets, and may be sent with the seals: a shard brought the
entry before its seal waits for it while the transaction is open on its
connection, and votes no once it has ended unsealed. Each shard runs
its requests again at the entry's place, where each must answer as it did (the digests an
optimistic transaction is always held to). So it commits on every shard
it touched as of one place in the order, or on none.

**An entry nobody finishes** holds the rows it set aside, and is
finished for the first who waits for them. Whoever waits on a shard for
an entry's outcome (a write to one of its rows, a later entry's part, a
writer that takes the shard for itself, a read at one moment) more than
a second after it came to the shard has the shard's server carry it to
its shards as its author would have (`order::finish`): once at a time
for each entry on a shard, however many wait, and again a second later
where it could not be, as while the order or another shard is on no
server. It asks them over connections of its own, since those who wait
for the outcome may hold all that the server keeps to a shard. So when a
server dies with entries in flight, a write to their rows waits for
about a second, however many of them it meets, if the other shards and
the order are on servers that are up, and otherwise about as long once
they have been taken over. Nothing is done for an entry nobody waits
for, nor is anybody asked whether its author is alive: an entry finished
for a server that is only slow has the outcome it would have had.

What nobody waited for is finished by the server that has the order:
while the order holds an entry it looks at the oldest every two seconds,
and carries any that is older than ten seconds to its shards. With no
entry left it looks no more until the order is next asked something,
which is how an entry gets there: a server with no order, or with orders
nothing is written across, wakes for none of this. An entry is removed
from the order once every shard has its outcome, by its author, which
has then heard it, or by that server. One that settles it on the way to
a later entry, or for one who waits, leaves it there, since its author
may not have asked every shard yet. An author that cannot take its own
out, as when the order is on no server, answers its client what came of
it all the same and leaves it there too. A shard keeps the outcomes it
knows, and of each that committed what its part answered, until it is
told that every entry up to a position has left the order. So an author
hears what its entry did for as long as the entry is there, however late
it asks; one that asks after those ten seconds may find the outcome
gone, and answers `Connection`, that it is not known. They are not kept
longer for it, since with one kept every later one is, and each vote
copies them all. They are kept in the catalog (`aside::Shard`), the
answers last, so a build that kept no answers reads the rest and ignores
them, and a catalog it stored is read with none: of an entry that
committed before, its shards then say only `Committed`, and a write of
statements that another server settled first is told `Connection`:
committed, with its answers lost.

**What a shard's tables may not be** is checked by the shard, at the
entry that makes or changes them (`Tx::check_shard_tables`): volatile,
unique on columns that do not begin with the shard key, pointing by a
foreign key at rows that may be in another shard. An `auto_increment`
column of a split table is dealt in strides, each shard its own
numbers, so that they are unique across the database with no shard
asking another.

### A query answered in steps (`server/src/session/steps.rs`, `engine/src/given.rs`)

A query whose inner queries each shard can answer for its own rows
goes to the shards as above, and nothing here is run for it. Where
`Map::apart` says one cannot be, the server that answers for the
database takes those inner queries out, leaving a hole for each
(`Steps::take`), and fills the holes one by one.

**One that names nothing outside itself** is a query like any other: it
is answered, by these same steps if it needs them, and its value or
list is written into the hole. An inner query that a shard could have
answered, but that is the same for every row, is worked out once here
as well, since the executor would work it out for each row; if it
fails it is left where it was, for the shard to say so if it comes to
it.

**One that finds its rows by a key** is taken apart (`keyed`): the
conditions `own = outer`, the leading values of its range that are the
outer query's, and the rest, which must name nothing outside. Then:

1. **The keys.** The outer query is asked for the distinct values of its
   side of those conditions (`loosened`), without the conditions that
   hold a hole, and without those after one that could fail on a row the
   hole would have kept from them (`cannot_fail`). So it gives every key
   the outer query can come to ask for, maybe more, and fails on no row
   that query would not.
2. **What each key has.** The inner query is grouped by its own side of
   the conditions, for those keys alone: over its index, a range for
   each; else by a look at the keys for each row, in the place among
   its conditions where the first of them stood. It is a grouping, so
   `asked_of_each_shard` and `of_shards` do the rest.
3. **The hole** becomes a look at that result by the outer side: whether
   the key is there, or its value. A key with no rows has what the
   aggregate gives for none, 0 for a count, which is asked for once.

**A given table** (`Given`) is how 2 and 3 are run. It goes with the
request (`Shard::With`), is found by name before the catalog is asked
(its name begins with a zero byte, which `check_name` refuses to any
table), and is read by its whole key alone, through a hash of the key's
bytes. The bytes agree exactly where values of one type are equal; a
value of another type than the keys' (a float looked up among
integers) is compared with each key, as `=` compares them. Queries that
read one are run by the executor, not by the scan of `fast.rs`, and so
read rows and no columns kept apart; a step that reads none is read as
any query of its form.

**One version of each shard.** The server begins a reading transaction
on each shard as it first comes to it, on a connection it keeps until
the last step, and asks the shard which keys it holds. A shard that was
split or merged since the map was read says other bits than the map, and
one that is split, merged or moved from there on closes the connection,
since what has its name afterwards is another database. Either way the
map is read again and the query begun again from its first step, eight
times at the most. The statement's deadline holds over all of the steps.
A batch's transactions are begun at one place in the order
(`order::hold_moment`): `Shard::Read` with a part of no queries waits
for the place as a part with some does, and leaves the reading
transaction it found it in to the connection.

**What a query may hold** (`ClusterConfig::steps`) is counted as the
rows are in memory (`given::weight`): the given tables and the lists
written into the query, as they are made, and the shards' answers,
each held to an even share of what is left. The shard counts its own
answer and refuses one that is over. The last step's answer is the
query's, and is not counted.

**What `each` does with a long list** is in a cluster's build told by
the items' bytes and not by comparing each with every other
(`exec::each_once`), which takes the square of the list's length: a
query over the rows of another gives lists of many thousands.

### Shards that sleep, and one moment across shards (`engine/src/asleep.rs`, `server/src/asleep.rs`, `order::moment`)

**A shard that no server has is read where it lies.** A query that
names no one shard is asked of every shard. For each, the server that
answers for the database asks the server it last found the shard on,
if it knows one; where that server no longer has it, or it knows none,
it reads the shard's record in the catalog. If no server has the shard
(the record says it is not taken up, and names no server it is given
to: one moved by its log, or taken over from a server that was lost,
is named so while the server named takes it up from the copy of the
log it kept, and the archive need hold none of its last commits; the
shard's map is read the same way, `asleep::map_of`; two tests hold
that moment open, `ClusterConfig::hold_take_up`, with the archive kept
behind, and read every answered row in it), the server opens the shard's
newest pages in the archive (`layer::Pages`: its layers over its base,
through every history it carries on) as a data file that is only read
(`asleep::Asleep`), and runs the shard's part of the query on it with
the same executor, as the connection's role. What opening writes (a
store writes its header again as it opens) is kept in memory, and
nothing reaches the archive; no record is written, and the shard stays
on no server. The pages are read as the query asks for them, one
request of an object store each, into a cache of the read's own of a
megabyte, and a server runs at most eight such reads at once, so a
query over a thousand sleeping shards holds no more than eight
megabytes of their pages. A history whose log holds commits after its
newest pages is not read so, and is taken up: its pages are not all of
it. The shard map and the tables, which a server reads of the first
shard, are read the same way. A shard is noted when it is read where it
lies, and a query that comes to it again within the time a server
keeps a database nobody uses takes it up: read again, it costs less on
a server that keeps its pages than read from the store each time.

**A batch of queries across shards** is read at one moment, as any batch
is, without the entry a batch that writes is given. It is given a place
in the order: one commit of the order, an entry that touches the shards
it reads, with no rows in `ran`, so that no later entry follows it on a
shard or waits for it. The same commit reads, for each shard, the last
entry before it that touched the shard. Each shard is sent its part
with `Shard::Read`, and answers from a version of its own that is at
the entry's place: one where it has run that last entry, has no vote
waiting for the outcome of an entry before the place, and has seen no
entry after it commit. The last is what a shard keeps beside its votes
(`aside::Shard::committed`, the newest position whose outcome here was
a commit, recorded with the outcome), so it needs nothing kept of the
entries that settled long since. The shard looks in the version it
reads: its catalog holds what it knows of the order as of that version.
It waits for the first two, and says `Passed` past the third; it takes
no turn and writes nothing. A shard that is passed has the queries
given a new place, eight times at the most, and after that they run as
a batch of the order, which votes on what each shard read and always
finds its place. The entry is taken out of the order once the shards
have answered, without the reader waiting for it, and by the server
that has the order if its author goes first.

Rows set aside by an entry after the place are read as they were before
it, as any reader reads them, and its writes are not made until its
outcome: so a vote after the place changes nothing the version shows.
A commit of the shard's own that the version holds writes no row such
an entry set aside, so it comes before that entry in the shard's order
as well as after the place.

## Growing in place (`server/src/split.rs`)

A shard is split in two, and a database made sharded, where it is:
from the archive's pages and the database's own log, with no page
copied and no dump (`SCALING.md`, section 7).

**A split** is run by the server that has the shard, in its turn for
the shard (`Cluster::turn`), on a blocking thread:

1. The shard checkpoints (`Database::checkpoint_layered`), and is told
   to keep everything in the archive until it is done
   (`keep_archive`). Both halves are taken up from that checkpoint's
   layers (`Engine::take_up_at`), under numbers no shard can have while
   this one holds their keys, and each is told the shard it is to be
   and its bits (`Tx::set_shard`). A half's history carries the
   shard's on, and the shard's history notes each half that does
   (`carried-<history>` beside its layers), so that it is not ended
   while either needs it (`end_parents`).
2. Each half removes the other's rows, 2,000 to a transaction
   (`Tx::remove_foreign`), and is given what the shard committed since
   the checkpoint, read from where the last read ended
   (`Engine::read_log_since`), up to a thousand of the shard's commits
   in one transaction of its own, but for the rows of the other half's
   keys (`Tx::replay_held`: a row is given where the half holds its
   key, a change or removal where it holds the row). That is done until
   fewer than 64 commits were left, or no fewer than the time before;
   the shard and the halves checkpoint, and it is done once more.
   A vote, or an outcome that writes no row there, changes only what the
   half knows of the order, and is a commit of its own all the same
   (`Tx::keep`). What a half is given and rid of is not held off by the
   votes it has: the shard has let it through (`Tx::is_made`).
3. Once the shard has voted on no transaction across shards that waits
   for its outcome, it is held (`Database::hold`), the halves are given
   its last commits, and they go to the archive whole
   (`detach_database`). One swap of the database's record is the split:
   both halves' bits, the map's next version, and `split <number>
   <history>` for each half. Until then the shard answers as before,
   and a split given up abandons the halves and lets the shard go on.
4. The halves' records are written from the database's
   (`finish_split`), by the splitter, by whichever server is first
   asked for a half (`admit`, `attach`), or by `database shard` asked
   again, each the record after the newest of its name, also one that
   says a database of that name was dropped, with its log on as many
   servers as a part made now (`claim`), or as the live record of its
   name had where that is more. Whoever writes one reads the
   database's record again after the half's, and writes nothing where
   it changed: a half taken up since, under a history of its own, was
   given its record by a server that finished the split first. The
   shard's file goes (`let_go_held`); the halves are taken up here,
   from where placement may give one away, unless a server that a
   client's map sent to one first took it up there, which serves as
   well (`take_up`). What a database that was held, or a half that
   removed rows, lets go of when it is dropped grows with its size, and
   is dropped on a thread of its own.

`Shard::Split` names the shard's bits: asked again after it was split,
by a request that was retried or one that ran on after its client
left, a shard that has more is not split again. A server that starts
with a half its database's map has no shard for, left by a split it
was making when it stopped, drops it (`leftover`).

A client, or a server that answers for the whole database, may send a
statement by the map as it was before a split. A shard refuses a row
that is not its own (`Tx::own`), and a statement that names rows by a
shard key that is not its own: one whose primary-key ranges, or those
of an index that begins with the shard key, fix the key to one value
(`exec::own_range`), or one that names no way in whose filter gives
the key one value (`exec::own_filter`, by the rule the map routes by,
`shard::keyed_by_filter`). Taken for its own, such a statement would
find no row and say so, and an answered removal would leave its row
where it was. The sender is told `WrongShard`, reads the map again,
and sends the statement where the map now says. So a statement that
names keys of several shards is sent to each with that shard's keys
alone (`Map::of_shard`). And a server that reads a map whose shards
are not those of the map it kept lets go of the connections it kept
to the shards: a shard that was split is a database begun again under
its name, and a write sent on a connection to the one before would be
answered that the connection broke, as if it might have run.

A statement for every shard names no key a shard could refuse, and by
a map from before a split would reach the shard that was split, now one
half, and not the other: a count would count half of its rows, and an
update change half. So a server that answers for the database sends
each shard's part of an entry of the order for the bits its map gives
that shard (`Part::Of`), and a shard that holds another number of bits
votes no, `WrongShard` (`run_part`), which aborts the entry; a change
to the tables or the roles goes so too, and a batch of queries read at
one place in the order: the shard answers `Read` with the same no
(`read_at_entry`). A query for several shards is asked of each where
it was, and then, on the same connection, which bits the shard holds;
else on a connection of its own, asked the same (`ask_shard`,
`read_held`): a connection is to one database, and a shard split or
moved since closes it, so the answer is of the database that ran the
query. A shard read where it lies, with no server to ask, is checked
against the bits the database's record gives it, read after its pages:
a shard is split or merged only where a server has it, which the
record says first. Any way the server reads the map again and sends
the statement again by it (`across`): eight times at most, as shards may
be split several times in a row, the second at once and each after that
a little later than the last.

A log file is read while it is written: a read ends where the file
ended when the read began, and once the next file is begun, nothing
more is written to it, so it is read once more before the next
(`read_log_since`).

**A database made sharded** (`Shard::Make`, on the server that has it)
is split's first step with one half: shard 0, taken up from a
checkpoint under the local name `<name>--1`, told its tables' keys and
checked as any sharded database's tables are
(`Tx::check_shard_tables`), with nothing changed where one is refused.
Its order is made, it is caught up, the database is held for its last
commits, and shard 0's record and then the database's, now sharded of
one shard with map version 1, are written; the database's file goes,
and shard 0 is taken up here as a half is (`take_up`).
An order left by a making that was given up is dropped before the next
(`leftover` at a start, and `make_here`). `split::shard` then asks
`Shard::Split` of the shard of fewest bits, one at a time, until the
database has as many as were asked.

**A merge** (`split::merge`) is a split undone: the last shard of a
database, of *b* bits, and its sibling, the one whose number differs
from it in its highest bit, become the sibling with *b* − 1 bits. Both
are on the server that runs it, in their turns, on a blocking thread.

1. Both checkpoint and keep the archive. The merged shard is taken up
   from the sibling's layers under a number no shard has while the last
   is the last, and told it is the sibling with one bit fewer; the last
   is taken up beside it from its own layers, under another such
   number, and its rows of the tables split by a key are written into
   the merged shard, 2,000 to a transaction (`Tx::take_rows`), the
   counters of those tables going on from the higher of the two. This
   is the one step that copies rows: those of the last shard, which is
   merged only while it holds a quarter of what splits one.
2. Each shard's log since its checkpoint is given to the merged shard
   as a split gives a half the shard's: the sibling's whole
   (`Tx::replay_merged`), the last's for the rows of its split tables
   alone, with the writes of its votes kept until their outcomes and
   made if they committed (`Tx::replay_other`); the tables, the roles
   and the reference tables are the sibling's, and the same. A change
   to the tables in either log stops the merge, which is made at a later
   look: the rows taken were of the tables as they were.
3. Once neither shard has a vote waiting and the order holds no entry
   that touched either (its `ran` rows, which go as an entry leaves the
   order), both are held, checked so again, given their
   last commits, and one swap of the database's record is the merge:
   the sibling's bits one fewer, the last shard gone from the map, its
   next version, and `split <sibling> <history>` with `split <last>`
   and no history. `finish_split` gives the sibling its record, and the
   last a record that says it was dropped; the two files go, the last's
   history is ended as a dropped database's is, and the merged shard is
   taken up here. A transaction across shards that is given a place in
   the order after the check, and comes to the shard that is gone, is
   voted no there and goes nowhere.

**Its name after a merge.** A client, or a server, may send a statement
to the last shard by a map from before the merge. A greeting for a
shard name the database's map has no shard of is answered by any
server, with the database's password (`cluster::Admitted::Gone`;
`order::Peers` reaches it at the server that asks): each statement is
refused `WrongShard`, a part of an entry of the order is voted no for
it, and what begins, ends or marks a transaction is answered, so that
a transaction comes to its first statement and is refused there. The
client reads the map again, and sends the statement where it now says.
No client changed for it.

**By themselves** (`cluster::grow`, at each look of `balancing`). A
server counts what each shard it has holds (`Database::size`, its pages
but the free ones) and commits a second (`Database::commits`), says
both in its file in the catalog (`shard <name> <bytes> <commits>`)
where either has changed by an eighth, and keeps, for each, how many
looks in a row it was past what splits a shard (`DATABASE_SPLIT_MB`,
`DATABASE_SPLIT_COMMITS`) and under a quarter of both.

- **A split** is made where a shard of the fewest bits of its database
  has been past either for two looks: of the next shard in order, the
  one of fewest bits and of those the lowest number (`to_split`), by
  this server or by the server that has it (`Shard::Split`). Shards
  are split in that order alone, the order `database shard` splits
  them in, so that every number below the count is a shard and every
  map is one the clients already read. The shards of fewest bits hold
  twice the keys of the others, and are the first that a load spread
  by the hash makes hot. A hot shard of more bits splits nothing: its
  load is a few keys', which no split spreads, and that bounds the
  splits it can cause to a round of the fewest.
- **A merge** is of the last shard and its sibling (`to_merge`), where
  the last has been under a quarter of both for twelve looks, a
  minute at five seconds a look, and the sibling is under them too: by
  its own count where it is here, and else by what its server says,
  to which the last is then given (`give`), to be merged there at its
  looks. There the last, which came a moment ago beside a sibling
  quiet for twelve looks, waits two looks of its own (the first counts
  no commits), and the sibling is counted as come too from when the
  last begins to arrive (from a store, that can take longer than a
  look), so that placement does not give it away meanwhile. And either
  of two to be merged, quiet for twelve looks, is left by placement
  wherever it is (`Cluster::to_be_merged`): its pair is about to be
  given to it, or it to its pair's server, and a server given one of
  them, having both, would give the other to the giver that now has
  nothing, and the two go back and forth. A quiet shard is little
  load to place. Nothing is merged within
  `WAIT_MOST` of the database's map changing, or of the server first
  seeing it (`Growing::maps`): shards just split are quiet while their
  writers wait on another's split or move, and a merge then would undo
  the split. Merged, the two hold half of what splits one, at the most:
  the shard must double before it is split again, which is the margin
  that keeps them from being split and merged back and forth.
- A shard that a split or a merge made here was not given by another
  server (`Cluster::made_here`): placement may give it away at once.

**A server on its own that joins a cluster** needs nothing of its own:
`begin` enters each database it has in the catalog as its own
(`note_local`), and one whose name the cluster has, or had, is handed
to the archive whole instead of being served. What would make writes
wait for the size of the databases is left to the background: the
archive's first base of a whole data file is given by the first
checkpoint, as soon as the checkpointer looks (`Database::open`), and
the name of a database's history is read without the lock that the
checkpoint holds meanwhile (`Database::archive_history`).

## Copies of a log (`server/src/follow.rs`)

Behind `cluster`, and only for a database whose record names
**followers**: the parts of a sharded database, in a cluster that had
three servers when it was made. `SCALING.md`, section 4, gives the
reasons.

**The engine knows one thing of it.** A log may be told to have each
sync followed by a call (`Wal::keep_elsewhere`), with the file and how
far its records go, and the sync is done when the call returns. A
commit waits for its sync as it always did, and is published after it,
so nothing here touches the commit path; and a log file is ended only
once the call has returned for all of it, so a checkpoint's pages,
which follow the end of a file, are never of a commit the call was not
answered for. A build without `cluster` has no such field.

**The server that has the database, its primary,** answers that call
(`Leading::keep`): it notes how far the log is wanted, and waits until
enough followers have said they have it, one of two. A server dropped
without `stop` (a test's, or one an embedding program lets go of)
refuses what still waits there (`Following::abandon`): its tasks and
connections are gone, and a commit, or a split or merge it began by
itself on a thread of its own, would wait for good, and the runtime it
ran on with it. Refused, nothing is said committed that was not. A task for each
follower sends what the primary's disk has and the follower lacks, a
megabyte at a time, as `Follow::Append` with the file's number and the
place in it, and reads from the answer where the follower's copy ends.
A follower that is not where the primary took it to be says where it
is, and is sent from there, or from the oldest file the primary still
has. These tasks run on a runtime of their own, one thread, since the
threads that answer requests are the ones that wait. It is begun with
the first log a server keeps or has kept, and what looks at a server's
copies for a primary that has gone silent runs only while it keeps
one: a server of a cluster that has no sharded database has no thread
for any of this, and nothing that wakes.

**A follower** writes the bytes at their place under
`<data>/followed/<name>/wal-<n>`, syncs, and answers. Beside them is
`state`: the history the log is of, and the highest term it has
promised. It takes bytes only where its copy ends, or a file from its
beginning, which replaces that file and all after it. It holds no page
and runs nothing.

**A history's log has one writer.** This is what the design rests on,
and what makes it less than Raft. A server that takes a database over
does not go on writing the log it took: it applies it, and begins a
history of its own ("Pages in the archive"). So every copy of a
history's log is a beginning of the one log its primary wrote, the
longest copy holds all the others, and there is never a choice between
two logs that differ: no term in the records, nothing to cut from a
copy, no record of a new term to wait for before the old ones count.

**Taking over** (`Following::take_over`). A follower that has not
heard from the primary for three seconds, and somewhat longer by a
wait of its own so that two do not ask together again and again:

1. reads the database's record, and takes a term above the record's
   and above any it has promised, which it keeps on its disk: from
   then on it takes nothing from the primary of the record's term;
2. asks the primary and the other follower to promise that term
   (`Follow::Promise`). A copy promises a term above any it has
   promised, for the history it holds, and not while it has heard from
   the primary in the last second and a half: it counts the primary as
   heard from when a request of the primary's is done, so that a write
   its own disk held up is not taken for the primary's silence. The
   primary, if it is there to be asked and no follower has answered it
   in the last second and a half, promises too, and commits nothing
   more in its term. One that a follower still answers promises
   nothing: the database is served, and the server that asks was cut
   off or held up by itself;
3. needs one promise from a server that holds the history's log. With
   its own that is two of three, and every answered commit is on two
   of three, so one of the two has it; the longer of their logs has
   all of the other, so it has it. It copies what it lacks
   (`Follow::Fetch`);
4. writes the database's next record, naming itself. The catalog makes
   a record only if none of that number exists (`Catalog::swap`), so
   of two servers that got this far one writes it and the other finds
   it written;
5. takes the database up as any server takes up one the record gives
   it (`cluster::attach`), with the copy of the log: a new history,
   whose first layer is in the archive before the record says the
   database is loaded.

**Why no answered commit is lost.** A commit is answered after the
primary's own sync and one follower's. After step 2, neither the
server that asks nor the one that promised takes more from the
primary of that term, so the primary has at most itself and, if it
was the one asked, has stopped: it answers nothing more in that term.
What it answered before is on two of three and in the log step 3
takes. It may lead again, in a term past the promise, but only by
writing the next record itself (`Following::still_mine`), and then
step 4 fails for the other: the catalog is where the two meet, and it
lets one through.

**The old primary.** One that is cut off cannot commit, since each
commit waits for a follower. One whose follower has promised a later
term reads the record: if the database is still its own, the asking
came to nothing, and it writes the next record with a term past the
promise and goes on; if not, it stops serving the database
(`cluster::deposed`). The name is marked, and until the mark is gone
no greeting is answered for it and it is not attached, so that
nobody reads the copy, which is the database of an earlier moment.
The copy is held, and handed to the archive under the history it is
of, which removes nothing there: its log is synced without its
followers for that (`Leading::handed`), and only when every commit
it holds is on disk already, so that no commit is answered by that
sync which the followers never had. A commit that was waiting for
them fails instead, and stops the database as a disk error does:
that copy is handed over when the server next starts, and the mark
stays until then. A primary that starts after a stop serves once a
follower has what its log held, or after three seconds without one:
its log may end with a commit nobody was answered for and no follower
has, and a reader should not be shown what a takeover would not have.

**Choosing followers** (`cluster::followers_for`). Each server says
its zone (`DATABASE_ZONE`) on a line of its file in the catalog, after
the lines an older build reads. Followers are chosen when a server
takes a database up, one at a time: a server in a zone no copy is in
yet, where there is one; of those, one the record named before, which
holds the log; and then by address. So with three zones the three
copies are in three, and where no server says a zone the choice is
the one it was before zones: the old followers, then any.

**Replacing a follower** (`Following::replace`). One task per server,
begun with the first database it leads and ended with the last
(`Following::look_after_copies`), looks every half second at when each
follower last answered. One silent for `DATABASE_REPLACE_SECONDS` is
replaced; so, every thirty seconds and only on a server that says its
zone, is one that shares a zone with another copy where a server of a
zone none of them is in is on the list (`cluster::out_of_place`), and
only if the servers that take a connection put the copies in more zones
than they are in (`cluster::in_more_zones`): the server of the missing
zone may be listed and dead, and a copy is then not moved within the
zones it has.
Silence, and not the catalog, says a follower is lost: a killed
server's file stays in the catalog, and one stopped in good order
removes its file and is back a moment later. The primary then:

1. reads the record, and goes on only if it still names this server,
   this history and these followers;
2. chooses others as above, among the servers that take a TCP
   connection now and keep no copy of the database, since the list
   still names the dead;
3. sends them the log from the oldest file it has, as to any follower
   that holds nothing of the history, while a commit waits for half of
   the followers the record names **and** half of those it is to name
   (`Sent::kept`, with `Sent::joining`). With one follower lost that is
   the one left; with both lost, nothing is answered meanwhile;
4. once every new one has the log as far as it was synced when they
   were first sent anything, which covers every commit answered before,
   writes the next record with the new followers (`Catalog::swap`), and
   only then waits for them alone.

Whichever record names the copies when a server would take the
database over, every answered commit is on a majority of them: one
answered before step 3 is on the primary and every new follower, and
one answered during it on half of each set. A follower taking it over
at the same moment writes the same record number, and the catalog lets
one of the two through: if the follower's, the primary is deposed as
in any takeover and the new copies are named by nobody; if the
primary's, the follower finds itself named by no record and forgets
its copy, as does a replaced follower that comes back. A primary whose
two followers are both lost replaces both this way, since it holds
every commit it answered; one whose new follower stops answering or
does not catch up within two minutes gives up, says why, and tries
again after `DATABASE_REPLACE_SECONDS` (at most thirty seconds).
Adding a follower on a server named in advance (`replace` with `to`)
is what a move of a part by takeover is to be built on.

**The last copy** (`cluster::last_copy`, `database last-copy`). A
follower whose primary and other follower are lost has no majority
and never takes over on its own: its copy may lack a commit the two
held. The command reads the catalog, tries a connection to each of a
part's three servers, and where only one follower answers says what
taking the part up from it loses; with `--yes` it writes the next
record with `alone` set to that record's own number. `Record::alone`
holds only while the two are equal, so any record written after it,
which copies the fields, does not say it. A follower that holds the
record's history and finds it said takes the part over without a
promise (`Following::take_over`), asks the others still, and chooses
new followers among the servers that answer, as a replacement does.

**What is not there.** The three-second wait is a field of the
configuration and no setting. A database that is not part of a sharded
one has no followers. A copy is replaced once its server is silent, not
when its disk is full or slow.

## What servers share, in an object store (`server/src/objects.rs`)

The archive and the catalog are what a cluster's servers share, and
both were written for a directory: across machines, a file system on
the network, which somebody has to run. The `objects` feature keeps
either in an object store instead, named `s3://<bucket>/<prefix>`.
Like `tls` and `cluster` it is off unless asked for, and a build
without it has none of its code; unlike them it is the server's alone,
and the engine learns one thing from it, that the archive's file
system may be another than the data directory's
(`EngineOptions::archive_vfs`).

**The archive did not change.** It was already written through the
engine's `Vfs`, and uses little of one: files written from front to
back under a name that ends `--writing`, synced, and renamed; files
read; names listed and removed. `ObjectVfs` is that much of a file
system and no more, and says so of anything else it is asked. A file
being written is an upload nobody can see, sent in parts of 8 MiB as
they fill, and the rename completes it under the file's own name: so
"whole or not at all" is the store's own promise and costs no copy. A
file is opened by reading its first 128 KiB, which says its length and
is most files whole. A file of 8 MiB or less is fetched whole at its
first read past that: one request, as one for a part of it would be.
In a larger one, a read that goes on forward from what was fetched, by
no more than 8 MiB, as a base or a log file is read from front to back
or a layer's pages in their order, fetches 8 MiB ahead; a read anywhere
else, as one page of a layer is read, fetches 128 KiB from where it is,
since at tens of megabytes a second 8 MiB would take longer than the
request. A file keeps the last four stretches it fetched, one for each
of several readers, as a count reads a layer from every core; nothing
is held while the store is asked, so readers wait on no one's request
but their own. The names
are the archive's, so a history in a bucket is the directory it would
have been, and the commands that read an archive read it.

**What a wake waits on is asked at once**, where the store is slow
("Pages in the archive"). A router reads each server's record at the
same time to choose one; the server it chooses
asks only whether the database's record it has just read is still the
newest (`Catalog::still`: one request, for the record after it, where
reading the newest is two); and the take-up's requests in the archive
are made together as "Pages in the archive" says. A wake from the
archive then waits on seventeen requests one after another, at any
size.

**The catalog needed one thing said in another way.** Its protocol is
a compare-and-swap made of "create this name only if nobody has". In a
directory that is a hard link; in a store it is a `PUT` with
`If-None-Match: *`. The records, their numbering, how old ones go and
how a stale writer is told are the same code over either (`Shelf`).
Two things are the store's own:

- A store that does not know the condition ignores it, writes, and
  answers as if all were well. Nothing in an answer tells that store
  from one that keeps the condition, and on it two servers would each
  be told a database was theirs. So before a catalog is used the store
  is asked to break the rule and must refuse
  (`Objects::check_conditional`); a server or router that is not
  refused does not start.
- A request can be answered by nobody: the write made, the connection
  lost. Asked again, the store says the key is taken, which is true
  and was this writer's doing. A link in a directory has the same
  question and the file system's client answers it; here the writer
  reads the object back when, and only when, its request went out more
  than once, and has won if what is there is what it sent. A record
  names its server, so two servers never send the same one. Two
  routers may, giving one database to one server, and then both are
  right.

**The interface is spoken here, not by a library.** What is needed of
it is a dozen requests, a signature (HMAC over SHA-256, which the
server already has for passwords), and enough of HTTP/1.1 and of the
XML of a listing to read the answers: under a thousand lines, against a
dependency tree larger than the rest of the server. The signing is
checked against the examples the interface's documentation works out
by hand, to the last digit. Over `https` the socket is `rustls`, which
the `tls` feature has already brought.

**What is not there.** Credentials that renew themselves: a key is
read from the environment once. Any store but those that speak this
interface.

## Moving a database between two servers (`client.rs`)

`database move` is for servers that share nothing. It holds the
database at the source (`Admin::Hold`), pipes a dump into a restore at
the destination, and has the source drop it.

**The hold is a connection's.** It is kept in the session and let go
when the session ends (`Holding`). So every failure is safe without a
step to undo it: the command killed, the network cut, the source
restarted, all end the connection, and the database takes writes
again on the server that still has it. And the drop that ends a move
is sent on that same connection (`Held::drop_database`), so it cannot
arrive after the hold was lost: a database that has taken a write
since it was copied is never the one dropped.

**The order** (`move_database`): the destination is asked whether it
has the name; the source is held; the restore builds the database
aside and names it only when the client sends its end (`RestoreEnd`),
after the whole stream; the source drops. A failure before the
destination has been sent that end leaves the source, let go of, and
nothing at the destination. Two outcomes are not settled by the
command. The connection lost while the source is asked to drop: the
request may be in the server or nowhere, and asking afterwards does not
decide it, since a drop under way would still show the database. And a
move cut off once the destination has been sent the end, before the
drop: the command or the source killed, or the destination's answer
lost. The destination runs a request it has read to its end, so it may
have put the database in place while the source, let go of, takes
writes again; the database is then on both, and the source's is the one
to keep. In neither does the command remove anything; where it is
still running, it says what to look at.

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
