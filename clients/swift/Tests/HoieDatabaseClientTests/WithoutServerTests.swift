// What the client sends, and what it makes of the answers, with no server:
// the bytes `docs/PROTOCOL.md` gives for the requests of versions 3 to 7,
// and a transport that answers as a script says, to see which requests a
// client sends when.

import Foundation
import XCTest
@testable import HoieDatabaseClient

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
}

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
/// keeping the shape of each.
final class Scripted: Transport {
    private(set) var sent: [String] = []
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

private func scriptedClient(_ transport: Scripted, optimisticRuns: Int = 2) throws -> Client {
    var config = Config(host: "", port: 0, database: "shop")
    config.poolSize = 1
    config.optimisticRuns = optimisticRuns
    return try Client.connect(config, connector: { transport })
}

/// Answers statements with no rows, and commits with `conflict` while
/// `conflicting` is set and the transaction is optimistic.
private final class Writers {
    var conflicting = true
    private var kind: String = ""
    lazy var transport = Scripted { [unowned self] what in
        if what.hasPrefix("begin") {
            self.kind = what
        }
        if what == "commit" {
            return [self.conflicting && self.kind.hasPrefix("begin 2") ? errorFrame(.conflict, "changed meanwhile") : okFrame()]
        }
        if what == "rollback" || what == "ping" {
            return [okFrame()]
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
            return [rowsFrame()]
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
            _ = try tx.query(Query.table("t"))
            _ = try tx.query(Query.table("t"))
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
            XCTAssertThrowsError(try tx.query(Query.table("t").filter(col("a").eq(Value.json(.double(Double.nan))))))
            _ = try tx.query(Query.table("t"))
        }
        XCTAssertEqual(transport.sent, ["begin 1 query", "commit"])
    }

    func testRunsBesideTheOthersFollowTheConflicts() throws {
        let writers = Writers()
        let db = try scriptedClient(writers.transport)
        func run() throws -> [UInt8] {
            let before = writers.transport.begun.count
            try db.transaction { tx in
                _ = try tx.query(Query.table("t"))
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
                _ = try tx.query(Query.table("t"))
            }
            XCTAssertEqual(writers.transport.begun, expected, "\(runs)")
        }
        var config = Config(host: "h", database: "d")
        config.optimisticRuns = -1
        XCTAssertThrowsError(try Client.lazy(config)) { error in
            XCTAssertTrue(error is ValueError, "\(error)")
        }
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
            .add(Query.table("t"))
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
}
