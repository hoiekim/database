"""The Python client's side of bench/clients/across.py: the client is the
package at sys.argv[1]."""

import sys
import time

sys.path.insert(0, sys.argv[1])
from hoie_database_client import Client, Update, col  # noqa: E402

port, runs, warm, shape = int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
db = Client.connect(f"database://bank:secret@127.0.0.1:{port}")
ids = [1, 2] if shape == "two" else [1]


def work(tx):
    for id_ in ids:
        tx.get("accounts", [id_])
    for id_ in ids:
        tx.update(Update.table("accounts").key([id_]).set("balance", col("balance") + 1))


for _ in range(warm):
    db.transaction(work)
times = []
for _ in range(runs):
    start = time.perf_counter_ns()
    db.transaction(work)
    times.append((time.perf_counter_ns() - start) / 1000)
db.close()
times.sort()
print(f"{times[len(times) // 2]:.1f} {times[int(len(times) * 0.99)]:.1f}")
