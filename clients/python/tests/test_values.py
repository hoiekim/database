"""How Python values stand for the database's, and the client's own parts
that need no server: URLs and rows."""

from __future__ import annotations

import ast as python_ast
import datetime as dt
import gc
import threading
import time
import unittest
import uuid
from decimal import Decimal, getcontext
from pathlib import Path
from typing import Any, List, Sequence
from unittest import mock

from hoie_database_client import Config, Date, DbError, ErrorCode, Json, Rows, Timestamp, Tls, ast, codec
from hoie_database_client import conn as connection

from .server import fixture


def encode(value: Any) -> bytes:
    w = codec.Writer()
    codec.put_value(w, value)
    return bytes(w.buf)


def decode(data: bytes, exact: bool = False) -> Any:
    r = codec.Reader(data, exact)
    value = codec.get_value(r)
    r.finish()
    return value


def back(value: Any, exact: bool = False) -> Any:
    return decode(encode(value), exact)


class ValueMapping(unittest.TestCase):
    def test_each_python_type_has_one_kind(self) -> None:
        tags = {
            codec.TAG_NULL: None,
            codec.TAG_TRUE: True,
            codec.TAG_FALSE: False,
            codec.TAG_INT: 7,
            codec.TAG_FLOAT: 7.0,
            codec.TAG_DECIMAL: Decimal("7"),
            codec.TAG_TEXT: "7",
            codec.TAG_BYTES: b"7",
            codec.TAG_UUID: uuid.UUID(int=7),
            codec.TAG_TIMESTAMP: dt.datetime(2026, 1, 1),
            codec.TAG_DATE: dt.date(2026, 1, 1),
            codec.TAG_JSON: {"seven": 7},
            codec.TAG_LIST: [7],
        }
        for tag, value in tags.items():
            self.assertEqual(encode(value)[0], tag, value)
        self.assertEqual(encode(bytearray(b"7")), encode(b"7"))
        self.assertEqual(encode(memoryview(b"7")), encode(b"7"))
        self.assertEqual(encode((7,)), encode([7]))
        self.assertEqual(encode(Json([7]))[0], codec.TAG_JSON)
        self.assertEqual(encode(Json("7"))[0], codec.TAG_JSON)
        self.assertEqual(encode(Timestamp(7))[0], codec.TAG_TIMESTAMP)
        self.assertEqual(encode(Date(7))[0], codec.TAG_DATE)

    def test_integers_are_64_bit(self) -> None:
        for n in [0, 1, -1, 63, 64, -64, -65, 2**53, 2**63 - 1, -(2**63)]:
            self.assertEqual(back(n), n)
            self.assertIs(type(back(n)), int)
        for n in [2**63, -(2**63) - 1]:
            with self.assertRaises(ValueError):
                encode(n)
        self.assertEqual(encode(0), b"\x03\x00")
        self.assertEqual(encode(-1), b"\x03\x01")
        self.assertEqual(encode(1), b"\x03\x02")

    def test_decimals_are_exact_whatever_the_context(self) -> None:
        getcontext().prec = 5
        try:
            for text in ["0", "-12345.67", "0.000001", "5.00", "123456789012345678.90", "170141183460469231731687303715884105727", "-0.000000000000000000000000000001"]:
                self.assertEqual(format(back(Decimal(text)), "f"), text)
        finally:
            getcontext().prec = 28
        self.assertEqual(str(back(Decimal("1E+3"))), "1000")
        self.assertEqual(str(back(Decimal("-0"))), "0")
        for bad in ["NaN", "Infinity", "1e-31", "170141183460469231731687303715884105728", "1E+39", "1234567890123456789012345678901234567890"]:
            with self.assertRaises(ValueError):
                encode(Decimal(bad))
        self.assertEqual(back(Decimal("1E+38")), Decimal(10**38))
        self.assertEqual(back(Decimal("0E+100000000")), Decimal(0))
        # A large exponent is refused before its power of ten is worked out.
        started = time.monotonic()
        for bad in ["1E+10000000", "1E+999999999999999999"]:
            with self.assertRaises(ValueError):
                encode(Decimal(bad))
        self.assertLess(time.monotonic() - started, 1.0)

    def test_timestamps_are_microseconds_in_utc(self) -> None:
        tokyo = dt.timezone(dt.timedelta(hours=9))
        moment = dt.datetime(2026, 3, 5, 19, 20, 30, 123456, tzinfo=tokyo)
        self.assertEqual(Timestamp.from_datetime(moment).micros, 1_772_706_030_123_456)
        read = back(moment)
        self.assertEqual(read, moment)
        self.assertEqual((read.tzinfo, read.hour), (dt.timezone.utc, 10))
        # Without a zone: UTC, not the machine's local time.
        self.assertEqual(Timestamp.from_datetime(dt.datetime(1970, 1, 1, 0, 0, 1)).micros, 1_000_000)
        self.assertEqual(back(dt.datetime(1969, 12, 31, 23, 59, 59, 999999)), dt.datetime(1969, 12, 31, 23, 59, 59, 999999, tzinfo=dt.timezone.utc))
        # Exact at the edges of datetime, and beyond them as Timestamp.
        self.assertEqual(back(dt.datetime.max.replace(tzinfo=dt.timezone.utc)), dt.datetime.max.replace(tzinfo=dt.timezone.utc))
        self.assertEqual(back(dt.datetime.min.replace(tzinfo=dt.timezone.utc)), dt.datetime.min.replace(tzinfo=dt.timezone.utc))
        self.assertEqual(back(Timestamp(2**63 - 1)), Timestamp(2**63 - 1))
        self.assertEqual(back(Timestamp(0)), dt.datetime(1970, 1, 1, tzinfo=dt.timezone.utc))
        self.assertEqual(back(Timestamp(0), exact=True), Timestamp(0))

    def test_dates_are_days(self) -> None:
        self.assertEqual(Date.from_date(dt.date(2026, 3, 5)).days, 20_517)
        self.assertEqual(back(dt.date(1969, 12, 31)), dt.date(1969, 12, 31))
        self.assertEqual(back(dt.date.min), dt.date.min)
        self.assertEqual(back(dt.date.max), dt.date.max)
        self.assertEqual(back(Date(2**31 - 1)), Date(2**31 - 1))
        self.assertEqual(back(Date(0), exact=True), Date(0))
        with self.assertRaises(ValueError):
            encode(Date(2**31))

    def test_json_is_written_compactly_and_read_parsed(self) -> None:
        self.assertEqual(encode({"a": [1, 2.5, None, {"b": "c"}], "é": 'ü\n"\\'})[2:].decode(), '{"a":[1,2.5,null,{"b":"c"}],"é":"ü\\n\\"\\\\"}')
        self.assertEqual(back(Json([1, "two"])), [1, "two"])
        self.assertEqual(back(Json(None)), None)
        self.assertEqual(back(Json("text"), exact=True), Json("text"))
        with self.assertRaises(ValueError):
            encode({"x": float("nan")})
        # The server keeps JSON integers within 64 bits, signed or not, and
        # reads a larger one as a float: one is refused, not changed.
        self.assertEqual(back({"a": [2**64 - 1, -(2**63)], "b": True}), {"a": [2**64 - 1, -(2**63)], "b": True})
        for bad in [{"big": 2**64}, {"a": [1, {"b": -(2**63) - 1}]}, Json([2**70]), Json(2**70)]:
            with self.assertRaises(ValueError):
                encode(bad)
        self.assertEqual(back({"big": float(2**70)}), {"big": float(2**70)})
        looped: Any = []
        looped.append(looped)
        with self.assertRaises(ValueError):
            encode(Json(looped))
        # Half a surrogate pair has no UTF-8 form.
        for text in ["a\ud800b", Json("\udc00"), {"\ud800": 1}]:
            with self.assertRaises(ValueError):
                encode(text)

    def test_what_has_no_kind_is_refused(self) -> None:
        for bad in [object(), {1, 2}, 1 + 2j, dt.time(1, 2), dt.timedelta(1)]:
            with self.assertRaises(TypeError):
                encode(bad)


class FakeConn:
    """Stands in for a connection where only the pool's bookkeeping is tested."""

    def __init__(self, config: Config, context: object = None, connector: object = None) -> None:
        self.broken = False
        self.gone = False
        self.sharded = False
        self.closed = False

    def close(self) -> None:
        self.closed = True


class PoolWithoutServer(unittest.TestCase):
    def test_a_forgotten_lease_collected_inside_the_pool_does_not_deadlock(self) -> None:
        with mock.patch.object(connection, "Conn", FakeConn):
            pool = connection.Pool(Config("127.0.0.1", pool_size=1))
            lease = pool.acquire()
            conn = lease.conn
            lease.held = True
            # Forgotten in a cycle: only the cycle collector finalizes it,
            # whenever an allocation sets it off, on whatever thread.
            lease.cycle = lease  # type: ignore[attr-defined]
            del lease

            def collect_inside_the_pool() -> None:
                with pool._lock:
                    gc.collect()

            worker = threading.Thread(target=collect_inside_the_pool, daemon=True)
            worker.start()
            worker.join(5)
            self.assertFalse(worker.is_alive(), "the collector deadlocked on the pool's lock")
            # The connection held a transaction: closed, and its slot is free.
            self.assertTrue(conn.closed)  # type: ignore[union-attr]
            again = pool.acquire()
            self.assertIsNot(again.conn, conn)
            again.release()


class Urls(unittest.TestCase):
    def test_reads_a_url(self) -> None:
        c = Config.from_url("database://shop:s3cr%40t@db:6000?pool=3&statement_timeout=1.5&name=shop-1")
        self.assertEqual((c.host, c.port, c.database, c.password), ("db", 6000, "shop", "s3cr@t"))
        self.assertEqual((c.pool_size, c.statement_timeout, c.name), (3, 1.5, "shop-1"))
        c = Config.from_url("database://anything:pw@localhost/blog")
        self.assertEqual((c.port, c.database), (5454, "blog"))
        admin = Config.from_url("database://adminpw@localhost")
        self.assertEqual((admin.database, admin.password), ("", "adminpw"))
        c = Config.from_url("database://d:a%3Ab%40c@h?connect_timeout=2&lock_wait=0.25")
        self.assertEqual((c.password, c.connect_timeout, c.lock_wait), ("a:b@c", 2.0, 0.25))
        self.assertIsNone(c.tls)
        self.assertIsNone(Config.from_url("database://shop:pw@db?tls=off").tls)
        self.assertEqual(Config.from_url("database://shop:pw@db?tls=on").tls, Tls())
        authority = Config.from_url("database://shop:pw@10.0.0.5?tls_ca=%2Fetc%2Fdatabase%2Fca.pem&tls_name=db.example.com")
        self.assertEqual(authority.tls, Tls(ca="/etc/database/ca.pem", name="db.example.com"))
        self.assertEqual(Config.from_url("database://shop:pw@db?tls_name=db.example.com&tls=on").tls, Tls(name="db.example.com"))
        # Trusting one certificate exactly turns TLS on by itself.
        exactly = Config.from_url("database://shop:pw@db?tls_cert=%2Fetc%2Fdatabase%2Fserver.pem&tls_name=db")
        self.assertEqual(exactly.tls, Tls(cert="/etc/database/server.pem", name="db"))
        self.assertEqual(Config.from_url("database://shop:pw@db?tls=on&tls_cert=server.pem").tls, Tls(cert="server.pem"))
        self.assertEqual((c.socket, c.optimistic_runs, c.address()), (None, 2, "h:5454"))
        local = Config.from_url("database://shop:pw@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock&optimistic_runs=1")
        self.assertEqual((local.socket, local.optimistic_runs, local.address()), ("/run/database/database.sock", 1, "/run/database/database.sock"))
        self.assertEqual(Config.from_url("database://shop:pw@db?optimistic_runs=0").optimistic_runs, 0)
        # Whole numbers read as the server's own client reads them: ASCII
        # digits, a + before them allowed, no more than the setting holds.
        self.assertEqual(Config.from_url("database://shop:pw@db?optimistic_runs=%2B3").optimistic_runs, 3)
        self.assertEqual(Config.from_url(f"database://shop:pw@db?optimistic_runs={2**64 - 1}").optimistic_runs, 2**64 - 1)
        self.assertEqual(Config.from_url("database://shop:pw@db?pool=%2B4").pool_size, 4)
        self.assertEqual(Config.from_url("database://shop:pw@db:+6000").port, 6000)
        # However many digits: zeros before them change nothing, and a
        # number of more digits than the setting holds is too large.
        self.assertEqual(Config.from_url("database://shop:pw@db?optimistic_runs=%2B" + "0" * 5000 + "1").optimistic_runs, 1)
        self.assertEqual(Config.from_url("database://shop:pw@db?pool=" + "0" * 5000 + "7").pool_size, 7)
        self.assertEqual(Config.from_url("database://shop:pw@db:" + "0" * 5000 + "6000").port, 6000)
        self.assertEqual(Config.from_url("database://shop:pw@db?optimistic_runs=000").optimistic_runs, 0)
        self.assertIsNone(c.role)
        # A role is a setting, and the password before the host is then
        # the role's.
        role = Config.from_url("database://shop:rolepw@db?role=reader")
        self.assertEqual((role.database, role.role, role.password), ("shop", "reader", "rolepw"))
        self.assertEqual(Config.from_url("database://rolepw@db/shop?role=night%20reader").role, "night reader")
        for bad in [
            "database://a:b@h/d?statement_timeout=-1",
            "database://a:b@h/d?lock_wait=NaN",
            "database://a:b@h/d?connect_timeout=1e400",
            "postgres://a:b@h/d",
            "database://nohost",
            "database://a:b@:1/d",
            "database://a:b@h:x/d",
            "database://a:b@h/d?pool=0",
            "database://a:b@h/d?what=1",
            "database://a:%zz@h/d",
            "database://a:b@h/d?name",
            "database://a:b@h/d?tls=yes",
            "database://a:b@h/d?tls=",
            "database://a:b@h/d?tls=off&tls_ca=ca.pem",
            "database://a:b@h/d?tls_name=db&tls=off",
            "database://a:b@h/d?tls_ca=",
            "database://a:b@h/d?tls_name=",
            "database://a:b@h/d?tls_cert=",
            "database://a:b@h/d?tls_ca=a&tls_cert=b",
            "database://a:b@h/d?tls_cert=a&tls_cert=b",
            "database://a:b@h/d?tls=off&tls_cert=server.pem",
            "database://a:b@h/d?tls=on&socket=%2Frun%2Fdb.sock",
            "database://a:b@h/d?tls_cert=server.pem&socket=%2Frun%2Fdb.sock",
            "database://a:b@h/d?socket=",
            "database://a:b@h/d?optimistic_runs=two",
            "database://a:b@h/d?optimistic_runs=-1",
            "database://a:b@h/d?optimistic_runs=",
            "database://a:b@h/d?optimistic_runs=%C2%B2",
            "database://a:b@h/d?optimistic_runs=%D9%A3",
            "database://a:b@h/d?optimistic_runs=%2B",
            "database://a:b@h/d?optimistic_runs=%201",
            f"database://a:b@h/d?optimistic_runs={2**64}",
            "database://a:b@h/d?pool=%C2%B2",
            f"database://a:b@h/d?pool={2**64}",
            "database://a:b@h:²/d",
            "database://a:b@h:65536/d",
            "database://a:b@h/d?optimistic_runs=" + "1" * 5000,
            "database://a:b@h/d?pool=" + "9" * 5000,
            "database://a:b@h:" + "1" * 5000 + "/d",
            "database://a:b@h/d?role=",
            "database://a:b@h/d?role",
            # A role is a role of a database, and this URL names none.
            "database://adminpw@h?role=reader",
        ]:
            with self.assertRaises(DbError, msg=bad) as caught:
                Config.from_url(bad)
            self.assertEqual(caught.exception.code, ErrorCode.INVALID_REQUEST)


def element(tag: int, content: bytes) -> bytes:
    """A DER element of ``tag`` holding ``content``, of under 64 KiB."""
    size = len(content)
    return (bytes([tag, size]) if size < 0x80 else bytes([tag, 0x82]) + size.to_bytes(2, "big")) + content


class Certificates(unittest.TestCase):
    """How the client tells a certificate that signed itself, which alone
    may vouch for itself among the authorities of tls_ca."""

    @staticmethod
    def der(name: str) -> bytes:
        return connection._certificates(fixture(name))[0]

    def test_a_certificate_is_taken_for_self_signed_when_it_names_itself_its_issuer(self) -> None:
        for name, own in [("ca.pem", True), ("chain-ca.pem", True), ("server.pem", False), ("intermediate-ca.pem", False), ("intermediate.pem", False)]:
            with self.subTest(certificate=name):
                read = connection._Certificate.read(self.der(name))
                assert read is not None
                self.assertIs(connection._self_signed(read), own)
        self.assertIsNone(connection._Certificate.read(self.der("server.pem")[:40]))

    @staticmethod
    def with_key(der: bytes, key_info: bytes) -> bytes:
        """``der`` with ``key_info`` in place of its SubjectPublicKeyInfo,
        its signature as it was: the chain check reads signatures, and
        OpenSSL verifies them."""

        read = connection._Certificate.read(der)
        assert read is not None
        signed_part = connection._element(der, connection._element(der, 0)[1])
        return element(0x30, element(0x30, der[signed_part[1] : signed_part[2]].replace(read.key_info, key_info, 1)) + der[signed_part[2] :])

    # R-O12: a chain in which any certificate, the authority's included,
    # has a key the server's own client distrusts (webpki's
    # DISTRUSTED_SPKIS) is refused. Nobody holds those keys, so the chain
    # is checked as OpenSSL would have shown it.
    def test_a_chain_with_a_distrusted_key_is_refused(self) -> None:
        # One of them (eMudhra's EMDVTLSCAG3B), P-384.
        distrusted = bytes.fromhex(
            "3076301006072a8648ce3d020106052b8104002203620004e79ed9c04a9773c4735e51111da85ac2bd5e64ab374b80e12cbc2038ec1e4f0e"
            "3b812fc9859e1e67afb04e2f8bc97f7485ba65aa911ee8a4e45b62d5cc03d56be678b3c38cb4dc937ca2460e238453c892935d29d44f91e1"
            "5606b63ccedab468"
        )
        chain = [self.der("intermediate.pem"), self.der("intermediate-ca.pem"), self.der("chain-ca.pem")]
        for der in chain:
            read = connection._Certificate.read(der)
            assert read is not None
            self.assertEqual(self.with_key(der, read.key_info), der)
        self.assertIsNone(connection._refused(chain, True))
        for depth in range(len(chain)):
            with self.subTest(depth=depth):
                changed = list(chain)
                changed[depth] = self.with_key(chain[depth], distrusted)
                self.assertEqual(connection._refused(changed, True), f"the certificate at depth {depth} has a key the server's own client distrusts")

    # R-O12: an RSA key's modulus and exponent are read as ring reads
    # them, DER INTEGERs that are not negative and start with no needless
    # zero: the same values written otherwise are refused (the handshake
    # table shows OpenSSL taking a needless zero in an intermediate's).
    def test_an_rsa_keys_numbers_are_read_as_ring_reads_them(self) -> None:
        def key_info(modulus: str, exponent: str) -> bytes:
            numbers = element(0x30, bytes.fromhex(modulus) + bytes.fromhex(exponent))
            return element(0x30, bytes.fromhex("300d06092a864886f70d0101010500") + element(0x03, b"\x00" + numbers))

        n = "cd" * 255 + "cb"  # 2048 bits, the top one set
        chain = [self.der("intermediate.pem"), self.der("intermediate-ca.pem"), self.der("chain-ca.pem")]
        for case, modulus, exponent, taken in [
            ("as DER writes them", "0282010100" + n, "0203010001", True),
            ("the exponent with a needless zero", "0282010100" + n, "020400010001", False),
            ("the modulus with a needless zero", "028201020000" + n, "0203010001", False),
            ("the modulus negative, without its zero", "02820100" + n, "0203010001", False),
            ("an empty exponent", "0282010100" + n, "0200", False),
            ("the exponent not an INTEGER", "0282010100" + n, "0403010001", False),
        ]:
            with self.subTest(case=case):
                changed = [chain[0], self.with_key(chain[1], key_info(modulus, exponent)), chain[2]]
                self.assertEqual(connection._refused(changed, True), None if taken else "the certificate at depth 1 has a key the server's own client does not verify with")

    def test_the_servers_own_certificate_among_the_authorities_vouches_only_for_itself(self) -> None:
        class Shown:
            """A certificate as Python 3.10 to 3.12 shows one of the chain
            it verified: ``_ssl.Certificate``, read with ``public_bytes``."""

            def __init__(self, der: bytes) -> None:
                self.der = der

            def public_bytes(self, encoding: int) -> bytes:
                assert encoding == 2  # ssl's ENCODING_DER
                return self.der

        class Inner:
            def __init__(self, chain: Any) -> None:
                self.get_verified_chain = lambda: None if chain is None else [Shown(c) for c in chain]

        class Secured:
            """A socket after the handshake, where Python shows the chain
            it verified (3.13 on: ``get_verified_chain``; 3.10 to 3.12:
            only its ``_sslobj``'s) or only the certificate (3.9)."""

            def __init__(self, leaf: bytes, chain: Any, shown: str) -> None:
                self.leaf = leaf
                if shown == "public":
                    self.get_verified_chain = lambda: chain
                elif shown == "private":
                    self._sslobj = Inner(chain)

            def getpeercert(self, binary_form: bool) -> bytes:
                return self.leaf

        def issued(leaf: str, chain: Any, *anchors: str, shown: str = "public", system: Sequence[str] = ()) -> bool:
            context = connection._Authorities(connection.ssl.PROTOCOL_TLS_CLIENT)
            # No file: the system's authorities, those of `system` read.
            for authority in system:
                context.load_verify_locations(cadata=self.der(authority))
            context.anchors = [self.der(a) for a in anchors]
            context.path = "ca.pem" if anchors else ""
            secured = Secured(self.der(leaf), chain, shown)
            return connection._issued_by_an_anchor(connection._verified_chain(secured), secured.getpeercert(True), context)  # type: ignore[arg-type]

        server, ca, own = self.der("server.pem"), self.der("ca.pem"), self.der("ca.pem")
        # The first certificate of intermediate.pem, the intermediate it
        # sends beside it, and the intermediate's own authority.
        leaf, intermediate, root = self.der("intermediate.pem"), self.der("intermediate-ca.pem"), self.der("chain-ca.pem")
        for shown in ("public", "private"):
            with self.subTest(shown=shown):
                # The chain verified: the certificate alone, or with its issuer.
                self.assertFalse(issued("server.pem", [server], "server.pem", shown=shown))
                self.assertTrue(issued("server.pem", [server, ca], "server.pem", "ca.pem", shown=shown))
                self.assertTrue(issued("server.pem", [server, ca], "ca.pem", shown=shown))
                self.assertTrue(issued("ca.pem", [own], "ca.pem", shown=shown))
                # OpenSSL finds the server's own certificate among the
                # authorities and reports what the server sent beside it:
                # no certificate of the file issued one of the chain.
                self.assertFalse(issued("intermediate.pem", [leaf, intermediate], "intermediate.pem", shown=shown))
                self.assertTrue(issued("intermediate.pem", [leaf, intermediate, root], "intermediate.pem", "chain-ca.pem", shown=shown))
                self.assertTrue(issued("intermediate.pem", [leaf, intermediate], "intermediate-ca.pem", shown=shown))
                self.assertFalse(issued("intermediate.pem", [leaf, intermediate], "ca.pem", shown=shown))
                # A chain that shows nothing proves nothing.
                nothings: List[Any] = [None, []]
                for nothing in nothings:
                    self.assertFalse(issued("ca.pem", nothing, "ca.pem", shown=shown))
                    self.assertFalse(issued("server.pem", nothing, shown=shown))
                # The system's authorities: a certificate alone signed
                # itself, and one beside others was issued by one of them.
                self.assertFalse(issued("server.pem", [server], shown=shown))
                self.assertTrue(issued("server.pem", [server, ca], shown=shown, system=["ca.pem"]))
                self.assertFalse(issued("server.pem", [server, ca], shown=shown, system=["stranger-ca.pem"]))
                self.assertTrue(issued("ca.pem", [own], shown=shown))
                # The server's own among them makes nothing it sent
                # beside it one of them.
                self.assertFalse(issued("intermediate.pem", [leaf, intermediate], shown=shown, system=["intermediate.pem"]))
                self.assertTrue(issued("intermediate.pem", [leaf, intermediate], shown=shown, system=["intermediate-ca.pem"]))
        # No chain shown: the certificate among the authorities is taken
        # only where it signed itself, since one taken alone cannot be told
        # from one verified up to its issuer beside it.
        self.assertFalse(issued("server.pem", None, "server.pem", shown="none"))
        self.assertFalse(issued("server.pem", None, "server.pem", "stranger-ca.pem", shown="none"))
        self.assertFalse(issued("server.pem", None, "server.pem", "ca.pem", shown="none"))
        self.assertTrue(issued("server.pem", None, "ca.pem", shown="none"))
        self.assertTrue(issued("ca.pem", None, "ca.pem", shown="none"))
        self.assertTrue(issued("server.pem", None, shown="none"))


class Results(unittest.TestCase):
    def test_rows_and_their_columns(self) -> None:
        rows = Rows(ast.RowSet(["id", "name"], [[1, "ann"], [2, "bob"]], 2, 10))
        self.assertEqual((len(rows), rows.affected, rows.total, rows.columns), (2, 2, 10, ("id", "name")))
        first = rows[0]
        self.assertEqual((first["id"], first[1], first.get("name"), first.get("nothing", 0)), (1, "ann", "ann", 0))
        self.assertEqual(first.as_dict(), {"id": 1, "name": "ann"})
        self.assertEqual(list(first), [1, "ann"])
        identifier, name = first
        self.assertEqual((identifier, name), (1, "ann"))
        with self.assertRaises(KeyError):
            first["nothing"]
        self.assertEqual(rows.column(), [1, 2])
        self.assertEqual(rows.column("name"), ["ann", "bob"])
        self.assertEqual(rows.dicts()[1], {"id": 2, "name": "bob"})
        self.assertEqual(rows.first(), first)
        self.assertEqual(rows.opt(), first)
        with self.assertRaises(DbError) as several:
            rows.one()
        self.assertEqual(several.exception.code, ErrorCode.INVALID_REQUEST)
        empty = Rows(ast.RowSet())
        self.assertIsNone(empty.opt())
        with self.assertRaises(DbError) as none:
            empty.one()
        self.assertEqual(none.exception.code, ErrorCode.NOT_FOUND)

    def test_an_error_code_this_version_does_not_know_is_internal(self) -> None:
        self.assertEqual(ErrorCode.from_wire(200), ErrorCode.INTERNAL)
        self.assertEqual(ErrorCode.from_wire(0), ErrorCode.INTERNAL)
        self.assertEqual(ErrorCode.from_wire(22), ErrorCode.CONFLICT)
        self.assertEqual(ErrorCode.from_wire(25), ErrorCode.WRONG_SHARD)
        self.assertEqual(ErrorCode.from_wire(26), ErrorCode.SEVERAL_SHARDS)
        self.assertEqual(ErrorCode.from_wire(27), ErrorCode.INTERNAL)


class Syntax(unittest.TestCase):
    def test_the_package_is_written_in_the_syntax_of_python_3_9(self) -> None:
        """What pyproject.toml promises. This checks the grammar only: the
        tests themselves run on whatever Python runs them."""
        package = Path(__file__).resolve().parents[1] / "hoie_database_client"
        sources = sorted(package.glob("*.py"))
        self.assertGreater(len(sources), 5)
        for source in sources:
            python_ast.parse(source.read_text(encoding="utf-8"), filename=str(source), feature_version=(3, 9))


if __name__ == "__main__":
    unittest.main()
