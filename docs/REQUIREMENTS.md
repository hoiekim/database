# What the database has to do

This is the list the client API and the test suite are built from: what
an ordinary web application asks of the relational database behind it.
The patterns are the common ones (look a row up by key, page through a
range, upsert a counter, spend a token exactly once, walk a tree, search
text) together with the less common ones that real applications turn out
to lean on.

Each requirement below has an id and says how the database meets it. The
test that covers it carries the id in a comment, so `grep -r R-W4
server/tests engine/tests` finds the proof. `docs/DESIGN.md` explains the choices this
list forced.

Nothing here is SQL. An application talks to the database through a
typed client (Rust, TypeScript or Python), and where a SQL database did the work in a planner or
a stored function, the application now states the access path or builds
the expression itself. A query whose access path is left unstated is
given one by the server where its filter allows (R-Q23); what is stated
is what runs. `docs/CLIENT.md` has the SQL-to-API equivalents.

The scenario suites in `server/tests/` exercise the list the way four
kinds of application would: an identity service, a mail store, a document
workspace and a personal-finance ledger.

## What is left out

Not built, because the applications this is for do not need it:
`LISTEN`/`NOTIFY`, window functions other than a total row count,
`UNION` (two queries, merged by the caller), sequences other than
auto-incrementing ids, triggers and stored functions (each is an
expression the application can build, see R-Q20 and R-Q17), views,
replication, parallel commits (optimistic transactions run beside one
another and commit one at a time), explicit isolation levels, cursors,
`COPY`. A query or a transaction over two databases: a database that
outgrows one server is split into shards and stays one database
(R-O21), and nothing spans two of those. A cluster holds more than one
server can and lets databases come and go; it does not keep a database
available when the server that has it is killed, except the parts of a
sharded database, whose log three servers keep (R-O24). Replication as
a copy that answers queries is left out.

## A. Values

| Id | Requirement | How |
|---|---|---|
| R-T1 | Booleans, 64-bit integers, floats, text, bytes | `Value::{Bool, Int, Float, Text, Bytes}` |
| R-T2 | UUIDs: read in either letter case, printed lower-case, with a total order that keyset pagination can rely on | `Value::Uuid`, ordered by its bytes |
| R-T3 | Timestamps to the microsecond, compared and paginated exactly (rows stamped by one statement are found again by equal timestamps) | `Value::Timestamp`, microseconds since the epoch |
| R-T4 | Calendar dates; date and timestamp text read by the server, an impossible day refused | `Value::Date`; text is parsed when written to a date or timestamp column |
| R-T5 | Exact decimals for money: `NUMERIC(15,2)` and `(15,6)`, rounded to scale on write, overflow refused, compared exactly (`a.amount = -b.amount`), accepted from floats | `Type::decimal(p, s)`; floats convert through 15 significant digits, as Postgres does |
| R-T6 | JSON documents stored whole and returned with object keys in Postgres' `jsonb` order (by length, then bytes), so that responses built from them do not change | `Value::Json`, put in that order when parsed and when stored |
| R-T7 | Ordered lists of text or uuids | `Value::List`, `Type::list(..)` |
| R-T8 | Large text: bodies of many megabytes, whose length, first few hundred characters, and byte or character ranges are read without loading the rest | Large values live outside the row; `octet_length`, `left`, `substr`, `substr_bytes` read only the pages they need |
| R-T9 | SQL's NULL: three-valued logic under `NOT`, `IS DISTINCT FROM`, unique indexes that allow many NULLs | Expressions evaluate as SQL does; NULL is not a key in a unique index |
| R-T10 | The first few hundred bytes of a large text beside its row, for a list that previews each (a page of mails with the start of each body), without a lookup per row and without changing what any read answers | `ColumnDef::keep_start`: a copy of the start in the row, used by `left`, `substr` and `substr_bytes` when it holds what they ask |

## B. Schema

| Id | Requirement | How |
|---|---|---|
| R-S1 | Create a table if absent; read back every table's definition; add a column with a default to a table that has rows; drop tables and columns. Serves both styles of migration: versioned steps, and comparing a model with the live schema | `create_table`, `describe`, `add_column`, `drop_table`, `drop_column` |
| R-S2 | Primary keys of one to four columns, of text, uuid, bytes, integers and booleans | Any column types, any count |
| R-S3 | Unique indexes: on several columns, on an expression (`lower(email)`, `lower(btrim(name))`), on part of the table (`WHERE email IS NOT NULL`); a violation names the index, so the caller can choose its message | `IndexDef` with expression keys and a filter; `DbError::constraint` |
| R-S4 | Ordered indexes on several columns, with a column descending, and on part of the table | `IndexDef::on`, `on_desc`, `filter` |
| R-S5 | Defaults: a constant, the server's clock, a random uuid, a row number that an insert may also supply itself | `ColumnDef::default`, `default_now`, `default_random_uuid`, `auto_increment` |
| R-S6 | Foreign keys that cascade, set NULL or refuse; pointing at the same table; cascading through several tables (deleting a user empties everything that was theirs) | `TableDef::foreign_key` with `OnDelete` |
| R-S7 | Checks: a value in a set, a length cap, at most one row in a table | `TableDef::check` |
| R-S8 | Schema changes inside a transaction, committed or rolled back with the rows written beside them (a migration and its bookkeeping row) | Schema changes are transactional like any write |
| R-S9 | An index over the members of a list or of a JSON array, to find the rows that hold a given member (what a GIN index on an array does) | `IndexDef::on_each` |
| R-S10 | A table that need not survive a crash, written as cheaply as possible (rate-limit counters) | `TableDef::volatile` |
| R-S11 | Add an index to a table that already has rows; a unique one fails if the rows have duplicates | `create_index` |

## C. Reads

| Id | Requirement | How |
|---|---|---|
| R-Q1 | One row by primary key or by a unique key, including a bytes key (token hashes): the hottest path of most applications | `Query::key`, `Query::index(.., KeyRange::eq(..))` |
| R-Q2 | Rows equal on some columns, further narrowed by a filter (soft-delete flags, ownership) | An index range plus `filter` |
| R-Q3 | Case-insensitive lookup | An index on `lower(col)`, read with a lower-cased key |
| R-Q4 | A range in order, forwards or backwards, with a limit; keyset pagination on text ascending, integers descending, `(timestamp, uuid)` descending and `(text, uuid)` ascending | `KeyRange`, `reverse`, `limit`; a bound may exclude the cursor row |
| R-Q5 | Offset and limit, and the count of all rows beside one page | `offset`, `limit`, `with_total` |
| R-Q6 | Rows whose key is one of a list (up to 10,000), rows whose column is or is not in a list | `Query::keys`, `index_ranges`, `in_list`, `not_in_list` |
| R-Q7 | `LIKE` and `ILIKE`: a prefix with escaping, a substring anywhere, and the user's unescaped wildcards | `like`, `ilike`, `like_escape` |
| R-Q8 | The server's clock in filters and results: `expires_at > now()`, `now() - interval`, a computed "is stale" column; one value for the whole transaction, so that the database can be the only clock | `now()`, arithmetic on timestamps |
| R-Q9 | Joins of two and three tables, inner and left, including a table with itself, with conditions on both sides | `join`, `left_join`: one lookup per row, by a key the client names |
| R-Q10 | A value from another query inside an expression: a scalar, `EXISTS` and `NOT EXISTS` reading the outer row, `IN (query)`; a permission predicate repeated across many statements | `scalar`, `exists`, `list_of` |
| R-Q11 | Aggregates: count, count of rows matching a condition, sum, min, max, average; grouped by one or two columns; filtered and ordered by the aggregate; distinct | `count`, `sum`, .. with `.filter(..)`, `group_by`, `having` |
| R-Q12 | Group by each member of a list held in the row (the addresses of a message), counting each row once per member | `group_by` on a list expression marked `each` |
| R-Q13 | JSON: a member by path, as JSON or text, negative indexes from the end; containment; key or member present, any of, all of; array length; merge, remove a key, drop nulls; build an array or object | `json`, `json_text`, `json_contains`, `json_has_any`, `json_merge`, .. |
| R-Q14 | Lists: value in a list column, two lists overlapping, joined and de-duplicated, position of a member | `in_list`, `list_overlaps`, `list_concat`, `Func::ListDistinct`, `Func::ListPosition` |
| R-Q15 | Text functions: lower, trim, length in characters and bytes, first n characters, substring, position of a substring, concatenation | `lower`, `left`, `substr`, `strpos`, `concat`, .. |
| R-Q16 | Arithmetic and the functions around it: least, greatest, ceil, power, sign, absolute value, a field of a date, seconds since the epoch (a rate limiter's window, a score) | Operators on `Expr`, `least`, `greatest`, `Func::{Ceil, Power, Sign, DatePart}` |
| R-Q17 | Full-text search: English stemming, every word required, ordered by rank, with an excerpt marking the matches; and a variant without stemming where each word matches as a prefix and a title match outranks a body match | A full-text index per table, `Query::search`, `Expr::Rank`, `Func::Headline`; `Func::Matches` for text that has no index |
| R-Q18 | How alike two texts are, by shared three-letter runs (`pg_trgm`), as a number in a score | `Func::Similarity` |
| R-Q19 | A tree in one table: a row's ancestors up to a stopping row, its descendants in depth order skipping trashed branches, whether one row is inside another's subtree | `Query::ancestors`, `descendants`, `prune`, `stop_at`, `Expr::Depth` |
| R-Q20 | Filters and sort orders built at run time from a user's choices: nested and/or to depth 10, up to ten sort keys with empty values last, a sort key looked up in another table, text read as a number or a time | Expressions are data: the application builds them; `try_cast`, `Func::ParseTimestamp`, `nulls_last`, a subquery as a sort key |
| R-Q21 | Several reads that see one moment of the database | A reading transaction |
| R-Q22 | Converting between types, failing loudly or giving NULL; a wrong-typed comparison is an error, not an empty result | `cast`, `try_cast`; comparing text with a number is `TypeMismatch` |
| R-Q23 | A query that names no way in does not read the whole table where its filter is a range of a key: equality on the leading parts of the primary key or of an index, then a range on the next; the same for the query inside a join or a subquery. It answers exactly what it would have, reading every row: the same rows in the same order, or the same error. A way in that is named is read as named, and a query can ask for the whole table | The server chooses by rule when the statement runs (`engine/src/plan.rs`); `Query::whole`; `DATABASE_PLAN=off` |
| R-Q24 | A sorted page of a table (`order_by`, `limit`) that names no way in is read from an index that is in that order, and the read stops when the page is full, where its rows come out exactly as the sort would leave them | The same choice; rows that tie must come in primary key order |
| R-Q25 | Totals per group asked for on every page view (a user's mail counted per address) cost the groups, not the rows under them, whichever process wrote the rows: counts, sums, the newest and the oldest, each over the rows a condition keeps, and an item of a list counted as a group of its own. They are what the grouped query over the rows gives | A summary index (`IndexDef::summary`), kept by every write in its transaction and read by naming it |

## D. Writes

| Id | Requirement | How |
|---|---|---|
| R-W1 | Insert a row leaving columns to their defaults, and get the stored row back (`RETURNING *`) | `Insert::returning`, `returning_all` |
| R-W2 | Insert many rows at once: 500 in a statement, 2,000 in a statement, 10,000 in a transaction, all or nothing | Several `values`; a transaction |
| R-W3 | Insert the rows another query produces | `Insert::from_query` |
| R-W4 | Upsert: on the primary key, on a composite or expression unique index; the update reads both the stored row and the proposed one (`hits + 1`, a window that restarts after a time, a list union, a lease that passes when it expires); the update may be declined by a condition, which the caller sees as no row | `on_conflict_update(index)`, `excluded(..)`, `update_where` |
| R-W5 | Insert unless present, and learn which happened | `on_conflict_do_nothing` and what `returning` gives |
| R-W6 | Update by key or by filter, many rows at once, assigning expressions, returning the new row and the old values | `Update::set`, `returning`, `old(..)` |
| R-W7 | Compare-and-swap: an update or delete conditional on the row's current state, whose row count is the answer (redeem a code once, spend a recovery code) | The filter is checked and the row written under one lock |
| R-W8 | Update or delete rows chosen through a join, returning the joined table's columns (`UPDATE .. FROM`, `DELETE .. USING`) | `Update::rows(query with joins)` |
| R-W9 | Update the first n rows in some order, as one step: lease a batch from a queue (`FOR UPDATE SKIP LOCKED`) | `Update::rows(query.order_by(..).limit(n))` |
| R-W10 | Delete by range or filter, with cascades | `Delete` |
| R-W11 | Constraint errors the caller can tell apart: unique (with the index's name), foreign key, not-null, check, out of range | `ErrorCode`, `DbError::constraint` |
| R-W12 | Allocate the next number of a counter atomically, seeding it from the data the first time | An upsert whose inserted value is `scalar(max query)` |
| R-W13 | Change a whole subtree in one step: trash it, restore what was trashed together, delete it returning what was removed, move it | `Update`/`Delete` over `descendants` |
| R-W14 | An update or a delete by a filter that names no way in finds its rows as R-Q23 has a query find them, and changes exactly the rows it would have, to the same values, returning the same | Its rows are found by the same function as a query's, all of them before any is written |

## E. Transactions and concurrency

| Id | Requirement | How |
|---|---|---|
| R-X1 | Several statements as one: all applied at commit, none after a rollback, a dropped connection or a crash; after a failed statement the transaction cannot commit | `Client::transaction`, `begin`, `Transaction::commit`; dropping one rolls it back |
| R-X2 | No reader sees a change before it is committed; a transaction's result is as if no other had been interleaved with it. This is what every `FOR UPDATE`, `FOR SHARE`, transaction-scoped advisory lock and lock-ordering rule in an application exists for | One writer at a time per database; readers on snapshots; a transaction that ran beside a writer commits only if it would have answered the same alone, and is otherwise run again |
| R-X3 | Of several clients racing to do a once-only thing, exactly one succeeds | R-W7 under R-X2 |
| R-X4 | A commit is visible to every connection as soon as the client hears of it, because one operation may span pooled connections | Published before the reply is sent |
| R-X5 | A named lock held by a connection across statements, waited for or only tried, freed when the connection drops (migrations, maintenance that one process should do) | `Client::lock`, `try_lock` |
| R-X6 | Savepoints: undo part of a transaction after an expected failure and carry on | `Transaction::savepoint`, `rollback_to`, `release` |
| R-X7 | The clock reads the same throughout a transaction | `now()` is fixed when the transaction begins |
| R-X8 | Many connections from several processes at once (a rolling deploy runs two copies of an application for a moment); a writer that waits too long is told so | A server over TCP; `LockTimeout` |
| R-X9 | A statement that runs too long is stopped | A per-request deadline |
| R-X10 | What was committed survives a crash or power cut; what was not leaves no trace | Write-ahead log, synced before the commit is acknowledged |
| R-X11 | A statement an application runs for every request is sent and understood once, and then run with new values each time (a prepared statement) | `Prepared`, `param(n)`, `Db::execute`: each connection keeps the statement decoded |
| R-X12 | A transaction whose statements need no answers from each other, in one round trip; a statement may be a condition of the rest (debit only if the balance allows, and only then credit) | `Client::batch`, `Batch::expect` |

## F. Operations

| Id | Requirement | How |
|---|---|---|
| R-O1 | A dump of every database as one stream on stdout, taken while the server runs and consistent as of one moment, to pipe through compression and encryption to wherever backups go; a restore from stdin into an empty server; a cut-off or damaged dump is refused. What `pg_dumpall` and `psql` do in a backup job | `database dump`, `database restore` |
| R-O2 | A database per application, each with its own password; databases created and dropped at run time (test suites make one per run) | `database create`, admin requests |
| R-O3 | A cheap health check, and the server's time | `Client::ping`, `Client::now` |
| R-O4 | A way to verify the files | `database check` |
| R-O5 | A fixed memory budget well under what a Postgres of the same job needs, and little CPU when idle | One page cache with a byte limit; no background work when nothing changes |
| R-O6 | An application on the server's own host reaches it without the network stack | A Unix domain socket beside the TCP port: `DATABASE_SOCKET`, `?socket=` |
| R-O7 | A slow statement can be seen and understood: how many index entries and rows a query read against how many it returned, and by which way in, named by the query or chosen by the server; on request and, for statements over a threshold, in the server's log (what `EXPLAIN ANALYZE` and `log_min_duration_statement` are used for) | `Db::explain`; `DATABASE_SLOW_MS` |
| R-O8 | The log kept beyond its checkpoints, in a place the operator names, with copies of the data files to apply it to, none of them a copy of a damaged file: every acknowledged commit is in that archive or still in a log file of the data directory, whatever the server is killed in the middle of | `DATABASE_ARCHIVE`: a checkpoint copies each log file there, whole and synced, before it lets it go; `database base`, which checks every page it copies; `database archive` verifies what is there |
| R-O9 | A database as it stood at a moment: at a time, or at a commit. It holds every commit acknowledged by then and none made after; a moment the archive cannot give exactly is refused; a restore that fails or is cut short leaves the server as it was | `database recover`: a base and the log after it, applied as recovery applies a log, built aside and renamed into place |
| R-O10 | An archive that cannot be written (full, unreachable) costs no commit and no availability: commits go on, and the log waits in the data directory until the archive takes it | A log file is let go of only once its copy is in the archive |
| R-O11 | The archive does not grow without end: it holds what restores any moment of the last while, a week unless set otherwise, and what is older goes by itself, as does the history of a database that was dropped that long ago. What it removes never leaves it unable to restore a moment it still claims, whatever the server is killed in the middle of; and nothing goes for its age while the data file is damaged and what the archive holds is the only whole copy | `DATABASE_ARCHIVE_DAYS`: a base whenever the newest is that old, then everything before the newest base that old is removed, bases first |
| R-O12 | A client on another host reaches the server over an encrypted connection, and knows it is the server before it sends its password: by the certificate authorities its system trusts, by an authority it is given, or by the certificate itself. A client asked to do so never talks in the clear instead | TLS 1.3 on the TCP port: `DATABASE_TLS_CERT`, `DATABASE_TLS_KEY`; `?tls=on`, `tls_ca=`, `tls_name=`, `tls_cert=` |
| R-O13 | A server given a certificate serves nothing over TCP in the clear unless it is told to: a greeting that comes so is refused, in an answer the client can read. A server that cannot serve the TLS it is asked for does not start | `DATABASE_TLS`: `required` unless set to `optional` |
| R-O14 | A certificate is renewed without a restart and without disturbing open connections; a renewal that cannot be used leaves the server on the certificate it has | The files are read again when they change |
| R-O15 | A database is moved from one server to another while both run, with everything it holds, and no commit is lost to the move: every commit the first server acknowledged is on the second, and nothing is acknowledged that is not. A move that fails, or is cut off, before the second server has been sent the end of the restore leaves the database on the first server as it was, and nothing of it on the second. One cut off after that (the command or the first server killed, or the second's answer lost) may leave it on both, and then the first takes writes again and is the one to keep | `database move`: the database is held, so that it takes no write, dumped as it stands, restored on the other server, and dropped by the connection that holds it; a hold ends with its connection |
| R-O16 | More databases than one server should hold, behind one address: several servers, any of which can serve any database, and an application that connects as it does to one server, with any of the three clients as they are, in the clear or under TLS. Each database is on one server, and two can never both have it, whatever dies when | `--features cluster`: servers that share an archive and a catalog whose records are replaced by a hard link; `database route`, which sends a connection on by its greeting, or under TLS by the name it asks the server to prove |
| R-O17 | A database nobody uses costs no server anything: no memory, no processor, no connection, though its applications stay connected. It is all in the archive, and is still a database of the cluster | `DATABASE_IDLE_SECONDS`: a database with no request for that long, whatever connections it has, is held, handed to the archive whole, and taken off its server |
| R-O18 | A database is on a server when it is asked for: the first connection to one that no server has waits while one restores it, and is served; a connection without its password wakes nothing. Servers are added and taken away while applications run: one that stops hands over all it has, clients carry on by themselves, and no acknowledged commit is lost on the way | The server given a database has it back when its greeting arrives, after checking the password against the catalog: from the file it kept, if no server has had the database since, and else from the archive; a server that stops lets go of everything; a client lets go of a connection that was answered `Unavailable` |
| R-O19 | A server that is killed loses nothing it acknowledged and has its databases when it is back; meanwhile no other server takes them, since their last commits are on its disk alone. An administrator can give them to another server, knowingly, as the archive has them; what the first server had is then kept whole beside, and never served as the database | A record names its server until that server or `attach --force` says otherwise; a server that starts hands to the archive, as a history of its own, any copy the catalog gives to another |
| R-O20 | What a cluster's servers share need not be a file system: kept in an object store, the archive restores what it restores from a directory, and no two servers are given one database, also when the store is busy, loses an answer after doing what was asked, or cannot keep the one promise the catalog needs, in which case no server starts on it | The `objects` feature: `DATABASE_ARCHIVE` and `DATABASE_CLUSTER` as `s3://<bucket>/<prefix>`. A file of the archive is an upload completed under its name; a record of the catalog is a write made only if its key is free, which the store is seen to refuse before it is trusted |
| R-O21 | One database larger and busier than one server holds: its tables are split by a key over several servers, each part with a writer of its own, and it is one database to its applications, at one address, with any client as it is. A table says the key it is split by, or that every part has it whole; a statement that names the key runs on one part, and one that names none is answered by all of them. A write that one server sends on to another is run once or, if the connection between them breaks, answered as of unknown outcome: it is never run twice | A sharded database (`database create --shards`): shards that are databases of the cluster, a shard key that is the first columns of the primary key, reference tables, and every server answering for the whole. A statement names the key by ranges of it, or by a filter that gives it one value and fails on no row; one by keys of several shards is asked of each for its own (`shard::keyed_by_filter`, `Map::of_shard`) |
| R-O22 | A write or a transaction that touches several parts of such a database happens on all of them or on none, whatever server dies when, and transactions across them are serializable: each sees the others' effects as if they had run one after another. One that its server did not see to its end is finished with nobody acting, and holds up only the rows it touched meanwhile | The order: a database of the cluster that such writes are appended to, run by each shard at its place, each shard's vote on disk before the outcome is decided; an optimistic transaction sealed on each shard and run again at one place in the order |
| R-O23 | A database need not fit on the server that has it, and is not copied to be taken up: a server that is asked for a database another let go answers from the pages it reads, whatever the database's size, and keeps on its own volume no more of its databases' pages than it is told to. What it does not keep is read again when asked for; no acknowledged commit is lost, and no page is taken for one it is not, if a server stops before the archive holds a checkpoint's pages. The archive holds its pages packed, and no more than one and a half times over however often they are written | Layers: each checkpoint's pages written to the archive beside the log, each page packed by itself, and all written again as one when they hold the database half over again; the archive's log files packed; a data file that is a cache of the pages, with a hole for each page not kept; `DATABASE_PAGES_MB` |
| R-O24 | A sharded database loses no answered commit with a server, and goes on without a person: in a cluster of three servers or more each part's log is on three of them, a commit is answered once two have it, and when a part's server is killed or lost another that keeps its log takes the part over, with every answered commit, in under ten seconds. A server that is cut off answers no commit meanwhile, two servers that would take a part over do not both get it, nobody is answered from a part before its record gives it to the server that answers, and a server that returns serves nothing that was taken from it | Followers: the log sent to two other servers after each sync, and the commit answered after one has it; a takeover by the promise of one other copy, the longer of two logs, and the next record in the catalog; the part taken up from the archive's pages as of one checkpoint and the log copy, as a history of its own, by a server that says it is at it and is left to it |
| R-O25 | A query that counts or groups over a sharded database answers as it would of one database that held all the rows, whichever shards hold them: counts, sums, the least and the greatest, averages, lists and whether any or all, by group, with `having`, order, cut and total over the groups of all the shards. What shards cannot each say, an aggregate over distinct values, is refused and not answered wrongly | Each shard gives its groups with what each aggregate came to there, an average as its sum and count; the server that was asked puts them together and finishes the query as the engine finishes one on a single database |
| R-O26 | A query that adds up a table, as an analysis of the whole of it does, is not read a row at a time, nor by one core: counts, sums, averages, the least and the greatest of numbers, by group and under a filter of comparisons, are worked out from the rows where they lie, a leaf of them at a time, on every core of the server, at nine to twenty-six times the rows a second on one core and nearly that again for each core more (`PERFORMANCE.md`, "A query that reads a whole table"). It answers what reading each row as values answers, to the text of an error and the last bit of every value, but for a sum of floats over a table large enough to be read on several cores: that is the same on any machine, by any number of threads and every time, and is the rows' sum but for its rounding | A scan beside the executor for the queries it is sure to read as the executor does (`fast.rs`); any other query, and any row it does not read so, is the executor's, from the query's beginning. A table is cut into runs where its tree divides, whoever reads them, and the runs' groups are put together in the runs' order |
| R-O27 | A cluster spreads what it is asked over its servers by itself: a server added to one at work is given its share of the databases within a minute, and a database that changes servers for it refuses writes for well under a second, with every answered commit kept and none given back and forth. A server that is asked little gives and reads nothing for this | `DATABASE_BALANCE_SECONDS`: each server says how many requests a second it answers; the busiest, where that is a tenth above the average, gives its busiest databases to the one that answers the fewest, as many as bring both nearest the average, and waits for that one to say what it answers since; a database given to a server is not given away by it for a minute |
| R-O28 | A server on its own joins a cluster with its directory as it is: its databases become the cluster's with no dump and no restore, and writes wait only for its restart, for a time that does not grow with their size; one killed as it joins and started again loses no answered commit. A database whose name the cluster has is not served, and is not lost: it is kept whole in the archive | `DATABASE_CLUSTER` given to a server whose directory has databases: each is entered in the catalog as its own as the server begins (`note_local`); the first checkpoint gives the archive every page while it serves, the data file is from then on the cache of the archive's pages, and the log stays until the archive has them. One whose name the cluster has, or had, goes to the archive whole under its own history (`begin`), for `database recover`. Measured: 13 to 27 ms at 10 MB and at 1 GB (`PERFORMANCE.md`, "Growing in place") |
| R-O29 | A database of the cluster that is not sharded is made sharded where it is, under its name and at its address, and its shards are split, while it is written to: no dump, no page copied, and writes refused for moments that do not grow with its size; every answered commit is there afterwards, once, in the shard its key says, also where its server is killed in the middle and it is asked again. A table that may not be split as asked is refused by name, with nothing changed | `database shard` (`Admin` 25): shard 0 made from the archive's pages of a checkpoint and told its tables' keys (`check_shard_tables`), then each shard split in two on its server: halves taken up from a checkpoint's layers, each removing the other's rows and given the shard's log since but for those rows (`Tx::replay_held`), the shard held for its last commits, one record that makes the split, and a split already made not made again (`Shard::Split` carries the bits it splits). A shard refuses a statement for rows by a key that is not its own (`WrongShard`), so that a client whose map is from before a split reads the map again instead of being answered that there is no such row. Measured: at most 103 to 221 ms without a write at 10 MB and at 1 GB (`PERFORMANCE.md`, "Growing in place") |
| R-O30 | A query over a sharded database whose shards nobody uses answers without waking them: a shard that no server has is read where it lies, as each role may read it, and stays on no server and costs none anything; one read again soon after is taken up, as one in use is. It answers as the shards would, awake | The server that answers for the database reads, of a shard it does not find awake and that no server has, its newest pages in the archive as a data file that is only read (`asleep.rs`), and runs the shard's part of the query on them; it notes the shard, and a query that comes to it again within `DATABASE_IDLE_SECONDS` takes it up. A history whose log has commits after its pages is taken up. Measured: 64 shards counted in 35 to 41 ms and about 790 requests of the store, none taken up (`PERFORMANCE.md`, "A query over shards that sleep") |
| R-O31 | A batch of queries over a sharded database finds every shard at one moment: a write across shards whole or not at all, whatever is written meanwhile, without holding up any write | An entry of the order that writes nothing and that no later entry waits for; each shard answers from a version at its place, with every earlier entry's outcome and no later one committed there (`aside::Shard::committed`), with no turn and no vote; given another place where a shard has gone past, and as a batch of the order after eight. Measured: 0.89 to 1.00 ms against 3.29 to 3.35 ms as an entry with votes (`PERFORMANCE.md`, "Queries at one moment") |

## G. Access

| Id | Requirement | How |
|---|---|---|
| R-A1 | Several users of one database, each known by a name and a password of its own, from a client of any protocol version and in any of the three languages | A role, named in the greeting after the database: `shop/reader`, `?role=reader` |
| R-A2 | A user is held to what it was allowed on each table: to read it, to insert into it, to update it, to delete from it, to change its schema. No statement reads or changes a table without the right, by whatever way it comes to the table: a join, a subquery, `returning`, an upsert, a foreign key's check, a delete that cascades, a batch, a prepared statement, a transaction of any kind, `explain`. A refusal does not say whether the table exists, nor does anything else a role is told: of a sharded database neither the shard map nor the server that takes its statements apart | `Rights`, held on a table or on every table; the engine asks at every table a statement comes to |
| R-A3 | Who may do what is decided by the database's own password or the administrator's, and by no role, whatever it holds; a role is answered no administrative request | `Client::roles`: `create`, `grant`, `revoke`, `drop`; `database role` |
| R-A4 | Once a revoke, or the dropping of a role, has been answered, no statement that begins runs by what it took: not one a connection kept prepared, not one in a transaction that was open, and no transaction commits a write past it | Rights are part of each version of the database; a role's open reading or optimistic transaction is ended when its role changes |
| R-A5 | A user that may only read cannot hold up those who write | A named lock takes some right beyond reading |
| R-A6 | Who may do what is as durable as the rows: there after a crash at any moment, whole or not at all; carried by a dump and restored with it; and gone with the table or the database it was about | Roles are stored in the catalog and changed through the log |
| R-A7 | A database with one password and no roles is served as it always was, to clients of every version, and is stored as it always was | The database's password may do anything in it; a catalog without roles is the bytes it was |
