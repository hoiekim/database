"""Where the server is, one connection to it, and the pool that shares a few."""

from __future__ import annotations

import dataclasses
import hashlib
import re
import socket
import ssl
import struct
import threading
import time
from dataclasses import dataclass
from typing import Any, Callable, Dict, FrozenSet, List, Optional, Protocol, Sequence, Set, Tuple, TypeVar, Union
from urllib.parse import unquote_to_bytes

from . import ast, codec
from .errors import DbError, ErrorCode

DEFAULT_PORT = 5454

T = TypeVar("T")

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

#: How many prepared statements a connection remembers the server keeps
#: for it. The server keeps 256 and forgets the oldest; a connection that
#: remembers one the server forgot sends it without its statement, is
#: answered ``NOT_PREPARED`` and sends it again whole. Past this many the
#: connection forgets them all and starts over.
_REMEMBERED_STATEMENTS = 4 * 256

#: A transaction's first run beside the other writers that conflicts
#: counts 2 towards this many, and one that commits takes away what it
#: stood for: past ``_CONFLICTS_MANY``, conflicts are the rule.
_CONFLICTS_MOST = 16
_CONFLICTS_MANY = 8
#: While conflicts are the rule, one transaction in this many is still
#: run beside the others first.
_PROBE_EVERY = 8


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


_WHOLE = re.compile(r"\+?[0-9]+")


def _whole(text: str, most: int) -> Optional[int]:
    """A whole number of a URL, as the server's own client reads one: ASCII
    digits after an optional ``+``, no more than ``most``; ``None`` for
    anything else."""
    if not _WHOLE.fullmatch(text):
        return None
    # Counted before it is read: Python reads no more than a few thousand
    # digits (a ValueError past them), and a number of more digits than
    # ``most`` has is larger than it, however many zeros lead it.
    digits = text.lstrip("+").lstrip("0") or "0"
    if len(digits) > len(str(most)):
        return None
    n = int(digits)
    return n if n <= most else None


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
    #: container network). An empty name is no name: it is refused.
    name: Optional[str] = None
    #: A PEM file whose first certificate the server must present, byte
    #: for byte, in place of one an authority signed: for a server with a
    #: certificate of its own making. Neither its names nor its dates are
    #: checked, so ``name`` is only what the client says it wants to
    #: reach; a renewed certificate is refused until the file is replaced.
    #: Not together with ``ca``.
    cert: Optional[str] = None

    def context(self) -> ssl.SSLContext:
        """What a client's connections are verified against: made once
        for the client, so the authorities are read once."""
        if self.cert is not None:
            if self.ca is not None:
                raise DbError(ErrorCode.INVALID_REQUEST, "TLS cannot be set up: give one of ca and cert, not both")
            return _pinned(self.cert)
        # This kind of context verifies the certificate and its name,
        # and trusts no authority until it is given one.
        context = _Authorities(ssl.PROTOCOL_TLS_CLIENT)
        # The server speaks TLS 1.3 and nothing older.
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        # A certificate is for the names and addresses of its subject
        # alternative names alone, never for its common name; and each
        # authority is trusted as itself, also one that an authority
        # trusted nowhere signed: an intermediate alone is enough.
        context.hostname_checks_common_name = False
        context.verify_flags = ssl.VerifyFlags(context.verify_flags | _PARTIAL_CHAIN)
        if self.ca is None:
            try:
                context.load_default_certs()
            except (OSError, ValueError) as e:
                raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {e}") from None
            return context
        anchors = _certificates(self.ca)
        try:
            context.load_verify_locations(cadata=b"".join(anchors))
        except (OSError, ValueError) as e:
            raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {self.ca}: {e}") from None
        # A certificate of the file that OpenSSL takes for one its own key
        # signed must be so signed, which OpenSSL otherwise takes on its
        # word: the server's own may be among them. The system's are
        # taken as they are, but for the server's own found among them
        # (``_SignatureUnchecked``).
        context.verify_flags = ssl.VerifyFlags(context.verify_flags | _CHECK_SS_SIGNATURE)
        context.checks_self_signatures = True
        context.anchors = anchors
        context.path = self.ca
        return context


#: OpenSSL's ``X509_V_FLAG_PARTIAL_CHAIN``, which Python names from 3.10.
_PARTIAL_CHAIN = getattr(ssl, "VERIFY_X509_PARTIAL_CHAIN", 0x80000)
#: OpenSSL's ``X509_V_FLAG_CHECK_SS_SIGNATURE``, which Python does not name.
_CHECK_SS_SIGNATURE = 0x4000


class _Authorities(ssl.SSLContext):
    """A context that verifies the server's certificate against
    authorities: those of the file at ``path``, read into ``anchors``, or
    the system's (``path`` empty)."""

    anchors: List[bytes] = []
    path = ""
    #: Whether the signature of a certificate among the authorities that
    #: OpenSSL takes for self-signed was checked.
    checks_self_signatures = False
    #: The server's certificates found alone among the system's
    #: authorities whose own key was found to sign them, each taken again
    #: without a second handshake.
    signed_themselves: FrozenSet[bytes] = frozenset()


def _only(certificate: bytes) -> _Authorities:
    """A context that takes the server's certificate found among the
    system's authorities, having checked that its own key signed it, as
    the server's own client checks it (it is the server's, not one of the
    system's own authorities, whose signatures are taken as they are)."""
    context = _Authorities(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.hostname_checks_common_name = False
    context.verify_flags = ssl.VerifyFlags(context.verify_flags | _PARTIAL_CHAIN | _CHECK_SS_SIGNATURE)
    context.load_verify_locations(cadata=certificate)
    context.checks_self_signatures = True
    return context


class _SignatureUnchecked(Exception):
    """The server's certificate was found alone among the system's
    authorities, and OpenSSL took on its word that its own key signed it:
    the handshake is made again with a context that checks it."""

    def __init__(self, certificate: bytes) -> None:
        super().__init__("the server's certificate's signature is to be checked")
        self.certificate = certificate


class _Pinned(ssl.SSLContext):
    """A context that takes one certificate and no other: the handshake
    proves the server holds that certificate's key, and ``_secure``
    compares what it presented with ``certificate``."""

    certificate = b""
    path = ""


_BEGIN, _END = "-----BEGIN CERTIFICATE-----", "-----END CERTIFICATE-----"


def _certificates(path: str) -> List[bytes]:
    """The certificates of a PEM file, each in DER, in the file's order:
    its other blocks, a private key among them, and whatever text stands
    between the blocks are passed over."""
    try:
        with open(path, "rb") as f:
            # Each byte as itself: only the blocks need be ASCII.
            pem = f.read().decode("latin-1")
    except OSError as e:
        raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {path}: {e}") from None
    found = []
    start = pem.find(_BEGIN)
    while start != -1:
        stop = pem.find(_END, start)
        if stop == -1:
            raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {path}: a certificate without its end line")
        try:
            found.append(ssl.PEM_cert_to_DER_cert(pem[start : stop + len(_END)]))
        except ValueError as e:
            raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {path}: {e}") from None
        start = pem.find(_BEGIN, stop)
    if not found:
        raise DbError(ErrorCode.CONNECTION, f"TLS cannot be set up: {path} holds no certificate")
    return found


def _pinned(path: str) -> _Pinned:
    der = _certificates(path)[0]
    context = _Pinned(ssl.PROTOCOL_TLS_CLIENT)
    # Neither a chain nor a name is checked: the certificate itself is.
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.certificate = der
    context.path = path
    return context


def _element(der: bytes, at: int) -> Tuple[int, int, int]:
    """A DER element's tag's, contents' and next element's offsets; a
    ``ValueError`` where it is not one."""
    if at + 2 > len(der):
        raise ValueError("a DER element cut short")
    length = der[at + 1]
    start = at + 2
    if length & 0x80:
        count = length & 0x7F
        if not 1 <= count <= 4:
            raise ValueError("a DER length of no definite size")
        length = int.from_bytes(der[start : start + count], "big")
        start += count
    if start + length > len(der):
        raise ValueError("a DER element longer than what holds it")
    return at, start, start + length


def _oid(der: bytes, element: Tuple[int, int, int]) -> str:
    """An object identifier's DER as its dotted numbers."""
    if der[element[0]] != 0x06:
        raise ValueError("not an object identifier")
    numbers: List[int] = []
    n = 0
    for byte in der[element[1] : element[2]]:
        n = n << 7 | byte & 0x7F
        if not byte & 0x80:
            numbers.extend((n,) if numbers else divmod(n, 40) if n < 80 else (2, n - 80))
            n = 0
    return ".".join(map(str, numbers))


def _identifier(content: str) -> bytes:
    """An AlgorithmIdentifier's DER, of its contents in hexadecimal."""
    raw = bytes.fromhex(content)
    return bytes([0x30, len(raw)]) + raw


#: The kinds of public key.
_RSA_KEY, _EC_KEY, _ED25519 = "1.2.840.113549.1.1.1", "1.2.840.10045.2.1", "1.3.101.112"

#: The signature algorithms the server's own client takes (rustls with
#: ring), each as its AlgorithmIdentifier's DER, byte for byte as
#: rustls-pki-types writes them, and the kind of key each is made with:
#: RSA's with SHA-256, -384 and -512, their parameters NULL or absent;
#: RSA-PSS with each, its MGF1 of the same hash and a salt as long; ECDSA
#: with SHA-256 and -384; Ed25519. A certificate signed with another is
#: refused, and is not taken for one its own key signed.
_ALGORITHMS: Dict[bytes, str] = {
    **{_identifier(f"06092a864886f70d0101{n}{null}"): _RSA_KEY for n in ("0b", "0c", "0d") for null in ("0500", "")},
    **{
        _identifier(f"06092a864886f70d01010a3034a00f300d0609608648016503040{n}0500a11c301a06092a864886f70d010108300d0609608648016503040{n}0500a2030201{salt}"): _RSA_KEY
        for n, salt in (("201", "20"), ("202", "30"), ("203", "40"))
    },
    **{_identifier(f"06082a8648ce3d04030{n}"): _EC_KEY for n in (2, 3)},
    _identifier("06032b6570"): _ED25519,
}

#: The keys whose signatures it verifies, each as its AlgorithmIdentifier's
#: DER, and how long the key itself is: RSA's of 2048 to 8192 bits (the
#: length its modulus is checked for; its exponent must also be odd, of 3
#: to 2^33-1, and both be written as DER writes them), EC's of P-256 and
#: P-384 as uncompressed points (0x04 and as long as one), and Ed25519's.
_KEYS: Dict[bytes, Tuple[int, int]] = {
    _identifier("06092a864886f70d0101010500"): (2048, 8192),
    _identifier("06072a8648ce3d020106082a8648ce3d030107"): (65, 65),
    _identifier("06072a8648ce3d020106052b81040022"): (97, 97),
    _identifier("06032b6570"): (32, 32),
}

#: The keys the server's own client distrusts in any certificate of a
#: chain, the authority's too (webpki's ``DISTRUSTED_SPKIS``, of eMudhra's
#: G3 intermediates): the SHA-256 of each one's whole
#: SubjectPublicKeyInfo.
_DISTRUSTED = {
    bytes.fromhex(digest)
    for digest in (
        "ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
        "49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
        "e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
        "5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
        "ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
        "92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
        "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
        "63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8",
    )
}

#: The most intermediates the server's own client takes between the
#: server's certificate and the authority (webpki's ``MAX_SUB_CA_COUNT``).
_MOST_INTERMEDIATES = 6

#: The extensions read, and the purpose a server's certificate is for.
_SUBJECT_KEY_ID, _KEY_USAGE, _BASIC_CONSTRAINTS, _NAME_CONSTRAINTS, _AUTHORITY_KEY_ID, _EXTENDED_KEY_USAGE = "2.5.29.14", "2.5.29.15", "2.5.29.19", "2.5.29.30", "2.5.29.35", "2.5.29.37"
_SERVER_AUTH = "1.3.6.1.5.5.7.3.1"
#: The extensions whose OCTET STRING is read: the rest are left as they
#: are, as the server's own client leaves an extension it does not read.
_READ = {_SUBJECT_KEY_ID, _KEY_USAGE, _BASIC_CONSTRAINTS, _AUTHORITY_KEY_ID, _EXTENDED_KEY_USAGE}
#: Of those, the ones the server's own client refuses where their OCTET
#: STRING holds more than one element (it keeps keyUsage's as they are).
_READ_WHOLE = {_BASIC_CONSTRAINTS, _EXTENDED_KEY_USAGE}
#: The extensions the server's own client understands, which alone may be
#: critical: keyUsage, subjectAltName, basicConstraints, nameConstraints,
#: cRLDistributionPoints, extendedKeyUsage, and the list of signed
#: certificate timestamps.
_UNDERSTOOD = {"2.5.29.15", "2.5.29.17", "2.5.29.19", "2.5.29.30", "2.5.29.31", "2.5.29.37", "1.3.6.1.4.1.11129.2.4.2"}


@dataclass
class _Certificate:
    """What of a certificate tells its issuer, what it is for and what the
    server's own client asks of it, each name as its DER bytes."""

    #: Its version as written: 2 for version 3, 0 for version 1.
    version: int
    serial: bytes
    #: The AlgorithmIdentifier its issuer signed it with, as its DER (the
    #: one its signed part names, which OpenSSL verifies is the same).
    signed_with: bytes
    issuer: bytes
    subject: bytes
    #: The kind of its own public key, its AlgorithmIdentifier's DER, and
    #: the key itself.
    key: str
    key_algorithm: bytes
    public_key: bytes
    #: Its whole SubjectPublicKeyInfo, as its DER.
    key_info: bytes
    subject_key: Optional[bytes] = None
    #: The authority key identifier's three parts: the issuer's key
    #: identifier, the first directory name among the issuer's names, and
    #: the issuer's serial number.
    authority_key: Optional[bytes] = None
    authority_name: Optional[bytes] = None
    authority_serial: Optional[bytes] = None
    #: Its keyUsage's bits, where it has that extension.
    key_usage: Optional[bytes] = None
    #: Its extendedKeyUsage's purposes, where it has that extension.
    purposes: Optional[List[str]] = None
    #: Its basicConstraints: whether it is an authority's, and how many
    #: authorities may stand below it.
    authority: bool = False
    path_length: Optional[int] = None
    #: Whether it has nameConstraints.
    constrains_names: bool = False
    #: The extensions it marks critical.
    critical: Tuple[str, ...] = ()

    @staticmethod
    def read(der: bytes) -> Optional["_Certificate"]:
        """``None`` where it cannot be read so far, or names an extension
        twice."""
        try:
            _, certificate, _ = _element(der, 0)
            signed_part = _element(der, certificate)
            _, at, end = signed_part
            version = 0
            if der[at] == 0xA0:
                field = _element(der, at)
                version = int.from_bytes(der[_element(der, field[1])[1] : field[2]], "big")
                at = field[2]
            serial = _element(der, at)
            algorithm = _element(der, serial[2])
            issuer = _element(der, algorithm[2])
            validity = _element(der, issuer[2])
            subject = _element(der, validity[2])
            key = _element(der, subject[2])
            key_algorithm = _element(der, key[1])
            public_key = _element(der, key_algorithm[2])
            signed_with = _element(der, signed_part[2])
            read = _Certificate(
                version=version,
                serial=der[serial[1] : serial[2]],
                signed_with=der[signed_with[0] : signed_with[2]],
                issuer=der[issuer[0] : issuer[2]],
                subject=der[subject[0] : subject[2]],
                key=_oid(der, _element(der, key_algorithm[1])),
                key_algorithm=der[key_algorithm[0] : key_algorithm[2]],
                public_key=der[public_key[1] + 1 : public_key[2]],  # past the unused bits' count
                key_info=der[key[0] : key[2]],
            )
            at = key[2]
            seen: Set[str] = set()
            critical: List[str] = []
            while at < end:
                field = _element(der, at)
                at = field[2]
                if der[field[0]] != 0xA3:  # not the extensions
                    continue
                _, extension, extensions_end = _element(der, field[1])
                while extension < extensions_end:
                    _, inside, extension = _element(der, extension)
                    oid_at = _element(der, inside)
                    oid = _oid(der, oid_at)
                    if oid in seen:
                        return None
                    seen.add(oid)
                    value = _element(der, oid_at[2])
                    if der[value[0]] == 0x01:  # critical, or said not to be
                        if der[value[1]]:
                            critical.append(oid)
                        value = _element(der, value[2])
                    if oid == _NAME_CONSTRAINTS:
                        read.constrains_names = True
                    if oid not in _READ:
                        # Whatever its OCTET STRING holds.
                        continue
                    # What the OCTET STRING holds, and nothing past it.
                    held_der = der[: value[2]]
                    held = _element(held_der, value[1])
                    if held[2] != value[2] and oid in _READ_WHOLE:
                        return None
                    if oid == _SUBJECT_KEY_ID:
                        read.subject_key = held_der[held[1] : held[2]]
                    elif oid == _KEY_USAGE:
                        read.key_usage = held_der[held[1] + 1 : held[2]]  # past the unused bits' count
                    elif oid == _EXTENDED_KEY_USAGE:
                        read.purposes = []
                        part = held[1]
                        while part < held[2]:
                            purpose = _element(held_der, part)
                            read.purposes.append(_oid(held_der, purpose))
                            part = purpose[2]
                    elif oid == _BASIC_CONSTRAINTS:
                        part = held[1]
                        if part < held[2] and held_der[part] == 0x01:  # cA
                            flag = _element(held_der, part)
                            read.authority = held_der[flag[1]] != 0
                            part = flag[2]
                        if part < held[2]:  # pathLenConstraint
                            length = _element(held_der, part)
                            read.path_length = int.from_bytes(held_der[length[1] : length[2]], "big")
                    elif oid == _AUTHORITY_KEY_ID:
                        part = held[1]
                        while part < held[2]:
                            piece = _element(held_der, part)
                            part = piece[2]
                            if held_der[piece[0]] == 0x80:  # [0] keyIdentifier
                                read.authority_key = held_der[piece[1] : piece[2]]
                            elif held_der[piece[0]] == 0x82:  # [2] authorityCertSerialNumber
                                read.authority_serial = held_der[piece[1] : piece[2]]
                            elif held_der[piece[0]] == 0xA1:  # [1] authorityCertIssuer
                                name = piece[1]
                                while name < piece[2] and read.authority_name is None:
                                    general = _element(held_der, name)
                                    name = general[2]
                                    if held_der[general[0]] == 0xA4:  # a directoryName
                                        inner = _element(held_der, general[1])
                                        read.authority_name = held_der[inner[0] : inner[2]]
            read.critical = tuple(critical)
        except (IndexError, ValueError):
            return None
        return read

    def key_refused(self) -> bool:
        """Whether its key is one the server's own client verifies no
        signature with, as ring reads keys: not RSA of 2048 to 8192 bits
        with an odd public exponent of 3 to 2^33-1, each written as a DER
        INTEGER that is not negative and has no needless leading zero, EC
        of P-256 or P-384 as an uncompressed point, or Ed25519."""
        if self.key_algorithm not in _KEYS:
            return True
        least, most = _KEYS[self.key_algorithm]
        if self.key == _RSA_KEY:
            try:
                modulus = _element(self.public_key, _element(self.public_key, 0)[1])
                exponent = _element(self.public_key, modulus[2])
            except (IndexError, ValueError):
                return True
            n, e = _unsigned(self.public_key, modulus), _unsigned(self.public_key, exponent)
            if n is None or e is None or e % 2 == 0 or not 3 <= e <= 2**33 - 1:
                return True
            size = n.bit_length()
        else:
            size = len(self.public_key)
            if self.key == _EC_KEY and self.public_key[:1] != b"\x04":
                return True
        return not least <= size <= most

    def distrusted(self) -> bool:
        """Whether its key is one the server's own client distrusts."""
        return hashlib.sha256(self.key_info).digest() in _DISTRUSTED

    def signs_certificates(self) -> bool:
        """Whether its keyUsage, if it has one, lets its key sign
        certificates (keyCertSign)."""
        return self.key_usage is None or (len(self.key_usage) > 0 and bool(self.key_usage[0] & 0x04))


def _unsigned(der: bytes, element: Tuple[int, int, int]) -> Optional[int]:
    """A DER INTEGER's value, as ring reads one that may not be negative:
    ``None`` where it is not an INTEGER, is empty, is negative, or starts
    with a zero that no byte of 0x80 or more follows."""
    content = der[element[1] : element[2]]
    if der[element[0]] != 0x02 or not content or content[0] & 0x80 or (content[0] == 0 and len(content) > 1 and not content[1] & 0x80):
        return None
    return int.from_bytes(content, "big")


def _self_signed(certificate: _Certificate) -> bool:
    """Whether OpenSSL takes a certificate for one its own key signed
    (``EXFLAG_SS``), which it then verifies, with ``_CHECK_SS_SIGNATURE``,
    instead of taking it on its word: named as its own issuer; its
    authority key identifier, where it has one, naming it by each part
    that is given, key identifier, serial number and first directory name
    (OpenSSL's ``X509_check_akid``); and signed with an algorithm of its
    own key's kind (``check_sig_alg_match``), of those the server's own
    client takes. Names are compared byte for byte, which OpenSSL may find
    equal where these differ: where this holds, so does OpenSSL's test.
    OpenSSL before 1.1.1h asks too that its keyUsage, if any, let it sign
    certificates."""
    if certificate.issuer != certificate.subject:
        return False
    if certificate.authority_key is not None and certificate.subject_key is not None and certificate.authority_key != certificate.subject_key:
        return False
    if certificate.authority_serial is not None and certificate.authority_serial != certificate.serial:
        return False
    if certificate.authority_name is not None and certificate.authority_name != certificate.issuer:
        return False
    if _ALGORITHMS.get(certificate.signed_with) != certificate.key:
        return False
    return ssl.OPENSSL_VERSION_INFO >= (1, 1, 1, 8) or certificate.signs_certificates()


def _verified_chain(secured: ssl.SSLSocket) -> Optional[List[bytes]]:
    """The chain OpenSSL verified, from the server's certificate to the
    authority, each in DER; ``None`` on Python 3.9, which shows none."""
    public = getattr(secured, "get_verified_chain", None)
    if public is not None:  # Python 3.13 on
        return list(public() or [])
    private = getattr(getattr(secured, "_sslobj", None), "get_verified_chain", None)
    if private is not None:  # Python 3.10 to 3.12
        return [certificate.public_bytes(2) for certificate in private() or []]  # ssl's ENCODING_DER
    return None


def _issued_by_an_anchor(chain: Optional[List[bytes]], leaf: bytes, context: _Authorities) -> bool:
    """Whether the server's certificate was verified as issued by one of
    the authorities, as a certificate must be: OpenSSL told to take an
    intermediate alone as an authority (``_PARTIAL_CHAIN``) also takes,
    as a last resort, the server's own certificate found among them, which
    then vouches for itself, and with it whatever the server sent beside
    it. Only one that signed itself may."""
    anchors = set(context.anchors)
    if chain is not None:
        if not chain:
            # Nothing was verified that could be checked.
            return False
        own = _Certificate.read(chain[0])
        if not context.path:
            # The system's authorities: a certificate that stood alone
            # signed itself, and one beside others was issued by one of
            # them, which OpenSSL holds once it has read it. Not the server's
            # own found among them, with what the server sent beside it.
            if len(chain) == 1:
                return own is not None and _self_signed(own)
            system = set(context.get_ca_certs(binary_form=True))
            return any(certificate in system for certificate in chain[1:])
        # A certificate of the file stands in the chain as the issuer of
        # the one before it, or is the server's own and signed itself.
        return any(certificate in anchors for certificate in chain[1:]) or (chain[0] in anchors and own is not None and _self_signed(own))
    # Python 3.9 shows no chain. A certificate of the server's not among
    # the authorities was verified up to one of them. One among them may
    # have been taken alone, which cannot be told from its having been
    # verified up to its issuer: it is taken only where it signed itself.
    if leaf not in anchors:
        return True
    own = _Certificate.read(leaf)
    return own is not None and _self_signed(own)


def _refused(chain: List[bytes], anchored: bool) -> Optional[str]:
    """Why the server's own client would refuse a chain OpenSSL verified,
    if it would: ``chain`` is the server's certificate, each intermediate
    and, where ``anchored``, the authority; a certificate alone that is
    anchored is its own authority. No more than six intermediates; and
    asked of each certificate below the authority, the server's among
    them: version 3; signed with an
    algorithm the server's own client takes (``_ALGORITHMS``); no critical
    extension it does not understand; an extendedKeyUsage, where there is
    one, that names serverAuth itself, where OpenSSL also takes Server
    Gated Cryptography's purposes; the server's certificate not an
    authority's, and each intermediate one, with no more intermediates
    below it than its pathLenConstraint allows. Of every certificate, the
    authority's too, the key is asked to be one the server's own client
    verifies signatures with, and not one it distrusts; and a certificate
    that is its own authority may not constrain names, which OpenSSL would
    not hold it to. The authority is otherwise taken as it is, as the
    server's own client takes it."""
    below = chain[:-1] if anchored and len(chain) > 1 else chain
    if len(below) - 1 > _MOST_INTERMEDIATES:
        return f"it has {len(below) - 1} intermediates, more than the {_MOST_INTERMEDIATES} the server's own client takes"
    for depth, der in enumerate(chain):
        certificate = _Certificate.read(der)
        if certificate is None:
            return f"its certificate at depth {depth} cannot be read"
        at = f"the certificate at depth {depth}"
        if certificate.key_refused():
            return f"{at} has a key the server's own client does not verify with"
        if certificate.distrusted():
            return f"{at} has a key the server's own client distrusts"
        if depth >= len(below):
            continue
        if certificate.version != 2:
            return f"{at} is not of version 3"
        if certificate.signed_with not in _ALGORITHMS:
            return f"{at} is signed with an algorithm the server's own client does not take"
        unknown = [oid for oid in certificate.critical if oid not in _UNDERSTOOD]
        if unknown:
            return f"{at} has a critical extension the server's own client does not understand: {unknown[0]}"
        if certificate.purposes is not None and _SERVER_AUTH not in certificate.purposes:
            return f"{at} is not for a TLS server: its extendedKeyUsage does not name serverAuth"
        if depth == 0 and certificate.authority:
            return f"{at}, the server's own, is an authority's (CA:TRUE)"
        if depth > 0 and not certificate.authority:
            return f"{at} is not an authority's (no basicConstraints CA:TRUE)"
        if depth > 0 and certificate.path_length is not None and depth - 1 > certificate.path_length:
            return f"{at} has more authorities below it than its pathLenConstraint allows"
        if anchored and len(chain) == 1 and certificate.constrains_names:
            return f"{at} is its own authority and constrains names (nameConstraints), which are not checked against it"
    return None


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
    #: ``DATABASE_TLS``). A Unix domain socket is never encrypted, so a
    #: configuration with both this and ``socket`` is refused.
    tls: Optional[Tls] = None
    #: A Unix domain socket the server listens on (its
    #: ``DATABASE_SOCKET``). When set, connections go through it and
    #: ``host`` and ``port`` are not used: for a client on the server's
    #: own host, where it saves each request the trip through the
    #: network stack.
    socket: Optional[str] = None
    #: How many times ``Client.transaction`` runs its work beside other
    #: writers before it runs it as the database's only writer: 2 unless
    #: set. With 1 a transaction goes straight to the write lock after
    #: its first conflict, which is right where conflicts are the rule
    #: (many transactions changing the same row): a second run beside
    #: the others would only conflict again. With 0 every transaction
    #: takes the lock from the start.
    optimistic_runs: int = 2

    def address(self) -> str:
        """Where connections go, for messages."""
        return self.socket if self.socket is not None else f"{self.host}:{self.port}"

    @staticmethod
    def from_url(url: str) -> "Config":
        """Reads ``database://<database>:<password>@<host>[:<port>][/<database>]``
        with optional ``?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app``
        (times in seconds), ``&socket=/run/database/database.sock`` to
        connect through the server's Unix domain socket instead of the
        host and port, ``&optimistic_runs=1`` (see ``Config.optimistic_runs``),
        and ``&role=reader`` to connect as a role of
        the database, with the role's password in the password's place.
        ``&tls=on`` encrypts the connection and
        verifies the server against the system's certificate authorities;
        ``&tls_ca=<file>`` against the authorities in that file instead;
        ``&tls_cert=<file>`` by its being exactly that certificate;
        ``&tls_name=<name>`` names what the certificate must be for, where
        that is not the host. Each of the last three turns TLS on by itself,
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
            given = _whole(port_text, 65535)
            if given is None:
                raise bad("the port is not a number")
            port = given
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
                pool = _whole(value, 2**64 - 1)
                if not pool:
                    raise bad("pool must be a positive number")
                config.pool_size = pool
            elif key == "connect_timeout":
                config.connect_timeout = seconds()
            elif key == "statement_timeout":
                config.statement_timeout = seconds()
            elif key == "lock_wait":
                config.lock_wait = seconds()
            elif key == "optimistic_runs":
                runs = _whole(value, 2**64 - 1)
                if runs is None:
                    raise bad("optimistic_runs must be a number")
                config.optimistic_runs = runs
            elif key == "socket":
                if not value:
                    raise bad("socket must be a path")
                config.socket = value
            elif key == "name":
                config.name = value
            elif key == "tls":
                if value not in ("on", "off"):
                    raise bad("tls must be on or off")
                on = value == "on"
            elif key in ("tls_ca", "tls_cert"):
                if not value or how.ca is not None or how.cert is not None:
                    raise bad("one of tls_ca and tls_cert, which must be a path")
                if key == "tls_ca":
                    how.ca = value
                else:
                    how.cert = value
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
        verifies = how.ca is not None or how.cert is not None or how.name is not None
        if on is False and verifies:
            raise bad("tls=off beside a setting that only TLS uses")
        if on or verifies:
            config.tls = how
        if config.tls is not None and config.socket is not None:
            raise bad("a Unix domain socket is not encrypted: give socket or TLS, not both")
        return config


def _secure(sock: socket.socket, context: ssl.SSLContext, name: str, where: str) -> ssl.SSLSocket:
    """The handshake, over a connection just opened. Returns once the
    server's certificate and its name are verified; ``name`` is a name or
    an address."""

    def failed(why: object) -> DbError:
        return DbError(ErrorCode.CONNECTION, f"the TLS handshake with the database at {where} failed: {why}")

    try:
        secured = context.wrap_socket(sock, server_hostname=name)
    except socket.timeout:
        raise failed("no answer in time") from None
    except ssl.SSLCertVerificationError as e:
        raise failed(e.verify_message or e) from None
    except (ConnectionError, ssl.SSLEOFError, ssl.SSLZeroReturnError) as e:
        # A server that does not serve TLS takes the handshake for a
        # frame too large to be a greeting, and closes (which Python 3.9
        # reports as a TLS connection closed).
        raise failed(f"{e}: the server closed the connection, as one that does not serve TLS does") from None
    except (OSError, ValueError) as e:
        raise failed(e) from None
    if isinstance(context, _Pinned) and secured.getpeercert(binary_form=True) != context.certificate:
        secured.close()
        raise failed(f"its certificate is not the one in {context.path}")
    if isinstance(context, _Authorities):
        leaf = secured.getpeercert(binary_form=True) or b""
        chain = _verified_chain(secured)
        if not context.path and not context.checks_self_signatures and chain is not None and len(chain) == 1 and chain[0] not in context.signed_themselves:
            secured.close()
            raise _SignatureUnchecked(chain[0])
        if not _issued_by_an_anchor(chain, leaf, context):
            secured.close()
            raise failed(f"certificate verify failed: no authority {'in ' + context.path if context.path else 'of this system'} issued its certificate")
        if chain is None:
            # Python 3.9 shows the server's certificate alone, which is
            # its own authority where it signed itself.
            own = _Certificate.read(leaf)
            why = _refused([leaf], own is not None and _self_signed(own))
        else:
            why = _refused(chain, True)
        if why is not None:
            secured.close()
            raise failed(f"certificate verify failed: {why}")
    return secured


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


def _no_socket_and_tls(config: Config) -> None:
    if config.socket is not None and config.tls is not None:
        raise DbError(ErrorCode.INVALID_REQUEST, "a Unix domain socket is not encrypted: configure a socket or TLS, not both")


def _open(config: Config, context: Optional[ssl.SSLContext]) -> socket.socket:
    """A socket to the server, secured if ``config`` asks for TLS."""
    _no_socket_and_tls(config)
    where = config.address()
    if config.socket is not None:
        return _open_unix(config.socket, config.connect_timeout, where)
    host = config.host.strip("[]")
    name = ""
    if config.tls is not None:
        if context is None:
            context = config.tls.context()
        # An empty name is not the host's: it is no name at all.
        name = config.tls.name if config.tls.name is not None else host
        if not name:
            raise DbError(ErrorCode.CONNECTION, 'TLS cannot be set up: "" is not a name a certificate can be for')
    try:
        return _dial(config, host, context, name, where)
    except _SignatureUnchecked as unchecked:
        # Once more, taking that certificate alone, its signature checked;
        # once checked, it is taken as it is the next time.
        sock = _dial(config, host, _only(unchecked.certificate), name, where)
        assert isinstance(context, _Authorities)
        context.signed_themselves = context.signed_themselves | {unchecked.certificate}
        return sock


def _dial(config: Config, host: str, context: Optional[ssl.SSLContext], name: str, where: str) -> socket.socket:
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
            sock = _secure(sock, context, name, where)
    except BaseException:
        sock.close()
        raise
    return sock


def _open_unix(path: str, timeout: float, where: str) -> socket.socket:
    family = getattr(socket, "AF_UNIX", None)
    if family is None:
        raise DbError(ErrorCode.CONNECTION, "this system has no Unix domain sockets: connect by host and port")
    sock = socket.socket(family, socket.SOCK_STREAM)
    try:
        sock.settimeout(min(timeout, _LONGEST_WAIT))
        sock.connect(path)
    except socket.timeout:
        sock.close()
        raise DbError(ErrorCode.CONNECTION, f"timed out connecting to the database at {where}") from None
    except OSError as e:
        sock.close()
        raise DbError(ErrorCode.CONNECTION, f"cannot reach the database at {where}: {e}") from None
    return sock


def _with_statements(request: ast.Request, change: Callable[[int, Optional[ast.Request]], Optional[ast.Request]]) -> ast.Request:
    """The request with the statement of each ``Prepared`` in it, however
    deep, replaced by what ``change`` makes of its number and statement."""
    kind, args = request.kind, request.args
    if kind == codec.PREPARED:
        id_, statement, params = args
        return ast.Request(kind, (id_, change(id_, statement), params))
    if kind == codec.BEGIN_WITH:
        txn, lock_wait_ms, statement = args
        return ast.Request(kind, (txn, lock_wait_ms, _with_statements(statement, change)))
    if kind == codec.BATCH:
        (items,) = args
        return ast.Request(kind, (tuple((_with_statements(statement, change), expect) for statement, expect in items),))
    if kind == codec.EXPLAIN:
        return ast.Request(kind, (_with_statements(args[0], change),))
    if kind == codec.SHARD and args[0] == codec.SHARD_BEGIN_WITH and args[2] is not None:
        # A shard begun with the transaction's first statement.
        sub, at, statement = args
        return ast.Request(kind, (sub, at, _with_statements(statement, change)))
    return request


#: What the server's name in its answer to the greeting ends in, on a
#: connection to a sharded database.
_SHARDED = " (sharded)"


def _greeting_database(config: Config) -> str:
    """What the greeting names: the database, and the role after it if
    the connection is a role's."""
    return config.database if config.role is None else f"{config.database}{_ROLE_SEPARATOR}{config.role}"


def call_each(asks: Sequence[Tuple["Conn", ast.Request]]) -> List[Union[ast.Response, DbError]]:
    """Sends each connection its request, every one before any answer is
    read, then reads each answer: one request to each of several servers
    takes the time of the slowest, not of all. An error is given in its
    answer's place, not raised. For requests that carry no prepared
    statement."""
    sent: List[Optional[DbError]] = []
    for conn, request in asks:
        try:
            conn.send(request, time.monotonic() + conn.patience)
            sent.append(None)
        except DbError as e:
            sent.append(e)
    answers: List[Union[ast.Response, DbError]] = []
    for (conn, _), failed in zip(asks, sent):
        if failed is not None:
            answers.append(failed)
            continue
        try:
            response = conn._answer(time.monotonic() + conn.patience)
        except DbError as e:
            answers.append(e)
            continue
        conn.settle()
        if response.kind == codec.R_ERROR:
            if response.value.code == ErrorCode.UNAVAILABLE:
                conn.gone = True
            answers.append(response.value)
        else:
            answers.append(response)
    return answers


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
        #: Set while the last request never left this side: the server
        #: knows nothing of it, and the connection is as it was before.
        self.unsent = False
        #: The prepared statements the server keeps for this connection,
        #: by number: those sent before with a request it took in.
        self.kept: Set[int] = set()
        self.last_used = time.monotonic()
        #: What has been read from the socket and not yet taken: a read
        #: takes all the socket holds, which is often a whole answer, or
        #: several frames of one, in one call.
        self._received = bytearray()
        self.sock: Union[socket.socket, _Answered]
        self.sock = _Answered(connector()) if connector is not None else _open(config, context)
        #: The database in this process keeps no prepared statement: each
        #: request brings its own whole, and none is held back.
        self.keeps = connector is None
        #: Whether the server's answer to the greeting said the database
        #: is a sharded one.
        self.sharded = False
        try:
            hello = codec.request(codec.HELLO, codec.PROTOCOL_VERSION, _greeting_database(config), config.password, config.name)
            answer = self._exchange(hello, time.monotonic() + config.connect_timeout)
            if answer.kind != codec.R_HELLO:
                raise _lost("unexpected answer to the greeting")
            self.sharded = answer.value[1].endswith(_SHARDED)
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
        received = self._received
        while len(received) < n:
            left = deadline - time.monotonic()
            if left <= 0:
                raise _lost("no answer in time")
            self.sock.settimeout(min(left, _LONGEST_WAIT))
            try:
                chunk = self.sock.recv(max(n - len(received), 1 << 16))
            except socket.timeout:
                if left > _LONGEST_WAIT:
                    continue
                raise _lost("no answer in time") from None
            except OSError as e:
                raise _lost(e) from None
            if not chunk:
                raise _lost("the server closed the connection")
            received += chunk
        if len(received) == n:
            out = bytes(received)
            received.clear()
            return out
        out = bytes(received[:n])
        del received[:n]
        return out

    def send(self, request: ast.Request, deadline: Optional[float] = None) -> None:
        self.unsent = True
        payload = codec.encode_request(request, self.statement_timeout_ms)
        if len(payload) > codec.MAX_FRAME:
            raise DbError(ErrorCode.INVALID_REQUEST, f"a request of {len(payload)} bytes is larger than the {codec.MAX_FRAME} allowed")
        if self.broken:
            # An earlier call that was abandoned midway left its answer
            # unread: the next answer read would be that one.
            raise _lost("an earlier request on this connection was abandoned before its answer was read")
        self.broken = True
        self.unsent = False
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

    def _answer(self, deadline: float) -> ast.Response:
        """Reads one whole answer: a result that came in several frames
        is put back together. An error is returned, not raised."""
        merged: Optional[ast.RowSet] = None
        while True:
            response = self.receive(deadline)
            if response.kind != codec.R_ROWS:
                return response
            rows: ast.RowSet = response.value
            if merged is not None:
                # A result in several frames: the first frame's head,
                # every frame's rows.
                merged.rows.extend(rows.rows)
                rows = merged
            if not response.more:
                return ast.Response(codec.R_ROWS, rows)
            merged = rows

    def _raise(self, error: DbError) -> None:
        if error.code == ErrorCode.UNAVAILABLE:
            self.gone = True
        raise error

    def _exchange(self, request: ast.Request, deadline: float) -> ast.Response:
        self.send(request, deadline)
        response = self._answer(deadline)
        self.settle()
        if response.kind == codec.R_ERROR:
            self._raise(response.value)
        return response

    def _exchange_batch(self, request: ast.Request, statements: int, deadline: float) -> List[ast.Response]:
        self.send(request, deadline)
        answers: List[ast.Response] = []
        for _ in range(statements):
            response = self._answer(deadline)
            if response.kind == codec.R_ERROR:
                # A batch that failed is answered with its error and
                # nothing else.
                self.settle()
                self._raise(response.value)
            answers.append(response)
        self.settle()
        return answers

    def call(self, request: ast.Request) -> ast.Response:
        """Sends a request and reads its whole answer. An error from the
        server is raised and leaves the connection usable."""
        return self._with_kept(request, lambda request: self._exchange(request, time.monotonic() + self.patience))

    def call_batch(self, request: ast.Request, statements: int) -> List[ast.Response]:
        """Sends a batch and reads the answer of each of its ``statements``."""
        return self._with_kept(request, lambda request: self._exchange_batch(request, statements, time.monotonic() + self.patience))

    def _with_kept(self, request: ast.Request, exchange: Callable[[ast.Request], T]) -> T:
        """Runs ``exchange`` with the request less the prepared statements
        the server keeps for this connection: their numbers are enough.
        Where the server has forgotten one, it is sent again whole."""
        held: Dict[int, ast.Request] = {}

        def hold_back(id_: int, statement: Optional[ast.Request]) -> Optional[ast.Request]:
            if statement is not None and id_ in self.kept:
                held[id_] = statement
                return None
            return statement

        def give_back(id_: int, statement: Optional[ast.Request]) -> Optional[ast.Request]:
            if statement is None and id_ in held:
                self.kept.discard(id_)
                return held[id_]
            return statement

        if not self.keeps:
            return exchange(request)
        if self.kept:
            request = _with_statements(request, hold_back)
        try:
            try:
                answer = exchange(request)
            except DbError as e:
                if not held or e.code != ErrorCode.NOT_PREPARED:
                    raise
                request = _with_statements(request, give_back)
                answer = exchange(request)
        except DbError as e:
            self._note_kept(request, e)
            raise
        self._note_kept(request, None)
        return answer

    def _note_kept(self, request: ast.Request, error: Optional[DbError]) -> None:
        """Remembers which statements the server now keeps: those sent
        with a request that it took in. A request refused as it stood,
        before its statements were looked at, proves nothing."""
        if error is not None and error.code in (ErrorCode.CONNECTION, ErrorCode.INVALID_REQUEST, ErrorCode.NOT_PREPARED, ErrorCode.UNAVAILABLE):
            return

        def note(id_: int, statement: Optional[ast.Request]) -> Optional[ast.Request]:
            if statement is not None:
                if len(self.kept) >= _REMEMBERED_STATEMENTS:
                    self.kept.clear()
                self.kept.add(id_)
            return statement

        _with_statements(request, note)

    def never_left(self) -> bool:
        """Whether the last call's request never left this side: the
        server knows nothing of it, and the connection is as it was."""
        return self.unsent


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
        #: How many of the latest transactions' first runs beside the
        #: other writers conflicted, as ``note_first_run`` counts.
        self._conflicts = 0
        #: Transactions begun while conflicts were the rule.
        self._begun_contended = 0
        #: Whether a server has said that the database is a sharded one
        #: (``shards.py``).
        self.sharded = False

    def another(self, database: str) -> "Pool":
        """Connections to the database ``database``, made as this pool's
        are: to the same server, as the same role, with the same
        settings."""
        return Pool(dataclasses.replace(self.config, database=database), self._connector)

    def note_first_run(self, conflicted: bool, stood_for: int) -> None:
        """Counts how a transaction's first run beside the other writers
        ended; ``stood_for`` is how many transactions it stands for."""
        with self._lock:
            self._conflicts = min(self._conflicts + 2, _CONFLICTS_MOST) if conflicted else max(self._conflicts - stood_for, 0)

    def contended(self) -> bool:
        """Whether conflicts have lately been the rule. A transaction that
        conflicts then is not run beside the others a second time, where
        it would conflict again: it goes straight to the write lock."""
        with self._lock:
            return self._conflicts >= _CONFLICTS_MANY

    def first_run(self) -> Optional[int]:
        """Whether a transaction that begins now is run beside the other
        writers first, and how many transactions that run then stands
        for: always, and for itself, unless conflicts have lately been
        the rule. Then one in ``_PROBE_EVERY`` still is, so that the
        client goes on learning how such runs end and notices when the
        conflicts are over, and the others go straight to the write lock
        (``None``): a first run that conflicts costs its statements twice,
        once on the server at its commit, and that second time is spent
        holding the turn every other writer waits for."""
        with self._lock:
            if self._conflicts < _CONFLICTS_MANY:
                return 1
            n = self._begun_contended
            self._begun_contended += 1
            return _PROBE_EVERY if n % _PROBE_EVERY == 0 else None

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
                    # A socket with TLS is refused when the connection
                    # opens, before any context is made for it.
                    if self._connector is None and self.config.socket is None and self.config.tls is not None and self._context is None:
                        self._context = self.config.tls.context()
                    opened = Conn(self.config, self._context, self._connector)
                    if opened.sharded:
                        self.sharded = True
                    return Lease(self, opened, generation)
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
