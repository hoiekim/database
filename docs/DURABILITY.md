# Durability against Postgres

What each server does to keep a commit it has acknowledged, fault by
fault: where this server does what Postgres does, where it does more,
where it did less until this comparison was made, and where it still
does. Each line says what it rests on: the code and the tests of this
repository, what Postgres documents, and, for the lines that decide
something, the same fault made on both servers on one machine and what
each then did. Where a line is reasoning and was not run, it says so.

`PERFORMANCE.md` is the same comparison for speed.

## What was compared, and how

- **This server** as of this document, and as it was before the change
  this document came with (`b0dc5c2`), which is what "before" means
  below.
- **Postgres 16.15**, the version `bench/` measures against, with
  `fsync`, `synchronous_commit` and `full_page_writes` on, as they are
  by default. Two things differ between Postgres versions and matter
  here: data checksums are off unless asked for in 16 (`initdb -k`) and
  on unless refused from 18. Both are shown.
- **One machine:** Linux 6.18, ext4 on a virtual disk, 4 cores.
- **The faults** are made by `docs/durability/run.sh`, which prints what
  it does and what each server answers. The transcripts below are its
  output, cut to the lines that matter. A fault is a process killed
  with `SIGKILL`, or one bit flipped in a file while its server is
  stopped: what a failing disk does to a page at rest.
- **No power was cut.** What a power cut does (writes lost, writes torn)
  cannot be made on this machine for either server. For this server it
  is covered by a simulated disk under the engine (`engine/tests/`,
  described in `DESIGN.md`, "When the disk fails"), and for Postgres by
  what it documents and by its record. No line below claims the two
  were compared under a real power failure.

## The comparison

| | Fault, or promise | This server | Postgres 16 | |
|---|---|---|---|---|
| 1 | A commit is on disk before it is acknowledged | record written to the log, `fdatasync`, then the answer | the same three steps | the same (run) |
| 2 | Commits that arrive together | share one sync | share one sync | the same |
| 3 | The server killed at any moment | replays its log over its last checkpoint | the same | the same (run) |
| 4 | A power cut in the middle of a write | no page in use is ever written over; two copies of the header | a whole image of each page in the log before its first change | the same promise, by other means (not run) |
| 5 | A write or a sync that fails | the database stops, and a restart reads the files | the server panics, and its restart reads the files | the same |
| 6 | A damaged page of data, read | an error: every page is checked, always | an error with data checksums; **the damage served as data** without them, the default in 16 | ahead of 16 as shipped, level with 18 (run) |
| 7 | A damaged copy of the file that says where the data stands | **before: started on an older checkpoint, commits gone, nothing said.** Now: starts with every commit, from the other copy | refuses to start | **was behind, closed** (run) |
| 8 | A base backup of a damaged data file | **before: taken, verified as whole, restored with the damage.** Now: refused, and the archive keeps what restores the database whole | refused with data checksums; taken without | **was behind, closed** (run) |
| 9 | A request that crashes inside a commit | **before: the database went on, and its log could become one no start can replay.** Now: that database stops, and a restart reads the files | every process is ended and the cluster starts again from its log | **was behind, closed** (test, run) |
| 10 | A damaged record in the log being written | recovery ends there, the acknowledged commits after it are gone; said in the log (now) | the same, said in the log | the same limit (run) |
| 11 | A disk that reports a sync it has not done | cannot keep the promise; notices where checksums and the links between log files can | the same | the same limit (not run) |
| 12 | A page the disk gives back as it was at another time | not noticed where the old page checks | not noticed | the same limit (not run) |
| 13 | The database as it stood at a moment | a base and the log since, to a time or a commit | a base backup and the WAL since, to a time, a transaction or a position | the same |
| 14 | A backup checked without restoring it | `database archive`: bases, their pages (now), every log record, no gap | `pg_verifybackup`: files against a manifest, and the WAL | the same |
| 15 | The data disk lost whole | the archive, behind by at most `DATABASE_ARCHIVE_SECONDS` (60) | the archive, behind by `archive_timeout`; **or nothing lost, with a synchronous standby** | **behind a Postgres with a standby: open** |
| 16 | Tables that need not survive | `volatile`: not logged, emptied at recovery | `UNLOGGED`: the same | the same |
| 17 | Two servers on one directory | the second fails at once (a lock on `LOCK`) | the same (`postmaster.pid`) | the same |

Three lines changed with this comparison, 7 to 9. One is open, 15. The
rest of this document is the evidence: what both do alike, where this
server was ahead, what was closed, where both stop, and what is left.

## What both do alike

### 1. A commit is on disk before it is acknowledged

A commit appends one record to the log (`wal.rs`, `Wal::append`),
lets the next writer in, and waits for `Wal::sync_to`, which is
`fdatasync` on the log file (`vfs.rs`, `DiskFile::sync`). Only then is
the version published to readers and the client answered (`db.rs`,
`Committed::wait`, `Database::sync_waiters`). Postgres writes the
commit record to its WAL, flushes it with `wal_sync_method`
(`fdatasync` on Linux), and answers.

One insert, with each server's system calls traced (`run.sh sync`):

```text
this server
   pwrite64(13<shop.wal-0000000001>, ""..., 26, 93) = 26
   fdatasync(13<shop.wal-0000000001>) = 0
   sendto(11<socket:[78422]>, ""..., 10, MSG_NOSIGNAL, NULL, 0) = 10
Postgres
   pwrite64(13<000000010000000000000001>, ""..., 8192, 5324800) = 8192
   fdatasync(13<000000010000000000000001>) = 0
   sendto(8<socket:[78446]>, ""..., 22, 0, NULL, 0) = 22
```

The write, the sync, the answer, in that order, on both. Postgres can
be told not to wait for the sync (`synchronous_commit=off`) or not to
make it (`fsync=off`). `database serve` has no such setting: the one in
the code (`ServerConfig::sync`) is for tests.

### 2. Commits that arrive together share a sync

Whoever finds nobody syncing syncs for all that wait (`Wal::sync_to`,
`wal.rs`, test `concurrent_committers_share_syncs`). `PERFORMANCE.md`
counts it on one CPU: 16,000 inserts from 16 connections in about 1,500
syncs. This is Postgres' group commit, and changes nothing a client is
promised.

### 3. The server killed at any moment

Eight connections insert single rows, each insert its own commit, and
note each key once its insert is acknowledged. After two seconds the
server process gets `SIGKILL`. It is started again and the table is
read back. Six rounds on one data directory (`run.sh kill`):

| | Acknowledged | Of them missing after the restarts | Present though never acknowledged |
|---|---:|---:|---:|
| This server | 49,995 | 0 | 6 |
| Postgres 16 | 134,704 | 0 | 0 |

Neither lost a commit. The six rows are inserts whose record was in the
log when the signal came and whose answer was not yet sent: a commit in
flight may be there or not, as with any connection lost at the wrong
moment, and Postgres would show the same with a client that counted
later. (The counts are not speeds: this server ran behind a Python
client, Postgres behind `psql` pipes.)

The same is a test here (`server/tests/durability.rs`,
`nothing_acknowledged_is_lost_when_the_server_is_killed`, six kills),
and below the server the engine is killed before every operation it
makes on a simulated disk, in a commit, a checkpoint, a creation, a
drop, a restore and its own recovery (`engine/tests/faults.rs`,
`a_kill_at_every_step_loses_no_commit_and_keeps_no_other`).

### 4. A power cut in the middle of a write (not run)

The danger is a page half written: neither the old page nor the new.

- **Postgres** writes pages in place. It keeps a whole image of each
  page in the WAL the first time the page changes after a checkpoint
  (`full_page_writes`), and recovery puts that image back.
- **This server** never writes over a page a checkpoint names: a change
  makes a new page and frees the old one (`store.rs`), so whatever a cut
  tears was not part of any state yet. The one place written in place
  is the header, which is two pages (line 7).

The log's tail is the other place a cut tears, on both: each record
carries a checksum (CRC-32 here, over the file's number and the
record's place as well as its bytes; CRC-32C in Postgres), and recovery
stops at the first that does not check.

For this server the evidence is the simulated disk: a random workload
cut at any write, each unsynced write kept, lost or torn at its sectors
(`engine/tests/recovery.rs`,
`a_power_cut_at_any_moment_loses_no_commit_and_keeps_no_other`), and the
scripted one cut before every operation, each way that differs
(`engine/tests/faults.rs`). For Postgres it is the documentation of
`full_page_writes`. Nothing was cut here.

### 5. A write or a sync that fails

After a sync fails, the system may have dropped what the sync was to
write, and a second sync would then report success without it. Both
servers know this and neither tries again. Postgres panics and
recovers from its WAL (since 2019; `data_sync_retry` brings the old
retry back). This server marks the database failed, answers
`Unavailable` to its writes, and a restart reads the files (`db.rs`,
`Database::fatal`; `DESIGN.md`, "When the disk fails").

Tests: `an_operation_that_fails_loses_no_commit` (every operation
failing once, a sync by losing what it covered),
`a_full_disk_fails_commits_and_loses_none`,
`a_read_that_fails_at_a_start_stops_it_and_loses_no_commit`, all in
`engine/tests/faults.rs`. Not run against Postgres: making `fsync` fail
takes a device that fails on demand.

### 13, 14, 16, 17. The rest, briefly

- **A moment back** (13): `DESIGN.md`, "The archive", and
  `engine/tests/archive.rs`, which restores to each commit a workload
  made and to times between them, and kills the engine before every
  operation on the way. Postgres restores a base backup and replays its
  WAL to a target. The two differ in what the log is: rows here, pages
  there. Line 8 is where that matters.
- **A backup checked** (14): `database archive` reads every base and
  every record and exits with an error at the first history that
  cannot be followed from its oldest base to its last commit.
- **Tables that need not survive** (16):
  `a_volatile_table_starts_empty_and_costs_no_log`
  (`server/tests/durability.rs`).
- **Two servers on one directory** (17): the second says `cannot
  start: d9 is in use by another server` and exits (run by hand; the
  lock is taken in `Engine::open`).

## Where this server was ahead

### 6. A damaged page of data

2,000 rows, a checkpoint, the server stopped, one bit flipped in page
30 of the table's file, the server started, the table read
(`run.sh page`):

```text
this server
   error: page 30 fails its checksum
Postgres 16, initdb with its defaults
   before: 2000 rows, md5 of them 95f61246f8f9379c59541cfb677d4a8a
   after:  2000 rows, md5 of them 8621bf01447bd219e11d9154b1454ee5
Postgres 16, initdb -k
   WARNING:  page verification failed, calculated checksum 40895 but expected 31474
   ERROR:  invalid page in block 30 of relation base/5/16384
```

A Postgres 16 made without `-k` answered with the row as the disk gave
it: 2,000 rows, one of them changed, no error and nothing in its log.
With checksums it refuses the page, as this server does. Here there is
no way to make a database without them: every page carries a CRC-32
that is checked each time the page is read from the file (`page.rs`,
`store.rs`, `Store::read_disk`), and `database check` reads every page.
From Postgres 18 checksums are on unless refused, and the two servers
are level.

## What was behind, and is closed

Each of these was found by reading how the server takes something for
absent or torn, and asking what else looks the same. Each was then made
to happen on a real server (or, for 9, in a test), before a line was
changed.

### 7. One flipped bit in the header, and the commits since the last checkpoint but one were gone

The data file begins with two copies of a page that says which
checkpoint the file is at. Before, a checkpoint wrote them in turn: one
held the newest checkpoint, the other the one before. A start took the
newer copy that checked. That is the right answer to a checkpoint cut
short as its header was written: the copy before is whole and its log
is still there.

It is the wrong answer to a copy that was whole and has been damaged
since. The other copy is then a checkpoint whose log was removed when
the newer one was made, and a start from it is the database as it stood
then. Where commits had been logged since the newer checkpoint, the
start noticed, by the log, and refused (run: three batches of rows with
a checkpoint after each of the first two, a kill, the bit flipped; the
server did not start, `log file 2 of database "shop" is damaged before
its end, and commits were made after it`, which names the wrong file
and stops all the same). Where none had, which is every server stopped
in good order and every server quiet for five seconds, nothing was left
to notice.

100 rows, a checkpoint, 100 more rows, `SIGTERM`, one bit flipped in
the newer copy, a start (`run.sh header`):

```text
this server, before
   committed and acknowledged:
   200 rows, the highest id 199
   stopped with SIGTERM. The header's two copies count checkpoints 2 1: byte 100 of copy 0 gets one bit flipped
   started again:
   100 rows, the highest id 99
   check: database shop: version 101, 1 tables, 100 rows, 1 pages in use, 0 free, 32768 bytes
Postgres 16 (the bit flipped in pg_control)
   log: FATAL:  incorrect checksum in control file
```

A hundred acknowledged commits gone, the file cut back to the older
checkpoint's length, `check` content, and not a line in the log.
Postgres has one copy of its control file and stops when it does not
check: the operator learns of it with the data still there.

**The change** (`store.rs`, `write_headers`): a checkpoint writes its
header to both copies. First the one whose turn it is, synced, so that
a write cut short still leaves the checkpoint before in the other; then
the other, synced; and only then are the pages and the log of the
checkpoint before let go of. Between checkpoints the two copies are the
same checkpoint, so whichever is damaged, the other is the truth. A
start writes the copy it took to both again, and says in the server's
log which one did not check.

```text
this server, now
   stopped with SIGTERM. The header's two copies count checkpoints 2 2: byte 100 of copy 0 gets one bit flipped
   started again:
   200 rows, the highest id 199
   check: database shop: version 201, 1 tables, 200 rows, 3 pages in use, 3 free, 81920 bytes
   log: database: "shop": the first copy of the data file's header did not check and was written again from the other: a stop in the middle of a checkpoint leaves it so, and so does a damaged disk (`database check` reads every page). If a build from before both copies were written alike last checkpointed this file, the other copy may be an older checkpoint than the one that was damaged: compare the database with its archive or a dump
```

Where Postgres stops and waits for an operator, this server now starts
with everything and says what it found. The run that refused before,
with commits logged since the checkpoint, now starts with its 300 rows
and the same line.

- Tests: `a_header_copy_damaged_at_rest_loses_no_commit`
  (`engine/tests/faults.rs`: four bytes of each copy, then the same
  byte of the other after the start that healed the first), failing
  before the change with 20 rows of 40;
  `a_checkpoint_cut_at_any_step_leaves_it_or_the_one_before_and_never_an_older`
  and `a_header_copy_that_does_not_check_is_written_again_from_the_other`
  (`store.rs`); and on real files, with a server stopped and started,
  `a_bit_flipped_in_either_copy_of_the_header_at_rest_loses_no_commit`
  (`server/tests/durability.rs`). The kill-at-every-step tests run
  through the second write and the healing start like any other
  operation.
- Why the order of the two writes matters only for a write that leaves
  garbage: a header's fields lie in its first 512 bytes, so a write
  torn at its sectors is the old header or the new one, whole. The
  first of those tests had to leave a written header as a page that
  does not check before it could tell the right order from the wrong.
- Cost: one page written and one `fdatasync` more for each checkpoint.
  Nothing for a commit.
- **One limit.** A data file last checkpointed by an earlier build has
  the checkpoint before in its other copy until this build first starts
  on it or checkpoints it. A newer copy damaged in that window is not
  told from a torn one, as before, and the start is from the older
  checkpoint. Nothing in the file says which build wrote it last, so
  the line in the log says this too and says to compare the database
  with its archive or a dump; it is then all that marks it. A flag in
  the header for "written to both" would let such a start be refused
  instead. It is not added here: it is a change to the file's format
  for a case that ends with the first start.

### 8. A base was taken of a damaged data file

A base is a copy of the data file as of a checkpoint, with a checksum
of its bytes. The bytes of a damaged page are bytes like any other, so
the base of a damaged file was a damaged base with a good checksum.

The same damaged page as in line 6, in a server with an archive
(`run.sh base`):

```text
this server, before
   database base:
      shop.78359005b3e62019680299e8f4240edb: base 5 written
      (exit 0)
   database archive:
      shop.78359005b3e62019680299e8f4240edb: base 1, 16384 bytes, taken 2026-11-30T05:21:40.077800Z
      shop.78359005b3e62019680299e8f4240edb: base 5, 507904 bytes, taken 2026-11-30T05:21:40.888161Z
      shop.78359005b3e62019680299e8f4240edb: whole: 2 bases, log files 1 to 4, 2 commits, ...
      (exit 0)
   database recover shop --as copy:
      copy: restored from shop.78359005b3e62019680299e8f4240edb: base 5, no commit after it
      (exit 0)
   a read of the copy:
   error: page 30 fails its checksum
Postgres 16, initdb -k
   pg_basebackup:
      WARNING:  checksum verification failed in file "./base/5/16384", block 30: calculated 9FBF but expected 7AF2
      pg_basebackup: error: checksum error occurred
      (exit 1)
Postgres 16, initdb with its defaults
   pg_basebackup:
      (exit 0)
```

The base was written, the archive verified as whole, and the restore
gave back the damage. Two things made this worse than a bad backup.
The restore chose the newest base, the damaged one, though base 1 and
the log after it were in the same archive and would have made the page
again: the log is logical, it says which rows were written, and a page
is only where they lie. And the archive removes what is older than it
keeps once a newer base stands in for it, so after a week the damaged
base would have been the reason the good one and that log were removed.

Postgres with checksums refuses the backup. Without them it takes it,
as this server did.

**The change** (`store.rs`, `Named`; `archive.rs`, `put_base`,
`copy_base`): every page the checkpoint uses is checked as a base is
copied, and a page that is not the one that was written stops the
base. Pages the checkpoint does not use are left alone: a transaction
may be writing one while the file is copied. The same check is made
when a base is read, by `database archive` and by `recover`, so a
damaged base from before the change is named, with the page. While no
base can be taken, the archive removes nothing for its age, and
`database stats` goes on saying why at every checkpoint, not only at
the one that found it.

```text
this server, now
   database base:
      database: the archive did not take the base of shop.650d…d0dc: the data file of database "shop" is damaged, and no base is taken of it: page 30 fails its checksum
      (exit 1)
   database archive:
      shop.650d…d0dc: base 1, 16384 bytes, taken 2026-11-30T05:55:06.053624Z
      shop.650d…d0dc: whole: 1 bases, log files 1 to 4, 2 commits, ...
      (exit 0)
   database recover shop --as copy:
      copy: restored from shop.650d…d0dc: base 1, 2 commits after it, the last at 1:446031, made 2026-11-30T05:55:06.481056Z
      (exit 0)
   a read of the copy:
   2000 rows, the highest id 1999
```

The damage stays out of the archive, and the archive gives the database
back whole. `OPERATIONS.md`, "When the data file is damaged", is the
procedure, which was walked through on a running server: a damaged
page, fifty more commits, `database checkpoint`, `database recover shop
--replace`, and 2,050 rows as written with `check` content.

- Tests (`engine/tests/archive.rs`):
  `a_base_is_not_taken_of_a_data_file_with_a_damaged_page` (and a page
  the checkpoint does not use is no reason to refuse one),
  `a_base_is_not_taken_of_a_data_file_whose_checkpoint_is_damaged`,
  `a_base_that_holds_a_damaged_page_is_said_and_is_not_restored_from`,
  `what_would_restore_a_damaged_database_is_not_removed_for_its_age`
  (which also restores over the damaged database itself: writing the
  procedure down found that a database could not be replaced while its
  base was refused, as if its log had been). With the `database`
  command on real files:
  `no_base_is_taken_of_a_damaged_data_file_and_the_archive_restores_it_whole`
  (`server/tests/archive.rs`).
- Cost: one more CRC-32 over each page of a base, beside the one the
  base's own checksum already took.

### 9. A panic inside a commit left the database running

Between a commit's record reaching the log and the commit becoming the
version the next writer builds on, the log and the server's memory say
different things. An error from the disk there has always stopped the
database (line 5). A panic did not: the request died, the write lock
was let go, and the next commit was taken on the version before, and
logged after a record that version does not hold.

Postgres draws the line at the process: one backend that dies takes
every other with it, because what they share may be half changed, and
the cluster starts again from its log (`run.sh backend`):

```text
Postgres 16, one backend killed in the middle of a statement
   log: LOG:  server process (PID 22329) was terminated by signal 9: Killed
   log: LOG:  terminating any other active server processes
   log: LOG:  all server processes terminated; reinitializing
   log: LOG:  database system was interrupted; last known up at 2026-11-30 05:55:12 UTC
   log: LOG:  database system is ready to accept connections
```

This server is one process, and a request that panics does not end it.
What a panic at the wrong step left was found with a simulated disk
that panics at a chosen write (`engine/tests/faults.rs`,
`a_panic_inside_a_commit_stops_the_database_and_a_restart_holds_every_commit`):
a commit panics after its record is in the log; its client, told of an
error, sends the same insert again. Before the change that second
insert was logged too, and the server could then not be started at all:

```text
before
   the engine does not start after a commit that panicked: corrupt database: a row of table "items" was inserted over another
```

No acknowledged commit was lost, but none could be read either, short
of cutting the log by hand.

**The change** (`db.rs`, `Critical`): a panic that passes through a
commit, between the log and the new version, or through a checkpoint,
marks the database failed, as a disk error there does. It answers
`Unavailable` to writes, readers go on, the other databases are not
touched, and a restart reads the files. The log stops too, where it was
the log that panicked (`wal.rs`): a panic under its sync is a sync that
failed, the commits that waited on it are let go of instead of left
waiting for a sync nobody is making, and the file is not synced again.
The thread that makes every database's checkpoints survives a panic in
one of them, and the names of the databases survive a panic while one
is being made.

That last rule, never to sync again a log whose sync failed, had one
way round it that a review of this change found: the checkpoint that
begins the next log file syncs the old one first (`Wal::rotate`), and
did so without asking whether a commit's sync of it had failed. With
an error from the disk the two were a moment apart. With a panic they
would have been as far apart as the next checkpoint. Now it asks.

- Tests: the one above;
  `a_panic_inside_a_checkpoint_stops_the_database_and_a_restart_holds_every_commit`,
  which panics at each operation a checkpoint makes on the disk in
  turn;
  `a_panic_under_the_logs_sync_stops_the_database_and_leaves_no_commit_waiting`;
  and `a_log_whose_sync_failed_is_not_synced_again_to_begin_the_next_file`
  (`wal.rs`).
- Not the same as Postgres in one respect: Postgres restarts by itself.
  Here the database waits for the server to be restarted, as it does
  after a disk error.
- **What this does not cover.** A panic anywhere else: in a read, or in
  a statement before its commit. Those change nothing that is shared (a
  transaction's pages are its own until it commits), and are a rollback.
  A panic is a bug either way.

## Where both stop

### 10. A damaged record in the log being written

A hundred commits, each acknowledged, the server killed before any
checkpoint, one bit flipped in the log inside the record of the 51st
(`run.sh log`):

```text
this server
   100 commits acknowledged, the server killed. Byte 2137 of shop.wal-0000000001, in the record of commit 050, gets one bit flipped
   started again:
   50 rows, the highest id 49
   log: database: "shop": log file 1 ends at byte 2119 with something that is not a whole record, and the 14375 bytes after that, 1783 of them written to, are taken for the tail a stop tore: no commit in them was acknowledged, unless the disk has damaged a record since it was synced
Postgres 16
   100 commits acknowledged, the server killed. Byte 5339705 of pg_wal/000000010000000000000001, in the record of commit 050, gets one bit flipped
   started again:
   50 rows, the highest id 49
   log: LOG:  redo starts at 0/1515358
   log: LOG:  incorrect resource manager data checksum in record at 0/1517A00
   log: LOG:  redo done at 0/15179D8 system usage: ...
```

Both end their recovery at the record that does not check, both come up
with fifty rows, and fifty acknowledged commits are gone from each. A
record damaged after it was synced reads exactly as the tail of a crash
does, and the tail of a crash must be dropped.

Neither server can tell the two apart from the file. Whole records
after a broken one do not prove damage: commits that share a sync are
written before any of them is synced, and a power cut may keep a later
write and lose an earlier one. What would prove it is a mark in the log
of how far it had been synced, written with a later record; that is a
change to the log's format and is not made here.

What changed is that this server now says it, as Postgres does, and
says how much lies beyond: before, the start printed nothing. A torn
tail is a record or two. 1,783 bytes written to beyond the end, as
here, are commits. With an archive, every log file already handed over
is safe from this (a file is copied whole and checked record by record,
`database archive`), and only the file being written is exposed, for
the minute before it is handed over.

Saying it found a fault in what was taken for torn. A log file is
grown ahead of its records, and a record that ended within seven bytes
of the end of that room left too few bytes for the next record's
length: zeros, which the reader took for a record cut short. In the
newest file that was harmless and would now have been said, wrongly.
In an older file followed by one with commits (a server killed between
beginning a log file and finishing the checkpoint that began it) it
was taken for damage, and the server refused to start on a log with
nothing wrong with it: seven chances in the size of that room, 16 KiB
to 1 MiB, at each such kill. Such an end is now the end
(`wal.rs`, `a_file_whose_last_record_ends_a_few_bytes_short_of_its_room_ends_clean`).

In an older log file the same damage is not taken for a tail by either
server's standards: here a file is synced whole before the next is
begun, each file says where the one before it ended, and a start that
finds a gap with commits after it refuses (`db.rs`, `Database::open`;
test `a_log_that_lies_about_its_syncs_gives_an_earlier_state_or_is_found_out`).

### 11. A disk that reports a sync it has not done (not run)

No server keeps its promise on such a disk. The most to be had is that
the loss is seen, and `DESIGN.md` ("When the disk fails") says how far
that goes here: a log that lost records gives the database at an earlier
commit or is refused; a data file is weaker. The tests are
`a_log_that_lies_about_its_syncs_gives_an_earlier_state_or_is_found_out`
and
`a_data_file_that_lies_about_its_syncs_is_found_out_as_far_as_checksums_can_tell`.
Postgres is in the same place, and says so in its documentation of
`fsync` and of write caches.

### 12. A page the disk gives back as it was at another time (not run)

A write that never reached the disk leaves the page that was there
before, and that page checks. Neither server notices when it is read:
a page's checksum says the page is whole, not that it is the newest.
Here `check` finds most such pages by what the trees and indexes then
disagree about, and Postgres has `amcheck` for the same. Catching all
of them takes each page's checksum kept in the page that points to it,
which `DESIGN.md` names and neither server has.

## What is left: no second copy before the answer

Line 15. With an archive, this server hands each log file over at the
checkpoint that closes it, at most `DATABASE_ARCHIVE_SECONDS` after its
oldest commit. A server that loses its data disk whole loses the
commits of that last interval, up to a minute of them by default.

A Postgres that only archives (`archive_command`) is in the same place,
with `archive_timeout` as its interval, which is off unless set. A
Postgres with a synchronous standby (`synchronous_standby_names`), or
with `pg_receivewal --synchronous` as one, is not: a commit is there
answered only when a second machine has it. That is the one place where
a Postgres set up for it keeps a promise this server cannot make, and
`REQUIREMENTS.md` ("What is left out") and `OPERATIONS.md` ("How far
behind the archive is") already say so.

It is left open here on purpose, because closing it is a decision and
not a repair. What it would take, without a standby:

- **A copy of the log file being written, kept in the archive as it is
  written.** Each commit's record is written to both, both are synced,
  and then the commit is answered. A restore to `end` reads that copy
  after the last file the archive was handed. The pieces exist: the
  archive already reads a log file by the code that reads the log, and
  a log file already says where the one before it ended, which is what
  cuts such a copy to what was really committed.
- **What it costs:** a second `fdatasync` for each group of commits, on
  the archive's disk, which for an archive on a network mount is the
  network's time added to every commit.
- **The decision in it:** what a commit does while the archive is away.
  Wait, and the archive becomes a second thing that must be up for the
  database to be, which R-O10 rules out for the archive as it is. Go
  on, and the promise is "a second copy when the archive is there",
  which must then be said plainly wherever it is relied on. Postgres
  makes the first choice: a commit waits for its standby for as long as
  it takes.

**A cluster does not close it either, and moves it.** In a cluster
(`OPERATIONS.md`, "A cluster") every line of this comparison holds for
each server as for one on its own. What changes is where the interval
shows. A database that is let go, by a server that stops or for being
idle, is handed to the archive whole, with no write taken meanwhile:
nothing is lost by a database changing servers, and
`server/tests/cluster.rs` loads one through servers stopping under it
to show so. A server that is killed still holds its databases' last
commits on its own disk and nowhere else, up to
`DATABASE_ARCHIVE_SECONDS` of them. So the cluster does not give its
databases to another server by itself, which would lose them; it
waits, and an administrator who will not wait says so by name
(`attach --force`). What a synchronous standby buys Postgres here is
that nobody has to choose.

**The parts of a sharded database are where it is closed.** In a
cluster of three servers or more, each shard's log is kept on three of
them, and a commit is answered once it is on the disks of two
(`OPERATIONS.md`, "Its log on three servers"; `DESIGN.md`, "Copies of
a log"). There the answer to line 15 is the one a Postgres with a
synchronous standby gives, with the decision in it made as Postgres
makes it: a commit waits for a second server for as long as it takes.
A database that is not sharded is as this section says.

Smaller things this comparison found and did not change:

- **The password file is not checked.** `ACCESS` holds each database's
  password hash as text, with no checksum, and a line that does not
  read is passed over. A damaged line costs that database its password
  until the administrator sets it again (`database password`), and no
  data. Postgres keeps roles in tables, under its WAL and its page
  checksums.
- **A database that fails to open stops the server.** A header with
  neither copy whole, a checkpoint that does not check, a log with a
  gap: the server refuses to start, with every database in the
  directory. That is the safe side, and Postgres is the same for a
  cluster. There is no tool here that opens what is left of such a
  database (`pg_resetwal`, `zero_damaged_pages` there): the way back is
  the archive or a dump.
- **Nothing here was run through a real power cut.** The simulated disk
  is thorough about what it models, which is writes lost or torn at
  512-byte sectors and syncs that fail or lie. A disk that does
  something else is not in it.

## Running it again

```sh
cargo build --release
docs/durability/run.sh                  # all of it: about a minute
docs/durability/run.sh header base      # or some of it
```

It needs Postgres 16 (`initdb`, `pg_ctl`, `pg_basebackup`, `psql`),
Python 3 for the client in `clients/python`, and `strace` for `sync`.
Run as root it runs Postgres as the user `postgres`, who must be able
to reach the directory its clusters are made in (`PGWORK`).
`DATABASE_BIN` names another build of this server: the transcripts
marked "before" are the same script with a binary built from
`b0dc5c2`. Each test this change added under `engine/tests` and
`server/tests` was also run against that commit, and fails there.

The tests named above run with the rest (`cargo test`), and the longer
hunts of `README.md` cover the changed code: `CRASH_SEEDS=2000 cargo
test -p hoie-database-engine --test recovery`, `FAULT_SCRIPTS=20 cargo test
-p hoie-database-engine --test faults`.
