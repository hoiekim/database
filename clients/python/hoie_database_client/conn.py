"""Where the server is, one connection to it, and the pool that shares a few."""

from __future__ import annotations

import socket
import ssl
import struct
import threading
import time
from dataclasses import dataclass
from typing import Any, Callable, List, Optional, Protocol, Union
from urllib.parse import unquote_to_bytes

from . import ast, codec
from .errors import DbError, ErrorCode

DEFAULT_PORT = 5454

#: A pooled connection that sat idle this long is pinged before it is
#: trusted with a request: a server restart may have closed it.
_IDLE_CHECK_SECONDS = 20.0

#: The longest one wait on a socket is set to; a socket refuses a timeout
#: of more than about 292 years, and a URL may ask for one. A longer wait
#: is taken in pieces.
_LONGEST_WAIT = 86_400.0

#: What stands between a database's name and a role's in the greeting:
#: ``shop/reader``.
_ROLE_SEPARATOR = "/"


def _lost(what: object) -> DbError:
    return DbError(ErrorCode.CONNECTION, f"connection to the database lost: {what}")


def _decode(text: str) -> str:
    try:
        raw = unquote_to_bytes(text)
        # unquote leaves a bad escape as it is; the server's own client
        # refuses one, and so does this.
        i = text.find("%")
        while i != -1:
            if len(text) < i + 3 or any(c not in "0123456789abcdefABCDEF" for c in text[i + 1 : i + 3]):
                raise ValueError("a bad % escape")
            i = text.find("%", i + 3)
        return raw.decode("utf-8")
    except (ValueError, UnicodeDecodeError) as e:
        raise DbError(ErrorCode.INVALID_REQUEST, f"invalid database URL: {e}") from None


@dataclass
class Tls:
    """How a client that connects over TLS knows the server. A client that
    asks for TLS always verifies whom it reached: there is no setting that
    encrypts without verifying, and none that falls back to an open
    connection, since either would let whoever sits between the two hosts
    read the password."""

    #: A file of PEM certificates: the authorities whose word is taken for
    #: the server's certificate, and no other. ``None`` for the
    #: authorities this system trusts.
    ca: Optional[str] = None
    #: The name the certificate must be for. ``None`` for the host the
    #: client connects to; set when that is not a name the certificate
    #: carries (an address, or a name that only resolves inside a
    #: container network).
    name: Optional[str] = None

    def context(self) -> ssl.SSLContext:
        """What a client's connections are verified against: made once
        for the client, so the authorities are read once."""
        try:
            # This kind of context verifies the certificate and its name,
            # and trusts no authority until it is given one.
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            # The server speaks TLS 1.3 and nothing older.
            context.minimum_version = ssl.TLSVersion.TLSv1_3
            if self.ca is None:
                context.load_default_certs()
            else:
                context.load_verify_locations(cafile=self.ca)
        except (OSError, ValueError) as e:
            where = "" if self.ca is None else f"{self.ca}: "
            raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {where}{e}") from None
        return context


@dataclass
class Config:
    """Where the server is and how to talk to it. Times are in seconds."""

    host: str
    port: int = DEFAULT_PORT
    #: Empty for a connection that only administers the server.
    database: str = ""
    password: str = ""
    #: Connections kept at most. A transaction or a held lock occupies one
    #: until it ends.
    pool_size: int = 8
    connect_timeout: float = 10.0
    #: How long the server may spend on one statement. Zero for no limit
    #: beyond the server's own.
    statement_timeout: float = 60.0
    #: How long a write waits for the database's write lock before it
    #: fails with ``LOCK_TIMEOUT``.
    lock_wait: float = 30.0
    #: Sent to the server in the greeting.
    name: str = ""
    #: The role of the database to connect as, if any: ``password`` is
    #: then the role's, and the client may do what the role was granted
    #: and nothing else. ``None`` connects with the database's own
    #: password, which may do anything in it.
    role: Optional[str] = None
    #: Whether connections are encrypted, and how the server is then
    #: known to be the server. ``None`` sends everything in the clear, the
    #: password included, which is right only on a network nobody else
    #: can listen on. A server may refuse such a connection (its
    #: ``DATABASE_TLS``).
    tls: Optional[Tls] = None

    @staticmethod
    def from_url(url: str) -> "Config":
        """Reads ``database://<database>:<password>@<host>[:<port>][/<database>]``
        with optional ``?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app``
        (times in seconds), and ``&role=reader`` to connect as a role of
        the database, with the role's password in the password's place.
        ``&tls=on`` encrypts the connection and
        verifies the server against the system's certificate authorities;
        ``&tls_ca=<file>`` against the authorities in that file instead;
        ``&tls_name=<name>`` names what the certificate must be for, where
        that is not the host. Each of the last two turns TLS on by itself,
        and ``&tls=off`` is the default: see ``Config.tls``. The database
        may be named before the password or as the path; an
        administrator's URL names none (``database://<password>@<host>``),
        and so can name no role. Percent-encoding is decoded in the
        database, the password and the settings."""

        def bad(why: str) -> DbError:
            return DbError(ErrorCode.INVALID_REQUEST, f"invalid database URL: {why}")

        prefix = "database://"
        if not url.startswith(prefix):
            raise bad("it must start with database://")
        rest, _, query = url[len(prefix) :].partition("?")
        userinfo, at, address = rest.rpartition("@")
        if not at:
            raise bad("no password before the host")
        user, colon, password = userinfo.partition(":")
        if not colon:
            user, password = "", userinfo
        hostport, _, path = address.partition("/")
        host, colon, port_text = hostport.rpartition(":")
        if colon:
            if not port_text.isdigit() or not 0 <= int(port_text) <= 65535:
                raise bad("the port is not a number")
            port = int(port_text)
        else:
            host, port = hostport, DEFAULT_PORT
        if not host:
            raise bad("no host")
        config = Config(host, port, _decode(path if path else user), _decode(password))
        on: Optional[bool] = None
        how = Tls()
        for pair in filter(None, query.split("&")):
            key, eq, raw = pair.partition("=")
            if not eq:
                raise bad("a setting without a value")
            value = _decode(raw)

            def seconds() -> float:
                try:
                    s = float(value)
                except ValueError:
                    s = float("nan")
                # Not NaN, not negative, and no more than a duration holds.
                if not 0 <= s < 2**64:
                    raise bad("a time that is not a number of seconds")
                return s

            if key == "pool":
                if not value.isdigit() or int(value) == 0:
                    raise bad("pool must be a positive number")
                config.pool_size = int(value)
            elif key == "connect_timeout":
                config.connect_timeout = seconds()
            elif key == "statement_timeout":
                config.statement_timeout = seconds()
            elif key == "lock_wait":
                config.lock_wait = seconds()
            elif key == "name":
                config.name = value
            elif key == "tls":
                if value not in ("on", "off"):
                    raise bad("tls must be on or off")
                on = value == "on"
            elif key == "tls_ca":
                if not value:
                    raise bad("tls_ca must be a path")
                how.ca = value
            elif key == "tls_name":
                if not value:
                    raise bad("tls_name must be a name")
                how.name = value
            elif key == "role":
                if not value or not config.database:
                    raise bad("role must be the name of a role, of a database the URL names")
                config.role = value
            else:
                raise bad("an unknown setting")
        # A setting that says how to verify the server is not one to drop
        # quietly: with ``tls=off`` beside it, the URL contradicts itself.
        verifies = how.ca is not None or how.name is not None
        if on is False and verifies:
            raise bad("tls=off beside a setting that only TLS uses")
        if on or verifies:
            config.tls = how
        return config


def _secure(sock: socket.socket, context: ssl.SSLContext, name: str, where: str) -> ssl.SSLSocket:
    """The handshake, over a connection just opened. Returns once the
    server's certificate and its name are verified; ``name`` is a name or
    an address."""

    def failed(why: object) -> DbError:
        return DbError(ErrorCode.CONNECTION, f"the TLS handshake with the database at {where} failed: {why}")

    try:
        return context.wrap_socket(sock, server_hostname=name)
    except socket.timeout:
        raise failed("no answer in time") from None
    except ssl.SSLCertVerificationError as e:
        raise failed(e.verify_message or e) from None
    except (ConnectionError, ssl.SSLEOFError) as e:
        # A server that does not serve TLS takes the handshake for a
        # frame too large to be a greeting, and closes.
        raise failed(f"{e}: the server closed the connection, as one that does not serve TLS does") from None
    except (OSError, ValueError) as e:
        raise failed(e) from None


class Transport(Protocol):
    """A connection to the database that is not a socket to a server: the
    database held in this process, as the package ``hoie-database`` gives it. A
    request goes in as the bytes a client writes to a socket, its frame
    after the frame's length, and the answer comes back as the bytes a
    server writes back: one frame or several, each after its length."""

    def call(self, frame: bytes, timeout: Optional[float]) -> bytes:
        """Answers ``frame``, or raises ``TimeoutError`` once ``timeout``
        seconds have passed without an answer (``None``: no limit). The
        connection is then of no further use."""
        ...

    def close(self) -> None:
        """Ends the connection: its transaction is rolled back and its
        named locks are let go of, as a server does when a socket closes."""
        ...

    # A transport may also have ``begin_serial(lock_wait_ms, timeout)``,
    # which begins a serial transaction (``Client.serial``), waiting up to
    # ``lock_wait_ms`` for the write lock, and is answered as a request
    # that began it would be: with the frame of ``ok`` or of the error. A
    # transport without it has no such transactions, and ``serial`` is
    # ``exclusive`` there.


#: Opens a ``Transport`` for each connection a client makes, in place of
#: a socket to a server.
Connector = Callable[[], Transport]


class _Answered:
    """A ``Transport`` as the socket a connection writes and reads: each
    frame sent is answered before ``sendall`` returns, and the answer is
    read from here."""

    def __init__(self, transport: Transport) -> None:
        self._transport = transport
        self._timeout: Optional[float] = None
        self._answer = memoryview(b"")

    def settimeout(self, timeout: Optional[float]) -> None:
        self._timeout = timeout

    def sendall(self, frame: bytes) -> None:
        try:
            answer = self._transport.call(frame, self._timeout)
        except TimeoutError:
            raise socket.timeout("no answer in time") from None
        self._answer = memoryview(self._answer.tobytes() + answer if self._answer else answer)

    def begin_serial(self, lock_wait_ms: int) -> bool:
        """Begins a serial transaction, its answer read as a sent
        request's is, if the transport can: see ``Transport``."""
        begin = getattr(self._transport, "begin_serial", None)
        if begin is None:
            return False
        try:
            answer = begin(lock_wait_ms, self._timeout)
        except TimeoutError:
            raise socket.timeout("no answer in time") from None
        self._answer = memoryview(self._answer.tobytes() + answer if self._answer else answer)
        return True

    def recv(self, n: int) -> bytes:
        out, self._answer = self._answer[:n].tobytes(), self._answer[n:]
        return out

    def close(self) -> None:
        self._transport.close()


def _open(config: Config, context: Optional[ssl.SSLContext]) -> socket.socket:
    """A socket to the server, secured if ``config`` asks for TLS."""
    where = f"{config.host}:{config.port}"
    host = config.host.strip("[]")
    if config.tls is not None and context is None:
        context = config.tls.context()
    try:
        # A connect that has not succeeded within a day is not going to.
        sock = socket.create_connection((host, config.port), timeout=min(config.connect_timeout, _LONGEST_WAIT))
    except socket.timeout:
        raise DbError(ErrorCode.CONNECTION, f"timed out connecting to the database at {where}") from None
    except OSError as e:
        raise DbError(ErrorCode.CONNECTION, f"cannot reach the database at {where}: {e}") from None
    try:
        # Requests are small and each waits for its answer: never
        # delay one to batch it with the next.
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if config.tls is not None and context is not None:
            # Nothing is sent before the server is known to be the
            # server: the greeting carries the password.
            sock = _secure(sock, context, config.tls.name or host, where)
    except BaseException:
        sock.close()
        raise
    return sock


def _greeting_database(config: Config) -> str:
    """What the greeting names: the database, and the role after it if
    the connection is a role's."""
    return config.database if config.role is None else f"{config.database}{_ROLE_SEPARATOR}{config.role}"


class Conn:
    """One connection: a socket, or a ``Transport``, that carries one
    request at a time."""

    def __init__(self, config: Config, context: Optional[ssl.SSLContext] = None, connector: Optional[Connector] = None) -> None:
        """``context`` is what ``config.tls.context()`` made, for a caller
        that opens more than one connection. With a ``connector``, the
        connection is a ``Transport`` it opens, and the address in
        ``config`` is not used."""
        self.statement_timeout_ms = int(config.statement_timeout * 1000)
        # The server enforces the statement's deadline and answers with
        # an error; this outer limit only catches a server gone silent.
        self.patience = 86_400.0 if config.statement_timeout == 0 else config.statement_timeout + config.lock_wait + 10.0
        #: Set while the stream cannot be trusted to be between two
        #: requests: after an I/O error, a timeout, or a caller that went
        #: away before the answer was read.
        self.broken = False
        #: Set when the server answered ``Unavailable``: the database this
        #: connection was opened on was dropped, replaced or moved to
        #: another server, or takes no requests for now. The connection
        #: is not kept for another request: the next one opens its own,
        #: which finds the database where it now is.
        self.gone = False
        self.last_used = time.monotonic()
        self.sock: Union[socket.socket, _Answered]
        self.sock = _Answered(connector()) if connector is not None else _open(config, context)
        try:
            hello = codec.request(codec.HELLO, codec.PROTOCOL_VERSION, _greeting_database(config), config.password, config.name)
            answer = self._exchange(hello, time.monotonic() + config.connect_timeout)
            if answer.kind != codec.R_HELLO:
                raise _lost("unexpected answer to the greeting")
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        self.broken = True
        try:
            self.sock.close()
        except OSError:
            pass

    def _read(self, n: int, deadline: float) -> bytes:
        chunks: List[bytes] = []
        while n:
            left = deadline - time.monotonic()
            if left <= 0:
                raise _lost("no answer in time")
            self.sock.settimeout(min(left, _LONGEST_WAIT))
            try:
                chunk = self.sock.recv(min(n, 1 << 20))
            except socket.timeout:
                if left > _LONGEST_WAIT:
                    continue
                raise _lost("no answer in time") from None
            except OSError as e:
                raise _lost(e) from None
            if not chunk:
                raise _lost("the server closed the connection")
            chunks.append(chunk)
            n -= len(chunk)
        return b"".join(chunks)

    def send(self, request: ast.Request, deadline: Optional[float] = None) -> None:
        payload = codec.encode_request(request, self.statement_timeout_ms)
        if len(payload) > codec.MAX_FRAME:
            raise DbError(ErrorCode.INVALID_REQUEST, f"a request of {len(payload)} bytes is larger than the {codec.MAX_FRAME} allowed")
        if self.broken:
            # An earlier call that was abandoned midway left its answer
            # unread: the next answer read would be that one.
            raise _lost("an earlier request on this connection was abandoned before its answer was read")
        self.broken = True
        self.sock.settimeout(min(max(0.001, (deadline or time.monotonic() + self.patience) - time.monotonic()), _LONGEST_WAIT))
        try:
            self.sock.sendall(struct.pack("<I", len(payload)) + payload)
        except socket.timeout:
            raise _lost("the request could not be sent in time") from None
        except OSError as e:
            raise _lost(e) from None

    def begin_serial(self, lock_wait_ms: int) -> bool:
        """Begins a serial transaction (``Client.serial``) if the
        connection is one that can: to a database held in this process,
        over a ``Transport`` with ``begin_serial``. Returns whether it did;
        an error that refused it is raised, and leaves the connection
        usable."""
        if not isinstance(self.sock, _Answered) or getattr(self.sock._transport, "begin_serial", None) is None:
            return False
        if self.broken:
            raise _lost("an earlier request on this connection was abandoned before its answer was read")
        self.broken = True
        deadline = time.monotonic() + self.patience
        self.sock.settimeout(min(deadline - time.monotonic(), _LONGEST_WAIT))
        try:
            self.sock.begin_serial(lock_wait_ms)
        except socket.timeout:
            raise _lost("no answer in time") from None
        except OSError as e:
            raise _lost(e) from None
        response = self.receive(deadline)
        self.settle()
        if response.kind == codec.R_ERROR:
            if response.value.code == ErrorCode.UNAVAILABLE:
                self.gone = True
            raise response.value
        if response.kind != codec.R_OK:
            raise _lost("unexpected answer to the beginning of a serial transaction")
        return True

    def receive(self, deadline: Optional[float] = None) -> ast.Response:
        """Reads one frame. The connection stays marked broken until the
        caller has read the last frame of the answer and calls ``settle``."""
        if deadline is None:
            deadline = time.monotonic() + self.patience
        (length,) = struct.unpack("<I", self._read(4, deadline))
        if length > codec.MAX_FRAME:
            raise _lost("the server sent a frame larger than allowed")
        try:
            return codec.decode_response(self._read(length, deadline))
        except codec.ProtocolError as e:
            raise _lost(e.message) from None

    def settle(self) -> None:
        self.broken = False
        self.last_used = time.monotonic()

    def _exchange(self, request: ast.Request, deadline: float) -> ast.Response:
        self.send(request, deadline)
        merged: Optional[ast.RowSet] = None
        while True:
            response = self.receive(deadline)
            if response.kind == codec.R_ROWS:
                rows: ast.RowSet = response.value
                if merged is not None:
                    # A result in several frames: the first frame's head,
                    # every frame's rows.
                    merged.rows.extend(rows.rows)
                    rows = merged
                if response.more:
                    merged = rows
                    continue
                self.settle()
                return ast.Response(codec.R_ROWS, rows)
            self.settle()
            if response.kind == codec.R_ERROR:
                if response.value.code == ErrorCode.UNAVAILABLE:
                    self.gone = True
                raise response.value
            return response

    def call(self, request: ast.Request) -> ast.Response:
        """Sends a request and reads its whole answer. An error from the
        server is raised and leaves the connection usable."""
        return self._exchange(request, time.monotonic() + self.patience)


class Lease:
    """A connection out of the pool. Released, it goes back, unless it is
    broken or still holds a transaction or a lock, in which case it is
    closed and the server undoes what it held."""

    def __init__(self, pool: "Pool", conn: Conn, generation: int) -> None:
        self._pool = pool
        self._generation = generation
        self.conn: Optional[Conn] = conn
        #: The server holds state for this connection: an open
        #: transaction or a named lock.
        self.held = False

    def release(self) -> None:
        conn, self.conn = self.conn, None
        if conn is not None:
            self._pool._release(conn, not conn.broken and not conn.gone and not self.held, self._generation)

    def __enter__(self) -> Conn:
        assert self.conn is not None
        return self.conn

    def __exit__(self, *exc: Any) -> None:
        self.release()

    def __del__(self) -> None:
        # A transaction or a lock guard that was simply forgotten.
        try:
            self.release()
        except Exception:
            pass


class Pool:
    def __init__(self, config: Config, connector: Optional[Connector] = None) -> None:
        """With a ``connector``, the connections are the ones it opens and
        the address in ``config`` is not used."""
        self.config = config
        self._connector = connector
        self._idle: List[Conn] = []
        self._context: Optional[ssl.SSLContext] = None
        # Reentrant: a forgotten lease is given back by its finalizer,
        # which the garbage collector may run on a thread that is inside
        # the pool already, holding this lock.
        self._lock = threading.RLock()
        self._freed = threading.Condition(self._lock)
        #: Connections that may still be leased.
        self._free = max(1, config.pool_size)
        #: Counts the calls of ``clear``: a connection leased before one
        #: is closed when it comes back.
        self._generation = 0

    def acquire(self) -> Lease:
        with self._lock:
            while not self._free:
                # A finalizer that gives a lease back while this thread
                # is getting ready to wait wakes nobody: look again now
                # and then.
                self._freed.wait(1.0)
            self._free -= 1
        try:
            while True:
                with self._lock:
                    conn = self._idle.pop() if self._idle else None
                    generation = self._generation
                if conn is None:
                    if self._connector is None and self.config.tls is not None and self._context is None:
                        self._context = self.config.tls.context()
                    return Lease(self, Conn(self.config, self._context, self._connector), generation)
                if time.monotonic() - conn.last_used > _IDLE_CHECK_SECONDS:
                    try:
                        conn.call(codec.request(codec.PING))
                    except DbError:
                        conn.close()
                        continue
                return Lease(self, conn, generation)
        except BaseException:
            self._give_slot()
            raise

    def _give_slot(self) -> None:
        with self._lock:
            self._free += 1
            self._freed.notify()

    def _release(self, conn: Conn, keep: bool, generation: int) -> None:
        with self._lock:
            keep = keep and generation == self._generation
            if keep:
                self._idle.append(conn)
            self._free += 1
            self._freed.notify()
        if not keep:
            conn.close()

    def clear(self) -> None:
        """Closes the idle connections. Ones in use close when released."""
        with self._lock:
            self._generation += 1
            idle, self._idle = self._idle, []
        for conn in idle:
            conn.close()
