#!/usr/bin/env python3
"""What a transaction of a sharded database costs a client of each
language, as each client of a checkout runs it.

Starts a server of one node of a cluster (``--server``, built with its
``cluster`` feature), or with ``--servers N`` N such servers sharing a
catalog and a router in front of them, which the clients connect
through, for each checkout: of the binary ``--server-of NAME=BINARY``
names for it, or else ``--server``, so that checkouts of different
protocol versions are each measured against their own server. On each
it makes the database ``bank`` of four shards with a
table ``accounts`` split by ``id``, and runs each client of each checkout
given (``--checkout NAME=PATH``, its clients built there as below) the
same two transactions, one after another on one connection: one that
reads accounts 1 and 2, in shards 2 and 1, and writes both, and one that
reads and writes account 1 alone. Each is run ``--warm`` times, then
``--runs`` times timed; the checkouts take turns, ``--rounds`` times
over. Printed for each: the median and the 99th percentile of a
transaction's time in microseconds, and the CPU of the servers and the
router for one, all as the middle of the rounds.

A checkout's clients are built first: ``npm run build`` in
``clients/typescript``, ``mvn -q compile`` in ``clients/java``, and
``cmake -S clients/cpp -B clients/cpp/build/bench -DCMAKE_BUILD_TYPE=Release
-DHOIE_DATABASE_TLS=OFF && cmake --build clients/cpp/build/bench --target
hoie_database_client``. The Rust, Go and C# programs are built here
against the checkout's sources, and Python runs them as they are. Swift is not
measured: its programs would be the same requests.
"""

from __future__ import annotations

import argparse
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TICK = os.sysconf("SC_CLK_TCK")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def cpu_seconds(pid: int) -> float:
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / TICK


def programs(name: str, root: Path, work: Path) -> dict[str, list[str]]:
    """The command that runs each client's program of checkout `root`,
    before its last four arguments: port, runs, warm, shape."""
    out: dict[str, list[str]] = {}
    clients = root / "clients"
    out["typescript"] = ["node", str(HERE / "across.mjs"), str(clients / "typescript")]
    out["python"] = [sys.executable, str(HERE / "across_client.py"), str(clients / "python")]

    go = work / f"go-{name}"
    shutil.copytree(HERE / "go", go)
    (go / "go.mod").write_text(
        "module across\n\ngo 1.22\n\nrequire github.com/hoiekim/database/clients/go v0.0.0\n\n"
        f"replace github.com/hoiekim/database/clients/go => {clients / 'go'}\n"
    )
    subprocess.run(["go", "mod", "tidy"], cwd=go, check=True, capture_output=True)
    subprocess.run(["go", "build", "-o", "across"], cwd=go, check=True)
    out["go"] = [str(go / "across")]

    java = work / f"java-{name}"
    java.mkdir()
    classes = clients / "java" / "target" / "classes"
    subprocess.run(["javac", "-cp", str(classes), "-d", str(java), str(HERE / "Across.java")], check=True)
    out["java"] = ["java", "-cp", f"{java}:{classes}", "Across"]

    csharp = work / f"csharp-{name}"
    shutil.copytree(HERE / "csharp", csharp)
    subprocess.run(
        ["dotnet", "build", "-c", "Release", "-o", str(csharp / "out"), f"-p:ClientProject={clients / 'csharp' / 'src' / 'Hoie.Database.Client' / 'Hoie.Database.Client.csproj'}"],
        cwd=csharp, check=True, capture_output=True,
    )
    out["csharp"] = ["dotnet", str(csharp / "out" / "Across.dll")]

    rust = work / f"rust-{name}"
    shutil.copytree(HERE / "rust", rust)
    (rust / "Cargo.toml").write_text(
        '[package]\nname = "across"\nversion = "0.0.0"\nedition = "2021"\n\n[workspace]\n\n'
        f'[dependencies]\nhoie-database-client = {{ path = "{clients / "rust"}", features = ["cluster"] }}\n'
        'tokio = { version = "1", features = ["macros", "rt"] }\n\n[profile.release]\nlto = "fat"\ncodegen-units = 1\n'
    )
    subprocess.run(["cargo", "build", "--release", "-q"], cwd=rust, check=True, env=dict(os.environ, CARGO_TARGET_DIR=str(rust / "target")))
    out["rust"] = [str(rust / "target" / "release" / "across")]

    cpp = work / f"cpp-{name}"
    library = clients / "cpp" / "build" / "bench" / "libhoie_database_client.a"
    subprocess.run(["g++", "-std=c++20", "-O2", "-I", str(clients / "cpp" / "include"), str(HERE / "across.cpp"), str(library), "-lpthread", "-o", str(cpp)], check=True)
    out["cpp"] = [str(cpp)]
    return out


SETUP = """
import sys, time
sys.path.insert(0, sys.argv[1])
from hoie_database_client import Client, ColumnDef, Insert, TableDef, Type
for _ in range(100):
    try:
        admin = Client.connect(f"database://:admin@127.0.0.1:{sys.argv[2]}")
        break
    except Exception:
        time.sleep(0.1)
admin.admin.create_sharded_database("bank", "secret", 4)
bank = Client.connect(f"database://bank:secret@127.0.0.1:{sys.argv[2]}")
bank.create_sharded_table(TableDef("accounts").column(ColumnDef("id", Type.INT)).column(ColumnDef("balance", Type.INT)).primary_key(["id"]), ["id"])
for id_ in (1, 2):
    bank.insert(Insert.into("accounts").set("id", id_).set("balance", 0))
bank.close()
admin.close()
"""


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server", required=True)
    parser.add_argument("--server-of", action="append", default=[], help="NAME=BINARY: the server a checkout is measured against")
    parser.add_argument("--checkout", action="append", required=True, help="NAME=PATH")
    parser.add_argument("--runs", type=int, default=2000)
    parser.add_argument("--warm", type=int, default=300)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--only", default="rust,typescript,python,go,java,csharp,cpp")
    parser.add_argument("--servers", type=int, default=0, help="servers behind a router; 0 for one server and no router")
    args = parser.parse_args()
    checkouts = [(n, Path(p).resolve()) for n, p in (c.split("=", 1) for c in args.checkout)]
    server_of = dict(c.split("=", 1) for c in args.server_of)
    only = args.only.split(",")

    with tempfile.TemporaryDirectory(prefix="across-") as tmp:
        work = Path(tmp)
        commands = {name: programs(name, root, work) for name, root in checkouts}
        processes: dict[str, list[subprocess.Popen[bytes]]] = {name: [] for name, _ in checkouts}
        ports: dict[str, int] = {}

        def start(checkout: str, how: str, port: int, n: int) -> None:
            env = dict(
                os.environ,
                DATABASE_ADMIN_PASSWORD="admin",
                DATABASE_DATA=str(work / checkout / f"data{n}"),
                DATABASE_LISTEN=f"127.0.0.1:{port}",
                DATABASE_ARCHIVE=str(work / checkout / "archive"),
                DATABASE_CLUSTER=str(work / checkout / "cluster"),
                DATABASE_NODE=f"127.0.0.1:{port}",
                # No shard is moved for its load while the clients are
                # measured, which would put the move in one side's figures.
                DATABASE_BALANCE_SECONDS="0",
            )
            server = server_of.get(checkout, args.server)
            processes[checkout].append(subprocess.Popen([server, how], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))

        def spent(checkout: str) -> float:
            return sum(cpu_seconds(p.pid) for p in processes[checkout])

        try:
            for name, root in checkouts:
                (work / name / "archive").mkdir(parents=True)
                ports[name] = port = free_port()
                if args.servers == 0:
                    start(name, "serve", port, 0)
                else:
                    for n in range(args.servers):
                        start(name, "serve", free_port(), n)
                    time.sleep(1)
                    start(name, "route", port, args.servers)
                # Made by the checkout's own client, which speaks its server's version.
                subprocess.run([sys.executable, "-c", SETUP, str(root / "clients" / "python"), str(port)], check=True)

            print(f"{'client':<12}{'shape':<6}{'checkout':<10}{'median µs':>11}{'p99 µs':>10}{'servers µs':>11}")
            for client in only:
                for shape in ("two", "one"):
                    rounds: dict[str, list[tuple[float, float, float]]] = {name: [] for name, _ in checkouts}
                    for _ in range(args.rounds):
                        for name, _ in checkouts:
                            before = spent(name)
                            done = subprocess.run(commands[name][client] + [str(ports[name]), str(args.runs), str(args.warm), shape], capture_output=True, text=True)
                            if done.returncode != 0:
                                sys.exit(f"{client} of {name} failed:\n{done.stderr}")
                            cpu = (spent(name) - before) / (args.runs + args.warm) * 1e6
                            median, p99 = (float(x) for x in done.stdout.split())
                            rounds[name].append((median, p99, cpu))
                    for name, _ in checkouts:
                        got = rounds[name]
                        print(f"{client:<12}{shape:<6}{name:<10}{statistics.median(r[0] for r in got):>11.0f}{statistics.median(r[1] for r in got):>10.0f}{statistics.median(r[2] for r in got):>11.0f}", flush=True)
        finally:
            for started in processes.values():
                for process in started:
                    process.terminate()
                    process.wait()


if __name__ == "__main__":
    main()
