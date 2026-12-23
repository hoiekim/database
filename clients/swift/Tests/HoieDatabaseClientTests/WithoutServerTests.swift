// What the client sends, and what it makes of the answers, with no server:
// the bytes `docs/PROTOCOL.md` gives for the requests of versions 3 to 7
// and of version 11, and a transport that answers as a script says, to
// see which requests a client sends when.

import Foundation
import XCTest
@testable import HoieDatabaseClient
#if canImport(Glibc)
import Glibc
#endif

private func bytes(_ text: String) -> [UInt8] {
    let digits = Array(text.filter { !$0.isWhitespace })
    var out: [UInt8] = []
    var at = 0
    while at + 1 < digits.count {
        out.append(UInt8(String(digits[at...at + 1]), radix: 16)!)
        at += 2
    }
    return out
}

private func spaced(_ text: String) -> String {
    return text.filter { !$0.isWhitespace }
}

/// `Query::table("t").key([param(0)])`, the statement PROTOCOL.md's
/// examples share.
private func byKey() -> Query {
    return Query.table("t").key([param(0)])
}

private let byKeyHex = "09 01 74 00 01 00 01 01 01 16 00 01 01 16 00 00 00 00 00 00 00 00 00 00 00 00 00"

/// Statement 7 with the value 5, by its number alone.
private let seven = Request.prepared(id: 7, statement: nil, params: [.int(5)])

/// The table PROTOCOL.md splits by `customer`, the first column of its
/// primary key.
private func splitOrders() -> TableDef {
    return TableDef("orders").column(ColumnDef("customer", .int)).column(ColumnDef("n", .int)).primaryKey(["customer", "n"])
}

private let splitOrdersHex = "06 6f 72 64 65 72 73 02 08 63 75 73 74 6f 6d 65 72 02 00 00 00 01 6e 02 00 00 00 02 08 63 75 73 74 6f 6d 65 72 01 6e 00 00 00 00"

/// Its reference table.
private func referenceItems() -> TableDef {
    return TableDef("items").column(ColumnDef("id", .int)).primaryKey(["id"])
}

private let referenceItemsHex = "05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00"

final class RequestBytesTests: XCTestCase {
    private func same(_ request: Request, _ expected: String, file: StaticString = #filePath, line: UInt = #line) throws {
        XCTAssertEqual(hex(try encodeRequest(request, timeoutMs: 1000)), spaced(expected), file: file, line: line)
    }

    func testAPreparedStatementWithItsStatementAndByItsNumber() throws {
        try same(.prepared(id: 7, statement: .query(byKey().spec), params: [.int(5)]), "e8 07 13 07 01 " + byKeyHex + " 01 03 0a")
        try same(seven, "e8 07 13 07 00 01 03 0a")
        // A param past 32 bits cannot be written; one on the wire is read.
        let w = Writer()
        try putExpr(w, param(UInt32.max).node)
        XCTAssertEqual(try getExpr(Reader(w.buf)), .param(UInt32.max))
    }

    func testATransactionBegunWithItsFirstStatement() throws {
        try same(.beginWith(.optimistic, lockWaitMs: 5000, statement: seven), "e8 07 14 02 88 27 13 07 00 01 03 0a")
    }

    func testABatchWithWhatAStatementMustAffect() throws {
        let built = Batch()
            .expect(9)
            .add(Update.table("t").key([1]).set("a", col("a").sub(1)))
            .expect(1)
        XCTAssertEqual(built.count, 1)
        try same(
            .batch(built.items + [BatchItemSpec(statement: seven, expect: nil)]),
            """
            e8 07 15 02
            0b 01 74 00 01 00 01 01 01 01 03 02 01 01 01 03 02 00 00 00 00 00 00 00 00 00 00 00 00
            01 01 61 0e 01 02 00 01 61 01 03 02 00
            01 01
            13 07 00 01 03 0a
            00
            """
        )
        XCTAssertTrue(Batch().isEmpty)
    }

    func testExplainAndTheWholeTable() throws {
        try same(.explain(seven), "e8 07 16 13 07 00 01 03 0a")
        try same(.explain(.query(Query.table("t").whole().spec)), "e8 07 16 09 01 74 00 05 00 00 00 00 00 00 00 00 00 00 00")
        // Reading a range from its far end means nothing for the whole
        // table, which is read in key order.
        XCTAssertEqual(Query.table("t").whole().reverse().spec.access, .whole)
        let w = Writer()
        try putAccess(w, .whole)
        XCTAssertEqual(try getAccess(Reader(w.buf)), .whole)
    }

    func testTheAnswerToExplainWithAndWithoutItsWay() throws {
        let head = "03 00"
        let columns = "0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73 09 72 6f 77 73 5f 72 65 61 64 0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64 06 6d 69 63 72 6f 73"
        let four = try explained(decodeResponse(bytes(head + " 04 " + columns + " 01 00 01 03 00 03 02 03 02 03 e0 03")))
        XCTAssertEqual(four, Explained(indexEntries: 0, rowsRead: 1, rowsReturned: 1, micros: 240, way: ""))
        XCTAssertEqual(four.took, 0.000240, accuracy: 1e-12)
        let five = try explained(decodeResponse(bytes(
            head + " 05 " + columns + " 03 77 61 79 01 00 01 03 00 03 64 03 64 03 e0 03 06 16 22 74 22 20 62 79 20 74 68 65 20 77 68 6f 6c 65 20 74 61 62 6c 65"
        )))
        XCTAssertEqual(five, Explained(indexEntries: 0, rowsRead: 50, rowsReturned: 50, micros: 240, way: "\"t\" by the whole table"))
    }

    func testAGrantAndTheOtherRequestsOfRoles() throws {
        try same(
            .admin(.grant(role: "reader", table: "orders", rights: try Rights.parse("read, insert").wire())),
            "e8 07 12 0f 06 72 65 61 64 65 72 01 06 6f 72 64 65 72 73 03"
        )
        try same(.admin(.revoke(role: "r", table: nil, rights: Rights.write.bits)), "e8 07 12 10 01 72 00 0e")
        try same(.admin(.createRole("r", password: "p", ifNotExists: true)), "e8 07 12 0c 01 72 01 70 01")
        try same(.admin(.dropRole("r", ifExists: false)), "e8 07 12 0d 01 72 00")
        try same(.admin(.setRolePassword("r", password: "p")), "e8 07 12 0e 01 72 01 70")
        try same(.admin(.listRoles), "e8 07 12 11")
    }

    func testTheRequestsOfTheArchiveAndOfACluster() throws {
        try same(.admin(.base(["a"])), "e8 07 12 12 01 01 61")
        try same(.admin(.archive(history: "", commits: true)), "e8 07 12 13 00 01")
        try same(.admin(.recover(from: "a", to: .end, target: "b", replace: false, password: "p")), "e8 07 12 14 01 61 00 01 62 00 01 70")
        try same(.admin(.recover(from: "a", to: .time(Timestamp(micros: -1)), target: "", replace: true, password: "")), "e8 07 12 14 01 61 01 01 00 01 00")
        try same(.admin(.recover(from: "a", to: .position(generation: 14, offset: 300), target: "", replace: false, password: "")), "e8 07 12 14 01 61 02 0e ac 02 00 00 00")
        try same(.admin(.hold("a")), "e8 07 12 15 01 61")
        try same(.admin(.attach("a", force: true)), "e8 07 12 16 01 61 01")
        try same(.admin(.detach("a")), "e8 07 12 17 01 61")
    }

    func testTheRequestsOfAShardedDatabase() throws {
        try same(.admin(.createSharded("shop", password: "pw", shards: 64, ifNotExists: true)), "e8 07 12 18 04 73 68 6f 70 02 70 77 40 01")
        try same(
            .shard(.createTable(splitOrders().spec, key: 1, ifNotExists: false)),
            """
            e8 07 17 02
            06 6f 72 64 65 72 73
            02
            08 63 75 73 74 6f 6d 65 72 02 00 00 00
            01 6e 02 00 00 00
            02 08 63 75 73 74 6f 6d 65 72 01 6e
            00 00 00 00
            01
            00
            """
        )
        try same(.shard(.createTable(referenceItems().spec, key: 0, ifNotExists: true)), "e8 07 17 02 " + referenceItemsHex + " 00 01")
        // A number of shards past one byte is a varint, as every count is.
        try same(.admin(.createSharded("a", password: "", shards: 1024, ifNotExists: false)), "e8 07 12 18 01 61 00 80 08 00")
        // Made sharded where it is: a table split by a column, and a
        // reference table, split by none.
        try same(
            .admin(.shard("shop", shards: 4, tables: [ShardKeys(table: "accounts", columns: ["id"]), ShardKeys(table: "items", columns: [])])),
            "e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"
        )
        // Sharded already: no tables.
        try same(.admin(.shard("shop", shards: 8, tables: [])), "e8 07 12 19 04 73 68 6f 70 08 00")
    }
}

final class RightsTests: XCTestCase {
    func testRightsByTheirNames() throws {
        XCTAssertEqual(try Rights.parse("read"), .read)
        XCTAssertEqual(try Rights.parse("write"), [.insert, .update, .delete])
        XCTAssertEqual(try Rights.parse("all"), .all)
        XCTAssertEqual(try Rights.parse("read, schema"), Rights.read | Rights.schema)
        XCTAssertEqual(Rights.all.names, ["read", "insert", "update", "delete", "schema"])
        XCTAssertEqual(Rights.write.description, "insert, update, delete")
        XCTAssertTrue(Rights.all.contains(.write))
        XCTAssertFalse(Rights.write.contains(.read))
        XCTAssertTrue(Rights.none.isEmpty)
        for bad in ["", "reed", "read,", "READ"] {
            XCTAssertThrowsError(try Rights.parse(bad), bad) { error in
                XCTAssertEqual((error as? DbError)?.code, .invalidRequest, bad)
            }
        }
        // A bit that is no right is refused before anything is sent.
        XCTAssertThrowsError(try Rights(bits: 32).wire()) { error in
            XCTAssertTrue(error is ValueError, "\(error)")
        }
    }
}

final class TlsFileTests: XCTestCase {
    func testCertificatesAreReadFromPem() throws {
        XCTAssertEqual(try pemCertificates(file: tlsFixture("ca.pem")).count, 1)
        XCTAssertGreaterThanOrEqual(try pemCertificates(file: tlsFixture("server.pem")).count, 1)
        XCTAssertEqual(pemCertificates(in: "nothing here"), [])
        XCTAssertNil(pemCertificates(in: "-----BEGIN CERTIFICATE-----\nAAAA"))
        XCTAssertNil(pemCertificates(in: "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----"))
        XCTAssertThrowsError(try pemCertificates(file: tlsFixture("server.key"))) { error in
            XCTAssertEqual((error as? DbError)?.code, .connection)
            XCTAssertTrue((error as? DbError)?.message.contains("holds no certificate") ?? false, "\(error)")
        }
    }

    func testTheNameACertificateMustBeFor() throws {
        XCTAssertEqual(try certificateName(Tls(), host: "[::1]"), "::1")
        XCTAssertEqual(try certificateName(Tls(), host: "db.example.com"), "db.example.com")
        XCTAssertEqual(try certificateName(Tls(name: "database.test"), host: "127.0.0.1"), "database.test")
        XCTAssertTrue(isAddress("127.0.0.1"))
        XCTAssertTrue(isAddress("::1"))
        XCTAssertFalse(isAddress("localhost"))
    }

    /// What the macOS client reads from the server's certificate where it
    /// trusts the authorities of `tls_ca`: the names it is for, and that
    /// it is for serving TLS.
    func testWhatACertificateIsFor() throws {
        let server = try pemCertificates(file: tlsFixture("server.pem"))[0]
        for name in ["localhost", "LocalHost.", "database.test", "127.0.0.1", "::1"] {
            XCTAssertNil(certificateRefusal(server, name: name), name)
        }
        for name in ["elsewhere.test", "server", "10.0.0.1", "::2"] {
            XCTAssertEqual(certificateRefusal(server, name: name), "the server's certificate is not for \(name)")
        }
        // An authority's own names nothing.
        let authority = try pemCertificates(file: tlsFixture("ca.pem"))[0]
        XCTAssertEqual(certificateRefusal(authority, name: "localhost"), "the server's certificate is not for localhost")
        // A wildcard stands for the leftmost label, and only that.
        let wild = try XCTUnwrap(pemCertificates(in: wildcardCertificate)?.first)
        for name in ["a.wild.test", "A.Wild.Test", "exact.test"] {
            XCTAssertNil(certificateRefusal(wild, name: name), name)
        }
        for name in ["wild.test", "a.b.wild.test", ".wild.test"] {
            XCTAssertEqual(certificateRefusal(wild, name: name), "the server's certificate is not for \(name)")
        }
        // A certificate for the right names, but only for a client: its
        // names are its, and its use is read with the chain.
        let client = try XCTUnwrap(pemCertificates(in: clientCertificate)?.first)
        XCTAssertNil(certificateRefusal(client, name: "localhost"))
        XCTAssertEqual(chainRefusal([client]), "the server's certificate is not one for serving TLS")
        XCTAssertEqual(certificateRefusal([0x30, 0x03, 0x02, 0x01], name: "localhost"), "the server's certificate cannot be read")
    }
}

extension TlsFileTests {
    /// Where a chain the system's TLS verified to the authorities of
    /// `tls_ca` must end, on Linux and on macOS alike.
    func testAChainEndsAtAnAuthorityOfTheFile() throws {
        func read(_ name: String) throws -> [[UInt8]] {
            return try pemCertificates(file: tlsFixture(name))
        }
        let server = try read("server.pem")[0]
        let authority = try read("ca.pem")[0]
        let chained = try read("intermediate.pem")
        let intermediate = try read("intermediate-ca.pem")[0]
        let root = try read("chain-ca.pem")[0]
        let wild = try XCTUnwrap(pemCertificates(in: wildcardCertificate)?.first)

        XCTAssertTrue(namesItselfAsIssuer(authority))
        XCTAssertTrue(namesItselfAsIssuer(root))
        XCTAssertTrue(namesItselfAsIssuer(wild))
        XCTAssertFalse(namesItselfAsIssuer(server))
        XCTAssertFalse(namesItselfAsIssuer(intermediate))
        XCTAssertFalse(namesItselfAsIssuer([0x30, 0x03, 0x02, 0x01, 0x00]))

        // At an authority of the file, a root or an intermediate.
        XCTAssertTrue(endsAtAnAuthority([server, authority], [authority]))
        XCTAssertTrue(endsAtAnAuthority(chained, [intermediate]))
        XCTAssertTrue(endsAtAnAuthority(chained + [root], [root]))
        XCTAssertTrue(endsAtAnAuthority(chained, [chained[0], intermediate]))
        // At a certificate of the file that issued itself.
        XCTAssertTrue(endsAtAnAuthority([wild], [wild]))
        // Not at the server's own certificate, issued by an authority the
        // file lacks; nor above it, at what the file does not hold.
        XCTAssertFalse(endsAtAnAuthority([server], [server]))
        XCTAssertFalse(endsAtAnAuthority(chained, [chained[0]]))
        XCTAssertFalse(endsAtAnAuthority([server, authority], [root]))
        XCTAssertFalse(endsAtAnAuthority([], [authority]))
    }
}

extension TlsFileTests {
    private func certificate(_ text: String, file: StaticString = #filePath, line: UInt = #line) throws -> [UInt8] {
        return try XCTUnwrap(pemCertificates(in: text)?.first, file: file, line: line)
    }

    /// A certificate of `tls_ca` that names itself as its issuer is its
    /// own authority only where its own key signed it, by ECDSA as by RSA,
    /// and where it constrains no names: the Rust client holds it to its
    /// own constraints.
    func testACertificateIssuedItselfOnlyWhereItsOwnKeySignedIt() throws {
        let signed: [(text: String, algorithm: SignatureAlgorithm)] = [
            (selfSignedCertificate, .ecdsaSha256),
            (selfSignedRsaCertificate, .rsaSha256),
            (selfSignedP384Certificate, .ecdsaSha384),
        ]
        for (text, algorithm) in signed {
            let der = try certificate(text)
            XCTAssertEqual(signedParts(der)?.algorithm, algorithm)
            XCTAssertTrue(signedByItsOwnKey(der), "\(algorithm)")
            XCTAssertTrue(issuedItself(der), "\(algorithm)")
            XCTAssertTrue(endsAtAnAuthority([der], [der]), "\(algorithm)")
        }
        let wild = try certificate(wildcardCertificate)
        XCTAssertTrue(issuedItself(wild))

        // The same name, the same key, signed by another key: with key
        // identifiers that differ, and with none.
        for text in [namedWithKeyIdsCertificate, namedWithoutKeyIdsCertificate] {
            let der = try certificate(text)
            XCTAssertTrue(namesItselfAsIssuer(der))
            XCTAssertNotNil(signedParts(der))
            XCTAssertFalse(signedByItsOwnKey(der))
            XCTAssertFalse(issuedItself(der))
            XCTAssertFalse(endsAtAnAuthority([der], [der]))
        }
        // A signature with one bit changed.
        var damaged = try certificate(selfSignedCertificate)
        damaged[damaged.count - 5] ^= 1
        XCTAssertNotNil(signedParts(damaged))
        XCTAssertFalse(signedByItsOwnKey(damaged))
        XCTAssertFalse(endsAtAnAuthority([damaged], [damaged]))
        XCTAssertFalse(signedByItsOwnKey([0x30, 0x03, 0x02, 0x01, 0x00]))
        XCTAssertFalse(signedByItsOwnKey([]))

        // Signed by itself, but constraining names.
        let constrained = try certificate(selfSignedConstrainedCertificate)
        XCTAssertTrue(issuedItself(constrained))
        XCTAssertFalse(carriesNoNameConstraints(constrained))
        XCTAssertFalse(endsAtAnAuthority([constrained], [constrained]))
        XCTAssertTrue(carriesNoNameConstraints(try certificate(selfSignedCertificate)))
    }

    /// Every authority between the server's certificate and the one of
    /// the file a chain ends at must be for serving TLS where it says what
    /// it is for, and so must the server's; the authority the chain ends
    /// at is not read, as the Rust client reads none. Neither system's
    /// TLS asks each of these what the Rust client does.
    func testTheAuthoritiesOfAChainAreForServingTls() throws {
        let server = try pemCertificates(file: tlsFixture("server.pem"))[0]
        let between = try pemCertificates(file: tlsFixture("intermediate-ca.pem"))[0]
        let root = try pemCertificates(file: tlsFixture("chain-ca.pem"))[0]
        XCTAssertNil(chainRefusal([server, between, root]))
        XCTAssertNil(chainRefusal([server, root]))
        XCTAssertNil(chainRefusal([server]))
        let notForTls = "an authority the server's certificate was issued by is not one for serving TLS"
        for text in [anyUseAuthority, clientAuthority, noUseAuthority] {
            let authority = try certificate(text)
            XCTAssertEqual(chainRefusal([server, authority, root]), notForTls)
            XCTAssertEqual(chainRefusal([server, between, authority, root]), notForTls)
            // As the authority of the file, it is not read.
            XCTAssertNil(chainRefusal([server, authority]))
            // Nor is it a server's.
            XCTAssertEqual(chainRefusal([authority]), "the server's certificate is not one for serving TLS")
        }
        XCTAssertEqual(chainRefusal([server, [0x30, 0x03, 0x02, 0x01, 0x00], root]),
                       "an authority the server's certificate was issued by cannot be read")
        XCTAssertEqual(chainRefusal([]), "the server showed no certificate")
        // A server's certificate whose list of uses is empty serves none.
        XCTAssertEqual(chainRefusal([try certificate(noUseServerCertificate)]),
                       "the server's certificate is not one for serving TLS")
    }

    /// An RSA key's exponent must be odd, as the Rust client (ring) reads
    /// it. No tool makes such a key, so one byte of a certificate's is
    /// changed: its signature is not checked here.
    func testAnRsaKeyWithAnEvenExponentIsRefused() throws {
        let der = try certificate(selfSignedRsaCertificate)
        XCTAssertNil(chainRefusal([der]))
        // The exponent, 65537, as DER.
        let exponent: [UInt8] = [0x02, 0x03, 0x01, 0x00, 0x01]
        let at = try XCTUnwrap((0...(der.count - exponent.count)).first { der[$0..<($0 + exponent.count)].elementsEqual(exponent) })
        var even = der
        even[at + 4] = 0x02
        XCTAssertEqual(chainRefusal([even]), "a key of the chain is of a kind, size or form the Rust client does not take")
    }

    /// An RSA key's modulus and exponent are read as the Rust client
    /// (ring) reads them: a leading 0x00 only before a byte of 0x80 or
    /// more, and never negative. The same values written with a needless
    /// 0x00 (every element that holds one longer by a byte), and a modulus
    /// whose needed 0x00 is made 0xff, are refused. Signatures are not
    /// checked here.
    func testAnRsaKeyIsReadAsTheRustClientReadsItsIntegers() throws {
        let der = try certificate(selfSignedRsaCertificate)
        XCTAssertNil(chainRefusal([der]))
        let refused = "a key of the chain is of a kind, size or form the Rust client does not take"
        // The certificate, what its signature covers, its key, the key's
        // BIT STRING, and the SEQUENCE of the modulus and the exponent.
        let outer = try XCTUnwrap(derElements(der[...])?.first)
        let signed = try XCTUnwrap(derElements(outer.content)?.first)
        let fields = try XCTUnwrap(derElements(signed.content))
        XCTAssertEqual(fields.count, 8)
        let info = fields[6]
        let bits = try XCTUnwrap(derElements(info.content)?.last)
        let key = try XCTUnwrap(derElements(bits.content.dropFirst())?.first)
        let numbers = try XCTUnwrap(derElements(key.content))
        XCTAssertEqual(numbers.count, 2)
        // `der` with `byte` put in at `index`, the length of each element
        // of `holding` one more, in the form it has.
        func grown(_ holding: [DerElement], inserting byte: UInt8, at index: Int) -> [UInt8] {
            var changed = der
            for element in holding {
                let start = element.content.startIndex
                let count = element.content.count
                XCTAssertFalse([0x7f, 0xff, 0xffff].contains(count), "a length that changes form")
                if count < 0x100 {
                    changed[start - 1] = UInt8(count + 1)
                } else {
                    changed[start - 2] = UInt8((count + 1) >> 8)
                    changed[start - 1] = UInt8((count + 1) & 0xff)
                }
            }
            changed.insert(byte, at: index)
            return changed
        }
        // `der` with a 0x00 before the contents of `number`.
        func padded(_ number: DerElement) -> [UInt8] {
            grown([outer, signed, info, bits, key, number], inserting: 0x00, at: number.content.startIndex)
        }
        let exponent = padded(numbers[1])
        let at = numbers[1].content.startIndex
        XCTAssertEqual(Array(exponent[(at - 2)..<(at + 4)]), [0x02, 0x04, 0x00, 0x01, 0x00, 0x01])
        XCTAssertEqual(chainRefusal([exponent]), refused)
        // The exponent's length in the long form, in more bytes than it
        // needs: ring refuses it.
        let longForm = grown([outer, signed, info, bits, key], inserting: 0x81, at: at - 1)
        XCTAssertEqual(Array(longForm[(at - 2)..<(at + 4)]), [0x02, 0x81, 0x03, 0x01, 0x00, 0x01])
        XCTAssertEqual(chainRefusal([longForm]), refused)
        // The modulus's length, 0x101, with a 0x00 before it.
        let modulusAt = numbers[0].content.startIndex
        var zeroFirst = grown([outer, signed, info, bits, key], inserting: 0x00, at: modulusAt - 2)
        zeroFirst[modulusAt - 3] = 0x83
        XCTAssertEqual(Array(zeroFirst[(modulusAt - 4)..<(modulusAt + 2)]), [0x02, 0x83, 0x00, 0x01, 0x01, 0x00])
        XCTAssertEqual(chainRefusal([zeroFirst]), refused)
        XCTAssertEqual(chainRefusal([padded(numbers[0])]), refused)
        XCTAssertEqual(numbers[0].content.first, 0x00)
        var negative = der
        negative[numbers[0].content.startIndex] = 0xff
        XCTAssertEqual(chainRefusal([negative]), refused)
    }

    /// A key the Rust client distrusts (webpki's DISTRUSTED_SPKIS) is
    /// refused wherever it stands in a chain, the authority the chain ends
    /// at too. No one holds such a key, so one is put in place of a
    /// certificate's own, as long: signatures are not checked here.
    func testAKeyTheRustClientDistrustsIsRefused() throws {
        let server = try pemCertificates(file: tlsFixture("server.pem"))[0]
        let root = try pemCertificates(file: tlsFixture("chain-ca.pem"))[0]
        let der = try certificate(selfSignedP384Certificate)
        XCTAssertNil(chainRefusal([der]))
        XCTAssertNil(chainRefusal([server, der]))
        // Its key, EC on P-384, 120 bytes of DER as each distrusted key is.
        let own = bytes("3076301006072a8648ce3d020106052b81040022")
        let at = try XCTUnwrap((0...(der.count - own.count)).first { der[$0..<($0 + own.count)].elementsEqual(own) })
        // eMudhra's EMDVTLSCAG3B.
        let emudhra = bytes(
            "3076301006072a8648ce3d020106052b8104002203620004e79ed9c04a9773c4" +
            "735e51111da85ac2bd5e64ab374b80e12cbc2038ec1e4f0e3b812fc9859e1e67" +
            "afb04e2f8bc97f7485ba65aa911ee8a4e45b62d5cc03d56be678b3c38cb4dc93" +
            "7ca2460e238453c892935d29d44f91e15606b63ccedab468"
        )
        XCTAssertEqual(emudhra.count, 120)
        var distrusted = der
        distrusted.replaceSubrange(at..<(at + 120), with: emudhra)
        let why = "a key of the chain is one the Rust client distrusts"
        XCTAssertEqual(chainRefusal([distrusted]), why)
        XCTAssertEqual(chainRefusal([server, distrusted, root]), why)
        XCTAssertEqual(chainRefusal([server, distrusted]), why)
    }
}

/// Self-signed, for DNS:*.wild.test and DNS:Exact.Test, to serve TLS and
/// to be a client.
private let wildcardCertificate = """
-----BEGIN CERTIFICATE-----
MIIBujCCAWCgAwIBAgIUEyhPiNp2U8bwzTmgVuLrWBYV3F8wCgYIKoZIzj0EAwIw
DzENMAsGA1UEAwwEd2lsZDAgFw0yNjEyMTcwNzAzNDRaGA8yMTI2MTEyMzA3MDM0
NFowDzENMAsGA1UEAwwEd2lsZDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABKwe
Az7uF4K9t0cY+/F7mspV2nCPeOwamBCvYO1NbLR2/7vZ6PBsGm0s+PJnSBAmKZgD
sV0y9j2+u1M1zmvmmDSjgZcwgZQwHQYDVR0OBBYEFMjqPplQq3ROtQfPFIIw8mjR
w9A4MB8GA1UdIwQYMBaAFMjqPplQq3ROtQfPFIIw8mjRw9A4MA8GA1UdEwEB/wQF
MAMBAf8wIgYDVR0RBBswGYILKi53aWxkLnRlc3SCCkV4YWN0LlRlc3QwHQYDVR0l
BBYwFAYIKwYBBQUHAwEGCCsGAQUFBwMCMAoGCCqGSM49BAMCA0gAMEUCIDYda5gb
TvSL/K/qC2YsH9jG6sAEn2qFvB6GuqmqmTWJAiEAxi4vxN05bcmaGAbuUR5ZWK2q
1XhLeI09JOVgyxAxIoc=
-----END CERTIFICATE-----
"""

/// Self-signed, for DNS:localhost and IP:127.0.0.1, to be a client alone.
private let clientCertificate = """
-----BEGIN CERTIFICATE-----
MIIBsTCCAVigAwIBAgIUU0CVAjUVVkzsVhZxLT6Av9eDE/8wCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIxNzA3MDM0NFoYDzIxMjYxMTIz
MDcwMzQ0WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAAQJQ3cpyVR8Op8GMRoilEFJhpnnoU+gBJFfo4+MkGE74ZBgIskQ5vBa
uO+3PIHcm0lIR5hNw1pamTMZNldznE9bo4GFMIGCMB0GA1UdDgQWBBQCK7b27I3Y
7rI2MQj5JktJmBolNDAfBgNVHSMEGDAWgBQCK7b27I3Y7rI2MQj5JktJmBolNDAP
BgNVHRMBAf8EBTADAQH/MBoGA1UdEQQTMBGCCWxvY2FsaG9zdIcEfwAAATATBgNV
HSUEDDAKBggrBgEFBQcDAjAKBggqhkjOPQQDAgNHADBEAiA9Oa8MiZrbPJFHos7P
l6hJcspOCsdPUpespEuBoskR0gIgavlZBcPgT4UcFdNlRp+dqJBW6s8eSYzEbVHG
xVX/Jto=
-----END CERTIFICATE-----
"""

/// Self-signed (ECDSA, P-256, SHA-256), for DNS:localhost and IP:127.0.0.1.
private let selfSignedCertificate = """
-----BEGIN CERTIFICATE-----
MIIBlDCCATugAwIBAgIURifsBh5R8Jxz4Lp7LOUd56i9F2YwCgYIKoZIzj0EAwIw
GjEYMBYGA1UEAwwPc2VsZi1uYW1lZC50ZXN0MCAXDTI2MTIxNzEwMTkzMloYDzIx
MjYxMTIzMTAxOTMyWjAaMRgwFgYDVQQDDA9zZWxmLW5hbWVkLnRlc3QwWTATBgcq
hkjOPQIBBggqhkjOPQMBBwNCAAQn/qtsCiuu7F+ldrbLaXdq/L42JRUWuM5dxn/D
ELEZFZdyTXq5Mr7zCBCfsZJGg+AYnAj33J8/6F/QXGaDPyi5o10wWzAJBgNVHRME
AjAAMBoGA1UdEQQTMBGCCWxvY2FsaG9zdIcEfwAAATATBgNVHSUEDDAKBggrBgEF
BQcDATAdBgNVHQ4EFgQUNUwLzkq29rt20jQiItPdbciiVGUwCgYIKoZIzj0EAwID
RwAwRAIgWNLOPf1Jbtn6O+N+1MhDX/p6yIDoaY+HNW+WW4W7VdcCIHnzkG8uiBYf
nDAI1OSrvs8w3FnFeJtL7wGAIQvekQdd
-----END CERTIFICATE-----
"""

/// Self-signed (RSA 2048, SHA-256), for DNS:localhost and IP:127.0.0.1.
private let selfSignedRsaCertificate = """
-----BEGIN CERTIFICATE-----
MIIDEzCCAfugAwIBAgIUAOMfce/IAWHMB2ChtdECVlnHgkYwDQYJKoZIhvcNAQEL
BQAwEzERMA8GA1UEAwwIcnNhLnRlc3QwIBcNMjYxMjE3MTAyMTQ0WhgPMjEyNjEx
MjMxMDIxNDRaMBMxETAPBgNVBAMMCHJzYS50ZXN0MIIBIjANBgkqhkiG9w0BAQEF
AAOCAQ8AMIIBCgKCAQEAr4sV78IGNoAAmQ/9cWNI4WQre2aWic/+aQrYUOZNjb4R
asNCa6Beso4OkEFLoeHicILB7yHZG15ILHlk6qKe/oyl7LOMt+UywwW/QJTyCIkb
+q6yrIkaAAbw8gBSY4X2rRCS57r5/XP3IX8sGpcSaGfwRZJNylBoDbkpxziVBFFU
CKxUEdjYnzPsLUMzp3NUlfZZGgFqAUMvRoAjG0NXm8iVa5ipWMJduXgiu8IkDrht
NUMMhFspBCwF+vhPCmefLKkxIxuS3NYm2MXwZ80glMmtcFbqMXm9UFdRzP9Ggtla
2/zj4GCuUaG95+x3HSmd5JtEK7IR0f/4UFQwpFyTQQIDAQABo10wWzAJBgNVHRME
AjAAMBoGA1UdEQQTMBGCCWxvY2FsaG9zdIcEfwAAATATBgNVHSUEDDAKBggrBgEF
BQcDATAdBgNVHQ4EFgQU20QW4pyJDLkgMFi96+7PaeJ3b9owDQYJKoZIhvcNAQEL
BQADggEBAFkQOlLsFdEwKcZ3U5FKFs1UbLXLq9Xw+IojFjz+EpD7sb2M1Mb51Fsi
eFKJGAegkxoYcR0FM/F7sq6xvKJ9ZmEaeMhO/pXWbOriRC9JKGUKRdcu1oVgkD/v
2JEovk9kZT1eDauyGLlrR/9uOdx1j2O6885er+g6n8ld4pLK0Xs6TC+Y0F9oRfhR
Ejq+DrIoAaGYsHxKEwU0irI7uwAig5Weg5TGmOaKq27+yTBP9Lg4Mo6S4sgm46Tn
mm5bgYv4OvmJuieaZckD4DeZy9hHhVtF8yoaYo4SKeuxYOILsWL3qYyQYSEMN2PU
3ZO5RYxq23g65ttyK1WOO6zSomUf1sg=
-----END CERTIFICATE-----
"""

/// Self-signed (ECDSA, P-384, SHA-384), for DNS:localhost and IP:127.0.0.1.
private let selfSignedP384Certificate = """
-----BEGIN CERTIFICATE-----
MIIBxzCCAUygAwIBAgIUNRT8JOYPZ/6azG4rgbcEGsUPPiowCgYIKoZIzj0EAwMw
FDESMBAGA1UEAwwJcDM4NC50ZXN0MCAXDTI2MTIxNzEwMjE0NFoYDzIxMjYxMTIz
MTAyMTQ0WjAUMRIwEAYDVQQDDAlwMzg0LnRlc3QwdjAQBgcqhkjOPQIBBgUrgQQA
IgNiAASEtBf0ibzm/hOWZKdK2o7iLaIVRyjlKAixqhbqZOncCpiMVXekMZ14Jl13
Us6WEQPNJcu7xIQUNfwoC3kkcpFwkSGB81u3XMpdJje7gPsMrsgaK9XvcqF9rnYc
QbPvz/KjXTBbMAkGA1UdEwQCMAAwGgYDVR0RBBMwEYIJbG9jYWxob3N0hwR/AAAB
MBMGA1UdJQQMMAoGCCsGAQUFBwMBMB0GA1UdDgQWBBTN73wpDI+wAlTmYdP4aGKO
VVlvEDAKBggqhkjOPQQDAwNpADBmAjEAzi1ylxcQdBiccArvXPidM9+xfp8Vyt8d
0BREclZlVjUvu+FWisdNOAYV25LNgy/HAjEA3Z0BkjaBYz4E1otnMptRyIHgFir8
N4DRobd8V1GBCsDNJbSlVJhEK6h4u3MC/915
-----END CERTIFICATE-----
"""

/// Named as its own issuer, with the key of `selfSignedCertificate`, but signed by
/// another key, its key identifiers differing.
private let namedWithKeyIdsCertificate = """
-----BEGIN CERTIFICATE-----
MIIBjjCCATSgAwIBAgIBBzAKBggqhkjOPQQDAjAaMRgwFgYDVQQDDA9zZWxmLW5h
bWVkLnRlc3QwIBcNMjYxMjE3MTAxOTMyWhgPMjEyNjExMjMxMDE5MzJaMBoxGDAW
BgNVBAMMD3NlbGYtbmFtZWQudGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IA
BCf+q2wKK67sX6V2tstpd2r8vjYlFRa4zl3Gf8MQsRkVl3JNerkyvvMIEJ+xkkaD
4BicCPfcnz/oX9BcZoM/KLmjaTBnMAkGA1UdEwQCMAAwGgYDVR0RBBMwEYIJbG9j
YWxob3N0hwR/AAABMB0GA1UdDgQWBBQ1TAvOSrb2u3bSNCIi091tyKJUZTAfBgNV
HSMEGDAWgBRaPmlntvxPMn4grTsD8VHi7MYsHTAKBggqhkjOPQQDAgNIADBFAiEA
xMw1ICMP9euOaD6FjRW9dWQitaZuX066yhGhprL4M9oCIC6enLpw0lwx1xwAAfbx
58X4bzz+Mqg8qAXlkuuSKL2L
-----END CERTIFICATE-----
"""

/// The same, with no key identifiers.
private let namedWithoutKeyIdsCertificate = """
-----BEGIN CERTIFICATE-----
MIIBTTCB9KADAgECAgEHMAoGCCqGSM49BAMCMBoxGDAWBgNVBAMMD3NlbGYtbmFt
ZWQudGVzdDAgFw0yNjEyMTcxMDE5MzJaGA8yMTI2MTEyMzEwMTkzMlowGjEYMBYG
A1UEAwwPc2VsZi1uYW1lZC50ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE
J/6rbAorruxfpXa2y2l3avy+NiUVFrjOXcZ/wxCxGRWXck16uTK+8wgQn7GSRoPg
GJwI99yfP+hf0Fxmgz8ouaMpMCcwCQYDVR0TBAIwADAaBgNVHREEEzARgglsb2Nh
bGhvc3SHBH8AAAEwCgYIKoZIzj0EAwIDSAAwRQIhAKOfyFpWOKi9eYXr/Yat5lHx
kynvrwIzo+/CZYjGTQM1AiAedKQjWGBSxm9ikrBrqo9PJCU3x0OZrR9TpRV55FnL
JA==
-----END CERTIFICATE-----
"""

/// Self-signed, for DNS:localhost and IP:127.0.0.1, constraining names to
/// those under `.example.test`.
private let selfSignedConstrainedCertificate = """
-----BEGIN CERTIFICATE-----
MIIBmDCCAT6gAwIBAgIUJPYgRg4Gxy6vLGIdR4vzCLetUrswCgYIKoZIzj0EAwIw
FzEVMBMGA1UEAwwMc2VsZi1uYy50ZXN0MCAXDTI2MTIxNzEwMTkzMloYDzIxMjYx
MTIzMTAxOTMyWjAXMRUwEwYDVQQDDAxzZWxmLW5jLnRlc3QwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAARGo+vMrY+ROE5wMcM2gj4tYpqXcH9tEIxWC45Pf1ndUGp+
F8zjlAqru5phoRJCfpu0YAMqEdL1C0LUtSRfPIvJo2YwZDAJBgNVHRMEAjAAMBoG
A1UdEQQTMBGCCWxvY2FsaG9zdIcEfwAAATAcBgNVHR4EFTAToBEwD4INLmV4YW1w
bGUudGVzdDAdBgNVHQ4EFgQUsyzhfnaLSqeBRfp2Trm4PWPNPZIwCgYIKoZIzj0E
AwIDSAAwRQIgYk8m6ERX0m1KUMe3R5UieUv7bINFBCJEIfMIMcenp6kCIQCI8L6f
iv7EYVzHh/6FvhtYoyx5j6UJS+uWO2z5u7S9NA==
-----END CERTIFICATE-----
"""

/// An authority issued by another, for any use alone (anyExtendedKeyUsage).
private let anyUseAuthority = """
-----BEGIN CERTIFICATE-----
MIIBjjCCATWgAwIBAgIITVKDcinZSfMwCgYIKoZIzj0EAwIwDzENMAsGA1UEAwwE
cm9vdDAgFw0yNjEyMTcxMDE5MzFaGA8yMTI2MTEyMzEwMTkzMVowFDESMBAGA1UE
AwwJaW50ZXItYW55MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE5Nxg6kUm8Ny6
Wu7jaiCExgBeLYXT1UcJP5UfYlc0Mpy5w1bPOLzBT5VvHMUZHJVW/zZk2jWEgmuu
sGFVf1sU56N0MHIwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwDwYD
VR0lBAgwBgYEVR0lADAdBgNVHQ4EFgQUusMqD03nSN0c1ofscYeGkrAcr3kwHwYD
VR0jBBgwFoAUA6i/eZS968QEu+/nYIEFoEjx8bowCgYIKoZIzj0EAwIDRwAwRAIg
d254qrDNZEhZPJAs8UtxDzcxkdQS/TBj9mqv12NaqW0CIFN0mIuT0Da7/vnDzDx1
xd2gB7FAvaBCXy/t7t1gak7f
-----END CERTIFICATE-----
"""

/// An authority issued by another, for clients alone.
private let clientAuthority = """
-----BEGIN CERTIFICATE-----
MIIBlzCCATygAwIBAgIIHoyf4iQrLl8wCgYIKoZIzj0EAwIwDzENMAsGA1UEAwwE
cm9vdDAgFw0yNjEyMTcxMDE5MzJaGA8yMTI2MTEyMzEwMTkzMlowFzEVMBMGA1UE
AwwMaW50ZXItY2xpZW50MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAExi3WD/Kc
pFSHedDOCM2TlcDiRxLEMGm6SKGNHQlQdqjVpS777nY1gANAIUeOjRpPTHnMi3wP
SKwEexbp+PmDW6N4MHYwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYw
EwYDVR0lBAwwCgYIKwYBBQUHAwIwHQYDVR0OBBYEFKCOhrWfQotBYn8I37n95Jzt
kgWPMB8GA1UdIwQYMBaAFAOov3mUvevEBLvv52CBBaBI8fG6MAoGCCqGSM49BAMC
A0kAMEYCIQCtt75Uez62U4Qtrpv5UumwPSBI3itywW5dluvmFx4gWQIhAODiMYDQ
kmik58RAdHu6P/mLFGy9lcspsDIorZWvhh9p
-----END CERTIFICATE-----
"""

/// An authority issued by another, whose list of uses is empty.
private let noUseAuthority = """
-----BEGIN CERTIFICATE-----
MIIBizCCATGgAwIBAgIIFeKK0JF7hQowCgYIKoZIzj0EAwIwDzENMAsGA1UEAwwE
cm9vdDAgFw0yNjEyMTcxMDE5MzJaGA8yMTI2MTEyMzEwMTkzMlowFjEUMBIGA1UE
AwwLaW50ZXItZW1wdHkwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAQJ6i46HsM3
8xkWFeFf5ljfr+Atzz8MYh13PrROoL2wAFobQ1pXX9utDmwKjygtV4aNzzesZjnR
Z5YzlNjfM7Meo24wbDAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAJ
BgNVHSUEAjAAMB0GA1UdDgQWBBTEuk7U/pW8G9R5LX/cYRCSKfuj7TAfBgNVHSME
GDAWgBQDqL95lL3rxAS77+dggQWgSPHxujAKBggqhkjOPQQDAgNIADBFAiBEdkTp
7DWWkjUg2yO49cQeOX8lMcVRiwtw/YR/x2/RzgIhANP4WDBfMbBS38m6hQT3CdUC
N31nJhqIWzpn5gmTjiIU
-----END CERTIFICATE-----
"""

/// For DNS:localhost and IP:127.0.0.1, issued by an authority, its list of uses
/// empty.
private let noUseServerCertificate = """
-----BEGIN CERTIFICATE-----
MIIBlDCCATugAwIBAgIJAIg4LMosySebMAoGCCqGSM49BAMCMA8xDTALBgNVBAMM
BHJvb3QwIBcNMjYxMjE3MTAxOTMyWhgPMjEyNjExMjMxMDE5MzJaMBkxFzAVBgNV
BAMMDmxlYWYtZW1wdHktZWt1MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEXywK
2nASDtmbOdBGr9rB4ORxi7LJu/WzK0UG7u1S6bWmRz7mVFmn5kPof2265t0p5cTH
nGHkPYgPNR8QYLlcy6N0MHIwCQYDVR0TBAIwADAaBgNVHREEEzARgglsb2NhbGhv
c3SHBH8AAAEwCQYDVR0lBAIwADAdBgNVHQ4EFgQUThEuUlL+Kuo01o/n/5YCp8qs
6gkwHwYDVR0jBBgwFoAUA6i/eZS968QEu+/nYIEFoEjx8bowCgYIKoZIzj0EAwID
RwAwRAIgLDDcYnAKXDHLhjsaX7th/4Q0FoPg0sfCfw0/22MW9eUCIFyzs7to89uh
BRu2BJLTPwMU06UYuR6KPLSrTCCgvVHp
-----END CERTIFICATE-----
"""

#if os(Linux)
/// A Unix domain socket whose server accepts nothing: Linux keeps one
/// connection waiting, and answers each after it, from a socket that does
/// not wait, with EAGAIN.
final class FullSocketTests: XCTestCase {
    func testAConnectionToAFullSocketEndsAtTheConnectTimeout() throws {
        let path = "/tmp/database-swift-full-\(ProcessInfo.processInfo.processIdentifier).sock"
        unlink(path)
        let stream = Int32(SOCK_STREAM.rawValue)
        let listener = socket(AF_UNIX, stream, 0)
        XCTAssertGreaterThanOrEqual(listener, 0)
        var held: [Int32] = [listener]
        defer {
            for fd in held {
                close(fd)
            }
            unlink(path)
        }
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            for (i, byte) in bytes.enumerated() {
                raw[i] = byte
            }
        }
        let length = socklen_t(MemoryLayout<sockaddr_un>.size)
        let bound: Int32 = withUnsafePointer(to: &address) { pointer -> Int32 in
            return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
                return bind(listener, raw, length)
            }
        }
        XCTAssertEqual(bound, 0)
        XCTAssertEqual(listen(listener, 0), 0)
        // Connections that do not wait, until the queue is full.
        var full = false
        for _ in 0..<64 {
            let fd = socket(AF_UNIX, stream, 0)
            XCTAssertGreaterThanOrEqual(fd, 0)
            held.append(fd)
            _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK)
            let made: Int32 = withUnsafePointer(to: &address) { pointer -> Int32 in
                return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
                    return connect(fd, raw, length)
                }
            }
            if made != 0 && errno == EAGAIN {
                full = true
                break
            }
        }
        XCTAssertTrue(full)
        var config = Config(host: "nowhere.invalid", port: 1, database: "test", password: testPassword)
        config.socket = path
        config.connectTimeout = 0.2
        XCTAssertThrowsError(try Client.connect(config)) { error in
            XCTAssertEqual((error as? DbError)?.code, .connection, "\(error)")
            XCTAssertEqual((error as? DbError)?.message, "timed out connecting to the database at \(path)")
        }
    }
}
#endif

// MARK: - A transport that answers as a script says

private func framed(_ w: Writer) -> [UInt8] {
    let length = UInt32(w.buf.count)
    return [UInt8(length & 0xFF), UInt8(length >> 8 & 0xFF), UInt8(length >> 16 & 0xFF), UInt8(length >> 24)] + w.buf
}

private func okFrame() -> Writer {
    let w = Writer()
    w.u8(rOk)
    return w
}

private func errorFrame(_ code: ErrorCode, _ message: String) -> Writer {
    let w = Writer()
    w.u8(rError)
    w.u8(code.rawValue)
    w.text(message)
    w.optText(nil)
    w.optText(nil)
    return w
}

/// What an explain answers: one row of its figures.
private func explainFrame() -> Writer {
    return rowsFrame(["index_entries", "rows_read", "rows_returned", "micros"], [[.int(0), .int(0), .int(0), .int(0)]])
}

private func rowsFrame(_ columns: [String] = ["a"], _ rows: [[Value]] = [], affected: UInt64 = 0) -> Writer {
    let w = Writer()
    w.u8(rRows)
    w.flag(false)
    w.texts(columns)
    w.varint(affected)
    w.flag(false)
    w.varint(UInt64(rows.count))
    for row in rows {
        for value in row {
            try! putValue(w, value)
        }
    }
    return w
}

/// What a request is, in a few words: `begin 2 query` for an optimistic
/// transaction begun with a query, `prepared+statement` for a prepared
/// statement sent with its statement.
func shape(_ payload: [UInt8]) throws -> String {
    let r = Reader(payload)
    _ = try r.varint()
    return try shapeOf(r)
}

private func shapeOf(_ r: Reader) throws -> String {
    let tag = try r.u8()
    switch tag {
    case kBeginWith:
        let kind = try r.u8()
        _ = try r.varint()
        return "begin \(kind) " + (try shapeOf(r))
    case kExplain:
        return "explain " + (try shapeOf(r))
    case kPrepared:
        _ = try r.varint()
        return try r.u8() == 1 ? "prepared+statement" : "prepared"
    case kQuery:
        return "query"
    case kInsert:
        return "insert"
    case kCommit:
        return "commit"
    case kRollback:
        return "rollback"
    case kBatch:
        return "batch"
    case kPing:
        return "ping"
    case kBegin:
        return "begin \(try r.u8())"
    default:
        return "request \(tag)"
    }
}

/// Answers a greeting itself, and every other request as `answer` says,
/// keeping the shape of each. It stands for a server, which keeps the
/// prepared statements a connection sent it.
final class Scripted: KeepsStatements {
    private(set) var sent: [String] = []
    /// Each request after the greeting, as it was sent.
    private(set) var requests: [[UInt8]] = []
    private(set) var greetings = 0
    private let answer: (String) -> [Writer]

    init(_ answer: @escaping (String) -> [Writer]) {
        self.answer = answer
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        let payload = Array(frame[4...])
        let r = Reader(payload)
        _ = try r.varint()
        if try r.u8() == kHello {
            greetings += 1
            let w = Writer()
            w.u8(rHello)
            w.u32(protocolVersion)
            w.text("scripted")
            return framed(w)
        }
        let what = try shape(payload)
        sent.append(what)
        requests.append(payload)
        return answer(what).flatMap { framed($0) }
    }

    func close() {}

    /// The kind of each transaction begun, in order.
    var begun: [UInt8] {
        return sent.compactMap { what -> UInt8? in
            let words = what.split(separator: " ")
            return words.first == "begin" && words.count > 1 ? UInt8(words[1]) : nil
        }
    }
}

/// A transport as the database held in the process is one: it answers as
/// `inner` does, and keeps no statements.
private final class KeepsNone: Transport {
    let inner: Scripted

    init(_ inner: Scripted) {
        self.inner = inner
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        return try inner.call(frame, timeout: timeout)
    }

    func close() {
        inner.close()
    }
}

/// A client of `transport`, opened lazily: `Client.connect`'s ping would
/// be the first of what the transport is sent.
private func scriptedClient(_ transport: Scripted, optimisticRuns: Int = 2) throws -> Client {
    var config = Config(host: "", port: 0, database: "shop")
    config.poolSize = 1
    config.optimisticRuns = optimisticRuns
    return try Client.lazy(config, connector: { transport })
}

/// Answers statements with no rows, and with `conflict` while
/// `conflicting` is set and the transaction is optimistic: its commit, or
/// with `inWork` its second statement, inside the work.
private final class Writers {
    var conflicting = true
    let inWork: Bool
    private var kind: String = ""

    init(inWork: Bool = false) {
        self.inWork = inWork
    }

    lazy var transport = Scripted { [unowned self] what in
        if what.hasPrefix("begin") {
            self.kind = what
        }
        let conflict = self.conflicting && self.kind.hasPrefix("begin 2")
        if what == "commit" {
            return [conflict && !self.inWork ? errorFrame(.conflict, "changed meanwhile") : okFrame()]
        }
        if what == "rollback" || what == "ping" {
            return [okFrame()]
        }
        if what == "query" && conflict && self.inWork {
            return [errorFrame(.conflict, "changed meanwhile")]
        }
        return [rowsFrame()]
    }
}

final class ScriptedTests: XCTestCase {
    func testAPreparedStatementIsSentOnceAndAgainWhenTheServerLetItGo() throws {
        var forget = false
        let transport = Scripted { what in
            if what == "prepared" && forget {
                forget = false
                return [errorFrame(.notPrepared, "statement 1 is not kept")]
            }
            return [what.hasPrefix("explain") ? explainFrame() : rowsFrame()]
        }
        let db = try scriptedClient(transport)
        let prepared = Prepared(byKey())
        XCTAssertEqual(try db.execute(prepared, [1]).count, 0)
        _ = try db.execute(prepared, [2])
        forget = true
        _ = try db.execute(prepared, [3])
        _ = try db.execute(prepared, [4])
        _ = try db.explainPrepared(prepared, [5])
        XCTAssertEqual(transport.sent, ["prepared+statement", "prepared", "prepared", "prepared+statement", "prepared", "explain prepared"])
    }

    /// The database held in the process keeps no prepared statement for
    /// a connection, as a server does: through a transport that is not a
    /// server's, each run sends its statement whole.
    func testAPreparedStatementIsSentWholeEachTimeThroughATransport() throws {
        let transport = KeepsNone(Scripted { what in [what == "rollback" ? okFrame() : what.hasPrefix("explain") ? explainFrame() : rowsFrame()] })
        var config = Config(host: "", port: 0, database: "shop")
        config.poolSize = 1
        let db = try Client.lazy(config, connector: { transport })
        let prepared = Prepared(byKey())
        for n in 1...4 {
            _ = try db.execute(prepared, [n])
        }
        _ = try db.explainPrepared(prepared, [5])
        try db.read { tx in
            _ = try tx.execute(prepared, [6])
        }
        XCTAssertEqual(transport.inner.sent, Array(repeating: "prepared+statement", count: 4) + ["explain prepared+statement", "begin 0 prepared+statement", "rollback"])
    }

    func testARefusedStatementIsSentWholeAgain() throws {
        var answers: [Writer] = [errorFrame(.invalidRequest, "no such table"), errorFrame(.uniqueViolation, "taken")]
        let transport = Scripted { _ in
            return [answers.isEmpty ? rowsFrame() : answers.removeFirst()]
        }
        let db = try scriptedClient(transport)
        let prepared = Prepared(Insert.into("t").set("a", param(0)))
        // Refused as it stood: the server may not have kept it.
        XCTAssertThrowsError(try db.execute(prepared, [1]))
        // Refused for what it did: the server keeps it.
        XCTAssertThrowsError(try db.execute(prepared, [1]))
        _ = try db.execute(prepared, [1])
        XCTAssertEqual(transport.sent, ["prepared+statement", "prepared+statement", "prepared"])
    }

    func testATransactionBeginsWithItsFirstStatement() throws {
        let transport = Scripted { what in
            return [what.hasSuffix("query") || what.hasSuffix("prepared+statement") ? rowsFrame() : okFrame()]
        }
        let db = try scriptedClient(transport)
        try db.exclusive { tx in
            _ = try tx.query(Query.table("t").planned())
            _ = try tx.query(Query.table("t").planned())
        }
        try db.read { tx in
            _ = try tx.execute(Prepared(byKey()), [1])
        }
        XCTAssertEqual(transport.sent, ["begin 1 query", "query", "commit", "begin 0 prepared+statement", "rollback"])
        // One that runs no statement sends nothing.
        let before = transport.sent.count
        XCTAssertEqual(try db.exclusive { _ in 5 }, 5)
        try db.read { _ in }
        XCTAssertEqual(try db.transaction { _ in "done" }, "done")
        XCTAssertEqual(transport.sent.count, before)
        XCTAssertEqual(transport.greetings, 1)
    }

    func testAStatementRefusedBeforeItIsSentLeavesTheTransactionToBegin() throws {
        let transport = Scripted { what in
            return [what.hasSuffix("query") ? rowsFrame() : okFrame()]
        }
        let db = try scriptedClient(transport)
        try db.exclusive { tx in
            XCTAssertThrowsError(try tx.query(Query.table("t").planned().filter(col("a").eq(Value.json(.double(Double.nan))))))
            _ = try tx.query(Query.table("t").planned())
        }
        XCTAssertEqual(transport.sent, ["begin 1 query", "commit"])
    }

    func testRunsBesideTheOthersFollowTheConflicts() throws {
        try followTheConflicts(Writers())
    }

    /// The same where the conflict is not the commit's but the answer to
    /// a statement inside the work, which then throws.
    func testRunsBesideTheOthersFollowTheConflictsInsideTheWork() throws {
        let writers = Writers(inWork: true)
        try followTheConflicts(writers)
        XCTAssertTrue(writers.transport.sent.contains("rollback"))
    }

    private func followTheConflicts(_ writers: Writers) throws {
        let db = try scriptedClient(writers.transport)
        func run() throws -> [UInt8] {
            let before = writers.transport.begun.count
            try db.transaction { tx in
                _ = try tx.query(Query.table("t").planned())
                _ = try tx.query(Query.table("t").planned())
            }
            return Array(writers.transport.begun[before...])
        }
        // Two runs beside the others, then the write lock; until a third
        // of the first runs conflict, when a second run is not made.
        for _ in 0..<3 {
            XCTAssertEqual(try run(), [2, 2, 1])
        }
        XCTAssertEqual(try run(), [2, 1])
        // From then on one transaction in eight runs beside the others,
        // and the rest take the lock at once.
        XCTAssertEqual(try run(), [2, 1])
        for _ in 0..<7 {
            XCTAssertEqual(try run(), [1])
        }
        // The conflicts are over: the next that runs beside the others
        // commits, and stands for the eight.
        writers.conflicting = false
        XCTAssertEqual(try run(), [2])
        XCTAssertEqual(try run(), [2])
    }

    func testOptimisticRunsAreAsConfigured() throws {
        let cases: [(Int, [UInt8])] = [(1, [2, 1]), (0, [1]), (3, [2, 2, 2, 1])]
        for (runs, expected) in cases {
            let writers = Writers()
            let db = try scriptedClient(writers.transport, optimisticRuns: runs)
            try db.transaction { tx in
                _ = try tx.query(Query.table("t").planned())
            }
            XCTAssertEqual(writers.transport.begun, expected, "\(runs)")
        }
        var config = Config(host: "h", database: "d")
        config.optimisticRuns = -1
        XCTAssertThrowsError(try Client.lazy(config)) { error in
            XCTAssertTrue(error is ValueError, "\(error)")
        }
    }

    /// On a sharded database the only writer of one shard is not the
    /// only writer of two: a transaction refused a second shard in its
    /// run as the only writer is run beside the others again.
    func testARunRefusedASecondShardIsFollowedByRunsBesideTheOthers() throws {
        // A server that refuses the only writer of a shard its second
        // statement, as one for another shard, and answers each commit
        // made beside the others with a conflict while `conflicting`.
        var conflicting = true
        func sharded() -> Scripted {
            var kind = ""
            return Scripted { what in
                if what.hasPrefix("begin") {
                    kind = what
                }
                if what == "query" && kind.hasPrefix("begin 1") {
                    return [errorFrame(.severalShards, "this one has come to a second shard")]
                }
                if what == "commit" {
                    return [conflicting ? errorFrame(.conflict, "changed meanwhile") : okFrame()]
                }
                return [what == "rollback" ? okFrame() : rowsFrame()]
            }
        }
        var runs = 0
        func work(_ tx: Transaction) throws -> Int {
            runs += 1
            _ = try tx.query(Query.table("t").planned())
            _ = try tx.query(Query.table("t").planned())
            return runs
        }

        // Beaten every time: two runs beside the others, one as the only
        // writer, which is refused and undone, and then beside the others
        // until 24 runs were made in all. The last conflict is the
        // caller's.
        let transport = sharded()
        let db = try scriptedClient(transport)
        XCTAssertThrowsError(try db.transaction(work)) { error in
            XCTAssertEqual((error as? DbError)?.code, .conflict, "\(error)")
        }
        XCTAssertEqual(runs, 24)
        XCTAssertEqual(runsAcrossShards, 24)
        XCTAssertEqual(transport.begun, [2, 2, 1] + [UInt8](repeating: 2, count: 21))
        XCTAssertEqual(Array(transport.sent[6..<9]), ["begin 1 query", "query", "rollback"])

        // Sent to the write lock at once and refused there, it commits
        // beside the others where nothing conflicts.
        conflicting = false
        runs = 0
        let atOnce = sharded()
        let alone = try scriptedClient(atOnce, optimisticRuns: 0)
        XCTAssertEqual(try alone.transaction(work), 2)
        XCTAssertEqual(atOnce.sent, ["begin 1 query", "query", "rollback", "begin 2 query", "query", "commit"])
    }

    func testABatchHasOneResultForEachStatement() throws {
        var unmet = false
        let transport = Scripted { what in
            if what == "batch" && unmet {
                unmet = false
                return [errorFrame(.unmet, "statement 1 affected 0 rows, not 1")]
            }
            return what == "batch" ? [rowsFrame(["a"], [[.int(1)]], affected: 1), rowsFrame([], [], affected: 2)] : [okFrame()]
        }
        let db = try scriptedClient(transport)
        XCTAssertEqual(try db.batch(Batch()), [])
        let batch = Batch()
            .add(Query.table("t").planned())
            .add(Update.table("t").key([1]).set("a", 2))
            .expect(2)
        let results = try db.batch(batch)
        XCTAssertEqual(results.map { $0.affected }, [1, 2])
        XCTAssertEqual(results[0].column(at: 0), [.int(1)])
        unmet = true
        XCTAssertThrowsError(try db.batch(batch)) { error in
            XCTAssertEqual((error as? DbError)?.code, .unmet, "\(error)")
        }
        // The connection is as good as before.
        try db.ping()
        XCTAssertEqual(transport.sent, ["batch", "batch", "ping"])
        XCTAssertEqual(transport.greetings, 1)
    }

    func testATableOfAShardedDatabaseIsSentWithItsShardKeyOrRefusedHere() throws {
        let transport = Scripted { _ in [okFrame()] }
        var config = Config(host: "", port: 0, database: "shop")
        config.poolSize = 1
        // A second for each statement, as PROTOCOL.md's examples have it.
        config.statementTimeout = 1
        let db = try Client.lazy(config, connector: { transport })
        // A shard key that is not the first columns of the primary key is
        // refused before anything is sent.
        let wrong: [[String]] = [[], ["n"], ["n", "customer"], ["customer", "n", "item"]]
        for key in wrong {
            XCTAssertThrowsError(try db.createShardedTable(splitOrders(), key: key), "\(key)") { error in
                XCTAssertEqual((error as? DbError)?.code, .invalidRequest, "\(error)")
            }
        }
        XCTAssertThrowsError(try db.createShardedTable(splitOrders(), key: ["n"])) { error in
            XCTAssertEqual((error as? DbError)?.message, "the shard key of table \"orders\" is the first columns of its primary key [\"customer\", \"n\"]: not [\"n\"]")
        }
        XCTAssertEqual(transport.greetings, 0)
        XCTAssertEqual(transport.sent, [])

        try db.createShardedTable(splitOrders(), key: ["customer"])
        try db.createShardedTable(splitOrders(), key: ["customer", "n"])
        try db.createReferenceTable(referenceItems())
        try db.admin.createShardedDatabase("shop", password: "pw", shards: 64)
        try db.admin.createShardedDatabaseIfNotExists("shop", password: "pw", shards: 64)
        try db.admin.shardDatabase("shop", shards: 4, tables: [("accounts", ["id"]), ("items", [])])
        try db.admin.shardDatabase("shop", shards: 8, tables: [])
        XCTAssertEqual(transport.requests.map { hex($0) }, [
            spaced("e8 07 17 02 " + splitOrdersHex + " 01 00"),
            spaced("e8 07 17 02 " + splitOrdersHex + " 02 00"),
            spaced("e8 07 17 02 " + referenceItemsHex + " 00 00"),
            spaced("e8 07 12 18 04 73 68 6f 70 02 70 77 40 00"),
            spaced("e8 07 12 18 04 73 68 6f 70 02 70 77 40 01"),
            spaced("e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"),
            spaced("e8 07 12 19 04 73 68 6f 70 08 00"),
        ])
    }
}
