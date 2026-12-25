# Performance against Postgres

Where this server stands against Postgres, why, and how each gap the
first measurement found was closed. The numbers are from `bench/`;
the explanations come from tracing and profiling the server while the
benchmark ran, and say so where they are inference rather than
measurement.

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
- **One connection, one CPU.** A workload on one connection to a server
  runs with the server and the benchmark on one CPU, once the server
  has gone quiet after what came before (2% of a CPU at most, over half
  a second); the report says so. One request at a time, across two CPUs,
  wakes a CPU the other side has left idle with each request and each
  answer, and that costs more than the work: on the 4-core sandbox a
  session lookup took 33 to 43 µs across CPUs and 9 µs on one, from
  Postgres 44 µs and 12 µs, and on the continuous build's runners 12 to
  15 µs in some runs and 26 to 37 µs in others, for both servers, as the
  threads happened to land. Figures from one connection further down
  that were measured before this are of two CPUs.
- **Runs differ.** On this machine a workload's rate moves by a tenth
  from run to run, and now and then by more. Each figure below is a
  range over several runs, and the ratio is of their medians.


## Where it stands

With every change this document describes made, the benchmark was run
on the same machine with nothing else running, on four cores and then with each
server on one CPU under 256 MB (`BENCH_SERVER_CPUS=1
BENCH_SERVER_MEMORY_MB=256`, see "At the small end, and the large").
The ranges are over the runs counted in brackets, and the last column
is the ratio of the medians. The benchmark as it was first measured is
under "The first run", further down, with what changed since.

Four cores:

| Workload | this, per second | median | Postgres 16, per second | median | this ÷ Postgres, of medians |
|---|---:|---:|---:|---:|---:|
| bulk load: 100,000 mails of 4 kB, 250 per statement (4 connections), statements | 17.9-19.3 (6) | 18.4 | 11.0-12.6 (6) | 12.2 | 1.50× |
| session lookup with user (1 connection) | 19,985-22,245 (6) | 21,168 | 17,578-18,759 (6) | 18,498 | 1.14× |
| session lookup with user (16 connections) | 88,822-100,954 (6) | 90,334 | 85,220-91,494 (6) | 87,816 | 1.03× |
| durable insert (1 connection) | 2,854-5,433 (6) | 4,528 | 4,375-5,728 (6) | 4,856 | 0.93× |
| durable insert (16 connections) | 18,978-29,333 (6) | 26,266 | 23,796-27,553 (6) | 26,344 | 1.00× |
| rate-limit upsert, durable (8 connections) | 18,761-22,355 (6) | 20,518 | 14,792-18,584 (6) | 18,222 | 1.13× |
| rate-limit upsert, unlogged (8 connections) | 54,444-59,632 (6) | 57,564 | 50,141-61,056 (6) | 57,734 | 1.00× |
| mailbox page: newest 50 of 5,000 (4 connections) | 13,012-16,187 (6) | 15,246 | 11,258-12,048 (6) | 11,608 | 1.31× |
| flag update by key (4 connections) | 9,719-12,810 (6) | 10,303 | 3,321-4,513 (6) | 4,189 | 2.46× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 6,358-8,444 (6) | 7,750 | 4,641-8,223 (6) | 6,934 | 1.12× |
| transfer transaction, all into one account (8 connections) | 1,676-2,134 (6) | 1,936 | 1,467-1,670 (6) | 1,563 | 1.24× |
| count unread of a user's 5,000 mails (4 connections) | 418-502 (6) | 438 | 182-193 (6) | 184 | 2.38× |
| full-text search, top 20 (4 connections) | 4,209-7,116 (6) | 6,212 | 961-2,064 (6) | 1,392 | 4.46× |
| transfer sent whole, as one request (8 connections) | 9,523-19,660 (6) | 15,600 | 12,306-14,490 (6) | 13,641 | 1.14× |
| transfer sent whole, all into one account (8 connections) | 12,504-18,917 (6) | 16,242 | 2,192-2,932 (6) | 2,595 | 6.26× |

| | this | Postgres 16 |
|---|---:|---:|
| Memory when idle, before any request | 3.6-3.7 MB | 45.9-46.1 MB |
| Memory after the run | 33.5-54.8 MB | 155-159 MB |
| Most memory held during the run | 86.2-91.8 MB | 155-159 MB |
| CPU time for the whole run | 58.3-61.3 s | 134-147 s |
| Data files on disk after a checkpoint | 904-980 MB | 1,153-1,177 MB |
| Log files on disk after a checkpoint | 0 MB | 1,024 MB |

The log files were measured before a checkpoint kept a file of the
log as the spare: a database now keeps one, as long as a log file has
been, about 9 MB with the default checkpoint size and 64 MB at most
("A log file let go of, on a disk that discards", below).

The bulk insert of JSON documents keeps its log for restoring to a
moment, on servers of its own, and was measured apart: three runs of
each in rows a second, since JSON became the protocol's own
("Footprint", "JSON of its own, and generic code compiled once"), on
four cores of a 2.1 GHz Xeon in a cloud container, which is not the
machine of the table above ("Bulk inserts of large JSON documents",
below):

| Workload | this, rows a second | median | Postgres 16, rows a second | median | this ÷ Postgres, of medians |
|---|---:|---:|---:|---:|---:|
| bulk insert: 250 statements of 100 JSON documents of 8 kB, a foreign key, on conflict do nothing, the log archived (4 connections) | 13,316-13,762 (3) | 13,670 | 8,647-8,808 (3) | 8,801 | 1.55× |

Its 99th percentile was 59.6 ms here and 74.7 ms on Postgres (0.80×),
for 14.7 ms of the server's CPU a statement against 28.2 (0.52×); the
medians of three runs. Before JSON was the protocol's own, on another
4-core machine, it was 1.19× Postgres's rate, its 99th percentile
0.98×. On
the continuous build's machine the guard's two runs since a checkpoint
keeps a spare log file measured 1.50× and 1.91× the rate, with the
99th percentile 0.82× and 0.19× Postgres's (53.5 ms against 64.9, and
62.1 against 327.3); with the other 4-core machine's disk held to 100
MB of writes a second, 1.24× and 0.48× ("On a slower disk", below).

One CPU and 256 MB:

| Workload | this, per second | median | Postgres 16, per second | median | this ÷ Postgres, of medians |
|---|---:|---:|---:|---:|---:|
| bulk load, statements | 8.5-8.9 (5) | 8.6 | 3.3-3.4 (2) | 3.3 | 2.57× |
| session lookup with user (1 connection) | 18,919-20,078 (5) | 19,631 | 15,500-18,246 (2) | 16,873 | 1.16× |
| session lookup with user (16 connections) | 58,461-69,906 (5) | 66,826 | 22,390-22,933 (2) | 22,662 | 2.95× |
| durable insert (1 connection) | 4,479-5,041 (5) | 4,864 | 2,827-4,351 (2) | 3,589 | 1.36× |
| durable insert (16 connections) | 24,500-30,211 (5) | 28,793 | 13,764-15,792 (2) | 14,778 | 1.95× |
| rate-limit upsert, durable (8 connections) | 22,381-25,254 (5) | 23,525 | 8,545-11,028 (2) | 9,786 | 2.40× |
| rate-limit upsert, unlogged (8 connections) | 47,336-50,952 (5) | 49,520 | 13,289-18,811 (2) | 16,050 | 3.09× |
| mailbox page (4 connections) | 10,164-11,416 (5) | 11,100 | 3,444-3,728 (2) | 3,586 | 3.10× |
| flag update by key (4 connections) | 7,397-11,129 (5) | 8,941 | 930-952 (2) | 941 | 9.50× |
| transfer transaction (8 connections) | 5,089-7,425 (5) | 5,989 | 3,330-4,007 (2) | 3,668 | 1.63× |
| transfer transaction, all into one account (8 connections) | 2,005-2,325 (5) | 2,171 | 1,740-1,769 (2) | 1,754 | 1.24× |
| count unread (4 connections) | 146-162 (5) | 159 | 12.8-14.0 (2) | 13.4 | 11.9× |
| full-text search (4 connections) | 482-502 (5) | 495 | 3.4 and 3.4 | 3.4 | 146× |
| transfer sent whole (8 connections) | 14,555-17,294 (5) | 14,961 | 7,646-8,003 (2) | 7,824 | 1.91× |
| transfer sent whole, all into one account (8 connections) | 16,055-18,816 (5) | 17,004 | 2,789-2,941 (2) | 2,865 | 5.94× |

There this server held 75.2 to 75.8 MB at most and used 55 to 57 s of
CPU for a run; Postgres held 213 and 214 MB and used 739 and 740 s.

Six things to read these with:

- **Runs differ more than the servers do** on several rows. Durable
  inserts wait for a sync of the log, and what a sync took on this
  disk differed by nearly a factor of two between runs, for both
  servers: lone inserts here ran at 2,854 to 5,433 a second on four
  cores. A ratio between 0.9× and 1.1× says the two are level, not
  which is ahead.
- **These runs replace a set of the same size**, made before the server
  was built as one unit ("Footprint"). Both servers ran faster on this
  day than on that one, and twelve of the fifteen ratios on four cores
  are within 0.2 of what they were. The lone durable insert was at
  1.08× and is at 0.93×, level both times; durable inserts from sixteen
  connections were at 0.97× and are at 1.00×. Three moved by more: the
  count was at 2.76× with Postgres at 138 a second, where it ran 184
  here; the search at 2.93× with Postgres at 1,827, where it ran 1,392;
  and the transfer sent whole into one account at 6.84×, where this
  server ran a third faster here and Postgres a half.
- **The unlogged upsert is level with Postgres, not ahead of it.**
  What each one still costs the server is counted under "Unlogged
  upserts from eight connections" below.
- **Postgres's search on one CPU was 3.4 a second in both runs.** It
  was 3.2 in one run of the set before and 155 in the other, and 3.0
  and 3.1 in the set before that. Why was not looked into. This
  server's search there is what the backlog of merges leaves it (see
  "One CPU: the window after the bulk load").
- **The data files are larger than in the first run's table.** After the load
  alone they were 848 to 862 MB when that was measured, with the free
  pages the load's merges leave behind ("The bulk load", below), which
  later writes take.
- **The machine has four cores**, with the client on them too. Nothing
  here says how the two compare on sixteen.

## What changed since the first measurements

The first version of this document found four workloads well behind
Postgres, each a consequence of the design. Each was traced again, and
the design changed where the trace said to.

| Workload | this ÷ Postgres, at first | with these changes | now ("Where it stands") |
|---|---:|---:|---:|
| Transfer transaction (8 connections) | 0.32× | 0.91× | 1.12× |
| Bulk load of 100,000 mails | 0.39× | 0.73× | 1.50× |
| Unlogged upsert (8 connections) | 0.57× | 0.80× | 1.00× |
| Mailbox page, with a preview of each body | 0.67× | 0.70× (0.8× on a server that has only read) | 1.31× |
| Durable insert (1 and 16 connections) | 0.82×, 0.88× | 0.93×, 0.86× | 0.93×, 1.00× |
| Count over 5,000 rows | 2.38× | 3.08× | 2.38× |
| Full-text search | 2.28× | 2.51× | 4.46× |

The middle column is what this section's changes brought, as it was
measured with them; the last is where each stands today, after what
the later sections describe.

Two changes to the benchmark itself belong beside those figures. The
transfer workload picked its accounts with a number that repeats in a
pattern, so that every third transfer debited the same account; it now
picks them well mixed, as it was meant to, and a second transfer
workload makes every transaction contend for one account on purpose.
Both servers ran the old pattern and both run the new ones.

### A transaction of several requests: 0.32× to 0.91× then, 1.12× now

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

### Transactions that contend for one row: 0.98× then, 1.24× now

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

### Unlogged upserts from eight connections: 0.57× to 0.80× then, 1.00× now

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

### The mailbox page: 0.67× to 0.70×, or 0.8×, then; 1.31× now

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

*What is left.* The first run's table was measured before these
changes; "Where it stands" is the benchmark with them made. Of a prepared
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

- **Counting 5,000 rows of a user** (2.4×) and **updating a flag**
  (2.5×). Postgres compresses a 4 kB body to 1.7 kB and then keeps it
  inside the row, so its rows are 2 kB each: counting a user's unread
  mails walks 10 MB of rows, and setting a flag writes a new 2 kB
  version of the row and logs it. Here the body lives outside the row,
  which is then about 200 bytes. (The same choice is what costs the
  mailbox page its second lookup.)
- **Full-text search** (4.5×). The index is per user, and it holds each
  row's score, so ranking needs nothing but the index. Postgres ranks
  from the stored search vector, which it must fetch for each candidate.
- **Memory, CPU and disk.** One process with a fixed page cache instead
  of a process per connection; no second copy of the text as a search
  vector. The whole run took under half of Postgres' CPU time.

## The first run

The table every gap below was named from: the benchmark as first
measured, one run of each server shown, with the ratio of the medians
of three runs of this server and four of Postgres in the last column.
It is kept as the record of where this started. Today's figures are
under "Where it stands".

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
  1,024 MB in this run. This server keeps one file of its log at a
  checkpoint, to write over again, and deletes the rest. The table
  counts data and log apart.

## The gaps the first run left, and how each was closed

These five were behind in the first run, and the figure each heading
gives first is of that run. By the medians of "Where it stands" none
of them is behind now by more than its runs differ: what was done about
each is told under it, and what each still costs the server is what the
options that remain are for.

### 1. The mailbox page (0.70× then, 1.31× now)

*Done: the start of a large text kept in its row.* A column can keep
the first bytes of its large values in the row (`ColumnDef::keep_start`,
`DESIGN.md` "Rows"), and the benchmark's mails keep 256 bytes of their
text. The page's fifty previews are then read from the fifty rows, and
no body is looked up.

What that does was counted, not timed: the instructions the server
executes per request, from one connection, on the benchmark's 100,000
mails, under callgrind, as the difference between a run of 3N requests
and one of N, divided by 2N. Callgrind counts the same whatever else
the machine is doing. The rates were measured again with it made: see
"Where it stands".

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

### 2. Unlogged upserts from many connections (0.80× then, 1.00× now)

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

### 3. The bulk load (0.73× then, 1.50× now)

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

### 4. Transactions of several requests (0.91× then, 1.12× now)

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

### 5. Point lookups and durable inserts (0.85× to 1.06× then, 0.93× to 1.14× now)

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
three more ways. The bulk insert of JSON documents is run against
embedded SQLite too, on a file of its own, and not against rqlite or
libSQL's server ("Bulk inserts of large JSON documents").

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
are embedded SQLite's; rqlite's are recorded in this section only on
macOS, and on Linux (rqlite 10.8.1) under "Against rqlite, for what it
takes". The libSQL target has not: it was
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

Each alone on the same machine (`--only ours`, `--only embedded`,
`--only sqlite`): this server over TCP, this database held in the
benchmark's process, and SQLite in the benchmark's process. Operations
a second: the median of five runs of this database each way and three
of SQLite, and their range for the two that are compared. They were
made when the footprint was measured ("Footprint", below), on the tree
as it is since, and with each workload at ten times its usual length
(`BENCH_REPEAT=":10"`): a lookup that takes three microseconds is
otherwise measured over a fifteenth of a second.

| Workload | this, server | this, embedded | | SQLite, one write connection | | a connection each | embedded ÷ SQLite |
|---|---:|---:|---|---:|---|---:|---:|
| session lookup with user (1 connection) | 22,191 | 313,378 | 276,722-322,801 | 254,010 | 230,617-254,652 | | 1.23× |
| session lookup with user (16 connections) | 97,438 | 915,657 | 874,375-976,808 | 166,673 | 165,939-178,133 | | 5.5× |
| durable insert (1 connection) | 5,856 | 8,142 | 8,122-8,814 | 8,331 | 7,223-8,630 | | 0.98× |
| durable insert (16 connections) | 31,673 | 36,643 | 35,852-36,887 | 7,616 | 7,008-7,845 | 7,403 | 4.8× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 8,215 | 18,048 | 17,593-19,478 | 6,826 | 6,598-7,109 | 6,279 | 2.6× |
| transfer transaction, all into one account (8 connections) | 2,205 | 5,775 | 5,643-6,181 | 6,826 | 6,339-7,212 | 5,908 | 0.85× |
| the same as a serial transaction | 2,390 | 21,894 | 19,597-23,495 | (6,826) | | | 3.2× |
| transfer sent whole, as one request (8 connections) | 17,244 | 22,709 | | | | | |
| transfer sent whole, all into one account (8 connections) | 18,160 | 22,444 | | | | | |

Median latencies of the embedded database: 2 µs for a lookup from one
task (SQLite: 3 µs) and 3 µs from sixteen (45 to 59 µs), 107 to 114 µs
for a durable insert (104 to 122 µs).

The table this one replaces was of five runs at the workloads' usual
length, made when the embedded mode was added: 342,384 and 648,992
lookups a second, 7,808 and 35,865 inserts, 16,649 and 5,077 transfers
and 18,401 serial ones, beside a SQLite that was itself slower that day
on every row but the first (130,264 lookups from sixteen connections,
5,276 inserts from one). What moved this database is in part under
"Footprint", and in part what moved SQLite, whose code did not change:
the day's disk, and the longer runs. The ratios are of the same day's
runs on both sides. One column depends on the length: writers with a
connection each wait for each other inside SQLite, and at the usual
length that column was 2,300, 2,039 and 2,034 on this day where it is
7,403, 6,279 and 5,908 at ten times it. Why was not looked into.

What to read these with:

- **The single-thread lookup is ahead by a quarter**, and the ranges no
  longer touch. Both are a few microseconds of one thread's work. With
  several threads SQLite's readers wait on each other and these do not.
- **A lone durable insert is the disk's sync and little else on both**,
  and the two are level: the ranges overlap, and how long a sync takes
  moves by a third between runs.
- **Transactions that queue for one row are behind SQLite, by a seventh,
  when they are run as `transaction` runs them**, and that is the one
  workload where it is behind by more than its runs differ. Each such
  transaction must read what the one before it wrote, and may show its
  owner only what is on disk: so each waits for the sync before it, here
  as in SQLite (and as in Postgres), and the two differ by what a
  transaction costs beside that sync, which is more here: 88 µs of CPU
  for such a transfer where SQLite spends 57 ("Footprint", "What an
  operation costs in CPU"). It is not a limit the embedding removes: the
  disk sets it. `serial` is what does, by a different promise to the
  closure (above), and under it the transactions share syncs: over three
  times SQLite. Which of the two an application's transactions should be
  is the application's to say; nothing here chooses `serial` for it.
- **The server is a few per cent faster on lookups than it was, and
  level elsewhere**, from being built as one unit ("Footprint"). The
  way to it is what it was: 42 µs for a lookup, of which the engine's
  part is 2.
- **SQLite's files are smaller**: 4.0 MB against 6.2 MB for these
  tables, after a checkpoint.

The bulk insert of JSON documents was measured apart, three runs of
each, with this database's log archived ("Bulk inserts of large JSON
documents", below), and the two held in the process each in a
benchmark of its own, as the guard runs them: run one after the other
in one process, SQLite ran after this database and a fifth slower
than on its own. These runs are since JSON became the protocol's own
("Footprint"), on four cores of a 2.1 GHz Xeon in a cloud container,
not the machine of the tables above. In statements of a hundred
documents a second:

| Workload | this, server | this, embedded | | SQLite, one write connection | | embedded ÷ SQLite |
|---|---:|---:|---|---:|---|---:|
| bulk insert: 250 statements of 100 JSON documents of 8 kB, a foreign key, on conflict do nothing, the log archived (4 connections) | 136.7 | 311.6 | 304.6-315.7 | 194.6 | 183.7-204.8 | 1.60× |

This database is ahead here, by three fifths. At the 99th percentile a
statement took 24.0 ms here and 35.2 ms in SQLite (0.68×), at the
median 11.9 and 20.1 ms. Before JSON was the protocol's own, on
another 4-core machine, it was 1.35× SQLite's rate, its 99th
percentile 1.04×. On the continuous build's machine the guard's
two runs since a checkpoint keeps a spare log file measured 1.43× and
1.70× SQLite's rate, with the 99th percentile 0.64× and 0.85×
SQLite's, after 2.07× in the run before them ("A log file let go of,
on a disk that discards", under "Bulk inserts of large JSON documents"
below). With the other 4-core machine's
disk held to 100 MB of writes a second, the 99th percentile is 0.97×
SQLite's, at 1.47× its rate.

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

That table is of the day the embedded mode was added. The binary and
the idle memory have since been taken back, and more: built as one
unit the server is 3.2 MB and holds 3.7 MB when idle ("Footprint").

| What is left | What it changes | Expected effect | Cost |
|---|---|---|---|
| **A lock for the shared cache that readers do not write to**: readers announce themselves in slots of their own, as they do their version, and whoever changes a part of the cache waits for them | The last writes a lookup makes to shared memory: the cache's lock and the page's count, for each leaf | Four threads at 1.6 million lookups a second where they are at 1.0, by the table above | Moderate, and unsafe code: a page must not be freed under a reader that holds no share in it |
| **A transaction's statements, cheaper**: 88 µs of CPU for a queued transfer's five, where SQLite spends 57. A seventh of a transfer's instructions went with the build as one unit and with what a request carried and a task kept ("Footprint"); of the 116,000 left, the engine is two fifths, the allocator a quarter, copying a tenth, and the session's own work (the answers' digests, the catalog copied at each begin) a tenth | What a queued transaction adds to its sync | Queued `transaction`s level with SQLite or past it; `serial` and the batch faster in proportion | The allocations are the next part, and are a change to what the engine hands the session ("Footprint", "What is left") |
| **A prepared statement run without sharing it**: `Prepared::run` takes a share in the statement for every call | Two writes to shared memory per request | A few percent of a lookup from several threads | Small |
| **`serial` over a connection** | A fourth kind of transaction on the wire | Queued transactions of a server's clients stop waiting for a sync with the turn held: they would still make six round trips inside it | The protocol's version, and the two other clients |
| **A client that does not need a runtime** | The embedded client is the asynchronous one, on Tokio | An application without one could call it | Moderate: the session is written on the runtime's tasks |

### On macOS: the server beside SQLite and rqlite

Measured on 2026-11-29, before the changes under "What changed" above.
So this server is reached over TCP here, as rqlite is, and its lookups
and its contended transfers are what they were then.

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
- **The contended transfer** was the one workload behind both. Sent as an
  interactive transaction of seven round trips, it conflicted and ran
  again here, where SQLite runs one writer at a time and rqlite receives
  it whole as one request. Sent whole here too, it ran at 299 a second:
  the last row, measured against each target's fastest way of doing
  that transfer (the row above).
- **The durable inserts against Postgres** are level, as on Linux. The
  runs of both servers spread by 3 to 6% here, so the wider spread of
  this server's Linux runs in "Where it stands" is not seen on this
  disk.
- **Memory and CPU are not reported on macOS**: the benchmark reads them
  from `/proc`, and prints zeros where it cannot.

## Footprint

What the database takes besides time: the size of what is installed,
memory when nothing is asked of it and for each connection, processor
time for each request and when idle, threads, and disk. This section
measures those for the server and for the database held in an
application's process, sets them beside embedded SQLite and Postgres 16,
and then says what was changed for them and that nothing became slower
for it. The machine is the 4-core one of the other sections, with the
benchmark on the server's cores.

How each figure was taken:

- **Memory of a server** is the proportional set size of its processes
  (`Pss` in `smaps_rollup`): its own pages, and its share of the ones
  it has in common with other processes. **Memory of a target inside
  the benchmark** (this database embedded, SQLite) is the benchmark
  process's resident size, client and the benchmark's own bookkeeping
  included, so each was run alone; the smallest honest figure for
  those is a program written for the purpose, below.
- **CPU for an operation** is the CPU time the target used across a
  workload, divided by its operations (the benchmark prints it as a
  table, `CPU per operation`): the server's processes for a target that
  has one, without its client; the benchmark's own for a target inside
  it, with the client's work. The kernel counts in hundredths of a
  second, so the workloads were run at ten times their usual length
  (`BENCH_REPEAT=":10"`).
- **Idle wake-ups** are the context switches of all the target's
  threads with nothing asked of it, over twenty seconds for the
  servers and ten for the programs that hold a database.

### What each takes

| | this, server | this, embedded | SQLite, embedded | Postgres 16 |
|---|---:|---:|---:|---:|
| What is installed | one binary, 3.2 MB | nothing | nothing | 48 MB, the server's binary 10.5 of them |
| What it adds to a program that keeps one table | 0.4 MB, and the server | 2.4 MB | 2.0 MB | |
| As a library by itself | | 3.1 MB for Node, 3.0 MB for Python | 1.5 MB, this system's `libsqlite3` | |
| The smallest database on disk | 32 kB | 32 kB | 8 kB | 40 MB, an empty cluster |
| Threads when idle | 7 | 2, beside the application's | none | 6 processes |
| Context switches a second when idle | 0 | 0 | 0 | 9 to 10 |
| Memory when idle, nothing connected | 2.8 MB | 3.5 MB | 2.8 MB | 26.3 MB |
| Memory for each connection held open | 11.6 kB | a session, 400 bytes | a page cache of its own, 2 MB when full | 1.1 MB |
| Memory after the six workloads | 12.6 MB | 17.3 MB | 10.1 MB | 66.3 MB |
| Most memory held during them | 14.7 MB | 17.3 MB | 51.9 MB | 66.3 MB |
| CPU for the six workloads | 4.7 s | 2.4 s | 3.0 s | 8.3 s |
| Data on disk after them | 6.3 MB | 6.2 MB | 4.0 MB | 30.2 MB, and 32 MB of log |

How to read the rows:

- **What it adds to a program** is one small program built three
  times, as the server is built, and stripped: it opens a database,
  makes a table, writes a row and reads it back, holding this database
  (`Embedded`), holding SQLite (`rusqlite` with the SQLite it bundles),
  or connecting to a server. The three are 2.9, 2.3 and 0.9 MB. From
  each is taken the same program holding nothing: 0.5 MB on the runtime
  this database's client needs, and 0.3 MB without one for SQLite's.
  These are sizes of compiled code with the engine in it. A package
  that only wraps a database's calls for a language is far smaller than
  either, and says nothing of the engine it calls.
- **As a library by itself**: the native module that `@hoie/database`
  and `hoie-database` carry for Node and for Python is this database
  with its runtime, 3.1 and 3.0 MB (they were 3.5 and 3.4 before they
  were built as the server is, and 3.2 and 3.1 before JSON was the
  protocol's own). SQLite as this system installs it is a
  shared library of 1.5 MB; as `rusqlite` bundles it, with full-text
  search, JSON and R-trees compiled in, it is the 2.0 MB above.
- **Memory when idle** for the two embedded columns is the
  proportional size of that small program with its database open; of
  it the program's own pages, read from its file, are 2.6 MB for this
  database.
- **The server's 2.8 MB when idle** is before anything has connected:
  2.7 to 2.9 MB over its starts, of which 1.9 MB is the binary's own
  pages (read from the file, and given back when memory is short) and
  0.4 MB is memory the server allocated. As the benchmark reads it
  before its first request, with its client connected, it is 3.7 MB,
  which is the figure of "Where it stands"; Postgres's 46 MB there is
  with the benchmark's sixteen connections open.
- **Postgres** is started as the benchmark starts it, with
  `shared_buffers=64MB` and nothing connected; the benchmark's sixteen
  connections are sixteen more processes and 18 MB. Its nine or ten
  context switches a second are its background processes, which run on
  timers.
- **The four rows about the six workloads** are of the workloads every
  target runs (the two session lookups, the two durable inserts, the
  two transfers), at their usual length, each target alone. For the
  server and Postgres they are the server's processes; for the two
  embedded ones they are the whole benchmark, which holds 3 MB and its
  client's work besides. SQLite's 51.9 MB is with sixteen readers
  open: by its defaults each connection has a page cache of its own, of
  up to 2 MB, and that accounts for the difference (an inference from
  the defaults; it was not taken apart). This database has one cache,
  with one budget: 32 MB here, which these workloads do not fill.
- **The data files are 1.6 times SQLite's** for the same rows. Pages
  are 8 KiB here and 4 in SQLite, and a page that a write freed is kept
  for the next write: the file never grows shorter. How much of the
  difference is each was not taken apart.

### What an operation costs in CPU

Microseconds of CPU for one operation: medians of five runs of this
database each way, three of SQLite and two of Postgres, each alone, at
ten times the workloads' usual length. The rates of the same runs are
under "Where it stands beside SQLite".

| Workload | this, server | this, embedded | SQLite, one write connection | a connection each | Postgres 16 |
|---|---:|---:|---:|---:|---:|
| session lookup with user (1 connection) | 24.5 | 3.2 | 4.0 | | 31.9 |
| session lookup with user (16 connections) | 14.7 | 4.3 | 22.9 | | 27.0 |
| durable insert (1 connection) | 55.5 | 36.0 | 33.5 | | 59.2 |
| durable insert (16 connections) | 51.6 | 49.5 | 49.1 | 37.2 | 67.6 |
| transfer transaction: 2 reads, 3 writes (8 connections) | 193 | 107 | 58.3 | 42.0 | 230 |
| transfer transaction, all into one account (8 connections) | 207 | 88.0 | 56.5 | 43.3 | 494 |
| transfer sent whole, as one request (8 connections) | 92.0 | 73.2 | | | 142 |
| transfer sent whole, all into one account (8 connections) | 87.0 | 73.5 | | | 402 |
| transfer in a serial transaction, all into one account (8 connections) | 169 | 64.8 | | | |

- **The server's column leaves out its client**, and the embedded
  columns count theirs: so a lookup that costs the server 15 to 25 µs
  costs the whole of an application that holds the database 3 to 4.
  The difference is the way to a server, on the server's side alone:
  a frame read and decoded, an answer encoded and written, a thread
  woken.
- **From sixteen threads SQLite's lookup costs nearly six times what
  it costs from one.** Its readers are in each other's way, and what they
  spend there is processor time and not waiting; where exactly was not
  looked into. This database's lookup costs a microsecond more from
  sixteen than from one.
- **A durable insert is thirty to seventy microseconds of CPU
  everywhere**; the rest of its time is the disk's.
- **A transfer costs this database nearly twice SQLite's CPU**, 107 µs
  against 58, where its rate is two and a half times SQLite's: SQLite's
  transfers run one behind the other and these run beside each other, on
  more cores. Part of the difference is what an optimistic transaction
  keeps so that it can be run a second time, each request and a digest
  of its answer (`DESIGN.md`, "The server"); most of it is not one
  thing, and what a transfer's instructions are is counted under "What
  was changed" and "What is left".
- **Postgres uses more CPU than this server on every row**, from a
  little more on a lone durable insert to four and a half times as much
  where whole transfers queue for one row.

### What was changed

Four things, in the order of what they gave. The figures before are of
the tree as it was, built and run beside the one that has them.

**The binary is built as one unit, optimized whole** (`Cargo.toml`):
4,264,096 bytes became 3,200,752, a quarter less. It was built as four
units with thin link-time optimization. Each unit kept its own copy of
whatever generic code it used: by the symbols of a build that keeps
them, 531 kB of the server's code was second and later copies of
functions of one name. Built as one unit the code is 2.59 MB where
it was 3.33, the tables for unwinding 352 kB where they were 588, and
the copies 71 kB. Calls between the client, the session and the engine
can now be inlined across the crates. A release build of the server
takes 50 s on this machine where it took 31; the tests build without
it. Optimizing for size as well (`opt-level` 2) was tried and left out:
3.5% smaller again, at the risk of the engine's inner loops.

What the 3.2 MB is, by the same symbols: the engine 0.83 MB, the server
0.37, the protocol 0.21, the standard library's collections and
formatting as these crates use them 0.49, the runtime 0.10, the command
line 0.11, constants 0.15, the tables for unwinding 0.35, and 0.14 that
reads debugging information to print a backtrace, which a stable
toolchain cannot leave out. The rest is smaller things: the client
the command line talks to a server with, JSON, relocations.

**An idle server wakes for nothing.** Two things woke it, where "no
background work when nothing changes" is what R-O5 asks. The thread
that makes checkpoints looked at every database four times a second
for as long as the server ran: 80 of the 89 context switches of twenty
idle seconds. It now waits to be told by a database that a checkpoint
may come due (its first commit since the last one, its log grown past
the size a checkpoint is made at, or something its archive refused),
and looks four times a second only while one is
pending (`engine.rs`, and `DESIGN.md`, "Checkpoints and recovery"). And
the task that hands freed memory back to the system looked every five
seconds whether a request had come. It now looks once after the last
request and then rests on no timer, until whoever counts the next
request wakes it (`State::count_request`). An application that holds
the database had both, and has neither. What these cost what they
spare: a database's first commit since a checkpoint takes a lock that
no other commit takes, and the counting of a request reads one flag
more.

**A request is handed on, not copied.** A request is 736 bytes whatever
it asks, because it is as large as its largest kind, and it went by
value from the client's call through the client, the connection and the
session, lying once in each. It is now put behind a pointer where the
client builds it (`Db::call_boxed`) and travels as that; over a socket
the connection is lent it. An optimistic transaction's 568 bytes are
behind a pointer too, as an exclusive one's already were.

**A task keeps room only for what a request holds while it waits.** A
connection is a task, and the runtime gives a task room for everything
alive across each point where it may wait, on every path at once
(`DESIGN.md`, "The server"). Three things were in that room without
need: engine work that blocks was awaited, though nothing waits in it,
so its closure and its outcome were kept; a write's job was kept
beside the wait for its outcome, with the statement in it and the
answer after it; and what only a bulk load, an explanation, an
administrator's request or a fork settled early holds was given room
in every connection. The first is now a call, the second is handed to
the gate before the wait begins, and the third is behind a pointer
where it comes up.

| | before | now |
|---|---:|---:|
| The `database` binary, bytes | 4,264,096 | 3,200,752 |
| Server memory when idle | 4.4-4.6 MB | 3.5-3.7 MB |
| Context switches in twenty idle seconds | 89 | 0 |
| A connection's task, bytes | 5,040 | 2,720 |
| Server memory for each open connection | 13.9 kB | 11.6 kB |
| What an embedded connection allocates for each statement, bytes | 4,688 | 896 |
| Instructions for an embedded lookup | 23,708 | 22,300 |
| Instructions for an embedded transfer of five statements | 136,083 | 116,245 |
| of which copying memory | 20,812 | 11,640 |
| Server CPU for a whole run of every workload | 58.0-62.3 s | 58.3-61.3 s |
| The embedded database's, with the benchmark's own | 55.8-57.5 s | 53.8-55.3 s |

The instructions are counted under `valgrind --tool=callgrind` from one
connection, as the difference between a workload run once and three
times over. By a count made between the two changes, about a third of
what a transfer no longer takes went with the build as one unit and
two thirds with what a request carries and a task keeps; of a lookup's,
a little over half and a little under. A lookup makes one allocation
more than it did, 24, for the pointer its request is behind, and a
transfer five fewer, 130. 896 bytes is under the kilobyte or so up to
which the system's allocator gives memory out and takes it back from a
list the thread keeps for itself; 4,688 was not, and each cost several
hundred instructions where the other costs some tens. A test holds both
sizes (`a_connection_s_task_stays_small`), since nothing else would
notice them grow.

### Nothing became slower

The tree as it was and the tree as it is, built and run in turn on the
same machine: five runs each way of the nine workloads the SQLite
family and the embedded database share, at ten times their usual
length. Operations a second, the median and the range.

| Workload | server, before | | now | | | embedded, before | | now | | |
|---|---:|---|---:|---|---:|---:|---|---:|---|---:|
| session lookup with user (1 connection) | 21,851 | 21,625-22,955 | 22,191 | 20,568-23,967 | 1.02× | 262,642 | 228,154-310,732 | 313,378 | 276,722-322,801 | 1.19× |
| session lookup with user (16 connections) | 93,124 | 91,407-95,756 | 97,438 | 96,436-101,676 | 1.05× | 889,735 | 763,713-945,877 | 915,657 | 874,375-976,808 | 1.03× |
| durable insert (1 connection) | 5,327 | 5,099-6,078 | 5,856 | 4,956-5,993 | 1.10× | 8,271 | 8,104-9,098 | 8,142 | 8,122-8,814 | 0.98× |
| durable insert (16 connections) | 29,947 | 26,591-32,963 | 31,673 | 25,684-32,873 | 1.06× | 33,788 | 32,821-37,700 | 36,643 | 35,852-36,887 | 1.08× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 8,170 | 7,863-8,344 | 8,215 | 6,782-9,188 | 1.01× | 16,840 | 16,346-18,521 | 18,048 | 17,593-19,478 | 1.07× |
| transfer transaction, all into one account (8 connections) | 2,203 | 2,069-2,341 | 2,205 | 2,012-2,374 | 1.00× | 5,403 | 5,059-5,745 | 5,775 | 5,643-6,181 | 1.07× |
| transfer sent whole, as one request (8 connections) | 17,362 | 16,967-17,967 | 17,244 | 16,480-19,000 | 0.99× | 20,680 | 19,358-23,285 | 22,709 | 20,189-24,634 | 1.10× |
| transfer sent whole, all into one account (8 connections) | 17,472 | 15,814-17,951 | 18,160 | 16,986-19,731 | 1.04× | 19,701 | 18,667-24,233 | 22,444 | 22,132-24,902 | 1.14× |
| transfer in a serial transaction, all into one account (8 connections) | 2,416 | 2,243-2,486 | 2,390 | 2,200-2,496 | 0.99× | 17,279 | 16,883-18,741 | 21,894 | 19,597-23,495 | 1.27× |

And what an operation cost in CPU in the same runs, in microseconds
(the server's alone; the benchmark's own for the embedded database):

| Workload | server, before | now | | embedded, before | now | |
|---|---:|---:|---:|---:|---:|---:|
| session lookup with user (1 connection) | 25.3 | 24.5 | 0.97× | 3.9 | 3.2 | 0.82× |
| session lookup with user (16 connections) | 15.4 | 14.7 | 0.95× | 4.5 | 4.3 | 0.96× |
| durable insert (1 connection) | 58.5 | 55.5 | 0.95× | 38.5 | 36.0 | 0.94× |
| durable insert (16 connections) | 55.2 | 51.6 | 0.93× | 55.9 | 49.5 | 0.89× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 202 | 193 | 0.96× | 118 | 107 | 0.91× |
| transfer transaction, all into one account (8 connections) | 220 | 207 | 0.94× | 102 | 88.0 | 0.86× |
| transfer sent whole, as one request (8 connections) | 93.0 | 92.0 | 0.99× | 81.2 | 73.2 | 0.90× |
| transfer sent whole, all into one account (8 connections) | 91.8 | 87.0 | 0.95× | 82.7 | 73.5 | 0.89× |
| transfer in a serial transaction, all into one account (8 connections) | 176 | 169 | 0.96× | 81.5 | 64.8 | 0.80× |

Three of the eighteen medians are under what they were, by one or two
parts in a hundred: the server's transfer sent whole and its serial
transfer, and the embedded durable insert from one connection. Each has
its runs on both sides of the ones before it. The CPU for an operation
is less than it was in all eighteen.

The other workloads, at their usual length, six runs each way of the
server and three of the embedded database:

| Workload | server, before | | now | | | embedded, before | | now | | |
|---|---:|---|---:|---|---:|---:|---|---:|---|---:|
| bulk load, statements | 17.5 | 15.6-18.8 | 18.4 | 17.9-19.3 | 1.05× | 18.6 | 18.3-18.7 | 19.8 | 19.3-20.8 | 1.06× |
| rate-limit upsert, durable (8 connections) | 20,475 | 10,205-23,102 | 20,518 | 18,761-22,355 | 1.00× | 23,090 | 22,410-25,088 | 24,963 | 16,580-28,126 | 1.08× |
| rate-limit upsert, unlogged (8 connections) | 51,990 | 50,462-56,110 | 57,564 | 54,444-59,632 | 1.11× | 73,731 | 61,668-83,937 | 80,238 | 78,478-88,698 | 1.09× |
| mailbox page: newest 50 of 5,000 (4 connections) | 14,273 | 13,462-15,293 | 15,246 | 13,012-16,187 | 1.07× | 51,368 | 41,521-51,937 | 46,970 | 42,058-51,958 | 0.91× |
| flag update by key (4 connections) | 10,364 | 9,730-11,871 | 10,303 | 9,719-12,810 | 0.99× | 13,907 | 11,343-14,000 | 13,502 | 12,933-15,664 | 0.97× |
| count unread of a user's 5,000 mails (4 connections) | 480 | 432-497 | 438 | 418-502 | 0.91× | 577 | 542-605 | 569 | 555-637 | 0.99× |
| full-text search, top 20 (4 connections) | 6,362 | 5,714-6,605 | 6,212 | 4,209-7,116 | 0.98× | 4,705 | 4,683-4,743 | 4,766 | 4,599-4,873 | 1.01× |

Six of the fourteen are under what they were, each inside the other's
range: the server's flag update, count and search, and the embedded
mailbox page, flag update and count. These workloads run in the minute
after the bulk load, while the full-text index is still being merged
beside them, and their rates are the moment's (under "Where it stands
beside SQLite" the same is said of an earlier table). So the four that
read or write mails were run where merging has no part: on one loaded
database with its index merged, the two servers in turn on the same
files, six runs each at ten times the length.

| On merged data, through the server | before | | now | | | CPU for each, before | now |
|---|---:|---|---:|---|---:|---:|---:|
| mailbox page: newest 50 of 5,000 (4 connections) | 14,822 | 13,782-15,780 | 15,146 | 14,256-16,345 | 1.02× | 113 µs | 112 µs |
| flag update by key (4 connections) | 10,640 | 10,204-11,226 | 10,874 | 9,414-11,466 | 1.02× | 103 µs | 98.8 µs |
| count unread of a user's 5,000 mails (4 connections) | 454 | 441-473 | 469 | 439-491 | 1.03× | 7,252 µs | 6,903 µs |
| full-text search, top 20 (4 connections) | 7,118 | 6,830-7,391 | 7,168 | 7,115-7,395 | 1.01× | 362 µs | 365 µs |

Each is what it was or a little more, for the same CPU or less: what
differs between whole runs is how much merging a workload meets. The
embedded database keeps no loaded data from one run of the benchmark to
the next, so it was not run this way; its three rows under are of three
runs each.

What a whole run of every workload took, from those runs:

| | server, before | now | embedded, before | now |
|---|---:|---:|---:|---:|
| Memory when idle | 4.4-4.6 MB | 3.6-3.7 MB | 7.0-7.2 MB | 6.0 MB |
| Most memory held | 86.8-88.8 MB | 86.2-91.8 MB | 96.4-106.0 MB | 97.2-101.9 MB |
| CPU for the run | 58.0-62.3 s | 58.3-61.3 s | 55.8-57.5 s | 53.8-55.3 s |
| Data files after a checkpoint | 906-1,012 MB | 904-980 MB | 938-1,018 MB | 1,044-1,058 MB |

The embedded columns are the benchmark's own process. What the server
held after a run is left out: 34 to 55 MB now and 50 to 56 before, by
how lately it had handed memory back when it was read. The most it
held, which it holds during the bulk load, has a median half a megabyte
above what it was (88.6 MB and 88.1) and a wider range. And the files'
size is the bulk load's free pages, which differ run by run ("The bulk
load").

### JSON of its own, and generic code compiled once

Three changes, measured against the tree before them (`main` at
d30adb3; the sizes at 59a3d04, which added the clients in other
languages and the C and Java libraries), each built as the server is built (`cargo build --release -p
hoie-database --bin database`) on the same machine: four cores of an
Intel Xeon at 2.1 GHz and 15 GB of memory, a container in a cloud.

**JSON is the protocol's own** (`protocol/src/json.rs`). Of
`serde_json` the database used a value for the `json` column, compact
text, and a parser that put each object's keys in stored order through
the traits `serde_json` is built on (`serde_core`). The library brought
the rest with it: those traits, written to turn any Rust type into any
format, its own map, and its own ways of writing and reading numbers.
The value, the text and the parser are now in the protocol's crate, in
1,469 lines with their tests. A float's shortest digits come from
`zmij`, the library `serde_json` wrote them with, which does that and
nothing else. The text is the same byte for byte: the tests hold the
writer and the parser to `serde_json`'s on 200,000 random floats,
20,000 random strings and a list of texts at the edges, and the
protocol's vectors are unchanged. An object is its entries in a vector,
found by a scan up to sixteen of them and by a binary search past
sixteen when they are in stored order, as every stored object is, and
past sixteen out of that order, as an object being built or merged can
be, by a table of hashes of its keys beside the vector, which is what
`serde_json`'s map kept for every object. `serde_json`
stays for the tests and the benchmark, and for the Rust client's
`serde_json` feature, which converts to and from its value for an
application that keeps its JSON there; it is in no build of the server
or the bindings, and in a client's only when the feature is asked for.

**A sort of rows is compiled once** (`exec::sort_rows`), and so is the
sort of an object's keys when two objects are compared
(`value::compare_json`). Each was a closure written twice, compiled
twice: about 15 kB.

**Serving a connection is compiled once** (`session::serve`). It was
generic over the two halves of a connection, and compiled for each kind
of connection a build has (a TCP stream, a Unix socket, the embedded
database's pipe, and with TLS its stream and what it lets through
plain): 18 kB of the default build. The halves now come behind
pointers, so reading and writing are calls to functions not known
ahead; each is beside a call into the kernel, or the copy of a
request.

| The `database` binary, bytes | before | now | |
|---|---:|---:|---:|
| default | 3,382,472 | 3,241,104 | -141,368 (-4.2%) |
| `--features tls` | 5,144,768 | 4,949,760 | -195,008 (-3.8%) |
| `--features tls,cluster,objects` | 5,696,280 | 5,497,752 | -198,528 (-3.5%) |
| The native module for Node | 3,204,280 | 3,078,312 | -125,968 (-3.9%) |
| The native module for Python | 3,116,464 | 2,990,256 | -126,208 (-4.0%) |
| The C library (`libhoie_database_embedded.so`) | 3,013,072 | 2,886,608 | -126,464 (-4.2%) |
| The native library for Java | 3,178,552 | 3,053,112 | -125,440 (-3.9%) |

Of the default build's 141 kB, JSON is about 103 kB, the sorts 15 and
serving 18. A build with TLS drops more; what the rest is was not
taken apart.

JSON's own costs, one thread, the best of 200 rounds in each of five
runs of each tree, alternated, in microseconds: the median of the five
and their range. The documents are a hundred of 8 kB, 826 kB in all,
shaped as the benchmark's (blocks of text, ids, counts, floats, flags,
nested objects); the floats are an array of 100,000.

| | before | | now | | |
|---|---:|---|---:|---|---:|
| Parse a hundred documents into stored order | 5,704 | 5,691-5,757 | 5,180 | 5,088-5,260 | 0.91× |
| Write them into a frame | 3,427 | 3,408-3,457 | 2,154 | 2,145-2,177 | 0.63× |
| Copy them | 2,292 | 2,270-2,315 | 1,098 | 1,092-1,108 | 0.48× |
| Make their text (`json_text`) | 3,420 | 3,406-3,447 | 1,250 | 1,241-1,264 | 0.37× |
| Put them in stored order (`store_json`) | 2,466 | 2,439-2,504 | 1,232 | 1,228-1,239 | 0.50× |
| Compare each with the next | 19 | 19-21 | 17 | 17-20 | 0.90× |
| Read four keys deep in each | 12 | 11-13 | 3 | 2-3 | 0.21× |
| Write 100,000 floats into a frame | 5,118 | 5,110-5,154 | 4,497 | 4,484-4,523 | 0.88× |
| Parse them | 3,192 | 3,128-3,198 | 2,976 | 2,960-3,010 | 0.93× |

An object built a key at a time out of stored order, and two such
objects merged, are the case the table of hashes is for. Two objects of
40,000 keys each, inserted in reverse, and the second then inserted into
a copy of the first, five runs of each tree, in milliseconds:

| | before | | now | | |
|---|---:|---|---:|---|---:|
| Build the two | 10.7 | 10.2-14.0 | 12.5 | 11.1-14.2 | 1.17× |
| Merge them | 7.5 | 6.8-8.9 | 5.4 | 4.9-6.1 | 0.72× |

Building them is slower by a sixth, merging faster by a quarter; why
the building is slower was not taken apart. A stored object, whose keys
are in order, has no table, and its costs are the first table's.

A number that is not a whole one is read with the exact fast path for
the common case (at most nineteen digits, read as an integer no larger
than 2^53, and a power of ten up to 22), and otherwise by the standard library's
parser; both give the nearest float, as `serde_json` with
`float_roundtrip` did.

What a server and a request cost, before and now:

| | before | now |
|---|---:|---:|
| Server memory when idle, nothing connected (`Pss`, seven starts of each, alternated) | 2,027-2,142 kB, median 2,078 | 2,047-2,132 kB, median 2,078 |
| As the benchmark reads it, its client connected (three runs) | 3.48-3.65 MB | 3.49-3.56 MB |
| The embedded database's, with the benchmark's own (three runs) | 7.07-7.12 MB | 6.76-7.08 MB |
| Instructions for a session lookup through the server | 28,722-28,771 | 27,850-28,005 |
| for a durable insert through the server | 46,136-46,342 | 42,981-44,037 |
| for an embedded session lookup | 22,702-22,719 | 22,106 |
| for an embedded durable insert | 43,910-44,007 | 41,160-41,582 |

The instructions are counted under `valgrind --tool=callgrind` from one
connection (`BENCH_CONNECTIONS=1`), as the difference between the
workload run once and three times over, divided by the requests
between; the server's are of the server's process alone, the embedded
ones of the whole benchmark. Two runs of each. Neither workload carries
JSON; where its fewer instructions come from was not taken apart.

The benchmark, `--only ours` and then `--only embedded`, three runs of
each tree, alternated, at the workloads' usual length: operations a
second (rows for the bulk insert), the median and the range. It was run
before an object of more than sixteen keys out of stored order kept a
table of hashes; the objects the workloads store are in stored order
and keep none, and the bulk insert, run again after it, is in the
headline tables above and in "Beside embedded SQLite".

| Workload | server, before | | now | | | embedded, before | | now | | |
|---|---:|---|---:|---|---:|---:|---|---:|---|---:|
| bulk load, statements | 21.5 | 21.5-21.7 | 22.0 | 21.1-22.4 | 1.02× | 23.2 | 22.0-23.5 | 23.5 | 23.0-23.6 | 1.01× |
| bulk insert of JSON documents, rows | 9,670 | 9,544-10,116 | 12,252 | 11,607-12,381 | 1.27× | 21,718 | 20,812-22,803 | 27,924 | 26,348-28,649 | 1.29× |
| session lookup with user (1 connection) | 61,964 | 61,226-63,704 | 63,460 | 38,120-68,260 | 1.02× | 263,840 | 247,897-272,380 | 283,594 | 263,861-284,501 | 1.07× |
| session lookup with user (16 connections) | 96,639 | 93,762-100,399 | 101,573 | 71,453-105,358 | 1.05× | 805,079 | 731,786-903,318 | 891,451 | 782,355-930,242 | 1.11× |
| durable insert (1 connection) | 16,921 | 10,181-17,981 | 16,678 | 11,615-18,066 | 0.99× | 20,105 | 11,044-21,598 | 21,223 | 20,370-24,772 | 1.06× |
| durable insert (16 connections) | 43,473 | 37,612-46,264 | 46,868 | 32,144-46,979 | 1.08× | 51,398 | 51,293-52,812 | 51,525 | 44,480-55,488 | 1.00× |
| rate-limit upsert, durable (8 connections) | 31,700 | 31,397-32,228 | 33,114 | 28,124-34,176 | 1.04× | 43,130 | 41,633-43,783 | 45,391 | 43,422-47,162 | 1.05× |
| rate-limit upsert, unlogged (8 connections) | 57,960 | 57,284-59,993 | 59,093 | 52,826-60,587 | 1.02× | 93,622 | 84,715-97,820 | 95,722 | 93,481-99,067 | 1.02× |
| mailbox page: newest 50 of 5,000 (4 connections) | 16,091 | 15,000-16,719 | 16,275 | 15,948-16,343 | 1.01× | 49,103 | 48,100-50,953 | 41,726 | 40,709-42,986 | 0.85× |
| flag update by key (4 connections) | 18,468 | 17,802-19,262 | 17,637 | 16,510-18,306 | 0.96× | 21,160 | 20,773-21,897 | 22,901 | 22,206-25,843 | 1.08× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 10,523 | 10,516-10,756 | 10,866 | 8,368-11,456 | 1.03× | 20,394 | 15,276-21,521 | 20,104 | 17,851-20,326 | 0.99× |
| count unread of a user's 5,000 mails (4 connections) | 498 | 493-498 | 502 | 487-505 | 1.01× | 638 | 623-643 | 619 | 614-634 | 0.97× |
| full-text search, top 20 (4 connections) | 6,605 | 6,135-7,162 | 7,173 | 6,846-7,336 | 1.09× | 4,858 | 4,699-4,937 | 5,140 | 4,621-5,471 | 1.06× |
| transfer transaction, all into one account (8 connections) | 3,193 | 2,687-3,234 | 3,070 | 2,889-3,359 | 0.96× | 6,804 | 6,604-7,256 | 7,917 | 7,723-9,696 | 1.16× |
| transfer sent whole, as one request (8 connections) | 23,342 | 22,178-24,738 | 23,957 | 23,123-25,066 | 1.03× | 25,015 | 17,716-29,021 | 22,837 | 17,404-28,408 | 0.91× |
| transfer sent whole, all into one account (8 connections) | 23,354 | 22,421-24,361 | 23,150 | 21,704-24,462 | 0.99× | 27,440 | 25,845-32,060 | 29,511 | 27,287-31,204 | 1.08× |
| transfer in a serial transaction, all into one account (8 connections) | 3,406 | 3,398-3,527 | 3,433 | 3,427-3,640 | 1.01× | 16,160 | 15,902-17,626 | 14,792 | 14,431-17,867 | 0.92× |

The bulk insert of 8 kB JSON documents is the one workload that is
mostly JSON, and it is faster by a quarter on both sides, for less CPU
a statement (19.2 ms to 15.6 through the server, 15.4 to 11.3 held in
the process). The CPU for a whole run of the server was 53.9-54.3 s
before and 52.1-56.1 now, and the most memory it held 95.3-98.7 MB and
98.3-99.4.

Nine medians are under what they were, each but one with its range
overlapping the one before it. The one is the embedded mailbox page,
0.85×. It runs while the full-text index of the bulk load is still
being merged beside it ("Nothing became slower", above), and the bulk
insert before it now ends sooner, so that it meets the merging at
another point: an inference, which was not taken apart. Run alone after the load, three runs of each
tree at five times its length, it made 53,111-54,514 pages a second
against 54,424-55,042 (0.98×); and on a tenth of the mails, merged,
six runs of each at twenty times its length, 57,372-65,166 against
64,485-66,948, medians 64,249 and 65,068 (0.99×). The page reads no
JSON, and a build without the change to the sort of rows made
51,715-64,344 there, median 63,390, so the sort is not it either.

### Sorts that need not keep ties

Measured against the tree before it (`main` at 9dc6504), built and run
as in the section above, on the same machine.

A stable sort (`sort`, `sort_by`, `sort_by_key`) keeps the elements
that compare equal in the order they came in, and the standard library
compiles one for each type of element and each way of comparing; an
unstable one (`sort_unstable` and its kin) is smaller. Fifteen sorts
are now unstable, each of elements no two of which compare equal
unless they are equal throughout: names from a directory, in the VFS,
the archive and the engine; the keys of the rows that refer to a row
(`write.rs`); a plan's ranges; the rows of a full-text index as it is
built, by their leading keys and then their place; a summary's groups;
the pages of a checkpoint, by their id; a JSON object's keys when two
objects are compared (`value.rs`); the cluster's databases, loads and
kept files; and the query and headers of a request to an object store,
as it is signed. A sort whose ties are part of the answer stays stable:
the rows of a query's `order_by` (`exec::sort_rows`), a summary's
changes, of which the older of two is kept, a full-text search's
results, and a JSON object's entries (`json::sort_entries`).

Two sorts were not needed. Dropping a table that another refers to
names one such table, and a role is told of one it holds a right on if
there is one: that is now the first such found, not the first after a
sort. Removing a history removes the note that it ended last: the note
is now moved to the end.

An update's or a delete's `order_by` sorted the rows it found once for
each kind of row the statement hands on (`targets` is generic over
it). They are now sorted by their places (`order_of`), once; a place
breaks a tie, so that rows that tie keep the order they were found in,
as the stable sort kept them. A test holds it to that on seventy rows
of four days (`rows_that_tie_in_an_ordered_write_keep_the_order_they_were_found_in`,
in `engine/tests/planner.rs`), and fails when the tie is left to the
sort.

| The `database` binary, bytes | before | now | |
|---|---:|---:|---:|
| default | 3,241,104 | 3,203,952 | -37,152 (-1.1%) |
| `--features tls` | 4,949,760 | 4,912,544 | -37,216 (-0.8%) |
| `--features tls,cluster,objects` | 5,497,752 | 5,454,840 | -42,912 (-0.8%) |
| The native module for Node | 3,078,312 | 3,040,808 | -37,504 (-1.2%) |
| The native module for Python | 2,990,208 | 2,952,848 | -37,360 (-1.2%) |
| The C library (`libhoie_database_embedded.so`) | 2,886,608 | 2,849,136 | -37,472 (-1.3%) |
| The native library for Java | 3,053,048 | 3,015,640 | -37,408 (-1.2%) |

The libraries lose the same 37 kB; with the cluster and object stores,
their five sorts add 6 kB more.

What a request costs, before and now, in instructions, counted as in
the section above (the workload run once and three times over under
`valgrind --tool=callgrind` from one connection, the difference
divided by the requests between), two runs of each:

| | before | now |
|---|---:|---:|
| A session lookup through the server | 27,870-28,048 | 27,917-28,003 |
| A durable insert through the server | 43,797-43,798 | 43,986-45,051 |
| An embedded session lookup | 22,090-22,096 | 22,100-22,134 |
| An embedded durable insert | 41,462-41,495 | 41,517-41,546 |

The embedded rows are up by two tenths of a percent at most (under
90 instructions a request). The server's durable inserts vary from run to run by
more than that: six runs of the tree before, and six of it with both
this change and the one below, ranged over 43,389-44,728 and
43,143-45,072.

The benchmark, `--only ours` and then `--only embedded`, six runs of
each tree, taken in turn with a third tree (the change below) in each
of the six orders of the three: operations a second (rows for the bulk
insert), the median and the range. Every binary was copied afresh just
before (`cat old > new`), for a reason given below.

| Workload | server, before | | now | | | embedded, before | | now | | |
|---|---:|---|---:|---|---:|---:|---|---:|---|---:|
| bulk load, statements | 27.6 | 26.2-28.8 | 28.3 | 27.3-28.9 | 1.03× | 31.2 | 29.6-31.6 | 29.6 | 28.8-31.7 | 0.95× |
| bulk insert of JSON documents, rows | 15,468 | 13,668-17,082 | 15,933 | 13,122-16,785 | 1.03× | 32,781 | 30,300-39,743 | 33,608 | 30,495-35,042 | 1.03× |
| session lookup with user (1 connection) | 93,216 | 87,526-94,579 | 92,481 | 88,061-97,588 | 0.99× | 328,265 | 307,763-386,253 | 360,503 | 287,542-392,149 | 1.10× |
| session lookup with user (16 connections) | 108,488 | 93,972-117,130 | 109,039 | 101,892-114,324 | 1.01× | 932,867 | 595,462-1,111,909 | 799,022 | 719,771-1,117,872 | 0.86× |
| durable insert (1 connection) | 18,122 | 16,806-18,595 | 18,242 | 17,565-18,464 | 1.01× | 16,993 | 16,015-27,918 | 17,836 | 16,670-26,202 | 1.05× |
| durable insert (16 connections) | 44,737 | 32,258-53,149 | 44,774 | 32,777-53,224 | 1.00× | 49,534 | 40,686-67,350 | 45,388 | 41,104-64,893 | 0.92× |
| rate-limit upsert, durable (8 connections) | 33,846 | 25,105-37,495 | 33,267 | 27,366-37,288 | 0.98× | 40,740 | 33,461-55,344 | 42,255 | 36,407-55,023 | 1.04× |
| rate-limit upsert, unlogged (8 connections) | 65,078 | 54,171-71,404 | 62,897 | 57,804-70,898 | 0.97× | 84,200 | 74,501-113,764 | 84,769 | 76,345-108,353 | 1.01× |
| mailbox page: newest 50 of 5,000 (4 connections) | 18,798 | 15,581-20,010 | 17,678 | 17,184-20,532 | 0.94× | 46,449 | 36,742-70,825 | 46,764 | 44,044-68,127 | 1.01× |
| flag update by key (4 connections) | 19,185 | 14,341-22,242 | 17,940 | 17,308-21,691 | 0.94× | 23,216 | 20,709-27,189 | 23,535 | 20,263-27,674 | 1.01× |
| transfer transaction: 2 reads, 3 writes (8 connections) | 11,186 | 9,220-12,138 | 11,037 | 9,919-12,903 | 0.99× | 18,011 | 16,032-25,969 | 17,295 | 15,995-19,046 | 0.96× |
| count unread of a user's 5,000 mails (4 connections) | 588 | 493-622 | 571 | 526-616 | 0.97× | 643 | 608-829 | 675 | 574-818 | 1.05× |
| full-text search, top 20 (4 connections) | 7,488 | 6,442-8,026 | 7,478 | 6,101-8,449 | 1.00× | 4,330 | 3,823-5,839 | 4,904 | 3,799-5,369 | 1.13× |
| transfer transaction, all into one account (8 connections) | 3,473 | 3,099-3,789 | 3,555 | 3,322-3,925 | 1.02× | 9,997 | 9,362-10,737 | 11,114 | 10,735-11,848 | 1.11× |
| transfer sent whole, as one request (8 connections) | 24,195 | 19,302-29,647 | 25,893 | 21,167-27,116 | 1.07× | 28,185 | 22,812-39,299 | 28,283 | 27,293-34,806 | 1.00× |
| transfer sent whole, all into one account (8 connections) | 21,799 | 18,887-30,130 | 20,021 | 14,035-26,916 | 0.92× | 20,755 | 18,160-26,412 | 20,656 | 18,570-29,704 | 1.00× |
| transfer in a serial transaction, all into one account (8 connections) | 3,631 | 3,550-4,460 | 3,827 | 3,692-4,170 | 1.05× | 20,748 | 11,684-26,221 | 21,457 | 16,458-25,604 | 1.03× |

Every range overlaps the one before it, and the medians fall on both
sides of it: nine of the seventeen server workloads and five of the
seventeen embedded ones are under it. The server's memory when idle,
as the benchmark reads it, was 3.77-3.88 MB before and 3.69-3.84 MB
now; the most it held in a run, 98.2-102.9 MB and 97.4-101.1 MB; its
CPU for a whole run, 42.1-47.9 s and 42.6-45.5 s. The embedded runs'
CPU, the benchmark's own included, was 38.1-42.2 s and 37.6-43.6 s.

**A binary written a moment ago is not one written earlier.** A server
started from a binary just written, by the linker or by a copy, held
up to about 1 MB more when idle than one started from a file written
hours before: four starts of each, `Pss` 1,429-2,496 kB from the tree
before, built hours earlier, and 2,527-2,609 kB from this one, just
built; and 2,378-2,571 kB against 2,435-2,582 kB once both were copied
afresh. The page cache holds a
file just written otherwise than one read back, which is an
inference that was not taken further. Two trees compared, one built a
moment ago and the other an hour before, differ by it in memory, and
in the runs above it seemed in speed too: before every binary was
copied afresh, the tree built last came out lower in most of the
embedded workloads, by a tenth or so, though it ran the same
instructions. So the binaries compared are copied afresh together.

**Left out: every task of one type.** The runtime compiles a task, for
each of its two kinds of scheduler, once for each type of work it is
given, and its pool once for each closure given to `spawn_blocking`.
Boxing them all, the work of every task (`Pin<Box<dyn Future>>`) and
every closure for the pool, took 39 kB more off the default build
(3,165,288 bytes with the sorts), 65 kB off a build with TLS and 150 kB
off one with TLS, the cluster and object stores, and 22 kB off each
library, for the same instructions a request. In the runs above, as
the third tree, its server came out under the tree before in fifteen
of seventeen workloads, its durable writes the most (16 connections,
0.87×; the durable upsert, 0.86×), and its embedded database over it
in thirteen of seventeen; earlier sets, before the binaries were
copied afresh, said otherwise in both. A box adds an allocation to
every task started and a call through a pointer to every poll of one,
and the connection's own task is polled for every request. It was
left out until it can be shown to cost nothing.

### What is left

| What is left | What it takes now | What it would give | Cost |
|---|---|---|---|
| **A data file that shrinks.** Pages a load's merges or a delete free are kept for later writes and the file never grows shorter | 1.6 times SQLite's file for the six workloads' rows, and the free pages of the bulk load in the whole run ("The bulk load") | Disk given back after a large delete | Moderate, and risk where there is least room for it: the pages at the end must be moved under the checkpoint's rules |
| **The 8 KiB a connection reads into** is most of the 11.6 kB an open one costs | 8 MB for a thousand idle connections | Half of it, with 4 KiB | A request between 4 and 8 KiB would take two reads from its socket: it was sized so that a small request is one |
| **Allocations in a statement's way.** 24 for an embedded lookup and 130 for a transfer of five statements, a quarter of the transfer's instructions | Counted above | Perhaps a tenth of a transfer's CPU | The answer's rows and names are built as owned values at three levels; it is a change to what the engine hands the session |
| **The reader of debugging information for backtraces** | 0.14 MB of the binary | That much | Not on a stable toolchain: it comes with the standard library as built |
| **Functions of the same code folded into one** by the linker (`-C link-arg=-Wl,--icf=all` to `rust-lld`) | 37 kB of the binary that are second copies of identical machine code (4 kB with `--icf=safe`) | That much | Set for one linker: a build with another, or with the toolchain the crates' `rust-version` names, which links with the system's, would refuse it; and two functions folded into one share an address, which code that compares function pointers would notice |
| **Every task of one type**: the server's tasks and its blocking work boxed ("Left out: every task of one type", above) | 39 kB of the default binary, 150 kB with TLS, the cluster and object stores | That much | Its server's durable writes came out a seventh lower in one set of runs and not in others: to be shown to cost nothing first |
| **A runtime thread for each core, up to four**, with the engine's two | Seven threads when idle, each asleep; a thread's stack is address space until it is touched | Nothing measurable in memory | None worth its risk |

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
  server's share. (An ordinary run has both on the same cores, and on
  one CPU for a workload on one connection.) The workloads on one
  connection then run where it puts them, too.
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

## Bulk inserts of large JSON documents

An editor that saves each document whole, as a snapshot, writes rows
of several kilobytes of JSON, a hundred at a time, into a table with a
foreign key, and skips those it saved before. The benchmark runs that
as "bulk insert: 250 statements of 100 JSON documents of 8 kB, a
foreign key, on conflict do nothing, the log archived (4 connections)"
(`bench/src/documents.rs`). The documents are about 9 kB of JSON text
each, blocks of text with their marks and attributes. Each belongs to
a user by a foreign key, and a tenth of each statement's documents
were in the statement before, so the skip is taken and not only
checked for. Each target that restores to a moment keeps the log it
does so from: this server with an archive (`DATABASE_ARCHIVE`), and Postgres with
`archive_mode=on` and a command that copies each segment and syncs it,
as this server's archive does. SQLite has no such log. Every target
runs it on a server or a file of its own, started for this workload
alone. Each statement is timed from before its documents are made
until it is answered. Beside rows a second, the benchmark reports the
megabytes of JSON a second, the 50th, 95th and 99th percentile and
the longest statement, and the CPU for a statement. The guard holds
the workload in both of its suites, with a ceiling on the 99th
percentile beside its floor on the rate (`bench/thresholds.json`).

What follows is the work in the order it was done, and each part's
figures are of its time; where the workload stands now is in "Where it
stands", at the top. The first pass, measured here and taken apart
under the three headings after this, made the server level with
Postgres and left this database held in the process behind SQLite;
"Documents packed, and made before their turn" and the parts after it
took both ahead.

The first pass: three runs of each on a 4-core Linux machine; medians,
and the range of rows a second. The server and Postgres are of runs of all four
targets one after another; this database held in the process and
SQLite each ran in a benchmark of its own, as the guard runs them,
since in one process SQLite ran after this database and a fifth
slower than on its own. "Before" is the tree as it was before the
changes below, its two targets run three times the same hour with the
same benchmark:

| | rows a second | MB/s of JSON | p50 | p95 | p99 | longest | CPU a statement |
|---|---:|---:|---:|---:|---:|---:|---:|
| this, server, before | 5,093 (4,979-5,176) | 43.7 | 77.3 ms | 99.7 ms | 108.0 ms | 120.3 ms | 27.4 ms |
| this, server | 8,086 (7,141-8,868) | 69.3 | 46.7 ms | 78.8 ms | 101.7 ms | 116.1 ms | 21.2 ms |
| Postgres 16 | 8,080 (7,898-8,133) | 69.3 | 47.5 ms | 75.2 ms | 89.0 ms | 97.4 ms | 25.2 ms |
| this, embedded, before | 5,332 (5,297-5,718) | 45.7 | 73.5 ms | 92.2 ms | 96.1 ms | 99.2 ms | 22.8 ms |
| this, embedded | 12,002 (11,388-12,572) | 102.9 | 33.0 ms | 43.3 ms | 52.1 ms | 56.6 ms | 19.1 ms |
| SQLite, one write connection | 14,955 (14,823-16,027) | 128.2 | 25.7 ms | 33.9 ms | 41.4 ms | 43.7 ms | 11.6 ms |

| Ratio of medians | rows a second | p99 | CPU a statement |
|---|---:|---:|---:|
| this, server ÷ Postgres, before | 0.64× | 1.29× | 1.10× |
| this, server ÷ Postgres, after the first pass | 1.00× | 1.14× | 0.84× |
| this, embedded ÷ SQLite, before | 0.36× | 2.32× | 1.97× |
| this, embedded ÷ SQLite, after the first pass | 0.80× | 1.26× | 1.65× |

The server's ratio before is against the runs of Postgres made the
same hour as those of the tree before: 8,011 rows a second, 83.7 ms at
the 99th percentile, 24.8 ms of CPU a statement. The embedded
database's, before and now, is against SQLite's runs of its own above.
A server's CPU is its own; an embedded target's is the benchmark's
process, the client that makes the documents included.

So after the first pass this server was level with Postgres in rows a
second, at a sixth less CPU, and its 99th percentile was a seventh
longer. Held in the application's process it did four fifths of
SQLite's rows a second, with a 99th percentile a quarter longer, for
two thirds more CPU.

On the continuous build's machine (`.github/workflows/bench.yml`, a
hosted runner of 4 cores) the guard measured the server at 0.99×
Postgres's rate, with its 99th percentile 1.60× Postgres's, and this
database held in the process at 0.62× SQLite's: 112 statements a
second against 204, the 99th percentile 2.63× SQLite's (94 against
40 ms), for 1.50× its CPU.

### What was in the way, and what changed

Found with `perf` over every thread of each process, and with the
steps of a statement, of a commit and of a checkpoint timed one by one
in a run of their own:

- **The benchmark's own documents.** It made each document with
  `serde_json`'s `json!`, which copies every value it is given that is
  not written out in it: each document's blocks were made, then
  copied whole. Made without the copies (the same documents, checked
  byte for byte), a document takes 35 µs and not 65, which on the four
  cores every target shares was 3 ms of a statement. All the figures
  above, before and after, are of the cheaper way.
- **A commit wrote pages out with the turn held.** When more than
  1,024 changed pages wait in memory, a commit writes them to the data
  file. It did so before it let go of the write lock, and the thousand
  pages took 3 ms on average, as long as the rest of a large commit,
  while the next writer waited. It now writes them once it has let go
  of the write lock and, through the server, of its turn too
  (`Database::write_out`): the next writer, on this connection or
  another, goes on meanwhile. A page freed meanwhile is not given out again until the write is
  over, and a panic there stops the database as one inside a commit
  does.
- **Documents were copied, and put in order, inside the turn.** A
  statement's rows were made of copies of its values, and each copied
  document was put in the order its keys are stored in (by length,
  then bytes) with the turn held. The route a large insert takes
  (`server/src/session/load.rs`), which already cut its texts into
  words before taking the turn, now also puts each document in stored
  order before it; the turn moves each document into its row instead
  of copying it, and gives it back in stored form to whatever the
  statement then reads; and the statement is let go of after the turn.
  Checking a document's depth and its order is one walk now, and it
  rebuilds only an object whose keys are out of order.
- **A document was written twice to be stored once.** It was printed
  as text, and the text was then copied in behind its length. It is
  now written where it goes and its length put before it, in about
  half the time.
- **Checkpoints came late, and large.** One is due when the log passes
  8 MB, but the thread that makes them was told only of the first
  commit after the last checkpoint, and otherwise looked four times a
  second. This workload writes over 100 MB of log a second, so its
  checkpoints began at 24 to 37 MB of log. The writes of each, its
  pages to the data file and its log to the archive, slowed the syncs
  of the commits beside them: a commit's sync took 1.5 ms at the median
  and 43 to 66 ms about every half second, and each of those held up
  the four statements then waiting. The commit that takes the log past
  the size now tells that thread at once: checkpoints begin at 9 MB of
  log, and each takes about 40 ms where one took 140.

What each brought, in three runs of each (medians):

| | this, server: rows a second | p99 | this, embedded: rows a second | p99 |
|---|---:|---:|---:|---:|
| Before | 5,093 | 108.0 ms | 5,332 | 96.1 ms |
| With the pages, the documents and their writing changed (the second, third and fourth above) | 8,286 | 102.8 ms | 12,774 | 83.7 ms |
| And with checkpoints made when due (the last) | 8,086 | 101.7 ms | 12,926 | 54.5 ms |

The checkpoints made when due took the embedded database's 99th
percentile from 83.7 to 54.5 ms and its 95th from 66.6 to 47.1, and did
not move the server's, for the reason below. These are of runs of all
four targets, the embedded database second; run on its own on another
day, it did the 12,002 rows a second above.

### What is left

- **Held in the process, on the continuous build's machine**, before
  the packing below, at 0.62× SQLite's rate and 2.63× its 99th
  percentile. There its median
  statement took 24 ms against SQLite's 17, and its 95th percentile
  82 ms against 40: what it loses is in its slowest tenth of
  statements. Its CPU for a statement is 1.5× SQLite's there, less
  than on the 4-core machine above, where it does four fifths of
  SQLite's rate; so what holds it back there is more than the
  processor. The 4-core machine's disk syncs 850 kB, a statement's
  log, in about a millisecond, and the database writes 1.5× SQLite's
  bytes for the same documents: 345 MB to the data file, 229 MB to
  the log and 37 MB to the archive in a run, where SQLite wrote
  506 MB in all. What that machine's slow statements wait for was not
  found: it cannot be profiled from outside a run of the guard.
- **The C library's merging of small blocks, inside the turn**, on
  the 4-core machine. Timed by step there, a statement held the turn
  for 8 ms, 6 of them inserting its rows, and the run was those turns
  end to end. A third of the insert was glibc merging blocks of 160
  bytes or less: it sets those a thread frees aside, unmerged, and
  merges them all when their pool is next asked for a kilobyte or
  more, and the previous statement's documents, freed after its turn,
  were merged by the next turn's first row. With those bins off
  (`GLIBC_TUNABLES=glibc.malloc.mxfast=0`), the database held in the
  process did 15,700 rows a second against SQLite's 14,600 in the same
  benchmark. It was not made a setting: on the continuous build's
  machine this workload did not move with it (111 statements a second
  against 112), and the rest of what is held in the process lost a
  tenth (durable inserts from sixteen connections, 88,500 a second
  against 102,000; 12% on the 4-core machine).
- **The server's 99th percentile**, a seventh above Postgres's. Timed
  inside the server, the steps of a statement once it was decoded (the
  work before its turn, the wait for the turn, the turn, the sync) took
  16 ms on average, of a median statement of 33 ms in that run.
  Decoding the request, which parses its 800 kB of JSON, took 5 ms at
  the median and 28 ms at the 99th percentile, for the same work each
  time; the slow decodes fell inside checkpoints no more often than
  the rest. Decoding a large request on a thread the runtime has moved
  its other tasks off (`in_place`) changed neither the decodes nor the
  99th percentile. What is left looks
  like the four cores, shared by the benchmark's client, the server's
  connections and its checkpoints, as Postgres shares them with a
  process for each connection; it was not looked into further.
- **CPU for a statement.** Held in the application's process this
  database spends two thirds more CPU on a statement than SQLite,
  client included. A profile of that run (`perf`, 1,999 samples a
  second) puts the database's own part at about 9 ms a statement:
  2.2 ms putting the documents in stored order before the turn, since
  their keys come in the order the editor wrote them and each object
  is made again; 4.7 ms in the turn, of which 1.4 ms writes the
  documents into their rows and 0.9 ms copies them again to fit each
  row and its blob; and 1.6 ms letting go of the statement after its
  turn. Checkpoints and
  the pages written out between them add 1.7 ms. The benchmark's
  client makes the documents, 3.5 ms a statement, and for SQLite also
  prints them, about 2.5 ms; SQLite then keeps the text it is given
  once `json()` has checked it. What would take most of the rest: a
  document's stored bytes written before the turn, as its words are
  cut before it, so that the turn only copies them, which changes what
  the engine is handed for a row; a row fitted without copying the
  values it moves out of it; and an object put in order without
  making its map again, which `serde_json`'s map does not offer. The
  first is done, and the last for documents the server parses, below.

### What it cost

Nothing was added that a server can be without, so there is nothing
here to turn off: this is the write path doing less. A commit compares
the log's size before and after its record with the size a checkpoint
is made at, and tells the checkpointing thread once in each log file.
A large insert that has no text to cut into words is looked over for
JSON documents, which decides whether it takes the route above. The
`database` binary is 3,225,352 bytes, 16,576 more than before (0.5%),
and an idle server holds what it held: 3.85 MB, against 3.86 MB, the
medians of nine starts of each. Interleaved runs of each tree found
nothing else that moved by more than its runs differ: durable inserts
from one connection and from sixteen, through the server (five runs of
each, 1.17× and 1.19× of Postgres now, 1.19× and 1.08× before, at
60 µs of the server's CPU an insert both ways) and held in the process
(five runs: 5,008 and 27,621 a second, against 5,066 and 27,591), the
transfers, the bulk load of the mails (three runs: 23.1 statements a
second, against 22.5, at 83 ms of CPU a statement both ways), the
count and the search.

### Documents packed, and made before their turn

What was left above, taken further:

- **Bytes.** The database wrote half as much again as SQLite for the
  same documents, and on a disk limited to 200 MB a second (Linux's
  `blkio` throttle, on the 4-core machine) it lost to SQLite by what
  the extra bytes took to write. A large document is now kept packed
  (`docs/DESIGN.md`, "Rows"), and logged packed, so the log and the
  archive shrink with the data file: the disk counts 366 to 369 MB
  written in a run, where it counted 776 before and counts 506 for
  SQLite (two runs of each). The documents pack to about two fifths.
- **Packing costs time, and the turn is where every writer waits.**
  Packed in the turn, the database held in the process did about
  10,000 rows a second where it did 12,000 without packing. So the
  route a large insert takes (`server/src/session/load.rs`) now also
  writes each document as it is stored, and packs it, on the
  connection's own thread before the turn (`write::documents_ahead`).
  The turn takes those bytes for a row only where the row's value is
  the document they were made of (`row::Ready`): what was made ahead
  saves work, and decides nothing. Timed inside the server, making
  and packing a statement's documents had taken 5.6 ms of the 8.6 its
  turn took.
- **Parsed, then put in order.** Through the server, each document
  was parsed into `serde_json`'s value as it arrived and then put in
  stored order, which made every object whose keys were out of order
  a second time. Each object's entries are now sorted before its map
  is made, and its depth checked on the same walk
  (`value::parse_stored_json`). A hundred of the benchmark's documents
  take 3.9 ms to parse so, against 5.5 ms to parse, check and order
  them (one thread, the server's allocator); in the server, the work
  before a statement's turn went from 8.2 to 5.5 ms. JSON the server
  parses is in stored order whether it is stored or not
  (`docs/PROTOCOL.md`). The database held in the process is handed
  its documents as values, in the order they were made, and still
  puts each in order before the turn.
- **The statement let go of before its answer.** The server let go of
  a bulk load's insert, its documents given back to it, before it
  sent the answer: 4.5 ms of a 40 ms statement, on average. It now
  lets go of it once the answer is sent (`Session::leftover`), on the
  same thread, and gives the request's share of memory back after
  that (`session/budget.rs`). On another thread it took longer: the C
  library keeps a pool for each thread, and memory freed into
  another's is freed under its lock. Eight runs of each, alternated:
  9,944 rows a second against 9,138, the median statement 37.9 ms
  against 41.3, the 99th percentile 77.0 ms against 91.8. Held in the
  process there is no answer to send first, and nothing changed.

On the continuous build's machine, before the last of these, the
guard measured this database held in the process at 22,696 rows a
second against SQLite's 17,437 (1.30×), its 99th percentile 28.6 ms
against 40.2 (0.71×); and the server at 12,948 rows a second against
Postgres's 8,766 (1.48×), its 99th percentile 57.8 ms against 60.5
(0.96×).

Three rounds of the four targets on the 4-core machine, the disk not
throttled, each round the server and Postgres in one benchmark and
the two held in the process each in one of its own; medians, and the
range of rows a second:

| | rows a second | MB/s of JSON | p50 | p95 | p99 | longest | CPU a statement |
|---|---:|---:|---:|---:|---:|---:|---:|
| this, server | 9,415 (9,378-10,056) | 80.7 | 39.6 ms | 69.1 ms | 86.9 ms | 98.3 ms | 19.9 ms |
| Postgres 16 | 7,941 (7,634-8,172) | 68.1 | 48.3 ms | 67.1 ms | 89.0 ms | 99.4 ms | 26.4 ms |
| this, embedded | 19,039 (18,549-19,230) | 163.2 | 19.0 ms | 37.8 ms | 51.1 ms | 55.5 ms | 16.6 ms |
| SQLite, one write connection | 14,096 (13,992-15,539) | 120.9 | 28.2 ms | 33.1 ms | 49.2 ms | 55.8 ms | 10.5 ms |

| Ratio of medians | rows a second | p99 | CPU a statement |
|---|---:|---:|---:|
| this, server ÷ Postgres | 1.19× | 0.98× | 0.75× |
| this, embedded ÷ SQLite | 1.35× | 1.04× | 1.58× |

Both are ahead in rows a second, the server by a fifth and the
database held in the process by a third. At the 99th percentile each
is level with the other on this machine, where the 99th percentiles
of three runs of one target differ by more than a tenth (SQLite's
here, 41.7 to 54.1 ms), and ahead of it on the continuous build's.

What it cost: `serde_core`, the traits `serde_json` is built on, was
named as a dependency of the protocol's crate, and was in every build
already (JSON has since become the protocol's own: "Footprint"). The `database` binary is 31,688 bytes larger than before
(1.0%; each built the same way), and an idle server holds 4.69 MB
against 4.58 MB, the medians of five starts of each, which differ from
start to start by more than that (4.46 to 4.78 MB).

### On a slower disk: what is written, sent as it goes

On the continuous build's machine, with all of the above, the guard
measured the database held in the process at 1.39× SQLite's rate and
1.15× its 99th percentile, the median of three runs that measured
3.77×, 0.87× and 1.15×; and the server at 1.42× Postgres's rate and
0.55× its 99th percentile. That machine's disk is slower than the
4-core machine's. With the 4-core machine's disk held to 100 MB of
writes a second (`blkio`), the same showed there: the database held in
the process ran at 1.39× SQLite's rate, with its 99th percentile 1.66×
SQLite's, 190.5 ms against 114.8. Its slow statements were those whose
sync of the log waited, 60 to 140 ms, behind writes the disk takes a
tenth of a second or more over:

- **The archive's copy of a log file**, eight megabytes or more
  written, and then synced as one.
- **A checkpoint's pages**, written, and then synced as one.
- **Pages written out between checkpoints, again and again.** When
  more pages waited in memory than may, the committing writer wrote
  all of them to the data file. This load's statements copy the
  leaves they insert into, which lie anywhere in the table, and the
  same leaves were copied and written out statement after statement:
  193 MB written to the data file in a run.

The first two now send what they write to the disk a megabyte at a
time as they go (`File::write_back`: Linux's `sync_file_range`, as
Postgres does every `checkpoint_flush_after` bytes), so a sync of the
log waits behind a megabyte at most, and the sync that ends each finds
little left to write. The writer now writes out the pages that have
waited longest, until half as many are left: those just copied, which
the next statement is likeliest to copy again, wait, and the
checkpoint writes each once. The data file is written 136 MB in a run.

Ten rounds at 100 MB/s, each round the tree before this change and
this one held in the process, SQLite, the two through the server, and
Postgres, each in a benchmark of its own; medians, and the range of
rows a second:

| At 100 MB/s | rows a second | MB/s of JSON | p50 | p95 | p99 | longest |
|---|---:|---:|---:|---:|---:|---:|
| this, embedded, before | 7,321 (7,148-7,474) | 62.8 | 31.7 ms | 151.3 ms | 190.5 ms | 197.0 ms |
| this, embedded | 7,763 (7,651-7,895) | 66.6 | 38.6 ms | 102.6 ms | 111.7 ms | 138.7 ms |
| SQLite, one write connection | 5,275 (5,249-5,340) | 45.2 | 89.4 ms | 101.3 ms | 114.8 ms | 173.1 ms |
| this, server, before | 7,559 (7,043-7,728) | 64.8 | 43.5 ms | 121.3 ms | 159.9 ms | 171.4 ms |
| this, server | 7,718 (7,152-7,912) | 66.2 | 44.4 ms | 99.4 ms | 117.4 ms | 128.8 ms |
| Postgres 16 | 6,234 (5,499-6,707) | 53.5 | 52.6 ms | 181.0 ms | 244.7 ms | 269.8 ms |

| Ratio of medians, at 100 MB/s | rows a second | p95 | p99 |
|---|---:|---:|---:|
| this, embedded ÷ SQLite, before | 1.39× | 1.49× | 1.66× |
| this, embedded ÷ SQLite | 1.47× | 1.01× | 0.97× |
| this, server ÷ Postgres, before | 1.21× | 0.67× | 0.65× |
| this, server ÷ Postgres | 1.24× | 0.55× | 0.48× |

Held in the process, the 99th percentile went from 1.66× SQLite's to
0.97×, level with it, and the rate from 1.39× to 1.47×; through the
server, the 99th percentile went from 0.65× Postgres's to 0.48×. The
median statement held in the process is longer, 38.6 ms against 31.7,
and still under half of SQLite's. That fits the disk's work being
spread over the run now, beside more of the syncs, where it was
bunched beside a few; it was not looked into further.

Without the limit the change is not seen: ten runs of the database
held in the process before it and after, alternated, did 16,794 and
16,555 rows a second, with the 99th percentile at 53.3 and 53.9 ms.
The other workloads that write (the bulk load of the mails, durable
inserts, the transfers) moved by less than their runs differ.

On the continuous build's machine, after it, one run of the guard
measured the server at 1.52× Postgres's rate (9,267 rows a second
against 6,096), its 99th percentile 0.87× Postgres's (76.0 ms against
87.6), for 0.62× its CPU; and the database held in the process at
1.09× SQLite's rate (16,135 against 14,812), its 99th percentile 1.33×
SQLite's (42.5 ms against 32.1), for 1.55× its CPU. That runner's disk
was fast: SQLite's 99th percentile there was 32.1 ms, where on the
runner of the run before it was 89.9 to 373.9. What is left of the
tail held in the process, on such a disk, is not the disk's.

The guard now holds the workload to a floor of 1.00× on rows a second
in both suites, so that a change that lets either rival pass it fails;
and to ceilings on the 99th percentile and on CPU a statement a
quarter above the highest of the ratios measured on the 4-core machine
and the continuous build's: 1.65× and 2.00× SQLite's, 1.25× and 0.95×
Postgres's. They were floors of 0.75×, and ceilings of 1.85× and
2.70×, 1.70× and 1.10×.

Left as it is: the log is grown ahead of its records a megabyte at a
time by writing zeros, which end it for a reader (`wal.rs`): 59 of the
134 MB written to the log in a run at the limit. Not writing them
would take a log file used again, as Postgres uses its segments, where
the records of before lie past the end; each record would have to say
which file it is of, a change to the log's format, and it was not
made.

What it cost: a call to the kernel for each megabyte a checkpoint or a
copy writes, and, for each page waiting in memory, its place in the
order they came in, an entry in a queue and one in a map: with the
default limits, a few tens of kilobytes for a database at most. The
`database` binary is 4,152 bytes larger (0.13%, each built the same
way).

### A bulk load's first statements

On the 4-core machine, the disk not throttled, the slowest statements
held in the process were most often the first four, which the four
connections send together: 45 to 60 ms each, where the median
statement took about 21. A profile of their first 70 ms (`perf`, the
benchmark built with frame pointers) was mostly page faults, and most
of those were in packing. Each document's table of where its four
bytes were last seen (`pack.rs`), 64 kB, was asked of the C library
afresh. While a thread's heap grows, as it does while a load starts,
what the C library hands out is memory the kernel has not yet given a
page, and it does not clear it; packing reads a slot before it writes
it, so each page of the table was faulted in twice, first as the
kernel's shared page of zeros and then as a copy, and replacing the
page of zeros made the kernel interrupt the process's other cores to
forget it. A thread now keeps its table from one value to the next,
and a value's places are kept above those of the values before it, so
the table is not cleared between them (`pack::Seen`).

Six runs of each, alternated, held in the process; medians:

| | rows a second | the first four statements, their mean | p99 |
|---|---:|---:|---:|
| before | 16,889 | 49.6 ms | 51.7 ms |
| this | 17,509 | 34.6 ms | 41.3 ms |

Through the server, five runs of each: 9,149 rows a second against
8,391, the 99th percentile 87.7 ms against 95.9. Held in the process
the slowest statements are now spread over the run, not the first
four.

What it cost: 64 kB for each thread that has packed a value, kept
until the thread ends. The `database` binary is 560 bytes larger.

### A log file let go of, on a disk that discards

On the continuous build's machine, after the change above, the guard
measured the database held in the process at 2.07× SQLite's 99th
percentile, the median of three runs that measured 2.07×, 6.68× and
1.03× (124.2, 433.6 and 62.3 ms, against 60.0, 64.9 and 60.2). On the
4-core machine, past the first four, the slowest statements came
together: the four connections' statements waited at once, 50 to
110 ms, for their syncs of the log. Traced (`perf`, the kernel's `ext4`
and `fdatasync` events), each such wait began as the checkpoint deleted
the log file it had passed, eight to nine megabytes. That machine's
disk is mounted with `discard`, so the file system tells the disk of
each block a file held as it frees it, about 57 ms for such a file, and
the syncs of the log waited behind it. Deleting the file a megabyte at
a time was tried, and the waits were more: each piece costs the disk
nearly what the whole does.

A checkpoint now keeps a log file it lets go of, as Postgres keeps its
segments: renamed out of the log, written over with zeros a megabyte
at a time, each sent to the disk as it is written, and synced, it is
the spare, and the next file the log begins is the spare
(`wal::let_go`). No block is freed. Its zeros end the log for a reader
as the zeros a file is grown by do, so the log's format is as it was,
and that is the log file used again that "Left as it is" above did
without. Another file let go of while there is a spare, or one longer
than 64 MB, is deleted as before.

Ten runs of each, alternated, held in the process, on the 4-core
machine; medians, and the range of rows a second. The disk's work is
that of the whole run (`/proc/diskstats`), the benchmark's removal of
its directory at the end among it:

| | rows a second | p50 | p95 | p99 | longest | written to the disk | discards, and the disk's time on them |
|---|---:|---:|---:|---:|---:|---:|---:|
| before | 19,048 (15,958-20,637) | 19.7 ms | 31.9 ms | 38.6 ms | 46.1 ms | 341 MB | 217, 156 ms |
| this | 20,580 (19,287-21,466) | 18.1 ms | 28.8 ms | 36.6 ms | 42.2 ms | 389 MB | 164, 115 ms |

The highest 99th percentile of the ten went from 132.7 ms to 55.1, and
the lowest rate from 15,958 rows a second to 19,287. Through the
server, six runs of each: 9,305 rows a second against 8,842, the 99th
percentile 82.3 ms against 83.4, and the lowest rate 9,169 against
7,739.

On the continuous build's machine, after it, one run of the guard
measured the database held in the process at 1.43× SQLite's rate
(24,965 rows a second against 17,511) and 0.64× its 99th percentile
(25.6 ms against 40.2), and the server at 1.50× Postgres's rate
(12,801 against 8,547) and 0.82× its 99th percentile (53.5 ms against
64.9). That runner's disk was faster than that of the run that failed
(SQLite's 99th percentile 40.2 ms there, against 60.0 to 64.9). The
next run, on a runner whose disk was slower (SQLite's 99th percentile
115.7 ms), measured 1.70× SQLite's rate (14,094 rows a second against
8,269) and 0.85× its 99th percentile (98.7 ms against 115.7), and the
server at 1.91× Postgres's rate (10,764 against 5,645) and 0.19× its
99th percentile (62.1 ms against 327.3). Two runs show the tail held
in the process can be ahead of SQLite's there on a fast disk and a
slow one, not that it always is.

What it cost: a database keeps one more file in its data directory, as
long as a log file has been, about 9 MB with the default checkpoint
size and 64 MB at most. The zeros are now written by the checkpoint,
not by the commit that grows a file, and there are more of them: all
of each file kept, where a file was grown by about half of it: 48 MB
more written to the disk in a run, 14%. The `database` binary is 4,232
bytes larger.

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

That table is of the day TLS was added. Since the server is built as
one unit ("Footprint") every size in it is smaller, and so is what TLS
adds: built with `tls` the binary is 4,945,144 bytes where the ordinary
build is 3,200,752, so 1.7 MB larger where it was 2.1; it holds 4.5 MB when
idle and 5.3 MB once it serves a certificate; and an open connection
costs it 11.6 kB in the clear and 19.5 kB under TLS, still 8 kB more.

## What a cluster costs

A cluster is a build of its own (`--features cluster`), and two
questions follow: what a server on its own pays for the feature's
existing, and what a cluster pays for being one. Both measured on one
4-core machine, commits synced to disk, the shared directory a local
one.

### A server on its own: nothing that can be measured

A build without the feature has none of its code. Against `main` as it
stood when this was merged into (`9c8ea1f`), each built by
`cargo build --release --locked -p hoie-database` and its features:

| | `main` | without `cluster` | with `cluster` |
|---|---:|---:|---:|
| Server binary | 3,198,912 B | 3,206,672 B | 3,525,016 B |
| With TLS | 4,947,128 B | 4,959,736 B | 5,321,848 B |
| Memory when idle | 3.8 MB | 3.8 MB | 3.8 MB |
| CPU for a session lookup, 1 connection | 24.5 µs | 24.5 µs | 24.5 µs |
| The same, 16 connections | 15.7 µs | 15.2 µs | 15.8 µs |
| CPU for a durable insert, 1 connection | 65 µs | 55 µs | 60 µs |
| The same, 16 connections | 60 µs | 62 µs | 58 µs |
| CPU for a transfer of five statements | 235 µs | 222 µs | 218 µs |

The 7.8 kB a build without the feature gained is what it needs to say
no: the three requests of protocol version 9 read and refused by name,
the settings read so that a server asked to be one of a cluster does
not start as something else, the pool's rule for a connection answered
`Unavailable`, and the restore that keeps tables with no rows. The CPU
figures are the middle of three runs of `bench/` on each, taken in
turn; on every workload the three builds' ranges overlap, so no
difference is claimed in either direction. The memory is what `bench/`
reads before its first request.

A build with the feature, run as a server on its own, was 326 kB
larger then. With what the phases of `SCALING.md` have added to it
since, it is 1.9 MB larger: 5,136,472 B against 3,214,456 B. What it
does more for each request is nothing, and for each
writer one read of a flag. A connection's task is the size it was
(`a_connection_s_task_stays_small`): what a cluster awaits is behind a
pointer.

### A cluster

`what_a_cluster_costs` in `server/tests/cluster.rs` makes these: two
servers and a router in one process, rows of a kilobyte.

| | |
|---|---:|
| A database created, connected to, and its first request answered | 4.4 ms |
| A row by its key, to the server itself | 46 µs |
| The same through the router | 53 µs |
| A connection to a database that is awake, and a row read | 0.6 ms |

The router costs each request **about 7 µs**, a seventh of the
shortest request there is: one more pass through the loopback and one
copy. Between pods it is one more hop of the cluster's network, which
this does not measure.

Waking a database, from the connection to the first row. These and
what follows of waking were measured again once a layer's pages were
packed (`DESIGN.md`, "Pages in the archive"), on the same machine:

| Data file | from the file its server kept | from the archive, on a server that has none of it |
|---:|---:|---:|
| 1 MB | 3.6 ms | 4.5 ms |
| 98 MB | 3.8 ms | 5.3 ms |
| 980 MB | 4.2 ms | 6.2 ms |
| 4,783 MB | 5.3 ms | 10.6 ms |

And letting one go: 2 to 4 ms whatever its size, kept or not; but the
first time after a load, up to 0.06 s for a hundred megabytes, 0.3 s
for a gigabyte and 1.2 s for more than four, which is the checkpoint
that hands the archive the pages the load wrote last. That took 8.7 s
for four gigabytes before a layer's pages were packed. The rows here
are a kilobyte of one letter, and a page of them packs to a few
hundred bytes, so what this run writes to the archive and reads from
it is far less than it would be of rows that differ.

From the kept file the cost is three records written to the catalog,
a rename and the opening of the file. From the archive it is those,
and the reading of what says which of the archive's files hold which
pages: six bytes for each page written since the database's last
base, and no page (`DESIGN.md`, "Pages in the archive"). Neither grows
with the database, where G1 of `SCALING.md` asks for half a second
whatever the size. Before the archive held pages, a database was
copied from it whole: 14 ms for a megabyte, 461 ms for a hundred and
3.7 s for a gigabyte, and as much again in writes for the base of the
history that carried it on.

What is not here when a database wakes is read when it is asked for.
After waking on a server that had none of it, the largest of them:

| | time | on the server's volume afterwards |
|---|---:|---:|
| Woken, and one row read | 11 ms | 0 MB |
| 2,000 rows by their keys, from all over it, the first time | 0.09 ms each | 28 MB |
| The same rows again | 0.05 ms each | 28 MB |
| Every row counted | 5.4 s | 4,783 MB |

**A database larger than its server.** The same, on servers told to
keep 400 MB of their databases' pages (`DATABASE_PAGES_MB=400`), a
twelfth of the database: woken and a row read in 11 ms with nothing on
the volume; the 2,000 rows at 0.09 ms each the first time and 0.05 ms
again, with 28 MB on the volume; every row counted in 10.3 s, with 398
MB on the volume at the end. The count reads every page from the
archive once and lets go of what it read before, so it takes about
twice what it takes a server that keeps them all. The archive here is
a directory on the same disk; in an object store each page not yet
here is a request ("In an object store"). G1 names a database of a
terabyte on servers that hold a tenth of it: that was not run here,
where the disk has 56 GB free.

### In an object store

With `objects`, the archive and the catalog are in an object store,
and each step that read or wrote the shared directory is a request.
What a store takes to answer one is the store's and the network's:
tens of milliseconds for Amazon's S3 from within its region, by its
own account, and not measured here, where there was none to reach. So
this counts requests, which are the same wherever it runs, against the
stand-in store of the tests (`what_a_cluster_costs`, built with
`cluster,objects`), and times them with each request held as long as a
store takes:

| | Requests of the store | And the database's bytes |
|---|---:|---|
| A database created, connected to, and answered | 34 | its first base written |
| A connection to a database that is awake | 2 | none |
| A request to a database that is awake | 0 | none |
| A database let go | 9 or 10 | the last of its log written |
| Woken from the file its server kept | 17 or 18 | none, at any size |
| Woken from the archive, 1 MB | 30 | the pages its first request reads |
| Woken from the archive, 98 MB | 51 | the same |
| Woken from the archive, 980 MB | 53 | the same |

What a wake costs is how many of its requests wait on one another, not
how many there are. Each request of the stand-in was held 20 ms here
before it was answered, as a store across a network takes, while the
databases were let go, woken and read (`CLUSTER_STORE_MS=20`); each
database was let go and woken five times, each wake carrying on the
history of the one before; the middle of the five, and the least and
the most:

| Woken, and a row read, each request held 20 ms | Before | Now |
|---|---:|---:|
| From the archive, 1 MB | 832 ms (625 to 997) | 357 ms (317 to 360) |
| From the archive, 98 MB | 1,293 ms (1,084 to 1,460) | 360 ms (320 to 363) |
| From the archive, 980 MB | 1,433 ms (1,276 to 1,603) | 359 ms (322 to 364) |
| From the file its server kept, 1 MB or 98 MB | 355 ms | 315 ms |
| Let go, a database whose server keeps none of it | 129 to 131 ms | 128 to 130 ms |

So a database taken up by a server that has none of it answers its
first request within G1's half second (`SCALING.md`) against a store
that takes 20 ms a request, at any size measured, where it took 0.8 to
1.4 s and more with every layer and every history it was carried
through. Before, the wake's requests were made one after another: the
catalog's record read twice, the servers' records one by one, each
history listed and each of its layers and its base opened in turn,
twice (once to take the database up, once by the database it then
was), a log file read twice, and the new history's three files written
in turn. Now it waits on 17 requests one after another, six of them in
the archive, however many layers and histories there are (`DESIGN.md`,
"Pages in the archive" and "What servers share, in an object store").
Where the store answers at once, its requests are made one after
another, as before, and nothing is lost: 6.6 to 7.6 ms and 10.1 to 10.9
ms at 1 and 98 MB against the stand-in, where the build before took 9.2
to 12.1 and 13.6 to 15.1 ms, two runs of each in turn; and 9.6 and 9.7
ms with the archive in a directory, against 9.7 and 9.2.

What is read after the wake, with each request held 20 ms, at 980 MB:

| | Before | Now |
|---|---:|---:|
| 2,000 rows by their keys, from all over it, the first time | 0.09 ms each | 0.21 ms each |
| The same rows again | 0.06 ms each | 0.05 ms each |
| Every row counted | 1.1 s | 1.1 to 1.2 s, three runs |

These rows are a kilobyte of one letter, which packs to almost nothing:
every layer is under 8 MiB, and the build before fetched each whole as
it opened it, in the wake. Now a file of 8 MiB or less is fetched
whole at its first read, so that the first reads of each layer pay
what the wake did, and the wake does not; a larger one is read 128 KiB
at a time where it is read here and there, and 8 MiB at a time where it
is read in order. Before, every read of a larger file fetched 8 MiB:
at tens of megabytes a second from S3, a page read would have taken
longer than its request. Rows that pack as real rows do were not
measured against a store here.

The wake from the archive copies nothing, so its requests do not grow
with the database; they grow with what there is to open, a request for
each layer and two for one that may be larger than 128 KiB, made at
once. Each of the five wakes measured carries on the one before, and
the larger databases have more layers from their load: that is why the
980 MB takes 53 requests where the megabyte takes 30. Before the archive held
pages, a database was copied when it woke: 25 requests for the
megabyte and 55 for the 98, one for every 8 MB read and one for every
8 MB written, and more with every megabyte.

Placing a database used to read every database's record, to count
what each server had: unnoticed in a directory, and with a store 46
requests of the 74 a wake then made in a cluster of 23 databases, more
with every database. Each server now says how many it has, in its own
record, and a router reads those, at once: the count above does not
grow with the cluster, nor its time with the servers.

A checkpoint sends what the pages pack to, and every body sent is
hashed with SHA-256, by code that is written for size and does about
250 MB a second. A wake sends nothing of the database's, so it has no
body of that size to sign.

The builds, by `cargo build --release --locked -p hoie-database`, before
a wake asked the store what it could at once and since:

| Features | Before | Now |
|---|---:|---:|
| none | 3,214,672 B | 3,214,640 B |
| `objects` | 3,309,928 B | 3,311,608 B |
| `cluster` | 5,716,576 B | 5,796,992 B |
| `cluster,objects` | 5,821,528 B | 5,921,632 B |
| `tls,cluster` | 7,880,672 B | 7,959,984 B |
| `tls,cluster,objects` | 7,996,384 B | 8,099,304 B |

A build without `cluster` is what it was, to 32 bytes. With it, the
wake that asks at once is 80 kB: the opening of a history's pages by
listing and opening all at once (15 kB of code), the threads it runs
them on, the new history's files written together, and the files a
layer is read from when first asked. With `objects`, 20 kB more: an
object's end fetched with its beginning, a listing that stops at a
name, the stretches an object keeps and how long its requests take, of
which a server with `objects` and no cluster has 1.7 kB.

When `objects` came in, a build without the feature was 1.2 kB larger
than before it existed: the words it refuses an `s3://` place with.
The feature is about 95 kB on a server of its own, 104 kB in a
cluster's and 109 kB with TLS: the requests, their signing, and reading
the answers. It adds no dependency.

### On machines of their own: G1 and G2, ready to run

G1 and G2 of `SCALING.md` cannot be shown on one machine: G1 asks for a
terabyte in one database, on servers whose volumes hold a tenth of it,
with the archive in an object store; G2 for the durable write rate of
twelve servers against three, with clients that are not what limits
them. `bench/cluster/run.sh` makes both runs, from one machine that
reaches the others by ssh:

```sh
cp bench/cluster/machines.env.example bench/cluster/machines.env   # and fill it in
bench/cluster/run.sh build && bench/cluster/run.sh deploy
bench/cluster/run.sh all     # g2 3, g2 12, the ratio, then g1 12
```

Each step starts a cluster of its own under a prefix of its own in the
bucket: servers with `DATABASE_ARCHIVE` and `DATABASE_CLUSTER` in the
store, `DATABASE_WARM_MB=0` (a shard let go is not kept), placement by
load off (`DATABASE_BALANCE_SECONDS=0`, so that nothing moves while it
is measured), the log of each part on three servers (`DATABASE_COPIES`,
3 by default); and a router on each client machine.

- **G2** (`g2 3`, `g2 12`, `ratio`): the database `bench` of 128 shards
  (42 or 43 on each of 3 servers, 10 or 11 on each of 12), YCSB's
  records loaded once from the first client machine, then workloads A
  and F from every client machine at once (`bench-standard --ycsb
  --only sharded` with `BENCH_ROUTER`, `BENCH_YCSB_LOADED=1`, and
  `BENCH_CLIENT` to give each machine its own draw of records). Half of
  each workload's requests are writes, each durable on a majority of
  three servers before it is answered; `ratio` adds the machines'
  rates and prints the writes a second at twelve against three, where
  G2 asks 3.2 times.
- **G1** (`g1 12`): `bench-standard --big` (`big.rs`) makes the
  database `big` of 64 shards, loads `G1_GB` gigabytes of rows of a
  kilobyte that differ, on servers that keep `PAGES_MB` of pages each;
  then lets three shards go, one at a time, and times a connection to
  each through the router and its first row: G1's take-up, on a server
  that has none of it; then 2,000 rows read by their number from all
  over the database, the first time and again; then every row counted,
  on every server at once. And each server's volume afterwards.

**What it needs**, for the figures G1 and G2 name:

| | How many | Each |
|---|---:|---|
| Servers | 12, the first 3 of which are the cluster of 3 | 4 cores, 16 GB, a volume of 100 GB or more at `DATA_DIR` (an SSD; on AWS, m6i.xlarge with 100 GB of gp3, or m6id.xlarge with its own) |
| Client machines | 4 | 8 cores (c6i.2xlarge), a router and the benchmark each |
| An object store | 1 bucket | S3 in the machines' region (or anything that speaks it: `DATABASE_OBJECTS_ENDPOINT`), holding up to 1.5 TB during the run |
| A key | 1 | may list, read, write and delete under the bucket's prefix, and abort multipart uploads; given as `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN` for one that expires, which must outlast the run: G1's load is about an hour) |
| A network | 1 | every machine in one region and one zone, each reaching the servers on `PORT` and the routers on `ROUTER_PORT`; this machine reaching every one by ssh, without a password |

With `G1_GB=1000` and `PAGES_MB=80000`, each server keeps at most 80
GB of the terabyte's pages, beside its log. `run.sh` writes the key to
a file only its user reads on each machine, and never on a command
line. Results are kept in `bench/cluster/results`, which is not
committed: their figures go here, with the machines and the versions.

**Checked here, at a small scale.** `bench/cluster/check-here.sh` runs
every step of `run.sh` on this one machine, each machine a process with
a port and a directory of its own, against a MinIO server started
here: G2 on two servers and on four, the ratio, and G1 with 0.3 GB on
four servers keeping 100 MB each. Every step ran and printed its
figures: three shards let go and woken in 42 to 85 ms, 2,000 rows read
at 1.2 ms each the first time and 0.16 ms again, every row counted in
0.6 s, and 78 to 102 MB on each server's volume. The figures are of
four cores shared by everything and say nothing of G1 or G2: G2's ratio
was 0.35 there, four servers doing less than two on the same cores.
What it showed is that the run is one command. The measurement itself
has not been made, for want of the machines.

### Against what a serverless database is asked for

Targets taken from what providers publish, and what was measured
here. The provider figures were not measured, and are not guarantees
of theirs.

| | Reference | Target | Here |
|---|---|---|---|
| Provisioning | Neon, about 1 s | ≤ 1 s | **7 ms**, to the first request answered |
| Cold start | Neon, about 500 ms | ≤ 500 ms | **7 to 9 ms** from a kept file, at any size measured. From the archive: 14 ms at 1 MB, 461 ms at 98 MB, **3.7 s at 980 MB** |
| Resume | Aurora, about 15 s | ≤ 500 ms | the same thing here as a cold start: the row above |
| Idle compute, for a database | none charged | none | **none**: a database asleep is on no server. Its file may be kept on a volume |
| Idle compute, for the cluster | none allocated | none | **not none**: one server (3.8 MB, no CPU when nothing happens) and one router are what listens |
| Noticing that capacity is needed | Neon, 5 s | ≤ 1 s | for a database to be on a server at all, **no delay**: the connection is the signal. For more servers, **15 s or more**, which is Kubernetes' |
| Capacity set by hand, for a database | none | none | **none**: a name and a password |
| Scaling done by hand | none | none | **none** between the limits the autoscaler is given |

Where the target is not met, and why:

- **A cold start from the archive, above about 100 MB.** It copies
  the database, and at the rate measured here half a second is about
  a hundred megabytes. Three things bring a large database under the
  target, in rising cost. A server that kept the file is asked first,
  which is the case this was built for and covers a database that
  sleeps and wakes on a cluster whose servers stay. `DATABASE_WARM_MB`
  raised to the volume's size makes that the rule. And pages fetched
  on demand, with the file filled in behind, would make any wake cost
  what its first query touches: that is a change to how the engine
  finds a page, not to the cluster, and is not made here.
- **The cluster's own floor is not zero.** A provider's is not
  either: something of theirs holds the socket a sleeping database's
  client connects to. Theirs is shared among customers and not
  billed; here it is one router and one server of a few megabytes,
  which do nothing while nothing happens.
- **More servers within a second.** Two things stand in the way, and
  neither is this server's. Kubernetes' autoscaler looks every 15
  seconds at figures its metrics server gathers every 15, so a rise
  is acted on after 15 to 30 seconds whatever is asked of it; and a
  server it then starts is a pod to schedule and a volume to attach
  before it is a process. A controller of our own that watched load
  each second would still wait for the pod. What can be had at once
  is had: a database's share of its server is not allotted, so a
  database that needs more of the cores its server has takes them
  with no step to notice or to grant. What it cannot have is more
  than one server's worth: a database has one writer.

### Against Aurora DSQL, by what AWS publishes

Aurora DSQL runs nowhere but in AWS and was not run. This is what AWS
says of it, read in December 2026, beside what was measured here. AWS
states what it does and what its limits are, and gives no time for
either of the two things a time was wanted for.

| | Aurora DSQL, as AWS states it | Here |
|---|---|---|
| Provisioning | "in a few minutes" in the announcement of its release; "in seconds" in a later post of AWS's about another product; its SDK examples wait up to five minutes | 7 ms, to the first request answered |
| Cold start, and resume | not stated | 7 to 9 ms from a kept file; from the archive 14 ms at 1 MB and 461 ms at 98 MB |
| Idle compute, for a database | none charged: "an idle cluster automatically scales to zero"; storage is charged apart | none |
| Idle compute, for the cluster | none that a customer sees | not none: one server and one router |
| Noticing that capacity is needed | not stated | no delay for a database; 15 s or more for a server |
| Capacity set by hand | none | none for a database |
| Scaling done by hand | none | none between the autoscaler's limits |

So the two rows with a time in them cannot be compared: AWS's two
statements on provisioning do not agree with each other, and it
states no cold start. The row that is lost is the one above: what
listens for a sleeping database there is AWS's, shared among its
customers and charged to none; here it is a router and a server that
the operator runs. What AWS does state, and this has no like of, are
limits: 3,000 rows and 10 MiB changed in a transaction, five minutes
for a transaction, sixty for a connection, and 10,000 connections to a
cluster unless more are asked for.

Sources: `aws.amazon.com/rds/aurora/dsql/pricing/`,
`docs.aws.amazon.com/aurora-dsql/latest/userguide/CHAP_quotas.html`,
`aws.amazon.com/blogs/aws/amazon-aurora-dsql-is-now-generally-available/`,
`aws.amazon.com/blogs/aws/announcing-amazon-aurora-postgresql-serverless-database-creation-in-seconds/`,
`docs.aws.amazon.com/aurora-dsql/latest/userguide/single-region-aws-cli.html`.

### Against rqlite, for what it takes

rqlite 10.8.1, a single node, at the settings it ships with, against
this server as the one server of a cluster behind its router: the six
workloads the SQLite family runs (`FAMILY`). Median of three runs
taken in turn, the least and most in brackets, on a 4-vCPU Intel Xeon
at 2.30 GHz (a Firecracker VM), 15.7 GB of memory, ext4 on a virtio
disk, Linux 6.18. Commits synced.

```sh
target/release/bench --only cluster,rqlite --cluster-binary target/release/database-cluster \
  --workload "<each of the six FAMILY names>"
```

| | server | router | both | rqlite | rqlite / both |
|---|---:|---:|---:|---:|---:|
| Memory when idle | 2.6 MB (2.5–2.8) | 1.6 MB | 4.2 MB | 26.8 MB (26.6–27.3) | 6.4× |
| Memory after the run | 11.9 MB (11.8–12.1) | 2.1 MB | 14.0 MB | 55.7 MB (51.4–60.8) | 4.0× |
| Most memory held | 14.7 MB (14.6–14.9) | 4.9 MB | at most 19.6 MB | 66.5 MB (65.1–70.2) | at least 3.4× |
| CPU for the whole run | 5.4 s (5.0–5.5) | 4.1 s (4.0–4.3) | 9.5 s | 20.5 s (19.0–23.9) | 2.2× |
| Data on disk | 6.3 MB | | 6.3 MB | 10.4 MB (9.6–10.6) | 1.7× |
| Log on disk | 0.0 MB | | 0.0 MB | 193.7 MB (171.2–222.6) | |
| Binary | 3,584,832 B, both roles | | | 36,634,168 B | 10.2× |

The router's memory was read from `/proc` five times a second beside
the benchmark, which measures the server alone; its most is resident
memory, which counts pages it shares with the server, so the sum is
an upper bound. rqlite's log is its Raft log.

| Workload | cluster | rqlite | cluster / rqlite |
|---|---:|---:|---:|
| Session lookup, 1 connection | 11,067 /s (11,029–13,407) | 4,720 /s (3,502–6,370) | 2.3 |
| Session lookup, 16 connections | 69,495 /s (63,402–94,908) | 21,104 /s (20,390–21,123) | 3.3 |
| Durable insert, 1 connection | 4,436 /s (3,992–4,539) | 1,296 /s (1,214–1,533) | 3.4 |
| Durable insert, 16 connections | 24,782 /s (24,295–25,357) | 9,607 /s (8,610–11,097) | 2.6 |
| Transfer, 8 connections | 4,959 /s (4,329–6,092) | 4,711 /s (4,575–5,742) | no difference: the ranges overlap |
| Transfer, all into one account | 1,529 /s (1,332–1,541) | 4,715 /s (4,103–5,674) | **0.32** |

The last row is rqlite's. The two transfers are not the same work, as
the rqlite target says of itself: rqlite has no transaction that
spans requests, so its transfer is one request of three statements,
and this server's is a transaction of five that a client holds open.
Contention then costs rqlite nothing and costs this a factor of
three. Sent whole, as one request, the same contended transfer is
what rqlite's is nearer to. That was not run in this comparison:
"Where it stands" records it for a server on its own, on that
section's machine, at a median of 16,242 a second over six runs
(12,504 to 18,917).

### Against CockroachDB, for speed

CockroachDB 26.4.2, `cockroach start-single-node --insecure`, at the
settings it ships with: its Raft log synced, 128 MiB of cache,
serializable isolation. The same machine and the same three runs;
`--only cockroach` is the Postgres target's statements sent to it.

```sh
target/release/bench --only cluster,cockroach --cluster-binary target/release/database-cluster
target/release/bench --only ours,cockroach
```

| Workload | cluster | CockroachDB | cluster / CockroachDB | server on its own / CockroachDB |
|---|---:|---:|---:|---:|
| Session lookup, 1 connection | 11,598 /s (10,097–11,631) | 1,197 /s (1,132–1,301) | 9.7 | 14.9 |
| Session lookup, 16 connections | 79,316 /s (56,036–84,485) | 6,280 /s (5,162–6,670) | 12.6 | 16.8 |
| Durable insert, 1 connection | 4,229 /s (3,782–4,505) | 981 /s (977–1,014) | 4.3 | 5.7 |
| Durable insert, 16 connections | 27,320 /s (25,149–28,179) | 5,822 /s (5,417–6,255) | 4.7 | 4.7 |
| Rate-limit upsert, durable | 18,180 /s (15,281–18,293) | 2,938 /s (2,649–3,243) | 6.2 | 5.7 |
| Mailbox page | 14,702 /s (13,199–14,962) | 1,183 /s (1,169–1,210) | 12.4 | 14.0 |
| Flag update by key | 9,377 /s (6,309–10,235) | 2,324 /s (2,301–2,339) | 4.0 | 4.8 |
| Transfer transaction | 5,977 /s (5,849–6,112) | 1,319 /s (1,309–1,487) | 4.5 | 5.1 |
| Count unread of 5,000 | 485 /s (480–488) | 37.0 /s (35.8–37.2) | 13.1 | 12.0 |
| Transfer, all into one account | 1,429 /s (1,356–1,581) | 351 /s (305–356) | 4.1 | 7.3 |

The last column is from the second command, where CockroachDB's own
figures differ a little from those shown.

Four workloads were not run on CockroachDB, and are not counted for
or against it: the unlogged upsert (it has no unlogged tables, and
makes an ordinary one where asked); full-text search (`setweight():
unimplemented: this function is not yet supported`), so its mails
were loaded without a search index and its bulk load is not timed;
and the two transfers sent whole (`multiple mutations of the same
table "accounts" are not supported unless they all use INSERT without
ON CONFLICT`), whose setting to allow them was left as shipped. No
transfer had to be tried again for a conflict in any run.

| Whole run | cluster server | router | CockroachDB |
|---|---:|---:|---:|
| Memory when idle | 2.7 MB (2.6–2.8) | 1.7 MB | 399.9 MB (399.0–419.6) |
| Memory after the run | 49.2 MB (48.9–50.0) | 3.1 MB | 2,420.7 MB (2,411.1–2,677.8) |
| Most memory held | 88.4 MB (87.0–88.9) | 5.1 MB | 2,976.5 MB (2,936.7–2,990.7) |
| CPU for the whole run | 53.1 s (52.5–54.3) | 7.3 s (7.1–7.7) | 235.8 s (231.3–236.4) |
| Data files on disk | 947.4 MB (928.6–956.6) | | 1,238.4 MB (1,234.1–1,241.4) |
| Log files on disk | 0.0 MB | | 378.3 MB (377.3–378.3) |
| Binary | 3,584,832 B | | 355,408,456 B, and 16 MB of libraries |

**The disk is CockroachDB's.** 1,024 MB of its data files is an empty
file a new store sets aside against a full disk. What it holds is
about 214 MB and 378 MB of log, 0.6 GB against 0.95 GB here. Some of
that is its mails having no search index where these have one, and
how much was not measured. Its CPU for the run covers ten workloads
and a load without that index, against sixteen and the indexed load.

**What this does not say.** One CockroachDB node was set against one
server behind one router. CockroachDB is made to be several nodes
that each hold a copy and agree on every write, and here it carried
what that takes without the use of it; a cluster of this server keeps
one copy of a database and waits for its server if that dies. So
this is the cost of a request to each as a single node on one
machine, where client, router and both servers shared four cores.
Nothing here measures either with several nodes: not replication,
not what a node's death costs, not how either spreads load.

### TPC-C and YCSB, one node each

The cluster's design (`SCALING.md`) is measured by TPC-C and YCSB,
and its phase 0 is where each stands before any of it is built.
`bench-standard --tpcc` and `bench-standard --ycsb` run them
(`bench/src/bin/bench-standard`, a program of its own beside `bench`,
so that the benchmark guard's program holds none of it). The design asks for these on three servers
against CockroachDB and TiDB; what is here is one node of each target
on one machine, the 4-core machine of "Against rqlite", with client and
servers on the same cores, commits synced, and each server at the
settings above: this server's 32 MB page cache, Postgres 16 with
`shared_buffers=64MB` at read committed, CockroachDB 26.4.2 as it
ships. TiDB was not run here (see "TiDB, spoken to by the benchmark"
below). Median of
three runs taken in turn, the least and most in brackets.

```sh
BENCH_TPCC_WAREHOUSES=4 BENCH_TPCC_SECONDS=60 target/release/bench-standard --tpcc --only ours,cluster,postgres,cockroach --cluster-binary target/release/database-cluster
target/release/bench-standard --ycsb --only ours,cluster,postgres,cockroach --cluster-binary target/release/database-cluster
```

**TPC-C**, at its standard mix, 4 warehouses (about 200 MB on disk
each here), 16 terminals with no keying or thinking time, for 60
seconds. Each transaction is written as an application of each server
would write it, one request a statement: `Client::transaction` here;
`BEGIN` with `FOR UPDATE` on the rows read and then written in
Postgres; the same statements in CockroachDB, serializable, each
transaction it refused run again. All twelve consistency conditions of
the specification held after every run on every target.

| | this server | cluster | Postgres 16 | CockroachDB | this server / Postgres | this server / CockroachDB |
|---|---:|---:|---:|---:|---:|---:|
| New-Orders a minute (tpmC) | 37,971 (37,504–39,506) | 29,128 (27,895–30,928) | 58,283 (51,117–58,649) | 7,164 (7,125–7,805) | **0.65** | **5.3** |
| All five transactions a minute | 84,706 (83,651–88,080) | 64,911 (62,249–68,957) | 130,073 (114,300–130,914) | 15,819 (15,745–17,289) | 0.65 | 5.4 |
| Cores the server kept busy | 2.10 | 1.60 (1.59–1.64) | 2.63 (2.63–2.66) | 3.46 (3.45–3.47) | | |
| tpmC a busy core | 18,044 (17,869–18,789) | 18,293 (16,987–19,344) | 22,153 (19,235–22,281) | 2,077 (2,054–2,255) | 0.81 | 8.7 |
| New-Order, median and 99th percentile | 15.7 ms, 48.5 ms | 20.9 ms, 67.5 ms | 9.3 ms, 26.6 ms | 84.2 ms, 256.5 ms | | |
| Payment | 4.1 ms, 14.8 ms | 4.4 ms, 20.7 ms | 3.2 ms, 20.2 ms | 19.4 ms, 131.0 ms | | |
| Order-Status | 1.2 ms, 3.6 ms | 1.7 ms, 4.3 ms | 1.1 ms, 4.2 ms | 8.7 ms, 21.9 ms | | |
| Delivery | 19.4 ms, 50.6 ms | 25.1 ms, 65.8 ms | 12.9 ms, 35.6 ms | 98.6 ms, 236.6 ms | | |
| Stock-Level | 2.2 ms, 5.1 ms | 2.5 ms, 5.5 ms | 3.2 ms, 9.8 ms | 11.8 ms, 117.1 ms | | |
| Transactions run again, as the server asked | | | 0 | 201 (200–209) | | |
| Memory when idle | 3.1 MB | 2.5 MB | 46.3 MB | 368.7 MB (368.1–407.1) | | 1/119 |
| Most memory held | 101.3 MB (92.3–101.8) | 100.9 MB (95.1–108.3) | 170.6 MB (170.0–170.8) | 2,202.9 MB (2,163.8–2,216.1) | 0.59 | 1/22 |
| CPU for the whole run, load included | 140.9 s | 111.6 s | 188.7 s | 292.8 s | | |
| Data files on disk | 847.5 MB (811.6–854.8) | 737.3 MB (734.3–760.4) | 762.1 MB (741.3–764.2) | 310.7 MB, besides its ballast | 1.11 | 2.7 |
| Log files on disk | 17.2 MB | 17.2 MB | 1,008 MB | 359.4 MB | | |
| Binary | 3,261,112 B | 3,636,784 B | | 355,408,456 B, and libraries | | 1/109 |

The latencies are of the middle run. The cluster's figures are of its
server; its router is a process of its own, not counted. CockroachDB's
data files also hold the 1,024 MB of nothing it sets aside in a new
store, left out above. Its rows take less disk than either of the
others' because its store compresses them; with its log, which it
keeps until its next compaction, it holds 670 MB against this
server's 865.

**Where the time goes.** The server keeps 2.1 of the four cores busy
where Postgres keeps 2.6, and its New-Order takes half again as long:
the write turn, not the cores, sets the rate. A busy core does 0.81 of
what one of Postgres's does, so the gap is mostly the turn and not the
work. `BENCH_DETAILS=1` shows why. An optimistic transaction runs on a
fork, and at its commit the fork is taken as it stands only if nothing
at all was committed since it began; otherwise its requests are run
again, in the turn, on the newest version (`DESIGN.md`,
"Transactions"). From 16 terminals something always was: of the
optimistic transactions of a 20-second run, 213 committed as they
stood, 22,856 were run again, and 2,832 conflicted, mostly on a
district's counter of orders, which every New-Order of the district
reads and raises. A New-Order is about 45 requests, and the turn is
held while all 45 run again.

How much of the turn that is, a build of the server that timed it
measured over a minute of the mix: the turn was held for 48 of the 60
seconds, and running forks again was 26 of those, about 1,360 a second
at 0.31 ms each. Transactions that began with the turn (the client's
choice after conflicts) were 1,700 in the minute, too few to matter. So
the turn is held four fifths of the time, and half of it runs forks
again, though in nine of ten nothing they had been told had changed.
Postgres holds a lock on the district's row and lets the rest run in
parallel.

Reads are not what that half is made of. A prototype left out of each
run again the queries that read only rows, by primary key, that no
commit since the fork began had written: 41% of the statements of the
runs again. Timed over a minute of the mix, the writes run again took
20.7 s of the turn, the queries still run 1.0 s, and deciding which to
leave out 2.0 s. On the same machine a day after the runs above, four
runs each in turn, the prototype did 43,261 New-Orders a minute
(41,164–44,882) against 47,073 (46,071–47,669) without it: 0.92. It was
not kept. What runs again is a fork's writes, done once on its own
pages and once more in the turn, since the turn cannot take pages
written against an older version onto a newer one. A database has one
turn; the cluster's design raises the rate with more of them, one to a
shard (decision 1 in `SCALING.md`).

CockroachDB runs the same statements at a fifth of the rate on
every core, at 2,077 New-Orders a minute for each it keeps busy: 8.7
times fewer than this server, where the design asks for at least 2 on
three servers (G3). Its memory, idle and at its most, is 119 and 22
times this server's, and its binary 109 times, where the design asks
for 10, 4 and 10 (G5). Its disk is the one figure it wins here: 0.37
of this server's for its rows, and 0.77 with its log. The design asks
for no more than its on three servers (G5), where what the archive
holds is packed: there the cluster holds 0.94 of its bytes ("A sharded
database on three servers").

**YCSB**, 100,000 records of ten fields of 100 bytes, 100,000 requests
a workload from 16 connections, records chosen by YCSB's Zipfian
distribution.

| Workload | this server | cluster | Postgres 16 | CockroachDB | this server / Postgres | this server / CockroachDB |
|---|---:|---:|---:|---:|---:|---:|
| A: 50% reads, 50% updates | 37,907 /s (31,534–38,894) | 29,257 /s (26,973–29,816) | 32,712 /s (28,896–34,786) | 4,997 /s (4,803–5,033) | 1.16 | 7.6 |
| B: 95% reads | 69,908 /s (67,884–76,449) | 49,492 /s (46,844–49,734) | 69,834 /s (62,481–77,137) | 8,301 /s (8,179–9,543) | no difference: the ranges overlap | 8.4 |
| C: reads only | 79,164 /s (78,657–80,843) | 61,680 /s (51,906–64,574) | 67,165 /s (64,887–80,136) | 10,536 /s (9,203–10,838) | 1.18 | 7.5 |
| F: 50% read-modify-writes | 18,237 /s (18,039–18,617) | 14,754 /s (13,864–16,121) | 22,253 /s (20,401–22,810) | 3,921 /s (3,728–3,969) | **0.82** | 4.7 |
| Load, statements of 100 records | 499 /s (480–509) | 477 /s (468–542) | 1,175 /s (878–1,299) | 565 /s (560–581) | **0.42** | 0.88 |
| CPU a request, A, B, C, F | 55, 28, 22, 112 µs | 57, 30, 19, 106 µs | 74, 36, 33, 113 µs | 667, 406, 321, 863 µs | | |
| Memory when idle | 3.0 MB | 2.5 MB | 46.2 MB | 410.8 MB (404.8–442.7) | | |
| Most memory held | 64.8 MB (63.6–65.6) | 64.7 MB (64.2–67.8) | 125.8 MB (125.5–126.0) | 1,824.7 MB (1,820.8–1,852.6) | 0.52 | 1/28 |
| Data files on disk | 261.0 MB (260.6–262.3) | 257.0 MB | 158.3 MB (158.1–158.4) | 157.5 MB, besides its ballast | **1.65** | 1.66 |
| Log files on disk | 16.9 MB | 16.9 MB | 160.0 MB | 368.0 MB | | |

Reads and updates of one record each are this server's: ahead of
Postgres or level with it, at three quarters of its CPU a request, and
seven to eight times CockroachDB's rate at a twelfth of its CPU or
less. What
loses is what TPC-C loses on: F's read-modify-write is a transaction
that reads a row, and its fork is run again at its commit as TPC-C's
are. The load of 100 records a statement, each of ten 100-byte texts,
runs at 0.42 of Postgres's rate; and the records take 1.65 times the
disk of Postgres's and of CockroachDB's, where TPC-C's rows take 1.11
times Postgres's. Neither was looked into further here.

**What is left** of phase 0, for a run on several machines:

- **Three servers**, then six and twelve, of four cores and 16 GB, with
  machines of their own for the clients, as "How it is measured" in
  `SCALING.md` asks. Here client and server share four cores, and
  CockroachDB, made to spread work over nodes, ran as one.
- **CockroachDB as a cluster.** The `cockroach` target starts a single
  node; against several it needs a way to be pointed at a cluster
  started apart, which it does not have.
- **TiDB**, on servers of its own. The benchmark speaks to it now
  ("TiDB, spoken to by the benchmark"), and against one process of it
  on this machine its figures are no comparison.
- **More warehouses.** Four fit in this machine's memory beside the
  servers. The design's comparisons are of hundreds, where the data no
  longer fits in a cache and each warehouse is a shard's worth.
- **Limits in `bench/thresholds.json`**, once runs on those machines
  have shown how much the figures move.

### TiDB, spoken to by the benchmark

TiDB speaks MySQL's protocol. `bench-standard` has a client of it of
its own (`bench/src/bin/bench-standard/mysql.rs`, nothing but `tokio`,
as its Postgres targets have `tokio-postgres`): the handshake with
`mysql_native_password`, or `caching_sha2_password` where the password
is empty or cached, and statements sent as text with their values
written into them, each answered with its rows or how many it changed.
TPC-C and YCSB run on it as they run on Postgres, statement by
statement, with three differences of dialect: no `RETURNING`, so a row
an `UPDATE` changes is read by the same transaction after it, which
holds it (a round trip more in New-Order, Payment and Delivery); casts
written `CAST(… AS SIGNED)`; and text an index holds is a
`varchar(64)`, the rest `varchar(500)`. TiDB keeps no plan for a
statement sent as text unless told: each connection turns on
`tidb_enable_non_prepared_plan_cache` where TiDB has it. A transaction
it refuses for a conflict or a deadlock is run again and counted.

The target `tidb` is the TiDB servers `BENCH_TIDB` names (`host:port`,
of a TiDB server or of a balancer in front of several, with
`BENCH_TIDB_USER` and `BENCH_TIDB_PASSWORD`), in a database `bench` made
anew; nothing of their footprint is measured from here, since they are
not this machine's. Without `BENCH_TIDB`, it is one `tidb-server`
(`BENCH_TIDB_BINARY`, or on the PATH) started on this machine with its
store in its own process (`-store unistore`), which is how the client
was checked here: TiDB v8.5.1, built from its source, on the 4-core
machine of "Against rqlite", with the benchmark on the same cores.

```sh
BENCH_TIDB_BINARY=tidb-server BENCH_TPCC_WAREHOUSES=1 BENCH_TPCC_SECONDS=20 target/release/bench-standard --tpcc --only tidb
BENCH_TIDB_BINARY=tidb-server BENCH_YCSB_RECORDS=20000 BENCH_YCSB_OPERATIONS=20000 target/release/bench-standard --ycsb --only tidb
```

| One run each, one TiDB process | |
|---|---:|
| TPC-C, 1 warehouse, 16 terminals, 20 s: New-Orders a minute | 6,314 |
| All five transactions a minute | 14,119 |
| Cores kept busy; New-Orders a minute for each | 2.95; 2,141 |
| New-Order, median and 99th percentile | 32.9 ms, 94.7 ms |
| Consistency conditions 1 to 12 after the run | all hold |
| YCSB, 20,000 records, 16 connections: A, B, C, F, requests a second | 7,566, 14,379, 17,680, 5,358 |
| Memory idle, and the most held | 331 MB, 1,972 MB |
| Binary | 239,640,448 B |

These say the client speaks to TiDB and that TPC-C's conditions hold
on it, and are no comparison: TiDB is made to run as servers that
parse and plan (`tidb-server`), stores (TiKV) and a placement driver
(PD) on machines of their own, and its store in its own process is for
trying it out. The comparison G3 asks for is TiDB on the machines the
others run on, as `BENCH_TIDB` reaches it.

### Transactions across shards: what the order costs a shard

Before any of phase 1 was built, `bench-standard --order`
(`bench/src/bin/bench-standard/order.rs`)
measured section 5 of `SCALING.md` on a model of it made of the
engine: four shards, each a database with one writer whose jobs run one
after another as the write turn does and share their syncs, and an order
that is a database too. Clients send transfers: on one shard, a
transaction of its own; across two, an entry of the order, whose part
on each shard runs at its place, is voted on and decided as section 5
says. Messages between servers are held 250 µs one way; everything runs
on the 4-core machine of "Against rqlite", on one disk. Each figure is
the commit rate a shard keeps against the same run with nothing across
shards, from 512 clients, enough that the shards and not the waiting
clients set the rate; two runs, which agreed to within a tenth. A
transaction writes 24 rows, as a New-Order about does.

```sh
BENCH_ORDER_WRITES=24 BENCH_ORDER_HOP_US=250 target/release/bench-standard --order
```

| How a shard runs its part of an entry | 1% across | 5% | 11% (TPC-C's) | 25% |
|---|---:|---:|---:|---:|
| Holding its turn until the outcome, as first written | 0.75 | 0.60 | **0.46** | 0.28 |
| The same, entries ahead of the commits waiting for the turn | 0.94 | 0.74 | 0.50 | 0.28 |
| The same, and votes grouped and sent before their sync | 1.00 | 0.84 | 0.62 | 0.38 |
| **Letting the turn go while the votes are awaited** | 1.03 | 0.93 | **0.87** | 0.75 |
| With no votes at all | 0.96 | 0.93 | 0.93 | 0.87 |

Held through the vote's sync and the exchange of votes, a shard's one
writer waits on another server for each entry, and at TPC-C's share
that halves what it commits: nothing about the sync or the order of
jobs brings it back, since the round trip is what is waited for. Let
go, with the rows the part touches set aside until the outcome and the
part run again then, it keeps nearly nine tenths. The two were also run
in turn on one day, on a machine that ran slower that day: 0.47 held
and 0.80 let go, from 24,145 and 25,195 transfers a second with nothing
across. With no votes it keeps a little more again, but a vote cannot
be left out where a part can fail on one shard and not another, which
nearly any can; `SCALING.md` is now written to let the turn go.

With transactions of two rows, each entry weighs more beside the
commits of one shard: 0.30 held, 0.72 let go, at 11% across. And with no
delay between servers, held: 0.45 at two rows; let go: 0.76.

What the model leaves out: votes are all yes; a part's writes are
dropped after its first run, where the engine would keep what it read
and drew; and its servers share one machine and one disk.

### TPC-C sent as batches

An entry of the order is a batch: statements sent whole, run once. TPC-C
can be sent so (`BENCH_TPCC_BATCH=1`): a New-Order takes its number
from its district's counter and its lines' prices and texts by
subqueries in one request, a Payment is one request once a customer
named by last name is found, and a Delivery one request for its ten
districts. On one server, beside the same transactions sent a statement
at a time, Postgres and CockroachDB, on the machine above, three runs
each taken in turn, 4 warehouses, 60 seconds:

| | this server, a statement at a time | this server, as batches | Postgres 16 | CockroachDB 26.4.2 |
|---|---:|---:|---:|---:|
| New-Orders a minute | 36,641 (35,344–39,757) | **73,160** (68,668–80,049) | 57,726 (55,838–60,759) | 6,963 (6,765–7,040) |
| Cores the server kept busy | 2.04 | 1.77 | 2.56 | 3.39 |
| New-Orders a minute a busy core | 18,082 (17,308–19,327) | **41,892** (38,525–45,283) | 22,500 (22,027–23,693) | 2,052 (2,019–2,060) |
| Most memory held | 101.4 MB | 113.2 MB | 171.7 MB | 2,153.4 MB |
| Data files on disk | 809.1 MB | 891.7 MB | 759.8 MB | 312.0 MB, besides its ballast |
| Consistency conditions | all hold | all hold | all hold | all hold |

Sent as batches the transactions run once each in the turn, with
nothing to run again at a commit, and the server does twice the
New-Orders, 1.27 times Postgres's, and 2.3 times as many for each busy
core as sent a statement at a time: 20 times CockroachDB's. Set beside
the model above, a shard of New-Order's weight at 11% across shards
keeps about 0.87 of that: about 36,000 New-Orders a minute a busy core,
where the cluster's design asks for twice CockroachDB's. That is a
projection from one machine, without copies, and not yet the run on
several servers that phase 2 makes. The batches leave more on disk
than the statements, which was not looked into.

**What a shard costs a server at rest.** A server with databases awake
and nothing to do, each with a table of 1,000 rows and read once, after
the memory freed by its last request was handed back: 4.7 MB with none,
5.7 MB with one, 6.9 MB with 16, 9.6 MB with 64 and 19.2 MB with 256,
about 57 kB a database. A cluster's server holds a shard as a database,
so 64 shards awake cost it about 5 MB, against CockroachDB's 398 MB at
rest.

### A sharded database on three servers

What phases 1 to 4 of `SCALING.md` built, run: TPC-C against a
database of four shards on three servers, with its log on one server
and on three, beside three nodes of CockroachDB. **Every server here
is a process on the one 4-core machine of "Against rqlite"**, with the
benchmark's client on the same cores and all of them on one disk; the
cluster's archive and catalog are a local directory. So this is not
the run on three machines that G3 names: it shows what the servers do
with the same cores between them, and nothing of a network.

```sh
cargo build --release -p database-bench --features cluster   # the `sharded` target
BENCH_TPCC_BATCH=1 BENCH_TPCC_SECONDS=30 target/release/bench-standard --tpcc --only sharded --cluster-binary target/release/database-cluster
DATABASE_COPIES=1 BENCH_TPCC_BATCH=1 BENCH_TPCC_SECONDS=30 target/release/bench-standard --tpcc --only sharded --cluster-binary target/release/database-cluster
BENCH_TPCC_SECONDS=30 target/release/bench-standard --tpcc --only cockroaches
```

4 warehouses, split by warehouse over the shards, 16 terminals, 30
seconds, the transactions sent as batches ("TPC-C sent as batches"), by
a client that sends each to its shard and the 11% that touch two
warehouses to the database. Three runs of each of the first two, taken
in turn, the middle one given and the least and most in brackets;
CockroachDB 26.4.2 as it ships, three nodes and three copies of every
range, the better of two runs. All twelve consistency conditions held
after every run.

| | its log on one server | **on three** | CockroachDB, three nodes | on three / CockroachDB |
|---|---:|---:|---:|---:|
| New-Orders a minute (tpmC) | 65,122 (54,162–66,434) | **53,104** (44,710–53,963) | 4,666 | **11.4** |
| Cores the servers kept busy | 2.33 | 2.46 | 3.44 | |
| tpmC a busy core | 27,939 (24,536–28,170) | **20,793** (18,417–21,959) | 1,358 | **15.3** |
| New-Order, median and 99th percentile | 3.7 ms, 96.7 ms | 4.8 ms, 108.6 ms | 123.2 ms, 388.4 ms | |
| Payment | 3.9 ms, 25.1 ms | 5.1 ms, 24.3 ms | 31.3 ms, 219.8 ms | |
| Order-Status | 2.2 ms, 6.6 ms | 2.8 ms, 7.4 ms | 11.1 ms, 24.6 ms | |
| Delivery | 4.4 ms, 24.0 ms | 5.6 ms, 19.9 ms | 140.6 ms, 379.4 ms | |
| Stock-Level | 3.2 ms, 7.4 ms | 3.8 ms, 8.8 ms | 17.4 ms, 207.9 ms | |
| Memory of a server when idle | 2.5 MB | 2.6 MB | 352.2 MB | 1/135 |
| Most memory a server held | 98.1 MB | 98.8 MB | 1,766.6 MB | 1/18 |
| Binary | 5,136,472 B | the same | 355,408,456 B, and libraries | 1/69 |

G3 asks for twice CockroachDB's New-Orders a minute for each busy
core, on the same machines and number of servers: here it is 15 times,
with the log on three servers, and 11 times in all. G5 asks for a
quarter of its memory under load, a tenth idle and a tenth of its
binary: an 18th, a 135th and a 69th (the binary as it is built now,
with `cluster`; the runs were made with one of 4,910,056 B). The
other comparator G3 names,
TiDB, was not run on three servers: the benchmark speaks to it now,
and the run on machines of their own is to come ("TiDB, spoken to by
the benchmark").

**What three copies cost.** Kept on three servers, the log costs a
fifth of the New-Orders (0.82) and a quarter of what a busy core does
(0.74), and each transaction about a millisecond: the trip to a
follower and its sync, on a machine where the followers sync to the
disk the primaries sync to and run on the cores they run on. The
figure with one copy is what it was before pages and copies were
built: 65,287 New-Orders a minute then, in a run of 15 seconds, and
65,122 now.

**On disk**, after the load and one run with the log on three
servers. This cluster's figures are of three runs made after the
others, on the same machine, with what the archive holds packed
(`DESIGN.md`, "Pages in the archive"): the run in the middle by what
it holds in all, and the least and the most of the three in brackets.
CockroachDB's are of its run above.

| | this cluster | CockroachDB, three nodes |
|---|---:|---:|
| Data files on the servers | 730.6 MB, once | 847.7 MB, three copies, besides 3,072 MB of ballast |
| Log files on the servers | 89.9 MB, the followers' copies among them | 1,018.4 MB |
| The archive the servers share | 932.7 MB | |
| All of it | **1,753.2 MB** (1,718.4–1,773.7) | 1,866.1 MB |

In all this cluster holds 0.94 of CockroachDB's bytes for the same
four warehouses (0.92 to 0.95), where G5 asks for no more than its.
The servers' own disks hold 0.44 of what CockroachDB's hold, and the
archive, which is where the pages and the log of every checkpoint go
and what a database is restored from to any moment, about as much
again. CockroachDB compresses its rows on its nodes; here the data
file on a server is not packed, and what the archive holds is.

Before that the archive took twice as much. The build without it, in
three runs taken in turn with these: 761.9 MB of data files, 90.3 MB
of log files and 1,813.5 MB in the archive, 2,665.7 MB in all
(2,623.0–2,689.3), which is 1.43 times CockroachDB's. Three things
took it down. A layer's pages are packed, each by itself, to 0.6 of
their bytes. A shard's layers are written again as one, each page
once, when they hold more than one and a half times its pages: before,
they came to hold a shard nearly twice. And the archive's log files
are packed, to three quarters. What the archive holds still moves
from run to run, 820.6 to 939.0 MB in these three, with where each
shard's layers are when the run ends: once its pages, just after they
are put together, or up to one and a half times. With every shard at
the most of that, all of it would be level with CockroachDB's.

It is paid for in the servers' CPU, which packs: 2.58 cores kept busy
against 2.55. And it gave more back in what is not written to the
disk the commits sync to: 56,901 New-Orders a minute (56,856–57,880)
against 52,881 (52,645–53,128) for the build without it, in the same
six runs, and 94 to 97 MB of memory at the most against 91 to 95.

**When a server is killed.** `what_a_takeover_costs` in
`server/tests/cluster.rs`: three servers, a database of two shards
with its log on three, eight clients writing rows of a kilobyte to it
all the while, and eight times over the server that has a shard is
killed with `SIGKILL` and started again once the shard takes writes on
another. From the kill to the first write answered by the shard's new
server: **3.5 s at the least, 3.9 s in the middle, 4.6 s at the
most**, where G4 asks for under 10. Three seconds of that is how long
a follower waits before it asks; the rest is the asking, the record,
and the log applied to the archive's pages. Every row that was
answered before or during a kill was there afterwards. The same with
one client and rows of a few bytes, the test that runs with the
others: 3.1 to 3.9 s over twelve kills.

**When a server is lost for good.** Four tests in
`server/tests/cluster.rs`, each with five servers as processes on the
4-core machine and the archive a directory on its disk, the servers
built for tests (without optimization) and `DATABASE_REPLACE_SECONDS`
at 2, five runs each:

| What is lost | What is measured | Five runs |
|---|---|---|
| A follower of a shard, killed and its volume removed, under a write load | until every shard of the database is on three servers that are there | 5.6 to 6.5 s |
| Then the server that has that shard, the same way | until the shard takes a write again, on the follower given in place of the first and the one left | 3.4 to 4.0 s |
| Both followers of a shard, its own server left, under a write load | until the shard is on three servers again | 2.5 to 2.6 s |
| A shard's server and one follower, the shard left on one copy | from `database last-copy --yes` until the shard takes a write | 0.9 to 2.7 s |

Every row that was answered was there afterwards, in each run. Two
seconds of the first and the third is the setting; the first also
waits, where the server lost had a shard of its own, for that shard's
takeover (three seconds and some) before the copy of its dead primary
is replaced. The second is a takeover as above, which needs the
promise of the new follower: without it the one old follower is not a
majority. A shard left on one copy took no write in the ten seconds it
was waited on before the command, nor would it have later. And with
servers in two zones and then a server of a third, every shard's
copies were in three zones 28.9 to 29.0 s after it came, in the five
runs: a primary looks at the zones every thirty seconds. What a
replacement sends a new follower is the log since the archive's last
pages, which a checkpoint keeps to about 8 MiB beside the file being
written; these tests write little, and a busier shard has more to
copy, while its commits wait as they do with two copies.

**What a read and a write on one shard cost (G8).** YCSB as above
("TPC-C and YCSB, one node each"): 100,000 records of a kilobyte,
100,000 requests a workload from 16 connections, by a client that
sends each request to its shard. First on one server, where the plain
cluster's router and server are what a shard's are, three runs each
taken in turn and the middle one given:

```sh
BENCH_SERVERS=1 BENCH_SHARDS=1 target/release/bench-standard --ycsb --only cluster,sharded --cluster-binary target/release/database-cluster
BENCH_SERVERS=1 BENCH_SHARDS=4 target/release/bench-standard --ycsb --only cluster,sharded --cluster-binary target/release/database-cluster
```

| Reads only (workload C) | a database of the cluster | a sharded database of one shard | | a database of the cluster | of four shards |
|---|---:|---:|---|---:|---:|
| Reads a second | 66,431 (65,504–68,455) | 72,645 (72,565–78,932) | | 70,498 (70,432–85,452) | 64,440 (59,311–76,481) |
| Median, 99th percentile | 207 µs, 771 µs | 190 µs, 683 µs | | 193 µs, 704 µs | 215 µs, 734 µs |
| The server's CPU for a read | 17 µs | 15 µs | | 15 µs | 19 µs |

A read sent to a shard costs its server what a read costs any database
of the cluster: with one shard, 15 µs against 17, and 0.92 of the time
at the median. G8 asks for that within a tenth. With four shards on
the one server the same sixteen connections are spread over four
databases, each then answering a quarter as often for each time it is
woken, and a read costs 19 µs against 15 and takes 1.11 times as long.
That is what spreading costs on one machine, where nothing was gained
by it; it is not paid for each read of a shard.

A write, on three servers and four shards, workload A (half reads,
half updates), beside the plain cluster on one server:

| Workload A | a database of the cluster, one server | four shards on three servers, the log on one | the log on three |
|---|---:|---:|---:|
| Requests a second | 38,356 (36,142–44,483) | 27,987 | 19,985 (17,872–22,221) |
| Median | 361 µs | 435 µs | 655 µs |

Four runs of the first and last, one of the middle. Kept on three
servers, the log costs an update the trip to a follower and its sync,
about 0.2 ms at the median of all requests, half of which are reads:
G8 names that as the price of a write on a shard. With the log on one,
a request takes 1.2 times as long as on the plain cluster: four logs
are then synced to the one disk where the plain cluster syncs one, and
fewer commits share each sync.

**The write rate against shards (G2)** was not shown. G2 is the total
write rate at twelve servers against three; here every server, the
router and the benchmark's client share four cores and one disk.
Workload A on three servers with the log on one, two runs each: 36,719
and 40,160 requests a second with one shard, 40,333 and 43,729 with
two, 39,894 and 40,846 with four, 33,506 and 41,123 with eight. The
machine, not the number of writers, sets that rate.

### A transaction across shards in each client

Every client runs a transaction of a sharded database on its shards
itself, as the Rust client did first. It begins the transaction on each
shard a statement comes to, with that statement in the same round trip
(`Shard::BeginWith`, protocol version 12), and the shard's answer gives
it the ticket its part will be sealed under. It sends each later
statement straight there. It commits on one shard there or, on several,
sends the seals (`Shard::Seal`) and the commit that names their tickets
(`Shard::Commit`) at once: a shard brought the commit before its seal
waits for the seal. Before, the TypeScript, Python, Go, Java, C# and
C++ clients sent every statement of a transaction to the server they
were connected to, which did all that on their behalf over connections
of its own; the Rust client began each shard in a round trip of its
own, and sealed the shards one after another before the commit.

`bench/clients/across.py` measured it: each client of `main` against a
server built from `main`, and the same client with this change against
a server built with it. One connection, 2,000 transactions one after
another after 300 to warm up, nine rounds taken in turn and the middle
given. Two shapes: one that reads two accounts in two shards and writes
both, and one that reads and writes one account. Swift was not measured
(no toolchain on the machine); it sends the same requests. The machine
is a 4-core one with the servers, the router and the client on its
cores, release builds, `DATABASE_BALANCE_SECONDS=0` so that no shard
moved during a round.

```sh
python3 bench/clients/across.py --server target/release/database --server-of before=<main's server> --checkout before=<main> --checkout after=. --rounds 9
python3 bench/clients/across.py --server target/release/database --server-of before=<main's server> --checkout before=<main> --checkout after=. --rounds 9 --servers 2
```

One server with all four shards, the client connected to it: the median
of a transaction, before → after, and the CPU the server spent on one.

| Client | two shards | its server | one shard | its server |
|---|---:|---:|---:|---:|
| Rust | 3,099 → 2,831 µs (0.91) | 2,404 → 2,404 µs | 451 → 374 µs (0.83) | 213 → 191 µs |
| TypeScript | 3,652 → 3,482 µs (0.95) | 2,600 → 2,461 µs | 822 → 798 µs (0.97) | 339 → 252 µs |
| Python | 3,427 → 3,510 µs (1.02) | 2,409 → 2,326 µs | 752 → 882 µs (1.17) | 304 → 265 µs |
| Go | 2,838 → 2,843 µs (1.00) | 2,257 → 2,209 µs | 576 → 504 µs (0.88) | 304 → 217 µs |
| Java | 3,178 → 3,087 µs (0.97) | 2,474 → 2,487 µs | 655 → 552 µs (0.84) | 352 → 235 µs |
| C# | 3,734 → 2,931 µs (0.78) | 2,487 → 2,148 µs | 646 → 549 µs (0.85) | 283 → 200 µs |
| C++ | 2,207 → 2,303 µs (1.04) | 1,896 → 1,952 µs | 352 → 258 µs (0.73) | 196 → 130 µs |

Two servers behind a router, the shards spread over them, the client
connected through the router: the same, the CPU that of both servers
and the router.

| Client | two shards | the servers | one shard | the servers |
|---|---:|---:|---:|---:|
| Rust | 3,130 → 2,602 µs (0.83) | 2,513 → 2,300 µs | 517 → 410 µs (0.79) | 317 → 278 µs |
| TypeScript | 4,944 → 3,917 µs (0.79) | 3,391 → 2,778 µs | 1,908 → 1,695 µs (0.89) | 809 → 574 µs |
| Python | 5,035 → 4,544 µs (0.90) | 3,330 → 2,991 µs | 1,882 → 1,735 µs (0.92) | 878 → 596 µs |
| Go | 4,300 → 3,326 µs (0.77) | 3,270 → 2,600 µs | 1,006 → 685 µs (0.68) | 652 → 378 µs |
| Java | 4,727 → 3,692 µs (0.78) | 3,657 → 3,013 µs | 1,412 → 1,172 µs (0.83) | 852 → 539 µs |
| C# | 5,278 → 4,192 µs (0.79) | 3,609 → 2,991 µs | 1,450 → 1,142 µs (0.79) | 761 → 457 µs |
| C++ | 4,552 → 3,418 µs (0.75) | 3,565 → 2,874 µs | 1,228 → 659 µs (0.54) | 787 → 396 µs |

**These figures move from run to run.** The machine is shared, and its
speed changed by up to a half between runs; within a run the two sides
take turns, and their ratio is what to read. Two copies of this change
in one run, the Python client with one server, took 4,934 and 4,672 µs
on two shards: a twentieth apart for the same code. Over the other runs
of this change on the same machine, nine rounds or five, the two-shard
ratio with one server was 0.90 to 0.98 for Rust, 0.89 to 0.96 for
TypeScript, 0.92 to 1.09 for Python, 0.95 to 1.04 for Go, 0.96 to 0.97
for Java, 0.89 to 0.92 for C# and 0.85 to 1.04 for C++; Python's one
shard 0.87 to 1.00, against 1.17 above.

**On one shard** a transaction is that shard's, in one round trip less
than before: the begin goes with its first statement. Its server spends
a tenth to a third less on it with one server, and the servers an
eighth to a half less with two.

**On two shards** the client makes five round trips one after another,
as the server that carried the transaction made for it before: the two
statements on each shard, the first of each with its shard's begin, and
the seals and the commit together. With two servers every client takes
0.75 to 0.90 of the time, at 0.80 to 0.92 of the servers' CPU: the hop
through the server the client was connected to is gone. With one server
that hop cost little, and the client now does what that server did:
reads the map, sends to three connections where it sent to one, and
reads three answers where it read one. Where the client's own work on a
request is cheap that comes to at most what it was, and less; for
Python, whose own work on a request is the most, it is about even (0.92
to 1.09 over the runs, 1.02 above).

### A server added under load

`what_a_server_added_costs` in `server/tests/cluster.rs`: a database
of eight shards on three servers, each a process on the 4-core machine
of "Against rqlite" with the archive a directory on its disk, and one
writer to each shard all the while, rows of 100 bytes. The shards are
first where they were asked for, most of them on one server; the
servers give until no shard has changed servers for twenty seconds,
and a fourth server is then started. Every server looks at what it
answers every five seconds, as it does unless told otherwise
(`DATABASE_BALANCE_SECONDS`). Five runs:

| | |
|---|---:|
| Rows answered a second, by the three | 6,798 to 7,759 |
| The fourth given its first shard, after it starts | 0.1 to 5.0 s |
| The fourth answering a fifth of the rows | 9.9 to 14.7 s (10.0 in the middle) |
| Shards it has at the end, of the eight | 2 in every run |
| Times a shard changed servers once it was there | 2 in every run: the two it was given |
| Longest a shard it was given took no write | 24 to 42 ms |
| Longest a shard left where it was took no write | 7 to 25 ms |
| Rows answered and not there afterwards | 0, of about 700,000 a run |

G7 asks that a server added take its share of the load within a
minute, and that no shard refuse writes for more than a second while
it moves. Two of the eight shards is the fourth server's share by
count; the rows it answers are a fifth and not a quarter, because a
shard's writer here waits for each commit, and the fourth server's
shards are no faster for its having fewer. A shard that moves refuses
writes for as long as what was written since its pages went to the
archive takes to go too, and the other server takes it up: tens of
milliseconds, with the archive on the same disk. In an object store
that taking up is a few dozen requests made one after another ("What a
cluster costs"), which at 20 ms a request is about a second; that was
not run.

These moves all went through the archive, as every move did then; a
shard whose log other servers keep now moves by its log ("A move by
the log").

Before the fourth server starts, the three move shards among
themselves, the busiest one at a time, each waiting for the server it
gave to to say what it answers: they have stopped 40 to 50 s after the
load begins, the last twenty of them with no shard moving. They end
where no server answers a tenth more than the average, with three,
three and two of the eight in every run.

### A move by the log

How long a shard refuses writes while it moves to another server, with
the archive and the catalog in the stand-in store (`server/tests/common/store.rs`)
holding each request 20 ms, as a store on another network does:
`what_a_move_costs` in `server/tests/cluster.rs`, which says how to run
it. A release build with `objects` on the 4-core machine of "Against
rqlite", on `main` as of the faster take-up from a store and the
analysis over servers (b726d74). A sharded database of two shards on
one server of three (four, where the shard goes to a server that kept
none of its log), each shard written to by two clients with no pause;
the server gives one shard to another for its load. The time is the
longest the shard that moved went without an answered write. Five runs
each:

| How it moved | Longest without a write | Before the faster take-up (283e264) |
|---|---:|---:|
| By its log, to a server that kept it | 440 to 456 ms | 929 to 967 ms |
| By its log, to a server that kept none of it, made a follower first | 404 to 752 ms | 862 to 986 ms |
| Through the archive (its log on one server, `DATABASE_COPIES=1`) | 515 to 541 ms | 1.14 to 1.27 s |

Every answered write was there afterwards, in every run. By its log, a
move writes nothing to the store while writes wait: the hold, the last
commits sent to a server that has the rest, and one write of the
record, which is a request. What is left is the server it goes to
taking the shard up from the archive's pages (section 3 of
`SCALING.md`; "What a cluster costs"), which the faster take-up halved,
through the archive as by the log: under G7's second with room either
way, and the move by the log no longer much the faster of the two at
this store's 20 ms. One run of the five to a server that kept none of
the log took 752 ms, the others 404 to 437.

### Growing in place

How long writes wait while a server on its own joins a cluster, and
while a database of the cluster is made sharded where it is
(`OPERATIONS.md`, "From one process to a sharded database"), by the
size of the database: `what_joining_a_cluster_costs` and
`what_sharding_in_place_costs` in `server/tests/cluster.rs`, which say
how to run them. Release builds on the 4-core machine of "Against
rqlite", the archive a directory on its disk, rows of 1,000 bytes
loaded first and then one writer of single-row inserts that waits for
each answer, three runs at each size. The time is the longest between
two answered writes from when the step begins; every answered write
was there afterwards, in every run.

| | 10 MB | 1 GB |
|---|---:|---:|
| A server on its own restarted as one of a cluster, on its directory | 13 to 14 ms | 26 to 27 ms |
| The same, killed 100 ms after it starts, as it hands the archive its pages, and started again | 19 to 21 ms | 32 ms |
| A database of the cluster made sharded where it is, of four shards: longest without a write | 103 to 134 ms | 103 to 221 ms |
| The same: how long it takes | 0.78 to 0.84 s | 30.1 to 30.2 s |

The sharding runs two servers in the test's process; the joining runs
each server as a process, and the time includes the old one stopping
and the new one starting. A split's time grows with the shard's size,
since each half removes the other's rows before the split is made, but
writes wait only for its last commits to be handed over.

As first built, both grew with the size: the server joining answered
nothing for 1.07 to 1.26 s at 1 GB, since the first checkpoint gave the
archive every page as the database was opened, and then held a lock
that the server's noting of the database waited for; and writes waited
1.29 to 1.39 s for the first split at 1 GB, for the shard's log read
again from its start at each catching up, for the halves and the shard
dropped while the shard was held, and for a page cache rebuilt whole
under its lock for each database dropped. Each is done otherwise now
(`SCALING.md`, section 7).

### Shards split and merged by themselves

A sharded database made with one shard, under load, and servers added
afterwards: `what_growing_by_itself_costs` in `server/tests/cluster.rs`,
which says how to run it. A release build on the 4-core machine of
"Against rqlite", the servers in the test's process with the archive a
directory on its disk, at their own settings: a look every five
seconds, a shard split past 5,000 commits a second (or 1 GB). Eight
writers of single-row inserts that each wait for their answer; once no
shard has been split for twenty seconds, three servers are added.
Three runs:

| | |
|---|---:|
| Rows answered a second, one server | 31,600 to 38,700 while it splits; 44,200 to 50,500 once it no longer does |
| Split from one shard to two | 16.7 to 17.0 s after the load began |
| To four, eight, sixteen | 41.5 to 42.0 s, 76.6 to 77.3 s, 135.5 to 135.9 s |
| Shards it has, at that load | 16 in every run, none split after |
| The three servers added given their first shard | 0.3, 10.9 to 11.1 and 21.4 to 21.6 s after they were added |
| Each of the four answering a fifth of the rows or more | 21.8 to 22.1 s after |
| Longest a writer waited for a row, over the whole run | 139 to 196 ms |
| Rows answered and not there afterwards | 0, of 10.8 to 11.6 million a run |

So a database that began with one shard is spread over servers added
later, each answering its share within a minute (G7), with no number of
shards given by anyone. The first split comes two looks after the load
passes what splits a shard, and the splits after it one every seven or
eight seconds: the next shard in order is hot too, and is split at the
next look. Each takes as long as a split asked for (above, "Growing
in place"). The three servers added are given shards one after another,
each when the server given to before has said what it answers since.
A shard counts its commits, which ran about a third above the rows its
clients saw answered. Sixteen shards at about 35,000 commits a second
is more than four cores need: the threshold is a shard's rate, not a
server's, so that the shards are ready for the servers that come.

Merging, by `what_a_merge_costs`, which says how to run it: two shards
loaded with rows of 1,000 bytes on a server that does not look, then
both taken up by one that does, merged under a quarter of what splits
a shard, while one writer of single-row inserts waits for each answer.
Two sizes, the larger the most two shards may hold to be merged at the
default settings. Five runs at each:

| | 10 MB | 250 MB |
|---|---:|---:|
| From both on the server to the map's change (twelve looks of a quarter second first; measured before a merge waited a minute from the server's first look at the map, which now adds that minute) | 3.30 to 3.37 s | 4.45 to 4.99 s |
| Longest without a write | 131 to 142 ms | 302 to 326 ms |
| Rows answered and not there afterwards | 0 | 0 |

The merge copies the rows of the last shard and so grows with it, and
is made only of small shards. Writes wait for less than either figure
on the server: timed in five merges at 250 MB, both shards are held
for 24 to 43 ms, their files let go in 23 to 31 ms more and the merged
shard taken up in 7 to 13 ms. The rest, not timed apart, is the
writer's way to the merged shard: its connections to the two close,
and its next insert finds the shard it sends to gone or not yet taken
up, and is asked again.

### A query that reads a whole table

What phase 5 of `SCALING.md` has built so far of its scans: a query
that counts or groups reads its rows where they lie (`DESIGN.md`,
"Counting and grouping a whole table"), in a build with `cluster`. The
analytics study measured the executor at 0.8M rows a second on TPC-H's
first query and a scan written by hand for that query and the sixth at
20 to 22M, and `SCALING.md` asks 20M of one core (G6).

Measured by `what_a_scan_costs` (`engine/tests/scan.rs`), which says
how to run it: a table of the shape of TPC-H's `lineitem` at scale
factor 1, six million rows of 138 bytes with numbers drawn as the
benchmark draws them and floats where it has decimals, in one engine
with every page in memory; the first and sixth queries by the scan on
one thread, by the scan on every core, and by the executor, the least
time of seven runs for the scan and of two for the executor. On the
4-core machine of "Against rqlite" (a 2.3 GHz Xeon), the test run four
times:

| | The scan, one thread | The scan, four threads | The executor |
|---|---:|---:|---:|
| Q1: every line to a day, by flag and status, four sums, three averages and a count | 18.6, 20.0, 20.4, 21.0M rows/s (0.285 to 0.322 s) | 68.2, 68.4, 72.6, 78.6M rows/s (0.076 to 0.088 s) | 0.7 to 0.8M rows/s (7.96 to 8.32 s) |
| Q6: one sum under a filter of five comparisons | 20.0, 21.6, 22.1, 22.4M rows/s (0.268 to 0.300 s) | 76.5, 78.1, 79.8, 81.4M rows/s (0.074 to 0.078 s) | 2.4 to 2.5M rows/s (2.41 to 2.50 s) |

So one core reads the first query at about the 20M rows a second the
design asks of a core, and four read it at 17 to 20M each, 3.4 to 3.9
times what one does; the executor is a hundredth of that. Runs on this
machine differ by a tenth, as "The run" says, and here the benchmark's
own thread is one of the four.

The answers: the scan's is the same by one thread and by four, to the
last bit, and from one run to the next, which the test checks. The
table is cut into 64 runs where its tree divides, whoever reads them,
and the runs' sums are added in the runs' order. The executor's
answer is that but for the rounding of its sums of floats, which it
adds row by row: the two agree to nine digits and better, and to the
last bit in every count, least and greatest. (A table small enough to
be one run is added row by row by the scan too, and the two are then
the same to the last bit: `DESIGN.md`, "Counting and grouping a whole
table".)

**Against DuckDB.** `tpch_answers_for_duckdb` (`engine/tests/scan.rs`,
run by hand) writes the same table as CSV, with both queries' answers
by the scan and by the executor beside it, and `bench/tpch_duckdb.py`
reads the table into DuckDB and asks it TPC-H's own SQL of the two. At
600,000 rows and at 6,000,000, with DuckDB 2.0.1, all four answers are
DuckDB's: the same groups and counts, and every sum and average within
a part in a billion, which is what adding the same floats in another
order changes. With one figure changed by a part in a million the
script names it and fails. TPC-H's other queries, over all eight of
its tables, are "TPC-H's other queries" below. The total over servers
is the next section's.

Where a row's 50 ns go, by the count of instructions it takes (560
for a row of the first query: 55 to find the rows in their leaf, 380
to walk them and 125 to work the batch out): a row of sixteen columns
is walked to its eleventh, four integers stepped over, four floats,
two texts and a date kept. Finding the rows of the table's 829 MB and
doing nothing with them takes 29 ns a row, and 20 once each leaf is
asked for a leaf ahead: memory that the scan's own work then waits
for less. Left undone, each worth a few parts in a hundred: integers
stepped over two to a word, and reads that do not ask where the page
ends.

**Where the time went, and what changed.** The table above is of the
scan as first built. Sampled since by the processor's clock (`perf`,
on a machine whose counters of instructions cannot be read), one
thread reading the first query: a fifth of the time in finding the
rows of a leaf, and of that half on one instruction, the 128 asks for
the next leaf's memory made at once, where a processor follows a dozen
or so and stops at the next until one is done; a fourteenth comparing
every row's key with the end of its run, which only the last leaf of a
run can pass; a tenth looking a leaf up in the page cache, which is
not changed here; and of the walk, the integers stepped over one by
one. Three changes, each measured against the code without it in one
process, query by query in turn, the best of fifteen (runs from one
process to the next differed by more than they did): the end is
compared with a leaf's last key, and with each row's only in the leaf
that holds it, 3 to 7 parts in a hundred; the next leaf is asked for a
part before each step of the walk, about 9, and into the processor's
second level rather than its first, within what runs differ by; and up
to four integers side by side are stepped over together, from 32 bytes
looked at at once, 10 to 20 (`DESIGN.md`,
"Counting and grouping a whole table"). Tried and left out: a group
found with no branch among the few there are, which was slower, and
asks for fewer of the next leaf's lines, slower too.

Measured again by `what_a_scan_costs`, three times with `main`'s scan
and three with this, in turn, on a 4-core 2.1 GHz Xeon on another day
(rows a second, the least time of seven runs):

| | One thread, `main` | One thread, now | Four, `main` | Four, now |
|---|---:|---:|---:|---:|
| Q1 | 12.4, 15.5, 16.8M | 16.3, 16.4, 18.5M | 52.4, 59.8, 63.1M | 57.9, 58.1, 66.7M |
| Q6 | 12.4, 12.7, 13.1M | 13.1, 20.3, 20.4M | 59.1, 67.6, 70.0M | 66.6, 70.9, 73.3M |

That machine is slower than the table's: `main`'s scan reads the
first query there at 12.4 to 16.8M on a thread, where the table has
18.6 to 21.0, and its runs differ by a third. On one thread the scan
now reads the first query at 16.3 to 18.5M there and the sixth at 13.1
to 20.4M, against 12.4 to 16.8 and 12.4 to 13.1; on four, which share
the memory, by less. Clear of G6's 20M a core on that machine it is
not, and on the table's machine it was not measured again. The answers are the same as before, to the last bit:
the order rows are added in is not changed.

**An idle server.** The scan and the rest of phases 1 to 5 are 1.4 MB
of code in a cluster's server that `main`'s does not have, and an idle
server had most of it mapped though it had run little of it: a
program's code is mapped sixteen pages around each page run. A
cluster's server now lets go of its code's pages once it has started
(`OPERATIONS.md`, "Memory"). What an idle one holds, as the benchmark
counts it (`Pss`), the same day: 2.5 MB on `main`, 3.6 MB on this
branch before the scan, 3.8 MB with it, 2.1 MB with the pages let go.

Later, with growing in place added, the same server read 2.36 to 2.44
MB against `main`'s 1.86 to 1.97, a database made and the router
started as the benchmark's cluster suite does (three runs each, the
release builds, on the 4-core machine of "Against rqlite"): 1.82 to
1.88 MB of it code, where `main`'s was 1.46 to 1.56, and 0.54 to 0.56
MB its own memory, where `main`'s was 0.41. The code was what ran after
it last let go of its pages, making the database and answering for it.
So a server of a cluster also lets go of them once it has been asked
nothing for 200 ms. Then, the same way, three runs each, back to back:
0.97 to 1.00 MB against `main`'s 1.50 to 1.53, of which 0.41 to 0.42 MB
code and 0.55 to 0.58 MB its own memory. Its own memory is still more
than `main`'s, by its threads' stacks: its requests go deeper, and a
stack keeps the pages a deep call touched.

### A query over the servers of a sharded database

G6 asks that a query's rows a second grow at 0.8 of linear with the
servers that hold the database. One machine of four cores can add
servers only as far as it has cores, and only by giving each its own:
`what_an_analysis_over_servers_costs` (`server/tests/cluster.rs`, which
says how to run it) writes the table above, six million rows, into a
sharded database of four shards, shard n on server n of as many as
there are, on one server, two and four, each a process held to a core
of its own (`taskset`) with room for all its pages; and on one server
with every core. Both queries are asked of the database, which asks
each shard for its groups and what each aggregate came to there; the
best of five after one that reads the pages in. Every server, the
router and the client share the machine. On this day its own scan of
the table on one thread read Q1 at 15.6M rows a second and Q6 at 18.5M,
and on four 52.3M and 62.0M, where the table above has 18.6 to 21.0,
20.0 to 22.4, 68 to 79 and 77 to 81: the host was not the same. Five
runs:

| | Q1, in all | for each server | of linear | Q6, in all | for each server | of linear |
|---|---:|---:|---:|---:|---:|---:|
| One server, a core | 9.3 to 16.7M | | | 12.0 to 17.9M | | |
| Two, a core each | 19.1 to 32.7M | 9.5 to 16.4M | 0.86 to 1.02 | 23.0 to 34.1M | 11.5 to 17.0M | 0.79 to 1.05 |
| Four, a core each | 39.7 to 47.7M | 9.9 to 11.9M | 0.72 to 1.06 | 44.7 to 51.5M | 11.2 to 12.9M | 0.69 to 1.07 |
| One server, every core | 42.5 to 49.6M | | | 48.6 to 58.4M | | |

"Of linear" is a run's total over its count of one server's figure
in the same run; for four servers the middle of the five is 0.86 for
both queries. One server's figure moved by almost twice between runs,
and so does every ratio to it. Against four times the engine's own
scan on one thread that day, four servers read Q1 at 0.64 to 0.76 of
it.

So, as far as one machine says: four servers of a core each answer
both queries at 40 to 52M rows a second, about what one server reads
with the same four cores, and their total grows with them at 0.72 to
1.06 of linear, 0.86 in the middle, where G6 asks 0.8. That is not G6's
own measure: servers of their own have memory and a bus each, which
these share, and nothing here says how it goes past four. And for a
core it is 9.9 to 11.9M rows a second, about half the 20M G6 asks and
two thirds of what the engine's scan reads on one core the same day.

**Where the third went.** Sampled by the processor's clock on every
core (`perf -a`) while the first query was asked over and over, after
the same load. On one server of a core: nine tenths of its core in the
scan's own work, in the shares the engine's own scan has (above); 6
parts in a hundred in the checkpoint of the load, still packing its
pages for the archive while the query was measured; the rest, the
request, the answers put together and the threads that wait, 4. With
four servers of a core each: 88 parts in a hundred of every core in
the scan, and 9 idle, a server whose shard is read waiting for the
slowest to be read; no checkpoint. None of the three things this
section first suspected shows: an average asked as a sum and a count
shares the sum the query asks of the same column, and its count is
the group's rows, which the scan keeps anyway; a server's shards read
side by side on its one core and the request through the database are
in the 4. So a core through the servers read two thirds of the
engine's scan for three reasons: the scan's own speed, which bounds
both; on one server, a checkpoint that was not the query's; with four,
a machine's memory shared by four processes, which costs the engine's
own scan on four threads a tenth too (above), and the wait for the
slowest. `what_an_analysis_over_servers_costs` now has the load
checkpointed before it measures, as data at rest is, and the scan is
faster (above).

Five runs of `main`'s and five of this, in turn, on the machine of the
second table above, the same day; `main`'s measure as it was, without
the checkpoint first:

| | Q1, `main` | Q1, now | for each server, `main` | now | of linear, `main` | now |
|---|---:|---:|---:|---:|---:|---:|
| One server, a core | 9.5 to 13.0M | 12.6 to 17.9M | | | | |
| Two, a core each | 22.9 to 30.8M | 27.4 to 35.8M | 11.4 to 15.4M | 13.7 to 17.9M | 0.92 to 1.23 | 0.82 to 1.09 |
| Four, a core each | 40.6 to 58.5M | 51.4 to 67.7M | 10.2 to 14.6M | 12.9 to 16.9M | 0.88 to 1.32 | 0.72 to 1.34 |
| One server, every core | 44.1 to 51.6M | 51.2 to 61.5M | | | | |

| | Q6, `main` | Q6, now | for each server, `main` | now | of linear, `main` | now |
|---|---:|---:|---:|---:|---:|---:|
| One server, a core | 11.8 to 14.2M | 18.3 to 19.8M | | | | |
| Two, a core each | 25.9 to 34.5M | 28.4 to 39.1M | 13.0 to 17.2M | 14.2 to 19.6M | 1.07 to 1.32 | 0.78 to 1.03 |
| Four, a core each | 46.2 to 56.7M | 54.8 to 77.1M | 11.6 to 14.2M | 13.7 to 19.3M | 0.90 to 1.01 | 0.72 to 1.03 |
| One server, every core | 47.0 to 59.2M | 54.8 to 66.8M | | | | |

One server of a core now reads the first query at 17.2 to 17.9M in
four runs of five (12.6 in the other), what the engine's own scan reads
on a thread there, 16.3 to 18.5M: through a server, nothing of the
third is left. Four servers read it at 12.9 to 16.9M a core, where
`main`'s read 10.2 to 14.6M; the middle of five is 0.90 of linear,
where `main`'s was 0.94, the ratio moving with one server's figure as
much as with four's. That is still not G6's 20M a core, and not on
servers of their own. What is left between a core and 20M is the scan:
half its time is the walk along each row to its eleventh column, past
the columns the query does not read, and near a fifth is waiting for
memory, the next leaf's and the page cache's to find it, which with
columns stored apart is the query's columns alone: "Columns kept
apart", below, and there a core through the servers reads 45.7 to
50.2M.

The answers are one answer over one server, two, four and every core,
but for the rounding of their sums: each shard's tree
is shaped by the order its rows were written in, eight inserts at a
time, and so is the order its runs are added in. From one run to the
next on the same rows, they are the same to the last bit.

### Columns kept apart

A server of a cluster keeps the columns that scans read a second time,
apart from the rows (`DESIGN.md`, "Columns kept apart"). Measured on a
4-core 2.1 GHz Xeon, the kind of machine of "A query that reads a
whole table"'s second table, on which `main`'s scan reads faster today
than it did then: so each figure here is beside `main`'s, or beside
the same rows without columns, from the same minutes.

**Through the servers**, which is G6's measure:
`what_an_analysis_over_servers_costs`, six million rows, `main`'s
servers and these in turn, millions of rows a second for each core. The
measurement waits, as data at rest has waited, until the columns are
made, which takes two queries and some seconds:

| | Q1, `main` | Q1, now | Q6, `main` | Q6, now |
|---|---:|---:|---:|---:|
| One server, a core (two runs) | 18.4, 20.0 | 46.1, 50.2 | 20.8, 21.5 | 73.3, 74.3 |
| Two, a core each (two runs) | 18.4, 18.6 | 46.7, 48.3 | 20.3, 20.7 | 73.7, 74.8 |
| Four, a core each (three runs) | 19.0, 19.1, 19.1 | 45.7, 46.0, 47.0 | 20.8, 21.2, 21.3 | 70.7, 71.3, 75.6 |

So a core reads the first query at 2.4 to 2.5 times what it did, and
over twice the 20M rows a second G6 asks; and four servers read it at
0.91 to 1.02 of four times what one does, where G6 asks 0.8. That is on
one machine, whose memory and bus the servers share. On servers of
their own it is not measured, nor past four.

**In the engine** (`what_columns_cost`, `engine/tests/scan.rs`): two
databases of the same 1.5 million rows, one that keeps columns and one
that does not, asked in turn, the best of nine, in millions of rows a
second by rows and by columns. "By day" groups by 2,500 days, where
finding the group is most of the work:

| | Q1, one thread | four | Q6, one thread | four | by day, one thread | four |
|---|---:|---:|---:|---:|---:|---:|
| All in the page cache | 21.2 / 52.5 | 75.6 / 171.4 | 21.7 / 77.9 | 80.4 / 265.0 | 12.3 / 16.1 | 37.4 / 45.1 |
| 0.1% of the rows changed, all over | 21.0 / 42.2 | 71.3 / 140.6 | 21.6 / 62.5 | 79.3 / 215.1 | 12.3 / 15.5 | 36.0 / 42.2 |
| 0.5% | 19.4 / 39.3 | 69.7 / 163.2 | 21.0 / 77.3 | 76.6 / 259.0 | 12.2 / 16.5 | 34.1 / 43.7 |
| 2% | 18.2 / 44.6 | 66.7 / 165.8 | 19.7 / 76.0 | 71.5 / 255.2 | 11.5 / 16.3 | 33.2 / 43.4 |

A row changed takes its leaf's fifty-odd rows out of the columns until
two scans have found the leaf as it then is: the figures with rows
changed are the best of five queries, by the last of which columns were
made again. With no scan between the changes and the query it is less:
a prototype that made none again read the first query at 47M with 0.1%
of the rows changed, 35M with 0.5%, 20M with 2%, and as fast as rows
with 6%, where nearly every leaf has one.

**From the disk.** The same with a page cache of 2 MB, so that every
block is read from the system, and with the system's cache emptied as
well before each query, so that it is read from the disk (a virtual
one, whose speed was not measured by itself), at 1.5 and at 3 million
rows:

| | Q1, one thread | four | Q6, one thread | four |
|---|---:|---:|---:|---:|
| In the system's cache | 13.0 to 13.5 / 45.6 to 47.4 | 30.7 to 31.5 / 141.4 to 142.2 | 14.4 to 15.2 / 75.1 to 75.4 | 31.5 to 32.1 / 210.0 to 218.7 |
| On the disk | 8.5 to 9.3 / 26.5 to 32.4 | 12.7 / 54.3 to 54.4 | 9.1 to 9.9 / 35.1 to 38.4 | 11.9 to 12.0 / 57.6 to 68.1 |

So a table larger than its server's memory is read at G6's rate by one
thread, and by four at 13.6M a core, the disk's rate and not theirs.

**What it costs.** The seven columns the three queries read take 12.0
bytes a row on the server and 9.6 in the archive, packed, where a row
is 138. Making them, and giving them to the archive, took 0.49 to 0.57
s for 1.5 million rows and 0.95 s for 3 million, about 3M rows a second
of one core, behind the threads that answer requests. Writes and
reads by key were measured in turn with a database that keeps none, the
middle of many rounds:

- rows changed by key, ten to a commit, all in memory: 3.7% fewer to
  2.6% more a second, in six measurements; from a disk with a page
  cache of 2 or 16 MB, 3.5% fewer to 7.4% more in fourteen of fifteen,
  and 10.1% fewer in the other;
- rows appended, by the prototype, whose part in a write is the same:
  1.5% fewer to 0.3% more in three;
- rows read by key: 0.2% fewer to 0.9% more in eight.

None of them leans one way: what a write pays is less than these
measurements tell from nothing. A **checkpoint** of a database that has
columns pays more: beside its layer it writes the map that says which
stand, one more file and one gone, and where segments have most of
their leaves changed it writes those left again. From the disk, a
hundred rows changed all over and a checkpoint of them, forty times:
36 ms where it took 29, on the thread that makes checkpoints and with
no writer waiting. A database without columns writes none.

**In the archive**, after those checkpoints, 1.5 million rows take 178
MB of pages, a base and its layers, and their columns 16.7 MB in five
files: 9 parts in a hundred more, for the columns three queries read.

**A move.** Taking a database up reads what it read before. The first
scan after it reads the columns from the archive, a column of up to 256
leaves at a time: in a test of 6,000 rows, 11 reads of the archive where
the rows take 173. With the archive in a directory of the same disk,
1.5 million rows, the first query's first scan on one thread read 9.4M
rows a second by columns, where it read 1.7M by rows, each brought from
the archive and written to the server's disk as it was read; the second
31.8M, where it read 12.0M. Taking it up took 15 and 11 ms, once each,
and reads the same files.

**A scan of rows** is what it was: a run now finds its leaves from the
branches at its start and not one from another, and read the first
query, in four runs in turn with `main`, at 20.1 to 22.0M on a thread
against 19.6 to 21.0M, and at 73.6 to 77.8M on four against 72.7 to
73.7M.

### TPC-H's other queries

G6 asks every TPC-H answer to be DuckDB's, and all twenty-two are.
`bench/tpch_tables.py
generate` writes the benchmark's eight tables as its own generator
draws them (TPC-H 3.0.1, section 4.2.3: the same keys, domains and
relations between columns, from a generator of the script's own with a
fixed seed; money as floats, as above). `tpch_over_servers`
(`server/tests/cluster.rs`, which says how to run it) loads them into a
sharded database of four shards on two servers, `orders` and
`lineitem` split by the order's key and the other six reference tables,
and asks a third server, which has none of the shards, the twenty-two
queries, with the parameters of
the benchmark's validation run; `bench/tpch_tables.py compare` asks
DuckDB 2.0.1 the benchmark's SQL of the same tables and compares: the
same rows in the same order, every text, date and integer the
same, and every float within a part in a billion. With one figure
changed by a part in a million the script names it and fails. Where
the benchmark orders by keys two rows may share, both are given one
more key (`c_custkey` in Q10, `ps_partkey` in Q11, `o_orderkey` in
Q18), so that there is one order to compare.

| Scale factor | Lines | The same as DuckDB's |
|---:|---:|---|
| 0.1 | 599,562 | all 22 |
| 1 | 6,002,269 | all 22 |
| 2 | 12,006,755 | all 22, with `DATABASE_STEPS_MB` at 128 |
| 3 | 17,997,107 | the 17 asked, Q1 to Q17, with it at 256; Q18 ran past the minute a statement has between servers, and ended the run |

On the 2.1 GHz machine above, at scale factor 1, the first and the
sixth, which are the scan's, took 0.1 s, and the other
fifteen that a shard can answer for its own rows 0.3 to 14 s: the
executor's, joining by a lookup for each row. The five that are
answered in steps (`SCALING.md`, section 6, "A query answered in steps"),
with the most memory each took over what the servers had before it:

| Query | At 0.1 | At 1 | On the server asked, at 1 | On a server with two shards, at 1 |
|---|---:|---:|---:|---:|
| Q13, how many customers have how many orders | 0.25 s | 6.7 s | 121 MB | 465 MB |
| Q15, the suppliers of the greatest revenue | 0.56 s | 8.5 s | 26 MB | 56 MB |
| Q17, lines under a fifth of their part's average | 0.76 s | 11.7 s | under 1 MB | under 1 MB |
| Q20, suppliers with more than half a year's sales in stock | 0.50 s | 3.9 s | 11 MB | 26 MB |
| Q22, customers with no orders | 0.11 s | 1.2 s | 10 MB | 59 MB |

Asked again once the columns that scans read of `orders` and
`lineitem` were kept ("Columns kept apart"), all twenty-two were
DuckDB's again at 0.1, 1 and 2. In that one run at 1 the first and the
sixth took 0.05 and 0.03 s, against 0.11 and 0.09 s the first time. The
five above did not gain by it, 0.9 to 8.4 s against 0.7 to 7.3 s: what
they ask of a shard is mostly the rows of given keys, a join or a look
into a text, which the executor reads from the rows.

What the server asked holds for one query is bounded: 64 MB of rows
as they are in memory (`DATABASE_STEPS_MB`), which Q13 comes near at
scale factor 1, with a row for each of 150,000 customers and for each
customer's orders on each of four shards. The process took 121 MB for
it, about twice the bound, with the answers as sent, the copies on
their way and what the allocator keeps. Past the bound the query is
refused, and says which setting it met: Q13 at a larger scale than 1
needs it raised, and at 2 took 237 MB with it at 128. What a shard's server takes is another
matter: it is the executor's grouping of that shard's rows, a group for each
customer, as for any grouping, and is not bounded. Nor is what the
server asked holds of a grouping's groups in a query that needs no
steps: Q18 groups by order, and at scale factor 1 took 1.7 GB there,
and 1.9 GB on a shard's server, for 1.5 million groups that its
`having` then leaves 71 of.

Three are asked in another form than the benchmark's, for the same
rows. Q11 as
the benchmark writes it did not finish within the client's minute for
a statement: the executor works the subquery in its `having` out again
for each group, though it reads nothing of the group. It is asked in
two statements, its subquery first. Q16's `not in` a subquery's list
is asked as a join that leaves those suppliers out; and Q18's `in` the orders of
large quantities as a `having` over its own groups, each one order,
where a subquery for each order took 21 s once and more than a minute
once (`SCALING.md`, section 6). And two that group what a grouping
gave are said as this database says that: Q13 groups the customers by
a count in a subquery, and Q15 takes the greatest of `each` over the
list of a grouping's rows.

That form is not new, nor of a sharded database alone.
`tpch_groupings_of_groupings_over_one_database` asks one database
that is not sharded Q13 and Q15 so, `each` over the `list_of` a
grouping: both are DuckDB's answers at scale factor 0.1. So they are
of a server built without `cluster`, in 3.3 s and 0.1 s, the first
comparing each customer's row with every other's. (Q15's greatest is a
statement of its own there, as Q11's subquery is and for the same
reason.)

**What it costs what does not use it.** Nothing in a build without
`cluster`: the server's and the benchmark's machine code is the same to
the byte as before the change, and their files the same size. A server
built with it is 254 KB larger (6,358,016 bytes against 6,103,712).

### A query over shards that sleep

A shard nobody uses goes to the archive, and a query over the whole
database reads it there, where it lies, without giving it to a server
(`SCALING.md`, section 6; `DESIGN.md`, "Shards that sleep, and one
moment across shards"). `what_reading_sleeping_shards_costs`
(`server/tests/cluster.rs`, which says how to run it) makes a sharded
database of 64 shards on three servers, a hundred rows in each, waits
until every shard sleeps, and counts the rows three times in a row:
the first count finds every shard asleep; the second comes within the
time a server keeps a database nobody uses, and takes each shard up, as
a query over them did before; the third finds them awake. Built with
`cluster,objects`, the archive and the catalog are in the stand-in
store of the tests, which counts the requests it answers; three runs on
this branch, and three of the same test on `main` (d02458f), on one
machine:

| | this branch | `main` |
|---|---:|---:|
| A count over 64 shards asleep | **34.6 to 40.5 ms** | 306.3 to 329.9 ms |
| Requests of the store for it | **785 to 789** | 3,074 |
| Shards on a server afterwards | **0 of 64** | 64 of 64 |
| The same count again at once: taken up | 321.8 to 371.0 ms, 3,190 to 3,194 requests | (awake) 2.0 to 5.8 ms |
| Awake | 2.6 to 2.7 ms, 128 requests | 1.6 to 4.7 ms, 128 requests |

So a count over sleeping shards takes about an eighth of the time and a
quarter of the requests it took, and leaves every shard where it was:
the requests are the shard's record in the catalog, the listing of its
history and its layers, and the pages the count reads, about twelve for
a shard of a hundred rows. The stand-in answers each request in the
same process, so this time is what the reads cost here and not what a
store far off would take; there each request is tens of milliseconds,
and a server reads eight shards at once. The second count is the price
of the rule that takes a shard up when it is read again soon after: as
much as taking it up cost before. A count of awake shards makes 128
requests of the store on both builds alike, two for each shard; what
they are was not looked into here.

Since then a take-up asks the store what it can at once ("In an object
store"), where the store is slow enough for that to be worth a thread
(`DESIGN.md`, "Pages in the archive"). The same test on the build
before that change (`main`) and after it, on one machine, the two run
in turn, four runs each:

| | before | after |
|---|---:|---:|
| A count over 64 shards asleep | 30.0 to 34.0 ms, 792 requests | 26.5 to 39.0 ms, 744 to 747 requests |
| The same count again at once: taken up | 291.7 to 333.9 ms, 3,200 requests | 269.2 to 307.3 ms, 2,484 to 2,494 requests |
| Awake | 1.6 to 2.3 ms, 128 requests | 1.5 to 2.1 ms, 128 requests |

The stand-in answers in the same process, so nothing here is made at
once: what the read where they lie saves is a request for each shard
whose layers' ends came with their beginnings, and the take-up a fifth
of its requests.

### Queries at one moment

A batch of queries over several shards reads every shard at one
moment. It was an entry of the order like a batch that writes, with
each shard taking its turn and casting a vote on what it read; it is
now an entry that writes nothing, and each shard reads a version at its
place, with no turn and no vote (`SCALING.md`, section 6, "One moment
for the whole query"). `what_one_moment_costs` (`server/tests/cluster.rs`)
asks, one at a time for three seconds, a sum and a count over a table
of 64 rows split over four shards on three servers, each shard's log on
three servers: as two queries on their own, each shard at its newest
commit, and as a batch of the two; with nothing else running, and with
four writers moving money between rows of different shards. Three runs
on this branch and three on `main` (d02458f), on one machine:

| | this branch | `main` |
|---|---:|---:|
| The two queries on their own, median | 0.35 to 0.36 ms | 0.34 to 0.37 ms |
| The batch of the two, median | **0.89 to 1.00 ms** | 3.29 to 3.35 ms |
| The batch, 99th percentile | 2.12 to 2.32 ms | 5.97 to 10.73 ms |
| With the writers: the two on their own | 0.66 to 0.67 ms | 0.65 to 0.72 ms |
| With the writers: the batch | **2.54 to 2.84 ms** | 4.91 to 5.62 ms |
| Transfers the writers made meanwhile | 6,799 to 7,525 | 5,653 to 5,989 |

A batch at one moment costs a third of what it did, and the writers
beside it make a quarter more transfers, since its reads set nothing
aside for them to wait on. What it costs over the two queries on their
own, 0.5 to 0.65 ms here, is the commit of the order, which every such
batch makes and a query on its own does not: so a query on its own
stays at each shard's newest commit, and the batch is how a client asks
for one moment (`SCALING.md`, section 6, "The default, outside a
transaction"). The test `a_batch_of_queries_reads_every_shard_at_one_place_in_the_order`
shows what the moment is for: in a debug build, while six writers moved
money, each of its 20 batches found the total whole, and of 20 sums
asked as a query on its own beside them, 1 to 8 in three runs found a
transfer on one shard and not yet on the other.

## One user's account list

The mail application asks for a user's accounts on every account list
and every IMAP `LIST` or `SELECT`: the mail that is neither expunged, a
draft nor spam, counted once under each address it was sent to, kept
to the addresses on the user's domains, with for each the mails, the
unread, the saved and the newest date, newest first. Over the rows
that is a range of `mails_user_date`, an `each` over four JSON columns,
and a `group_by`. On the host it runs on (one vCPU shared with the
applications) the server's slow log gave it a median of 1.0 s for a
user of 14,914 mails (p90 1.5 s), where Postgres had been much faster
before the move.

`./target/release/bench --accounts` makes that user (150 addresses of
the user's own on three domains, 2,000 outside ones, 8% sent, 5% spam,
1% expunged, bodies of 2 to 60 kB, 1 GB on disk) and runs the
statement three ways: over the rows as the application sends it, from
a summary index that keeps the same totals (`CLIENT.md`, "Summary
indexes"), and on Postgres 16 over its rows; twenty times each after one
run not counted, the summary two hundred times. The two answers of this
server are compared and must be the same. Beside the time the client
sees is the server's own time for the statement, which `explain` and
the slow log give, and the server's CPU per statement. A 4-vCPU Xeon at
2.1 GHz, 32 MB of cache, three runs (each figure is the range of the
three):

| the account list | median | p90 | server's own time | server CPU each |
|---|---:|---:|---:|---:|
| this server, over the rows | 101.6-104.4 ms | 104.2-115.3 ms | 102.5-104.0 ms | 95.5-102.5 ms |
| this server, from the summary index | 6.5-7.0 ms | 7.0-9.5 ms | 6.0-6.2 ms | 6.1-7.0 ms |
| Postgres 16, over the rows | 72.7-84.4 ms | 83.7-89.5 ms | - | 74.5-82.5 ms |

With each server on one CPU and the benchmark on the others
(`BENCH_SERVER_CPUS=1 BENCH_SERVER_MEMORY_MB=256`), two runs:

| the account list, one CPU | median | p90 | server's own time | server CPU each |
|---|---:|---:|---:|---:|
| this server, over the rows | 91.8-104.0 ms | 118.4-123.2 ms | 101.8-104.1 ms | 92.0-104.0 ms |
| this server, from the summary index | 6.3-6.5 ms | 6.8-7.0 ms | 5.8-6.0 ms | 6.0 ms |
| Postgres 16, over the rows | 84.9-85.5 ms | 87.1-87.2 ms | - | 81.5-83.0 ms |

Over the rows the statement read 14,914 entries and 14,914 rows; from
the summary, 1,876 entries (the user's groups: its own 150 addresses
and the outside ones its sent mail went to) and no row. A statement on
one connection uses one CPU either way, so pinning changes little here:
what one CPU of the production host gives is a slower CPU shared with
other work, which the benchmark cannot make. The production figure is
the slow log's, the server's own time; against the server's own time
here, about 103 ms, that host is about 9.7 times slower, and by the same
factor the summary's 6 ms would be about 60 ms there. That is an
estimate from the ratio, not a measurement on that host.

Where the time over the rows went, taken apart on the same data, the
statement made shorter a step at a time and timed in the process that
holds the database (`Embedded`), so with no network in the figures:

| what the statement does | ms |
|---|---:|
| reads the entries and the rows, counts them | 15 |
| and tests three flags | 20 |
| and makes the address lists out of four JSON columns | 69 |
| and groups by address | 78 |
| and counts and finds the newest date, sorted | 93 |
| and keeps the user's domains (`ilike`) | 105 |

With a page cache of 2 MB in place of 32 the first line was 31 ms and
the last 127: the work is done per row, half of it parsing JSON, and
not in reading pages. That is why the summary keeps the totals rather
than the columns: an index that carried the columns would take away the
first and third lines and leave a third of the time, still growing
with the user's mail.

Of what is left, most is the filter on the user's domains, six `ilike`
and `lower` comparisons for each address, most of them outside ones:
taken apart in the process as above, on a first version that kept the
newest date in the group's entry, reading and decoding the 1,313 groups
of that data took about 1 ms and the filter about 2.7 ms more. (Each
group now also seeks its newest date's member.) `like` and `ilike` build their
pattern (`text::Like::new`, in `eval.rs`) again for each value, even
where it is a constant: that is what to look at next, for every query
that uses them.

What keeping it costs a write: durable writes one at a time on one
connection, after a checkpoint (so that what the load or the index's
build left to write out is not counted to them), with the client's time
and the server's CPU per write:

| a durable write, three runs | without the summary index | with it |
|---|---:|---:|
| insert a mail (500) | 683-738 µs, CPU 480-520 µs | 741-818 µs, CPU 540-560 µs |
| change its read flag (2,000) | 125-133 µs, CPU 60 µs | 169-172 µs, CPU 80-95 µs |
| the same, one CPU (two runs): insert | 677-742 µs, CPU 380-420 µs | 769-885 µs, CPU 480 µs |
| the same, one CPU: change the read flag | 150-152 µs, CPU 65-70 µs | 171-182 µs, CPU 90-100 µs |

A change of a flag the summary counts leaves the mail in its groups
(no column of the keys or the filter changed): its totals are worked
out again from the new row, and each group's entry is read and written
once. In the process, with syncs off, a flip of the read flag took 15.4 to
18.6 µs with the summary against 7.0 to 7.7 without (three rounds),
having taken 20.6 to 22.1 before the summary's keys and filter were
worked out once per row image rather than twice. An earlier version of the benchmark built the index
just before the writes it timed, and counted the checkpoint of that
build to them: flag changes then seemed to cost 145 µs more. Building
the index over the 14,914 mails already there took 158 to 179 ms.

### What it costs a server that has none

The kind is in every build. Against `main` before it, on the same
machine:

- **The binary**: 3,382,760 bytes against 3,261,112, 121,648 bytes
  (3.7%) more, the release build of each on this machine.
- **Memory when idle**: 4.74 to 4.82 MB held, three starts, against
  4.68 to 4.72 MB.
- **Requests**: the benchmark's workloads that read through indexes and
  write rows of a table with indexes, on a server with no summary index,
  three runs of each build interleaved, each server driven by its own
  build of the benchmark (operations a second; server CPU per
  operation):

| workload | before | with the kind |
|---|---:|---:|
| session lookup, 1 connection | 76,572-77,627/s; 8.0-8.5 µs | 82,033-102,216/s; 5.5-7.5 µs |
| durable insert, 1 connection | 16,314-17,728/s; 35 µs | 6,388-15,915/s; 35-50 µs |
| mailbox page, 4 connections | 14,870-15,998/s; 112-118 µs | 15,177-15,561/s; 110-111 µs |
| flag update by key, 4 connections | 13,337-14,489/s; 102-113 µs | 14,909-16,224/s; 95-105 µs |
| count unread of 5,000, 4 connections | 453-487/s; 6.4-7.0 ms | 459-482/s; 6.5-6.9 ms |

Every figure is within what the same build varies by from run to run.
The one that stands out, a run of durable inserts at 6,388 a second,
waited on the disk: its CPU per insert was 50 µs and its p99 830 µs
where the others' were 115 to 181 µs. What the kind adds to a request
that meets no summary index is a test of each index's kind as a row is
written and as a ranged index is read, and a look for the named index's
view when a query names one.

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
./target/release/bench-standard --tpcc --only ours,postgres,cockroach   # TPC-C: BENCH_TPCC_WAREHOUSES (4) and BENCH_TPCC_SECONDS (60)
./target/release/bench-standard --ycsb --only ours,postgres   # YCSB A, B, C, F: BENCH_YCSB_RECORDS and BENCH_YCSB_OPERATIONS (100,000)
BENCH_TPCC_BATCH=1 ./target/release/bench-standard --tpcc --only ours   # TPC-C's writing transactions sent to this server as batches
./target/release/bench-standard --order   # transactions across shards, on a model of the cluster's order: see BENCH_ORDER_* in bench/src/bin/bench-standard/order.rs
python3 bench/clients/across.py --server <a server built with cluster> --server-of before=<that checkout's server> --checkout before=<a checkout> --checkout after=.   # what a transaction across shards costs each client: --servers 2 for two behind a router
./target/release/bench --accounts      # one user's account list, over the rows and from a summary index
BENCH_SERVER_LOG=server.log ./target/release/bench --only ours
BENCH_SERVER_CPUS=1 BENCH_SERVER_MEMORY_MB=256 ./target/release/bench   # each server on one CPU, under 256 MB
```

`database stats` (and `BENCH_DETAILS=1`) says how the commits of
optimistic transactions went: as they stood, run again, or in conflict.

Under the rates each run prints what an operation cost its target in
CPU (`CPU per operation`): the CPU time of the server's processes
across the workload, divided by its operations, or the benchmark's own
for a target that runs inside it. The kernel counts that time in
hundredths of a second, so a workload should run for some seconds
before the figure is read: `BENCH_REPEAT=":10"` runs every workload at
ten times its length. A target inside the benchmark also reports the
benchmark's own memory, where it used to report none.

The SQLite family, on the workloads it runs:

```sh
cargo build --release -p hoie-database -p database-bench --features database-bench/sqlite
BENCH_WORKLOADS="session,durable insert,transfer" ./target/release/bench --only ours,sqlite,rqlite,libsql
BENCH_WORKLOADS="session,durable insert,transfer" ./target/release/bench --only ours,embedded,sqlite   # and this database in the benchmark's process
./target/release/bench --only embedded   # every workload, with no server
```

Embedded SQLite is compiled in only with the `sqlite` feature, which an
ordinary build leaves off because it compiles SQLite's C source.
`rqlited` and `sqld` are found on the `PATH`, or where `BENCH_RQLITED`
and `BENCH_SQLD` say; a target that is not installed is skipped with a
line saying so, as Postgres is.

For automated checks, `--json <path>` writes the run's figures as JSON
alongside the Markdown table, and repeatable `--workload <exact name>`
selects workloads without comma ambiguity. `bench/guard.py` runs the
embedded-vs-SQLite, server-vs-Postgres, router-vs-server and
router-vs-rqlite comparisons against `bench/thresholds.json` (ops/s ratios, CPU µs/op ratios, ratios of the
99th percentile where a workload's tail is held, and memory/disk
ceilings), running two targeted confirmation passes on any breach and
judging by the median of all three runs so neither a single VM blip nor a
single lucky retry decides the result. `.github/workflows/bench.yml` runs
this guard on the pull request of a release (one that raises the
workspace's version), on a pull request labelled `bench`, and each night
on `main`. On any other pull request it is skipped: the ten minutes
it takes, and a shared machine's noise, are not spent on every change,
and what a change costs is found by the night's run or by the release's,
not by the change's own. A change to `bench/thresholds.json`, or one
whose cost is in question, is labelled `bench` to be measured itself.
A night's run that does not pass says so to a Discord channel, if the
repository has that channel's webhook as the secret
`DISCORD_WEBHOOK_URL`.

Each floor and ceiling against a rival stands within a quarter of the
worst the continuous build's machine measured in the runs it passed
(34 of the embedded engine's and the server's suites, 18 of the
cluster's, 14 of rqlite's): a floor no lower than three quarters of the
least ratio, a ceiling no higher than 1.25 times the most, and each
footprint no higher than 1.25 times the most measured. None was moved
further from what it held before. Those on one connection to a server,
against Postgres, through the cluster's router and against rqlite, are
of six runs since with the benchmark and the server on one CPU (see
"The run"), which moved those ratios: across two CPUs the server's CPU
for a lookup was 1.6 to 3.3 times Postgres's in 36 of 38 runs, and
four to six times what the same build takes on one, where it is 0.64
to 0.69 of Postgres's; so each lookup on one connection is held in CPU
too. A seventh run on one CPU is not among
them: on its machine two limits that one CPU does not touch failed as
well (the tail of the bulk insert against SQLite, and rqlite's CPU on
sixteen connections), so the guard failed there whatever these were;
it now puts such a breach down to the runner where the same figure
passes against the base (below). There the server took 1.09 of Postgres's rate on one connection and
0.89 of its CPU, and the router 1.35 of rqlite's rate. Three are left wider: Postgres's
full-text search, whose own rate went from 84 to 2,090 searches a
second from one run to another; the bulk insert of JSON documents,
which seven runs are too few to hold closer; and a first connection
to a cluster, for the reason given with it below. They are not
closer because the machines the build is given differ: set a tenth past
the worst of 32 runs, three of them failed in the next two, and the
server's own CPU for an unlogged upsert took 19 to 28 µs from one run
to another, Postgres's 24 to 46.

So a ratio to a rival cannot show a change of ours much smaller than
how much that ratio moves from one machine to the next: the unlogged
upsert's CPU was 0.44 to 1.15 of Postgres's in runs of code that
passed, and a ceiling that holds all of them holds a change that takes
half as much CPU again. One build run in turn with itself on one
machine moves far less: in two runs of the comparison below on the
continuous build's machine, each of a build against itself, each
workload it holds stayed within 0.82 and 1.20 of itself, and within
0.89 and 1.07 in one of them. So the guard also measures the
embedded engine, the server and the cluster's router against themselves
as an earlier commit built them (`--base-binary`, `--base-bench`, and
`--base-cluster-binary` for the router), each run by its own build's
benchmark: the pull request of a release against the release
before it, any other pull request against the branch it is for, and
the night's run against `main` as it was a day before, and a night
after a day of no merges against the last release, the newest
`rust-v<version>` tag `main` holds, so that it too has a base to tell the
runner by, and measures what has come in since that release
(`bench/base_commit.sh`; before any release, or on the release itself,
there is none). The
two run in turn, three rounds, which goes first alternating from round
to round so that a machine that slows or speeds over the run favours
neither, and each workload is judged by the median of its rounds'
ratios, this build's over the base's, against the `against_base` floor
on the rate and ceiling on the CPU an operation in
`bench/thresholds.json`; one that breaches runs two rounds more, and is
judged by the median of the five. A rate there is judged otherwise:
by the more favourable of that median and of each build's fastest
round over the other's. A stall of the continuous build's disk slows
the rounds it falls in and never speeds one, so the fastest round of
each build is what it does unstalled on that runner. A round in which
the base is lucky (a full-text search that finds its index merged) is
outvoted by the median; one in which this build is lucky is not, and
carries it. A change that slows every round lowers both, and fails: an
extra sync, or a wait, on every commit. One that slows only some of its
rounds passes on the rate, by however much it slows them, and the tail
shows it only where the tail is held, which of the rates held against
the base is the bulk insert's alone. Put on the rounds of 731 rates of
builds of the same code, a slowdown of 30% in two rounds of three
passed 96% of them this way and 12% by the median alone; one of 20% in
every round 62% and 50%; one of 25% in every round 9% and 8%. Judged by the median alone, builds of the same code failed
the rate floor on runners whose disk stalled under one of them for a
round or two: the server's transfer sent whole, all into one account
at 0.65 of itself, the router's durable insert on sixteen connections
at 0.76, the server's bulk load at 0.75; by their fastest rounds they
were 0.99, 0.97 and 1.02. Where even that fails while the base's own
rounds of the workload were more than five times apart
(`unsteady_base_spread`), the runner's disk could not measure that
rate at all, and the breach is put down to the runner: of 606 rates
against the base in the guard's runs, the base's rounds were at most
3.8 times apart, but in one 26 times (the server's transfer sent whole,
as one request, from 25,801 a second to 992), where this build's
fastest round was 0.55 of the base's. This build's own rounds must be as
far apart too: a change that is steadily slower, whose writes the disk
flushes during the base's next rounds, is not excused by the stalls it
leaves them; and this build's unsteadiness alone excuses nothing. The router is measured on every
workload the cluster's and rqlite's suites hold. The bulk insert of
JSON documents is held on its 99th percentile too (1.43, a quarter past
the most of 22 comparisons on the continuous build's machine, 1.14),
and each target's CPU over the whole run, the median of the three full
rounds, against a ceiling of its own (`max_total_cpu_ratio`, 1.25). A limit that cannot be told from the
noise is null there: the CPU of the embedded engine's lookup and
insert on one connection, which is two to five of the 10 ms ticks the
kernel counts CPU in, and so the CPU of the durable insert on one
connection, of the embedded engine, the server and the router alike: it
is counted in steps of about 5 µs an insert against 15 to 80, and
builds of the same code put it at up to 1.5 of itself. Its rate is
held, on all three: the server's ran at about 13,500 a second on the
continuous build's disk or about 5,000, from one run to the next,
whichever build it was, which judged by the median of its rounds alone
could not be held; by each build's fastest round too, builds of the
same code have measured 0.90 to 1.41 of each other on the server, and
0.96 to 1.65 on the router, in every run since the benchmark took one
CPU for a workload on one connection, while a wait of 200 µs added to
each sync of the log brings them to 0.36 and 0.40. The server's session lookup on one connection, which ran with
its middle request at 13 to 15 µs or 31 to 37 µs as the benchmark and
the server landed on the CPUs, is held now that both run on one (see
"The run"): measured twice in each of four runs of the guard, once
directly and once as the cluster's reference, it was within 5% of
itself in rate and in CPU. Two are
wider, for a round in four that lands far from the others in either
build: the full-text search (0.5 and 2.0), which fell
to 0.60 to 0.69 of the other build's rate in three of eleven rounds, as
it finds its index merged or not, and the CPU of the transfer all into
one account (1.6), which rose to 1.33 to 1.46 of the other's in three.
A first connection to a cluster has no limit there: it reports no CPU, and its rate was 0.66 of itself in the first
run of the comparison, which was of a build against itself. A workload the base's thresholds do not
name is new, and is not measured against it. A change to what a
workload does is measured as a change in how fast it is done: one that
means to change it renames it.

The base also says whose a breach of a rival's limit is. A ratio to a
rival moves with the machine the run is given as well as with the
build; a ratio to the base, measured on that machine in the same run,
moves with the build alone. Limits against a rival come from runs the
guard passed, so a kind of runner slower than any of those never widens
them, and on such a runner the guard failed builds that `main` failed
too: on one, the server took 14.0 µs a lookup whichever of the two
builds it was, and 0.90 of Postgres's CPU against a ceiling of 0.87.
So a rival's limit that breaches while the same figure of the same
workload, against the base, is within the runner's band is put down to
the runner: the summary lists it under "Breached by the runner, not by
this build" and marks it `RUNNER`, each with the figure against the base
and the band, the job's log warns of it, and the run passes. The band
(`runner_band` in `against_base`) is what identical builds differ by on
the continuous build's machine, and no more: 0.90 on the rate and 1.10 on
the CPU an operation (the rate by the estimate above, the CPU by the
median of its rounds), where builds of
the same code measured 0.89 to 1.05 and 0.97 to 1.07 when the
comparison was first run (above); 1.10 on the total CPU, which was 0.99
to 1.01; and, on the bulk insert's 99th percentile, 1.35 for the
embedded engine and 1.43 for the server, the most the same code reached
in a comparison with itself. That tail moves far more than the rate or
the CPU: most such comparisons kept it within 1.14, but one put the
embedded engine at 1.35 and another the server at 1.43, its ceiling, so
a band that covers what the same code does is barely narrower than the
ceiling there. The full-text search
and the contended transfer, wider against the base, need no wider band:
the same code kept the search's rate at 0.96 or more and the transfer's
CPU at 1.07 or less. A suite's total CPU ratio to
its rival is put down to the runner only by the CPU of that suite's own
workloads against the base, taken from the same full rounds, and only
while the target's CPU over the whole run is within the band too:
the router's whole run is of the cluster's and rqlite's workloads
together, and a cost confined to one suite's would move it by half as
much; and the embedded engine's suite's workloads include the bulk
insert of documents, on a database of its own that neither side's whole
run counts, which is most of their CPU. Where one of the suite's workloads reports no CPU, or is not run
against the base, there is no such figure and nothing to excuse it; so
the cluster suite's total CPU ceiling, which a first connection reports
no CPU of its own beside, is never excused. Nothing else is: a breach fails where the figure
against the base is outside the band, though within the base's own
limits (listed under "Breached, and not by the runner alone"), where it
breached, where the base held no such figure or has no band for it (a
run with no base, a workload new to it, a limit of null there), and
always for idle and peak memory and disk, which are this build's own
and no ratio to anything. What that gives up is a drift of no more than
the band each release, wearing down the lead over a rival: that is
reported and not failed, and the night's runs show it.

A third comparison is of this server with itself: as the one server of a
cluster, reached through the cluster's router (`--only cluster`, with
`--cluster-binary` naming a server built with the `cluster` feature),
against the ordinary build on its own. What it guards is what a cluster
adds to a request, and to a first connection:

| | on its own | through a cluster's router | ratio | floor |
|---|---:|---:|---:|---:|
| Session lookup, 1 connection | 23,219 /s | 13,926 /s | 0.60 | 0.40 |
| Session lookup, 16 connections | 111,409 /s | 82,226 /s | 0.74 | 0.42 |
| Durable insert, 16 connections | 24,181 /s | 23,071 /s | 0.95 | 0.65 |
| A connection, to the first row read | 0.18 ms | 7.0 ms | 0.03 | 0.004 |

One run of `bench/guard.py --suites cluster` on the 4-core machine of
"What a cluster costs". The floors were seven tenths of what the
continuous build's own machine measured, where they are enforced and
where the router costs a lookup more than it does here (0.53 and 0.57
on one and on sixteen connections); the one on sixteen is now three
quarters of the least of 18 runs there, 0.57, and the one on one
three quarters of the least of six runs there with the benchmark and
both servers on one CPU, 0.54. The last row is a connection to a database that
is there, against one to a database that was let go a moment before and
is woken from the file its server kept: the wake the cluster was built
to make cheap. Its floor is wide, since a wake is three records written
and synced and a continuous build's disk is no measure of a disk; it
catches a wake that has come to cost a different kind of thing, not one
that is a little slower.

A fourth is of that cluster against rqlite, which it is meant to take
less than: a single node of rqlite 10.8.1, fetched by the continuous
build and checked against the hash of the file that was measured by
hand, on the six workloads the SQLite family runs
(`--suites rqlite`). What is held is what the cluster's server takes,
under ceilings that are themselves under what rqlite took (3.4 MB idle
against its 26.8, 19.2 MB at most against its 66.5, 8 MB of data
against its 10.4), its CPU for the run against rqlite's (0.28 of
it at most, and a ceiling on each lookup and on each workload of several connections), and its speed on each workload against rqlite's: floors
of 1.77 to 2.3 times rqlite on
lookups and inserts, 0.71 on the transfer, where the two are level, and 0.21 on the contended
transfer, which rqlite wins and is held to no worse. Each floor is
set from the lower of two measurements, the one made by hand and the
suite's first run on the continuous build's machine, which found
15.2 MB at most, 6.3 MB of data, 0.24 of rqlite's CPU, and ratios of
2.80, 4.23, 2.65, 3.04, 1.17 and 0.30 in the workloads' order; the
transfer's was raised since to three quarters of the least of 14 runs
there, 0.95, and the lookup's and the insert's on one connection to
three quarters of the least of six runs with the benchmark and both
servers on one CPU, 2.37 and 2.54. The router's memory is not in it: the benchmark measures one process of
each.

The CPU ceilings of these two suites stand at 1.15 times what was
measured, not the 1.25 of the other two: 1.30 of the server on its
own where the build's machine has measured 1.04 to 1.12, and for
rqlite 0.13, 0.36, 0.83 and 0.88 of its CPU for an operation where
that one run measured 0.10, 0.31, 0.72 and 0.76. A ceiling nearer
than that is within what one run differs from the next there, and
the rqlite ones rest on that single run. Those on a lookup on one
connection are a quarter above the most of the six runs on one CPU,
which measured 1.07 to 1.15 of the server on its own and 0.14 to 0.19
of rqlite's: 1.45 and 0.25.

The router costs a lookup more here than the 9 µs of "What a cluster
costs": there the router ran inside the test's own process, and here it
is a process of its own on the same four cores as the server and the
benchmark, which is nearer to how it is run and further from what it
costs alone. The server's own CPU for each request is the same either
way (22.5 µs against 23.0).

