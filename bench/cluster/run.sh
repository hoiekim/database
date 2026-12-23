#!/usr/bin/env bash
# G1 and G2 of docs/SCALING.md on machines of their own, with the archive
# and the catalog in an object store. docs/PERFORMANCE.md, "On machines
# of their own", says what it needs and how to read what it prints.
#
#   bench/cluster/run.sh build          the binaries, on this machine
#   bench/cluster/run.sh deploy         copies them to every machine
#   bench/cluster/run.sh g2 3           YCSB A and F on 3 servers
#   bench/cluster/run.sh g2 12          the same on 12
#   bench/cluster/run.sh g1 12          G1's terabyte on 12 servers
#   bench/cluster/run.sh ratio          G2's figure from the newest g2 3 and g2 12
#   bench/cluster/run.sh all            g2 3, g2 12, the ratio, then g1 12
#   bench/cluster/run.sh up N | down    a cluster of N servers, by hand
#
# What machines, sizes and keys: the file named by CLUSTER_ENV
# (bench/cluster/machines.env unless set), as machines.env.example has it.
# Each command starts from a cluster of its own, under a prefix of its
# own in the bucket, and leaves the servers running until the next `up`
# or `down`. What each step printed is kept in bench/cluster/results.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
# shellcheck disable=SC1090
source "${CLUSTER_ENV:-$here/machines.env}"

: "${SERVERS:?the servers' addresses, separated by spaces}"
: "${CLIENTS:?the client machines' addresses}"
: "${PLACE:?s3://<bucket>/<prefix> the runs are kept under}"
SSH_USER=${SSH_USER:-${USER:-$(id -un)}}
REMOTE_DIR=${REMOTE_DIR:-bench-cluster}
DATA_DIR=${DATA_DIR:-/mnt/data/database}
PORT=${PORT:-5432}
ROUTER_PORT=${ROUTER_PORT:-6432}
ADMIN_PASSWORD=${ADMIN_PASSWORD:-bench-admin}
PAGES_MB=${PAGES_MB:-0}
CACHE_MB=${CACHE_MB:-1024}
# Every machine this one: for checking the scripts at a small scale, the
# servers as processes here, each with ports and a directory of its own.
LOCAL=${LOCAL:-0}
read -r -a servers <<< "$SERVERS"
read -r -a clients <<< "$CLIENTS"
results="$here/results"
mkdir -p "$results"

# Runs a command on a machine, with the keys and the settings in its
# environment, from a file only the user reads.
on() {
  local host=$1
  shift
  if [ "$LOCAL" = 1 ]; then
    (cd "$REMOTE_DIR" && bash -c "set -a; source ./keys.env; set +a; $*")
  else
    ssh -o BatchMode=yes "$SSH_USER@$host" "cd $REMOTE_DIR && set -a && source ./keys.env && set +a && $*"
  fi
}

keys() {
  printf 'AWS_ACCESS_KEY_ID=%q\nAWS_SECRET_ACCESS_KEY=%q\nAWS_REGION=%q\n' "${AWS_ACCESS_KEY_ID:?}" "${AWS_SECRET_ACCESS_KEY:?}" "${AWS_REGION:-us-east-1}"
  [ -n "${AWS_SESSION_TOKEN:-}" ] && printf 'AWS_SESSION_TOKEN=%q\n' "$AWS_SESSION_TOKEN"
  [ -n "${DATABASE_OBJECTS_ENDPOINT:-}" ] && printf 'DATABASE_OBJECTS_ENDPOINT=%q\n' "$DATABASE_OBJECTS_ENDPOINT"
  return 0
}

machines() {
  printf '%s\n' "${servers[@]}" "${clients[@]}" | sort -u
}

build() {
  (cd "$root" && cargo build --release --locked -p hoie-database --features tls,cluster,objects && cargo build --release --locked -p database-bench --bin bench-standard --features cluster)
}

deploy() {
  if [ "$LOCAL" = 1 ]; then
    mkdir -p "$REMOTE_DIR"
    cp "$root/target/release/database" "$root/target/release/bench-standard" "$REMOTE_DIR/"
    (umask 077 && keys > "$REMOTE_DIR/keys.env")
    return
  fi
  for host in $(machines); do
    ssh -o BatchMode=yes "$SSH_USER@$host" "mkdir -p $REMOTE_DIR && umask 077 && cat > $REMOTE_DIR/keys.env" < <(keys)
    scp -q "$root/target/release/database" "$root/target/release/bench-standard" "$SSH_USER@$host:$REMOTE_DIR/"
  done
}

# The address of server n, and its port: one port each where they share
# a machine.
address() {
  local n=$1
  if [ "$LOCAL" = 1 ]; then echo "127.0.0.1:$((PORT + n))"; else echo "${servers[$n]}:$PORT"; fi
}

router() {
  local n=$1
  if [ "$LOCAL" = 1 ]; then echo "127.0.0.1:$((ROUTER_PORT + n))"; else echo "${clients[$n]}:$ROUTER_PORT"; fi
}

down() {
  for host in $(machines); do
    on "$host" 'for file in run/*.pid; do [ -e "$file" ] || continue; pid=$(cat "$file"); kill "$pid" 2>/dev/null; for _ in $(seq 300); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done; kill -9 "$pid" 2>/dev/null; rm -f "$file"; done; true'
  done
  # What they kept on their volumes is the last run's.
  for n in "${!servers[@]}"; do
    on "${servers[$n]}" "rm -rf $DATA_DIR/$n"
  done
}

# Starts servers 0..N-1 and a router on each client machine, for a run
# under a prefix of its own.
up() {
  local count=$1 run=$2
  [ "$count" -le "${#servers[@]}" ] || { echo "$count servers asked for, ${#servers[@]} listed in SERVERS" >&2; exit 2; }
  down
  local place="$PLACE/$run"
  for ((n = 0; n < count; n++)); do
    on "${servers[$n]}" "mkdir -p run $DATA_DIR/$n && { \
      DATABASE_DATA=$DATA_DIR/$n DATABASE_LISTEN=0.0.0.0:$(address "$n" | cut -d: -f2) DATABASE_NODE=$(address "$n") \
      DATABASE_ADMIN_PASSWORD=$ADMIN_PASSWORD DATABASE_ARCHIVE=$place/archive DATABASE_CLUSTER=$place/cluster \
      DATABASE_IDLE_SECONDS=0 DATABASE_WARM_MB=0 DATABASE_PAGES_MB=$PAGES_MB DATABASE_CACHE_MB=$CACHE_MB DATABASE_BALANCE_SECONDS=0 \
      nohup ./database serve < /dev/null > run/server-$n.log 2>&1 & echo \$! > run/server-$n.pid; }"
  done
  # The routers once every server is in the catalog: a router places
  # each part of a sharded database on the server with the fewest.
  sleep "${SETTLE_SECONDS:-5}"
  for n in "${!clients[@]}"; do
    on "${clients[$n]}" "mkdir -p run && { DATABASE_LISTEN=0.0.0.0:$(router "$n" | cut -d: -f2) DATABASE_CLUSTER=$place/cluster \
      nohup ./database route < /dev/null > run/router-$n.log 2>&1 & echo \$! > run/router-$n.pid; }"
  done
  sleep 2
}

servers_at() {
  local count=$1 list=()
  for ((n = 0; n < count; n++)); do list+=("$(address "$n")"); done
  local IFS=,
  echo "${list[*]}"
}

# YCSB A and F on N servers: the records loaded once, from the first
# client machine, then the workloads from every client machine at once.
# 128 shards on 3 servers or 12 alike (a power of two, as a sharded
# database's are): 42 or 43 on each of 3, 10 or 11 on each of 12, so
# that no server has much more than its share at either size.
# Prints each machine's table and the durable writes a second of all.
g2() {
  local count=$1 run
  run="g2-$count-$(date +%Y%m%d-%H%M%S)"
  up "$count" "$run"
  local common="BENCH_ROUTER=$(router 0) BENCH_ADMIN_PASSWORD=$ADMIN_PASSWORD BENCH_SHARDS=${G2_SHARDS:-128} BENCH_YCSB_RECORDS=${G2_RECORDS:-10000000}"
  on "${clients[0]}" "$common BENCH_YCSB_WORKLOADS=none ./bench-standard --ycsb --only sharded" > "$results/$run-load.md"
  local pids=()
  for n in "${!clients[@]}"; do
    on "${clients[$n]}" "BENCH_ROUTER=$(router "$n") ${common#BENCH_ROUTER=* } BENCH_YCSB_LOADED=1 BENCH_YCSB_WORKLOADS=A,F BENCH_CLIENT=$n \
      BENCH_YCSB_OPERATIONS=${G2_OPERATIONS:-2000000} BENCH_CONNECTIONS=${G2_CONNECTIONS:-64} ./bench-standard --ycsb --only sharded" > "$results/$run-client-$n.md" &
    pids+=($!)
  done
  for pid in "${pids[@]}"; do wait "$pid"; done
  echo "G2 on $count servers ($run):"
  # A rate is a second; half of each is writes: A's updates, F's
  # read-modify-writes.
  for workload in A F; do
    awk -v w="$workload" -F'|' '$2 ~ "^ "w":" { split($3, rate, " "); total += rate[1] } END { printf "  %s: %.0f requests a second, %.0f durable writes a second\n", w, total, total / 2 }' "$results/$run"-client-*.md
  done | tee "$results/$run-total.txt"
  down
}

# G1: a terabyte (G1_GB) in one database on N servers that keep a tenth
# of it each at most (PAGES_MB), its archive in the store.
g1() {
  local count=$1 run
  run="g1-$count-$(date +%Y%m%d-%H%M%S)"
  up "$count" "$run"
  on "${clients[0]}" "BENCH_ROUTER=$(router 0) BENCH_SERVERS_AT=$(servers_at "$count") BENCH_ADMIN_PASSWORD=$ADMIN_PASSWORD \
    BENCH_BIG_GB=${G1_GB:-1000} BENCH_SHARDS=${G1_SHARDS:-64} BENCH_CONNECTIONS=${G1_CONNECTIONS:-64} ./bench-standard --big" | tee "$results/$run.md"
  for ((n = 0; n < count; n++)); do
    on "${servers[$n]}" "du -sm $DATA_DIR/$n | cut -f1 | sed 's/^/  server $n volume, MB: /'"
  done | tee -a "$results/$run.md"
  down
}

# The durable write rate at the larger size against the smaller, from
# the newest run of each: G2 asks 3.2 times from 3 servers to 12.
ratio() {
  local small=${1:-3} large=${2:-12}
  for workload in A F; do
    local low high
    low=$(ls -t "$results"/g2-"$small"-*-total.txt | head -1 | xargs awk -v w="$workload" '$1 == w":" { print $6 }')
    high=$(ls -t "$results"/g2-"$large"-*-total.txt | head -1 | xargs awk -v w="$workload" '$1 == w":" { print $6 }')
    awk -v w="$workload" -v a="$low" -v b="$high" -v s="$small" -v l="$large" 'BEGIN { printf "G2, %s: %.0f durable writes a second on %d servers, %.0f on %d: %.2f times, where G2 asks 3.2 from 3 to 12\n", w, b, l, a, s, b / a }'
  done | tee "$results/g2-ratio.txt"
}

case "${1:-}" in
  build) build ;;
  deploy) deploy ;;
  up) up "${2:?how many servers}" "by-hand-$(date +%Y%m%d-%H%M%S)" ;;
  down) down ;;
  g1) g1 "${2:-${#servers[@]}}" ;;
  g2) g2 "${2:?how many servers}" ;;
  ratio) ratio "${2:-3}" "${3:-12}" ;;
  all) g2 3 && g2 12 && ratio && g1 12 ;;
  *) sed -n '2,20p' "$0" >&2; exit 2 ;;
esac
