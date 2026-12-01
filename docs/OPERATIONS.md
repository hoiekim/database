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
database move <name> --to <host[:port]>
                                     move a database to another server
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
| `DATABASE_PLAN` | `on` | `off`: a query that names no way in reads its whole table, where the server would otherwise choose a range for it (see "Checking") |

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
cargo build --release -p database-server --features tls
docker build --build-arg FEATURES=tls -t database .
```

A server built without it, and given a certificate, does not start: it
says `this server was built without TLS` and how it is built with, and
does not serve in the clear what it was asked to encrypt. The same
feature is the Rust client's (`database-client = { features = ["tls"]
}`), which without it refuses a URL that asks for TLS; the TypeScript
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

## On Kubernetes

`deploy/kubernetes/` runs several servers on a cluster, each with
databases of its own. Each server is a **shard**.

**What a shard holds is whole databases.** Every database is on exactly
one shard, with its one writer, its log and its files, and nothing
spans two: no query, no transaction, no table. So everything this
document and `DURABILITY.md` say of a server is true of each shard, and
an application sees the database it always saw. What shards add is room
for more databases than one server should hold, and a way to put a busy
database on a server apart from the others. They do not make one
database larger than one server, and **they do not make anything more
available**: there is no second copy of a database on another shard.
While a shard's pod is down, its databases cannot be reached, and they
are back when the pod is back on its volume ("When a pod dies", below).

```text
deploy/kubernetes/database.yaml        the shards: a StatefulSet, the Service that names its pods, a disruption budget
deploy/kubernetes/kustomization.yaml   for `kubectl apply -k`, to set a namespace, an image, a number of shards
deploy/kubernetes/shards.sh            where each database is: create, move, drop, list, sync
```

### Bringing the shards up

The image is the one of "In a container", built with TLS, under the
name your cluster pulls it by:

```sh
docker build --build-arg FEATURES=tls -t registry.example.com/database:tls .
docker push registry.example.com/database:tls
```

The shards need two Secrets: the administrator's password, the same for
all of them, and a certificate, which they share. The certificate is for
every name in the namespace's DNS that leads to a shard: each shard's
own, `database-0.database.<namespace>.svc.cluster.local`, and each
database's, `db-<name>.<namespace>.svc.cluster.local`. Two wildcards
cover both. With OpenSSL, for a namespace `shards` (an authority as in
"TLS", then):

```sh
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=database" -keyout tls.key -out tls.csr
printf "basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:*.shards.svc.cluster.local,DNS:*.database.shards.svc.cluster.local\n" > tls.ext
openssl x509 -req -in tls.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 825 -extfile tls.ext -out tls.pem

kubectl create namespace shards
kubectl -n shards create secret tls database-tls --cert=tls.pem --key=tls.key
kubectl -n shards create secret generic database-admin \
  --from-literal=password="$(head -c 32 /dev/urandom | base64 | tr -d '/+=')"
kubectl -n shards apply -f deploy/kubernetes/database.yaml
kubectl -n shards rollout status statefulset/database
```

(Set the image's name in `database.yaml`, or in `kustomization.yaml`
and apply with `-k`.) A Secret of that shape is also what cert-manager
writes for a `Certificate` with those two names. What the manifest
decides, and what it leaves to the cluster:

- **Three shards**, `database-0` to `database-2`, started and stopped
  independently of each other. `replicas` is the number of shards.
- **Two volumes for each shard**, claimed from the cluster's default
  storage class: `/data`, 10 GiB, and `/archive`, 20 GiB, for the log
  beyond its checkpoints ("Restoring to a moment"). Size them for your
  data before the first `apply`: a claim's size is not changed by
  editing the StatefulSet. The volumes are `ReadWriteOnce`, and two
  pods never share one: a server takes its data directory for itself
  ("The server"). They outlive the pod, a scaling down and the
  StatefulSet itself; only deleting a claim removes data.
- **TLS, and nothing in the clear.** Passwords cross the cluster's
  network, which other tenants of the cluster may share. A shard whose
  Secret is missing does not start.
- **Probes** are `database ping`, as the image's health check is: a
  shard is ready once every database on it is recovered. A shard that
  answers nothing for a minute is restarted.
- **Stopping** sends `SIGTERM`: requests in flight finish, a checkpoint
  is written, and the next start has nothing to replay. The pod is
  given a minute for it.
- **Memory** is requested at 128 MiB and limited at 192 MiB, for the
  default cache ("Memory"). Raise both with `DATABASE_CACHE_MB`.
- The server runs as user 1000 with a read-only root file system, no
  capabilities and no token for the cluster's API, which it never
  calls.
- **Not set here:** a NetworkPolicy, since which pods may reach port
  5454 is yours to say; a storage class; anything that spreads the
  shards over zones beyond a preference for different nodes.

### Databases

A database is created on one shard and reached by a name of its own:

```sh
export DATABASE_PASSWORD=$(head -c 32 /dev/urandom | base64 | tr -d '/+=')
deploy/kubernetes/shards.sh -n shards create shop
```

```text
shop: created on shard 0
database://shop:<password>@db-shop.shards.svc.cluster.local:5454
```

It goes to the shard with the fewest databases, or to the one named
with `--on <shard>`; a shard is its number. The application's URL is
that line with the password, and how it knows the server, which is the
authority's certificate (`ca.pem`, mounted from a ConfigMap, say):

```text
Rust        Client::connect_url("database://shop:<password>@db-shop.shards.svc.cluster.local:5454?tls_ca=/etc/database/ca.pem")
TypeScript  Client.connect("database://shop:<password>@db-shop.shards.svc.cluster.local:5454?tls_ca=/etc/database/ca.pem")
Python      Client.connect("database://shop:<password>@db-shop.shards.svc.cluster.local:5454?tls_ca=/etc/database/ca.pem")
```

The Rust client needs its `tls` feature. Give the name in full: the
short forms a pod can also resolve (`db-shop`, `db-shop.shards`) are
not names the certificate is for, and a client refuses them, unless it
is told the full one with `&tls_name=`.

**Routing is the cluster's DNS, and nothing else.** `db-shop` is a
Service of type `ExternalName`: a name that leads to the name of the
shard's pod. A client resolves it and connects to that shard directly,
as it would to a single server. There is no router between the two, no
list of shards in any client, and no request that a shard passes on.
The three clients are the ones a single server has.

**Where a database is, is written in one place: the shard that has
it.** The names are made from that, by `shards.sh`, and can be made
again at any time:

```sh
deploy/kubernetes/shards.sh -n shards list     # every database, its shard, and whether its name leads there
deploy/kubernetes/shards.sh -n shards sync     # make every name lead to the shard that has the database
```

`sync` asks each shard what it holds (`database list`, in its pod) and
sets the names to match: it gives a name to a database that has none
(one restored from a dump, or created with `database create` in a
pod), points a name that leads elsewhere at the right shard, and removes
the name of a database no shard has. It is safe to run at any time and
again, and it is what puts things right after any command here that was
cut short. While a shard does not answer, `sync` leaves alone every
name whose database it cannot find, since that shard may have it, and
`create` creates nothing, since that shard may have the name.

A database's name is part of a name in DNS here: `a-z`, `0-9` and `-`,
at most 60, and no `-` at either end. One that a server allows and DNS
does not (`my_shop`) gets no name; `sync` says so, and it is reached at
its shard's own name, which changes if it is moved.

The other commands are run in a shard's pod, as on any server:

```sh
kubectl -n shards exec database-0 -c database -- database stats
kubectl -n shards exec database-0 -c database -- database role grant shop reporting read
```

### Adding a shard, and moving a database

```sh
kubectl -n shards scale statefulset database --replicas=4
kubectl -n shards rollout status statefulset/database
deploy/kubernetes/shards.sh -n shards move shop 3
```

A new shard is empty. Databases created from then on go to it, as the
one with the fewest, and existing ones stay where they are until they
are moved: nothing rebalances by itself.

`move` runs `database move` in the pod of the shard that has the
database ("Moving a database to another server" has what that
guarantees), and then points the database's name at the new shard.
What an application sees, with any of the three clients:

1. While the database is copied, its writes fail with `Unavailable`,
   and its reads are answered. This lasts as long as a dump and a
   restore of the database.
2. From the moment the old shard has dropped it until the name leads to
   the new one, every request fails: first with `Unavailable` on the
   connections that were open, then with `AccessDenied` from the old
   shard, which no longer has it. The script points the name at once;
   clients follow when the cluster's DNS stops giving the old answer.
   How long that is, is the cluster's to say: CoreDNS keeps such an
   answer for five seconds unless set otherwise.
3. Then requests are answered by the new shard. The client that was
   connected carries on by itself: it does not need to be made again,
   and the application does not need a restart.

An application that should not show those failures to its users runs
its writes again when they fail so. Nothing acknowledged before, during
or after is lost, and a write that failed was not made.

If `move` is cut off, `list` shows where the database is and `sync`
points its name there. The one state `sync` will not settle by itself
is a database on two shards, which is left by a move cut off at its very
last step, and by nothing else: it says which shard the name leads to,
which is the one applications were writing to, and leaves the choice
of what to drop to you.

**Taking a shard away.** A StatefulSet removes its highest-numbered
pod. Move that shard's databases to the others first, see with `list`
that it holds none, then scale down:

```sh
deploy/kubernetes/shards.sh -n shards move shop 0
deploy/kubernetes/shards.sh -n shards list
kubectl -n shards scale statefulset database --replicas=3
```

Its volumes are kept, with whatever was on them. A shard scaled away
with databases still on it has lost nothing: they cannot be reached
until it is scaled back.

### When a pod dies

There is one copy of each database, on its shard's volume. So:

- **A pod that is killed or restarted** (out of memory, a node
  rebooted, a new image) comes back under its name on its volumes. The
  server replays its log, and every commit it acknowledged is there
  ("The server", `DURABILITY.md`). Meanwhile the databases of that
  shard cannot be reached: connections fail, and a client opens new
  ones by itself once the pod answers. The other shards are not
  touched.
- **A node that is lost** takes its shards with it until their pods run
  elsewhere. Kubernetes does not start a StatefulSet's pod a second
  time while the first may still be running, so a node that only
  stopped answering holds its shards until it is back or is removed
  from the cluster. Whether the pod can then start on another node is
  the storage class's doing: a volume on the network follows it, a
  volume that is a disk of the node does not.
- **A volume that is lost** is the database lost, as far as that shard
  goes. What is left is the shard's archive, if that is on other
  storage than the data and survived: every commit up to the last log
  file it was handed, at most a minute before the loss ("How far behind
  the archive is"). And the last dump.
- **A new image** (`kubectl set image`, or a changed manifest) restarts
  one shard at a time, the highest first, each once the one before
  answers. Each shard's databases are away for its restart: a
  checkpoint on the way down and a start with nothing to replay.
  The command in one shard's pod greets the other shard as a client
  of its own build does, and a server refuses a client newer than
  itself (`PROTOCOL.md`, "Versions"): move databases before a change
  of image or after it, not while some shards have the new one and
  some the old. A move to an older shard fails before anything is
  held.

Nothing here should be read as high availability. A database that must
stay up through the loss of a node needs a second copy that is kept
current, and this server does not have one (`REQUIREMENTS.md`, "What is
left out").

### Backup, and the archive

Each shard is backed up as a server is. A dump of every shard:

```sh
for shard in 0 1 2; do
  kubectl -n shards exec database-$shard -c database -- database dump | gzip > shard-$shard.dump.gz
done
```

A dump is of the databases one shard held at that moment, and can be
restored on any shard that has none of their names; `sync` then gives
them their names:

```sh
gunzip < shard-1.dump.gz | kubectl -n shards exec -i database-1 -c database -- database restore
deploy/kubernetes/shards.sh -n shards sync
```

Each shard keeps its own archive, on its `/archive` volume, and
`database recover` is run in the pod of the shard whose archive holds
the moment:

```sh
kubectl -n shards exec database-1 -c database -- database archive shop --commits
kubectl -n shards exec database-1 -c database -- database recover shop --to 2026-11-25T12:03:07Z --replace
```

A database that was moved has its past in two archives: up to the move
in that of the shard it left, where its history ended and is kept for
as long as the archive keeps (a week), and from the move on in that of
the shard it is on. A moment before the move is restored on the shard
it left, under a name that is free on every shard (`--as`), followed by
`sync`.

The archive volume is claimed from the same storage class as the data.
Where that puts both on one disk, the archive protects against a
mistake (a table emptied, a database dropped) and not against the
disk: give the `archive` claim a class of its own for that, or keep
dumps elsewhere.

### What of this was run, and where

- **Against real servers**, by the tests (`README.md` lists them): the
  hold, the move and what clients see of it, a move under load, a move
  that fails at each step it can, the archive of a shard a database
  left, the certificate of "Bringing the shards up" for a shard's name
  and a database's, and `shards.sh` itself, with a stand-in for
  `kubectl` that runs the real command beside real servers and keeps
  the names as files.
- **In Docker**, by hand: three containers of the image's last stage
  with the pod's settings (user 1000, a read-only root file system, no
  capabilities, the 192 MiB limit, a volume each for `/data` and
  `/archive`, the certificate mounted as a Secret is); `database ping`
  as the probe; a database created, written to through TLS by its
  cluster name, moved from one container to another by the other's
  name; a container killed and started again with its rows; a stop
  that checkpoints and exits 0; a certificate replaced the way a
  kubelet replaces a Secret's files, and served without a restart.
- **Against the Kubernetes 1.34 schemas**: `database.yaml` and the
  Service `shards.sh` writes are valid.
- **Not on a cluster.** The manifests have not been applied to one, and
  `shards.sh` has not run against a real `kubectl`: where this was
  written, a cluster's node could not start a container. So what a
  cluster does with these objects is taken from its documentation and
  not seen: that a pod returns to its volume, that the probes gate
  readiness as written, that an `ExternalName` is followed and how
  soon a changed one, that a Secret's volume gets the group the pod
  runs as. Bring the shards up on a cluster that holds nothing yet,
  and move a database there, before trusting it with one that matters.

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
does not. It is how a database changes shards ("On Kubernetes"), and
works between any two servers.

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
- **A move that fails leaves everything as it was.** The database is
  here, taking writes again, and the other server has nothing of it:
  a restore changes nothing unless it has the whole dump. That covers
  a destination that has a database of that name already (it is never
  replaced), one that cannot be reached, a connection lost half way,
  and this server or the command killed at any point before the drop:
  what holds the database is the command's connection, and the server
  lets go when that closes.
- **The one case to look at by hand** is a connection lost at the last
  step, as this server is asked to drop the database. The command then
  cannot tell whether it did, says so, and removes nothing. `database
  list` here answers it: if `shop` is gone, the move is done. If it is
  still here, it takes writes again and is the one to keep: drop the
  copy at the other server.
- **Clients are not moved.** A connection that was open to the database
  here is answered `Unavailable` at its next request, and the three
  clients then open a new one, to the host they were given. Point that
  host at the other server (a name in DNS, a Service in a cluster) once
  the command has returned. Until then this server refuses them with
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

An idle server with nothing cached holds about 4 MB; one built with
TLS about 5 MB, and about 6 MB once it serves it; each open connection adds 22 kB, or 30 kB under TLS
(`PERFORMANCE.md`, "What TLS costs"). Under the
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
