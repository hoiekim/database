# Running it

One binary, `database`, is the server and the tool that talks to it.

```text
database serve                       run the server
database ping                        exit 0 if the server answers
database create <name>               create a database; its password from DATABASE_PASSWORD
database drop <name>
database password <name>             change a database's password
database list
database role create <database> <role>               make a role; its password from DATABASE_PASSWORD
database role password <database> <role>             change a role's password
database role drop <database> <role>
database role grant <database> <role> <rights> [table]    rights: read,insert,update,delete,schema; write; all
database role revoke <database> <role> <rights> [table]   with no table: on every table
database role list <database>
database dump [name...] > file       every database, or the named ones, to stdout
database restore [--replace] < file  load a dump from stdin
database check                       verify every database's files
database checkpoint
database stats
database base [name...]              write a base of each database to the archive
database archive [name] [--commits]  verify the archive; with --commits, list every commit
database recover <name> [--to <moment>] [--as <name>] [--replace]
                                     restore a database from the archive as it stood at a moment
database promote [name...]           on a standby: make its copies databases of its own, which take writes
```

## The server

`database serve` reads its settings from the environment:

| Variable | Default | |
|---|---|---|
| `DATABASE_ADMIN_PASSWORD` | (required) | the password that may do anything: create and drop databases, dump, restore |
| `DATABASE_DATA` | `./data` | where the files live |
| `DATABASE_LISTEN` | `0.0.0.0:5454` | address to listen on |
| `DATABASE_SOCKET` | (none) | a Unix domain socket to listen on as well (see "On the same host") |
| `DATABASE_CACHE_MB` | `32` | memory for cached pages (see "Memory") |
| `DATABASE_SLOW_MS` | (none) | log every statement that takes this many milliseconds or more (see "Checking") |
| `DATABASE_ARCHIVE` | (none) | a directory to keep the log in beyond its checkpoints (see "Restoring to a moment") |
| `DATABASE_ARCHIVE_DAYS` | `7` | with an archive: how far back it restores to. What is older is removed from it; `0` keeps everything, for ever |
| `DATABASE_ARCHIVE_SECONDS` | `60` | with an archive: the longest a commit waits before its log file is copied there; `0` leaves it to the ordinary checkpoints |
| `DATABASE_PLAN` | `on` | `off`: a query that names no way in reads its whole table, where the server would otherwise choose a range for it (see "Checking") |
| `DATABASE_PRIMARY` | (none) | `host:port` of a server to follow: this one is then its standby (see "A standby") |
| `DATABASE_PRIMARY_PASSWORD` | `DATABASE_ADMIN_PASSWORD` | the primary's administrator's password |
| `DATABASE_KEEP_LOG_MB` | `0` | on a primary: megabytes of log kept in the data directory past its checkpoints, for standbys that were away |

It recovers every database in the data directory, then listens. On
`SIGTERM` or `SIGINT` it stops taking connections, lets requests in
flight finish, writes a checkpoint and exits; the next start then has
nothing to replay. Killed outright (`SIGKILL`, power loss), it replays
its log on the next start: every commit a client was told about is
there, nothing else is.

Only one server can open a data directory: a second one fails at once
rather than share the files.

Every other command connects to the server on `DATABASE_HOST` (default
`127.0.0.1`), the port of `DATABASE_LISTEN`, or through
`DATABASE_SOCKET` if that is set, with `DATABASE_ADMIN_PASSWORD`. Run
inside the server's container they need nothing else.

## On the same host

A client on the server's own host can skip the network stack. Give the
server a path in `DATABASE_SOCKET` and it listens on a Unix domain
socket there as well as on TCP; the client names the same path:

```text
database://shop:<password>@localhost?socket=/run/database/database.sock
```

What that saves each request depends on the system's loopback: about
15 µs of a round trip where it was measured on macOS, about 2 µs on
Linux (`PERFORMANCE.md`). Between containers, mount one volume at the
socket's directory in both.

- The socket file is created with the server's umask, and a client
  needs write permission on it to connect: that decides which users of
  the host can reach the server at all. Whoever connects still gives a
  database's password, as on TCP.
- A file left at the path by a server that is gone is replaced. A path
  that another server is listening on, or that holds something other
  than a socket, stops the server from starting.
- The file is removed when the server stops.

## In a container

The `Dockerfile` at the root of this repository builds an image whose
command is `database serve` and whose health check is `database ping`.
The server runs in it as user 1000, so a directory mounted at `/data`
must be writable by that user (`chown 1000 ./data`): one that Docker
creates for a bind mount belongs to root. With Docker Compose:

```yaml
services:
  database:
    build: .
    environment:
      DATABASE_ADMIN_PASSWORD: ${DATABASE_ADMIN_PASSWORD}
    volumes:
      - ./data:/data
    # On the host's loopback only, if at all.
    ports:
      - "127.0.0.1:5454:5454"
    mem_limit: 192m

  shop:
    image: example/shop
    environment:
      DATABASE_URL: database://shop:${SHOP_DB_PASSWORD}@database:5454
    depends_on:
      database:
        condition: service_healthy
```

An application connects with a URL:

```text
database://shop:<password>@database:5454
```

`shop` is the database's name; the password is that database's. Options
go in the query string: `?pool=8&statement_timeout=60&lock_wait=30&connect_timeout=10&name=shop`,
and `socket=` and `optimistic_runs=`, which `CLIENT.md` describes.

Each application gets its own database and password, created once:

```sh
docker compose exec -e DATABASE_PASSWORD=<password> database database create --if-not-exists shop
```

The protocol is not encrypted and a database's password crosses the
network as it is. Keep the server on a private network and do not
publish the port beyond loopback.

## Roles

A database's own password may do anything in it. Where that is more
than a user of the database should have (a reporting job that should
only read, a service that should only file events), give it a role: a
name with a password of its own, and rights on tables.

```sh
DATABASE_PASSWORD=<password> database role create shop reporting
database role grant shop reporting read                  # every table, those made later too
DATABASE_PASSWORD=<password> database role create shop intake
database role grant shop intake insert events            # one table
database role list shop
```

The user then connects with `?role=`, and the role's password where the
database's was:

```text
database://shop:<password>@database:5454?role=reporting
```

- **The rights** are `read`, `insert`, `update`, `delete` and `schema`;
  `write` stands for the middle three and `all` for every one. A role
  holds them on single tables, or on every table. What each statement
  needs is listed in `PROTOCOL.md`, "Roles". The ones that surprise:
  an update or a delete needs `read` as well, since it finds its rows by
  what they hold; a row that points at another table needs `read` there,
  since the check says whether the key exists; and a delete needs the
  right to do what it sets off in the tables that point at its own.
- **A revoke is in force when the command returns**, for every
  connection, statements they keep prepared included. A role's
  transaction that was reading is ended, and one that holds the write
  lock delays the revoke until it ends.
- **A right held on every table is taken from every table.** `revoke
  shop reporting read orders` is refused while `reporting` holds `read`
  on all: revoke it everywhere, then grant the tables it is to keep.
- **Only the database's password and the administrator's change
  roles.** A role cannot grant, checkpoint, check, see `stats` or dump,
  whatever it holds.
- **Dropping a table drops the rights on it.** A table made again
  under the name starts with none.
- **Roles are in the database's files**, not in `ACCESS`: a dump
  carries them, a restore brings them back with their passwords, and
  dropping the database drops them.
- **A database with no roles is unchanged**, on disk and on the wire.

### A role that only reads, for an agent

What a debugging agent or a reporting job should be given: the right to
read, on one table or on a whole database, and nothing else.

```sh
# A password nobody chose: 32 random bytes.
export DATABASE_PASSWORD=$(head -c 32 /dev/urandom | base64 | tr -d '/+=')

database role create shop agent
database role grant shop agent read orders       # one table
# or, in place of the line above:
database role grant shop agent read              # every table of shop, those made later too
database role list shop
```

The agent connects as the role, with that password:

```text
Rust        Client::connect_url("database://shop:<password>@database:5454?role=agent")
TypeScript  Client.connect("database://shop:<password>@database:5454?role=agent")
Python      Client.connect("database://shop:<password>@database:5454?role=agent")
```

With that role the agent reads the tables it was granted, sees only those in
`describe`, and is refused everything else with `AccessDenied`: every
write, every other table, `dump`, `check`, `stats`, `checkpoint`, named
locks, and any change of roles.

When it is done:

```sh
database role revoke shop agent read orders      # or, for every table: database role revoke shop agent read
database role drop shop agent
```

The revoke is in force when the command returns, for the connections the
agent has open too; the drop then refuses the role at its next statement
and at every new connection.

**A role's password must be a long random secret**, as above, which is
what a program is given. It is stored as a salted SHA-256, as a
database's password is: enough for a secret nobody can guess, and not
for one a person chose, which a copy of the data directory or of a dump
would let someone try at a billion guesses a second.

A database that has roles is stored in a form that a build from before
roles does not read: such a build refuses to start on the directory
(`the stored catalog is of an unknown version`, or `a log record holds
an unknown operation 10`), and refuses a dump of such a database (`a
record of an unknown kind`), rather than serve it to its one password
with the roles forgotten. To go back to such a build, drop the roles
and stop the server in good order first.

A rolling deploy runs two copies of an application against one database
for a moment. Both work: the server takes any number of connections,
writers take turns, and a migration lock (`db.lock("shop.migrate")`)
keeps the two from migrating at once.

## Backup

`database dump` writes every database to stdout as one stream: each
database's name and password hash, each table's definition and rows. It
reads one moment of each database however long it takes, and holds up no
writer. It takes the place of `pg_dumpall` in a backup job:

```sh
docker compose exec -T database database dump | gzip | age -r <recipient> > database.dump.gz.age
```

(or whatever compression, encryption and destination the job already
uses). The stream is binary, not SQL, and compresses well. Every record
in it carries a checksum and the stream ends with a count of what it
held.

## Restore

```sh
age -d -i key.txt database.dump.gz.age | gunzip | docker compose exec -T database database restore
```

`restore` refuses to touch a database that already exists, unless given
`--replace`. It builds every database of the dump under a temporary name
and swaps them in only when the whole stream has been read and checked:
a dump that is cut short or damaged, or a server that dies half way,
leaves the server as it was. Passwords come back with the databases, so
applications connect as before.

A restore drill, on any machine with Docker:

```sh
docker build -t database .
docker run -d --name drill -e DATABASE_ADMIN_PASSWORD=drill database
docker exec -i drill database restore < database.dump
docker exec drill database list
docker exec drill database check
docker rm -f drill
```

## Restoring to a moment

A dump is the database at the moment the dump was taken. To have it
back as it stood at any other moment (a minute before a table was
emptied by mistake, the last commit before a disk died), the server
keeps its log.

```sh
DATABASE_ARCHIVE=/archive database serve
```

`/archive` is a directory of the operator's choosing, best on another
disk than the data, or a mount of storage elsewhere. With it set:

- Each database's log files are **copied there before a checkpoint
  removes them**, each whole and synced before the original goes.
- Each database has a **base** there: a copy of its data file as of a
  checkpoint. The server writes one when a database is created, and
  when it finds an archive that holds none the log continues from (the
  first start with `DATABASE_ARCHIVE`, an archive that was emptied).
  `database base` writes another at any time, while the server runs: a
  restore starts from the newest base before its moment, so a newer one
  makes restores shorter, and lets what is older be removed.
- Every commit's record carries the time it was made.

A base and the log files after it, with none missing, give the database
at every commit from the base on.

```text
/archive/shop.5f0c…e1/base-0000000012   the data file as log file 12 begins
/archive/shop.5f0c…e1/wal-0000000012    log file 12
/archive/shop.5f0c…e1/wal-0000000013
```

A directory is one **history**: a database's name and the identity of
its data file. A database dropped and created again under its name is a
new history, and so is a database that was restored: what is committed
to it afterwards is not what was committed after that moment the first
time, and the two are never mixed.

### How far behind the archive is

A log file reaches the archive at the checkpoint that closes it. The
server checkpoints when the log passes 8 MiB, when a database has been
quiet for five seconds after a write, and, with an archive, once the
oldest commit not yet copied is `DATABASE_ARCHIVE_SECONDS` old (60 by
default). So the archive is at most about that far behind, and what it
lacks is in the data directory. `database checkpoint` brings it up to
the moment the command is given. A server that loses its data disk
loses the commits of that last interval from the archive too: closing
that gap is what a standby is for.

### Taking a database back

```sh
database archive shop --commits                  # what the archive holds, commit by commit
database recover shop --to 2026-11-25T12:03:07Z --as shop_then
database recover shop --to 14:8812 --as shop_then
database recover shop --replace                  # the end of the archive, over the database itself
```

`--to` is a time, a commit's position, or `end` (the default):

- **A time** (read as UTC unless it carries an offset): every commit
  made at or before it. A commit acknowledged by then is in; a commit
  first logged after it is not. A commit is stamped as it is logged,
  just before it is acknowledged, so the few that were on their way to
  the disk at that instant are in.
- **A position**, `file:byte`, as `database archive --commits` prints
  beside each commit's time and size: every commit up to that one.
  This is the handle for "everything before that one statement". It
  must be a position that is printed there, or the one `stats` gives
  for the newest commit: a byte at which no commit ends is refused
  rather than taken for the commit before it.
- **`end`**: every commit the archive holds.

`--as` names the database to make; without it the database is restored
under its own name. A database that exists is replaced only with
`--replace`, and keeps its password; a new one takes its password from
`DATABASE_PASSWORD`, as `create` does. `recover` names a database, or a
history by its directory's name when the archive holds several of one
name and the server has no database of that name now (a database that
was dropped, then created again and dropped again).

The restored database is built beside the others and takes its name
only when it is whole: a restore that fails, or a server that dies half
way, leaves everything as it was. It starts a history of its own, with
a base of its own, and the history it was restored from stays in the
archive, whole, to be restored from again.

`recover` **refuses**, and changes nothing, when it could not give
exactly what was asked for:

- a moment before the oldest base in the archive;
- a time later than the archive is known to be whole up to, which is
  when its last log file was closed: run `database checkpoint` on the
  running server first, or ask for `end`;
- a position the archive does not reach, or at which no commit ends;
- a base that is damaged, or a log file on the way that is missing,
  damaged, or does not end where the next one says it ended;
- a database of the target's name that exists, without `--replace`;
- a server started without `DATABASE_ARCHIVE`.

### Checking the archive

`database archive` reads every base and every log file of every history
(or of the one named), verifies each base's checksum, each log record's
checksum, and that each log file ends where the next says it ended, and
prints what each history holds:

```text
shop.5f0c…e1: base 1, 16384 bytes, taken 2026-11-20T09:00:00.120000Z
shop.5f0c…e1: base 212, 4472832 bytes, taken 2026-11-24T02:00:03.551000Z
shop.5f0c…e1: whole: 2 bases, log files 1 to 367, 48211 commits, made from 2026-11-20T09:00:01.003211Z to 2026-11-25T12:07:44.918332Z, the last at 367:20931
```

It exits with an error at the first history that is not **whole**: one
whose oldest base cannot be followed, file by file, to its newest log
file. The message names the file. Any moment from a whole history's
oldest base to its last commit can be restored. `database stats` says
how the running server stands with the archive: the position of the
newest commit, the files written, and whether the archive is refusing
them. The proof that a backup restores is a restore: `recover --as
drill`, `database check`, `database drop drill`.

### When the archive cannot be written

A full archive, a mount that is gone, a directory without permission:
the server **keeps the log files in the data directory** and goes on.
No commit is refused and none waits. Each checkpoint, and a retry every
five seconds, offers the kept files again, in order; the server says so
once in its log, and in `stats`:

```text
database: archive: shop.5f0c…e1 of database "shop" is not in the archive, and its log files are kept until it is: i/o error: No space left on device (os error 28)
```

So every acknowledged commit is always in one of the two places. What
this costs is room on the data disk, without limit: an archive left
broken fills it, and a full data disk stops commits as it always does
("When the disk fails"). The two other things a server could do were
not chosen. Refusing commits while the archive is away would make the
archive a second thing that must be up for the database to be. Letting
the log go unarchived would leave a hole no later base closes for the
moments in it. The operator can choose that second one, knowingly:
start the server without `DATABASE_ARCHIVE` and the kept files are
removed; started with it again, each database begins with a new base,
and `database archive` reports the gap until the files before that base
are removed.

While the archive refuses a database's log, that database cannot be
dropped or restored over: its last commits would have no other copy.
A server started while its archive is away starts, and keeps the log.

### What to keep, and what it costs

**The archive keeps a week, and no more**, unless told otherwise
(`DATABASE_ARCHIVE_DAYS`). The server does the keeping:

- When a database's newest base is that old, the next checkpoint
  writes a new one, and then removes everything from before the newest
  base that is itself that old. What is left restores any moment of
  the last week: one base at least a week old, the log since, and the
  base just written. So a database's history holds between one and two
  weeks of its log and two or three copies of its data file, however
  long the database lives. A moment older than the oldest base is
  refused by `recover`, which says so.
- A database that is dropped, restored over or replaced leaves a
  history that has ended. It stays for a week from then, to be
  restored from (a database dropped by mistake is the first thing an
  archive is for), and is then removed whole.
- A history that no server marked as ended is never removed: another
  server's that shares the directory, or one whose server never came
  back. Remove such a directory by hand.

Removing is apart from keeping: if the archive cannot remove what is
old (a base it cannot read, a directory it may not change), `database
stats` says "what is older than it keeps could not be removed" and
why, the next checkpoint tries again, and meanwhile the log is taken
as ever and nothing is refused for it.

`DATABASE_ARCHIVE_DAYS` takes up to 36500. `DATABASE_ARCHIVE_DAYS=0` keeps everything, and the archive then grows
for as long as the server commits. To let go of old moments by hand,
remove a history's files older than a base you keep: that base and
every `wal-` file numbered from it on are all a restore needs.

A base is the one thing here that costs a running server something: a
read of the whole data file, with that database's checkpoints held off
meanwhile, once every `DATABASE_ARCHIVE_DAYS`.

**Disk.** Every log file is written twice: once in the data directory,
as ever, and once in the archive at the checkpoint that passes it. The
copy in the data directory then goes, so the data directory is no
larger for it while the archive works. The archive holds at most two
of its periods of log (two weeks, by default) and three copies of each
data file. On one small disk that holds both, that is still several
times the data: put the archive elsewhere, or keep fewer days. The log itself is nine bytes longer
for each commit (its time). A commit costs the server the reading of a clock
and nine bytes of log; the copying is done at checkpoints, beside the
writers, and is two syncs on the archive for each log file, not for
each commit. A base is copied with checkpoints of that database held
off, so its log grows meanwhile; commits go on. Measured figures are in
`PERFORMANCE.md`. A server without `DATABASE_ARCHIVE` does none of
this, and its log is byte for byte what it was.

Several servers may keep their logs in one directory: a history is
named by its data file's identity as well as by its database's name.

## A standby

A standby is a second server that follows the first: it is sent every
commit as it reaches the first one's disk, applies it, and answers
reads. When the first server is lost, an operator makes the standby
the primary. What the archive cannot hold, the last minute before a
disk died, a standby has.

```sh
# the primary: as ever, and keeping some log for a standby that was away
DATABASE_KEEP_LOG_MB=256 database serve

# the standby, on another machine
DATABASE_PRIMARY=primary.internal:5454 DATABASE_PRIMARY_PASSWORD=<the primary's admin password> database serve
```

The standby follows every database of the primary, with each one's
password: an application reads from `database://shop:<password>@standby:5454`
as it does from the primary. A write sent there is answered `ReadOnly`.
The connection between the two is not encrypted, like any other.

### How it starts

A standby begins each database it does not have yet from a **base**: a
copy of the data file as of a checkpoint, the same thing the archive
keeps. It takes it

1. from the archive, if the standby is started with the primary's
   `DATABASE_ARCHIVE` (the same directory, mounted on both) and the
   database's history is there: the newest base and every log file
   after it, which costs the primary nothing;
2. otherwise from the primary, which sends one over the connection,
   read from its data file while it goes on committing.

Then it asks the primary for the log from where the base, or the
archive, ends, and is sent it from there on for as long as the two are
connected. For as long as it is a standby it reads the archive and
writes nothing there; like its primary, it removes a history that has
ended once that is older than the archive keeps. What the archive has
let go for its age a standby cannot be given from it: one that was away
for longer than `DATABASE_ARCHIVE_DAYS` begins again from a base.

### What the primary guarantees, and what it does not

**The primary does not wait for its standby.** A commit is answered
when it is on the primary's disk, as without a standby, and is sent to
the standby after that: only what is synced is sent, so that a standby
never holds a commit the primary could lose in a crash and then make
differently. A standby is therefore behind by what is on its way, in
ordinary running a few milliseconds of commits, and if the primary's
disk is lost at that moment, those commits are lost with it. They were
acknowledged. That is the price of a primary whose commits do not
depend on a second machine or on the network between the two.

A commit that waits for one standby to have it on disk before it is
answered would close that gap, and is **not built**. What it would cost
is known: every commit, or every group of commits that shares a sync,
would wait for a round trip to the standby and the standby's sync as
well as its own, and a primary whose standby is away would have to
choose between answering no commits and quietly answering them without
the standby, which is the gap again at the moment it matters. Which of
those a deployment wants is its owner's decision, and the first is the
only one that keeps the promise.

### What a standby's readers see

The primary as of one of its commits: never part of a commit, and never
an earlier commit than the same standby showed before. Each piece of
log that arrives is written to the standby's own disk and synced, and
then the commits that are whole in it are applied together and shown
together. A reading transaction on a standby holds its moment as on a
primary, however much arrives meanwhile. A read on a standby may be
older than the same read on the primary by what is on its way.

### How far behind it is

`database stats` on the standby says, for each copy:

```text
standby copy shop: a copy of shop.5f0c…e1, which takes no writes; it has its primary's log up to 367:20931; its primary's log was at 367:21350 when last heard from, 212 ms ago: it is 419 bytes behind
standby: following primary.internal:5454
standby: "shop": following
```

The primary says where its log stands with every piece it sends and at
least once a second, so a standby that has heard nothing for several
seconds is not connected, and says so in the last line and in its log
(`not connected to the primary: ...`). `stats` on the primary says how
many standbys are being sent each database's log, and from which log
file on it is kept for them.

### When they lose each other

- **The network is cut, or the standby is restarted or killed.** The
  standby's copy of the log is the primary's own bytes, at the same
  places in files of the same numbers, so it knows where it ends. It
  asks again from there, every half second, until it is answered. A
  standby killed in the middle of applying starts as a slightly
  shorter copy and is sent the rest.
- **The primary is restarted or killed.** The same: its standby reads
  on, a little behind, and asks again when the primary is back. A
  primary begins a new log file whenever it starts, and a checkpoint
  removes the files before it, among them the one the standby was in
  the middle of. `DATABASE_KEEP_LOG_MB` on the primary is for this: it
  keeps that many megabytes of the newest log files past their
  checkpoints. Set it on any primary that has a standby.
- **The standby is behind what the primary still keeps** (away for
  longer than `DATABASE_KEEP_LOG_MB` covers, or the primary keeps
  none). The primary says so. A standby that reads the primary's
  archive takes from there what the primary let go, and then asks the
  primary again. One that does not, or whose archive does not reach,
  **drops its copy and begins it again from a base**: the database is
  not there on the standby for as long as that takes. While a standby
  is connected, or was just sent a base, the primary keeps what that
  standby has not been sent yet, whatever its checkpoints pass.
- **The standby says its primary has another history.** The primary's
  database was dropped and made again, or restored to a moment, or the
  standby is pointed at another server. The standby leaves its copy as
  it is and says so in `stats`; drop the copy on the standby
  (`database drop`) and it begins a copy of the new one.

### Making a standby the primary

```sh
database promote            # on the standby: every copy; or name the databases
```

Each copy is recovered as after a crash, at the last commit the standby
had been sent, and becomes a database of that server's own, which takes
writes. Point the applications at it. Then take `DATABASE_PRIMARY` out
of its settings; until then it goes on looking at its old primary and
leaves the promoted databases alone.

`promote` waits for a base that is still arriving for a copy, which
ends by itself when the primary has gone silent: at most about a
minute.

**A promoted database keeps its log in the archive, if the server has
one.** It is a new history, so it writes a base and then its log files
to a directory of its own under `DATABASE_ARCHIVE`, as any database of
a server with an archive does. A standby that was given the primary's
archive to read needs it writable from the moment it is promoted, or
another directory in `DATABASE_ARCHIVE` before it is: an archive that
cannot be written is no obstacle to the promotion or to commits, but
the promoted database's log files then stay in its data directory
until it can ("When the archive cannot be written"), on the one disk
that now matters. The old primary's history stays in the archive as it
was left: no server ended it, so none removes it. Remove its directory
by hand once nothing is to be restored from it.

What was acknowledged on the old primary and not yet sent is not on the
promoted server (see above). If the old primary's disk still exists,
those commits are on it, and nowhere else.

**What stops two servers from writing one history:**

- **A copy is a copy until it is promoted**, whatever the server is
  started as. A file beside the data file marks it
  (`<name>.standby`), not the server's settings: a standby started
  without `DATABASE_PRIMARY`, by mistake or because the primary is
  gone, still refuses writes to its copies.
- **Promotion gives the database a new identity.** From that moment it
  and the old primary are two histories that share a past. Neither is
  ever taken for the other: a standby of the old primary is refused by
  the new one and the other way round, their archives are two
  directories, and a promoted server that is started as its old
  primary's standby again leaves its promoted databases alone, with a
  line in `stats`, and does not copy the old primary over them.
- **A standby never writes over a database it did not copy.** If the
  old primary is later started as a standby of the new one, its own
  database of each name is left as it is (`is a database of this
  server's own`). To make it a standby in earnest, drop those
  databases on it; it then copies them from the new primary.

What nothing in the server does is stop the old primary from taking
writes if it is still running, and reachable by applications, when its
standby is promoted: a server cannot know that another was promoted.
Those writes go into the old history and never reach the new one. Stop
the old primary, or take it off the network, before promoting.

### What it costs the primary

Nothing on a commit's way: a thread for each standby reads the log back
from its files, up to where it is synced, and sends it. That thread's
work is in the primary's process, about a fifth more instructions for
each commit; no sync, and no wait (`PERFORMANCE.md`). The log kept for
standbys takes `DATABASE_KEEP_LOG_MB` of disk at most, for each
database, and what a connected standby has not been sent yet besides.
A primary without a standby, and with `DATABASE_KEEP_LOG_MB` unset,
does none of this.

## Checking

- `database ping`: the server answers. The container's health check.
- `database check`: reads every page of every database and verifies the
  page checksums, that every index holds exactly the entries its table's
  rows call for, that every large value belongs to one row, and that
  every page is either in use once or free. It holds writers off while
  it runs. Prints a line per table, or the first inconsistency.
- `database stats`: per database, its version, pages, free pages, log
  size, and counts of commits, syncs of the log (commits over syncs is
  how many commits each sync covered), and disk reads and writes; then
  how many pages the cache holds, and the memory held for pages and how
  much of it is free (see "Memory"); then how the commits of optimistic
  transactions went: as they stood, run again beside another's commit,
  or in conflict (and so run again by their client); then the requests
  received since the server started. Many conflicts mean transactions
  that read and write the same rows: see `PERFORMANCE.md`.
- `database checkpoint`: writes everything committed into the data
  files now and empties the logs. Never needed; useful before copying
  the files of a stopped server.
- **Slow statements.** With `DATABASE_SLOW_MS=100` the server writes a
  line to its log (standard error) for every statement that takes 100
  milliseconds or more:

  ```text
  database: slow: 153 ms, database "shop", client "shop-web": query "mails" by the server's choice, filtered, limit 50: read 0 index entries and 98112 rows; chose "mails" by the whole table
  ```

  How long it took, on which database, for which client (the `name` of
  its URL), what the statement was, how much it read to answer, and the
  ways in the server chose where the statement named none. The
  statement is described by its table, its way in and its clauses,
  never by its values. Names are written quoted and escaped, as the
  client sent them, so each line of the log is one line. For a statement on its own and for a batch the
  time includes the wait for the write lock and for the disk. In a
  transaction those waits are the `begin`'s and the `commit`'s, which
  are timed and logged as statements are: a `begin` line is a wait for
  the write lock, and a `commit` line a wait for the disk, or for an
  optimistic transaction's turn and its statements run again (it then
  counts what that second run read). A transaction's first statement,
  when it brings the begin with it, includes the begin's wait. A
  statement is slow because of what its way in made the server read,
  and the two counts say how much that was. A way in the statement
  named is run as named (`by index "mails_user_date"`). Where it named
  none the line says `by the server's choice` and ends with what was
  chosen: a range of the primary key or of an index, an index `in its
  order` for a sorted page, or the whole table where no rule gave a
  range. The choice is made by fixed rules over the filter and the
  table's definition (`CLIENT.md`, "Reading"), so the same statement
  takes the same way every time, and a different way means a different
  schema or values of another kind. This one named no way in, nothing
  fit its filter, and it read the whole table to return 50 rows: it
  wants an index. The same counts and ways for any query, slow or not,
  are `db.explain(query)` (`CLIENT.md`).
- **Choosing for nobody.** A server started with `DATABASE_PLAN=off`
  reads the whole table for every query that names no way in, as every
  server did before it chose. No answer differs either way; what
  differs is what untuned statements cost. It is there for comparing
  the two, and for an application that would rather meet a slow
  statement than have its cost depend on which indexes exist. One
  statement can ask the same for itself with `Query::whole()`.

## When the disk fails

A commit is answered only once it is on disk, so a disk that fails
costs availability and not commits.

- **A full disk, or a write or a sync that fails.** The request that
  met it fails with an I/O error. If it was a commit or a checkpoint,
  the database then answers `Unavailable` to every write, and to
  `check`, until the server is restarted: from inside, the server cannot
  tell how much of what failed reached the disk, and it does not guess.
  Reads go on and show every commit that was acknowledged. Make room or
  replace the disk, restart, and the server recovers from its files with
  everything acknowledged in place. A commit that was answered with the
  error may be in place too, as after a connection lost at the wrong
  moment.
- **A start while the disk is still full** may fail, since recovery
  writes a checkpoint and begins a log file. Nothing is harmed by
  trying. Start it again when there is room.
- **A server killed at any moment**, in a commit, a checkpoint, a
  `create`, a `drop`, a `restore` or its own recovery, starts again with
  every acknowledged commit and no part of anything else. A database
  that was being created, dropped or restored over is there whole, as it
  was before or as it was to be.
- **A disk that reports a sync it has not done** (a write cache that
  acknowledges a flush and loses power) can lose acknowledged commits,
  and no server can prevent it. What the server does is notice. A log
  that lost records gives the database as it stood at an earlier commit;
  if commits were logged after the lost ones, the server refuses to
  start and names the damaged log file. A data file that lost pages is
  noticed where a page fails its checksum, where its log no longer
  applies to it (the server refuses to start and says so), or where
  `check` finds the tables and indexes at odds, and not always: where a
  page was never written,
  the older page in its place is whole. Use disks that honour flushes,
  and run `database check` after a power loss on hardware that may not.

## Files

```text
<data>/LOCK               held by the running server
<data>/ACCESS             each database's salted password hash (roles are in the database's own files)
<data>/<name>.db          the data, in 8 KiB pages
<data>/<name>.wal-<n>     commits since the last checkpoint
<data>/<name>.standby     on a standby: marks the database as a copy, which takes no writes
<archive>/<name>.<id>/    with DATABASE_ARCHIVE: one history's bases and log files
```

A copy of the directory taken while the server is **stopped** is a
complete backup. A copy taken while it runs is not guaranteed to be
(the data file and the log are read at different moments): use `dump`.

A file named `<name>--creating.db` or `<name>--restoring.*` is a
database that was being made when the server stopped, and the next start
removes it. A log file without its data file is what a `create` or a
`drop` left when the server was killed in the middle of it: it is
ignored, and removed when the name is used again.

Before going back to an earlier build of the server, stop this one in
good order (`SIGTERM`), so that its logs hold no commits. A log that
holds commits may begin with a record that says where the log file
before it ended. Builds from before that record do not know it, and
refuse to start on such a log rather than read past it.

With `DATABASE_ARCHIVE`, every record of the log begins with the time
of its commit. Builds from before the archive do not know that record
either, and refuse to start on a log that holds one: the same clean
stop empties the logs. Nothing else in the data directory differs, and
the archive directory is not read by a server started without it.

A build from before standbys does not know the mark of a copy
(`<name>.standby`) and would open a standby's copy as a database of
its own, which takes writes into its primary's history. Do not start
one on a standby's data directory: promote the copies first, or drop
them. On a primary, `DATABASE_KEEP_LOG_MB` leaves log files that such a
build removes when it starts, as it removes any log file a checkpoint
has passed.

A database with a column that keeps the start of its large values in
its rows (`keep_start`, `CLIENT.md`) is stored in a form that a build
from before that setting cannot read. Such a build refuses to start on
the directory, and so serves none of its databases:

```text
database: cannot start: corrupt database: the stored catalog is damaged: malformed message: flag is neither 0 nor 1
```

It refuses a dump of such a database in the same way (`the dump cannot
be loaded: a record is malformed`) and restores none of it. It never
reads such a database wrongly. A database whose columns keep no start
is stored as before, and either build reads it. To go back to an older
build, give each such table a copy without the setting, with the newer
build, before taking the dump.

## Memory

The server's memory is the page cache plus a part in proportion to it:

| | With the default 32 MB |
|---|---|
| Page cache (`DATABASE_CACHE_MB`), shared by all databases | 32 MB |
| Committed pages waiting for their checkpoint, per busy database | up to 4 MB, and as many again while a checkpoint writes them |
| Pages of a transaction in progress, per writer | up to 8 MB; merging full-text segments beside the writers takes as much again |
| Requests in flight | requests over 64 KiB: 4 MB of them, counted as sent, decoded at once, which take two to three times that once decoded and their texts cut into words; each connection's next request as sent while it waits; results: their size |
| Memory freed and not yet given back | with the GNU C library, 20 to 30 MB in its per-thread pools under a load of megabyte statements, and the free part of the pages' memory (below) |

Pages, in the cache or outside it, are kept in memory the server maps
for them alone (on Linux with the GNU C library): a page freed makes
room for the next, so this memory is never more than the most pages
held at once, the first three rows of the table, and `database stats`
shows how much it is and how much of it is free. The rest comes from
the C library, which keeps a pool for each thread. Every few seconds
while requests arrive, and as large requests are answered, the server
hands memory that is free in either back to the system, all but 4 MB of
the pages'. With the default cache and one database being loaded, then,
the bound is about 56 MB for pages (32 + 4 + 4 + 8 + 8), about 12 MB for
large requests, 20 to 30 MB that the C library keeps, and a few
megabytes of code and thread stacks: about 100 MB.

An idle server with nothing cached holds about 3 MB. Under the
benchmark's load (`bench/`) it holds 45 to 50 MB once the load has
passed, and at most 81 to 87 MB while four connections load megabyte
statements into a table with a full-text index (112 to 131 MB before
pages were kept apart, 150 to 171 MB before large requests shared a
budget): about 50 MB for pages, 10 to 15 MB of requests and their log
records in flight, and 20 to 30 MB that the C library's pools keep.
Large requests take turns for 4 MB of memory to be decoded and answered
in, a request larger than that runs alone, and a request waiting for its
turn is held as it was sent. A container limit of 128 MB fits that load
with the default cache; give 192 MB if rows of a megabyte and more are
common (the load above has rows of 4 kB, and a row is held whole), and
raise `DATABASE_CACHE_MB` only if `stats` shows many disk reads for the
working set, adding to the limit what is added to the cache and half as
much again for the pages outside it. A transaction that runs beside
other writers keeps at most about a megabyte of its own before it takes
the write lock.

The largest single request or result is 256 MiB, and it is held in
memory while it is handled. A text of tens of megabytes works; a habit
of selecting many such texts in one query will be felt.

## Migrating from Postgres

There is no tool that reads a Postgres dump: a schema is defined by the
application through the client (as `TableDef`s), so the application moves
its own data. The shape that works:

1. The new version of the application creates its tables with
   `create_table_if_not_exists` under a migration lock, as it did with
   SQL migrations.
2. A one-off command reads each table from Postgres and inserts the rows
   through the client, a few hundred per statement inside one
   transaction per table; `auto_increment` columns take the ids given
   and continue above them.
3. `database check`, compare counts, then point the application at the
   new URL.

Type mapping and SQL-to-API equivalents are in `CLIENT.md`.
