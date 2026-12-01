# Performance against Postgres

What was measured, where this server is ahead of Postgres and where it
is behind, why, and what could be done about each gap that remains. The
numbers are from `bench/`; the explanations come from tracing and
profiling the server while the benchmark ran, and say so where they are
inference rather than measurement.

## The run

`bench/` starts each server as its own process on an empty directory,
loads the same data, and runs the same workloads through each server's
Rust client: this one's, and `tokio-postgres` with prepared statements.

- **Data:** 100,000 mails of 4 kB for 20 users, with a full-text index
  and an index by user and date; 20,000 sessions; 1,000 accounts.
- **Both servers** sync every commit to disk and get 16 connections.
- **Postgres 16** runs with `shared_buffers=64MB`, as a small deployment
  would, and otherwise its defaults. **This server** runs with its
  default 32 MB page cache.
- **Machine:** 4 cores, with the benchmark client on the same cores as
  the server.
- **Runs differ.** On this machine a workload's rate moves by a tenth
  from run to run, and now and then by more. The table is one run of
  both servers; three runs of this server and four of Postgres were
  made, and the last column gives the ratio of their medians.

| Workload | this, per second | median | 99th | Postgres 16, per second | median | 99th | this ÷ Postgres | of medians |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| bulk load: 100,000 mails of 4 kB, 250 per statement (4 connections), statements | 10.3 | 360.2 ms | 1140.6 ms | 14.1 | 238.4 ms | 756.3 ms | 0.73× | 0.76× |
| session lookup with user (1 connection) | 15,383 | 55 µs | 214 µs | 18,072 | 51 µs | 92 µs | 0.85× | 0.88× |
| session lookup with user (16 connections) | 76,622 | 168 µs | 660 µs | 72,442 | 187 µs | 711 µs | 1.06× | 0.96× |
| durable insert (1 connection) | 4,426 | 187 µs | 650 µs | 4,741 | 182 µs | 505 µs | 0.93× | 0.95× |
| durable insert (16 connections) | 18,945 | 676 µs | 4059 µs | 22,154 | 645 µs | 2282 µs | 0.86× | 0.89× |
| rate-limit upsert, durable (8 connections) | 16,477 | 432 µs | 1646 µs | 17,019 | 436 µs | 1207 µs | 0.97× | 1.10× |
| rate-limit upsert, unlogged (8 connections) | 43,249 | 167 µs | 503 µs | 53,981 | 125 µs | 531 µs | 0.80× | 0.75× |
| mailbox page: newest 50 of 5,000 (4 connections) | 8,523 | 399 µs | 1329 µs | 12,154 | 291 µs | 798 µs | 0.70× | 0.69× |
| flag update by key (4 connections) | 9,457 | 358 µs | 2520 µs | 3,734 | 596 µs | 4317 µs | 2.53× | 2.34× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 6,314 | 1190 µs | 2778 µs | 6,970 | 1084 µs | 2774 µs | 0.91× | 0.95× |
| transfer transaction, all into one account (8 connections) | 1,212 | 6350 µs | 12.5 ms | 1,234 | 5390 µs | 22.7 ms | 0.98× | 0.99× |
| count unread of a user's 5,000 mails (4 connections) | 478 | 7774 µs | 17.2 ms | 155 | 24.5 ms | 46.7 ms | 3.08× | 3.09× |
| full-text search, top 20 (4 connections) | 5,750 | 583 µs | 2095 µs | 2,291 | 1676 µs | 3273 µs | 2.51× | 3.24× |

| | this | Postgres 16 |
|---|---:|---:|
| Memory when idle, before any request | 3.5 MB | 46.0 MB |
| Memory after the run | 45.9 MB | 152.3 MB |
| Most memory held during the run (the bulk load) | 131 to 150 MB | not measured |
| CPU time for the whole run | 58.9 s | 120.6 s |
| Data files on disk after a checkpoint | 640.8 MB | 1,142.3 MB |
| Log files on disk after a checkpoint | 0 MB | 1,024.0 MB |

Three things to hold against these figures:

- The full-text index here is kept per user (`on(["user_id"])`), which
  the search workload uses. The Postgres index is one GIN index over
  all users, the usual arrangement there; a search then filters by user
  afterwards. Part of the search result is that difference in schema.
- Postgres stores a search vector with word positions for each mail
  (6.4 kB a mail in this data), which this server does not keep. That is
  two thirds of its data files.
- Postgres keeps the log segments it has used, to write over them again:
  1,024 MB in this run. This server deletes its log at a checkpoint. The
  table counts data and log apart.

## Where it stands

The table above is the benchmark as it was first measured. With every
change this document describes made, it was run again on the same
machine with nothing else running, on four cores and then with each
server on one CPU under 256 MB (`BENCH_SERVER_CPUS=1
BENCH_SERVER_MEMORY_MB=256`, see "At the small end, and the large").
The ranges are over the runs counted in brackets, and the last column
is the ratio of the medians.

Four cores:

| Workload | this, per second | median | Postgres 16, per second | median | this ÷ Postgres, of medians |
|---|---:|---:|---:|---:|---:|
| bulk load: 100,000 mails of 4 kB, 250 per statement (4 connections), statements | 17.5-18.7 (6) | 17.9 | 11.2-12.6 (6) | 12.1 | 1.48× |
| session lookup with user (1 connection) | 17,341-18,832 (6) | 17,854 | 12,357-17,299 (6) | 16,072 | 1.11× |
| session lookup with user (16 connections) | 76,312-80,506 (6) | 78,084 | 64,541-74,885 (6) | 71,494 | 1.09× |
| durable insert (1 connection) | 2,173-4,004 (6) | 3,308 | 2,163-3,592 (6) | 3,072 | 1.08× |
| durable insert (16 connections) | 9,589-22,116 (6) | 18,546 | 15,530-21,163 (6) | 19,184 | 0.97× |
| rate-limit upsert, durable (8 connections) | 12,065-15,779 (6) | 14,822 | 9,140-15,564 (6) | 12,851 | 1.15× |
| rate-limit upsert, unlogged (8 connections) | 40,436-49,953 (6) | 45,930 | 37,619-49,855 (6) | 43,630 | 1.05× |
| mailbox page: newest 50 of 5,000 (4 connections) | 12,543-14,787 (6) | 13,434 | 9,036-11,554 (6) | 10,109 | 1.33× |
| flag update by key (4 connections) | 7,056-8,716 (6) | 7,888 | 2,724-4,153 (6) | 3,149 | 2.50× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 4,391-6,732 (6) | 6,029 | 4,702-6,628 (6) | 5,937 | 1.02× |
| transfer transaction, all into one account (8 connections) | 894-1,156 (6) | 1,100 | 847-1,160 (6) | 978 | 1.13× |
| count unread of a user's 5,000 mails (4 connections) | 359-398 (6) | 382 | 131-147 (6) | 138 | 2.76× |
| full-text search, top 20 (4 connections) | 4,750-6,086 (6) | 5,361 | 1,449-2,032 (6) | 1,827 | 2.93× |
| transfer sent whole, as one request (8 connections) | 5,682-13,262 (6) | 11,970 | 8,000-11,063 (6) | 9,112 | 1.31× |
| transfer sent whole, all into one account (8 connections) | 6,796-12,889 (6) | 11,760 | 1,479-2,151 (6) | 1,720 | 6.84× |

| | this | Postgres 16 |
|---|---:|---:|
| Memory when idle, before any request | 4.2-4.3 MB | 46.2-46.3 MB |
| Memory after the run | 45.8-51.5 MB | 155-161 MB |
| Most memory held during the run | 85.0-90.2 MB | 155-161 MB |
| CPU time for the whole run | 61.1-64.6 s | 138-158 s |
| Data files on disk after a checkpoint | 928-956 MB | 1,142-1,146 MB |
| Log files on disk after a checkpoint | 0 MB | 1,024 MB |

One CPU and 256 MB:

| Workload | this, per second | median | Postgres 16, per second | median | this ÷ Postgres, of medians |
|---|---:|---:|---:|---:|---:|
| bulk load, statements | 8.3-8.7 (5) | 8.5 | 3.6-3.7 (2) | 3.7 | 2.33× |
| session lookup with user (1 connection) | 15,790-18,904 (5) | 17,308 | 15,106-16,050 (2) | 15,578 | 1.11× |
| session lookup with user (16 connections) | 40,045-53,443 (5) | 48,142 | 19,307-20,641 (2) | 19,974 | 2.41× |
| durable insert (1 connection) | 2,626-5,121 (5) | 3,874 | 3,943-4,145 (2) | 4,044 | 0.96× |
| durable insert (16 connections) | 18,978-26,237 (5) | 21,414 | 12,346-13,100 (2) | 12,723 | 1.68× |
| rate-limit upsert, durable (8 connections) | 12,678-22,360 (5) | 20,643 | 10,139-11,861 (2) | 11,000 | 1.88× |
| rate-limit upsert, unlogged (8 connections) | 39,133-44,151 (5) | 42,909 | 20,475-20,974 (2) | 20,724 | 2.07× |
| mailbox page (4 connections) | 8,791-11,061 (5) | 10,253 | 4,426-4,472 (2) | 4,449 | 2.30× |
| flag update by key (4 connections) | 6,004-7,620 (5) | 6,892 | 1,170-1,491 (2) | 1,330 | 5.18× |
| transfer transaction (8 connections) | 3,670-4,954 (5) | 4,540 | 3,333-3,801 (2) | 3,567 | 1.27× |
| transfer transaction, all into one account (8 connections) | 1,450-1,759 (5) | 1,570 | 1,472-1,518 (2) | 1,495 | 1.05× |
| count unread (4 connections) | 134-142 (5) | 138 | 11.7-12.6 (2) | 12.1 | 11.4× |
| full-text search (4 connections) | 453-496 (5) | 482 | 3.2 and 155 | | 3.1× and 150× |
| transfer sent whole (8 connections) | 11,517-16,548 (5) | 13,479 | 6,319-6,841 (2) | 6,580 | 2.05× |
| transfer sent whole, all into one account (8 connections) | 9,872-16,483 (5) | 14,095 | 2,358-2,469 (2) | 2,414 | 5.84× |

There this server held 75.4 to 77.4 MB at most and used 57 to 60 s of
CPU for a run; Postgres held 212 and 234 MB and used 193 and 773 s.

Five things to read these with:

- **Runs differ more than the servers do** on several rows. Durable
  inserts wait for a sync of the log, and what a sync took on this
  disk differed by more than a factor of two between runs, for both
  servers. A ratio between 0.9× and 1.1× here says the two are level,
  not which is ahead. A set taken some hours earlier, on the tree as it
  was before the archive of the log and TLS were added (nine runs of
  this server and six of Postgres on four cores, four and two on one
  CPU), had the two rows that are under 1× here on the other side:
  durable inserts on 16 connections at 1.23×, and on one connection on
  one CPU at 1.89×.
- **The unlogged upsert is level with Postgres, not ahead of it.**
  What each one still costs the server is counted under "Unlogged
  upserts from eight connections" below.
- **Postgres's search on one CPU was 3.2 a second in one run and 155
  in the other**, and 3.0 and 3.1 in the two runs of the earlier set.
  Why was not looked into. This server's search there is what the
  backlog of merges leaves it (see "One CPU: the window after the bulk
  load").
- **The data files are larger than in the first table.** After the load
  alone they are 848 to 862 MB, with the free pages the load's merges
  leave behind ("The bulk load", below), which later writes take.
- **The machine has four cores**, with the client on them too. Nothing
  here says how the two compare on sixteen.

## What changed since the first measurements

The first version of this document found four workloads well behind
Postgres, each a consequence of the design. Each was traced again, and
the design changed where the trace said to.

| Workload | this ÷ Postgres, then | now |
|---|---:|---:|
| Transfer transaction (8 connections) | 0.32× | 0.91× |
| Bulk load of 100,000 mails | 0.39× | 0.73× |
| Unlogged upsert (8 connections) | 0.57× | 0.80× |
| Mailbox page, with a preview of each body | 0.67× | 0.70× (0.8× on a server that has only read) |
| Durable insert (1 and 16 connections) | 0.82×, 0.88× | 0.93×, 0.86× |
| Count over 5,000 rows | 2.38× | 3.08× |
| Full-text search | 2.28× | 2.51× |

Two changes to the benchmark itself belong beside those figures. The
transfer workload picked its accounts with a number that repeats in a
pattern, so that every third transfer debited the same account; it now
picks them well mixed, as it was meant to, and a second transfer
workload makes every transaction contend for one account on purpose.
Both servers ran the old pattern and both run the new ones.

### A transaction of several requests: 0.32× to 0.91×

*What was wrong.* A transaction held the database's one write turn from
`begin` to `commit`, round trips included. Sampled during the workload,
the server was idle in nine thread-samples of ten: one transaction at a
time was waiting for its client.

*What changed.* `Client::transaction` now runs its work as an optimistic
transaction: on a private copy of the database, without the turn. At the
commit it takes the turn. If nothing was committed meanwhile, the copy
becomes the next version as it stands; if something was, the server runs
the transaction's requests again on the newest version and commits if
each answers as it did (`DESIGN.md`, "Transactions"). With eight
connections nearly every commit is of the second kind: in one run 5,976
of 6,000 transfers were run again by the server and committed, 17
committed as they stood, and 147 commits conflicted, their transactions
run again by the client.

*What is left.* A transfer here is seven round trips (begin, two reads,
three writes, commit) to Postgres' six, and its five statements run
twice on the server.

### Transactions that contend for one row: 0.98×

Eight connections all crediting one account are in each other's way in
any database. Postgres makes each wait for the row's lock. Here each
runs, finds at its commit that the row it read has changed, and is run
again by the client: twice beside the others, then as the only writer.
In one run of 6,000 such transactions 11,992 commits conflicted: nearly
every transaction ran twice for nothing and committed on its third run.
The two servers end level, each limited by one transaction at a time
holding that row: here through its round trips as the only writer, in
Postgres through its commit's sync. What this server wastes is the CPU
and the round trips of the runs that conflict.

### Unlogged upserts from eight connections: 0.57× to 0.80×

*What was wrong.* Two things, found one after the other. Writers took
the turn through an asynchronous lock, so each statement waited for the
task before it to be woken and scheduled: the server ran at about a
core and a half of four. And once that was gone, the statement itself
was the limit: 18 µs of work under the turn on an idle server, 22 µs
with eight connections, and 27 µs with its begin and commit, which
alone caps the rate at 37,000 a second.

*What changed.* A database's turn is now kept by a gate that runs
waiting small writes back to back on the thread that holds it
(`DESIGN.md`, "The server"); a write that arrives behind another waits
a few microseconds on its own thread rather than be put to sleep. A
commit that put nothing in the log is visible at once, without a round
through the log's waiters. And the statement does less: a change to one
entry of a tree page moves bytes within the page instead of rebuilding
the page, an upsert reads its row once instead of five times and builds
it once instead of four, and the maps of pages and of column names use
hashes fit for their keys. By the profiler's count an upsert went from
73,000 instructions to 47,000; by the clock from 18 µs to 11 µs.

*What is left.* 17 µs under the turn per upsert with eight connections,
of which 13 are the statement. Postgres runs eight of them at once on
four cores.

*The work of one request.* With eight connections the turn is about
half busy at 40,000 upserts a second: what bounds the rate is what each
request costs in CPU. Of an upsert's 51,600 instructions, by the
profiler's count, about 3,400 moved a 736-byte request by value a dozen
times between the socket and the job that runs it; 1,500 tested the
window's `when(expired, ..)` a second time; 1,700 made every column's
value again to check NOT NULL and built a proposed row that an upsert
finding its row threw away; and more went to reading the clock for
deadlines needed only by a writer that waits, to a timer kept for a
connection that holds nothing, and to copying lists and keys that could
be borrowed. A request is now boxed once and moved as a
pointer, a repeated condition is tested once per row (`DESIGN.md`,
"Executing requests"), NOT NULL is told from the stored bytes, an entry
replaced by one of its size moves nothing else in its page, and the rest
is borrowed or not done.

What the server executes per request, by `valgrind --tool=callgrind`
with one connection on data loaded once (`BENCH_CONNECTIONS=1
BENCH_KEEP=1`): the difference between `BENCH_REPEAT` of 1 and of 3,
divided by the requests between. The counts vary by a few hundred
instructions from run to run, with the allocator's state; the ranges
are of two or three runs.

| Request | instructions before | after | | allocations before | after |
|---|---:|---:|---:|---:|---:|
| Rate-limit upsert, unlogged | 51,570-51,630 | 38,380-39,650 | 0.76× | 50 | 38 |
| Rate-limit upsert, durable | 53,690-53,790 | 41,440 | 0.77× | 58 | 46 |
| Flag update by key | 73,470-73,670 | 64,960 | 0.88× | 58.7 | 53.7 |
| Transfer transaction (per transaction) | 172,450-176,990 | 150,930 | 0.86× | 155-159 | 143 |

On four cores with nothing else running, eight connections then made
42,280 to 50,299 unlogged upserts a second (twelve runs, median 47,180)
where they had made 33,381 to 44,078 (twelve runs), beside Postgres at
42,892 to 49,488 (twelve runs, median 46,036).

### The mailbox page: 0.67× to 0.70×, or 0.8×

*What was wrong.* Not the disk: the pages the workload reads fit in the
cache. Every query passes through the same few pages at the top of each
tree, and looking a page up took a lock: four threads spent 12% of
their samples blocked on the cache's locks. The first 200 characters of
each body were gathered one character at a time, a fifth of the
query's instructions.

*What changed.* A lookup in the cache only reads its shard; a query
keeps the upper pages it has met at hand; a point lookup, and the start
of a large value, are read in the page where they lie; a reader finds
out without a lock whether a page is among those not yet written, and
whether freed pages can be reused; and a prefix of a text is cut by
position.

*What is left.* On a server that has only read, the workload now runs
at about 10,000 a second (9,200 to 10,900 over eight runs), 0.8× of
Postgres. In the benchmark's sequence it follows the upserts and runs
at 8,500. The difference was traced to the allocator: after a burst of
writes from many connections, threads were sampled waiting for its
locks, in the allocations a row costs (about ten: its key, its bytes,
its values). With that gone, what separates the two is the second
lookup for each preview and those allocations themselves.

### What a request costs: prepared statements, one request for a transaction, a Unix socket

*What was wrong.* For a small request the engine is the lesser part of
the cost. The rest is the trip through the network stack, decoding the
request into a tree of expressions (and encoding it, in the client),
and for a transaction one round trip per statement plus one to begin
and one to commit.

*What changed.* Four things, none of them in the engine:

- **Prepared statements** (`Prepared`, `param(n)`, `Db::execute`). A
  connection is sent a statement once and keeps it decoded; after that
  a request is the statement's number and its values, which the
  evaluator reads from its context.
- **A transaction begins with its first statement.** `transaction`,
  `exclusive` and `read` send the begin with the first statement: a
  transfer is six round trips, as in Postgres, where it was seven.
- **A batch** (`Client::batch`) sends a transaction whole when its
  statements need no answers from each other. It is one round trip, and
  it runs once, as a job that holds the write turn: nothing is run a
  second time at the commit, and nothing conflicts. `Batch::expect`
  makes a statement a condition of the rest.
- **A Unix domain socket** beside the TCP port, for a client on the
  server's own host.

And where conflicts are the rule, the client now goes straight to the
write lock after a transaction's first conflict (see 4 below).

The benchmark prepares this server's statements as it does Postgres',
and runs the transfers a second time sent whole: a batch here, and for
Postgres one statement of chained `WITH` updates, which is the nearest
it has. `BENCH_SOCKET=1` reaches both servers through Unix sockets.

What the server executes for one request, counted by a profiler with
one connection, before and after (the counts do not depend on the
machine or on what else it is doing):

| Request | instructions before | after | |
|---|---:|---:|---:|
| Session lookup with user | 54,700 | 37,800 | 0.69× |
| Rate-limit upsert, unlogged | 67,100 | 52,600 | 0.78× |
| Durable insert | 63,800 | 62,000 | 0.97× |
| Transfer as a transaction of 2 reads and 3 writes | 202,500 | 178,500 | 0.88× |
| The same transfer sent whole | | 106,700 | 0.53× |

A statement gains by how much of it is expressions: the lookup's join
and filters and the upsert's `when(..)` are trees that are no longer
rebuilt, where the insert was three values to begin with. The transfer
gains a request less and five statements not decoded; sent whole it
also loses its fork, its digests and five requests' worth of reading
and answering. (With one connection nothing is run twice at the commit.
With eight, nearly every transfer was: that second run is what a batch
also saves, and the count above does not show it.)

What the socket saves depends on the system. A round trip that asks
for nothing (a ping) was measured at 23 to 25 µs over TCP on the
loopback address and 8 to 11 µs over a Unix socket on macOS, and at 10
to 11 µs against 9 µs on Linux: a third of a point lookup on the one,
a few percent on the other.

*What is left.* The table at the top of this file was measured before
these changes and has not been run again on that machine. Of a prepared
lookup's 37,800 instructions about 26,000 are the query itself; a sixth
of all of them is the allocator, which is what "fewer allocations per
row" under 1 is about. Encoding the rows is untouched.

### Statements nobody tuned: a way in chosen by the server

Every statement of the benchmark names its way in, and the table at the
top measures those. A statement that names none used to read its whole
table. The server now reads a range of a key for it where its filter
gives one (`DESIGN.md`, "Choosing a way in"), and what it answers is
what it answered. Below are the benchmark's own statements with their
way in taken out: the session lookup as two filters and a join on an
equality, the mailbox page as a filter, an `order_by` and a `limit`,
the count as a filter. Each was run on a server that chooses nothing
(`DATABASE_PLAN=off`, which is every server before this), on one that
chooses, and as the benchmark tunes it. What was read is from `explain`
and does not depend on the machine; the times are `explain`'s too, of a
second run, on the benchmark's 20,000 sessions and 100,000 mails with
bodies of 250 bytes (`server/tests/untuned.rs`, with
`UNTUNED_MAILS=5000`).

| Statement, no way in named | Read with nothing chosen | | Read now | | As tuned | |
|---|---:|---:|---:|---:|---:|---:|
| Session lookup with user | 42,000 rows | 11.5 ms | 1 entry, 2 rows | 8 µs | 1 entry, 2 rows | 4 µs |
| Mailbox page: newest 50 | 100,000 rows | 67 ms | 50 entries, 50 rows | 84 µs | 50 entries, 50 rows | 77 µs |
| Mailbox page: the 50 after a cursor | 100,000 rows | 56 ms | 50 entries, 50 rows | 120 µs | 50 entries, 50 rows | 77 µs |
| Count unread of a user's 5,000 mails | 100,000 rows | 47 ms | 5,000 entries, 5,000 rows | 4.6 ms | 5,000 entries, 5,000 rows | 4.6 ms |
| One mail by a filter on its id | 100,000 rows | 47 ms | 1 row | 3 µs | 1 row | 3 µs |

The untuned statements read what the tuned ones read. The session
lookup had read every session and, for each, every user; it is now a
unique index's one entry and a lookup of the user by primary key. The
page is the index `(user_id, date desc, mail_id)` read in its own order
until fifty rows are found. What is left between "now" and "as tuned"
is the look at the filter each time the statement runs, a few
microseconds: nothing is kept between statements, so there is no plan
to go stale.

**It costs the tuned statements nothing.** A query that names its way
in passes one test of its access path and is run as before. The
instructions the server executes for the benchmark's session lookup,
which names an index and a key, counted as in "What a request costs"
(callgrind, one connection, the difference between 60,000 requests and
20,000):

| | instructions per request |
|---|---:|
| Before, measured twice | 33,554 and 33,544 |
| With the choice in the server, three builds | 33,283, 33,401 and 33,623 |

One build counts the same from run to run; the spread between builds
is what moving code does to the compiler's inlining, and the figures
from before lie inside it. The read path's own code is a few
comparisons longer.

## Where it is ahead, and why

- **Counting 5,000 rows of a user** (3.1×) and **updating a flag**
  (2.5×). Postgres compresses a 4 kB body to 1.7 kB and then keeps it
  inside the row, so its rows are 2 kB each: counting a user's unread
  mails walks 10 MB of rows, and setting a flag writes a new 2 kB
  version of the row and logs it. Here the body lives outside the row,
  which is then about 200 bytes. (The same choice is what costs the
  mailbox page its second lookup.)
- **Full-text search** (2.5×). The index is per user, and it holds each
  row's score, so ranking needs nothing but the index. Postgres ranks
  from the stored search vector, which it must fetch for each candidate.
- **Memory, CPU and disk.** One process with a fixed page cache instead
  of a process per connection; no second copy of the text as a search
  vector. The whole run took half of Postgres' CPU time.

## Where it is still behind, and the options

### 1. The mailbox page (0.70×)

*Done: the start of a large text kept in its row.* A column can keep
the first bytes of its large values in the row (`ColumnDef::keep_start`,
`DESIGN.md` "Rows"), and the benchmark's mails keep 256 bytes of their
text. The page's fifty previews are then read from the fifty rows, and
no body is looked up.

What that does was counted, not timed: the instructions the server
executes per request, from one connection, on the benchmark's 100,000
mails, under callgrind, as the difference between a run of 3N requests
and one of N, divided by 2N. Callgrind counts the same whatever else
the machine is doing. The ratios above were not measured again.

| Request | Before | Start kept | |
|---|---:|---:|---:|
| Mailbox page: newest 50, with a preview of each body | 1,036,000 | 878,000 | −15% |
| Count over a user's 5,000 mails | 41.2 million | 45.4 million | +10% |
| Flag update by key | 78,000 | 86,000 | +10% |
| Session lookup (another table) | 54,500 | 54,600 | |

A second run of each, with other N, came within 0.5% for the page and
the lookup, 2.5% for the count and 5% for the flag update.

The page loses a sixth of its work. The count and the flag update pay
for it, as this option's cost said they would: a mail's row grows by
the 256 bytes and their count, and the data file after the load from
628 MB to 665 MB. The mails' rows no longer fit in the 32 MB cache
beside the indexes, so a count reads pages from the file again: 3.5
million of its 4.3 million added instructions, and a system call for
each page, which callgrind does not count. With a cache the rows fit
in, the price is smaller; a table that is counted more than it is paged
through should keep less, or none.

*Done: fewer allocations per row.* A row read from a table allocated
three times (its bytes, where its columns start, a cell for each
value), its key a fourth, and a value read from it was made, kept, and
copied again on its way out. A row now keeps where its columns start
in itself (up to fifteen columns), makes a number or a text from its
bytes when asked, and keeps only what costs more to make than to copy
(a document, a list, a large value). The key of a row is lent to what
reads it, not copied, since only a write keeps it. A bound that asks
for one key, or every key with the same start, is evaluated and encoded
once rather than as both ends. Counted as above, on the same data, with
the start kept:

| Request | Start kept | Fewer allocations | | Allocations per request |
|---|---:|---:|---:|---:|
| Mailbox page | 878,000 | 738,000 | −16% | 606 to 354 |
| Count over a user's 5,000 mails | 45.4 million | 36.5 million | −20% | 21,700 to 5,930 |
| Flag update by key | 86,000 | 81,000 | −6% | 72 to 63 |
| Session lookup | 54,600 | 48,600 | −11% | 71 to 58 |

Most of it is the row: 136,000 of the page's 140,000 and 8.1 million
of the count's 8.9 million. Against main as it was before both changes
the page does 29% less work, the count 11% less and the lookup 11%
less; the flag update is where it was, within the noise of its runs.

The allocator was not changed. What it costs after a burst of writes is
threads waiting for each other's locks, which is time, not
instructions: callgrind runs one thread at a time and cannot show it,
and this machine, shared with other work, could not time it. The C
library's per-thread caches are set by its environment variables when
a process starts, not by `mallopt`, so the server cannot enlarge them
for itself. What was done takes away most of what threads contended
for: a count makes a quarter of the allocations it made.

*Done: columns found once, rows read into one buffer.* Profiled again
(callgrind, as above, but through the benchmark itself: one
connection, prepared statements, `BENCH_KEEP=1` data loaded natively,
`BENCH_REPEAT` of 1 and 3, the difference over 16,000 pages), the page
spent its instructions on things that do not depend on the data: each
selected column was looked up by name twice for every row, the preview
read the body's reference three times through the codec's reader and
checked its 256 bytes as UTF-8 and as ASCII twice, each row was copied
into an allocation of its own, the rows were gathered in a vector grown
a step at a time, and moved into another one to be cut into responses
that were one response. Now a query of one table works out once how
each selected item is evaluated (`DESIGN.md`, "Executing requests"), a
reference is read where it lies, a scan reads every row into one buffer,
and a result smaller than one response is sent as it is.

| Request | Before | After | | Allocations per request, before and after |
|---|---:|---:|---:|---:|
| Mailbox page | 730,200 | 539,500 | −26% | 334 to 224 |
| Count over a user's 5,000 mails | 35.9 million | 35.0 million | −2% | 5,842 to 582 |
| Full-text search | 1,415,800 | 1,389,700 | −2% | 358 to 352 |
| Session lookup | 133,600 | 130,700 | −2% | 108 to 100 |
| Flag update by key | 75,200 | 75,500 | | 58 to 58 |

(These are counted through the benchmark's prepared statements, on the
data the load leaves, and are not comparable with the tables above,
which a probe of its own counted.)

The allocator's contention after writes went with the allocations.
With `strace -c -f` attached to the server only while the page ran on
four connections (24,000 pages), after the two upsert workloads of
eight connections: 1.1 to 1.6 `futex` calls per page before (three
runs), 0.53 to 0.73 after (two runs), as on a server that has only read
(0.46 to 0.50 before, 0.69 after, one or two runs each). With the
stack of each call (`strace -k`, 8,000 pages after the upserts), 1,900
of the 5,300 calls before were the allocator's locks, taken in growing
the rows' vectors, in making values and in dropping them; after, 7 of
3,200 were. The rest are the runtime's threads parking and waking.
Raising the allocator's per-thread caches (`GLIBC_TUNABLES=
glibc.malloc.tcache_count=32` to `128`) gave 0.54 to 0.70 calls per
page after: within the noise of the default, so nothing was changed in
how the allocator is set up. The server's CPU time per page on four
connections after the upserts (`/proc/<pid>/stat`, a machine shared
with other work, three runs each) was 121 to 168 µs before and 78 to
111 µs after; on one connection 95 to 124 µs before and 75 to 80 µs
after. Memory after a run of the reading workloads was 41.8 to 43.5 MB
before and 41.8 to 42.4 MB after.

What is left of the options:

| Option | What it changes | Expected effect | Cost |
|---|---|---|---|
| **Read a row's bytes where they lie** in their page, instead of copying them into the scan's buffer | The copy of each row; no allocation is left to save | A few percent of a page | Moderate: the row's lifetime runs through the executor, and the page must stay pinned while the row is read |
| **Encode the rows as they are read**, instead of making a value of each column, keeping them, encoding them and dropping them | Three of a page's four allocations per row, and the 46,000 instructions of dropping a page's values | Perhaps a sixth of a page | Large: the executor answers in values, which joins, sorting and the server's own callers all take |
| **A preview column** kept by the application | No large value is read | A fifth, with nothing to build | None in the server; a column to maintain |

### 2. Unlogged upserts from many connections (0.80×)

| Option | What it changes | Expected effect | Cost |
|---|---|---|---|
| **Keep volatile tables in memory only**: they are empty after a restart anyway | No page copies and no version per write; such a table could take a lock of its own and be written beside the database's writer | Probably past Postgres for this workload | Moderate; such a table would no longer roll back with a transaction or be read from a snapshot, which has to be acceptable for what is kept in it |
| **One version for a batch of jobs**: the thread that runs waiting writes back to back begins and commits once for all of them | About 4 µs of the 17 | About a fifth at eight connections, nothing at one | Small to moderate: a failed statement must undo only itself |

A prepared form of the request, which was a third option here, is done:
an upsert is 52,600 instructions in the server where it was 67,100 (see
"What a request costs").

One version for a batch of jobs was built and measured, and not kept.
On four cores with nothing else running it made no difference to the
unlogged upserts that three runs of each could show, and with the
server on one CPU they ran at 26,216 a second in the one run taken,
against 34,784 and 38,282 without it.

### 3. The bulk load (0.73×)

Building and merging full-text segments was two thirds of the single
writer's time, most of it small allocations: a copy of every word of
every pending row, a list per word, a buffer of a kilobyte per word. A
segment is now written by merging the rows' stored words as they lie,
segments whose rows are all alive are merged by joining their lists as
stored, and the tree builder fills pages in place. The load went from 6
statements a second to 10.

Since then, three things were done:

- **Text is cut into words before the turn**, on the connection's own
  thread (`session/load.rs`), into terms sorted and packed in one
  buffer, and a row's words are kept in the form the index stores them.
  The words are used only for a row whose text is the very text they
  were cut from.
- **Segments are merged beside the writer**, by a thread of the
  engine's, and put in place under the write lock only if the segments
  read are as they were. A writer still merges a mostly dead segment,
  and the cheapest run once 40 segments have gathered.
- **Large requests share 4 MB of memory** to be decoded and answered
  in, taken once a request's bytes have all come, and what each held is
  given back to the system as it is answered (`session/budget.rs`).

Counted by `valgrind --tool=callgrind` over a tenth of the load
(`BENCH_LOAD_PART=10`: 40 statements of 250 mails), in instructions of
the whole server, and of the statements' work under the turn to write:

| | whole server | under the turn |
|---|---:|---:|
| Before | 31.7 billion | 30.7 billion |
| Words cut before the turn | 24.7 billion | 18.2 billion |
| And segments merged beside the writer | 22.7 billion | 11.3 billion |
| And the memory budget | 22.5 billion | 10.6 billion |

A row's words cost 12.7 billion before, counted in a table of terms,
and 6.7 billion now, sorted and packed; 5.4 billion of that is spent
beside the turn. Merging beside the writer took 5.0 to 5.5 billion out
of the turn. Under `valgrind` the threads of the process run one at a
time, so the merging thread falls behind, and writers still merged 3.5
billion themselves past 40 segments; with the threads on cores of their
own it should fall behind less (inference, not measured). So the
writer's work for a statement went from 0.77 to 0.26 billion
instructions.

The most memory the server held during the whole bulk load (`VmHWM`,
with the default 32 MB cache): 150 to 171 MB before (six runs), 177 to
218 MB with words cut before the turn (three runs: four connections cut
at once, and hold what they cut), 153 to 190 MB with segments merged
beside as well (six runs), and 112 to 125 MB with the budget (six runs).
With the budget and a trim once a second instead of five times, it was
144 to 159 MB (three runs). The share was first taken before a request's
bytes were read, so that a fourth connection waited with its statement
still in its socket; but then a client that announced a large frame and
sent it slowly, or not at all, held the budget meanwhile, and every
other connection's large request waited for it. The share is now taken
once the bytes have come, before they are decoded: the bytes of a
request waiting for the budget are in memory, as they were before there
was one, and what the budget bounds is the decoding, the cutting into
words and the wait for the turn. Measured again, alternating the two
builds on the same machine (six runs each), the peak was 113 to 124 MB
with the share taken first and 117 to 130 MB with it taken after the
bytes; the 130 MB run is the only one over 125.

On this machine, shared with other work, the load ran at a median of
7.3 statements a second before and 9.1 after, in runs that moved
between 5.6 and 8.9 before and 5.5 and 14.0 after; those rates say
little. The server's CPU time for the load was 47 to 56 s before and 43
to 55 s after; the trims take part of what was saved (40 to 46 s
without the budget).

What the peak was made of was then measured, with a counter of the
bytes in use in the server's allocator, the C library's own account of
its pools (`mallinfo2`, `malloc_info`) and the process's resident
memory, sampled every 20 ms during the load (five runs). At its
highest the process held 113 to 125 MB, of which 43 to 53 MB was in
use: about 35 MB of pages (private, committed and cached; the cache was
not full), 3 to 4 MB of words cut ahead, and a few megabytes of decoded
statements and log records. The C library's pools spanned 134 to 153
MB, with 80 to 97 MB of it free, in chunks of up to 5 MB in the pools
of the threads that had run statements. Between trims the
resident memory climbed by 30 MB in a fifth of a second as writes took
that free memory again, and fell back at the next trim. Free chunks
that large are a statement's memory, freed and joined together, which
the pool cannot give back because pages still in use lie beyond them:
a page is allocated by the thread that reads or writes it, among the
statement's short-lived memory, and then stays in the cache. With the
pools limited to one, the peak was 73 MB, but the load ran slower and
reads on several connections run at half speed (above); with two, 97
to 102 MB.

So pages are now taken from memory the server maps for them alone
(`server/src/memory/pages.rs`): slots of a page's size, and a stack of
the free ones, with a slot freed taken again before more is mapped, and
the free ones beyond 4 MB given back to the system when the server
trims. Over ten runs of the load each, alternating the two builds on
this machine while it was shared:

| | Most memory held (`VmHWM`) | Server CPU for the load |
|---|---|---|
| Before | 111.6, 113.9, 116.1, 118.5, 121.3, 124.4, 124.7, 125.1, 126.7, 131.4 MB | 37.1 to 39.0 s |
| Pages kept apart | 81.2, 81.3, 82.1, 82.3, 83.1, 83.7, 83.9, 84.8, 85.1, 87.3 MB | 34.6 to 36.6 s |

At the peak (measured as before, in other runs), the pages' memory was
47 to 49 MB, about 35 MB of it in use, and the C library's pools spanned
36 to 42 MB, 13 to 15 MB of it in use. On four cores the library makes
eight pools rather than the six it makes on the three cores these runs
had; with eight, five runs held 82.1 to 87.3 MB. The peak no longer
rests on the trims made as large requests are answered: without them it
was 94 to 96 MB with six pools and 102 MB with eight (two runs each).
The load's statements a second moved between 6.8 and 14.8 in both builds
with the machine's other work, and say nothing either way.

Merging beside the writer leaves the data file larger. Stopped as soon
as the load was over, the server's file held 803 MB: 83,729 pages in
use and 14,316 free, where it held 665 MB, 73,968 in use and 7,221
free (`database check`). The pages in use over those were full-text
segments not yet merged, 29 in the index against 8: the merging thread
takes the cheapest run that is due first, so the large runs wait while
the load goes on, and the stop gave up the merge under way. An engine
now looks for due segments when it opens a database. Started again on
that file, it made 7 merges, and then held 73,960 pages in use, as many
as before, in a file of 900 MB with 35,881 pages free.

The rest is free pages, which later writes take before they grow the
file. A merge writes its tree before the segments it replaces are
freed, and it holds the version it reads while it runs, so that no page
freed meanwhile is given out again. Loading the same 100,000 mails
twice into one database through the engine (one writer at a time, no
server), the file grew by 1,549 MB and then by 251 MB, where before it
grew by 598 MB and then by 612 MB: 1,800 MB and 1,210 MB in all, with
83,388 and 11,780 pages free.

| What is left | What it changes | Expected effect | Cost |
|---|---|---|---|
| **Build indexes after loading**, for `restore`: load the rows, then write each index bottom-up from sorted entries with the tree `Builder` | A restore pays for neither pending rows nor merges | Several times faster restores; nothing for ordinary inserts | Moderate; not begun |
| **Cut words ahead inside transactions** | Only a large insert that is its own transaction is cut ahead now | The same for loads made in transactions | Small |
| **Hold only what a merge reads**: keep the pages of the segments being merged from being given out again, not every page freed meanwhile | Writers reuse freed pages while a merge runs | Fewer free pages after a load (how many is not measured) | Moderate: the store keeps whole versions, not sets of pages |
| **Fewer merges dropped**: a writer that merges past 40 segments changes the segments a merge beside it is reading | In the engine-only loads above, 4 of 14 and 10 of 30 merges were dropped and their trees freed | Less work, fewer free pages | Small to moderate: the writer could merge only segments newer than those being merged |
| **Trim less, at less cost**: return only the pools the large requests used | The CPU time the trims take | A few seconds of the load's CPU | Small; the C library trims all pools at once |
| **Fewer pools for the threads that run statements**: run large statements on a few threads of their own | The 20 to 30 MB of free memory the C library's pools keep after statements | Most of that | Moderate: a statement would change threads, which a small one should not |

### 4. Transactions of several requests (0.91×)

Three of the four options that stood here are done (see "What a
request costs"):

- **`begin` travels with the first statement**: six round trips where
  there were seven. If the begin fails the server leaves the connection
  with a dead transaction, so that the statements meant for it cannot
  run outside one.
- **A batch**: one round trip, and nothing to run twice. For the
  contended workload it is more than that: a batch never conflicts,
  because it is the writer while it runs, so eight connections crediting
  one account go as fast as eight crediting different ones.
- **Straight to the write lock after one conflict, where conflicts are
  the rule.** `optimistic_runs` sets how many runs beside other writers
  a transaction gets (2 unless set). And without being told, a client
  counts how its transactions' first runs end: while more than a third
  of them conflict, one that conflicts is not run beside the others
  again, where it would mostly conflict again, but as the only writer.
  In the workload where every transfer credits the same account that
  halves the conflicts (one per transaction, not two); where conflicts
  are rare nothing changes.

| Option | What it changes | Expected effect | Cost |
|---|---|---|---|
| **Wait instead of running again**, for rows that have just conflicted: a transaction that is about to read such a row waits for the one that holds it | Contended transactions queue for the row, as in Postgres, without holding up the writers of other rows | The runs that conflict; and transactions on other rows no longer wait behind the contended ones | Large: this is row locking, with its waits and its deadlocks to time out |

### 5. Point lookups and durable inserts (0.85× to 1.06×)

Within a tenth, sometimes ahead. A lookup's cost was mostly outside the
engine: decoding the request into a query value and encoding the rows.
A prepared statement now skips the first (see "What a request costs");
what is left outside the engine is encoding the rows and the trip
through the network stack, which a client on the server's own host
shortens with the Unix socket. A durable insert on one
connection is the disk's sync and little else on both servers.

## The SQLite family

`bench/` runs six of the workloads against embedded SQLite, rqlite and
libSQL's server as well, and every workload against this database held
in the benchmark's own process, as embedded SQLite is (`--only
embedded`: see "Beside embedded SQLite", below): the session lookup on 1 and 16 connections, the
durable insert on 1 and 16, and the two transfers. The data and the row
picks are those of the other targets (20 users, 20,000 sessions, 1,000
accounts; the same `mix`, `token` and `user_id`). The other workloads
are not run against them: the mails and their search were not set up
three more ways.

How each is run, and what that does to a comparison:

- **Embedded SQLite** (`--only sqlite`; `rusqlite` 0.32 with the SQLite
  it bundles) is opened in the benchmark's own process: no server and
  no socket, so a read costs no round trip at all, and it has no
  process whose memory and CPU could be measured apart. WAL mode with
  `synchronous=FULL`, so that every commit is synced before it returns
  (and `fullfsync=ON`, which on macOS makes that the sync this server
  makes, and elsewhere changes nothing). Statements are prepared once
  per connection; a writing transaction begins with `BEGIN IMMEDIATE`.
  A worker is a thread. Readers get a connection each. Writers are
  measured two ways, a column each:
  - **one write connection** behind a lock, which is how an application
    usually runs embedded SQLite from many threads;
  - **a connection each**, with a busy timeout of 10 s. Writers then
    wait for each other inside SQLite, and one that waits out the
    timeout gives up; the report counts those. This column runs a
    quarter of each workload's operations, because on a disk with a
    slow sync it takes minutes over them, and only the workloads where
    several connections write.
- **rqlite** (`--only rqlite`) is one node, `rqlited -node-id 1`, with
  its defaults: every write is an entry in its Raft log, which is
  synced before the answer, while its SQLite file is written with
  `synchronous=OFF`, and foreign keys are not enforced. Reads ask with
  `level=none`: the node answers from its own state without asking
  whether it still leads, as every other target answers. rqlite has no
  transaction that spans requests, so its transfer is sent whole as one
  request, with the balance check folded into the first `UPDATE`: one
  round trip, where this server's transfer is seven and has its
  statements run twice. That is the batch request listed under 4 above.
- **libSQL's server** (`--only libsql`) is `sqld -d <dir>`, asked
  through Hrana over HTTP. Its transfer is an interactive transaction
  in two requests: `BEGIN IMMEDIATE` and the reads, then the writes and
  `COMMIT`. When the comparison was first made (version 0.24.32) it ran
  SQLite with `synchronous=NORMAL` and refused `PRAGMA synchronous`
  from clients: a commit was then not synced on its own, and its
  durable insert is not the same work as the others'.

Both servers are reached over HTTP with JSON, on one connection kept
open per worker. Keys that are bytes elsewhere travel as hex text,
because rqlite's JSON parameters carry no bytes. A request that gets no
answer within `BENCH_HTTP_TIMEOUT` seconds (120) ends that target's run:
the report says which workload did not complete, and keeps what came
before.

The embedded SQLite and rqlite targets have been run from this
repository, on Linux (rqlite 10.7.4). The Linux results recorded below
are embedded SQLite's; rqlite's are recorded only on macOS. The libSQL target has not: it was
written from the program the comparison was first made with, and only
its requests have been tested, not their answers from a real `sqld`.

### Beside embedded SQLite: what was measured first

Embedded SQLite is the member of the family this server was furthest
behind, and the one an application chooses between: a library in its
own process, or a server. The six workloads, this server over TCP
beside SQLite in the benchmark's process, on the 4-core machine with
the client on the server's cores. Operations a second, the median of
three runs of this server and five of SQLite, taken on the tree as it
was before any of what follows:

| Workload | this server | SQLite, one write connection | a connection each | this ÷ SQLite |
|---|---:|---:|---:|---:|
| session lookup with user (1 connection) | 21,137 | 275,088 | | 0.08× |
| session lookup with user (16 connections) | 87,817 | 130,264 | | 0.67× |
| durable insert (1 connection) | 5,586 | 5,276 | | 1.06× |
| durable insert (16 connections) | 28,511 | 6,799 | 2,174 | 4.2× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 7,640 | 6,008 | 1,789 | 1.27× |
| transfer transaction, all into one account (8 connections) | 1,581 | 6,254 | 2,032 | 0.25× |

Ahead where commits share a sync, which SQLite's one writer cannot do;
level on a lone insert, which is the disk's sync on both; and far
behind on a lookup and on transactions that queue for one row.

### Where the time went

**A lookup is the way to the server, not the server.** The benchmark's
session lookup (an index entry, its row, the user's row) was run in a
loop on the engine alone, in one process, with nothing between: 2.0 to
2.5 µs each, 400,000 to 500,000 a second on one thread, against
SQLite's 3.5 µs. The same lookup through the server took 44 µs from the
client's call to its return. So nineteen parts in twenty of a lookup
were spent between the two processes: the request encoded and written,
the server's thread woken to read and decode it, the answer encoded and
written, the client's thread woken to read that. Not in the network
stack: through the Unix socket (`BENCH_SOCKET=1`) the lookup took 45 µs,
as over TCP, on this Linux. What costs is two processes taking turns,
each asleep while the other works. A durable insert told the same: 121
µs at the median on the engine alone, 171 through the server, 159 in
SQLite. No socket closes a gap of that kind, and no work on the engine
could: it was already the faster of the two.

**Readers were in each other's way.** On the engine alone, lookups a
second from several threads (the machine runs plain computation 3.6
times as fast on four threads as on one):

| Threads | 1 | 2 | 4 | 8 | 16 |
|---|---:|---:|---:|---:|---:|
| As it was | 437,000-502,000 | 418,000 | 537,000 | 556,000 | 547,000 |
| A reader's hold and its version taken without locks | 380,000-427,000 | 398,000 | 550,000 | 537,000 | 612,000 |
| And the pages a thread read last kept by it | 408,000-455,000 | 553,000 | 901,000 | 946,000 | 979,000 |
| And tables lent, hits not counted, the version and the database not shared | 469,000 | 568,000-692,000 | 831,000-1,008,000 | 963,000-1,094,000 | 1,007,000-1,107,000 |
| The same, with every page of the lookup kept (four rows a thread) | 551,000 | 789,000 | 1,587,000 | | |

Two threads together read fewer rows than one. "Readers never wait"
was true of the design and not of the code: every read took three
locks that every other read took (for the published version, for its
hold on it, and to let go of the hold). Taking those away changed
little, and that is the finding: what was left were no locks at all but
writes to memory every thread writes to. A page found in the shared
cache cost its reader five such writes (the lock of that part of the
cache taken and let go, a count of the hit, a share in the page taken
and given back), and so did a table found in the catalog, the version,
and the database itself; a lookup made some thirty-five of them, to the
same few cache lines from every thread, and each moves the line from
one processor to the next. What is left in the fourth row is the leaves
of trees larger than a thread keeps: found in the shared cache, with
its lock and a share in the page. The last row is what the same code
does when none are.

**Transactions that queue for one row took their turn twice.** A
transfer first ran beside the others, found at its commit that the
account had changed, had its statements run again by the server while
holding the turn, to no end, and then ran a third time as the only
writer. And as the only writer it waits, with the turn held, for the
sync of the transaction before it, since it shows its owner what it
reads: one sync apiece, and six round trips inside the turn.

### What changed

- **Readers share nothing they write to** (`DESIGN.md`, "Pages" and
  "Transactions"). A reader says which version it holds in a slot of
  its own, without a lock (`Store::pin`); a thread keeps the version
  and the pages it read last (`near.rs`); a table is lent to a query
  and not shared with it; hits in the cache are not counted; a query
  on its own does not take a share in the database
  (`Database::query_once`). A connection no longer asks the engine,
  under the lock on its list of databases, whether its database is
  still the one of that name, for every statement.
- **The server can be held instead of connected to** (`Embedded`,
  `DESIGN.md`, "In the application's own process"): the directory
  opened in the application's process, and a `Client` of it that is the
  client applications already have. A request is a call into the
  session a connection would have had; a query on its own is answered
  on the calling thread. This is what closes the gap above: it is the
  gap.
- **A client that sees mostly conflicts stops running into them.**
  While more than a third of its transactions conflict on their first
  run, one in eight is still run beside the others, to notice when
  that is over, and the rest take the write lock from the start. The
  wasted run cost its statements twice, the second time under the turn.
- **Serial transactions** (`Client::serial`), where the database is
  held in the process: the only writer while it runs, on the newest
  commit whether or not that is on disk, with nothing told to the
  caller until all of it is. Asked for by name; `transaction` and
  `exclusive` mean what they meant.

### Where it stands beside SQLite

`--only ours,embedded,sqlite` on the same machine: this server over
TCP, this database held in the benchmark's process, and SQLite in the
benchmark's process. Operations a second: the median of five runs, and
their range for the two that are compared.

| Workload | this, server | this, embedded | | SQLite, one write connection | | a connection each | embedded ÷ SQLite |
|---|---:|---:|---|---:|---|---:|---:|
| session lookup with user (1 connection) | 21,379 | 342,384 | 277,814-414,414 | 275,088 | 255,494-285,782 | | 1.24× |
| session lookup with user (16 connections) | 92,236 | 648,992 | 568,942-760,759 | 130,264 | 129,260-141,604 | | 5.0× |
| durable insert (1 connection) | 5,855 | 7,808 | 7,115-8,919 | 5,276 | 4,937-6,270 | | 1.48× |
| durable insert (16 connections) | 29,478 | 35,865 | 34,985-37,153 | 6,799 | 6,750-7,075 | 2,174 | 5.3× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 7,346 | 16,649 | 14,528-17,669 | 6,008 | 5,912-6,945 | 1,789 | 2.8× |
| transfer transaction, all into one account (8 connections) | 1,886 | 5,077 | 5,014-5,451 | 6,254 | 5,378-6,934 | 2,032 | 0.81× |
| the same as a serial transaction | 2,080 | 18,401 | 17,065-19,013 | (6,254) | | | 2.9× |
| transfer sent whole, as one request (8 connections) | 16,797 | 21,415 | | | | | |
| transfer sent whole, all into one account (8 connections) | 16,760 | 19,696 | | | | | |

Median latencies of the embedded database: 2 µs for a lookup from one
task (SQLite: 3 µs) and 4 to 5 µs from sixteen (26 to 50 µs), 95 to 129
µs for a durable insert (142 to 165 µs).

What to read these with:

- **The single-thread lookup is ahead by a quarter, and the ranges
  touch**: the slowest of five runs here is slower than the fastest of
  SQLite's. Both are a few microseconds of one thread's work. With
  several threads SQLite's readers wait on each other and these do not.
- **A lone durable insert is the disk's sync and little else on both.**
  What is ahead here is the little else, and that syncs of a log
  written in place took less than SQLite's on this disk; how long a
  sync takes moved by a third between runs.
- **Transactions that queue for one row are behind SQLite, by a fifth,
  when they are run as `transaction` runs them**, and that is the one
  workload where it is. Each such transaction must read what the one
  before it wrote, and may show its owner only what is on disk: so each
  waits for the sync before it, here as in SQLite (and as in Postgres),
  and the two differ by what a transaction costs beside that sync,
  which is more here: about 45 µs for the five statements through a
  session, by what a transfer's median on one connection is over an
  insert's (an inference from the benchmark's own figures, not a
  profile). It is not a limit the embedding
  removes: the disk sets it. `serial` is what does, by a different
  promise to the closure (above), and under it the transactions share
  syncs: three times SQLite. Which of the two an application's
  transactions should be is the application's to say; nothing here
  chooses `serial` for it.
- **The server is where it was**, within its runs: the same engine was
  already most of what it did per request, and the way to it is what
  it is. Its transactions that queue for one row gained a fifth from
  the wasted run not made (1,581 to 1,886 a second).
- **SQLite's files are smaller**: 4.0 MB against 6.8 MB for these
  tables, after a checkpoint.

The other workloads have no SQLite beside them (see the top of this
section), and the embedded database runs them all. Two runs of every
workload, this database both ways (ranges; the server as it was before,
in two runs of its own, in brackets):

| Workload | this, server | this, embedded |
|---|---:|---:|
| bulk load, statements | 20-21 (21) | 22 |
| rate-limit upsert, durable (8 connections) | 20,331-21,071 (21,797-22,314) | 27,506-27,543 |
| rate-limit upsert, unlogged (8 connections) | 50,066-52,877 (52,277-54,525) | 77,282-79,414 |
| mailbox page: newest 50 of 5,000 (4 connections) | 13,668-16,300 (15,339-16,203) | 48,144-50,228 |
| flag update by key (4 connections) | 9,783-10,938 (11,728-12,087) | 13,751-13,969 |
| count unread of a user's 5,000 mails (4 connections) | 446-451 (436-452) | 564-569 |
| full-text search, top 20 (4 connections) | 6,276-6,352 (6,187-7,078) | 4,025-4,211 |
| transfer sent whole, all into one account (8 connections) | 8,580-8,784 (17,774-18,109) | 20,803-23,389 |

Two rows of that table are about when merging ran, not about what was
measured. The full-text index is merged after the load by a thread
that gives way to requests and is made urgent again by a search that
meets segments due ("One CPU: the window after the bulk load"); while
a merge runs, pages freed by commits are not given out again. The
embedded run reaches the search sooner, with more segments still to
merge, and its search is slower for it: run straight after the load,
both ways, the search was 3,903 a second embedded and 2,987 through
the server. And the server's last transfer workload fell inside the
merging that the search set off, in both runs after the change and in
neither before, because the workload before it now ends sooner: on the
same data once merged it ran at 16,732 to 17,380 a second (three runs)
beside 18,559 and 18,635 with the server as it was. The flag update's
tenth was not looked into further: its runs are two each.

### What it cost, and what is left

| | before | now |
|---|---:|---:|
| The `database` binary, bytes | 4,010,944 | 4,218,560 |
| Server memory when idle | 4.0-4.1 MB | 4.4-4.5 MB |
| Server memory after a whole run | 53.4-55.0 MB | 52.7-56.2 MB |
| Most memory the server held in a whole run | 87.9 MB | 91.6-91.7 MB |
| Server CPU for a whole run | 54.2-54.5 s | 54.1-56.0 s |

The binary is 208 kB larger. Sixty of that is the embedded mode, which
the server's own binary carries without using; the rest is spread over
it in what the compiler made of the changed code, and was not all
traced (holding blocking work behind a pointer, where each piece was
compiled once for each of two ways to run it, took back 54 kB). A
thread keeps up to thirty-two pages of its own, a quarter of a megabyte
at most, outside the cache's budget; a store's sixty-four slots are 4
kB.

| What is left | What it changes | Expected effect | Cost |
|---|---|---|---|
| **A lock for the shared cache that readers do not write to**: readers announce themselves in slots of their own, as they do their version, and whoever changes a part of the cache waits for them | The last writes a lookup makes to shared memory: the cache's lock and the page's count, for each leaf | Four threads at 1.6 million lookups a second where they are at 1.0, by the table above | Moderate, and unsafe code: a page must not be freed under a reader that holds no share in it |
| **A transaction's statements, cheaper**: about 45 µs for a transfer's five, of which the answers' digests, the catalog copied at each begin and a boxed future per statement are known parts | What a queued transaction adds to its sync | Queued `transaction`s level with SQLite or past it; `serial` and the batch faster in proportion | Not profiled yet |
| **A prepared statement run without sharing it**: `Prepared::run` takes a share in the statement for every call | Two writes to shared memory per request | A few percent of a lookup from several threads | Small |
| **`serial` over a connection** | A fourth kind of transaction on the wire | Queued transactions of a server's clients stop waiting for a sync with the turn held: they would still make six round trips inside it | The protocol's version, and the two other clients |
| **A client that does not need a runtime** | The embedded client is the asynchronous one, on Tokio | An application without one could call it | Moderate: the session is written on the runtime's tasks |

### On macOS: the server beside SQLite and rqlite

Measured on 2026-11-29, before the changes under "What changed" above:
the readers' shared writes and the embedded mode. So this server is
reached over TCP here, as rqlite is, and its lookups are what they were
then.

Measured on 2026-11-29 on a Mac mini (Intel i7-4578U, 2 cores and 4
threads, macOS 12, its internal SSD). Every target syncs a commit with
`F_FULLFSYNC`, about 11 ms here: this server through Rust's
`sync_data`, embedded SQLite with `fullfsync=ON`, rqlite 10.7.4 through
Go's `Sync`, and Postgres 16 with `wal_sync_method=fsync_writethrough`,
which the benchmark sets on macOS. So the durable rates are bound by
the disk, and far lower than on Linux; the ratios are what carry over.
The targets ran one after another and in turn, never at once: three
rounds of the SQLite family, and six of the durable inserts against
Postgres. The ranges are over the rounds, and the ratios are of the
medians. Embedded SQLite's figures are its one-write-connection column,
its faster one.

| Workload | this, per second | embedded SQLite | rqlite | this ÷ SQLite | this ÷ rqlite |
|---|---:|---:|---:|---:|---:|
| session lookup with user (1 connection) | 18,448-19,212 | 143,642-144,543 | 3,643-3,684 | 0.13× | 5.15× |
| session lookup with user (16 connections) | 33,232-48,164 | 98,746-112,548 | 9,303-9,483 | 0.47× | 5.12× |
| durable insert (1 connection) | 72.4-77.1 | 68.0-78.8 | 30.3-31.9 | 0.93× | 2.33× |
| durable insert (16 connections) | 589-611 | 75.3-79.1 | 208-212 | 7.57× | 2.81× |
| transfer transaction (8 connections) | 296-300 | 77.2-79.3 | 104-108 | 3.84× | 2.78× |
| transfer transaction, all into one account (8 connections) | 67.6-68.8 | 76.8-79.0 | 106-109 | 0.89× | 0.64× |
| transfer sent whole, all into one account (8 connections) | 280-319 | 76.8-79.0 (the row above) | 106-109 (the row above) | 3.87× | 2.77× |

| Against Postgres 16 | this, per second | Postgres 16 | this ÷ Postgres |
|---|---:|---:|---:|
| durable insert (1 connection) | 74.7-77.8 | 72.9-75.0 | 1.05× |
| durable insert (16 connections) | 612-628 | 583-622 | 1.01× |

- **Reads:** embedded SQLite answers in the caller's own process, in 6
  µs; no server reached over a socket comes near. Against rqlite, a
  server reached over HTTP, this one answers five times as fast.
- **Durable writes from one connection** are level with embedded
  SQLite and with Postgres: each waits for one sync of about 11 ms.
  rqlite's take 33 ms at the median, and this server is 2.33× as fast.
- **Durable writes from many connections:** commits share a sync here.
  SQLite takes them one at a time, 78 a second through one shared write
  connection; with a connection each, 52 to 59 of 4,000 inserts gave up
  after waiting 10 s for another's lock.
- **The contended transfer** is the one workload behind both. Sent as an
  interactive transaction of seven round trips, it conflicts and runs
  again here, where SQLite runs one writer at a time and rqlite receives
  it whole as one request. Sent whole here too, it runs at 299 a second:
  the last row, measured against each target's fastest way of doing
  that transfer (the row above).
- **The durable inserts against Postgres** are level, as on Linux. The
  runs of both servers spread by 3 to 6% here, so the wider spread of
  this server's Linux runs in "Where it stands" is not seen on this
  disk.
- **Memory and CPU are not reported on macOS**: the benchmark reads them
  from `/proc`, and prints zeros where it cannot.

## At the small end, and the large

Where CPU per request decides throughput, on one vCPU with a small
memory limit, the benchmark can put each server it starts under those
limits (Linux only):

```sh
BENCH_SERVER_CPUS=1 BENCH_SERVER_MEMORY_MB=256 ./target/release/bench
```

- `BENCH_SERVER_CPUS=n` pins each server, with `taskset`, to the first
  `n` CPUs the benchmark may use, and moves the benchmark's own client
  to the others, so that the client's work is not taken out of the
  server's share. (An ordinary run has both on the same cores.)
- `BENCH_SERVER_MEMORY_MB=m` starts each server in a memory cgroup of
  its own, with that limit and no swap (`memory.max` on cgroup v2,
  `memory.limit_in_bytes` on v1), and removes it afterwards. That is
  what a container's memory limit is: the server's own memory and the
  file cache of its files both count, the kernel drops cache to stay
  under, and a server whose own memory goes over is killed. The report
  says so if it happens. Making a cgroup takes root on the host, or a
  container that may write to its cgroups. Where none can be made, the
  run says that the limit is **not enforced** and goes on without it.
- The report's **most memory held during the run** is the server's own
  high-water mark (`VmHWM`) for a server that is one process, and for
  Postgres the largest of two samples a second of all its processes,
  shared pages counted once. With no enforced limit it is the figure to
  read against the limit.

Embedded SQLite runs inside the benchmark, on the client's CPUs and
under no memory limit.

The large end needs nothing set: run it on a machine with 16 cores or
more. `BENCH_SERVER_CPUS=16` there keeps the client off the server's
cores. One writer per database is expected to cost more there on the
workloads that write.

### One CPU: commits that share syncs

On one CPU the server's pool has one thread. A commit that syncs the log
on that thread holds up every other connection while it does: none of
their requests is read and none of their records is written. Synced
there, 16 connections making durable inserts took one sync per commit
(16,056 `fdatasync` calls for 16,000 commits, counted with
`strace -c -f`) and reached about 4,200 a second against Postgres'
12,500, though the server used a fraction of its CPU. So the commit that
syncs first hands the thread's other connections to another thread
before it syncs (see "The server" in `DESIGN.md`). Without that and with
it, measured on a shared machine with the server on CPU 0 and the client
on the other three, each figure from `BENCH_DETAILS=1` (syncs) and
`/proc` (CPU time and context switches of all the server's threads), on
a fresh database:

| `BENCH_SERVER_CPUS=1` | synced on the thread | handed over |
|---|---:|---:|
| durable insert, 16 connections | 3,500-5,900/s | 22,800-30,600/s |
| syncs of the log, 16,000 inserts on 16 connections | 16,056 (`strace`) | 3,440-3,550, with 2,000 lone inserts, a sync each |
| server CPU per insert, 16 connections | 57-63 µs | 27-32 µs |
| context switches per insert, 16 connections | 2.0-2.1 | 0.7-1.0 |
| durable insert, 1 connection: p50 (four runs of 20,000) | 184-245 µs | 192-235 µs |
| CPU per insert, 1 connection (the same runs) | 69-87 µs | 69-84 µs |
| context switches per insert, 1 connection | 3.1 | 4.1 |

A lone commit pays one more context switch, made while the disk works,
and no measurable time. Against Postgres in the same runs (two runs, on
a database without the bulk load before it), the one-CPU workloads that
were behind are ahead: durable inserts on 16 connections 2.0-2.3×,
durable upserts 1.5-2.1×, the transfer transaction 1.9-2.0×, the
transfer sent whole 2.4-2.6×, a durable insert on one connection
1.1-1.3×, a session lookup on one connection 0.95-1.01×. On four cores
nothing is handed over: context switches per request are the same with
the change and without, and a lone durable insert takes the same 62,000 instructions
in the server (callgrind, the difference between runs of 2,000 and
10,000 inserts).

### One CPU: the window after the bulk load

The bulk load leaves full-text segments due: on one CPU the index stood
at 32 to 40 segments when the load ended (writers had merged 420 to 470
runs themselves at the limit of 40, and the merging thread 65 to 95,
with 135 to 160 of its merges dropped). The engine's thread then merged
them down to 8, for 6 to 7 seconds at 40 to 45% of the CPU, which is the
window the session lookups and durable inserts run in. Two things in it
slowed them, measured with the server on CPU 0 and the client on CPUs 1
and 2, from `/proc/<pid>/task/*/schedstat`, `/proc/diskstats` and
`database stats` sampled five times a second:

- **The CPU.** The request threads spent 310 to 370 ms of each second
  waiting for it while the merges ran, and 1 to 2 ms on the same
  database once merged.
- **The disk, and the version a merge holds.** The merges read 25 to 80
  MB/s and wrote 25 to 170 MB/s. And a merge holds the version it reads,
  so that no page freed while it runs is given out again: durable
  inserts beside it took new pages from the end of the file, which grew
  by 27,000 pages in the 1.4 s of 16-connection inserts. With the
  merging thread kept from merging after the load, those inserts ran at
  21,800 a second against 7,600 to 10,300.

So merging gives way when it is only tidying up (see "Full-text
indexes" in `DESIGN.md`): after a merge that held up the server's other
threads, while no writer is making segments due and no search is
meeting them, the thread pauses before the next merge for nineteen
times what the merge cost, until the server goes quiet. Two shapes were
tried first and dropped. Pausing in small steps inside a merge kept the
version held for twenty times as long, and the durable inserts beside it
grew the file by 15,000 to 20,000 pages a second and ran no faster. And
judging contention by the merging thread's own wait for the CPU missed
it on several cores: there, requests waited 1,200 ms a second in all
while the thread itself waited 18 ms, so the wait is read for all the
other threads of the process.

The load and the four workloads after it, three runs of each build
interleaved on the shared machine (rates, ops/s):

| `BENCH_SERVER_CPUS=1 BENCH_SERVER_MEMORY_MB=256` | merging as before | giving way |
|---|---:|---:|
| bulk load (statements/s) | 7.4-7.5 | 7.2-7.4 |
| session lookup, 1 connection | 10,751-12,198 | 15,781-17,303 |
| session lookup, 16 connections | 28,325-33,833 | 36,251-49,125 |
| durable insert, 1 connection | 1,390-1,624 | 1,862-3,073 |
| durable insert, 16 connections | 7,902-9,400 | 17,390-22,656 |
| request threads' wait for the CPU, session lookups on 1 connection | 313-355 ms/s | 4-102 ms/s |
| merging thread's CPU time in the 7 s after the load | 2.3-2.7 s | 0.2-0.4 s |

An earlier set of three runs each, of a first version of the same rule,
gave the same picture, with loads of 7.4-7.7 statements a second before
and 7.8-8.0 after. Against Postgres in the same runs, in four runs with
the rule: session lookup on one connection 1.14-1.72×, durable insert on
one connection 1.37-1.96×, on 16 connections 1.28-2.06×; in two runs
without it 0.76-0.96×, 0.86-0.95× and 0.56-0.69×. Durable
inserts move most with the shared disk.

What it costs is the backlog, which waits. In the benchmark's full order
on one CPU the next search finds 23 to 32 segments where it found 8, and
pays for the merges: a search that meets segments due makes merging
urgent again, and the backlog was merged during the search, at 444 and
507 searches a second against 1,152 and 1,267 (two runs each). On three
CPUs shared by the server and the client (`taskset -c 0-2`, no limits)
nothing changed that the noise shows: the load at 14.5-15.5 statements a
second against 14.6-14.9, the index merged down to 8 before the search
in every run, and the search at 3,020-4,347 against 2,875-4,413 a second.
With nothing else running, three runs of each build with the server
alone, on one CPU under 256 MB, gave the same picture as the table
above, with the rule and then without it: session lookups on one
connection at 15,628-16,767 a second against 10,608-11,472, durable
inserts on one connection at 2,559-3,783 against 1,288-1,644 and on 16
at 19,698-26,348 against 8,126-20,810, and the search at 431-467
against 1,071-1,326. On four cores, six runs of each, no workload was
apart by more than its own spread.
There the merging thread did work beside the durable inserts on one
connection in 7 of 12 sampled runs with the rule, which use too little
CPU to keep the server from counting as quiet, and in none of 12
without; the inserts ran at 2,120-4,539 a second with it and at
1,857-4,016 without.
Running the merging thread at the lowest priority (`nice` 19) instead was
tried before: it starved the merges during the load itself (1-2 merges
beside the writers instead of 67-70) and slowed the load to 6.8-7.0
statements a second.

## What keeping the log costs

A server started with `DATABASE_ARCHIVE` copies each log file to the
archive before a checkpoint removes it (`OPERATIONS.md`, "Restoring to
a moment"). What that costs the server was counted on durable inserts
from one connection, each its own commit, of a row like the
benchmark's event: the instructions the server executes, under
callgrind, as the difference between a run of 3,000 inserts and one of
1,000, divided by 2,000; and its syncs, under `strace`, over 5,000.

| Per durable insert | Before the archive existed | Without an archive | With one |
|---|---:|---:|---:|
| Instructions in the server | 47,820 | 47,900 | 49,220 |
| Syncs of the log | 1 | 1 | 1 |
| Bytes of log | 71 | 71 | 80 |

| Over 5,000 inserts and a clean stop | | | |
|---|---:|---:|---:|
| `fdatasync` and `fsync` calls | 5,013 | 5,013 | 5,019 |
| Memory held at the end | 6.3 MB | 6.3 MB | 6.2 MB |
| Seconds | 3.7 | 3.6 | 3.7 |

| The server at rest | Before the archive existed | With this, no archive | With an archive |
|---|---:|---:|---:|
| The binary | 3,427,304 bytes | 3,514,720 bytes | the same |
| Memory of its own when idle (heap and stacks) | 360 kB | 368 kB | 368 kB |
| Idle resident memory in all | 4.5 to 4.6 MB | 5.1 to 5.4 MB | 5.0 MB |

The binary is 87 kB larger. An idle server holds the memory of its own
that it held; what its resident size gains, half a megabyte, is pages
of the larger binary that the system has mapped in from the file, which
it shares with the file cache and takes back when it wants them (four
starts of each build, an empty data directory, read after two seconds).

**Without an archive** the commit path has seven instructions it did
not have: two tests of whether to stamp and one of whether the commit
is the first since a checkpoint. The rest of the 80 is the compiler
placing the same work differently in a rebuilt binary: the counts of
functions this change does not touch, the runtime's among them, moved
by more than that in both directions. The log is byte for byte what it
was.

**With one**, a commit reads the clock and writes nine bytes more,
under the lock it already holds, and waits for the same one sync. The
1,400 instructions are that and the checkpoint's work, which is the
larger part by what each does, though the two were not counted apart:
each log file is read back record by record and checked before it is
copied, on the engine's own thread and not on a commit's way. The copy is two syncs
on the archive for each log file (the file, and its directory), and as
many for a base. The archive takes the room of the log, and a base the
room of its data file; the server holds no more memory for it than a
megabyte's buffer while a file is copied.

A base is read from the data file as a checkpoint left it, while
commits go on; no checkpoint of that database is made meanwhile, so its
log and the pages waiting for a checkpoint grow for as long as the copy
takes. That was not measured on a large database.

## What TLS costs

TLS (`OPERATIONS.md`, "TLS") is rustls, built for TLS 1.3 alone with
`ring` for its ciphers, and it is a cargo feature, `tls`, that an
ordinary build leaves off: what it costs in size is paid only by a
server built to serve it. Measured on 4 cores under Linux, with the
client on the server's cores: the build before TLS was added, the
ordinary build after, and the build with the feature, in the clear and
under TLS. Three runs of the session lookup each, one of
`bench --connections`:

| | Before | Ordinary build | Built with `tls`, in the clear | Under TLS |
|---|---:|---:|---:|---:|
| The `database` binary, bytes | 3,427,304 | 3,444,760 | 5,590,696 | |
| Memory when idle | 3.7 to 4.0 MB | 3.8 to 3.9 MB | 4.7 to 4.8 MB | 5.7 to 5.8 MB |
| Memory for each open connection | 22.0 kB | 22.1 kB | 22.1 kB | 30.1 kB |
| A new connection, to its first answer, median | 157 µs | 164 µs | 151 µs | 516 µs |
| the same, 99th percentile | 326 µs | 532 µs | 372 µs | 1,270 µs |
| Session lookup, 1 connection, per second | 20,595 to 22,853 | 20,277 to 22,501 | 21,295 to 22,759 | 19,201 to 21,099 |
| the same, median | 41 to 45 µs | 42 to 46 µs | 41 to 44 µs | 44 to 49 µs |
| Session lookup, 16 connections, per second | 88,851 to 95,158 | 84,194 to 95,731 | 85,932 to 91,732 | 81,667 to 91,567 |

What these say:

- **The ordinary build is what it was.** It is 17 kB larger, for the
  settings it reads and the refusals it gives, and its idle memory and
  its requests are within what one run differs from the next.
- **Built with `tls`, the binary is 2.1 MB larger**, and about 0.9 MB
  of that is in memory when the server is idle, whether or not it has a
  certificate. That is the binary's own pages, read from its file and
  given back under memory pressure, not memory the server allocates. A
  connection in the clear never enters the TLS code, and costs what it
  did.
- **A certificate in use is another megabyte when idle**: the code
  that serves it, now read in.
- **A request under TLS costs 3 to 5 µs more** on one connection, a
  tenth of a session lookup: its request and its answer are each
  encrypted on one side and decrypted on the other, and both sides ran
  on this machine. From sixteen connections the difference was inside
  the spread of these runs; an earlier set of runs, on a quieter
  machine, put it at 10 to 12%.
- **A handshake costs under 0.4 ms**, both sides counted, with a P-256
  certificate. A pool that keeps its connections pays it once for each.
- **A connection under TLS holds 8 kB more** on the server: the
  session's keys and its buffers.

The ranges are across the runs. `bench --connections` and `BENCH_TLS=1`
(below) make them again, with `--binary` to name the server and the
benchmark built with `--features database-bench/tls`.

## Running it

```sh
cargo build --release
./target/release/bench                 # this server and Postgres, if Postgres is installed
./target/release/bench --only ours
./target/release/bench --only ours,postgres   # --only takes several, or all
BENCH_DETAILS=1 ./target/release/bench                   # also: each server's own counts
BENCH_WORKLOADS="transfer,upsert" ./target/release/bench # only the workloads named so
BENCH_REPEAT="mailbox:30" BENCH_WORKLOADS=mailbox ./target/release/bench --only ours   # one workload, longer, to profile
BENCH_KEEP=1 BENCH_WORKLOADS=mailbox ./target/release/bench --only ours   # keep this server's loaded data for the next run
BENCH_CONNECTIONS=1 BENCH_WORKLOADS=upsert ./target/release/bench --only ours
BENCH_SOCKET=1 ./target/release/bench  # both servers through Unix domain sockets, not TCP
BENCH_TLS=1 BENCH_WORKLOADS=session ./target/release/bench --only ours   # this server under TLS
./target/release/bench --connections   # what a connection costs: also with BENCH_TLS=1 or BENCH_SOCKET=1
BENCH_SERVER_LOG=server.log ./target/release/bench --only ours
BENCH_SERVER_CPUS=1 BENCH_SERVER_MEMORY_MB=256 ./target/release/bench   # each server on one CPU, under 256 MB
```

`database stats` (and `BENCH_DETAILS=1`) says how the commits of
optimistic transactions went: as they stood, run again, or in conflict.

The SQLite family, on the workloads it runs:

```sh
cargo build --release -p database-server -p database-bench --features database-bench/sqlite
BENCH_WORKLOADS="session,durable insert,transfer" ./target/release/bench --only ours,sqlite,rqlite,libsql
BENCH_WORKLOADS="session,durable insert,transfer" ./target/release/bench --only ours,embedded,sqlite   # and this database in the benchmark's process
./target/release/bench --only embedded   # every workload, with no server
```

Embedded SQLite is compiled in only with the `sqlite` feature, which an
ordinary build leaves off because it compiles SQLite's C source.
`rqlited` and `sqld` are found on the `PATH`, or where `BENCH_RQLITED`
and `BENCH_SQLD` say; a target that is not installed is skipped with a
line saying so, as Postgres is.
