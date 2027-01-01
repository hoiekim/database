# The wire protocol

What travels between a client and the server, byte for byte: enough to
write a client in any language without reading the Rust code. The Rust
crate `protocol/` is the implementation this describes; where the two
differ, the code is right and this file has a bug.

Three things keep them from differing:

- `protocol/fixtures/vectors.json` holds 112 named messages of
  version 12, each described in JSON and given as the bytes the Rust
  crate encodes it to. A test of that crate (`protocol/tests/vectors.rs`)
  fails when the file is no longer what the crate encodes, and another
  checks the limits this document states.
- The clients in `clients/typescript/` and `clients/python/` are written
  from this document, read the same file, and must arrive at the same
  bytes.
- Both clients run their tests against a real server in CI.

What a request *means* (what a query reads, when a transaction
conflicts) is in `CLIENT.md`. This file says how each one is written and
what the server answers.

This document describes protocol version **12**. What a version after 2
added is marked "from version N" where it is described; "Versions" lists
it all in one place. The golden vectors are of version 12, and the
clients in `clients/` greet with version 12.

## The connection

A client opens a TCP connection to the server (port 5454 unless
configured otherwise), in the clear or under TLS (see "TLS" below).
Nothing else is negotiated.

Each side sends **frames**:

```text
length    4 bytes, unsigned, little-endian: the number of payload bytes
payload   that many bytes
```

A frame's payload is one message. A client's payload is a request; the
server's is a response. The largest payload either side accepts is
268,435,456 bytes (256 MiB). The server closes the connection, without
an answer, when a frame claims more; before the greeting has succeeded
it accepts no more than 16,384 bytes.

**One request at a time.** A client sends a request and reads the whole
of its answer before it sends the next; the server reads the next frame
only after it has answered the last. Every request gets exactly one
response frame, with three exceptions: a result may come as several
`Rows` frames (see "Results in several frames"), a dump is answered with
`Chunk` frames until a final `Ok` or `Error`, and a batch is answered
with one result for each of its statements (see "Batches").

A request the server cannot decode is answered with an `Error` of code
`InvalidRequest`, and the connection carries on. An `Error` is always an
answer, never the end of the connection, except in the greeting.

### TLS

A server that was given a certificate serves TLS 1.3 on the same port.
TLS is beneath the protocol: a client that uses it makes the TLS
handshake as the first thing on the TCP connection, and then sends and
reads the same frames, inside it. There is no request that asks for TLS
and no upgrade of a connection that began in the clear.

The server tells the two kinds of connection apart by the first three
bytes: `16 03` and a third byte that is not zero begin a TLS handshake.
A greeting in the clear cannot begin so, since the third byte of its
frame's length is zero (a greeting is at most 16,384 bytes).

- The server shows one certificate and asks the client for none. A
  client must verify the certificate and the name it is for before it
  sends its greeting: the greeting carries the password.
- The server speaks TLS 1.3 only. A client that offers nothing newer
  than 1.2 fails the handshake.
- A server may require TLS. It then reads a greeting that came in the
  clear, answers it with an `Error` of code `AccessDenied` whose message
  names TLS, and closes the connection. It does this whatever the
  greeting says, without looking at the password, which has crossed the
  network in the clear all the same.
- A client that starts a TLS handshake with a server that has no
  certificate is taken for a frame larger than a greeting may be: the
  server closes the connection without an answer.
- TLS is for TCP. A client connected through the server's Unix domain
  socket, where there is one, sends its frames as they are.

Nothing about TLS depends on the protocol version, and nothing in the
greeting says whether it is in use.

## How things are written

Every structure below is its fields one after another, in the order
listed, with nothing between them and no padding. Fields are written
with these encodings:

| Name | Bytes |
|---|---|
| `u8` | one byte |
| `bool` | one byte: 0 for false, 1 for true. Any other value is refused |
| `u16`, `u32`, `u64` | 2, 4, 8 bytes, unsigned, little-endian |
| `f64` | the 8 bytes of an IEEE 754 double, little-endian |
| `i128` | 16 bytes, two's complement, little-endian |
| `varint` | an unsigned 64-bit number, 7 bits to a byte, lowest bits first; every byte but the last has its top bit set (LEB128). At most 10 bytes, the tenth being 0 or 1 |
| `zigzag` | a signed 64-bit number `n`, written as the `varint` of `(n << 1) ^ (n >> 63)` (the shift right is arithmetic): 0, -1, 1, -2 become 0, 1, 2, 3 |
| `bytes` | a `varint` length, then that many bytes |
| `str` | `bytes` that are UTF-8. Text that is not UTF-8 is refused |
| `opt(X)` | a `bool`; if true, an `X` follows |
| `list(X)` | a `varint` count, then that many `X` |

A writer uses the shortest `varint`; a reader also accepts a longer
spelling of the same number (`80 00` for 0).

A decoder checks a count or a length against the bytes left in the
frame, and refuses one that is larger: each counted item takes at least
one byte. (The one exception is the row count of a `Rows` response,
since a row of no columns takes no bytes.) Bytes left over after a
message is read are an error.

Every choice between kinds is a **tag**: one `u8`, or for a function a
`u16`. An unknown tag is refused.

**Nesting.** Expressions, queries, list values and list types may nest
100 levels deep, counted together: a query is one level, an expression
inside it the next, a subquery inside that a third. A message nested
deeper is refused. JSON text is separately held to 100 levels of arrays
and objects. Requests that hold requests (see "Requests inside
requests") are counted apart from both.

## The greeting

The first frame a client sends is a `Hello` request. It must arrive
within 10 seconds of connecting. Like every request (see "Requests") it
begins with `timeout_ms`, here unused, and its tag, 1; then:

```text
Hello: version u32, database str, password str, client str
```

- `version` is the protocol version the client speaks: the newest one
  whose messages it implements, both those it sends and those it reads
  (see "Versions"). A server answers versions 2 to 12.
- `database` is the database to use. It may be empty, with the
  administrator's password, for a connection that only administers. It
  may name a role of the database after a `/`: `shop/reader` (see
  "Roles"). A database's name holds no `/`, and in every version this
  field is a `str`, so a client of any version greets as a role.
- `password` is that database's password, or the administrator's, which
  opens every database and allows the admin requests; or, when
  `database` names a role, that role's password and no other.
- `client` is a name for the client. The server reads it and does not
  use it at present.

The server answers with a `Hello` response, and the connection is open:

```text
Hello: version u32, server str        the server's own version, 12, whatever the client said;
                                      and its name: "database 0.1.0"
```

The name ends in ` (sharded)` when the database greeted is a sharded
one (see "A sharded database"): `database 0.1.0 (sharded)`. A client
that does nothing with that has the database as any other.

or with an `Error` response, after which it closes the connection:
`ProtocolMismatch` if the client's version is below 2 or above 11
(see "Versions"), `AccessDenied` if the database or the role does not exist or the
password is wrong (none of these is told from another), or if the greeting came
in the clear to a server that requires TLS (see "TLS"), `InvalidRequest`
if the first frame was not a `Hello`.

## Requests

A request's payload is:

```text
timeout_ms varint     how long the server may spend on this request, in milliseconds;
                      0 for no limit beyond the server's own
tag        u8         which request
...                   its fields
```

| Tag | Request | Fields | Answer |
|---:|---|---|---|
| 1 | Hello | `version u32, database str, password str, client str` | `Hello`. Only as the first request; later it is `InvalidRequest` |
| 2 | Ping | | `Ok` |
| 3 | Begin | `kind u8, lock_wait_ms varint` | `Ok`. Kinds: 0 read, 1 exclusive, 2 optimistic (see "Transactions") |
| 4 | Commit | | `Ok`, or an error; either way the transaction has ended. `TransactionAborted` when none is open |
| 5 | Rollback | | `Ok`, also when no transaction is open |
| 6 | Savepoint | `name str` | `Ok` |
| 7 | RollbackTo | `name str` | `Ok` |
| 8 | Release | `name str` | `Ok` |
| 9 | Query | `Query` | `Rows` |
| 10 | Insert | `Insert` | `Rows` |
| 11 | Update | `Update` | `Rows` |
| 12 | Delete | `Delete` | `Rows` |
| 13 | Ddl | a schema change, below | `Ok` |
| 14 | Describe | | `Tables`: every table's definition |
| 15 | Lock | `name str, wait_ms varint` | `Flag`: whether the lock was taken |
| 16 | Unlock | `name str` | `Ok`, also when the lock was not held |
| 17 | Now | | `Time`: the server's clock; inside a transaction, the moment it began |
| 18 | Admin | an admin request, below | see "Administration" |
| 19 | Prepared | `id varint, statement opt(Request), params list(Value)` | What the statement answers. From version 3; see "Prepared statements" |
| 20 | BeginWith | `kind u8, lock_wait_ms varint, statement Request` | What the statement answers. From version 3; see "Beginning with a statement" |
| 21 | Batch | `items list(BatchItem)`, where `BatchItem` is `statement Request, expect opt(varint)` | One result per statement, or one `Error`. From version 3; see "Batches" |
| 22 | Explain | `statement Request` | `Rows`: one row of four ints and, to a client of version 7 or later, a text. From version 4; see "Explain" |
| 23 | Shard | what a sharded database or one of its shards is asked, below | By what is asked. From version 11, of a server built with its `cluster` feature; see "A sharded database" |

In tags 19 to 22, a field of type `Request` is a request as this table
gives it, without a `timeout_ms` of its own: its `u8` tag, then its
fields. The frame's one `timeout_ms` is the deadline of every statement
in it. Which requests may stand in such a field is in "Requests inside
requests".

A server that does not know a request's tag answers `InvalidRequest`.

A statement (tags 9 to 14), a `Begin`, and tags 19 to 22 need a
connection that named a database: on a connection that named none they
are `InvalidRequest`. After the database has been dropped, or replaced
by a restore, or moved to another server, they answer `Unavailable` on
every connection that was open before: the client reconnects. A pool
does not keep a connection that was answered `Unavailable` (see "Broken
connections").

### Schema changes

`Ddl` is a `u8` tag and its fields:

| Tag | Change | Fields |
|---:|---|---|
| 1 | CreateTable | `def TableDef, if_not_exists bool` |
| 2 | DropTable | `name str, if_exists bool` |
| 3 | AddColumn | `table str, column ColumnDef, if_not_exists bool` |
| 4 | DropColumn | `table str, column str, if_exists bool` |
| 5 | CreateIndex | `table str, index IndexDef, if_not_exists bool` |
| 6 | DropIndex | `table str, index str, if_exists bool` |

Without the flag, creating what exists is `AlreadyExists` and dropping
what does not is `NotFound`; with it, both are `Ok` and change nothing.

### Prepared statements

From version 3. A connection keeps statements under numbers its client
chooses, so that a statement run often is sent and decoded once and
afterwards named by its number.

```text
Prepared: id varint, statement opt(Request), params list(Value)
```

- `id` is the client's number for the statement: any `varint`. Numbers
  belong to the connection; another connection, or the same client
  after a reconnect, keeps nothing under them.
- **With `statement`**, the connection keeps the statement under `id`,
  in place of any it kept under that number, then runs it. The
  statement is a `Query`, `Insert`, `Update` or `Delete` (tags 9 to 12);
  any other request is `InvalidRequest`. So is a statement over 65,536
  bytes, counted as the payload it would be sent as on its own with a
  `timeout_ms` of 0 (one byte for `timeout_ms`, then its tag and fields):
  such a statement is sent as an ordinary request instead. After either
  refusal nothing has run, and what the connection kept under `id` is
  still kept. A statement that is kept stays kept whatever its run
  answers.
- **Without `statement`**, the connection runs the statement it keeps
  under `id`. If it keeps none, the answer is `NotPrepared` and nothing
  has run; the client sends the same request again, this time with the
  statement.
- `params` are the values the statement is run with, sent with every
  run, with the statement or without it. An expression `Param` (tag 22)
  with number `n` reads `params[n]`, counting from 0 (see "Expressions").
- The answer is what the statement answers when sent as it is, the
  `Param`s read as the values given: `Rows`, or an `Error`. A value is
  checked where it is used, as one written into the statement would be.
- A connection keeps at most 256 statements, and at most 1,048,576 bytes
  of them together, each counted as above. To keep one more, it first
  lets go of the ones used longest ago, a use being any `Prepared` that
  sent or named it, wherever it stood. The client is not told: it learns
  of it from a `NotPrepared`.
- Inside a transaction, the statement runs in the transaction, as any
  statement does. `NotPrepared` and the two refusals above come before
  anything runs: they do not abort the transaction.

### Beginning with a statement

From version 3. `BeginWith` is a `Begin` and the transaction's first
statement in one request.

```text
BeginWith: kind u8, lock_wait_ms varint, statement Request
```

- `kind` and `lock_wait_ms` are those of `Begin` (see "Transactions").
- `statement` is one a transaction runs: a `Savepoint`, `RollbackTo`,
  `Release`, `Query`, `Insert`, `Update`, `Delete`, `Ddl`, `Describe` or
  `Now` (tags 6 to 14 and 17); a `Prepared` (tag 19); or an `Explain`
  (tag 22, see "Explain").
- The answer is what the statement answers, as if `Begin` had been sent
  and answered `Ok`, then the statement.

A client takes it that the connection holds a transaction after a
`BeginWith`, whatever it answered, and ends it with `Commit` or
`Rollback`. The server makes that so:

- **If the transaction began and the statement ran**, the transaction
  is as `Begin` and then the statement would leave it. A statement that
  failed leaves a writing transaction aborted (see "Transactions"); a
  reading transaction carries on.
- **If the transaction could not begin, or the statement was refused
  before it ran**, the answer is that error and the connection holds a
  dead transaction. The transaction could not begin when the wait for
  the write lock ran out (`LockTimeout`), the database is gone
  (`Unavailable`), or the connection named no database
  (`InvalidRequest`). The statement was refused when it is not one of
  those listed above, when a `Prepared` with its statement was refused
  (see "Prepared statements"), or when what is explained is not a
  query. All are `InvalidRequest`. In a dead transaction every statement
  answers `TransactionAborted`, where the connection has its database:
  on a connection that named none, or whose database is gone, a
  statement is answered `InvalidRequest` or `Unavailable` as it is
  outside any transaction, since the database is looked for first.
  `Commit` answers the error the `BeginWith` answered and ends the
  transaction; `Rollback` answers `Ok` and ends it.
  So nothing the client sends next runs outside the transaction it was
  meant for.

Two answers leave no transaction behind, and nothing has begun:

- `NotPrepared`, when the statement is a `Prepared` without its
  statement, or an `Explain` of one, that the connection does not keep.
  The client sends the same `BeginWith` again with the statement.
- `InvalidRequest` on a connection that already holds a transaction.
  The transaction it holds is as it was.

### Batches

From version 3. A batch is a transaction sent whole: statements that
need nothing from each other's answers, run in one request.

```text
Batch:      items list(BatchItem)
BatchItem:  statement Request, expect opt(varint)
```

- Each `statement` is a `Query`, `Insert`, `Update` or `Delete`, or a
  `Prepared` of one. Any other request is `InvalidRequest`, as is a
  batch of no statements.
- A batch is a transaction of its own. On a connection that holds a
  transaction it is `InvalidRequest`, and the transaction it holds is as
  it was.
- Before any statement runs, the server finds every `Prepared` of the
  batch, in order. One it does not keep is `NotPrepared`, and one it
  refuses is `InvalidRequest`, with nothing run: the client sends the
  batch again, with the statement. Statements sent with their
  `Prepared` before that one are kept.
- The statements run in order. Each sees what those before it did, and
  nothing else is written between them.
- **`expect`**, when present, is the number of rows the statement must
  affect for the batch to go on: its result's `affected`, the rows it
  inserted, updated or deleted, or for a query the rows it returned.
  Any other number stops the batch with `Unmet`.
- **When every statement succeeds**, the answer is each statement's
  result, in order: for each, one or more `Rows` frames, the last with
  `more` clear (see "Results in several frames"). A client reads as many
  results as it sent statements. A batch that wrote is on disk when it
  is answered.
- **When a statement fails, or its `expect` is not met**, the batch
  stops there, nothing of it takes effect, and the answer is one `Error`
  frame: the statement's own error, or `Unmet`. The message names the
  statement by its place in the batch, counting from 1.
- A batch of queries alone reads one moment of the database and holds
  no writer up. A batch that writes waits for the write lock as a lone
  write does (see "Time limits"), then holds it until it is answered.

### Explain

From version 4. `Explain` runs a query and answers with what it read in
place of its rows, and from version 7 with the way into each table it
read.

```text
Explain: statement Request
```

- `statement` is a `Query`, or a `Prepared` whose statement is a query.
  Any other request is `InvalidRequest`, and nothing runs; a `Prepared`
  sent with an insert, an update or a delete as its statement keeps that
  statement all the same. A `Prepared` without its statement that the
  connection does not keep is `NotPrepared`.
- The query runs as it would if it were sent alone: in the connection's
  transaction if it holds one, else on its own. A query that fails
  answers with its error, and in a transaction counts as a failed
  statement.
- The answer is one `Rows` frame: `more` false, `affected` 1, no
  `total`, the columns `index_entries`, `rows_read`, `rows_returned` and
  `micros`, and one row of four ints. To a client that greeted with
  version 7 or more the frame has a fifth column, `way`, and the row a
  fifth value, a text:

| Column | |
|---|---|
| `index_entries` | Entries read from indexes: those of an ordered index's range, the children a tree walk found, a search's hits |
| `rows_read` | Rows read from tables: in key order, through an index, by a join or a subquery |
| `rows_returned` | The rows the query returned: its `affected` |
| `micros` | Microseconds from when the server began on the request to when the query finished. For a `BeginWith`, the wait to begin is included |
| `way` | From version 7. The way into each table the query read: see below |

- `way` is for a person to read. It is a list of parts joined by `"; "`,
  each a table's name, quoted and escaped as Rust's `{:?}` writes a
  string, then ` by ` and the way into it:

| The way in | Written |
|---|---|
| The primary key | `its primary key` |
| An ordered index | `index "name"` |
| A tree walk | `a tree walk` |
| A full-text search | `a search of "name"` |
| Every row | `the whole table` |
| A tree read in its own order, for a query sorted so | `its primary key, in its order` or `index "name", in its order` |

  The first part is the query's own way in, if it names one (see
  "Queries"). Then comes one part for each way in the server chose,
  which ends with `, chosen`: for the query itself if it names none, and
  for each query inside it that names none and was run (a join's, a
  subquery's), each distinct choice once, in the order first made, at
  most eight. The whole table is such a choice: it is what the server
  reads where nothing narrower is sure to answer the same. A query of
  no table that chose for nothing has an empty `way`. Examples:

```text
"mails" by index "mails_user_date"
"mails" by index "mails_user_date", in its order, chosen
"mails" by the whole table, chosen
"sessions" by index "sessions_token"; "users" by its primary key, chosen
```

### Requests inside requests

Requests 19 to 22 hold requests. A decoder takes at most three levels of
requests inside the frame's own, and refuses a frame that holds more as
`InvalidRequest`. Which requests the server runs where:

| In | May stand |
|---|---|
| `Prepared`'s `statement` | `Query`, `Insert`, `Update`, `Delete` |
| `BeginWith`'s `statement` | a statement (tags 6 to 14 and 17), `Prepared`, `Explain` |
| `BatchItem`'s `statement` | `Query`, `Insert`, `Update`, `Delete`, `Prepared` |
| `Explain`'s `statement` | `Query`, `Prepared` |

The deepest that runs is a `BeginWith` of an `Explain` of a `Prepared`
with its `Query`: three levels inside the frame's own. A request that
decodes but stands where it may not is `InvalidRequest`.

## Responses

A response's payload is a `u8` tag and its fields:

| Tag | Response | Fields |
|---:|---|---|
| 1 | Ok | |
| 2 | Hello | `version u32, server str` |
| 3 | Rows | `more bool, columns list(str), affected varint, total opt(varint), rows` |
| 4 | Tables | `list(TableDef)` |
| 5 | Flag | `bool` |
| 6 | Time | `zigzag`: microseconds since 1970-01-01T00:00:00Z |
| 7 | Names | `list(str)` |
| 8 | Text | `str` |
| 9 | Chunk | `bytes` |
| 10 | Error | `code u8, message str, constraint opt(str), table opt(str)` |

In `Rows`, `rows` is a `varint` count of rows, then each row as one
`Value` per column, in the order of `columns`, with nothing between rows.

- `columns` names what each row holds. A write without `returning`
  answers with no columns and no rows.
- `affected` is the number of rows a write inserted, updated or deleted,
  whether or not it returned them; for a query, the number of rows
  returned.
- `total` is present for a query that asked `with_total`: the rows there
  are before `offset` and `limit`.

### Results in several frames

A result too large for one frame comes as several `Rows` frames, cut
when a frame's rows pass about 4 MiB. Every frame repeats `columns`,
`affected` and `total`; every frame but the last has `more` set. The
client reads frames until one has `more` clear, and the result is all
their rows in order. A row is never split, so one row with a very large
value makes one large frame.

### Errors

An `Error` carries a code, a message for people, and for the constraint
errors the name of what was broken and its table.

| Code | Name | When |
|---:|---|---|
| 1 | UniqueViolation | A unique index or the primary key already holds the key. `constraint` is the index's name, `primary` for the primary key |
| 2 | ForeignKeyViolation | A row points at a parent that is not there, or a parent still has children that forbid its removal. `constraint` is the foreign key's name |
| 3 | NotNullViolation | NULL in a column that does not allow it. `constraint` is the column |
| 4 | CheckViolation | A row fails one of its table's checks. `constraint` is the check's name |
| 5 | TypeMismatch | A value of the wrong type for its column or for an operator |
| 6 | NotFound | No such database, table, column or index |
| 7 | AlreadyExists | A database, table, column or index of that name is already there |
| 8 | InvalidRequest | The request makes no sense as written, or could not be decoded |
| 9 | KeyTooLong | A primary key or index key over 1,900 bytes |
| 10 | LockTimeout | Waited too long for the write lock |
| 11 | Timeout | The statement ran past its deadline |
| 12 | TransactionAborted | The transaction already failed or ended |
| 13 | AccessDenied | Wrong name or password, or no right to the request |
| 14 | ProtocolMismatch | The server does not speak the protocol version the client greeted with |
| 15 | Connection | The connection broke. A client does not receive this one: clients raise it themselves, for a connection that failed |
| 16 | Io | The disk failed under the server |
| 17 | Corrupt | The server found its own files damaged |
| 18 | Unavailable | The server cannot take the request now; the database was dropped or replaced, or is being moved to another server and takes no writes |
| 19 | Internal | A bug in the server |
| 20 | Arithmetic | Arithmetic that has no answer: division by zero, overflow |
| 21 | OutOfRange | A number too large for its column |
| 22 | Conflict | An optimistic transaction was told something that a commit made beside it has since changed. Nothing of it took effect |
| 23 | NotPrepared | From version 3. A `Prepared` without its statement named a number the connection does not keep. Nothing was run: send it again with the statement (see "Prepared statements") |
| 24 | Unmet | From version 3. A statement of a batch did not affect the number of rows its `expect` gave. Nothing of the batch took effect (see "Batches") |
| 25 | WrongShard | From version 11. A shard was sent a row whose shard key another shard holds, or a statement that reads, changes or removes rows by a shard key another shard holds (its primary-key ranges, or those of an index that begins with the shard key, each fixing the key to one value, or a filter that gives it one value, as under "A sharded database"): the sender's shard map is older than the shard's, as after a split. Also every statement on a connection to a shard that a merge removed from the map, which any server of the cluster answers with the database's password. Nothing was written: read the map again and send the statement where it now says (see "A sharded database") |
| 26 | SeveralShards | From version 11. An exclusive transaction of a sharded database (kind 1) was sent a statement for a second shard. The statement was not run, and the transaction can only be ended: every later statement is `TransactionAborted`, `Commit` undoes it and answers the same, and nothing of it takes effect. Run it again as an optimistic one, which may span shards (see "A sharded database") |

A client reads a code it does not know as `Internal` (19), which is
what the Rust decoder does: a newer server's new code is then an error
of no particular kind and not a failure to decode.

## Values

A `Value` is a `u8` tag and its body:

| Tag | Kind | Body | |
|---:|---|---|---|
| 0 | NULL | | |
| 1 | false | | |
| 2 | true | | |
| 3 | int | `zigzag` | A signed 64-bit integer |
| 4 | float | `f64` | NaN and the infinities included |
| 5 | decimal | `scale u8, mantissa i128` | The number `mantissa / 10^scale`. `scale` is at most 30; the one mantissa that cannot be negated (-2^127) is refused |
| 6 | text | `str` | |
| 7 | bytes | `bytes` | |
| 8 | uuid | 16 bytes | In the order they are printed |
| 9 | timestamp | `zigzag` | Microseconds since 1970-01-01T00:00:00Z. There are no time zones |
| 10 | date | `zigzag` | Days since 1970-01-01; must fit 32 bits |
| 11 | json | `str` | The JSON text. Any valid JSON text is read; the server writes it without spaces |
| 12 | list | `list(Value)` | |

- **bool** has no body: the tag is the value.
- **decimal** keeps its scale: `5.00` is mantissa 500, scale 2, and is
  not the same bytes as `5` (mantissa 5, scale 0), though the two
  compare equal. A column of type `decimal(p, s)` stores every value
  with scale `s`.
- **json** travels as text. What a `json` column returns is the stored
  form, in which object keys are ordered by length, then by bytes, and
  no key appears twice (of a key written twice, the last value). The
  server puts JSON it is sent in that form as it parses it, so a JSON
  value it returns without storing it is in that form too. A JSON
  number that is not an integer of 64 bits is a double.
- A **timestamp** has the range of a signed 64-bit count of
  microseconds, about 292,000 years either side of 1970; a **date**, of
  a signed 32-bit count of days. Both go beyond what most languages'
  date types hold, so a client needs a way to carry the raw number.

Where a text is written to a `uuid`, `timestamp`, `date` or decimal
column, or compared with one, the server reads it as one (`CLIENT.md`,
"Tables" and "Reading"). An int written to a float or decimal column is
widened. Any other mismatch of kinds is `TypeMismatch`.

## Types

A column's `Type` is a `u8` tag:

| Tag | Type | Body |
|---:|---|---|
| 1 | bool | |
| 2 | int | |
| 3 | float | |
| 4 | decimal, of any precision and scale | |
| 5 | text | |
| 6 | bytes | |
| 7 | uuid | |
| 8 | timestamp | |
| 9 | date | |
| 10 | json | |
| 11 | list | the `Type` of its items |
| 12 | decimal(p, s) | `precision u8, scale u8`, with `scale <= precision` and `scale <= 30` |

## Expressions

An `Expr` is a `u8` tag and its body. The fields are listed in the order
they are written, which is not always the order of the Rust struct.

| Tag | Expression | Body | |
|---:|---|---|---|
| 1 | Value | `Value` | A constant |
| 2 | Column | `table opt(str), name str` | A column, optionally of one named table (or alias) of the query. Without a table, the innermost table that has the column |
| 3 | Excluded | `name str` | In an upsert's update: the value the insert proposed |
| 4 | Old | `name str` | In an update's `returning`: the column as it was before |
| 5 | Depth | | In a tree walk: how many steps from a start row |
| 6 | Rank | | In a full-text search: how well the row matches |
| 7 | Not | `Expr` | |
| 8 | And | `list(Expr)` | True when every part is; an empty list is true |
| 9 | Or | `list(Expr)` | True when any part is; an empty list is false |
| 10 | Cmp | `op u8, left Expr, right Expr` | A comparison |
| 11 | IsNull | `negated bool, Expr` | `IS NULL`; `IS NOT NULL` when negated |
| 12 | In | `negated bool, value Expr, list Expr` | Whether the value equals an item of the list |
| 13 | Like | `case_insensitive bool, negated bool, value Expr, pattern Expr` | SQL `LIKE`: `%`, `_`, and a backslash to escape |
| 14 | Arith | `op u8, left Expr, right Expr` | |
| 15 | Neg | `Expr` | |
| 16 | Call | `func u16, args list(Expr)` | A function, below |
| 17 | Case | `branches list(condition Expr, value Expr), otherwise opt(Expr)` | The first branch whose condition is true, else `otherwise`, else NULL |
| 18 | Cast | `lenient bool, Type, Expr` | Converts to the type; when lenient, a value that cannot be converted gives NULL instead of an error |
| 19 | List | `list(Expr)` | A list of the items' values. Lists compare item by item, as SQL row values do |
| 20 | Agg | `func u8, distinct bool, arg opt(Expr), filter opt(Expr)` | An aggregate, over the rows where `filter` is true |
| 21 | Subquery | `kind u8, Query` | A query inside an expression |
| 22 | Param | `n varint` | From version 3. The value `params[n]` of the `Prepared` request the statement is run by, counting from 0 (see "Prepared statements"). `n` must fit 32 bits |

A `Param` is evaluated as any expression is: one whose number is past
the end of `params`, or in a statement not run by a `Prepared` (which
has no `params`), is `InvalidRequest` when it is evaluated. A column's
default, a check and an index cannot hold one: the definition is
`InvalidRequest`.

Comparison operators (`Cmp`):

| 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 |
|---|---|---|---|---|---|---|---|
| `=` | `<>` | `<` | `<=` | `>` | `>=` | `IS DISTINCT FROM` | `IS NOT DISTINCT FROM` |

Arithmetic operators (`Arith`): 0 add, 1 subtract, 2 multiply, 3 divide,
4 remainder. A timestamp plus or minus an int is a timestamp that many
microseconds away; two timestamps subtracted give microseconds.

Aggregates (`Agg`): 0 count (rows, or non-NULL values when given an
argument), 1 sum, 2 min, 3 max, 4 avg, 5 collect (the values as a list,
in the order the rows were read), 6 bool_or, 7 bool_and.

Subqueries: 0 scalar (the first column of the first row, or NULL), 1
exists (whether there is any row), 2 list (the first column of every
row, as a list).

NULL is SQL's: a comparison with NULL is NULL, `And` and `Or` use
three-valued logic, and a filter keeps a row only when it is true.

### Functions

`Call` names its function with a `u16`. Unless said otherwise, a NULL
argument gives NULL. The server checks the number and kinds of the
arguments when the expression is evaluated, not when it is decoded.

| Number | Function | |
|---:|---|---|
| 1 | `lower(text)` | |
| 2 | `upper(text)` | |
| 3 | `length(text)` | In characters |
| 4 | `octet_length(value)` | In bytes, of text or bytes. Does not load a large value |
| 5 | `trim(text)` | Without leading and trailing spaces |
| 6 | `left(text, n)` | The first n characters |
| 7 | `substr(text, start, length)` | Counting characters from 1 |
| 8 | `substr_bytes(value, start, length)` | Counting bytes from 1; gives bytes |
| 9 | `strpos(text, needle)` | Where the needle first occurs, counting characters from 1, or 0 |
| 10 | `concat(...)` | All arguments joined. NULL if any is NULL |
| 11 | `replace(text, from, to)` | |
| 12 | `hex(bytes)` | Lower-case hex |
| 13 | `similarity(a, b)` | From 0 to 1, by the three-letter runs two texts share |
| 20 | `abs(x)` | |
| 21 | `ceil(x)` | |
| 22 | `floor(x)` | |
| 23 | `round(x)`, `round(x, digits)` | |
| 24 | `power(x, y)` | |
| 25 | `least(...)` | The smallest argument, skipping NULLs |
| 26 | `greatest(...)` | |
| 27 | `sign(x)` | -1, 0 or 1 |
| 30 | `coalesce(...)` | The first argument that is not NULL |
| 31 | `nullif(a, b)` | NULL if the two are equal, else the first |
| 40 | `now()` | The server's clock when the transaction began, or for a statement outside one, when the statement began |
| 41 | `parse_timestamp(text[, offset_seconds])` | NULL if the text is not a point in time |
| 42 | `random_uuid()` | A fresh random uuid (version 4) |
| 43 | `date_part(part, value)` | `year`, `month`, `day`, `hour`, `minute`, `second`, `dow` (Sunday is 0) or `epoch`, of a timestamp (in UTC) or a date |
| 50 | `json_get(json, path...)` | The member, as JSON; NULL if absent. A path is text for an object key, an int for an array index, negative ones counting from the end |
| 51 | `json_get_text(json, path...)` | The member as text: a string without its quotes, anything else as its JSON text. NULL if absent or JSON null |
| 52 | `json_typeof(json)` | `object`, `array`, `string`, `number`, `boolean` or `null` |
| 53 | `json_len(json)` | Items in an array. NULL for anything else |
| 54 | `json_contains(a, b)` | Postgres' `a @> b` |
| 55 | `json_has_key(json, text)` | Whether the text is a key of the object, or an item of the array |
| 56 | `json_has_any(json, texts)` | The same for any of a list of texts |
| 57 | `json_has_all(json, texts)` | |
| 58 | `json_merge(a, b)` | Two objects merged, the second winning; two arrays joined |
| 59 | `json_strip_nulls(json)` | Without object members whose value is null, at every depth |
| 60 | `json_remove(json, key)` | The object without that key |
| 61 | `json_elems(json)` | An array's items as a list of JSON values. An empty list for NULL or anything not an array |
| 62 | `json_pluck(array, key)` | The text of that key in each object of the array, as a list, skipping objects without it. An empty list for NULL |
| 63 | `json_array(...)` | A JSON array of the arguments |
| 64 | `json_object(key, value, ...)` | A JSON object from alternating keys and values |
| 65 | `to_json(value)` | Any value as JSON |
| 66 | `json_texts(json)` | An array's items as a list of text: a string as it is, a null as NULL, anything else as its JSON text |
| 80 | `list_len(list)` | |
| 81 | `list_overlaps(a, b)` | Whether two lists share an item |
| 82 | `list_concat(a, b)` | One list after the other. A NULL argument counts as empty |
| 83 | `list_distinct(list)` | Each distinct item once, in order of first appearance |
| 84 | `list_position(list, item)` | Counting from 1, or NULL |
| 90 | `matches(text, query, config, prefix)` | Whether the text holds every word of the query. `config` is `simple` or `english`; with `prefix` true each query word matches words that start with it |
| 91 | `match_rank(text, query, config, prefix)` | How often |
| 92 | `headline(text, query, config, start, stop, max_words, min_words)` | An excerpt around the matches, each wrapped in `start` and `stop` |

## Queries

```text
Query:
  table       str
  alias       opt(str)       what the table is called in expressions
  access      Access         the way in, and the range of keys to read
  joins       list(Join)
  unnest      opt(Select)    a list computed per row; the row is seen once per distinct item,
                             the item readable as a column of the given name
  filter      opt(Expr)
  group_by    list(Expr)
  having      opt(Expr)
  order_by    list(Order)
  offset      varint
  limit       opt(varint)
  select      list(Select)   empty for every column of `table`
  distinct    bool
  with_total  bool           also count the rows before offset and limit

Select:  name str, expr Expr
Join:    kind u8 (0 inner, 1 left), query Query
Order:   expr Expr, desc bool, nulls u8 (0 the default, 1 NULLs first, 2 NULLs last)
```

The server reads the rows `access` names, in key order, then applies
the rest in a fixed sequence: joins (each run once per row so far), the
unnest, the filter, grouping and `having`, the sort, offset and limit,
the select. A table named `""` is one row of no table, for a query that
only computes. The default null order puts NULLs last ascending and
first descending.

**What a query answers is fixed by that sequence. What the server reads
to answer it is fixed only where the query names its way in.** A query
names no way in when its `access` is `Primary` with `reverse` false and
one range whose two bounds are `Unbounded`: every row, which is what a
client's query is until it is narrowed. For such a query, and for each
such query inside another (a join's, a subquery's, an insert's source,
the `rows` of an update or a delete), the server may read a range of
the primary key or of an index in place of every row, where the query's
filter gives one. It does so only where the answer is the one the
sequence above gives over every row: the same rows in the same order,
or the same error. A client can therefore not tell, except by `Explain`
and by the time taken. Any other `access` is read as it is written:
`Whole` (from version 7) is every row and nothing else, and so is a
`Primary` over every key that is reversed. A server may be set to choose
for no query; it then reads every row for one that names no way in.

```text
Access, a u8 tag:
  1 Primary: reverse bool, ranges list(KeyRange)            rows by primary key
  2 Index:   index str, reverse bool, ranges list(KeyRange) rows through an index, in its order
  3 Walk:    start list(list(Expr)), parent str, direction u8 (0 up, 1 down), index opt(str),
             prune opt(Expr), stop opt(Expr), max_depth u32
  4 Search:  index str, prefix list(Expr), query Expr, match_prefix bool
  5 Whole:   nothing more                                   every row, by primary key. From version 7

KeyRange:  lower Bound, upper Bound, nulls bool
Bound, a u8 tag:
  0 Unbounded
  1 Included: list(Expr)
  2 Excluded: list(Expr)
```

- A **bound** is a prefix of the key: its values stand for the key's
  leading parts. "Every row" is one range with both bounds unbounded;
  "the row with this key" is one range whose two bounds are `Included`
  with the same values. Several ranges are read one after another.
- A bound that holds a NULL names no key, and the range is empty,
  unless `nulls` is set: then a NULL in a bound stands for the keys that
  are NULL.
- **Walk** reads a tree held in one table. `start` is the primary keys
  of the start rows; `parent` is the column holding the parent's primary
  key. Going down needs `index`, an index whose first key is that
  column. A row for which `prune` is false is not reached, nor anything
  beyond it; one for which `stop` is true is reached but not followed.
  The Rust client sends a `max_depth` of 1000 unless told otherwise.
- **Search** reads the rows whose indexed text holds every word of
  `query`. `prefix` is the values of the full-text index's leading keys,
  all of them.
- **Whole** reads every row of the table in primary key order, as a
  `Primary` over every key does, and is never replaced by a range of the
  server's choosing. From version 7; a server older than that refuses
  the frame as malformed.

## Writes

```text
Insert:
  table        str
  columns      list(str)      the columns the rows give values for
  source       u8 tag:  0 Values: list(list(Expr))      one list per row, in the order of `columns`
                        1 Query:  Query                 one row per row of the query
  on_conflict  u8 tag:  0 Error
                        1 DoNothing: target opt(str)    skip a row that conflicts on the named unique
                                                        index, or on any when none is named
                        2 DoUpdate:  target str, set list(Assign), filter opt(Expr)
  returning    list(Select)

Update:  rows Query, set list(Assign), returning list(Select)
Delete:  rows Query, returning list(Select)
Assign:  column str, value Expr
```

- The primary key's index is named `primary` wherever an index name is
  asked for.
- An update or a delete changes the rows its query finds, in the
  query's own table; joins only help choose rows and supply values.
- `returning` names what to send back for each row. A select named `*`
  whose expression is the column `*` (tag 2, no table, name `*`) stands
  for every column of the row.

## Definitions

```text
TableDef:
  name          str
  columns       list(ColumnDef)
  primary_key   list(str)             column names
  indexes       list(IndexDef)
  foreign_keys  list(ForeignKey)
  checks        list(Check)
  volatile      bool                  rows need not survive a restart

ColumnDef:
  name         str
  type         Type
  nullable     bool
  default      opt(Expr)
  flags        u8                     bit 0: auto_increment; bit 1: keep_start follows. No other bit
  keep_start   varint                 only when bit 1 is set: 1 to 1,024

IndexDef:
  name     str
  keys     list(IndexKey)
  unique   bool
  filter   opt(Expr)                  only rows for which this is true are in the index
  kind     u8 tag:  0 Ordered
                    1 FullText: config u8 (0 simple, 1 english), fields list(TextField)
                    2 Summary: names list(str), totals list(Total)      from version 10

IndexKey:    expr Expr, desc bool, each bool
TextField:   expr Expr, weight f64
Total:       name str, expr Expr      an Agg: count, sum, min or max, not distinct
ForeignKey:  name str, columns list(str), ref_table str, ref_columns list(str), on_delete u8
Check:       name str, expr Expr
```

- An index key is a column (an `Expr` of tag 2) or any expression over
  the row. With `each`, the expression gives a list and the row is
  indexed once under each distinct item.
- A summary index (kind 2, from version 10) keeps one entry per
  distinct value of its keys, with `totals` over the rows under it that
  pass its `filter` (`CLIENT.md`, "Summary indexes"). `names` names each
  key, one per key; a query that names the index reads one row per
  group, whose columns are the keys under those names and then each
  total under its own. A total is an `Agg` of count (0), sum (1), min
  (2) or max (3), with or without an argument and a filter, never
  `distinct`. A summary index cannot be unique, and a name may not repeat
  among its keys and totals: either is `InvalidRequest`. A server
  describes a table's summary indexes only to a client that greeted with
  version 10 or more (see "Versions"); reading one needs nothing new.
- A column's `flags` byte is, from version 5, what was the bool
  `auto_increment` in versions 2 to 4. A column without `keep_start` has
  `flags` 0 or 1, the same byte in every version. A decoder refuses a
  byte with any other bit set, and a `keep_start` of 0 or of more than
  32 bits.
- `keep_start` is how many bytes of the start of a large value the
  column keeps in its row (`CLIENT.md`, "Tables"). It is for a text or
  bytes column; on any other type, or above 1,024, the definition is
  `InvalidRequest`. A server describes a column's `keep_start` only to a
  client that greeted with version 5 or more (see "Versions").
- `on_delete` is 0 restrict, 1 cascade, 2 set NULL.
- `ref_columns` may be sent empty, for the parent's primary key. The
  server fills it in: `Describe` returns the parent's key columns there.
- The Rust client names a foreign key `<table>_<columns joined by _>_fkey`.
  The name is the client's to choose; it is what a `ForeignKeyViolation`
  reports.

The same encoding of `TableDef` is what `Describe` returns, so a client
decodes definitions, and with them expressions and queries, as well as
encoding them.

## Transactions

Outside a transaction, every statement is a transaction of its own: it
takes effect whole or not at all, and is on disk when its answer
arrives.

`Begin` opens a transaction on the connection, of one of three kinds;
`BeginWith` opens one and runs its first statement (see "Beginning with
a statement"). The connection carries at most one; a `Begin`, a
`BeginWith` or a `Batch` inside one is `InvalidRequest`, and leaves the
transaction as it was. A `Batch` is a transaction of its own (see
"Batches").

| Kind | | |
|---:|---|---|
| 0 | read | Sees the database as of the moment it began. Writes inside it are `InvalidRequest` |
| 1 | exclusive | The database's only writer from `Begin` to its end. `Begin` waits up to `lock_wait_ms` for the write lock, then answers `LockTimeout` |
| 2 | optimistic | May write, and runs beside other writers on a copy of its own. At `Commit` the server checks that no commit made meanwhile changed anything it was told. It waits up to `lock_wait_ms` for its turn to commit |

Statements sent while it is open run inside it and see each other's
effects. `Commit` or `Rollback` ends it. If the connection closes first,
it is rolled back.

- **`Commit` always ends the transaction.** `Ok` means its changes are
  on disk and visible to every connection. An error means it was rolled
  back whole. After either, the connection is outside any transaction.
- **A statement that fails** inside a writing transaction leaves it
  aborted: every later statement, and `Commit`, answers
  `TransactionAborted`, until a `Rollback`, or a `RollbackTo` a
  savepoint taken before the failure. In a reading transaction a failed
  statement changes nothing and the transaction carries on.
- **`Conflict`** is how an optimistic transaction fails: its `Commit`,
  or an earlier statement of it, answers with that code when a commit
  made beside it changed something it had been told. Nothing of it took
  effect. The client sends `Rollback` if the transaction is still open
  (a `Commit` that answered has ended it), and runs the work again from
  the start.
- **Savepoints** (`Savepoint`, `RollbackTo`, `Release`) belong to
  writing transactions. `RollbackTo` undoes everything since the
  savepoint, which stays in place, and clears the aborted state.

What the Rust client does, and the TypeScript and Python clients after
it, for "run this work in a transaction":

1. Begin an optimistic transaction and run the work.
2. If the work succeeded, `Commit`. On `Ok`, done. On `Conflict`, go to 4.
   On any other error, fail with it.
3. If the work failed, `Rollback`. If the server had answered `Conflict`
   to any request of the transaction, go to 4; otherwise fail with the
   work's error.
4. Do it once more from step 1. After two optimistic runs, begin an
   exclusive transaction instead and run the work in it, once: it cannot
   conflict.

The work may therefore run up to three times, and should do nothing but
talk to the database.

## Time limits

- **`timeout_ms`** on a request is the statement's deadline. A statement
  that runs past it is stopped and undone, and answers `Timeout`; the
  connection carries on. The Rust client sends 60,000 unless configured
  otherwise. 0 asks for no limit.
- A lone write, and a batch that writes, waits for the database's write
  lock for the server's own limit (30 seconds unless configured), then
  answers `LockTimeout`. A batch's `timeout_ms` is one deadline for all
  its statements together.
- **A client waits a little longer than it asked the server to:** the
  server enforces the deadline and answers; the client's own limit
  (statement timeout, plus lock wait, plus 10 seconds, in the Rust
  client) only catches a server that went silent. When it passes, the
  connection is broken (see "Broken connections").
- **Idle transactions.** A connection that holds an exclusive
  transaction open and sends nothing for 60 seconds is closed, and the
  transaction rolled back: it was holding every other writer up. One
  that holds a reading, an optimistic or a dead transaction (see
  "Beginning with a statement") is closed after ten minutes; an optimistic one that has become the database's writer (a
  large statement makes it so, see `CLIENT.md`) counts as exclusive. A
  connection outside any transaction may idle for ever.

## Named locks

`Lock` takes a lock by name, for work only one process should do at a
time. It waits up to `wait_ms` and answers `Flag(true)` if the lock was
taken (or was already held by this connection), `Flag(false)` if not.
The lock belongs to the connection, not to a transaction: it is held
until `Unlock`, or until the connection closes. Names are per database.

To wait indefinitely, the Rust client asks again and again with a
`wait_ms` of 5,000, so that no one request outlasts its own time limit.

## Administration

`Admin` is a `u8` tag and its fields. Unless said otherwise the
connection must have greeted with the administrator's password; a
database's own password is answered `AccessDenied`.

| Tag | Request | Fields | Answer |
|---:|---|---|---|
| 1 | CreateDatabase | `name str, password str, if_not_exists bool` | `Ok` |
| 2 | DropDatabase | `name str, if_exists bool` | `Ok` |
| 3 | SetPassword | `name str, password str` | `Ok` |
| 4 | ListDatabases | | `Names` |
| 5 | Checkpoint | | `Ok`. Any connection may ask |
| 6 | Check | | `Text`: a report. Any connection may ask |
| 7 | Stats | | `Text`: counters. Any connection may ask |
| 8 | Dump | `databases list(str)` | `Chunk` frames, then `Ok` or `Error` |
| 9 | RestoreBegin | `replace bool` | `Ok` |
| 10 | RestoreChunk | `bytes` | `Ok` |
| 11 | RestoreEnd | | `Ok` |
| 12 | CreateRole | `name str, password str, if_not_exists bool` | `Ok`. From version 6, as are the five below |
| 13 | DropRole | `name str, if_exists bool` | `Ok` |
| 14 | SetRolePassword | `name str, password str` | `Ok` |
| 15 | Grant | `role str, table opt(str), rights u8` | `Ok` |
| 16 | Revoke | `role str, table opt(str), rights u8` | `Ok` |
| 17 | ListRoles | | `Rows` |
| 18 | Base | `databases list(str)` | `Text`: a line for each base written. From version 8 |
| 19 | Archive | `history str, commits bool` | `Text`: a report. From version 8 |
| 20 | Recover | `from str, to Moment, target str, replace bool, password str` | `Text`: what was restored. From version 8 |
| 21 | Hold | `name str` | `Ok`. From version 9 (see "Holding a database") |
| 22 | Attach | `name str, force bool` | `Ok`. From version 9 (see "A cluster") |
| 23 | Detach | `name str` | `Ok`. From version 9 |
| 24 | CreateSharded | `name str, password str, shards varint, if_not_exists bool` | `Ok`. From version 11 (see "A cluster") |
| 25 | Shard | `name str, shards varint, tables list(Keys)`, where `Keys` is `table str, columns list(str)` | `Ok`, once the database has at least `shards` shards. From version 11 (see "Making a database sharded where it is") |

`Checkpoint`, `Check` and `Stats` are about the connection's own
database, or about every database on an administering connection.
"Any connection" is any that greeted with a database's own password or
the administrator's: a role is answered `AccessDenied` to every `Admin`
request. `CreateDatabase` and `SetPassword` refuse an empty `password`
with `InvalidRequest`.

### Holding a database

`Hold` is how a database is moved to another server with no commit
lost (`OPERATIONS.md`, "Moving a database to another server"). Once it
is answered `Ok`:

- **The database takes no write.** Every request that would write to
  it, on any connection, is answered `Unavailable`: a statement, a
  `Begin` that takes the write lock, the commit of a transaction that
  ran beside the writers, a schema change, a change of roles. Reads,
  `Checkpoint`, `Check`, `Stats` and `Dump` are answered as ever.
- **Every commit it ever acknowledged is on disk and visible**, those
  that were on their way to the disk when the request came included: a
  `Dump` sent after the answer holds them all, and there will be no
  more.

The hold belongs to the connection that asked. It ends when that
connection closes, for whatever reason, and the database then takes
writes again. There is no request that ends it: a client lets go by
closing the connection. A `DropDatabase` of the held database, sent on
the connection that holds it, is how a move ends: sent there, it cannot
drop a database that was let go of meanwhile, since the connection it
would have to arrive on is gone with the hold.

The request waits for the transaction that holds the write lock, as a
write would, and is answered `LockTimeout` if that does not end within
the server's `lock_wait`. A database that is already held is
`Unavailable`; one that does not exist, `NotFound`. A connection holds
one database at a time. A hold is kept in memory only: a server that
restarts holds nothing, and its connections are gone too.

### A cluster

`Attach` and `Detach` are for a server that is one of a cluster
(`OPERATIONS.md`, "A cluster"); any other answers `InvalidRequest`.

- `Attach` has the named database on the server asked, restored from
  the archive the cluster shares if it is not there. `Ok` once it is.
  If the cluster's record gives it to another server: `Unavailable`,
  naming that server, unless `force`, which takes it as the archive
  has it. `NotFound` if the cluster has no such database.
- `Detach` lets the named database go from the server asked: it takes
  no write from then, all of it is handed to the archive, and its
  files are removed. `Ok` once the cluster's record says no server
  has it. `NotFound` if the server does not have it. Connections to
  it are answered `Unavailable` from then on.

`CreateSharded` makes a sharded database (`SCALING.md`): `shards`
shards, a power of two from 1 to 1024, each a database of the cluster
named `<name>--<n>` for `n` from 0, and the order its transactions
across shards go through, `<name>--order`, each with the database's
password. Each is given to a server when it is first asked for, so the
shards are spread over the servers. Two dashes are no name a client can
give, so `CreateDatabase` refuses such a name with `InvalidRequest`, and
`ListDatabases` lists a sharded database once, by its own name. A
connection to a shard or to the order is one to a database as any
other. A greeting for the sharded database's own name is answered by
whichever server it reaches: see "A sharded database". `DropDatabase`
of it drops every shard and the order, and `SetPassword` gives each the
password, wherever they are. `AlreadyExists` if the name is taken and
not `if_not_exists`; `InvalidRequest` for a count of shards that is not
a power of two from 1 to 1024, and from a server that is not one of a
cluster.

A cluster needs nothing else of the protocol. A greeting for a
database that the server asked does not have, and that the cluster's
record gives to it or to nobody, is answered once the server has
restored it; one for a database that another server has is answered
`Unavailable`, and the client connects again through the router.
`ListDatabases`, `CreateDatabase`, `DropDatabase` and `SetPassword`
mean the cluster's databases, wherever they are.

The router (`database route`) is not a party to the protocol. It
reads one frame, the greeting, to learn the database, and sends it on
unchanged; or under TLS reads the `server_name` of the client's first
message, `db-<database>.<domain>`, and sends that on unchanged. If no
server can be reached for a connection that greeted in the clear, the
router itself answers the greeting with an `Unavailable` error; under
TLS it closes the connection.


### Roles

A role is a name within a database, with a password of its own and
rights on the database's tables. A connection that greeted as a role
(`database` of `shop/reader`) has that role's rights and nothing else;
one that greeted with the database's own password, or the
administrator's, may do anything in the database, as before there were
roles. A role's name is 1 to 64 of `a-z`, `0-9`, `_` and `-`.

`rights` is a byte of bits. A bit beyond these is refused:

| Bit | Right | What it allows on a table |
|---:|---|---|
| 1 | read | to be told what its rows hold, by any statement |
| 2 | insert | to add rows |
| 4 | update | to change rows |
| 8 | delete | to remove rows |
| 16 | schema | to add and drop its columns and indexes, and to drop it |

Requests 12 to 17 are about the roles of the connection's database.
They are answered to a connection that greeted with that database's own
password, or with the administrator's and that database; to a role
`AccessDenied`, and on a connection that named no database
`InvalidRequest`. Each is a transaction of its own (`InvalidRequest`
inside one) and is answered when it is durable.

- **CreateRole** makes a role with no rights. `AlreadyExists` if there
  is one, unless `if_not_exists`, which then changes nothing. An empty
  `password` is `InvalidRequest`.
- **DropRole** removes a role and its rights. `NotFound` unless
  `if_exists`.
- **SetRolePassword** changes a role's password. `NotFound` if there is
  no such role, and `InvalidRequest` when `password` is empty.
- **Grant** adds rights: on `table`, or without one on every table of
  the database, those made later included. `NotFound` for a role or a
  table that is not there.
- **Revoke** takes rights away: on `table`, or without one on every
  table, however they were granted. Rights the role holds on every table
  cannot be taken from one table alone: that is `InvalidRequest`, and
  nothing is changed.
- **ListRoles** answers `Rows` with the columns `role` (text), `table`
  (text, or NULL for the rights held on every table) and `rights` (a
  list of the names above, in the order of their bits). Each role has a
  row with a NULL table, whatever it holds there, and a row for each
  table it holds rights on.

**What a role's statement needs.** A statement is refused with
`AccessDenied` unless the role holds, on every table the statement comes
to, the right for what it does there. The message names the role, the
table and what was missing; it is the same whether or not the table
exists. Where the table is one that points at the statement's own and
the role holds no right on it, the message does not name it.

| What a statement does | Needs |
|---|---|
| Reads a table: a query's own, one it joins, one in a subquery anywhere in the statement | read |
| Inserts | insert; and read if it has `returning` |
| Inserts with `DoUpdate` | insert, update and read |
| Updates | update and read (its rows are found by a query, and their count is its answer) |
| Deletes | delete and read |
| Writes a row whose foreign key is not NULL | read on the table the key points at |
| Deletes from a table that others point at | for each such table: delete if its rows go too (`Cascade`), and so on through the tables that point at it; update if their pointers are cleared (`SetNull`); read if they forbid it (`Restrict`). Asked of the tables as defined, whether or not a row points |
| Changes a unique key that another table points at | read on that table |
| `CreateTable` | schema on every table; and read on each table a foreign key of it points at |
| Any other schema change | schema on the table |
| `Describe` | nothing: it lists the tables the role holds any right on, leaving out foreign keys to tables it holds none on |
| `Lock` | any right but read, on any table |

A table that points at itself needs nothing more for that than the
statement needs already.

**When rights change.** A grant or a revoke that has been answered
binds every statement that begins after it, on every connection:
prepared statements a connection keeps are held to the rights of the
moment they run. A reading or an optimistic transaction of a role that
was open when the role was changed or dropped is ended by the server:
its next statement is answered `AccessDenied`, and it can then only be
rolled back. An exclusive transaction holds up a change of rights as it
holds up any write. A role that has been dropped is refused everything.

**Dump.** The server answers with any number of `Chunk` frames and then
one `Ok`, or one `Error` if the dump failed part-way. The dump is the
chunks' bytes one after another. With no database named it is every
database, or, on a connection that named a database in its greeting,
that database; and that much a connection may dump with the database's
own password. The bytes are the server's dump format, which is not part
of this protocol: a client stores them and gives them back.

**Restore.** `RestoreBegin`, then the dump's bytes in any number of
`RestoreChunk` requests of any size (the Rust client sends a megabyte at
a time), then `RestoreEnd`, each answered `Ok`. Nothing is changed until
`RestoreEnd` has read and verified the whole dump: an error from any of
the three, or a connection that closes first, leaves the server as it
was. With `replace`, a database in the dump replaces one of the same
name; without it, such a database is `AlreadyExists`.

**The archive.** A server may keep its log beyond its checkpoints, in a
directory of its own (`OPERATIONS.md`, "Restoring to a moment"); these
three requests are about that archive, and a server without one answers
each with `InvalidRequest`. What the archive's files hold is not part
of this protocol.

`Base` writes a copy of each named database's data file to the archive,
or of every database's when none is named. `Archive` reads the archive
and reports what it holds of the histories `history` names: a
database's name, the name of one history as a report gives it, or the
empty string for all of them. It answers `Corrupt` if one of them is
not whole, and `NotFound` if a name that was given names none. With
`commits` the report has a line for each commit: its position as
`generation:offset`, its time, and its size.

`Recover` makes the database `target` what the history `from` held at a
moment. A `Moment` is a `u8` tag and its fields:

| Tag | Moment | Fields | The commits it holds |
|---:|---|---|---|
| 0 | End | | every one the archive has |
| 1 | Time | `micros zigzag` | those made at or before that many microseconds since 1970-01-01T00:00:00Z |
| 2 | Position | `generation varint, offset varint` | those up to the one `Archive` lists at that position |

`target` must not exist unless `replace` is set (`AlreadyExists`). A
database that is replaced keeps its password and `password` is not
read; one that is new takes `password`, and an empty one is
`InvalidRequest`. A moment the archive cannot give exactly is
`InvalidRequest`, and a base that is damaged is `Corrupt`; either
leaves the server as it was. Connections
to a database that was replaced are answered `Unavailable` from then
on, as after a restore of a dump.

## A sharded database

A sharded database (`SCALING.md`) is one database to whoever connects
to it by its name: every server of its cluster answers for it, the
router sends a connection for it to any of them, and the requests above
mean on it what they mean on any database, with the differences listed
here. All of it is from version 11 (`Shard::BeginWith` from 12), of servers built with their
`cluster` feature.

**What the connection is told.** The server's name in its answer to the
greeting ends in ` (sharded)`. Nothing else differs, and a client that
does nothing with it is answered through that server for everything.

**Tables say how they are split.** `Ddl::CreateTable` is refused
(`InvalidRequest`): a table is made with `Shard::CreateTable`, which
gives the number of leading columns of its primary key that are its
**shard key**, or 0 for a **reference table**, copied whole into every
shard. The other schema changes are the same requests. A table of a
sharded database is refused (`InvalidRequest`) if it is volatile, if a
column of its shard key is `auto_increment` or of another type than
bool, int, text, bytes, uuid, timestamp or date, if it is a reference
table with an `auto_increment` column, if one of its unique indexes
does not begin with its shard key, or if one of its foreign keys points
at a table that is neither a reference table nor split by a key of the
same types that the foreign key's columns begin with.

**Statements.** A statement that names the shard key of its rows runs
on their shard: a query, update or delete whose primary-key ranges (or
ranges of an index that begins with the shard key) each fix every column
of the shard key to one value, written out or given as a parameter; one
that names no way in (a single primary-key range unbounded at both
ends), with no join, whose filter is a comparison or an `and` of
comparisons and `is null`s, each of a column of its own table with a
value of the column's own type (or NULL), and among them `=` (or `is
not distinct from`) one value for each column of the shard key; and an
insert whose rows each give the shard key so. Such a filter fails on no
row, so the rows of the other shards, which it leaves out, are not
read. One whose ranges name keys of several shards is run on those
shards, each asked for its own keys alone. A query that names no
shard key is run on every shard and the rows are put together; its
`order_by`, `distinct`, `limit` and `offset` are then applied to all of
them. Each shard is read as of its newest commit, and those are not one
moment: a write across shards may be found on one shard and not yet on
another. Queries read at one moment are sent as a batch (below, "One
moment across shards"); a batch of one query is enough. One that is ordered, joins, and does not name the columns it
selects is refused (`InvalidRequest`). A query with aggregates or
`group_by` is asked of each shard for its groups and what each
aggregate came to there, an average as its sum and its count, and
answered from all of them: counts and sums added, the least and the
greatest taken, lists joined in the order of the shards, and `having`,
`order_by`, `offset`, `limit` and the total applied to the groups
together. An aggregate over `distinct` values is refused
(`InvalidRequest`) where the query reads several shards. An update or delete that names no shard
key, an insert whose rows fall in several shards, a batch whose
statements do, and every write to a reference table happen on all the
shards they touch or on none.

A query inside a statement (a join, or a query in an expression) reads
a reference table, or the shard the statement runs on. For a statement
that runs on several shards, that means a table split by a key of the
same types, read at the shard key of the statement's own row: a join on
the shard key. Anything else would read another shard's rows, and is
refused (`InvalidRequest`), but for these queries in an expression
(`Subquery`) of a query that is sent on its own or in a batch of queries
alone, and not in a transaction:

- one that names nothing of the query it is in. It is answered over
  every shard before that one, by these same rules;
- one of kind `Exists` that does not group, or of kind `Scalar` that
  aggregates without `group_by` or `having`, with no `offset`, that
  reads no summary index and names columns of the query it is in only in conditions of its
  filter's outermost `and`, each `=` between an expression of its own
  rows and one of those columns, or in the leading values, the same in
  both bounds, of the one range of its primary key or index. The
  other side of each must name columns that one table of the outer
  query has. It is refused in a condition of a left join or of a join
  with a `limit`, in a bound and in `unnest`. An aggregate over
  `distinct` values is refused in it as in any query over several
  shards.

Queries that need this may be inside one another, eight deep. Such a
statement reads each shard at one commit, its newest when the statement
first came to it; in a batch, every shard at the batch's one moment. One
whose inner queries come to more than the server holds for one query
(`DATABASE_STEPS_MB`) is refused (`InvalidRequest`).

**Transactions.** `Begin`, `BeginWith`, `Commit`, `Rollback` and the
three requests about savepoints are answered as on any database. An
optimistic or reading transaction may come to several shards, and an
optimistic one commits on all of them or on none; an exclusive one
(kind 1) is on one shard, and a statement of it for a second is refused
(`SeveralShards`): a client that fell back to an exclusive transaction
after conflicts then runs the transaction again as an optimistic one. Inside a transaction each statement names its shard
key or reads only reference tables: any other is `InvalidRequest`. A
reading transaction reads each shard as it was when the transaction
first came to it. `Lock` and `Unlock` are refused (`InvalidRequest`).

**Administration.** `Checkpoint`, `Check` and `Stats` are asked of
every shard and of the order, and the reports follow one another. The
requests about roles change the roles on every shard or on none. Every
other admin request is `InvalidRequest` on such a connection.

### The request `Shard`

Tag 23, then a `u8` that says what is asked:

| Tag | Asked | Fields | Of | Answer |
|---:|---|---|---|---|
| 1 | Map | | the database, or a shard | `Text`: the shard map, below. A shard answers with its own line of it |
| 2 | CreateTable | `def TableDef, key varint, if_not_exists bool` | the database | `Ok`. `key` is the number of leading primary-key columns that are the shard key, 0 for a reference table |
| 3 | Run | `position varint, prev varint, settled varint, time zigzag, role str, part bytes` | a shard, by a server | `Chunk`: the shard's word, below |
| 4 | Decide | `position varint, commit bool` | a shard, by a server | `Ok` |
| 5 | As | `role str, request Request` | a shard, by a server | What `request` answers |
| 6 | Begin | `at opt(zigzag)` | a shard | `Time`: what `now()` reads in the transaction |
| 7 | Seal | | a shard, in a transaction begun by 6 or 13 | `Chunk`: a ticket of 16 bytes |
| 8 | Commit | `parts list(shard varint, ticket bytes)` | the database | `Ok`, or the error that kept it from committing; either way the transaction has ended |
| 9 | Follow | `name str, term varint, history str, ask` | a server, by a server, on a connection to no database | `Chunk`: see "Copies of a log" |
| 10 | Make | `tables list(Keys)`, as `Admin` 25 has them | a database that is not sharded, by a server | `Ok`, once it is a sharded database of one shard: see "Making a database sharded where it is" |
| 11 | Split | `number varint, bits u8` | a shard, by a server | `Ok`, once shard `number`, of `bits` bits, is split in two, or is split already |
| 12 | Read | `position varint, prev varint, time zigzag, role str, part bytes` | a shard, by a server | `Chunk`: the shard's word, below |
| 13 | BeginWith | `at opt(zigzag), statement opt(Request)` | a shard | `Time`, as 6 answers, then `Chunk`, the ticket of 16 bytes its part will be sealed under, then what `statement` answers if there is one; or one error. From version 12 |
| 14 | With | `role str, most varint, given list(Given), request Request`, where `Given` is `name str, keys varint, columns varint, rows varint`, then each row's `columns` values | a shard, by a server, in a reading transaction | What `request`, a query, answers: see "Queries in steps" |

`opt(zigzag)` is a `bool` and, when it is true, a `zigzag`. Tags 3, 4,
5, 9, 10, 11, 12 and 14 are answered only on a connection that greeted with the
administrator's password: they are what the servers of a cluster ask one
another (see "Between the servers of a cluster"). A request asked of
the wrong one of a database and a shard is `InvalidRequest`.

`BeginWith` (13) is `Begin` and the transaction's first statement on the
shard in one round trip, as the request `BeginWith` (20) is `Begin` and
a first statement; `opt(Request)` is a `bool` and, when it is true, a
request. `statement` is a query, an insert, an update, a delete or a
prepared statement, written as a request without `timeout_ms`. Whatever
the answer, the connection holds a transaction from then on: after an
error, whether the begin, the statement or what it is was refused, one
that can only be ended. The one exception is `NotPrepared`, for a
prepared statement sent by its number alone that the connection does
not keep, which is said before anything begins.

The transaction is given its ticket when it begins, and `Seal` keeps its
part under that ticket. So the seals and the `Shard::Commit` that names
the tickets can be sent at once: a shard that is brought the commit's
entry before the seal of a ticket it gave waits for the seal while the
transaction that holds the ticket is open, up to the server's lock wait
(30 seconds). Once that transaction has ended unsealed, by a
rollback, a seal that failed or its connection closing, the ticket names
nothing, and the shard votes no at once: the commit is answered
`Conflict`, and nothing of the transaction takes effect.

### One moment across shards

A `Batch` whose statements are all queries reads every shard it reads
at one moment, the same for all of them: of each write across shards,
all of it or none. Its answers are those of any batch: one for each
statement, or the batch's error alone, and an `expect` holds over the
rows of all the shards together.

The database gives such a batch a place in its order: an entry that
touches the shards it reads and that no later entry waits for, since it
writes nothing. Each shard answers its part from a version of its own
at that place, with every entry before it and none after it, with no
turn taken and no vote (`SCALING.md`, section 5, "What goes through the
order"). A shard that has gone past the place, an entry after it having
committed there, has the batch given another place, eight times at the
most; after that it is run as a batch that writes is, with a vote on
what each shard read, which always finds its place. A batch whose rows
are all on one shard is that shard's, whose newest commit is one moment
of it.

A query on its own that reads several shards reads each at its newest
commit. That is the default, for what it costs: a batch read at one
moment is a commit of the order, which such a query is not
(`PERFORMANCE.md`, "Queries at one moment").

### Queries in steps

`With` (14) is `As` for a query that reads, beside the shard's tables,
tables given with it: what the server that answers for the database
has put together from every shard in earlier steps of the same query.
A given table's name begins with a zero byte, as no table's does. Its
first `keys` columns are its key, named `<0>key 0`, `<0>key 1` and so on,
where `<0>` is a zero byte; a further one, if there is one, is
`<0>value`. No two rows have the same key. The query reads it by its
whole key, one range whose bounds are the same (`KeyRange::eq`), and in
no other way. No right is needed to read it; the shard's own tables are
read as `role`. An answer whose rows would take more than `most` bytes
of memory, by the shard's own count, is refused (`InvalidRequest`)
instead of being sent. The server holds a reading transaction (`Begin`, kind 0) on
each shard from its first step there to its last, begun through `As`.
For a batch, that transaction is begun by `Read` (12) with a part of
tag 1 that holds no statements: once the shard is at the place, it
answers `Yes` with no answers, and the connection holds a reading
transaction at that version, at the entry's time. A batch that is
passed at eight places is refused (`Conflict`), and can be sent again.
No client sends any of these.

### The shard map

The answer to `Map` is lines of text, each ended by a line feed:

```text
map <version>                       one more with each change of the tables' keys or of the shards
shards <bits>,<bits>,...            one number for each shard, in the order of the shards' numbers
table <key> <name>                  one line for each table: the number of columns of its shard key
                                    (0: a reference table), and its name's bytes in hexadecimal
```

`shop` of four shards with `orders` split by one column and the
reference table `items`:

```text
map 3
shards 2,2,2,2
table 1 6f7264657273
table 0 6974656d73
```

A reader ignores a line whose first word it does not know. Shard `n`
holds the shard keys whose hash agrees with `n` in its low `bits` bits;
the shards together hold every hash once.

A connection of a role is given a `table` line for each table the
role holds a right on, which are the tables `Describe` gives it, and
for no other: the map does not tell a role the name of a table it may
do nothing with.

**The hash of a shard key** is worked out alike by the servers and by
every client that sends statements to shards. The key's values, in the
order of the key's columns, are written one after another as values are
written on the wire (see "Values"), each in the type of its column.
Over those bytes:

```text
h = 0x811c9dc5
for each byte b:   h = (h xor b) * 0x01000193          FNV-1a, 32 bits
h = h xor (h >> 16);  h = h * 0x85ebca6b
h = h xor (h >> 13);  h = h * 0xc2b2ae35
h = h xor (h >> 16)                                    all arithmetic modulo 2^32
```

| Key | Hash |
|---|---|
| `Int(1)` | `0xff5386ce` |
| `Int(2)` | `0x6258b25d` |
| `Text("ann")` | `0xa23f0cc3` |
| `Int(1), Text("ann")` | `0x1bbe63a2` |
| no values | `0xab3e7c0b` |

So of four shards with 2 bits each, the key `Int(1)` is in shard 2
(`0xce` ends in `10`) and `Int(2)` in shard 1.

### A client that sends statements to the shards

A client may do nothing with any of this. One that wants a statement on
one shard to cost what it costs on any database reads the map once
(`Map`, and `Describe` for the tables' columns and indexes) and then:

- connects to shard `n` of `shop` as to the database `shop--<n>`, with
  the same password, or as the same role;
- sends a statement that is for one shard by the rule under
  "Statements" to that shard, a statement that reads only reference
  tables to any shard, and everything else to the database itself;
- sends a batch whose statements are all for one shard to that shard;
- on `WrongShard`, reads the map again and sends the statement to the
  database itself, which runs it by the map as it is now.

The map changes as the cluster splits shards and merges them by
itself. A merge removes the last shard: a connection to its name is
still answered, by any server, with the same password, and refuses each
statement with `WrongShard`, so a client that keeps the rule above
goes on with no rule of its own for it. Begin, commit, rollback and
savepoints are answered there, so that a transaction is refused at its
first statement.

A value given for a column of the shard key counts only if it is of the
column's own type: `Int(1)` for an int column, never `Float(1.0)` or
`Text("1")`, which the server may store as the same value and which
hash otherwise. A statement that gives another is sent to the database
itself.

**A transaction** is begun on each shard a statement of it comes to:

1. On the first shard: `Shard::Begin` with no `at` for an optimistic
   transaction, and its answer is the time `now()` reads in it; `Begin`
   for a reading or an exclusive one.
2. On each further shard: `Shard::Begin` with `at` set to that time, so
   that the clock reads the same on every shard; or `Begin`, for a
   reading one. An exclusive transaction has one shard.

   An optimistic transaction's begin may go with its first statement on
   the shard, as `Shard::BeginWith`, and an exclusive one's as
   `BeginWith`, which saves a round trip on each shard. Where savepoints
   stand, the shard is given them before the statement, so it is begun
   with none. `Shard::BeginWith` also answers the shard's ticket.
3. To commit a transaction that came to one shard: `Commit` there.
4. To commit an optimistic one that came to several: `Shard::Seal` on
   each, which ends the transaction there without committing it and
   answers a ticket; then `Shard::Commit` with every shard's number and
   ticket, to the database itself. Where each shard was begun with
   `Shard::BeginWith`, the tickets are known already, and the seals and
   the commit go at once. Its answer is the transaction's:
   `Ok`, committed on every shard, or an error (`Conflict` when what it
   was told has changed since), committed on none.
5. To roll back: `Rollback` on each shard.

A ticket is kept for 60 seconds. `Shard::Commit` with one that is gone
is answered `Conflict`.

### Between the servers of a cluster

A write that touches several shards is an **entry** of the database's
order (`SCALING.md`, section 5): a row of the table `entries` of the
database `<name>--order`, whose `body` is a `varint` count of parts and
for each a `u32` shard number and the part as `bytes`. `Run` carries
one part to its shard with the entry's `position` (its row's number),
the position `prev` of the entry before it that touched this shard (0:
none), a position `settled` up to which every entry has its outcome on
every shard, the entry's `time` in microseconds, and the `role` it runs
as (empty: the database's owner). A part is a `u8` tag and:

| Tag | Part | Fields |
|---:|---|---|
| 1 | Statements | `list(n varint, statement bytes, expect opt(varint), flags u8)`: the statement's place in the client's batch, the statement as a request with `timeout_ms` 0, the rows it must affect, and flags (bit 0: `expect` is met by the rows of all shards together; bit 1: what it makes at random is made from the entry's position, the same on every shard) |
| 2 | Tables | `ddl bytes, key opt(varint), map varint`: a `Ddl` request, the shard key of a table it makes, and the map's version from then on |
| 3 | Roles | a `u8` and: 1 `name str, secret bytes, if_not_exists bool`; 2 `name str, if_exists bool`; 3 `name str, secret bytes`; 4 grant and 5 revoke `role str, table opt(str), rights u8` |
| 4 | Sealed | `ticket bytes`: the requests a transaction left on this shard by `Seal` |
| 5 | Reads | nothing: the entry is a place a batch of queries reads the shards at, and its part of each shard is sent with `Read` alone |
| 6 | Of | `bits u8, part bytes`: the part (any of the others), for a shard that holds the keys of `bits` low bits of its number by the sender's map. A shard that holds another number of bits answers `No` with `WrongShard` at step 0: it was split, or merged, since the map was read |

`Read` carries a shard its part of such a batch: a part of tag 1, of
queries, alone or in a part of tag 6 (a shard that holds another number
of bits answers `No` with `WrongShard`, as to `Run`), which the shard
answers from a version at the place of the
entry at `position`. A version is at that place when the shard has run
`prev`, the last entry before it that touched the shard, every entry
before `position` has its outcome there, and no entry after it has
committed there. The shard waits for the first two, as long as a writer
waits for its turn, and answers `Passed` past the third. It takes no
turn, writes nothing and gives no vote.

The shard's **word**, the answer to `Run`, is a `u8` tag and:

| Tag | Word | Fields | Meaning |
|---:|---|---|---|
| 0 | No | `step varint, error bytes` | The part cannot commit here: the statement at `step` was refused with this `Error` response |
| 1 | Yes | `list(list(bytes))` | It can, and the shard has set aside what it touched: for each statement, its answers as responses |
| 2 | Committed | | The entry has committed here already, and the shard keeps nothing of what its part answered: one that keeps it answers `Yes` with it instead, kept with the outcome |
| 3 | Aborted | | It was undone here already |
| 4 | Behind | `ran varint` | The shard has not run the entry at `prev`: it has run up to `ran` |
| 5 | Settled | | The entry is at or before a position the shard was told is settled, and it keeps no record of it |
| 6 | Passed | | To `Read`: an entry after the one at `position` has committed here, and no version of the shard is at its place any more |

To `Read` the word is `Yes` with the queries' answers, `No` with the
query that was refused, `Behind`, or `Passed`.

`Decide` gives a shard the outcome of an entry it answered `Yes` to. A
secret is what a server keeps of a role's password, never the password.
These bytes are read only by servers, which are all of one release
while a cluster has sharded databases (`OPERATIONS.md`, "A cluster").

### Copies of a log

A database whose record names followers has its log kept on those
servers too (`SCALING.md`, section 4; `OPERATIONS.md`, "When a server
dies"). `Follow` is what the servers ask one another about such a copy:
of the copy of the log of the database `name`, as it is stored, in the
history `history`, by a server that is the database's primary in `term`
or would be. `ask` is a `u8` tag and:

| Tag | Ask | Fields | Asked by | What the server asked does |
|---:|---|---|---|---|
| 1 | Lead | | the primary | Notes that the primary is there |
| 2 | Append | `generation varint, offset varint, bytes bytes` | the primary | Writes `bytes` at `offset` of its copy of log file `generation`, and syncs it, if `offset` is where its copy of that file ends, or is 0: a file sent from its beginning replaces the copy's file of that number and every later one |
| 3 | Promise | | a server that would be the primary in `term` | Promises to take nothing more from a primary of an earlier term, and keeps the promise on its disk; only if `term` is higher than any it has promised, the log it holds is of `history`, and it has not heard from the primary for half of the time after which a follower asks |
| 4 | Fetch | `generation varint, offset varint, most varint` | the same | Nothing; it answers with bytes |
| 5 | Forget | `generation varint` | the primary | Removes its copies of the log files before `generation` |

To 1, 2, 3 and 5 the answer is a `Chunk` that holds where the copy
stands after the request:

```text
promised varint       the highest term it has promised, or taken a request of
history str           the history whose log it holds; empty: none
generation varint     the newest log file it holds of it, 0: none
offset varint         how many bytes of that file
```

A primary reads from it whether its bytes were taken (the copy ends
where they end) and, from `promised`, whether another server has been
promised a later term. A copy that has promised a term later than
`term` does nothing for `Lead`, `Append` or `Forget` but answer. A
request of `Lead`, `Append` or `Forget` in a history other than the one
the copy holds removes what the copy holds first: it is from then on a
copy of that history's log. To `Fetch` the answer is a `Chunk` of up to
`most` bytes of the copy's file `generation` from `offset` on, none if
the file ends there, and an `Io` error if it holds no such file; it
changes nothing and is answered in any term.

A server that is taking the database up answers `Promise` with an
`Unavailable` error and promises nothing: the database's record gives
it the database, or is about to, and it is at work on it
(`SCALING.md`, section 4, "Between step 3 and step 4"). A server that
would take the database over and is told so asks no further. It
answers the other four as any copy.

A server that is the database's primary answers `Promise` and `Fetch`
about its own log, in the history it writes. It promises only a term
later than its own, and only if no follower has answered it for half
of the time after which a follower asks: while one does, the database
is served, and whoever asks has only lost its own way to the primary.
Having promised, it commits nothing more until the database's record
gives it a term after the promise. `Fetch` reads its log as far as it
is synced. Asked in another history, it promises nothing and says
which history it writes.

```text
e8 07 17 09                                        Follow
   07 73 68 6f 70 2d 2d 30                           name: "shop--0"
   03                                                term 3
   01 68                                             history: "h"
   02 07 80 20 03 01 02 03                           Append: file 7, at 4096, three bytes
e8 07 17 09 07 73 68 6f 70 2d 2d 30 03 01 68 01    Lead
e8 07 17 09 07 73 68 6f 70 2d 2d 30 04 01 68 03    Promise, of term 4
e8 07 17 09 07 73 68 6f 70 2d 2d 30 04 01 68 04 07 00 80 80 40
                                                   Fetch: file 7 from its start, 1,048,576 bytes at most
e8 07 17 09 07 73 68 6f 70 2d 2d 30 03 01 68 05 09 Forget: the files before 9

03 01 68 07 83 20                                  the answer's bytes: promised 3, "h", file 7, 4099 bytes
```

### Making a database sharded where it is

`Admin` 25 asks a server of a cluster to make a database sharded where
it is, with nothing copied and writes refused only for moments
(`SCALING.md`, section 7). Of a database that is not sharded, `tables`
names each of its tables with the columns it is to be split by, the
first columns of its primary key in their order, or none for a
reference table. The server asks the server that has the database
`Shard::Make`, which makes it a sharded database of one shard, shard 0,
under the same name. Then it asks the server that has the shard of the
fewest bits, the lowest-numbered of them, `Shard::Split` with its number
and its bits, one shard at a time, until the database has at least
`shards`. Of a sharded database `tables` is empty, and only the splits
are asked.

It is answered `Ok` once the database has at least `shards` shards; one
that has that many already is answered `Ok` with nothing changed, as is
a `Split` of a shard that has more bits than it says. A request asked
again after its connection broke carries on from where the database is.
It is refused, with nothing changed:

- `NotFound`: there is no such database.
- `InvalidRequest`: `shards` is not from 1 to 1024; or a table of the
  database is not named, a table named is not one of the database's, a
  table is split by columns that are not the first of its primary key,
  or a table is not what a table of a sharded database may be ("A
  sharded database"), the message naming the table; or `tables` names
  tables of a database that is sharded already.
- `Unavailable`: the database changed while it was being made sharded or
  split, or the archive does not yet hold the pages of its last
  checkpoint. Asked again, it carries on.

## Broken connections

A connection is **broken** from the moment a request is sent until the
last frame of its answer has been read. If anything goes wrong in
between (an I/O error, the client's own time limit, a caller that gave
up waiting), it stays broken: an answer may still be on its way, and
the next frame read would be taken for the answer to the next request.
A broken connection is closed, never used again. Whatever transaction
or lock it held, the server ends when it sees the connection close.
Whether the request took effect is not known.

A pool that keeps connections for reuse should also:

- keep a connection out of the pool, and close it, while it holds a
  transaction or a named lock that was not ended in the ordinary way;
- before trusting a connection that has sat idle (the Rust client: 20
  seconds) with a real request, send a `Ping`, and open a new one if it
  fails: a server restart closes idle connections;
- close a connection that was answered `Unavailable`, once its
  transaction, if it has one, is ended, and open a new one for the
  next request. The connection itself is in order, but the database it
  was opened on is no longer there to be used through it: dropped,
  replaced, or moved to another server, where a new connection to the
  same name finds it (`OPERATIONS.md`, "On Kubernetes"). The three
  clients here do.

## Limits

| What | Limit |
|---|---|
| A frame's payload | 268,435,456 bytes; 16,384 before the greeting has succeeded |
| The greeting | within 10 seconds of connecting |
| Nesting of expressions, queries, list values and list types | 100 levels |
| Nesting of JSON | 100 levels |
| Nesting of requests (tags 19 to 22) | 3 levels inside the frame's own |
| Prepared statements a connection keeps | 256, of at most 65,536 bytes each and 1,048,576 bytes together |
| `keep_start` | 1 to 1,024 bytes, on a text or bytes column |
| A decimal | a 127-bit mantissa and its sign; at most 30 digits after the point |
| A `varint` | 64 bits, in at most 10 bytes |
| A key (primary or index, all parts together) | 1,900 bytes, else `KeyTooLong` |
| A result frame | cut at about 4 MiB of rows; one row is never split |

## Versions

The greeting carries a protocol version, and the answer to it is where
a client and a server that cannot talk find out.

**What each version added.** Each version adds to the one before and
takes nothing away:

| Version | Added |
|---:|---|
| 2 | Everything not marked otherwise |
| 3 | Requests `Prepared` (19), `BeginWith` (20) and `Batch` (21); the expression `Param` (22); the error codes `NotPrepared` (23) and `Unmet` (24) |
| 4 | The request `Explain` (22) |
| 5 | A column's last byte is `flags`, which may be followed by `keep_start` (see "Definitions") |
| 6 | The admin requests about roles, 12 to 17 (see "Roles") |
| 7 | The access `Whole` (5); the fifth column of an `Explain`'s answer, `way` |
| 8 | The admin requests `Base` (18), `Archive` (19) and `Recover` (20) |
| 9 | The admin requests `Hold` (21), `Attach` (22) and `Detach` (23) |
| 10 | The index kind `Summary` (2) (see "Definitions") |
| 11 | The admin requests `CreateSharded` (24) and `Shard` (25), and the request `Shard` (23), with what it carries (see "A sharded database") |
| 12 | `Shard::BeginWith` (13) (see "The request `Shard`") |

`UPGRADING.md` says which release's server was the first to speak each.

**What the server does today.** It speaks versions 2 to 12. It answers a
`Hello` that names a version in that range with its own, 12, and refuses
any other with `ProtocolMismatch`, then closes the connection. It
answers every request it can decode in the same way whatever version
the client greeted with, with three differences: to a client that greeted
with less than 5, it describes its tables without `keep_start`; to one
that greeted with less than 7, it answers an `Explain` with four
columns, without `way`; and to one that greeted with less than 10, it
describes its tables without their summary indexes.

**The rule a client is written to.** It holds for this server and for
those after it:

- A client sends the newest version whose messages it implements, both
  those it sends and those it reads. One that implements only version 2
  sends 2, whatever versions exist by then; one that sends `Prepared`
  sends at least 3, one that sends `Explain` at least 4, one that
  reads `keep_start` at least 5, one that sends the requests about
  roles 6, one that sends `Whole` or reads `way` 7, one that sends `Base`,
  `Archive` or `Recover` 8, one that sends `Hold`, `Attach` or
  `Detach` 9, one that reads a summary index's definition 10, and one
  that sends `CreateSharded` or `Shard` 11, and one that sends
  `Shard::BeginWith` 12.
- A server answers `ProtocolMismatch` to a version it does not speak,
  in its answer to `Hello`, and to nothing later. A server may speak
  several versions; a client must not assume which, and must be ready
  for `ProtocolMismatch` there: it is an error to report, not to retry.
- The version in the server's `Hello` response is the server's own. A
  client does not need it to equal the one it sent.
- Within a version, the meaning of a frame does not change.

**Versions 3 and 4** add requests, an expression and error codes and
change nothing a version 2 client sends or reads. The two error codes
come only in answer to the requests of version 3, so a client that does
not send those never meets them.

**Version 5** changes one thing a client reads: the last byte of a
`ColumnDef` is a byte of flags, bit 0 `auto_increment` and bit 1 a
`keep_start` varint after it (see "Definitions"). A column without
`keep_start` is the same bytes in every version. A server describes its
tables to a client that said less than 5 with `keep_start` left out, so
such a client never meets the bit; the setting changes where a server
stores values, not what any request answers. The server takes a column
with `keep_start` in `CreateTable` or `AddColumn` from a client of any
version.

**Version 6** adds six admin requests and changes nothing a client of
an earlier version sends or reads. Naming a role in the greeting is not
of this version or of any: it is the `database` field, which a server
from before roles answers with `AccessDenied`, as it does any database
it does not have. A client that does not send the six requests need not
say 6 to connect as a role.

**Version 7** adds one thing a client sends, the access `Whole`, and
one thing a client reads, the column `way` of an `Explain`'s answer,
which the server leaves out for a client that said less than 7. It
changes the meaning of no frame: a query answers what it answered. What
changed with the server that first spoke it is what such a server
*reads* for a query that names no way in (see "Queries"), which no
version of the protocol ever fixed, and it reads so for a client of any
version. A client that must have every row read sends `Whole`, which
takes version 7, or is served by a server set to choose for no query.

**Version 8** adds three admin requests, about the archive of the log,
and changes nothing a client of an earlier version sends or reads.

**Version 9** adds three admin requests, `Hold`, `Attach` and
`Detach`, and changes nothing a client of an earlier version sends or
reads. A server built without its `cluster` feature reads all three
and answers each `InvalidRequest`, saying so. What such a client may now
be told is not new to it: `Unavailable`, which every version has, for a
write to a database that is being moved.

**Version 10** changes one thing a client reads: an `IndexDef` may be of
kind 2, `Summary`. A server describes its tables to a client that said
less than 10 without their summary indexes, so such a client never
meets the tag; it can still read a summary index by naming it in a
query, which is a query of version 2. The server takes a summary index
in `CreateTable` or `CreateIndex` from a client of any version.

**Version 11** adds two admin requests, `CreateSharded` (24) and
`Shard` (25), one request, `Shard` (23), and two error codes,
`WrongShard` and `SeveralShards`, and changes nothing a client of an
earlier version sends or reads. Such a client reads either code as
`Internal`. A server built without its `cluster` feature answers all
three requests `InvalidRequest`. A client of
any version may connect to a sharded database by its name and has it
as one database, through whichever server answers; and to a shard or
to an order by its name, which is a database's like any other. Only a
client that sends statements to the shards itself is ever told
`WrongShard`.

**Version 12** adds one request a client sends to a shard,
`Shard::BeginWith` (13), and changes nothing a client of an earlier
version sends or reads. A server built without its `cluster` feature
answers it `InvalidRequest`, as it does all of `Shard`.

**What a client does with what it does not know:**

- an error code: `Internal`, as above;
- a response tag, or anything else it cannot decode: the connection is
  broken (see "Broken connections"). A server sends a client nothing
  that the client's version does not have, so this is damage, not
  novelty.

## The golden vectors

`protocol/fixtures/vectors.json` is this document in a form a program
can check:

```text
protocol_version                                the version the vectors are of: 12
max_frame, max_nesting, ...                     the limits above
tables                                          names and numbers: functions, error_codes,
                                                comparisons, arithmetic, aggregates, subqueries
vectors                                         one per line:
  name        "request.query.sample", "response.rows.every_value", ...
  kind        "request" or "response"
  timeout_ms  for a request, as a string
  canonical   false for bytes the Rust crate reads but never writes
  message     the message, described in JSON
  hex         the frame's payload
```

In a description every choice between kinds is an object with a `kind`;
64-bit integers are strings; bytes are hex; a float is the 16 hex digits
of its bits, most significant first, so that NaN and the infinities can
be written. The vectors cover every request and response of version 2, every kind
of value at the edges of its range, every expression, operator, function
and aggregate, every way into a table, every error code, a column's
`keep_start` (version 5) and summary indexes (version 10), all at
version 12, the version the clients in `clients/` speak. One greeting,
`request.hello.version_2`, is of version 2: every other message of the
file is the same bytes in that version, but for `keep_start` and summary
indexes, which a server never describes to such a client. The requests
versions 3 to 9 added, and `Whole`, have no vectors. "Requests of
versions 3 and 4, byte by byte" below gives an example of each request
of those versions and of what version 7 added, and "A request of version
6, byte by byte" one of version 6's. Version 8's three admin requests
have no example. Version 11's requests have theirs under "Requests of
version 11, byte by byte" and "Copies of a log", and version 12's under
"Requests of version 12, byte by byte".

A client's tests should at least:

1. build every request from its description, encode it, and compare the
   bytes with `hex`;
2. decode every response from `hex` and compare it with its description;
3. compare the client's own tables of names and numbers with `tables`.

The vectors are of one version, and stay so when the crate moves to a
later one, until the clients in `clients/` move with it: a later server
must still read and write every message of this version as the file has
it. To change what a version's messages
are (which a released version never should): change `protocol/`, run
`PROTOCOL_VECTORS=write cargo test -p hoie-database-protocol --test vectors`,
and update this document and the clients until every test passes again.

## Two messages, byte by byte

`Query::table("mails").key([7])`, with a statement timeout of 60
seconds, is the vector `request.query.key`:

```text
e0 d4 03              timeout_ms: 60000
09                    Query
05 6d 61 69 6c 73     table: "mails"
00                    alias: none
01                    access: Primary
00                      reverse: false
01                      one range
01 01                     lower: Included, one value
01 03 0e                    Expr Value, Value int, zigzag 14 = 7
01 01                     upper: Included, one value
01 03 0e                    the same
00                        nulls: false
00                    joins: none
00                    unnest: none
00                    filter: none
00                    group_by: none
00                    having: none
00                    order_by: none
00                    offset: 0
00                    limit: none
00                    select: every column
00                    distinct: false
00                    with_total: false
```

An answer of one row, `id` 1 and `name` "ann", is `response.rows.one`:

```text
03                    Rows
00                    more: false
02                    two columns
02 69 64                "id"
04 6e 61 6d 65          "name"
01                    affected: 1
00                    total: none
01                    one row
03 02                   int, zigzag 2 = 1
06 03 61 6e 6e          text, "ann"
```

## Requests of versions 3 and 4, byte by byte

Each of these has a `timeout_ms` of 1,000 (`e8 07`). The statement they
share is `Query::table("t").key([param(0)])`, the row of `t` whose key
is the first value given:

```text
09                    Query
01 74                 table: "t"
00                    alias: none
01                    access: Primary
00                      reverse: false
01                      one range
01 01                     lower: Included, one value
16 00                       Expr Param, n 0
01 01                     upper: Included, one value
16 00                       the same
00                        nulls: false
00 00 00 00 00 00     joins, unnest, filter, group_by, having, order_by: none
00 00 00 00 00        offset 0, limit none, select every column, distinct false, with_total false
```

Run as statement 7 with the value 5, sent with the statement the first
time:

```text
e8 07                 timeout_ms: 1000
13                    Prepared
07                    id: 7
01                    statement: present
09 01 74 00 01 ...      the query above, 27 bytes, with no timeout_ms of its own
01                    params: one value
03 0a                   int, zigzag 10 = 5
```

and by its number alone after that:

```text
e8 07                 timeout_ms: 1000
13                    Prepared
07                    id: 7
00                    statement: none
01                    params: one value
03 0a                   int 5
```

An optimistic transaction that begins with it, waiting up to 5 seconds
for its turn to commit:

```text
e8 07                 timeout_ms: 1000
14                    BeginWith
02                    kind: optimistic
88 27                 lock_wait_ms: 5000
13 07 00 01 03 0a     statement: Prepared 7, no statement, params [5]
```

A batch that takes 1 from column `a` of the row with key 1, which must
change exactly one row, then runs statement 7:

```text
e8 07                 timeout_ms: 1000
15                    Batch
02                    two statements
0b                      Update
01 74 00 01 00 01         rows: table "t", no alias, Primary, not reversed, one range
01 01 01 03 02              lower: Included, Value int 1
01 01 01 03 02              upper: the same
00                          nulls: false
00 00 00 00 00 00 00 00 00 00 00   the rest of the query, as above
01                        set: one assignment
01 61                       column "a"
0e 01                       Arith subtract
02 00 01 61                   Column, no table, "a"
01 03 02                      Value int 1
00                        returning: none
01 01                   expect: present, 1
13 07 00 01 03 0a       Prepared 7, no statement, params [5]
00                      expect: none
```

Statement 7 explained, then its answer. The statement reads one row by
its key: no index entry and one row read, one row returned, in 240
microseconds:

```text
e8 07                 timeout_ms: 1000
16                    Explain
13 07 00 01 03 0a     statement: Prepared 7, no statement, params [5]
```

```text
03                    Rows
00                    more: false
04                    four columns
0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73     "index_entries"
09 72 6f 77 73 5f 72 65 61 64                 "rows_read"
0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64     "rows_returned"
06 6d 69 63 72 6f 73                          "micros"
01                    affected: 1
00                    total: none
01                    one row
03 00 03 02 03 02       int 0, int 1, int 1
03 e0 03                int, zigzag 480 = 240
```

That answer is what a client of versions 4 to 6 reads. From version 7
there is a fifth column. A query of every row of `t`, asked for as the
whole table (the access `Whole`), explained, and its answer to a client
of version 7: no index entries, 50 rows read and returned, in 240
microseconds, by the way the query named:

```text
e8 07                 timeout_ms: 1000
16                    Explain
09                    statement: Query
01 74                   table: "t"
00                      alias: none
05                      access: Whole
00 00 00 00 00 00       no joins, no unnest, no filter, no group_by, no having, no order_by
00 00                   offset 0, no limit
00 00 00                select: every column; distinct: false; with_total: false
```

```text
03                    Rows
00                    more: false
05                    five columns
0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73     "index_entries"
09 72 6f 77 73 5f 72 65 61 64                 "rows_read"
0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64     "rows_returned"
06 6d 69 63 72 6f 73                          "micros"
03 77 61 79                                   "way"
01                    affected: 1
00                    total: none
01                    one row
03 00 03 64 03 64       int 0, int 50, int 50
03 e0 03                int, zigzag 480 = 240
06 16 22 74 22 20 62 79 20 74 68 65 20 77 68 6f 6c 65 20 74 61 62 6c 65
                        text, 22 bytes: "t" by the whole table
```

## A request of version 6, byte by byte

The right to read and to insert into `orders`, given to the role
`reader`:

```text
e8 07                 timeout_ms: 1000
12                    Admin
0f                    Grant
06 72 65 61 64 65 72  role: "reader"
01                    table: present
06 6f 72 64 65 72 73    "orders"
03                    rights: read (1) and insert (2)
```

## A request of version 10, byte by byte

A summary index `n` on table `t`, keeping the count of rows per value
of `k`: `IndexDef::new("n").on(["k"]).summary(["k"], [("c", count())])`.

```text
e8 07                 timeout_ms: 1000
0d                    Ddl
05                    CreateIndex
01 74                 table: "t"
01 6e                 name: "n"
01                    keys: one
02 00 01 6b             Expr Column, no table, "k"
00 00                   desc false, each false
00                    unique: false
00                    filter: none
02                    kind: Summary
01 01 6b                names: ["k"]
01                      totals: one
01 63                     name: "c"
14 00 00 00 00            Expr Agg: count, not distinct, no argument, no filter
00                    if_not_exists: false
```

## Requests of version 12, byte by byte

A shard begun with the statement prepared as 7, sent by its number
alone with the parameter `Int(1)`; first as the transaction's first
shard, then as a later one, at 1,700,000,000,000,000; and with no
statement:

```text
e8 07 17 0d 00 01                                  BeginWith, the transaction's first shard, a statement:
   13 07 00 01 03 02                                 Prepared 7, no statement, one parameter: Int(1)
e8 07 17 0d 01 80 80 f2 81 83 89 85 06 01          BeginWith at 1,700,000,000,000,000, a statement:
   13 07 00 01 03 02                                 the same statement
e8 07 17 0d 00 00                                  BeginWith, no statement
```

## Requests of version 11, byte by byte

A database named `shop` of 64 shards, made unless it exists:

```text
e8 07           timeout_ms: 1000
12              Admin
18              CreateSharded
04 73 68 6f 70  name: "shop"
02 70 77        password: "pw"
40              shards: 64
01              if_not_exists: true
```

The database `shop`, not sharded, made sharded where it is, of four
shards, its table `accounts` split by its column `id` and its table
`items` a reference table:

```text
e8 07                            timeout_ms: 1000
12                               Admin
19                               Shard
04 73 68 6f 70                   name: "shop"
04                               shards: 4
02                               tables: two
08 61 63 63 6f 75 6e 74 73         "accounts"
01 02 69 64                        split by one column, "id"
05 69 74 65 6d 73                  "items"
00                                 split by none: a reference table
```

The table `orders`, of two int columns that are its primary key, split
by the first of them:
`TableDef::new("orders").column(ColumnDef::new("customer", Type::Int)).column(ColumnDef::new("n", Type::Int)).primary_key(["customer", "n"])`.

```text
e8 07                          timeout_ms: 1000
17                             Shard
02                             CreateTable
06 6f 72 64 65 72 73             name: "orders"
02                               columns: two
08 63 75 73 74 6f 6d 65 72         "customer"
02 00 00 00                        Int, not nullable, no default, flags 0
01 6e                              "n"
02 00 00 00                        Int, not nullable, no default, flags 0
02                               primary key: two columns
08 63 75 73 74 6f 6d 65 72         "customer"
01 6e                              "n"
00 00 00 00                      no indexes, foreign keys or checks; not volatile
01                             key: the first column of the primary key
00                             if_not_exists: false
```

The reference table `items`, of one int column `id` that is its
primary key, made unless it exists:

```text
e8 07 17 02
05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00    the table
00                             key: none, a reference table
01                             if_not_exists: true
```

The others a client sends:

```text
e8 07 17 01                                        Map
e8 07 17 06 00                                     Begin, the transaction's first shard
e8 07 17 06 01 80 80 f2 81 83 89 85 06             Begin at 1,700,000,000,000,000
e8 07 17 07                                        Seal
e8 07 17 08 02                                     Commit, of two parts:
   00 10 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10     shard 0, its ticket of 16 bytes
   03 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f 20     shard 3, its ticket
```

And those a server sends a shard:

```text
e8 07 17 03                                        Run
   07 05 03                                          position 7, prev 5, settled 3
   80 80 f2 81 83 89 85 06                           time
   06 72 65 61 64 65 72                              role: "reader"
   03 01 02 03                                       part: three bytes
e8 07 17 04 07 01                                  Decide: the entry at 7 commits
e8 07 17 05 06 72 65 61 64 65 72 09 ...            As "reader": a Query follows, as a request without timeout_ms
e8 07 17 0a 02                                     Make, the tables of two:
   08 61 63 63 6f 75 6e 74 73 01 02 69 64            "accounts", split by "id"
   05 69 74 65 6d 73 00                              "items", a reference table
e8 07 17 0b 03 02                                  Split shard 3, of 2 bits
e8 07 17 0c                                        Read
   07 05                                             position 7, prev 5
   80 80 f2 81 83 89 85 06                           time
   06 72 65 61 64 65 72                              role: "reader"
   03 01 02 03                                       part: three bytes
```
