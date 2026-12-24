#!/usr/bin/env bash
# Every step of run.sh at a small scale on this one machine, against a
# MinIO server started here: each "machine" a process, each server with
# a port and a directory of its own. What it shows is that the steps run
# and their figures come out, not the figures, which are one machine's.
#
#   MINIO=/path/to/minio bench/cluster/check-here.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
work=${WORK:-$(mktemp -d)}
: "${MINIO:?a minio binary}"
port=${MINIO_PORT:-19000}
export MINIO_ROOT_USER=check-here MINIO_ROOT_PASSWORD=check-here-secret
"$MINIO" server --quiet --address "127.0.0.1:$port" "$work/minio" > "$work/minio.log" 2>&1 &
minio=$!
trap 'kill $minio 2>/dev/null; LOCAL=1 CLUSTER_ENV=$work/machines.env "$here/run.sh" down 2>/dev/null || true' EXIT
# The bucket, made by a signed PUT of its name, once MinIO takes one.
for _ in $(seq 100); do
  curl -sf --aws-sigv4 "aws:amz:us-east-1:s3" --user "$MINIO_ROOT_USER:$MINIO_ROOT_PASSWORD" -X PUT "http://127.0.0.1:$port/bench" > /dev/null && break
  sleep 0.2
done
cat > "$work/machines.env" <<ENV
SERVERS="here here here here"
CLIENTS="here here"
REMOTE_DIR=$work/machine
DATA_DIR=$work/data
PORT=25432
ROUTER_PORT=26432
PLACE=s3://bench/check
AWS_ACCESS_KEY_ID=$MINIO_ROOT_USER
AWS_SECRET_ACCESS_KEY=$MINIO_ROOT_PASSWORD
DATABASE_OBJECTS_ENDPOINT=http://127.0.0.1:$port
G1_GB=${G1_GB:-0.3}
G1_CONNECTIONS=4
G1_SHARDS=4
PAGES_MB=100
G2_SHARDS=8
G2_RECORDS=20000
G2_OPERATIONS=20000
G2_CONNECTIONS=8
CACHE_MB=64
ENV
run() { LOCAL=1 CLUSTER_ENV="$work/machines.env" "$here/run.sh" "$@"; }
[ "${BUILT:-0}" = 1 ] || run build
run deploy
run g2 2
run g2 4
run ratio 2 4
run g1 4
echo "done: $work"
