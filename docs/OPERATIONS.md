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
```

In a build with the `cluster` feature (see "A cluster"), also:

```text
database move <name> --to <host[:port]>
                                     move a database to another server
database route                       run a cluster's router
database attach <name> [--force]     have a database of the cluster on this server
database detach <name>               let one go from this server, to the cluster's archive
database where                       every database of the cluster, and where it is
database create --shards <n> <name>  a database split into n shards (see "A sharded database")
database shard --shards <n> [--key <table>=<columns>]... [--reference <table>]... <name>
                                     make a database sharded where it is, or split its shards
                                     until it has n (see "From one process to a sharded database")
database last-copy <name> [--yes]    take a part whose log is left on one server up from that copy
                                     alone; without --yes, say what it risks (see "Its log on three servers")
```

## The server

`database serve` reads its settings from the environment:

| Variable | Default | |
|---|---|---|
| `DATABASE_ADMIN_PASSWORD` | (required) | the password that may do anything: create and drop databases, dump, restore |
| `DATABASE_DATA` | `./data` | where the files live |
| `DATABASE_LISTEN` | `0.0.0.0:5454` | address to listen on |
| `DATABASE_SOCKET` | (none) | a Unix domain socket to listen on as well (see "On the same host") |
| `DATABASE_TLS_CERT`, `DATABASE_TLS_KEY` | (none) | a certificate and its key, to serve TLS with on the TCP port (see "TLS") |
| `DATABASE_TLS` | `required` | with a certificate: `required` refuses TCP connections in the clear, `optional` serves them too |
| `DATABASE_CACHE_MB` | `32` | memory for cached pages (see "Memory") |
| `DATABASE_SLOW_MS` | (none) | log every statement that takes this many milliseconds or more (see "Checking") |
| `DATABASE_ARCHIVE` | (none) | a directory to keep the log in beyond its checkpoints (see "Restoring to a moment") |
| `DATABASE_ARCHIVE_DAYS` | `7` | with an archive: how far back it restores to. What is older is removed from it; `0` keeps everything, for ever |
| `DATABASE_ARCHIVE_SECONDS` | `60` | with an archive: the longest a commit waits before its log file is copied there; `0` leaves it to the ordinary checkpoints |
| `DATABASE_PLAN` | `on` | `off`: a query that names no way in reads its whole table, where the server would otherwise choose a range for it, and a query that counts or groups reads its rows one at a time (see "Checking") |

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
inside the server's container they need nothing else: where the server
has a certificate and no socket, they connect under TLS and take for the
server whoever shows exactly the certificate of `DATABASE_TLS_CERT`,
whatever name it is for.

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

## TLS

Between hosts, or on any network that others can listen on, give the
server a certificate. It then serves TLS 1.3 on its TCP port and refuses
connections in the clear.

**TLS is built in only when asked for.** It makes the binary more than
half as large again, so an ordinary build is without it:

```sh
cargo build --release -p hoie-database --features tls
docker build --build-arg FEATURES=tls -t database .
```

A server built without it, and given a certificate, does not start: it
says `this server was built without TLS` and how it is built with, and
does not serve in the clear what it was asked to encrypt. The same
feature is the Rust client's (`cargo add hoie-database-client --features
tls`), which without it refuses a URL that asks for TLS; the TypeScript
and Python clients use their platform's TLS and are always able.

```sh
DATABASE_TLS_CERT=/etc/database/tls.pem DATABASE_TLS_KEY=/etc/database/tls.key database serve
```

`DATABASE_TLS_CERT` is a PEM file: the server's certificate, followed by
the certificates of any authorities between it and the one the clients
trust. `DATABASE_TLS_KEY` is that certificate's private key, PEM,
readable by the server's user and nobody else. Clients then name how
they know the server, in their URL (`CLIENT.md`):

```text
database://shop:<password>@db.example.com?tls=on                   a certificate from a public authority
database://shop:<password>@db.example.com?tls_ca=/etc/shop/ca.pem   one from an authority of your own
```

What the server does, and what it leaves to you:

- **Clients in the clear are refused, and told why.** The answer to
  their greeting is `AccessDenied`, "this server takes connections over
  TCP only under TLS". The greeting, with its password, has crossed the
  network by then: a refusal cannot take that back. Change a password
  that travelled in the clear over a network you do not trust.
- **Moving clients over.** `DATABASE_TLS=optional` serves both kinds
  of connection on the one port. Start the server so, turn TLS on in
  each client, then remove the setting. A server that never had the
  setting loses its clients in the clear the moment it is given a
  certificate, which is what the setting is for.
- **Renewing.** Replace the two files; the server reads them again
  within a second of the next connection, and says so in its log. Open
  connections are not disturbed. Write each file beside the old one
  and rename it into place, so that half a file is never read. While
  only one of the two has been replaced, or if the new files cannot be
  used, the server keeps the certificate it has and logs why:

  ```text
  database: the TLS certificate has changed and cannot be used, so the one before it is kept: ...
  ```

- **A server that cannot do as asked does not start**: one of the two
  files without the other, a key that is not the certificate's, a
  `DATABASE_TLS` with no certificate.
- **The Unix domain socket is not encrypted**, with or without a
  certificate: what goes through it does not leave the host.
- **The server's own commands** (`database ping`, `dump`, ..) need no
  setting of their own: with `DATABASE_TLS_CERT` in their environment,
  as it is in the server's container, they connect under TLS and accept
  that certificate and no other. The image's health check goes on
  working.
- **Clients are not asked for certificates.** A client proves itself
  with its password, as before.
- **Not checked by the server:** whether its certificate has expired,
  or is for the name clients use. Clients check both (all but one that
  was given the certificate itself, `tls_cert`), and a server with an
  expired certificate is one no client connects to. Watch the date.

An authority of your own and a certificate from it, with OpenSSL, for a
server that clients reach as `database` and `db.example.com`:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
  -subj "/CN=database authority" -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign" -keyout ca.key -out ca.pem
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=database" -keyout tls.key -out tls.csr
printf "basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:database,DNS:db.example.com\n" > tls.ext
openssl x509 -req -in tls.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 825 -extfile tls.ext -out tls.pem
```

`ca.pem` goes to the clients (`tls_ca=`), `tls.pem` and `tls.key` to the
server, and `ca.key` somewhere neither can read. A certificate that is
its own authority (`openssl req -x509` alone) is refused by the Rust
client as a server's certificate when it says it is an authority, which
is what that command makes: give the Rust client such a certificate
with `tls_cert=`, or make the two as above.

What TLS costs is measured in `PERFORMANCE.md`, "What TLS costs".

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

Without a certificate the protocol is not encrypted, and a database's
password crosses the network as it is: keep such a server on a private
network and do not publish the port beyond loopback. For anything else,
see "TLS": mount the certificate and its key into the container and
name them in `DATABASE_TLS_CERT` and `DATABASE_TLS_KEY`.

## A cluster

Several servers that share one archive, and a router in front of them.
It is a build of its own, as TLS is, and a server on its own has none
of it:

```sh
cargo build --release -p hoie-database --features cluster        # or tls,cluster
docker build --build-arg FEATURES=tls,cluster -t database:tls-cluster .
```

The image is also published, beside the other two: `database:latest-cluster`
and `database:<version>-cluster`, built with `tls,cluster,objects`. It is
the one image for a cluster's servers and its routers, whether they share
a directory or an object store ("In an object store"), and run without
`DATABASE_CLUSTER` it is a server on its own.

**A database is on one server at a time, or on none.** It has its one
writer, its log and its files, as on a single server, and nothing spans
two databases. What a cluster adds is that the server is not fixed:

- A database **nobody is using is on no server**. All of it is in the
  archive, and it costs no memory, no processor and no connection
  anywhere.
- The **first connection to it wakes it**: a server has it back, from
  the file it kept if it was the one that let it go, and otherwise
  from the archive, and serves it. The client waits for that and
  notices nothing else.
- After `DATABASE_IDLE_SECONDS` (300) without a request it **goes
  back** to the archive. Connections do not keep it: an application
  that holds a pool open and asks nothing lets its database sleep.
- A **server that stops lets go** of every database it has, and the
  others take them up as they are asked for. So servers are added and
  taken away at will, and a new image is rolled out without any
  database waiting for its server to come back.

What a cluster does **not** add is a second copy of a database that is
in use. Its newest commits are on the disk of the server that has it
until their log file reaches the archive, at most
`DATABASE_ARCHIVE_SECONDS` (60) later. "When a server dies", below, says
what follows from that. The parts of a sharded database are the
exception, in a cluster of three servers or more: their log is kept on
three ("Its log on three servers").

```text
database serve      with DATABASE_CLUSTER: a server of the cluster
database route      the router: the one address clients connect to
database where      every database of the cluster, and the server that has it
database attach <name> [--force]     have a database on this server
database detach <name>               let a database go from this server
```

| Variable | Default | |
|---|---|---|
| `DATABASE_CLUSTER` | (none) | the **catalog**: a directory every server and router of the cluster mounts, or a place in an object store ("In an object store"). Setting it makes a server one of the cluster |
| `DATABASE_ARCHIVE` | (required) | the archive, which the cluster's servers share: it is where every database is kept. A directory, or a place in an object store |
| `DATABASE_NODE` | (required) | this server's address as the routers and the other servers reach it, `host:port` |
| `DATABASE_IDLE_SECONDS` | `300` | how long a database may have no request before it goes back to the archive; `0`: never by itself. Not under 30: see "What an application sees" |
| `DATABASE_WARM_MB` | `1024` | how much of the databases it has let go a server keeps the files of, on its own volume, to have them back at once; `0`: none |
| `DATABASE_PAGES_MB` | `0` | how much of its databases' pages a server keeps on its own volume, of those the archive holds too: past that, the pages not read lately are let go, and read from the archive when next asked for (see "A database larger than its server"); `0`: all of them |
| `DATABASE_COLUMNS` | `on` | whether the columns that queries over a whole table read are kept a second time, apart from its rows (see "Tables that are analysed"); `off`: they are not, and what the archive holds of them is not read |
| `DATABASE_BALANCE_SECONDS` | `5` | how often a server counts the requests it answers, says so in the catalog, and gives some of its databases to the server that answers the fewest where it answers far more than the others ("Servers spread what they are asked by themselves"); `0`: never, and nothing is given to it for answering few |
| `DATABASE_COPIES` | `3` | on how many servers the log of each part of a sharded database is kept, where the cluster has three or more when the database is made: the server that has the part and two others ("Its log on three servers"). `1`: on its own only, as any database's. It is read by the server that makes the database, and holds for that database from then on |
| `DATABASE_SPLIT_MB` | `1024` | a shard of a sharded database that holds this much is split by itself ("Shards split and merged by themselves"); two that each hold a quarter of it, and commit a quarter of `DATABASE_SPLIT_COMMITS`, are merged. `0`: no shard is split for its size |
| `DATABASE_SPLIT_COMMITS` | `5000` | a shard that commits this many transactions a second is split by itself, as for `DATABASE_SPLIT_MB`. `0`: no shard is split for its commits; both `0`, none is split or merged by itself |
| `DATABASE_STEPS_MB` | `64` | the memory one query over a sharded database may hold on the server it is asked of for the queries inside it: the keys they are asked for and what each came to. One that would hold more is refused, and says so. Lower it on a server given little memory ("Memory") |
| `DATABASE_ZONE` | (none) | the zone this server is in: whatever its servers fail together with, a building, a rack, a cloud's zone. The three copies of a part's log go to three zones where the cluster has servers in three ("Its log on three servers") |
| `DATABASE_REPLACE_SECONDS` | `30` | how long a server that keeps a copy of a part's log goes without answering the part's server before another server is given the copy in its place; 1 to 86400 |

A server built without the feature and given `DATABASE_CLUSTER` does
not start, and says how it is built with.

### The shared directory

The archive and the catalog are on storage that every server and
router mounts and writes: a file system on the network. The catalog
holds one small record for each database (the server it is on, the
history in the archive that holds it, its password's hash) and a file
for each server, which says how many databases it has.

A record is never changed, only replaced by the next, and the next is
made by a hard link, which the file system refuses if another was
first. That is all the coordination there is: two servers cannot both
take a database, and two routers cannot place it differently. It asks
two things of the file system: that a hard link to a name that exists
fails, and that a file is seen by whoever lists its directory after it
was made. NFS (from version 3), CephFS and their like do both. A
bucket mounted as a file system (s3fs, gcsfuse) does neither, and must
not be used.

Nothing here expires and nothing is locked, so no clock and no timeout
decides who has a database. A server that dies in the middle of
anything leaves a record that says what it was doing, and finishes or
undoes it when it is back. Where another server may take a database
over by itself, as the parts of a sharded database may be ("Its log on
three servers"), a timeout decides when it asks to, and nothing more:
it has the database once it has written the next record, and of two
that try, one does.

### In an object store

A file system on the network is one more thing to run, and in most
places the least convenient one. A build with the `objects` feature
keeps the archive, the catalog, or both in an object store instead:
S3, or anything that speaks as it does. The servers and routers then
share nothing but the network.

```sh
cargo build --release -p hoie-database --features tls,cluster,objects

DATABASE_ARCHIVE=s3://my-bucket/archive
DATABASE_CLUSTER=s3://my-bucket/cluster
AWS_REGION=eu-west-1
AWS_ACCESS_KEY_ID=...
AWS_SECRET_ACCESS_KEY=...
```

| Variable | Default | |
|---|---|---|
| `DATABASE_ARCHIVE`, `DATABASE_CLUSTER` | | `s3://<bucket>/<prefix>` names a place in a bucket; anything else is a directory, as before. One may be a directory and the other not |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | (required) | the key requests are signed with. `AWS_SESSION_TOKEN` as well, for a temporary one |
| `AWS_REGION` | `us-east-1` | the bucket's region |
| `DATABASE_OBJECTS_ENDPOINT` | (Amazon's) | `http://host:port` or `https://host` of a store that is not Amazon's: MinIO, Ceph's gateway, R2, a cloud's S3-compatible endpoint |
| `DATABASE_OBJECTS_CA` | (the system's) | a file of the certificate authorities to trust for an `https` endpoint |

`https` needs the `tls` feature as well; without it only an `http`
endpoint is reached, which is for a store on the cluster's own network.
A build without `objects` given an `s3://` place does not start, and
says how it is built with.

The archive in a store is the archive: the same files under the same
names, and every command of "Restoring to a moment" works on it. A
single server with no cluster may keep its archive in one too.

The catalog asks one thing of the store that not every store does: a
write that is made only if the key is free (`If-None-Match: *` on a
`PUT`), of which one succeeds when several are made at once. Amazon's
S3 does it, and so do current versions of the stores named above. A
store that does not know the condition writes over what is there and
says it did, which would let two servers each have a database. So a
server or a router **tries the store before it uses it**, and does not
start on one that fails: it writes an object, asks to write it again
only if it is not there, and expects to be refused.

What is different from a directory:

- **Each step is a request, and costs what a request costs.** Waking a
  database from the archive is a few dozen requests, most of them made
  at once, and none of its pages but those its first request reads;
  from the file its server kept, 17 or 18; a connection to a database
  that is awake, 2. `docs/PERFORMANCE.md`, "In an object store", has
  the counts. With a store that answers in 20 ms, a database is back
  and answering in about a third of a second, from the archive at any
  size measured as from the file its server kept, where a directory has
  it back in ten milliseconds.
- **The key is the environment's, and is not renewed.** A temporary key
  that expires stops the archive until the server is started with
  another. Credentials that a platform hands out and renews by itself
  (an instance's role, a Kubernetes service account's) are not read.
- **The bucket's own rules still apply.** A lifecycle rule that removes
  objects by age removes parts of the archive without the server's
  knowing: the archive already lets go of what is older than
  `DATABASE_ARCHIVE_DAYS`, and nothing else should. One rule is worth
  having: abort incomplete multipart uploads after a day, for what a
  server killed in the middle of writing a base left behind.

### The router, and how a client connects

`database route` listens on `DATABASE_LISTEN` and needs only
`DATABASE_CLUSTER`. It reads the first bytes of each connection for the
database it is for, finds in the catalog the server that has it (or
gives it to the server with the fewest, if none has), connects there,
and from then on copies bytes each way.

- **In the clear**, the database is the one the greeting names. The
  URL is a single server's: `database://shop:<password>@<router>:5454`.
- **Under TLS**, the database is in the name the client asks the
  server to prove, which TLS sends before anything is encrypted:
  `db-<database>.<anything>`. The client names it with `tls_name`:

  ```text
  database://shop:<password>@database.shards.svc.cluster.local:5454?tls_ca=/etc/database/ca.pem&tls_name=db-shop.shards.svc.cluster.local
  ```

  The servers' certificate is for `*.<the rest of that name>`, so one
  certificate serves every database. The router **ends no TLS**: the
  client proves the server itself, through the router, and the router
  holds no key and reads no password and no row. A name that is not a
  database's (`database.shards...`, or none) is a connection for no
  database in particular, and goes to any server: that is how an
  administrator's connection reaches the cluster.

The three clients connect so as they are: none knows of a cluster. A
router keeps nothing of its own, so any number run side by side behind
one address, and one that dies takes its connections with it and
nothing else. What the name in a TLS connection decides is only where
it goes. What it may do there is decided by the greeting, at the
server, as ever.

**A database is not woken by whoever does not hold its password.** The
router gives it to a server without knowing who asks, which costs one
record in the catalog and nothing else. The server then checks the
greeting's password before it takes any other step: the database's own
against the hash in the catalog's record, and a role's against what
that role's password is known by, which the record holds too: it is
written there when a role is made, changed or dropped, and again when
the database goes to the archive. A greeting that fails is refused as
on any server, with nothing read from the archive and nothing kept for
it; one that holds, for a database another server has, is answered
`Unavailable` whether it is the owner's or a role's.

One case is narrower than it need be. If a server died between a
change of roles and the record of it, the record has the roles as they
were before: a connection as a role made or changed just then is
refused until a connection with the database's own password, or the
administrator's, has woken it. For a sharded database that server is the
one that has its first shard, and the record is put right when it starts
again, or as another takes that shard up.

### Administering it

Every command of a single server is run beside any server of the
cluster, or through the router with the administrator's password, and
means the cluster:

```sh
database create shop            # on the server asked; the name is taken for the whole cluster
database list                   # every database of the cluster
database where                  # and where each is
database drop shop              # on the server that has it, or from the archive if none has
database password shop
```

A server drops only what is its own. Asked to drop a database that was
taken from it by force, it answers which server has it, and stops
serving the copy it had.

`dump`, `check`, `stats`, `checkpoint`, `base` and the commands about
roles are about the databases the server asked has at that moment.
A `restore`, and a `recover --as`, enter what they make in the catalog,
and are refused a name the cluster already has. `database move`, from
a server on its own to a server of the cluster, is how a database is
brought in.

`database detach shop` lets a database go from the server that has it:
its connections are told `Unavailable` at their next request, connect
again, and it wakes on the server with the fewest. That is also how
one is moved off a busy server by hand. A dump of it that is under way
is not waited for and goes on, as of the moment it began; the server
then keeps no file of the database. No database is let go of as idle
while it is dumped, nor while the others of the same dump are.

**Servers spread what they are asked by themselves.** Every few seconds
(`DATABASE_BALANCE_SECONDS`, 5) a server counts the requests it
answers and says so in the catalog; the one that answers the most,
where that is a tenth more than the servers do on average, gives some
of its busiest databases to the one that answers the fewest: as many
as bring the two nearest that average, or, where each is asked too much
for that, the one that leaves the busier of the two the least busy. So a
few busy databases are spread too, however many servers there are. It
gives only what leaves the other asked at least a sixth less than it
was itself, so that databases whose load goes up and down a little are
not given back and forth, and two servers may stay that far apart. A
server added to a cluster at work is so given its share. A database that is
given refuses writes for tens of milliseconds as it changes servers,
and its clients connect again by themselves, as when one is detached
(`PERFORMANCE.md`, "A server added under load"). A server asked fewer
than two hundred requests a second gives nothing away and reads
nothing of the others. A server that has nothing it may give now (each
of its databases given to it within the minute, or about to be merged)
says so, and the next busiest gives in its place. `DATABASE_BALANCE_SECONDS=0` stops a server
from giving or being given anything for its load.

### A sharded database

A database larger or busier than one server holds is made of shards
(`SCALING.md`): its tables are split by a key over several databases
of the cluster, each with a writer of its own, on whichever servers
have them.

```sh
database create --shards 4 shop   # shop--0 to shop--3, and shop--order
```

The number is a power of two, from 1 to 1024. Each shard, and the order
its transactions across shards go through, is a database of the cluster
under a name no client can give, `<name>--<n>` and `<name>--order`,
with the database's password. Each is given to a server when it is
first asked for, by the rule that places any database, so the shards
are spread over the servers; from there each goes and comes as any
database does (`detach` moves one). `database where` shows the sharded
database with its count of shards and the version of its shard map, and
each part where it is; `database list` shows the sharded database once.
`database drop shop` drops every part and `database password shop`
gives each the password, wherever they are.

An application connects to `shop` through the router, as to any
database, and makes its tables saying how each is split
(`CLIENT.md`, "A sharded database"). Every server answers for it: the
router spreads its connections over them, and a server sends each
statement on to the shard it is for. A client that knows the shards
connects to them itself, by the names above, through the same router.

- **A write is run once.** If the connection between the server that
  was asked and a shard's server breaks while a write is on it, the
  write is not sent again: the client is answered `Connection`, which
  says that the outcome is not known, as when its own connection
  breaks. A query is sent again and answered.
- **A write on several shards goes through the order.** The server that
  was asked appends it to `shop--order`, carries it to each shard it
  touches, and tells each the outcome once all have answered. If that
  server dies on the way, another finishes the write, on every shard or
  on none: about a second after it stopped if somebody else waits for
  one of its rows, or ten seconds after it was appended if nobody does.
  While one waits for its outcome, the rows it read or wrote on a shard
  are set aside: reads see them as they were, and a write to one of them
  waits for the outcome, up to the time a writer waits for its turn, and
  is then refused with `LockTimeout`.
- **A query over shards that sleep wakes none of them.** A shard nobody
  used for `DATABASE_IDLE_SECONDS` goes to the archive as any database
  does. A query that reads every shard reads such a shard where it
  lies, from its pages in the archive, without giving it to a server:
  its record in the catalog stays as it was, and so does what each
  server holds. In an object store each page it reads is a request of
  the store, as the first read of it on a server would be. A shard read
  so again within `DATABASE_IDLE_SECONDS` is taken up, as a shard in use
  is. A server reads eight shards so at once, each with a megabyte of
  its pages in memory while it runs.
- **Each shard at its newest commit, or all at one moment.** A query
  on its own over several shards reads each at its newest commit, and
  may find a write across shards on one and not yet on another. A batch
  of queries finds every shard at one place in the order: each such
  batch is one more commit of `shop--order`, and writes nothing on the
  shards and holds up no write.
- **`database stats`** has a line for each shard the server has, before
  what it says of the shard as a database: `shard 2 of shop--2: version
  3 of the map, the order run to 5120, 0 transactions across shards
  waiting for their outcome`. A count that stays above zero while
  nothing is written is a shard, or the order, that cannot be reached.
- **What it keeps in memory.** A transaction across shards that a
  client has sealed and not yet committed is kept by its shard's
  server for a minute, 64 MiB of them at most; past either, the commit
  is answered `Conflict` and run again. A transaction waiting for its
  outcome keeps what it would write in the shard's log and in memory
  until then; once it has committed, what its statements answered is
  kept with its outcome until a later entry on the shard says every
  shard has it.
- **When a server dies**, its shards are taken over by the servers
  that keep their log ("Its log on three servers"), or wait for it as
  any database does where none keeps it ("When a server dies"). Until
  then a transaction across shards that touches one of them waits too,
  and so do writes to the rows it set aside on the other shards;
  everything else on the other shards goes on.
- **One release.** The servers of a cluster that has a sharded
  database run the same release: what they ask one another about a
  transaction across shards (`PROTOCOL.md`, "Between the servers of a
  cluster") is read only by servers and is not held to older ones.
  Upgrade them together, or detach the sharded databases' parts first.
- **Backup.** Each part is dumped, archived and restored as a database
  (`database dump shop--0`). Parts restored to a moment one by one are
  not promised to agree on a transaction that was across them at that
  moment: restoring a sharded database as a whole is not built.

**Shards split and merged by themselves.** At each look
(`DATABASE_BALANCE_SECONDS`) a server says in the catalog how many
bytes each shard it has holds and how many transactions a second it
commits. Where a shard has been past `DATABASE_SPLIT_MB` or
`DATABASE_SPLIT_COMMITS` at two looks in a row, a shard of its database
is split: the next in the order `database shard` splits them in, which
under a load the key's hash spreads is the busiest, and only if the
hot shard is one of the fewest bits (a shard hot for a few keys is not
split for them, since a split would not spread them). The servers
added to the cluster are then given shards by placement as any shard
is. Two shards are merged into one, the last of the database and the
one it was split from, once both hold a quarter of `DATABASE_SPLIT_MB`
or less and commit a quarter of `DATABASE_SPLIT_COMMITS` or less, the
last for twelve looks in a row, and no sooner than a minute after the
server saw the database's map change (a split, a merge, or its first
look at the database); where they are on two servers, the last is given
to the other's first. Two shards that are to be merged, quiet, are not
moved by placement meanwhile. `database where` shows the count of
shards and the map's version as they change, and each server's log
says each split and merge:

```text
database: cluster: "shop--1" is split, as "shop--1" holds 41 MB and commits 6120 a second
database: cluster: "shop--3" is merged into "shop--1", both holding and committing little
```

- **Writes wait** for a split, or a merge, as long as for a split asked
  by `database shard` (`PERFORMANCE.md`, "Shards split and merged by
  themselves"). A merge copies the rows of the last shard, which is
  merged only small; a split copies none.
- **A client keeps working**: one whose map is from before a merge and
  asks for the shard that is gone is answered `WrongShard` by whichever
  server it reaches, reads the map again, and goes on. A transaction it
  had begun there is answered `Conflict`, and run again.
- **Not while the tables change**: a change to the tables during a merge
  stops it, and it is made at a later look; and not while a transaction
  across shards that touched either shard is in the order.

**A shard moves by its log.** A shard whose log is on three servers
(`DATABASE_COPIES`) is given to another server by its log rather than
through the archive: that server is made one that keeps the log, if it
is not, while the shard answers; then the shard is held while that
server is sent the last commits, and the record gives it the shard,
the old server keeping its log in its place. The log says so:

```text
database: cluster: the log of "shop--0" is kept on 10.0.0.7:5432 in place of 10.0.0.6:5432
database: cluster: "shop--0" is handed to 10.0.0.7:5432 by its log
```

With the archive in an object store a move by the log refuses writes
for under a second where one through the archive took over one
(`PERFORMANCE.md`, "A move by the log"). One that cannot be made so (the
other server did not have the last commits within two seconds, or the
record changed) is made through the archive, and the log says why.

### Its log on three servers

In a cluster that has three servers or more when a sharded database is
made, the log of each of its parts, the shards and the order, is kept
on three of them: the server that has the part, its **primary**, and
two **followers**. `database where` names them:

```text
shop--0	10.0.0.4:5432, its log also on 10.0.0.5:5432 and 10.0.0.6:5432
```

- **A commit is answered once it is on two of the three**: the
  primary's own disk, and one follower's. So a server that is lost,
  disk and all, takes no answered commit with it. A commit waits for
  the slower of its own sync and one trip to a follower and that
  follower's sync; commits that wait together share the trip as they
  share the sync. `PERFORMANCE.md`, "What a cluster costs", has what
  that came to.
- **A follower keeps the log and nothing else**: under
  `<data>/followed/<name>/`, the log files since the archive last took
  the part's pages (a checkpoint's worth, a few megabytes), and no
  data file. The primary tells it when older files are needed no more.
  `database where` goes on naming a follower that is down: it has
  what it had, and is sent the rest when it is back.
- **When the primary is not heard from** for three seconds, a follower
  asks the other copies to let it have the part. With the word of one
  of them it has the longer of the two logs, writes itself into the
  cluster's record as the part's server, and takes the part up from
  the archive's pages and that log. While it does, which takes a
  second or several, a connection to the part waits and is answered
  from nothing the server has so far, and the other follower, which
  hears from no primary either, is told the part is being taken up and
  leaves it be. No answered commit is missing from it, and nobody has
  acted. A part took writes again 3.1 to 3.9
  seconds after its server was killed (`PERFORMANCE.md`, "What a
  cluster costs"). A client sees its connection to that part fail, or
  `Unavailable`, and connects again as after any move.
- **The server that was lost, when it is back**, finds its parts given
  to others. It serves none of them, hands what it has of each to the
  archive under the history it had it as, as after a takeover by force
  ("When a server dies"), and is a follower again of whatever names it
  one. What that history holds beyond the part as it is now was never
  answered to anybody.
- **A primary that is only cut off** from its followers answers no
  commit while it is: every commit waits for a follower. A read it
  answers meanwhile is of the part as it was when it was cut off. When
  it reaches a follower again and another server has the part, it
  stops serving it, to every connection, and hands what it has to the
  archive as a server that was lost does when it is back. If a commit
  was waiting there, the commit is answered as failed, and the log
  says that the copy is handed over when the server next starts: until
  then the server has the files, and answers nobody from them.
- **Three seconds** is how long a follower waits; it is not a setting.
  A follower that has only lost its own way to the primary gets no
  word from the other copy, which still hears the primary, and takes
  nothing over.
- **A follower that does not answer for `DATABASE_REPLACE_SECONDS`**
  (30) is replaced, with nobody acting. The part's server chooses
  another that takes a connection and keeps no copy of the part yet,
  and sends it the log from the oldest file it has: the log since the
  archive last took the part's pages, a few megabytes, since the pages
  are in the archive. Meanwhile a commit waits for one of the old two
  and one of the new two, which with one follower gone is the one that
  is left. Once the new one has everything that was answered before
  it began, the part's record names it in place of the old one, and
  the server logs `the log of "shop--0" is kept on <new> in place of
  <old>`. In a test with five servers and the database written to all
  the while, every part was on three servers again 5.6 to 6.5 seconds
  after a follower was killed and its volume removed, at
  `DATABASE_REPLACE_SECONDS=2` (`PERFORMANCE.md`, "When a server is
  lost for good"). A server
  that stops in good order is replaced the same way if it stays away
  that long; one that comes back after it was replaced finds that no
  record names it a follower, and removes its copy. In a cluster of
  three servers there is nobody to give the copy to, and the part goes
  on with two, as before.
- **With one of the three gone**, until it is replaced, commits go on
  with the two that are left, and wait for both of them. **A second
  loss after the replacement** still leaves a majority: two of the
  three, one of them the new follower, which takes the part over with
  every answered commit as above if the second loss was the primary.
- **A primary whose two followers are both lost** replaces both. It
  answers nothing until the new ones have its whole log and the record
  names them, and loses nothing: every commit it answered is on its
  own disk.
- **A follower left alone**, its primary and the other follower lost
  together, is not used by itself: writes to the part wait until one
  of the two is back, however long that is, because the one copy may
  lack a commit that the two lost ones held. If they are lost for good,
  an operator says so with `database last-copy`. Run as `database
  where` is (it reads `DATABASE_CLUSTER`), it looks at each part of the
  database it is given, or at the one part, and says for each what
  taking it up from that one copy would lose:

  ```text
  $ database last-copy shop
  shop--0: of the servers that keep its log (10.0.0.4:5432, 10.0.0.5:5432, 10.0.0.6:5432), only 10.0.0.6:5432 takes a connection. Taken up from 10.0.0.6:5432's copy alone, it keeps every commit that copy has, and loses any that was answered once 10.0.0.4:5432 and 10.0.0.5:5432 had it and 10.0.0.6:5432 did not yet. If 10.0.0.4:5432 or 10.0.0.5:5432 is not lost but only cut off from here, what it answered meanwhile is lost too, and it serves the part no more once it hears of this.
  shop--1: 3 of the servers that keep its log take a connection (...): it is taken over, or its lost copy given to another server, with nobody acting
  Nothing was changed. Run again with --yes to take each such part up from its last copy.
  ```

  With `--yes` it writes into each such part's record that its one
  copy may be taken up alone, and that follower takes the part over
  within a few seconds, choosing two other servers to keep its log.
  What it writes is said of that record only: if the part's record
  changes first, nothing is taken. Where no server that kept the log
  takes a connection, it says so and changes nothing; `database
  attach --force` then takes the part as the archive has it. Nothing
  here happens by itself.
- **Zones.** Each server says its zone (`DATABASE_ZONE`) in its file in
  the catalog. The followers of a part are chosen in zones that none of
  its copies is in yet, where there are such servers, so with servers
  in three zones every part's three copies are in three, and the loss
  of a zone leaves each part a majority. A part whose copies share a
  zone while a server of a zone they are not in is there, as when the
  third zone's servers come after the database was made, gives the
  copy to that server as a lost one is given, within half a minute; not
  if that server takes no connection, as when the only server of a zone
  was lost and is still listed: the copy then stays where it is.
  With fewer than three zones the copies are on three servers in as
  many zones as there are. A server that says no zone does not look
  again every half minute.

What is not built: a database that is not sharded has no followers,
and neither has a sharded database made while the cluster had fewer
than three servers, or by a server told `DATABASE_COPIES=1`. The servers send
one another the logs as they ask one another anything: as the
administrator, under TLS where the cluster has a certificate.

### A database larger than its server

A server of a cluster writes the pages of each checkpoint to the
archive as a **layer**, beside the log. From then on a page that has
not changed since is in two places, and the copy on the server's
volume is only there to be read fast.

- **A database is taken up without being copied.** A server that is
  asked for a database another one let go reads the names of its
  layers and their indexes, and no page. The first request reads the
  pages on its way from the archive, and every page after that is read
  once and kept. What that costs is in `PERFORMANCE.md` ("What a
  cluster costs"): it does not grow with the database. Give
  `connect_timeout` room for a store that is slow to answer, not for
  the database's size.
- **`DATABASE_PAGES_MB` bounds what a server keeps.** With it set, a
  server whose databases hold more pages than that lets go of the ones
  it has not read lately, of those the archive holds, and reads them
  again when they are asked for. So a database may be larger than the
  volume of the server that has it, and a volume is sized for what is
  read often, not for all that is stored. Pages changed since the last
  checkpoint are always kept, so leave room for them above the
  setting: what one checkpoint writes, which a busy database makes
  every 8 MiB of log.
- **A database that moves is a new history.** It names the one it
  carries on, and reads that one's pages until it has a base of its
  own, which it writes when a base is next due
  (`DATABASE_ARCHIVE_DAYS`); the older history is then marked as ended
  and goes when it is as old as the archive keeps. `database archive`
  lists each. Removing a history by hand that another still carries on
  loses that one's pages.
- **If the archive cannot be written**, checkpoints are made on the
  server's volume as always and their pages wait ("When the archive
  cannot be written"). A server that stops while they wait, and has a
  data file with pages missing, reads its pages again from what the
  archive does hold and applies its own log since: it says so when it
  starts, loses nothing, and is slower until its pages are back.
- **`database stats`** says of each such database how many of its
  pages are on the server, how many were read from the archive and how
  many were let go, since it was opened.
- **What the archive takes.** A layer's pages are packed, and a
  database's layers are written again as one, each page once, when
  they hold more than one and a half times its pages. Its log files
  are packed too. So the archive holds a database's pages one and a
  half times over at the most, at about 0.6 of their bytes, and its
  log at about three quarters (`PERFORMANCE.md`, "A sharded database
  on three servers", has a run). The data file on a server's volume
  is not packed.

A database that was restored from the archive whole (`database
recover`, `attach --force`, or a history whose server died with
commits the archive has only in its log) is copied as before.

### Tables that are analysed

A query that counts or adds up a table is read by columns once the
table has been asked twice: the server keeps the columns such queries
read a second time, apart from the rows, and gives them to the archive.
It does so by itself, on a thread that runs behind the ones that answer
requests, and only for tables that are read so (`DESIGN.md`, "Columns
kept apart"). What to know of it:

- **They take room**: on the server's volume about a tenth of the
  table for a handful of numbers of a wide row, a fifth for all the
  columns that can be kept, and up to twice that where the table is
  written all over; in the archive somewhat less. The room on the volume
  is in a file without a name, which `ls` and `du` do not show and `df`
  does: it goes when the server stops. `DATABASE_PAGES_MB` counts it,
  and gives columns a quarter at most.
- **`database stats`** says of each database that has any how many rows
  are read by columns, and the bytes of them on the server and in the
  archive.
- **A table written all over between two queries** is mostly read as
  rows, as fast as without. One that is appended to, or whose older
  rows are left alone, is read by columns but for its newest rows.
- **Nothing depends on them.** A volume that is full, or an archive
  that refuses, leaves the rows to be read, and the server says so once.
  Where the volume has little room left, bound them with
  `DATABASE_PAGES_MB`, or turn them off: `DATABASE_COLUMNS=off`.

### What an application sees

- **A database that was asleep** is woken by its first connection,
  which waits for it: a few milliseconds whatever its size, on the
  server that let it go and kept its file and on any other, measured
  here at 4 to 11 ms from a megabyte to five gigabytes (`PERFORMANCE.md`,
  "What a cluster costs"). On another server its pages are then read
  from the archive as they are asked for, so its first requests there
  are slower than its later ones ("A database larger than its
  server"). The router asks the server that kept it first. A database
  whose log holds commits after the archive's newest pages, as a
  server that was killed leaves it, is still restored whole when it is
  taken by force, in proportion to its size: give `connect_timeout`
  room for that where it may happen.
- **A database that goes to sleep closes its connections.** The three
  clients try a connection that has sat idle before they use it (after
  20 seconds, in each), find it closed and open another, which wakes
  the database: the application sees a slower request and no error.
  That is why `DATABASE_IDLE_SECONDS` should not be set under 30: a
  connection idle for less than its client's check is used as it is,
  and that one request fails with `Connection`.
- **A database let go while it was in use** (its server stopped, or
  `detach`): a request under way is answered; then its connections
  are closed, or answered `Unavailable`, and the three clients open
  new ones by themselves, which find or wake it elsewhere. A request
  that failed so was not carried out, unless it failed with
  `Connection` after it was sent, which says nothing either way, as
  on one server. Nothing that was acknowledged is lost: a database is
  handed to the archive whole, and takes no write while it is.
- **A server that died**: connections fail until it is back (below).

### When a server dies

- **Stopped in good order** (`SIGTERM`: a new image, a scaling down, a
  drained node): it lets its databases go and the others take them up.
  Nothing waits for it and nothing is left on its volume.
- **Killed, or its node lost**: its databases stay its own. Their
  newest commits are on its volume and nowhere else, so no other
  server takes them. When the server is back on its volume it replays
  its log and has every commit it acknowledged. Until then its
  databases cannot be reached: the router answers that their server
  does not answer. The other servers and their databases are not
  touched.
- **Gone for good**, with its volume: an administrator gives its
  databases to another server, each as the archive has it.

  ```sh
  database attach shop --force
  ```

  What the lost server committed in its last `DATABASE_ARCHIVE_SECONDS`
  is not in it, and the server logs that it was taken by force. This
  is never done by itself.
- **Back after its databases were taken by force**: it does not serve
  the copies it has. It hands each to the archive, as a history of its
  own with every commit that server made, removes its files, and says
  in its log under which name it is to be had
  (`database recover <history> --as <name>`). So a forced takeover
  that turns out to have been hasty has lost nothing: both lines of
  the database exist, and a person decides between them.

Nothing here should be read as high availability. A database that
must stay up through the loss of the server that has it needs a second
copy kept current, which only the parts of a sharded database have
("Its log on three servers"): for them, and for them only, none of the
above is how a killed server is answered.

### On Kubernetes

`deploy/kubernetes/database.yaml` is a cluster: a claim for the shared
volume, the routers behind a Service, the servers as a StatefulSet
with a small volume each, and an autoscaler for their number.

`deploy/kubernetes/objects/` is the same cluster with the archive and
the catalog in an object store: no shared volume, and so no storage
class that many nodes can write, which is the part of the first that a
cluster most often lacks. It takes the bucket and the key from a
ConfigMap and a Secret it names, and an image built with
`FEATURES=tls,cluster,objects`:

```sh
kubectl create secret generic database-objects \
  --from-literal=AWS_ACCESS_KEY_ID=... --from-literal=AWS_SECRET_ACCESS_KEY=...
kubectl apply -k deploy/kubernetes/objects
```

```sh
docker build --build-arg FEATURES=tls,cluster -t registry.example.com/database:tls-cluster .
docker push registry.example.com/database:tls-cluster

# A certificate for every database's name in the namespace, from an
# authority of your own ("TLS"):
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=database" -keyout tls.key -out tls.csr
printf "basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:*.shards.svc.cluster.local\n" > tls.ext
openssl x509 -req -in tls.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 825 -extfile tls.ext -out tls.pem

kubectl create namespace shards
kubectl -n shards create secret tls database-tls --cert=tls.pem --key=tls.key
kubectl -n shards create secret generic database-admin \
  --from-literal=password="$(head -c 32 /dev/urandom | base64 | tr -d '/+=')"
kubectl -n shards apply -f deploy/kubernetes/database.yaml

kubectl -n shards exec -i database-0 -c database -- sh -c \
  'IFS= read -r DATABASE_PASSWORD && export DATABASE_PASSWORD && database create shop' <<< "$SHOP_PASSWORD"
```

An application in the cluster then connects with

```text
database://shop:<password>@database.shards.svc.cluster.local:5454?tls_ca=/etc/database/ca.pem&tls_name=db-shop.shards.svc.cluster.local
```

in any of the three clients (the Rust one with its `tls` feature).
What the manifest decides, and what it leaves to you:

- **The shared volume must be `ReadWriteMany`**, of a class that is a
  real file system ("The shared directory"). The manifest names none:
  set `storageClassName` on the `database-shared` claim. It holds
  every database of the cluster and their history, so it is the thing
  to size, to back up and to keep.
- **Each server's own volume** holds the databases it has at the
  moment, and up to `DATABASE_WARM_MB` of those it let go, kept to be
  had back at once. It matters when a server is killed: what it had
  not yet handed to the archive is there. Size it for the databases
  one server may have awake at once, plus what it keeps.
- **Servers** start at two and are scaled between one and eight by
  processor use. Take the autoscaler out to set the number yourself
  (`kubectl scale statefulset database`). Scaling down stops the
  highest-numbered server, which lets its databases go first.
- **Routers** are two, and stateless.
- **TLS, and nothing in the clear**, at the servers. The routers pass
  it through.
- **A minute's grace becomes two** for a server that stops: it hands
  every database it has to the archive, a checkpoint each.
- **Not set here:** a NetworkPolicy; the storage classes; a way for
  clients outside the cluster to reach the router (a LoadBalancer or
  an Ingress that passes TCP through, with a DNS name under which
  `db-<name>` resolves or is given as `tls_name`).

**Backup** is the shared volume: it holds every database, awake or
asleep, up to the last log file handed over, and `database recover`
restores any of them to any moment the archive keeps ("Restoring to a
moment"), run beside any server. `database dump` on a server writes
the databases that server has at that moment, so for a dump of the
whole cluster dump each server, or attach what is asleep first.

### What of this was run, and where

- **Against real servers and a real router**, by the tests
  (`README.md` lists them): a database let go when it has had no
  request, with its client still connected, and woken by a
  connection, in the clear and under TLS; not woken by a wrong
  password; had back from the file its server kept, and from the
  archive when another server had it since; databases spread over servers; two servers asked for one
  database at once, and two creating one name at once; writers that
  carry on through servers stopping under them, with every
  acknowledged commit accounted for; a server killed, back, taken from
  by force, and back again; the commands; the catalog's records under
  contention.
- **On one machine's file system.** The shared directory in those
  tests is a local directory. That a network file system keeps the two
  promises the catalog needs is taken from its documentation and was
  not seen. Before trusting a cluster on one, run the tests' own
  check on it: sixteen processes linking the same name, of which one
  must succeed (`cargo test -p hoie-database --features cluster
  a_record_is_replaced`, with `TMPDIR` on the mount).
- **In an object store**, by the same tests built with `objects`,
  which then keep the archive and the catalog in one: all of the
  above, and the archive of a single server. Against a stand-in for a
  store that the tests run in their own process, which can be made to
  fail as a store does (busy, an answer lost after the write was made,
  no knowledge of conditions); and against an emulator of S3 that is
  somebody else's (moto 5), on this machine and by the continuous
  build, told to check every request's signature against a key it
  made: it takes the tests' requests and refuses the same signed with
  another key. The signatures are also checked against the four the
  interface's documentation works out by hand. **Not against Amazon's
  S3**, nor against a store built to be one (MinIO no longer publishes
  an image to run), and not over `https`: no account and no network to
  one from where this was written. The times of "In an
  object store" are counts of requests for that reason, not seconds.
- **Against the Kubernetes 1.34 schemas**: `database.yaml` is valid.
- **Not on a Kubernetes cluster.** The manifests have not been applied
  to one: where this was written, a cluster's node could not start a
  container. That a pod returns to its volume, that the autoscaler
  scales a StatefulSet as written, that a `ReadWriteMany` claim binds
  and is writable by the user the pods run as, is taken from
  Kubernetes' documentation.

## From one process to a sharded database

An application can begin with its database in its own process and end
with it sharded over a cluster, with no dump at any step: each step
keeps the data where it is. Measured on one machine, with a writer of
single-row inserts at each step (`PERFORMANCE.md`, "Growing in place").

**1. In the application's process.** `Embedded::open("./data")`, or the
packages in `bindings/` for Node and Python, holds the directory
(`DESIGN.md`, "In the application's own process").

**2. A server.** One process has a directory at a time: the application
lets go of it, and a server is started on it. The application connects
to the server with the client it used, by the address in place of the
directory. Its databases are as it left them, each with the password it
was made with (`database password <name>` sets another).

```sh
DATABASE_DATA=./data DATABASE_ADMIN_PASSWORD=... database serve
```

**3. A server of a cluster.** The server is stopped and started again
on the same directory, built with the `cluster` feature and given the
cluster's settings ("A cluster"). Each of its databases is entered in
the catalog as its own: none is dumped, restored or copied before it is
served. Its first checkpoint gives the archive every page while the
server answers, and from then on its data file is the cache of the
archive's pages that a server of a cluster keeps. Writes wait only for
the restart: no write was answered for 13 to 14 ms at 10 MB and 26 to
27 ms at 1 GB, and 19 to 32 ms where the server was killed as it handed
the archive its pages and started again. A database whose name the cluster has, or had, is
not served: it goes to the archive whole, under its own history, which
the server's log names, and `database recover <history> --as <name>`
has it back under another name. More servers join with empty
directories, a router is started (`database route`), and applications
connect through the router; one that kept the server's address is still
answered there.

```sh
DATABASE_DATA=./data DATABASE_ADMIN_PASSWORD=... \
DATABASE_CLUSTER=/mnt/cluster DATABASE_ARCHIVE=/mnt/archive \
DATABASE_NODE=10.0.0.1:5454 database serve
```

**4. A sharded database.** A database of the cluster is made sharded
where it is, under its name and at its address, by naming each of its
tables with the columns it is split by (the first of its primary key)
or as a reference table, whole on every shard:

```sh
database shard --shards 4 --key accounts=id --key orders=customer --reference items shop
```

A table that breaks a rule of a sharded database is refused by name,
with nothing changed: a table left out, a key that is not the first
columns of its primary key, a unique index that does not begin with
the key, a foreign key to a table split another way, a reference table
with an `auto_increment` column ("A sharded database", and `SCALING.md`,
section 1). Otherwise the database becomes one of one shard, `shop--0`,
made from the archive's pages of a checkpoint, with no page copied;
then its shards are split one at a time until there are four
(`SCALING.md`, section 7). Writes wait only while each is handed over:
no write was answered for at most 103 to 134 ms at 10 MB and 103 to 221
ms at 1 GB, which was made of four shards in 30 s. Asked again after a server was killed in the middle, it
carries on from where the database is; asked again with more shards,
`database shard --shards 8 shop`, it splits on.

**What stays one-way.** A sharded database does not become one that is
not, nor are its shards merged: its rows are read out into a new
database. A server of a cluster does not become a server on its own
with its directory as it is: stopped, it hands its databases to the
archive, and a server on its own started on its directory has none of
them. A database leaves the cluster by `database recover <name>` on a
server on its own whose `DATABASE_ARCHIVE` is the cluster's, built with
the `cluster` feature, which restores every page of it, or by a dump.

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

From another host, to a server that serves TLS (see "TLS"), `&tls=on` or
`&tls_ca=<file>` goes after it: the role's password is otherwise sent in
the clear, as the database's own would be.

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

When very many clients connect at the same moment, as when all of an
application's processes start again, those the server has not come to yet
wait in the system's queue. It holds `net.core.somaxconn` connections
(4,096 on Linux unless it is set, and a container has a setting of its
own: `sysctls` in its Compose file). One that finds it full is not
refused, but tries again after a second.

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

## Moving a database to another server

```sh
database move shop --to db2.example.com
```

run beside the server that has `shop`, moves it to the server at
`db2.example.com`: its tables, rows, counters, roles and password. When
the command returns, the other server has the database and this one
does not. It is for two servers that share nothing, and how a database
is brought into a cluster; within a cluster a database changes servers
through the archive they share ("A cluster"). The command is in a
build with the `cluster` feature, and both servers must be such
builds.

- **The database takes no writes while it is moved.** From the first
  moment of the move, every write to it is answered `Unavailable`, "is
  being moved to another server", and reads go on. It is then dumped as
  it stands and restored at the other server, and dropped here only
  once the other server has all of it. So every commit this server
  acknowledged is at the other one, and none was acknowledged in
  between: nothing is copied while it changes, and there is nothing to
  catch up on. How long writes are refused is how long a dump and a
  restore of the database take.
- **A writer that is in the middle of a transaction is waited for**, as
  long as a write would wait for it (30 seconds). If it does not end by
  then, the move fails with `LockTimeout`, having changed nothing.
- **A move that fails before the other server has been sent the end of
  the restore leaves everything as it was.** The database is here,
  taking writes again, and the other server has nothing of it:
  a restore changes nothing unless it has the whole dump and has been
  told it is the end. That covers a destination that has a database of
  that name already (it is never replaced), one that cannot be reached,
  a connection lost half way, and this server or the command killed
  before the other server has been sent the end of the restore: what
  holds the database is the command's connection, and the server lets
  go when that closes.
- **The cases to look at by hand** come after that, at the last steps.
  The connection to this server lost as it is asked to drop the
  database: the command cannot tell whether it did, says so, and
  removes nothing. The command or this server killed, or the connection
  to the other server lost, once the other has been sent the end of
  the restore: the other may have put the database in place, and this
  server still has it. `database list` on both answers each: if `shop`
  is gone from here, the move is done. If it is on both, the copy here
  takes writes again and is the one to keep: drop the other.
- **Clients are not moved.** A connection that was open to the database
  here is answered `Unavailable` at its next request, and the three
  clients then open a new one, to the host they were given. Point that
  host at the other server (a name in DNS) once the command has
  returned. Until then this server refuses them with
  `AccessDenied`, as it does for any database it does not have.
- **The other server is reached as this one is**: on the port of
  `DATABASE_LISTEN` unless `--to` names one, with
  `DATABASE_ADMIN_PASSWORD` (or `DATABASE_TO_ADMIN_PASSWORD`, where the
  two servers' differ), and, where `DATABASE_TLS_CERT` is set, under
  TLS, taking for the other server whoever shows exactly that
  certificate. Two servers that hand each other databases share one
  certificate. The Unix domain socket is used for this server only.
- **With an archive**, this server hands the database's log to its
  archive before it drops it, as for any drop: the database as it was
  here stays restorable from this server's archive for as long as the
  archive keeps it. At the other server it begins a history of its own.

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
  makes restores shorter, and lets what is older be removed. Every page
  of a base is checked as it is copied, and a data file with a damaged
  page gets none (see "When the data file is damaged").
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
loses the commits of that last interval from the archive too. Closing
that gap would take a standby, which this server does not have
(`REQUIREMENTS.md`, "What is left out").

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
- a base that is damaged, or that was taken of a damaged data file
  by a build that did not yet check (it is named, with the page: remove
  that base from the archive, and the base before it and the log since
  restore the same moment), or a log file on the way that is missing,
  damaged, or does not end where the next one says it ended;
- a database of the target's name that exists, without `--replace`;
- a server started without `DATABASE_ARCHIVE`.

### Checking the archive

`database archive` reads every base and every log file of every history
(or of the one named), verifies each base's checksum and the checksum
of every page its checkpoint uses, each log record's checksum, and that
each log file ends where the next says it ended, and prints what each
history holds:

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

### When the data file is damaged

A base is a copy of the data file, and the server checks every page the
file's checkpoint uses as it copies. A page that is not the one that
was written (a flipped bit, a page the disk gave back from another
time and that no longer checks) stops the base:

```text
database: archive: the data file of database "shop" is damaged, and no base is taken of it: page 30 fails its checksum. Nothing the archive holds of shop.5f0c…e1 is removed while that is so: a base from before the damage, with the log since, restores the database (`database recover`)
```

`database base` fails with the same words, and `database stats` shows
them for as long as it is so. Nothing else is refused: commits go on,
and the log goes to the archive as ever. What changes is that **the
archive stops letting go of what is old**. A base that could not be
taken stands in for nothing, and the bases and log files the archive
holds are then the only whole copy of the database there is. They are
enough: the log says what was committed, row by row, so a base from
before the damage and the log since make the damaged page again.

```sh
database check                          # which page, of which database
database recover shop --replace         # the database, whole, to its last archived commit
```

`recover --replace` gives the database as of the archive's end, which is
behind the running server by what "How far behind the archive is" says:
run `database checkpoint` first, which hands the archive the log up to
that moment and does not need the damaged page. The server looks at the
file again when a base is next asked for, and by itself once an hour:
a damaged page that the database has since written anew (every write
makes its pages anew) is no longer part of it.

Postgres does the same when its data checksums are on (the default from
version 18): `pg_basebackup` stops with `checksum verification failed`.
`DURABILITY.md` has both, run side by side.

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
  the files of a stopped server. Asked of the whole server, it passes
  over a database that is dropped or let go of meanwhile, and one that
  cannot be written is the answer once every other has its checkpoint.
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
  In a build with `cluster` it also has every query that counts or
  groups read its rows as values, one at a time and on one core, where
  the server would read them where they lie, on every core
  (`DESIGN.md`, "Counting and grouping a whole table"). What differs
  is a query over a whole table taking twenty times as long on one
  core, and that again for each core the server has; and, of the
  answer, the last bits of a sum of floats over a table large enough
  to be read on several cores, which the server adds up part by part
  and this adds up row by row.
- **A query that adds up a large table takes every core** for as long
  as it runs, in a build with `cluster`: some tens of milliseconds for
  a million rows on four cores. The threads it makes for that end with
  it, and on Linux run at a lower priority than the threads that
  answer requests, which the system then serves first. There is no
  setting for how many: a server that must not give such a query its
  cores is started with `DATABASE_PLAN=off`, or is given fewer cores.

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
- **A request that panics inside a commit or a checkpoint** stops that
  database as a disk error there does: it answers `Unavailable` to
  every write until the server is restarted, reads go on, and the other
  databases are not touched. The server says so once:

  ```text
  database: "shop": a panic inside a commit: the database takes no more writes until the server is restarted, and then holds every commit that was acknowledged
  ```

  A panic is a bug in the server, or in what it runs on, and should be
  reported; what this buys is that the bug costs a restart and no
  commit. The files are what was written to them, and the restart
  decides from them what was committed.
- **A damaged copy of a data file's header.** The file begins with two
  copies of the page that says which checkpoint it is at, and between
  checkpoints both say the same. A start that finds one that does not
  check starts from the other, writes the damaged one again, and says
  so:

  ```text
  database: "shop": the first copy of the data file's header did not check and was written again from the other: a stop in the middle of a checkpoint leaves it so, and so does a damaged disk (`database check` reads every page). If a build from before both copies were written alike last checkpointed this file, the other copy may be an older checkpoint than the one that was damaged: compare the database with its archive or a dump
  ```

  Nothing is lost by it in a file this build has checkpointed or
  started on before. It is a reason to run `database check`: a disk
  that damaged that page may have damaged others. The line's second
  sentence is for the one start it cannot vouch for: the first with
  this build, of a file whose other copy an earlier build left at the
  checkpoint before. If that is this start, look at the database before
  it is written to. After it, the two copies are alike.
- **A log that ends in something that is not a record.** After a power
  cut the log's last write may be torn, and a start drops the torn
  tail: nobody was told of those commits. It says what it dropped:

  ```text
  database: "shop": log file 12 ends at byte 20931 with something that is not a whole record, and the 44605 bytes after that, 312 of them written to, are taken for the tail a stop tore: no commit in them was acknowledged, unless the disk has damaged a record since it was synced
  ```

  A few hundred bytes written beyond the end is a torn commit or two.
  Many kilobytes are commits that were whole, behind a record the disk
  has damaged since: they were acknowledged, and they are gone from the
  database, as they would be from a Postgres that met the same record
  (`DURABILITY.md`). With an archive, `database recover` has every
  commit up to the last log file it was handed.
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
<data>/<name>.wal-spare   a log file a checkpoint let go of, as zeros, to begin the next with
<archive>/<name>.<id>/    with DATABASE_ARCHIVE: one history's bases and log files
<data>/<name>.pages       in a cluster: which pages of the data file are on this server, and
                          what the archive holds of it
<data>/followed/<name>/   in a cluster: this server's copy of the log of a database another
                          server has, and `state`: whose log it is and what it has promised
```

In a cluster a history also holds `layer-<n>-<m>-<pages>` files, the
pages that the checkpoints before log files `n` to `m` wrote and how
many they are, and may hold a file `from-<n>-<history>`, which says
that it carries on that history's pages from its log file `n` ("A
database larger than its server"). The pages in a layer are packed,
and so are the log files beside them: such an archive is read by a
build with `cluster`, and its `wal-<n>` files are not the bytes of the
log files they were copied from. A
data file may then be shorter on disk than `ls -l` says: the pages that
are not on this server are holes in it (`du` shows what it takes). It
is not a database without its `.pages` file and the archive, so in a
cluster the data directory alone is not a backup of it: `dump` is.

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

A data file's header is two pages, and since both are written at each
checkpoint they hold the same one. Nothing in the pages differs from
what earlier builds wrote: such a build reads the file as it reads its
own, and goes back to writing one page a checkpoint. Bases in the
archive are as they were too; what is new is that their pages are
checked when they are written and read.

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

Nor does a build from before 0.1.7 read a database that has a summary
index (`CLIENT.md`).

## Memory

The server's memory is the page cache plus a part in proportion to it:

| | With the default 32 MB |
|---|---|
| Page cache (`DATABASE_CACHE_MB`), shared by all databases | 32 MB |
| Committed pages waiting for their checkpoint, per busy database | up to 4 MB, and as many again while a checkpoint writes them |
| Pages of a transaction in progress, per writer | up to 8 MB; merging full-text segments beside the writers takes as much again |
| Requests in flight | requests over 64 KiB: 4 MB of them, counted as sent, decoded at once, which take two to three times that once decoded and their texts cut into words; each connection's next request as sent while it waits; results: their size |
| Shards that sleep, read where they lie (a cluster's server answering for a sharded database) | up to 8 MB: eight shards read at once, a megabyte of each one's pages, while the query runs |
| Queries with queries of every shard inside them (a cluster's server answering for a sharded database), each | up to `DATABASE_STEPS_MB` (64 MB) of rows, and as much again in copies on their way to the shards, while the query runs |
| Memory freed and not yet given back | with the GNU C library, 20 to 30 MB in its per-thread pools under a load of megabyte statements, and the free part of the pages' memory (below) |

Pages, in the cache or outside it, are kept in memory the server maps
for them alone (on Linux with the GNU C library): a page freed makes
room for the next, so this memory is never more than the most pages
held at once, the first three rows of the table, and `database stats`
shows how much it is and how much of it is free. The rest comes from
the C library, which keeps a pool for each thread. Every few seconds
while requests arrive, and as large requests are answered, the server
hands memory that is free in either back to the system, all but 4 MB of
the pages'; once more after the last request, and then it does not look
again until the next one. With the default cache and one database being loaded, then,
the bound is about 56 MB for pages (32 + 4 + 4 + 8 + 8), about 12 MB for
large requests, 20 to 30 MB that the C library keeps, and a few
megabytes of code and thread stacks: about 100 MB.

A server of a cluster lets go, once it has started, of what it has
mapped of its own code (on Linux), and so does its router: starting
runs a small part of the code once, and the system maps sixteen pages
for each one run. What runs afterwards comes back as it is run. A
server does the same after what it does seldom and runs much code for
only then: a database made, taken up or let go; and whenever it has
been asked nothing for 200 ms. The next requests bring back the code
they run, which is some dozens of pages read from the system's copy of
the file, once. Idle, such a server then holds about 1.0 MB with a
database made and its router started, where `main`'s holds 1.5 MB and
it held 2.4 MB letting go of its code only when it started and after
what it does seldom (the benchmark's measure, `PERFORMANCE.md`, "An
idle server"). Neither it nor the router does anything of
the kind while a debugger is attached, whose breakpoints are in those
pages.

An idle server with nothing cached holds under 4 MB; one built with
TLS under 5 MB, and 5.3 MB once it serves it; each open connection adds
12 kB, or 20 kB under TLS (`PERFORMANCE.md`, "Footprint" and "What TLS
costs"). Under the benchmark's load (`bench/`) it holds 35 to 55 MB
once the load has passed, and at most 86 to 92 MB while four
connections load megabyte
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

`database check` holds, beside the cache, the primary keys of the table
it is checking, and for a summary index the entries of its groups (each
its keys and totals), never its members: checking 100,000 rows with a
summary of a count, a minimum and a maximum took 5.4 MB, as with an
ordered index on the same table.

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
