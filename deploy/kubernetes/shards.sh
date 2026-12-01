#!/bin/sh
# Where each database is, among the shards of deploy/kubernetes/database.yaml.
#
#   shards.sh [-n <namespace>] list                 every database, the shard it is on, and where its name leads
#   shards.sh [-n <namespace>] create <name> [--on <shard>]
#                                                   create a database on the shard with the fewest, or the one named;
#                                                   its password from DATABASE_PASSWORD
#   shards.sh [-n <namespace>] move <name> <shard>  move a database to another shard
#   shards.sh [-n <namespace>] drop <name>
#   shards.sh [-n <namespace>] sync                 make every database's name lead to the shard that has it
#
# A shard is a number: 0 is the pod database-0. A database is on one
# shard, and that shard's data directory is the only record of it. What
# this keeps beside it is a name for each database, db-<name>, that
# leads to its shard (a Service of type ExternalName), so that an
# application's URL does not change when its database moves:
#
#   database://<name>:<password>@db-<name>.<namespace>.svc.cluster.local:5454
#
# `sync` makes the names from what the shards hold, and can be run at
# any time and again: after a command here that was cut short, it puts
# right what that left. It needs kubectl, with the right to exec in the
# shards' pods and to change Services in the namespace.
#
# docs/OPERATIONS.md, "On Kubernetes", has the rest.
set -eu

KUBECTL=${KUBECTL:-kubectl}
SET=${DATABASE_STATEFULSET:-database}
DOMAIN=${CLUSTER_DOMAIN:-cluster.local}
NAMESPACE=${DATABASE_NAMESPACE:-}

usage() {
    sed -n '4,10p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
}

die() {
    echo "shards: $*" >&2
    exit 1
}

if [ "${1:-}" = "-n" ]; then
    [ $# -ge 2 ] || usage
    NAMESPACE=$2
    shift 2
fi
if [ -z "$NAMESPACE" ]; then
    NAMESPACE=$($KUBECTL config view --minify -o 'jsonpath={..namespace}' 2>/dev/null || true)
    NAMESPACE=${NAMESPACE:-default}
fi

k() {
    $KUBECTL -n "$NAMESPACE" "$@"
}

# The `database` command beside the server of one shard.
on_shard() {
    shard=$1
    shift
    k exec "$SET-$shard" -c database -- database "$@"
}

# What a shard is reached by from another, and what a database's name
# leads to.
host_of() {
    echo "$SET-$1.$SET.$NAMESPACE.svc.$DOMAIN"
}

WORK=$(mktemp -d)
trap 'rm -rf "${WORK:?}"' EXIT

# Asks every shard what it holds. Leaves "<database> <shard>" lines in
# $WORK/held, and the shards that did not answer in $WORK/silent.
survey() {
    SHARDS=$(k get statefulset "$SET" -o 'jsonpath={.spec.replicas}') || die "no StatefulSet $SET in namespace $NAMESPACE"
    : > "$WORK/held"
    : > "$WORK/silent"
    shard=0
    while [ "$shard" -lt "$SHARDS" ]; do
        if on_shard "$shard" list > "$WORK/names" 2> "$WORK/why" < /dev/null; then
            while IFS= read -r there; do
                [ -z "$there" ] || echo "$there $shard" >> "$WORK/held"
            done < "$WORK/names"
        else
            echo "$shard" >> "$WORK/silent"
            echo "shards: shard $shard ($SET-$shard) does not answer: $(tr '\n' ' ' < "$WORK/why")" >&2
        fi
        shard=$((shard + 1))
    done
}

all_answered() {
    [ ! -s "$WORK/silent" ]
}

# The shards a database is on, one a line.
shards_of() {
    awk -v name="$1" '$1 == name { print $2 }' "$WORK/held"
}

# "<database> <shard>" for every name there is, from the Services.
names() {
    k get service -l app.kubernetes.io/name=database,app.kubernetes.io/component=placement \
        -o 'jsonpath={range .items[*]}{.metadata.name}{" "}{.spec.externalName}{"\n"}{end}' |
        while read -r service target; do
            [ -n "$service" ] || continue
            shard=${target%%.*}
            echo "${service#db-} ${shard##*-}"
        done
}

# A database's name is a name in the cluster's DNS too: what a database
# may be called and that cannot be (an underscore, a dash at either end,
# more than 60 characters) gets none.
nameable() {
    case $1 in
    *[!a-z0-9-]* | -* | *- | "") return 1 ;;
    esac
    [ "${#1}" -le 60 ]
}

point() {
    k apply -f - > /dev/null <<EOF
apiVersion: v1
kind: Service
metadata:
  name: db-$1
  labels:
    app.kubernetes.io/name: database
    app.kubernetes.io/component: placement
spec:
  type: ExternalName
  externalName: $(host_of "$2")
EOF
}

url() {
    echo "database://$1:<password>@db-$1.$NAMESPACE.svc.$DOMAIN:5454"
}

# Makes the names what the shards say. Returns 1 if something is left
# that a person has to look at.
reconcile() {
    names > "$WORK/names_now"
    wrong=0
    for name in $(awk '{ print $1 }' "$WORK/held" | sort -u); do
        on=$(shards_of "$name")
        led=$(awk -v name="$name" '$1 == name { print $2 }' "$WORK/names_now")
        case $on in
        *"
"*)
            # What a move cut off at its last step leaves, or a dump
            # restored on a shard while another has the database.
            echo "shards: $name is on shards $(echo "$on" | tr '\n' ' ')at once, and its name ${led:+leads to shard $led}${led:-leads nowhere}." >&2
            if [ -n "$led" ]; then
                echo "shards: the copy on shard $led is the one applications were led to, and wrote to. Look at both, then drop the one that is not wanted: kubectl -n $NAMESPACE exec $SET-<shard> -c database -- database drop $name" >&2
            else
                echo "shards: no name says which of them applications were using. Look at both, then drop the one that is not wanted: kubectl -n $NAMESPACE exec $SET-<shard> -c database -- database drop $name" >&2
            fi
            wrong=1
            continue
            ;;
        esac
        if ! nameable "$name"; then
            echo "shards: $name, on shard $on, cannot be a name in the cluster (a-z, 0-9 and -, at most 60): reach it at $(host_of "$on")" >&2
            continue
        fi
        if [ "$led" != "$on" ]; then
            point "$name" "$on"
            echo "$name: its name now leads to shard $on${led:+, from $led}"
        fi
    done
    # A name whose database no shard has: gone only if every shard said so.
    while read -r name led; do
        [ -z "$(shards_of "$name")" ] || continue
        if all_answered; then
            k delete service "db-$name" > /dev/null < /dev/null
            echo "$name: no shard has it, and its name is removed"
        else
            echo "shards: $name is on no shard that answered, and its name is left leading to shard $led" >&2
            wrong=1
        fi
    done < "$WORK/names_now"
    all_answered || wrong=1
    return $wrong
}

[ $# -ge 1 ] || usage
command=$1
shift

case $command in
list)
    [ $# -eq 0 ] || usage
    survey
    names > "$WORK/names_now"
    for name in $(awk '{ print $1 }' "$WORK/held" | sort -u); do
        on=$(shards_of "$name" | tr '\n' ' ')
        on=${on% }
        led=$(awk -v name="$name" '$1 == name { print $2 }' "$WORK/names_now")
        case $on in
        *" "*) note="on several shards: see \`sync\`" ;;
        *) if [ "$led" = "$on" ]; then note=$(url "$name"); elif [ -n "$led" ]; then note="its name leads to shard $led: run \`sync\`"; else note="has no name: run \`sync\`"; fi ;;
        esac
        echo "$name	shard $on	$note"
    done
    while read -r name led; do
        [ -n "$(shards_of "$name")" ] || echo "$name	on no shard that answered	its name leads to shard $led"
    done < "$WORK/names_now"
    all_answered
    ;;
sync)
    [ $# -eq 0 ] || usage
    survey
    reconcile
    ;;
create)
    [ $# -ge 1 ] || usage
    name=$1
    shift
    to=
    if [ "${1:-}" = "--on" ]; then
        [ $# -eq 2 ] || usage
        to=$2
    elif [ $# -ne 0 ]; then
        usage
    fi
    [ -n "${DATABASE_PASSWORD:-}" ] || die "give the database's password in DATABASE_PASSWORD"
    nameable "$name" || die "$name cannot be a name in the cluster: use a-z, 0-9 and -, at most 60, with no - at either end"
    survey
    # A name must be free on every shard, and only all of them can say.
    all_answered || die "nothing was created: every shard must answer, so that no two come to hold a database of one name"
    [ -z "$(shards_of "$name")" ] || die "database $name already exists, on shard $(shards_of "$name" | tr '\n' ' ')"
    if [ -z "$to" ]; then
        # The shard with the fewest databases, the lowest of those.
        to=0
        fewest=
        shard=0
        while [ "$shard" -lt "$SHARDS" ]; do
            count=$(awk -v shard="$shard" '$2 == shard' "$WORK/held" | wc -l)
            if [ -z "$fewest" ] || [ "$count" -lt "$fewest" ]; then
                fewest=$count
                to=$shard
            fi
            shard=$((shard + 1))
        done
    fi
    case $to in
    *[!0-9]* | "") die "a shard is a number from 0 to $((SHARDS - 1)), not $to" ;;
    esac
    [ "$to" -lt "$SHARDS" ] || die "there is no shard $to: the shards are 0 to $((SHARDS - 1))"
    # The password goes in on stdin: an argument would show in the
    # process lists of this machine and of the pod.
    printf '%s\n' "$DATABASE_PASSWORD" |
        k exec -i "$SET-$to" -c database -- sh -c 'IFS= read -r DATABASE_PASSWORD && export DATABASE_PASSWORD && exec database create "$1"' sh "$name"
    point "$name" "$to"
    echo "$name: created on shard $to"
    url "$name"
    ;;
move)
    [ $# -eq 2 ] || usage
    name=$1
    to=$2
    survey
    case $to in
    *[!0-9]* | "") die "a shard is a number from 0 to $((SHARDS - 1)), not $to" ;;
    esac
    [ "$to" -lt "$SHARDS" ] || die "there is no shard $to: the shards are 0 to $((SHARDS - 1))"
    from=$(shards_of "$name")
    [ -n "$from" ] || die "no shard that answered has a database $name"
    case $from in
    *"
"*) die "$name is on several shards: run \`sync\` and do as it says first" ;;
    esac
    [ "$from" != "$to" ] || die "$name is on shard $to already"
    ! grep -qx "$to" "$WORK/silent" || die "shard $to does not answer: $name was not moved, and is on shard $from"
    # Beside the shard that has it: that server holds the database
    # still, hands it to the other, and drops it only once the other
    # has all of it (`database move`).
    on_shard "$from" move "$name" --to "$SET-$to.$SET" || die "$name was not moved by this. \`shards.sh list\` says where it is; \`shards.sh sync\` makes its name lead there"
    if nameable "$name"; then
        point "$name" "$to"
    fi
    echo "$name: moved from shard $from to shard $to"
    ;;
drop)
    [ $# -eq 1 ] || usage
    name=$1
    survey
    from=$(shards_of "$name")
    [ -n "$from" ] || die "no shard that answered has a database $name"
    case $from in
    *"
"*) die "$name is on several shards: run \`sync\` and do as it says, which names the one to drop" ;;
    esac
    on_shard "$from" drop "$name"
    if nameable "$name"; then
        k delete service "db-$name" --ignore-not-found > /dev/null
    fi
    echo "$name: dropped from shard $from"
    ;;
*)
    usage
    ;;
esac
