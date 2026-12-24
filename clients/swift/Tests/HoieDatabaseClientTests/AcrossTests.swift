// A transaction of a sharded database, on its shards, against a transport
// that plays the database and its shards.

import Foundation
import XCTest
@testable import HoieDatabaseClient

/// The time a played shard begins a transaction at when it is given none.
private let begunAt: Int64 = 1_700_000_000_000_000
private let at = "at \(begunAt)"
private let acrossMap = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n"

private func acrossOrders() -> TableDef {
    return TableDef("orders").column(ColumnDef("customer", .int)).column(ColumnDef("n", .int)).column(ColumnDef("item", .int)).primaryKey(["customer", "n"])
}

private func acrossItems() -> TableDef {
    return TableDef("items").column(ColumnDef("id", .int)).column(ColumnDef("price", .int)).primaryKey(["id"])
}

private func framed(_ w: Writer) -> [UInt8] {
    let length = UInt32(w.buf.count)
    return [UInt8(length & 0xFF), UInt8(length >> 8 & 0xFF), UInt8(length >> 16 & 0xFF), UInt8(length >> 24)] + w.buf
}

/// The servers of the sharded database `shop`: each request after the
/// greeting is noted as "<database> <request>", with what a transaction's
/// requests carry: "shard begin at <time>", "shard commit <shard>:<first
/// byte of the ticket>,...", the kind of a begin and a savepoint's name. A
/// request named in `errors` as "<database> <request>" is answered with
/// that error.
private final class Played {
    private let lock = NSLock()
    private var log: [String] = []
    private var errors: [String: ErrorCode] = [:]
    /// The requests whose connection is lost in place of an answer, as a
    /// server that lets the database go closes it: once each.
    private var closing: Set<String> = []

    func noted() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        let out = log
        log = []
        return out
    }

    func fail(_ request: String, _ code: ErrorCode) {
        lock.lock()
        defer { lock.unlock() }
        errors[request] = code
    }

    func clear() {
        lock.lock()
        defer { lock.unlock() }
        errors = [:]
    }

    func close(_ request: String) {
        lock.lock()
        defer { lock.unlock() }
        closing.insert(request)
    }

    func client(optimisticRuns: Int = 2) throws -> Client {
        var config = Config(host: "", port: 0, database: "shop", password: "pw")
        config.optimisticRuns = optimisticRuns
        return try Client.lazy(config, connector: { PlayedLink(self) })
    }

    func reply(_ database: inout String, _ frame: [UInt8]) throws -> [UInt8] {
        let r = Reader(Array(frame[4...]))
        _ = try r.varint()
        let tag = try r.u8()
        let w = Writer()
        if tag == kHello {
            _ = try r.u32()
            database = try r.text()
            w.u8(rHello)
            w.u32(protocolVersion)
            w.text(database.contains("--") ? "played" : "played (sharded)")
            return framed(w)
        }
        if tag == kPing {
            w.u8(rOk)
            return framed(w)
        }
        let names: [UInt8: String] = [3: "begin", 4: "commit", 5: "rollback", 6: "savepoint", 7: "rollback_to", 8: "release", 9: "query", 10: "insert", 11: "update", 12: "delete", 14: "describe", 20: "begin_with"]
        let shardNames: [UInt8: String] = [1: "shard map", 6: "shard begin", 7: "shard seal", 8: "shard commit", 13: "shard begin_with"]
        var asked = names[tag] ?? "\(tag)"
        if tag == kShard {
            let sub = try r.u8()
            asked = shardNames[sub] ?? "shard \(sub)"
        }
        var noted = "\(database) \(asked)"
        switch asked {
        case "shard begin", "shard begin_with":
            if try r.flag() {
                let time = try r.zigzag()
                noted += " at \(time)"
            }
        case "shard commit":
            var parts: [String] = []
            let count = try r.count()
            for _ in 0..<count {
                let shard = try r.varint()
                let ticket = try r.blob()
                parts.append("\(shard):\(ticket[0])")
            }
            noted += " " + parts.joined(separator: ",")
        case "begin", "begin_with":
            let kind = try r.u8()
            noted += " " + ["read", "exclusive", "optimistic"][Int(kind)]
            if asked == "begin_with" {
                _ = try r.varint()
            }
        case "savepoint", "rollback_to", "release":
            let name = try r.text()
            noted += " " + name
        default:
            break
        }
        // Begun with a statement: the statement, as it would be alone.
        var within: String? = nil
        var statement = asked == "begin_with"
        if asked == "shard begin_with" {
            statement = try r.flag()
        }
        if statement {
            let inner = try r.u8()
            within = names[inner] ?? "\(inner)"
            noted += " " + within!
        }
        lock.lock()
        log.append(noted)
        var error = errors["\(database) \(asked)"]
        if error == nil, let within = within {
            error = errors["\(database) \(within)"]
        }
        let closed = closing.remove("\(database) \(asked)") != nil
        lock.unlock()
        if closed {
            throw lost("the connection closed")
        }
        if let code = error {
            w.u8(rError)
            w.u8(code.rawValue)
            w.text("refused by \(database)")
            w.optText(nil)
            w.optText(nil)
            return framed(w)
        }
        switch asked {
        case "shard map":
            w.u8(rText)
            w.text(acrossMap)
        case "describe":
            w.u8(rTables)
            w.count(2)
            try putTable(w, acrossOrders().spec)
            try putTable(w, acrossItems().spec)
        case "shard begin":
            w.u8(rTime)
            w.zigzag(begunAt)
        case "shard begin_with":
            // The time and the shard's ticket, then the statement's answer.
            w.u8(rTime)
            w.zigzag(begunAt)
            let ticket = Writer()
            ticket.u8(rChunk)
            ticket.blob([UInt8](repeating: UInt8(database.last!.wholeNumberValue!), count: 16))
            guard within != nil else {
                return framed(w) + framed(ticket)
            }
            let answer = Writer()
            try rows(answer)
            return framed(w) + framed(ticket) + framed(answer)
        case "shard seal":
            w.u8(rChunk)
            w.blob([UInt8](repeating: UInt8(database.last!.wholeNumberValue!), count: 16))
        case "query", "insert", "update", "delete", "begin_with":
            try rows(w)
        default:
            w.u8(rOk)
        }
        return framed(w)
    }
}

/// A statement's answer: one row.
private func rows(_ w: Writer) throws {
    w.u8(rRows)
    w.flag(false)
    w.texts(["item"])
    w.varint(1)
    w.flag(false)
    w.varint(1)
    try putValue(w, .int(1))
}

private final class PlayedLink: Transport {
    let played: Played
    var database = ""

    init(_ played: Played) {
        self.played = played
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        return try played.reply(&database, frame)
    }

    func close() {}
}

/// Customer 1's orders are in shard 2 of the four, and customer 2's in shard 1.
private func of(_ customer: Int64) -> Query {
    return Query.table("orders").key([customer, 1])
}

private func refused(_ code: ErrorCode, _ says: String = "", file: StaticString = #filePath, line: UInt = #line, _ work: () throws -> Void) {
    XCTAssertThrowsError(try work(), file: file, line: line) { error in
        let failure = error as? DbError
        XCTAssertEqual(failure?.code, code, "\(error)", file: file, line: line)
        XCTAssertTrue(says.isEmpty || failure?.message.contains(says) == true, "\(error)", file: file, line: line)
    }
}

final class AcrossTests: XCTestCase {
    func testATransactionBeginsOnEachShardItComesToAndCommitsOnOneThereAndOnSeveralThroughTheDatabase() throws {
        let s = Played()
        let db = try s.client()
        try db.ping()
        // Begun, it has been sent nowhere.
        let tx = try db.beginOptimistic()
        XCTAssertEqual(s.noted(), ["shop shard map", "shop describe"])
        // Its first statement begins it on its shard, in the same round
        // trip, with no time: the one that shard answers is the
        // transaction's clock. Each further shard is begun at that time, and
        // given the savepoints that stand, oldest first, before anything
        // else: then it is begun on its own.
        _ = try tx.query(of(1))
        try tx.savepoint("a")
        try tx.savepoint("b")
        try tx.release("b")
        try tx.savepoint("c")
        _ = try tx.update(Update.table("orders").key([2, 1]).set("item", 4))
        // What any shard answers goes to one it is on already.
        _ = try tx.query(Query.table("items").key([3]))
        try tx.rollbackTo("a")
        _ = try tx.insert(Insert.into("orders").set("customer", 1).set("n", 2).set("item", 5))
        XCTAssertTrue(tx.spanned)
        // Each seals its part, and the database commits the parts by their tickets.
        try tx.commit()
        XCTAssertEqual(s.noted(), [
            "shop--2 shard begin_with query", "shop--2 savepoint a", "shop--2 savepoint b", "shop--2 release b", "shop--2 savepoint c",
            "shop--1 shard begin_with \(at)", "shop--1 savepoint a", "shop--1 savepoint c", "shop--1 update",
            "shop--2 query", "shop--2 rollback_to a", "shop--1 rollback_to a", "shop--2 insert",
            "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1",
        ])
        // On one shard it is that shard's transaction, and commits there.
        try db.transaction { t -> Void in
            _ = try t.query(of(1))
        }
        XCTAssertEqual(s.noted(), ["shop--2 shard begin_with query", "shop--2 commit"])
        // A transaction that sent nothing has nothing to end.
        try db.beginOptimistic().commit()
        XCTAssertEqual(s.noted(), [])
        // Rolled back, on each shard; a later shard is begun with its first
        // statement at the first shard's time.
        let rolled = try db.beginOptimistic()
        _ = try rolled.query(of(1))
        _ = try rolled.query(of(2))
        try rolled.rollback()
        XCTAssertEqual(s.noted(), ["shop--2 shard begin_with query", "shop--1 shard begin_with \(at) query", "shop--2 rollback", "shop--1 rollback"])
        refused(.transactionAborted) { _ = try rolled.query(of(1)) }
        // A reading transaction is begun with Begin on each shard, and
        // committed on each.
        let reading = try db.beginRead()
        _ = try reading.query(of(1))
        _ = try reading.query(of(2))
        try reading.commit()
        XCTAssertEqual(s.noted(), ["shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 commit", "shop--1 commit"])

        // The database's answer to the commit is the transaction's.
        s.fail("shop shard commit", .conflict)
        let conflicting = try db.beginOptimistic()
        _ = try conflicting.query(of(1))
        _ = try conflicting.query(of(2))
        refused(.conflict) { try conflicting.commit() }
        XCTAssertTrue(conflicting.conflicted)
        s.clear()
        XCTAssertEqual(Array(s.noted()[2...]), ["shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"])
        // A shard that cannot seal its part: the seals and the commit go at
        // once, the one that could not seal is rolled back, and the seal's
        // error is the transaction's, whatever the database answered.
        let map = try ShardMap.parse(acrossMap, [acrossOrders().spec, acrossItems().spec])
        var third: Int64 = 3
        while let shard = map.shardOf([.int(third)]), shard == 1 || shard == 2 {
            third += 1
        }
        s.fail("shop--1 shard seal", .transactionAborted)
        let sealing = try db.beginOptimistic()
        _ = try sealing.query(of(1))
        _ = try sealing.query(of(2))
        _ = try sealing.query(of(third))
        refused(.transactionAborted) { try sealing.commit() }
        s.clear()
        let last = map.shardOf([.int(third)])!
        XCTAssertEqual(Array(s.noted()[3...]), ["shop--2 shard seal", "shop--1 shard seal", "shop--\(last) shard seal", "shop shard commit 2:2,1:1,\(last):\(last)", "shop--1 rollback"])
    }

    func testATransactionRefusesWhatItCannotRunOnItsShardsAndAfterAFailedStatementOnlyEnds() throws {
        let s = Played()
        let db = try s.client()
        try db.ping()
        // The only writer of one shard is not the only writer of two: the
        // second is refused before it is sent anything, and the transaction
        // can then only end, with nothing of it taking effect.
        let alone = try db.begin()
        _ = try alone.query(of(1))
        refused(.severalShards, "one shard") { _ = try alone.query(of(2)) }
        refused(.transactionAborted) { _ = try alone.query(of(1)) }
        refused(.transactionAborted) { try alone.commit() }
        XCTAssertEqual(s.noted(), ["shop shard map", "shop describe", "shop--2 begin_with exclusive query", "shop--2 rollback"])

        // A statement that names no one shard is refused before any shard
        // hears of it, and the transaction can then only be rolled back, or
        // back to a savepoint made before.
        let tx = try db.beginOptimistic()
        _ = try tx.query(of(1))
        try tx.savepoint("s")
        refused(.invalidRequest, "names the shard key") { _ = try tx.query(Query.table("orders").planned()) }
        refused(.transactionAborted) { _ = try tx.query(of(1)) }
        refused(.transactionAborted) { try tx.savepoint("t") }
        try tx.rollbackTo("s")
        _ = try tx.query(of(2))
        refused(.invalidRequest, "outside a transaction") { try tx.createTable(TableDef("t").column(ColumnDef("id", .int)).primaryKey(["id"])) }
        refused(.transactionAborted) { try tx.commit() }
        XCTAssertEqual(s.noted(), [
            "shop--2 shard begin_with query", "shop--2 savepoint s", "shop--2 rollback_to s",
            "shop--1 shard begin_with \(at)", "shop--1 savepoint s", "shop--1 query", "shop--2 rollback", "shop--1 rollback",
        ])
        // A statement a shard refuses does the same; in a transaction that
        // only reads, it leaves it reading.
        s.fail("shop--2 update", .uniqueViolation)
        let writing = try db.beginOptimistic()
        refused(.uniqueViolation) { _ = try writing.update(Update.table("orders").key([1, 1]).set("item", 1)) }
        refused(.transactionAborted) { try writing.commit() }
        let reading = try db.beginRead()
        refused(.uniqueViolation) { _ = try reading.update(Update.table("orders").key([1, 1]).set("item", 1)) }
        _ = try reading.query(of(1))
        try reading.commit()
        s.clear()
        XCTAssertEqual(s.noted(), ["shop--2 shard begin_with update", "shop--2 rollback", "shop--2 begin read", "shop--2 update", "shop--2 query", "shop--2 commit"])

        // A shard whose connection kept in the pool was closed by its server
        // (it was let go there, as a move does): the transaction is begun
        // there again on a new connection, and goes on.
        let before = try db.beginOptimistic()
        _ = try before.query(of(2))
        try before.rollback()
        _ = s.noted()
        s.close("shop--1 shard begin_with")
        let again = try db.beginOptimistic()
        _ = try again.query(of(2))
        try again.commit()
        XCTAssertEqual(s.noted(), ["shop--1 shard begin_with query", "shop--1 shard begin_with query", "shop--1 commit"])
        // So does one begun on its own, where a savepoint stands.
        s.close("shop--1 shard begin_with")
        let saved = try db.beginOptimistic()
        try saved.savepoint("s")
        _ = try saved.query(of(2))
        try saved.commit()
        XCTAssertEqual(s.noted(), ["shop--1 shard begin_with", "shop--1 shard begin_with", "shop--1 savepoint s", "shop--1 query", "shop--1 commit"])

        // A shard that says the map is old: the map is read again, and the
        // transaction conflicts, to be run again by the map as it is now.
        s.fail("shop--1 query", .wrongShard)
        let moved = try db.beginOptimistic()
        _ = try moved.query(of(1))
        refused(.conflict) { _ = try moved.query(of(2)) }
        XCTAssertTrue(moved.conflicted)
        try moved.rollback()
        s.clear()
        XCTAssertEqual(s.noted(), ["shop--2 shard begin_with query", "shop--1 shard begin_with \(at) query", "shop shard map", "shop describe", "shop--2 rollback", "shop--1 rollback"])
    }

    func testTransactionRunsOneAcrossShardsAgainWhileItConflictsUpTo24RunsAndOneRefusedASecondShardBesideTheOthers() throws {
        let s = Played()
        s.fail("shop shard commit", .conflict)
        var runs = 0
        let across = { (tx: Transaction) throws -> Void in
            runs += 1
            _ = try tx.query(of(1))
            _ = try tx.query(of(2))
        }
        let exclusive = { (line: String) -> Bool in line.contains(" exclusive") }
        do {
            let db = try s.client()
            // Every run conflicts at its commit. One that came to two shards
            // is never run as the only writer: 24 runs, each beside the others.
            refused(.conflict) { try db.transaction(across) }
            let log = s.noted()
            XCTAssertEqual(runs, 24)
            XCTAssertEqual(log.filter(exclusive).count, 0)
            XCTAssertEqual(log.filter { $0 == "shop shard commit 2:2,1:1" }.count, 24)
            // One that conflicts and stays on one shard goes on to the write lock.
            s.fail("shop--2 commit", .conflict)
            runs = 0
            try db.transaction { tx -> Void in
                runs += 1
                if runs == 3 {
                    s.clear()
                }
                _ = try tx.query(of(1))
            }
            XCTAssertEqual(runs, 3)
            XCTAssertEqual(s.noted().filter(exclusive).count, 1)
        }
        // Begun as the only writer, it is refused the second shard and run
        // beside the others: then committed once the commits stop conflicting.
        s.fail("shop shard commit", .conflict)
        let writer = try s.client(optimisticRuns: 0)
        runs = 0
        try writer.transaction { tx -> Void in
            if runs == 2 {
                s.clear()
            }
            try across(tx)
        }
        XCTAssertEqual(runs, 3)
        let ends = s.noted().filter { $0.range(of: "begin|commit|rollback|seal", options: .regularExpression) != nil }
        XCTAssertEqual(ends, [
            "shop--2 begin_with exclusive query", "shop--2 rollback",
            "shop--2 shard begin_with query", "shop--1 shard begin_with \(at) query", "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1",
            "shop--2 shard begin_with query", "shop--1 shard begin_with \(at) query", "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1",
        ])
    }

    /// The requests of a transaction across shards are docs/PROTOCOL.md's
    /// bytes ("Requests of version 11, byte by byte").
    func testTheRequestsOfATransactionAcrossShardsAreTheDocumentsBytes() throws {
        func bytes(_ asked: ShardRequest) throws -> String {
            return hex(try encodeRequest(.shard(asked), timeoutMs: 1000))
        }
        XCTAssertEqual(try bytes(.begin(at: nil)), "e807170600")
        XCTAssertEqual(try bytes(.begin(at: begunAt)), "e8071706018080f28183898506")
        XCTAssertEqual(try bytes(.seal), "e8071707")
        let first = (1...16).map { UInt8($0) }
        let second = (17...32).map { UInt8($0) }
        XCTAssertEqual(
            try bytes(.commit([SealedPart(shard: 0, ticket: first), SealedPart(shard: 3, ticket: second)])),
            "e807170802" + "0010" + "0102030405060708090a0b0c0d0e0f10" + "0310" + "1112131415161718191a1b1c1d1e1f20")
        // "Requests of version 12, byte by byte": a shard begun with its
        // first statement, prepared as 7 and sent by its number alone.
        let statement = Request.prepared(id: 7, statement: nil, params: [.int(1)])
        XCTAssertEqual(try bytes(.beginWith(at: nil, statement: statement)), "e807170d00" + "01" + "13070001" + "0302")
        XCTAssertEqual(try bytes(.beginWith(at: begunAt, statement: statement)), "e807170d01" + "8080f28183898506" + "01" + "13070001" + "0302")
        XCTAssertEqual(try bytes(.beginWith(at: nil, statement: nil)), "e807170d0000")
    }
}
