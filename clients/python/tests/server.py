"""A real server for the integration tests: the `database` binary on an
empty data directory and a free port, stopped and removed afterwards.

The binary is ``$DATABASE_BIN`` if that is set, and otherwise
``target/debug/database`` of this repository, built with TLS, which the
tests ask of it (``cargo build --features tls -p hoie-database``). With neither
there, the tests that need a server are skipped; with ``DATABASE_BIN`` set to something that is not there, they
fail, so that CI cannot pass by testing nothing.

With ``DATABASE_TEST_EMBEDDED`` set there is no server: the same tests
run against a directory held in this process by the package ``hoie-database``,
built in ``bindings/python`` and installed where this Python finds it,
and the tests about what only a server has are skipped.
"""

from __future__ import annotations

import os
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from typing import Dict, Optional

from hoie_database_client import Client, Config, DbError, Tls

EMBEDDED = bool(os.environ.get("DATABASE_TEST_EMBEDDED"))

#: Why a test about what only a server has does not run.
SERVER_ALONE = "only a server has this, and with DATABASE_TEST_EMBEDDED there is none"

ADMIN_PASSWORD = "admin-password"
PASSWORD = "test-password"

REPOSITORY = Path(__file__).resolve().parents[3]


def binary() -> Optional[Path]:
    named = os.environ.get("DATABASE_BIN")
    if named:
        path = Path(named)
        if not path.is_file():
            raise FileNotFoundError(f"DATABASE_BIN names {named}, which is not there")
        return path
    built = REPOSITORY / "target" / "debug" / "database"
    return built if built.is_file() else None


def fixture(name: str) -> str:
    """A file of ``protocol/fixtures/tls``: the test authority ``ca.pem``,
    the server's ``server.pem`` and ``server.key`` signed by it, and a
    stranger's."""
    return str(REPOSITORY / "protocol" / "fixtures" / "tls" / name)


_FIRST_PORT = 20_000
_PORTS = 10_000
_given = 0


def free_port() -> int:
    """A port for a server, which is told its port before it starts. Not
    one the system gives when asked for any (port 0): those it also gives
    to every connection a client makes, so one asked for and given up
    could be taken again before the server bound it. These are below the
    range the system gives from (32768 up on Linux, 49152 up on macOS),
    each is given once in a process, and a process begins where its
    number puts it."""
    global _given
    for _ in range(_PORTS):
        port = _FIRST_PORT + (os.getpid() * 7919 + _given) % _PORTS
        _given += 1
        # Something else on this machine may hold it.
        with socket.socket() as probe:
            try:
                probe.bind(("127.0.0.1", port))
            except OSError:
                continue
        return port
    raise RuntimeError(f"no port between {_FIRST_PORT} and {_FIRST_PORT + _PORTS} is free")


class Server:
    def __init__(self, tls: Optional[str] = None, archive: bool = False, socket: bool = False, certificate: str = "server", cluster: bool = False) -> None:
        """With ``tls``, ``"required"`` or ``"optional"``, the server
        serves TLS with the fixtures' certificate named ``certificate``
        (its ``.pem`` and ``.key``), and connections in the clear only
        where TLS is optional. With ``archive``, it keeps its
        log in an archive beside its data (``DATABASE_ARCHIVE``); with
        ``socket``, it listens on a Unix domain socket there as well
        (``DATABASE_SOCKET``), whose path is then ``self.socket``. With
        ``cluster``, it is the one server of a cluster, whose catalog is
        beside its data too (``DATABASE_CLUSTER``, and ``DATABASE_NODE``
        for its own address), and it has the archive a cluster needs."""
        self.tls = tls
        self.archive = archive or cluster
        self.cluster = cluster
        self.certificate = certificate
        path = binary()
        if path is None:
            raise unittest.SkipTest("no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN")
        self.path = path
        self.dir = tempfile.mkdtemp(prefix="database-python-test-")
        self.socket = os.path.join(self.dir, "database.sock") if socket else None
        self.port = free_port()
        self.log = open(os.path.join(self.dir, "server.log"), "ab")
        self._start()

    def _environment(self) -> Dict[str, str]:
        environment = dict(os.environ, DATABASE_ADMIN_PASSWORD=ADMIN_PASSWORD, DATABASE_DATA=os.path.join(self.dir, "data"), DATABASE_LISTEN=f"127.0.0.1:{self.port}")
        for variable in ("DATABASE_ARCHIVE", "DATABASE_SOCKET", "DATABASE_CLUSTER"):
            environment.pop(variable, None)
        if self.archive:
            environment.update(DATABASE_ARCHIVE=os.path.join(self.dir, "archive"))
        if self.cluster:
            environment.update(DATABASE_CLUSTER=os.path.join(self.dir, "cluster"), DATABASE_NODE=f"127.0.0.1:{self.port}")
        if self.socket is not None:
            environment.update(DATABASE_SOCKET=self.socket)
        if self.tls:
            environment.update(DATABASE_TLS_CERT=fixture(f"{self.certificate}.pem"), DATABASE_TLS_KEY=fixture(f"{self.certificate}.key"), DATABASE_TLS=self.tls)
        return environment

    def _start(self) -> None:
        self.process = subprocess.Popen([str(self.path), "serve"], env=self._environment(), stdout=self.log, stderr=self.log)
        deadline = time.monotonic() + 60
        while True:
            try:
                self.admin().close()
                break
            except DbError:
                if self.process.poll() is not None or time.monotonic() > deadline:
                    self.stop()
                    raise RuntimeError("the server did not start; its log:\n" + self.read_log()) from None
                time.sleep(0.05)

    def read_log(self) -> str:
        try:
            with open(os.path.join(self.dir, "server.log"), errors="replace") as f:
                return f.read()
        except OSError:
            return ""

    def config(self, database: str = "", password: str = PASSWORD, clear: bool = False) -> Config:
        """Over TLS, verified against the fixtures' authority (or, for
        another certificate than ``server``, trusting exactly that one), if
        the server serves it and ``clear`` does not say otherwise."""
        trust = Tls(ca=fixture("ca.pem")) if self.certificate == "server" else Tls(cert=fixture(f"{self.certificate}.pem"))
        tls = trust if self.tls and not clear else None
        return Config("127.0.0.1", self.port, database, password if database else ADMIN_PASSWORD, tls=tls)

    def admin(self) -> Client:
        """A client with the administrator's password, on no database."""
        return Client.connect(self.config())

    def client(self, database: str, **settings: float) -> Client:
        """A client on the named database, which is created if it is not
        there yet."""
        admin = self.admin()
        admin.admin.create_database_if_not_exists(database, PASSWORD)
        admin.close()
        config = self.config(database)
        for name, value in settings.items():
            setattr(config, name, value)
        return Client.connect(config)

    def _stop_process(self) -> None:
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
            try:
                self.process.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()

    def restart(self) -> None:
        """Stops the server and starts it again on the same files and port:
        every connection made before is closed."""
        self._stop_process()
        self._start()

    def stop(self) -> None:
        self._stop_process()
        self.log.close()
        shutil.rmtree(self.dir, ignore_errors=True)


class InProcess:
    """No server: the directory of one, held in this process by the
    package ``hoie-database``."""

    def __init__(self) -> None:
        import hoie_database

        self.dir = tempfile.mkdtemp(prefix="database-python-test-")
        self.here = hoie_database.open(os.path.join(self.dir, "data"))

    def admin(self) -> Client:
        return self.here.admin()

    def client(self, database: str, **settings: float) -> Client:
        return self.here.database(database, **settings)

    def stop(self) -> None:
        self.here.close()
        shutil.rmtree(self.dir, ignore_errors=True)
