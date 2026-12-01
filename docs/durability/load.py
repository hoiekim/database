"""Durable inserts from several connections, for the kill experiment of
run.sh, against this server or against Postgres.

    load.py run    ours|pg <port> <pid of the server> <seconds> <round>
    load.py verify ours|pg <port>

`run` inserts single rows, each its own commit, from 8 connections; after
<seconds> it sends SIGKILL to the server and appends every key whose
insert was acknowledged to ./acked.txt. `verify` reads the table back and
compares: an acknowledged key that is missing is a lost commit, and the
exit status says so.

For Postgres the connections are `psql` processes fed one statement at a
time ($PSQL is the command, with its connection options), so that no
driver need be installed: a key counts as acknowledged when psql has
printed the row its `insert .. returning` gave back.
"""
import os
import shlex
import signal
import subprocess
import sys
import threading
import time

WORKERS = 8


def run(which, port, pid, seconds, rnd):
    acked = [[] for _ in range(WORKERS)]
    stop = threading.Event()

    def ours(w):
        from hoie_database_client import Client, Insert
        db = Client.connect(f"database://shop:secret@127.0.0.1:{port}?pool=1")
        n = 0
        while not stop.is_set():
            key = rnd * 1_000_000_000 + w * 10_000_000 + n
            try:
                db.insert(Insert.into("k").set("id", key))
            except Exception:
                return
            acked[w].append(key)
            n += 1

    def pg(w):
        psql = subprocess.Popen(shlex.split(os.environ["PSQL"]), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1)
        n = 0
        while not stop.is_set():
            key = rnd * 1_000_000_000 + w * 10_000_000 + n
            try:
                psql.stdin.write(f"insert into k values ({key}) returning id;\n")
                psql.stdin.flush()
                line = psql.stdout.readline()
            except Exception:
                return
            if line.strip() != str(key):
                return
            acked[w].append(key)
            n += 1

    threads = [threading.Thread(target=ours if which == "ours" else pg, args=(w,)) for w in range(WORKERS)]
    for t in threads:
        t.start()
    time.sleep(seconds)
    os.kill(pid, signal.SIGKILL)
    stop.set()
    for t in threads:
        t.join()
    with open("acked.txt", "a") as f:
        for keys in acked:
            for key in keys:
                f.write(f"{key}\n")
    print(f"round {rnd}: SIGKILL to pid {pid} after {seconds:g} s of load; {sum(len(a) for a in acked)} inserts acknowledged")


def verify(which, port):
    acked = set(int(line) for line in open("acked.txt"))
    if which == "ours":
        from hoie_database_client import Client, Query
        db = Client.connect(f"database://shop:secret@127.0.0.1:{port}")
        have = set(row["id"] for row in db.query(Query.table("k")))
    else:
        out = subprocess.run(shlex.split(os.environ["PSQL"]) + ["-c", "select id from k"], capture_output=True, text=True).stdout
        have = set(int(line) for line in out.split())
    lost = acked - have
    print(f"         after the restart: {len(have)} rows; {len(acked)} acknowledged so far, {len(lost)} of them missing; {len(have - acked)} present that were in flight at a kill")
    return 1 if lost else 0


if __name__ == "__main__":
    if sys.argv[1] == "run":
        run(sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), float(sys.argv[5]), int(sys.argv[6]))
    else:
        sys.exit(verify(sys.argv[2], int(sys.argv[3])))
