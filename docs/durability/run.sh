#!/usr/bin/env bash
# The experiments of docs/DURABILITY.md: the same fault made on this server
# and on Postgres, on one machine, and what each then does.
#
#   docs/durability/run.sh [sync] [kill] [header] [page] [base] [log] [backend]
#
# With no argument, all of them. Each prints what it does and what the
# servers answer; nothing is asserted, the transcript is the result.
#
#   DATABASE_BIN   the `database` binary (default: target/release/database,
#                  or target/debug/database)
#   PGBIN          the directory of Postgres' binaries (default: pg_config's)
#   WORK           a directory to work in (default: a new one under /tmp)
#   PGWORK         where Postgres' clusters are made (default: $WORK/pg).
#                  Postgres does not run as root: run as root, this script
#                  runs it as the user `postgres`, who must be able to
#                  reach that directory
#   PORT           the first of the ports used on 127.0.0.1 (default 15401)
#
# Needs: python3 (for the client in clients/python and for flipping bits),
# Postgres 16 with pg_basebackup, and for `sync` strace and the right to
# trace the two servers.

set -u
REPO=$(cd "$(dirname "$0")/../.." && pwd)
HERE=$REPO/docs/durability
BIN=${DATABASE_BIN:-$REPO/target/release/database}
[ -x "$BIN" ] || BIN=$REPO/target/debug/database
PGBIN=${PGBIN:-$(pg_config --bindir 2>/dev/null || ls -d /usr/lib/postgresql/*/bin | tail -1)}
WORK=${WORK:-$(mktemp -d /tmp/durability.XXXXXX)}
PORT=${PORT:-15401}
[ -x "$BIN" ] || { echo "no database binary: build one, or set DATABASE_BIN"; exit 1; }
[ -x "$PGBIN/postgres" ] || { echo "no Postgres in $PGBIN: set PGBIN"; exit 1; }
PGWORK=${PGWORK:-$WORK/pg}
mkdir -p "$PGWORK" && cd "$WORK" || exit 1
export DATABASE_ADMIN_PASSWORD=admin PYTHONPATH=$REPO/clients/python
if [ "$(id -u)" = 0 ]; then
    chown postgres "$PGWORK"
    as_pg() { runuser -u postgres -- "$@"; }
    AS_PG="runuser -u postgres --"
else
    as_pg() { "$@"; }
    AS_PG=""
fi

say() { printf '\n== %s\n' "$*"; }
# flip <file> <byte>: one bit of that byte, where the file lies.
flip() {
    python3 - "$1" "$2" <<'EOF'
import sys
path, at = sys.argv[1], int(sys.argv[2])
with open(path, "r+b") as f:
    f.seek(at)
    byte = f.read(1)
    f.seek(at)
    f.write(bytes([byte[0] ^ 0x01]))
EOF
}
# find <file> <text>: the byte at which the text first lies in the file.
find_in() {
    python3 -c 'import sys; print(open(sys.argv[1], "rb").read().find(sys.argv[2].encode()))' "$1" "$2"
}

# ------------------------------------------------------------ this server

# start <dir> <port> [VAR=value ...]
start() {
    local dir=$1 port=$2
    shift 2
    env DATABASE_DATA="$dir" DATABASE_LISTEN="127.0.0.1:$port" "$@" "$BIN" serve >>"$dir.log" 2>&1 &
    echo $! >"$dir.pid"
    disown
    for _ in $(seq 1 100); do
        DATABASE_LISTEN=127.0.0.1:$port "$BIN" ping 2>/dev/null && return 0
        kill -0 "$(cat "$dir.pid")" 2>/dev/null || { echo "   the server does not start: $(tail -1 "$dir.log")"; return 1; }
        sleep 0.1
    done
    echo "   the server does not answer"
    return 1
}
gone() { while kill -0 "$1" 2>/dev/null && [ "$(ps -o stat= -p "$1" | cut -c1)" != Z ]; do sleep 0.05; done; }
stop() { local pid; pid=$(cat "$1.pid"); kill -TERM "$pid" 2>/dev/null; gone "$pid"; }
killed() { local pid; pid=$(cat "$1.pid"); kill -KILL "$pid" 2>/dev/null; gone "$pid"; }
cli() { local port=$1; shift; DATABASE_LISTEN=127.0.0.1:$port "$BIN" "$@"; }
# A database `shop` with a table t(id int, v text), made by `python3 - <port>`.
table_t() {
    python3 - "$1" <<'EOF'
import sys
from hoie_database_client import *
db = Client.connect(f"database://shop:secret@127.0.0.1:{sys.argv[1]}")
db.create_table_if_not_exists(TableDef("t").column(ColumnDef("id", Type.INT)).column(ColumnDef("v", Type.TEXT)).primary_key(["id"]))
EOF
}
# rows <port> <database> <from> <to> <text>: one commit per row. Prints nothing.
rows() {
    python3 - "$@" <<'EOF'
import sys
from hoie_database_client import *
port, database, first, last, text = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
db = Client.connect(f"database://{database}:secret@127.0.0.1:{port}")
for i in range(first, last):
    db.insert(Insert.into("t").set("id", i).set("v", text % i))
EOF
}
# count <port> <database>: how many rows of t, and the highest id; or the error.
count() {
    python3 - "$@" <<'EOF'
import sys
from hoie_database_client import *
try:
    db = Client.connect(f"database://{sys.argv[2]}:secret@127.0.0.1:{sys.argv[1]}")
    rows = db.query(Query.table("t"))
    print(f"   {len(rows)} rows, the highest id {max(r['id'] for r in rows)}")
except Exception as e:
    print(f"   error: {e}")
EOF
}

# --------------------------------------------------------------- Postgres

# pg_new <name> <port> [initdb options]
pg_new() {
    local name=$1 port=$2
    shift 2
    as_pg rm -rf "$PGWORK/$name"
    as_pg "$PGBIN/initdb" -D "$PGWORK/$name" -A trust "$@" >/dev/null || return 1
    # TCP alone: a socket's path has a length limit that $WORK may pass.
    printf "port = %s\nlisten_addresses = '127.0.0.1'\nunix_socket_directories = ''\nfsync = on\nsynchronous_commit = on\nfull_page_writes = on\n" "$port" >>"$PGWORK/$name/postgresql.conf"
}
pg_start() { as_pg "$PGBIN/pg_ctl" -D "$PGWORK/$1" -l "$PGWORK/$1.log" -w start >/dev/null 2>&1 || echo "   Postgres does not start: $(grep -E 'FATAL|PANIC' "$PGWORK/$1.log" | tail -1)"; }
pg_stop() { as_pg "$PGBIN/pg_ctl" -D "$PGWORK/$1" -m fast -w stop >/dev/null 2>&1; }
psql_of() { echo "$AS_PG $PGBIN/psql -h 127.0.0.1 -p $1 -U postgres -X -q -A -t"; }
q() { local port=$1; shift; as_pg "$PGBIN/psql" -h 127.0.0.1 -p "$port" -U postgres -X -q -A -t "$@" 2>&1 | sed 's/^/   /'; }
# pg_killed <name>: SIGKILL to the postmaster, and the cluster left as a
# machine that lost only its processes leaves it. Its children end by
# themselves when they see it gone. Where nothing reaps the dead postmaster
# (a container with no init), Postgres takes its pid for alive: then, and
# only then, its pid file is removed by hand.
pg_killed() {
    local pid children
    pid=$(head -1 "$PGWORK/$1/postmaster.pid")
    children=$(pgrep -P "$pid")
    kill -KILL "$pid"
    for child in $children; do gone "$child"; done
    gone "$pid"
    if kill -0 "$pid" 2>/dev/null; then rm -f "$PGWORK/$1/postmaster.pid"; fi
}

# ------------------------------------------------------------ experiments

# The server killed under load, six times over: does a restart hold every
# insert that was acknowledged?
kill_under_load() {
    say "kill: SIGKILL under load, six times: this server"
    local d=$WORK/kill p=$PORT
    rm -rf "$d" "$d.log" acked.txt && mkdir "$d" && start "$d" "$p" || return
    DATABASE_PASSWORD=secret cli "$p" create shop
    python3 -c 'import sys
from hoie_database_client import *
Client.connect(f"database://shop:secret@127.0.0.1:{sys.argv[1]}").create_table_if_not_exists(TableDef("k").column(ColumnDef("id", Type.INT)).primary_key(["id"]))' "$p"
    for round in 1 2 3 4 5 6; do
        python3 "$HERE/load.py" run ours "$p" "$(cat "$d.pid")" 2 $round
        gone "$(cat "$d.pid")"
        start "$d" "$p" || return
        python3 "$HERE/load.py" verify ours "$p" || echo "   COMMITS LOST"
    done
    cli "$p" check | tail -1 | sed 's/^/   check: /'
    stop "$d"

    say "kill: SIGKILL under load, six times: Postgres"
    p=$((PORT + 100))
    rm -f acked.txt
    pg_new kill $p || return
    pg_start kill
    q $p -c "create table k(id bigint primary key)"
    for round in 1 2 3 4 5 6; do
        PSQL=$(psql_of $p) python3 "$HERE/load.py" run pg $p "$(head -1 "$PGWORK/kill/postmaster.pid")" 2 $round
        pg_killed kill
        pg_start kill
        PSQL=$(psql_of $p) python3 "$HERE/load.py" verify pg $p || echo "   COMMITS LOST"
    done
    echo "   crash recoveries in its log: $(grep -c 'database system was interrupted' "$PGWORK/kill.log")"
    pg_stop kill
}

# Rows before a checkpoint and rows after it, a stop in good order, and one
# bit flipped in the file that says which checkpoint the data is at.
header() {
    say "header: one bit flipped in the newest copy of the data file's header, at rest: this server"
    local d=$WORK/header p=$((PORT + 1))
    rm -rf "$d" "$d.log" && mkdir "$d" && start "$d" "$p" || return
    DATABASE_PASSWORD=secret cli "$p" create shop && table_t "$p"
    rows "$p" shop 0 100 "before the checkpoint %d"
    cli "$p" checkpoint
    rows "$p" shop 100 200 "after the checkpoint %d"
    echo "   committed and acknowledged:"; count "$p" shop
    stop "$d"
    local newest
    newest=$(python3 -c 'import struct, sys
f = open(sys.argv[1], "rb").read()
counters = [struct.unpack_from("<Q", f, slot * 8192 + 16)[0] for slot in (0, 1)]
print(0 if counters[0] >= counters[1] else 1, counters[0], counters[1])' "$d/shop.db")
    echo "   stopped with SIGTERM. The header's two copies count checkpoints ${newest#* }: byte 100 of copy ${newest%% *} gets one bit flipped"
    flip "$d/shop.db" $((${newest%% *} * 8192 + 100))
    : >"$d.log"
    start "$d" "$p" && { echo "   started again:"; count "$p" shop; cli "$p" check 2>&1 | tail -1 | sed 's/^/   check: /'; stop "$d"; }
    sed 's/^/   log: /' "$d.log" | grep -v "serving\|stopp"

    say "header: one bit flipped in pg_control, at rest: Postgres"
    p=$((PORT + 101))
    pg_new header $p || return
    pg_start header
    q $p -c "create table t(id int primary key, v text)" -c "insert into t select g, 'before the checkpoint' from generate_series(0,99) g" -c "checkpoint" -c "insert into t select g, 'after the checkpoint' from generate_series(100,199) g" -c "select count(*) || ' rows committed' from t"
    pg_stop header
    flip "$PGWORK/header/global/pg_control" 100
    : >"$PGWORK/header.log"
    pg_start header
    grep -E "FATAL|PANIC" "$PGWORK/header.log" | sed 's/^/   log: /'
    pg_stop header
}

# One bit flipped in a page of a table, at rest: what a read then gives,
# and what a base backup of the file is.
page_and_base() {
    say "page, base: one bit flipped in a page of a table, at rest: this server"
    local d=$WORK/page a=$WORK/page-archive p=$((PORT + 2))
    rm -rf "$d" "$d.log" "$a" && mkdir "$d" "$a" && start "$d" "$p" DATABASE_ARCHIVE="$a" || return
    DATABASE_PASSWORD=secret cli "$p" create shop && table_t "$p"
    python3 -c 'import sys
from hoie_database_client import *
db = Client.connect(f"database://shop:secret@127.0.0.1:{sys.argv[1]}")
with db.begin() as tx:
    for i in range(2000):
        tx.insert(Insert.into("t").set("id", i).set("v", "row %06d " % i + "x" * 200))' "$p"
    cli "$p" checkpoint
    stop "$d"
    echo "   2000 rows, checkpointed, stopped. Byte 4000 of page 30 of $(basename "$d")/shop.db gets one bit flipped"
    flip "$d/shop.db" $((30 * 8192 + 4000))
    : >"$d.log"
    start "$d" "$p" DATABASE_ARCHIVE="$a" || return
    echo "   a read of the table:"; count "$p" shop
    echo "   database base:"; cli "$p" base 2>&1 | sed 's/^/      /'; echo "      (exit ${PIPESTATUS[0]})"
    echo "   database archive:"; cli "$p" archive 2>&1 | sed 's/^/      /'; echo "      (exit ${PIPESTATUS[0]})"
    echo "   database recover shop --as copy:"; DATABASE_PASSWORD=secret cli "$p" recover shop --as copy 2>&1 | sed 's/^/      /'; echo "      (exit ${PIPESTATUS[0]})"
    echo "   a read of the copy:"; count "$p" copy
    grep "archive" "$d.log" | sed 's/^/   log: /'
    stop "$d"

    for checksums in "" "-k"; do
        say "page, base: the same in Postgres, initdb ${checksums:-with its defaults (no data checksums in 16)}"
        p=$((PORT + 102))
        pg_new page $p $checksums || return
        echo "wal_level = replica" >>"$PGWORK/page/postgresql.conf"
        pg_start page
        q $p -c "create table t(id int primary key, v text)" -c "alter table t alter column v set storage plain" -c "insert into t select g, 'row ' || g || repeat('x', 200) from generate_series(0,1999) g" -c "checkpoint" -c "select 'before: ' || count(*) || ' rows, md5 of them ' || md5(string_agg(v, ',' order by id)) from t"
        local file
        file=$(as_pg "$PGBIN/psql" -h 127.0.0.1 -p $p -U postgres -X -q -A -t -c "select pg_relation_filepath('t')")
        pg_stop page
        echo "   stopped. Byte 4000 of block 30 of $file gets one bit flipped"
        flip "$PGWORK/page/$file" $((30 * 8192 + 4000))
        : >"$PGWORK/page.log"
        pg_start page
        echo "   a read of the table:"
        q $p -c "select 'after:  ' || count(*) || ' rows, md5 of them ' || md5(string_agg(v, ',' order by id)) from t"
        echo "   pg_basebackup:"
        rm -rf "$PGWORK/page.backup"
        as_pg "$PGBIN/pg_basebackup" -h 127.0.0.1 -p $p -U postgres -D "$PGWORK/page.backup" 2>&1 | sed 's/^/      /'
        echo "      (exit ${PIPESTATUS[0]})"
        pg_stop page
    done
}

# A hundred commits, each acknowledged; the server killed before any
# checkpoint; one bit flipped in the log, in the record of the 51st.
log() {
    say "log: one bit flipped in an acknowledged record of the log: this server"
    local d=$WORK/log p=$((PORT + 3))
    rm -rf "$d" "$d.log" && mkdir "$d" && start "$d" "$p" || return
    DATABASE_PASSWORD=secret cli "$p" create shop && table_t "$p"
    rows "$p" shop 0 100 "acknowledged commit %03d"
    killed "$d"
    local file at
    file=$(ls "$d"/shop.wal-* | tail -1)
    at=$(find_in "$file" "acknowledged commit 050")
    echo "   100 commits acknowledged, the server killed. Byte $at of $(basename "$file"), in the record of commit 050, gets one bit flipped"
    flip "$file" "$at"
    : >"$d.log"
    start "$d" "$p" && { echo "   started again:"; count "$p" shop; stop "$d"; }
    sed 's/^/   log: /' "$d.log" | grep -v "serving\|stopp"

    say "log: the same in Postgres"
    p=$((PORT + 103))
    pg_new log $p || return
    pg_start log
    q $p -c "create table t(id int primary key, v text)" -c "checkpoint"
    for i in $(seq 0 99); do printf "insert into t values (%d, 'acknowledged commit %03d');\n" "$i" "$i"; done | q $p
    pg_killed log
    file=$(ls "$PGWORK"/log/pg_wal/0000* | tail -1)
    at=$(find_in "$file" "acknowledged commit 050")
    echo "   100 commits acknowledged, the server killed. Byte $at of pg_wal/$(basename "$file"), in the record of commit 050, gets one bit flipped"
    flip "$file" "$at"
    : >"$PGWORK/log.log"
    pg_start log
    echo "   started again:"
    q $p -c "select count(*) || ' rows, the highest id ' || max(id) from t"
    grep -E "redo starts|redo done|incorrect|invalid record" "$PGWORK/log.log" | sed 's/^/   log: /'
    pg_stop log
}

# One insert, with the server's system calls traced: the write to the log,
# the sync of it, and the answer to the client, in the order they are made.
sync_before_answer() {
    command -v strace >/dev/null || { say "sync: no strace here"; return; }
    say "sync: the system calls of one durable insert, in order: this server"
    local d=$WORK/sync p=$((PORT + 4))
    rm -rf "$d" "$d.log" && mkdir "$d" && start "$d" "$p" || return
    DATABASE_PASSWORD=secret cli "$p" create shop && table_t "$p"
    rows "$p" shop 0 1 "warm %d"
    strace -f -y -s 0 -e trace=pwrite64,fdatasync,fsync,sendto,write -o sync.ours -p "$(cat "$d.pid")" 2>/dev/null &
    local tracer=$!
    sleep 1
    rows "$p" shop 1 2 "traced %d"
    sleep 0.5
    kill $tracer 2>/dev/null
    wait $tracer 2>/dev/null
    grep -E "wal-|fdatasync|sendto" sync.ours | grep -v "unfinished\|resumed" | sed -E 's/^[0-9]+ +//; s/<[^>]*\/([^\/>]*)>/<\1>/; s/^/   /' | tail -3
    stop "$d"

    say "sync: the same in Postgres"
    p=$((PORT + 105))
    pg_new sync $p || return
    pg_start sync
    q $p -c "create table t(id int primary key, v text)" -c "insert into t values (0, 'warm')"
    strace -f -y -s 0 -e trace=pwrite64,fdatasync,fsync,sendto,write -o sync.pg -p "$(head -1 "$PGWORK/sync/postmaster.pid")" 2>/dev/null &
    tracer=$!
    sleep 1
    q $p -c "insert into t values (1, 'traced')"
    sleep 0.5
    kill $tracer 2>/dev/null
    wait $tracer 2>/dev/null
    grep -E "pg_wal|fdatasync|sendto" sync.pg | grep -v "unfinished\|resumed\|UDP" | sed -E 's/^[0-9]+ +//; s/<[^>]*\/([^\/>]*)>/<\1>/; s/^/   /' | tail -3
    pg_stop sync
}

# One of Postgres' server processes killed, as a request that crashed
# would leave it. (This server is one process: what a request that
# panics inside a commit leaves is in engine/tests/faults.rs.)
backend() {
    say "backend: one server process killed in the middle of a statement: Postgres"
    local p=$((PORT + 104)) pid
    pg_new backend $p || return
    pg_start backend
    (as_pg "$PGBIN/psql" -h 127.0.0.1 -p $p -U postgres -X -q -A -t -c "select pg_backend_pid()" -c "select pg_sleep(30)" >backend.out 2>&1 &)
    sleep 1
    pid=$(head -1 backend.out)
    kill -KILL "$pid" 2>/dev/null || { echo "   no connection was made: $(cat backend.out)"; pg_stop backend; return; }
    sleep 2
    grep -E "terminated by signal|terminating any other|all server processes|interrupted|ready to accept" "$PGWORK/backend.log" | tail -5 | sed 's/^/   log: /'
    pg_stop backend
}

echo "this server: $BIN ($(cd "$REPO" && git rev-parse --short HEAD 2>/dev/null))"
echo "Postgres:    $("$PGBIN/postgres" --version)"
echo "working in:  $WORK"
[ $# -gt 0 ] || set -- sync kill header page base log backend
done_page=
for experiment in "$@"; do
    case $experiment in
    sync) sync_before_answer ;;
    kill) kill_under_load ;;
    header) header ;;
    page | base) [ -n "$done_page" ] || page_and_base; done_page=1 ;;
    log) log ;;
    backend) backend ;;
    *) echo "no experiment $experiment: sync, kill, header, page, base, log, backend" ;;
    esac
done
