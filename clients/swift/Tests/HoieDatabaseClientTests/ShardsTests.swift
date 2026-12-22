// How this client sends the statements of a sharded database: the hash of
// a shard key and the shard map as docs/PROTOCOL.md gives them, which
// shard a statement is for as protocol/src/shard.rs decides it, and, over
// a transport that plays the servers, the database each statement is
// sent to.

import Foundation
import XCTest
@testable import HoieDatabaseClient

/// A map line of each table: the number of columns of its shard key, and
/// its name in hexadecimal.
private func mapLines(_ tables: [(String, Int)]) -> String {
    return tables.map { "table \($0.1) \(hex(Array($0.0.utf8)))\n" }.joined()
}

private func shardedOrders() -> TableDef {
    return TableDef("orders")
        .column(ColumnDef("customer", .int))
        .column(ColumnDef("n", .int))
        .column(ColumnDef("item", .int))
        .primaryKey(["customer", "n"])
        .index(IndexDef("orders_by_item").on(["customer", "item"]))
        .index(IndexDef("orders_item").on(["item"]))
}

private func shardedItems() -> TableDef {
    return TableDef("items").column(ColumnDef("id", .int)).column(ColumnDef("price", .int)).primaryKey(["id"])
}

// Split as the orders are, split by a key of another type, and a
// reference table with a column `customer`.
private func returnsTable() -> TableDef {
    return TableDef("returns").column(ColumnDef("customer", .int)).column(ColumnDef("n", .int)).primaryKey(["customer", "n"])
}

private func namedTable() -> TableDef {
    return TableDef("named").column(ColumnDef("name", .text)).primaryKey(["name"])
}

private func customersTable() -> TableDef {
    return TableDef("customers").column(ColumnDef("id", .int)).column(ColumnDef("customer", .int)).primaryKey(["id"])
}

/// The example of docs/PROTOCOL.md: `shop` of four shards with `orders`
/// split by one column and the reference table `items`.
private let example = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n"

private func shopMap() throws -> ShardMap {
    let text = "map 9\nshards 2,2,2,2\n" + mapLines([("orders", 1), ("items", 0), ("gone", 1)]) + "later 5\n" + mapLines([("returns", 1), ("named", 1), ("customers", 0)])
    return try ShardMap.parse(text, [shardedOrders().spec, shardedItems().spec, returnsTable().spec, namedTable().spec, customersTable().spec])
}

private func statement(_ statement: any Statement) -> Request {
    return statement.statementSpec.request
}

final class ShardMapTests: XCTestCase {
    private var map = ShardMap()

    override func setUpWithError() throws {
        map = try shopMap()
    }

    /// The route of a statement for the shards that hold these customers.
    private func on(_ customers: Int64...) -> Route {
        return .shards(Set(customers.map { self.map.shardOf([.int($0)])! }))
    }

    private func route(_ request: Request, file: StaticString = #filePath, line: UInt = #line) -> Route {
        let route = map.route(request, [])
        if case .shards(let shards) = route {
            XCTAssertEqual(route.one, shards.count == 1 ? shards.first : nil, file: file, line: line)
        }
        return route
    }

    // docs/PROTOCOL.md, "The shard map": every client is held to these.
    func testTheHashIsTheOneTheSpecificationGives() throws {
        XCTAssertEqual(try shardHash([.int(1)]), 0xff53_86ce)
        XCTAssertEqual(try shardHash([.int(2)]), 0x6258_b25d)
        XCTAssertEqual(try shardHash([.text("ann")]), 0xa23f_0cc3)
        XCTAssertEqual(try shardHash([.int(1), .text("ann")]), 0x1bbe_63a2)
        XCTAssertEqual(try shardHash([]), 0xab3e_7c0b)
        // So of four shards of two bits each, Int(1) is shard 2's and
        // Int(2) shard 1's.
        XCTAssertEqual(holder(of: try shardHash([.int(1)]), among: [2, 2, 2, 2]), 2)
        XCTAssertEqual(holder(of: try shardHash([.int(2)]), among: [2, 2, 2, 2]), 1)
        XCTAssertTrue(holds(0, 0, 0xdead_beef), "a database of one shard holds every key")
        XCTAssertTrue(holds(7, 32, 7) && !holds(7, 32, 8))
    }

    func testAKeyFallsInAShardOnlyAsAValueOfItsColumnsOwnType() {
        XCTAssertTrue(stored(.int, .int(5)))
        XCTAssertFalse(stored(.int, .text("5")))
        XCTAssertFalse(stored(.int, .float(5)))
        XCTAssertFalse(stored(.timestamp, .int(5)))
        XCTAssertFalse(stored(.text, .null))
        XCTAssertTrue(stored(.uuid, .uuid(UUID())))
    }

    func testTheMapIsReadAsItWasWritten() throws {
        let parsed = try ShardMap.parse(example, [shardedOrders().spec, shardedItems().spec])
        XCTAssertEqual(parsed.version, 3)
        XCTAssertEqual(parsed.bits, [2, 2, 2, 2])
        XCTAssertEqual(parsed.tables["orders"], Split(key: [TypedColumn(name: "customer", type: .int)], leading: ["orders_by_item"], columns: [TypedColumn(name: "customer", type: .int), TypedColumn(name: "n", type: .int), TypedColumn(name: "item", type: .int)]))
        XCTAssertEqual(parsed.tables["items"], Split(key: [], leading: [], columns: [TypedColumn(name: "id", type: .int), TypedColumn(name: "price", type: .int)]))
        XCTAssertEqual(parsed.tables.count, 2)

        // A line whose first word it does not know is passed over, and so
        // is a table the definitions do not hold; a name's hexadecimal may
        // be in either case.
        XCTAssertEqual(map.version, 9)
        XCTAssertNil(map.tables["gone"])
        XCTAssertEqual(map.tables.count, 5)
        XCTAssertEqual(try ShardMap.parse("map 1\nshards 0\ntable 1 6F7264657273\n", [shardedOrders().spec]).tables["orders"]?.key.map { $0.name }, ["customer"])
        XCTAssertEqual(try ShardMap.parse("map 1\nshards 0\nlater 5\n", []).bits, [0])

        // What it cannot read is refused.
        for bad in ["map 1\n", "shards 1,x\n", "map 1\nshards 2\nmap\n", "map 1\nshards 2\ntable 1 6f7\n", "map 1\nshards 2\ntable x 6f\n", "map 1\nshards 2\ntable 1 ff\n", "map x\nshards 2\n", "shards 256\n", ""] {
            XCTAssertThrowsError(try ShardMap.parse(bad, [shardedOrders().spec]), bad) { error in
                XCTAssertEqual((error as? DbError)?.code, .invalidRequest, bad)
            }
        }
    }

    func testAStatementThatNamesItsShardKeyRunsOnThatShard() {
        // By the hash vectors: customer 1 is shard 2's, customer 2 shard 1's.
        XCTAssertEqual(on(1), .shards([2]))
        XCTAssertEqual(on(2), .shards([1]))
        // By the key, by a run of keys under one customer, and by an index
        // that begins with the shard key.
        XCTAssertEqual(route(statement(Query.table("orders").key([1, 1]))), on(1))
        XCTAssertEqual(route(statement(Query.table("orders").range(KeyRange.eq([1])))), on(1))
        XCTAssertEqual(route(statement(Query.table("orders").index("orders_by_item", KeyRange.eq([1, 3])))), on(1))
        XCTAssertEqual(route(statement(Update.table("orders").key([2, 1]).set("item", 4))), on(2))
        XCTAssertEqual(route(statement(Delete.from("orders").key([2, 1]))), on(2))
        XCTAssertEqual(route(statement(Insert.into("orders").set("customer", 1).set("n", 2).set("item", 1))), on(1))
        // Rows that all fall in one shard, and rows of two.
        XCTAssertEqual(route(statement(Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 1]).values([1, 2, 1]))), on(1))
        XCTAssertEqual(route(statement(Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 1]).values([2, 1, 1]))), on(1, 2))
        // With the key given as a parameter.
        XCTAssertEqual(route(Prepared(Query.table("orders").key([param(0), param(1)])).run([2, 1])), on(2))
        XCTAssertEqual(route(Prepared(Insert.into("orders").set("customer", param(0)).set("n", 1).set("item", 1)).run([1])), on(1))
        // Several keys are for the shards that hold them.
        XCTAssertEqual(route(statement(Query.table("orders").keys([[1, 1], [2, 1], [1, 2]]))), on(1, 2))
        // Nothing that fixes the shard key, or a key given as a value of
        // another type than its column's: every shard.
        let everywhere: [Request] = [
            statement(Query.table("orders").planned()),
            statement(Query.table("orders").index("orders_item", KeyRange.eq([3]))),
            statement(Query.table("orders").range(KeyRange(lower: Bound.included([1]), upper: Bound.included([3])))),
            statement(Query.table("orders").range(KeyRange(lower: Bound.included([1]), upper: .unbounded))),
            statement(Query.table("orders").key([col("n"), col("n")])),
            statement(Query.table("orders").key(["1", 1])),
            statement(Query.table("orders").key([1.0, 1])),
            statement(Query.table("orders").key([null(), 1])),
            statement(Query.table("unknown").key([1])),
            Prepared(Query.table("orders").key([param(0), param(1)])).run(["1", 1]),
            Prepared(Query.table("orders").key([param(2), param(1)])).run([1, 1]),
            statement(Insert.into("orders").set("n", 2).set("item", 1)),
            statement(Insert.into("orders").columns(["customer", "n", "item"]).values([1, 1, 1]).values([1.5, 2, 1])),
            statement(Insert.into("orders").columns(["customer", "n", "item"]).fromQuery(Query.table("returns").planned())),
            statement(Update.table("orders").planned().set("item", 4)),
        ]
        for request in everywhere {
            XCTAssertEqual(route(request), .everywhere, "\(request)")
        }
        // A reference table is read anywhere and written everywhere.
        XCTAssertEqual(route(statement(Query.table("items").key([3]))), .anywhere)
        XCTAssertEqual(route(statement(Query.table("items").planned())), .anywhere)
        XCTAssertEqual(route(statement(Update.table("items").key([3]).set("price", 4))), .everywhere)
        XCTAssertEqual(route(statement(Insert.into("items").set("id", 3).set("price", 4))), .everywhere)
        XCTAssertEqual(route(statement(Query.row().select("one", 1))), .anywhere)
        // What is not a statement is the database's.
        XCTAssertEqual(route(.explain(statement(Query.table("orders").key([1, 1])))), .everywhere)
        XCTAssertEqual(route(.prepared(id: 1, statement: nil, params: [.int(1), .int(1)])), .everywhere)
    }

    func testTheQueriesInsideAStatementHoldItToTheirShardsToo() {
        let price = scalar(Query.table("items").key([3]).columns(["price"]))
        func theirs(_ customer: Int) -> Expr {
            return scalar(Query.table("orders").key([customer, 1]).columns(["item"]))
        }
        // A reference table inside, and the same shard inside: no matter.
        XCTAssertEqual(route(statement(Insert.into("orders").set("customer", 1).set("n", 2).set("item", price))), on(1))
        XCTAssertEqual(route(statement(Update.table("orders").key([1, 1]).set("item", theirs(1)))), on(1))
        // Another customer's row inside: both shards, wherever it is.
        let both: [Request] = [
            statement(Update.table("orders").key([1, 1]).set("item", theirs(2))),
            statement(Query.table("orders").key([1, 1]).filter(col("item").eq(theirs(2)))),
            statement(Query.table("orders").key([1, 1]).join(Query.table("orders").alias("o").key([2, 1]))),
            statement(Query.table("orders").key([val(1), theirs(2)])),
            statement(Delete.from("orders").key([1, 1]).returningExpr("x", theirs(2))),
            statement(Query.table("items").key([theirs(1)]).select("x", theirs(2))),
        ]
        for request in both {
            XCTAssertEqual(route(request), on(1, 2), "\(request)")
        }
        // A table split by the same key and joined on it is read in the
        // shard of each row it is joined to: the statement's own.
        func joined(_ inner: Query) -> Request {
            return statement(Query.table("orders").key([1, 1]).join(inner))
        }
        XCTAssertEqual(route(joined(Query.table("returns").key([col("customer"), col("n")]))), on(1))
        XCTAssertEqual(route(joined(Query.table("returns").range(KeyRange.eq([col("customer")])))), on(1))
        XCTAssertEqual(route(statement(Query.table("orders").alias("o").planned().join(Query.table("returns").key([col("o.customer"), col("n")])))), .everywhere)
        XCTAssertEqual(route(statement(Update.table("orders").key([1, 1]).set("item", scalar(Query.table("returns").key([col("customer"), col("n")]).columns(["n"]))))), on(1))
        // Not on the key, on another table's column of its name, or on a key
        // of another type: wherever the rows may be.
        for inner in [
            Query.table("returns").key([col("n"), col("n")]),
            Query.table("returns").key([col("x.customer"), col("n")]),
            Query.table("returns").planned().filter(col("customer").eq(col("n"))),
            Query.table("named").key([col("customer")]),
        ] {
            XCTAssertEqual(route(joined(inner)), .everywhere, "\(inner)")
        }
        XCTAssertEqual(route(statement(Query.table("orders").key([1, 1]).join(Query.table("items").key([col("item")])).join(Query.table("returns").key([col("customer"), col("n")])))), on(1))
        // The customers have a column of that name too.
        XCTAssertEqual(route(statement(Query.table("orders").key([1, 1]).join(Query.table("customers").key([col("item")])).join(Query.table("returns").key([col("customer"), col("n")])))), .everywhere)
        // A query inside that names no shard: every shard.
        XCTAssertEqual(route(statement(Update.table("orders").key([1, 1]).set("item", scalar(Query.table("orders").planned().filter(col("n").eq(1)).columns(["item"]))))), .everywhere)
    }

    // A query that names no way in, whose filter gives the shard key one
    // value and fails on no row, is for that key's shard: the rows of the
    // others are rows it leaves out.
    func testAStatementWhoseFilterNamesItsShardKeyRunsOnThatShard() {
        let seven = col("customer").eq(7)
        let ones: [Query] = [
            Query.table("orders").planned().filter(seven),
            Query.table("orders").planned().filter(val(7).eq(col("customer"))),
            Query.table("orders").planned().filter(col("customer").isNotDistinctFrom(7)),
            Query.table("orders").planned().filter(col("item").gt(3).and(seven).and(col("n").isNull())),
            Query.table("orders").planned().filter(col("n").ne(1).and(allOf([col("item").le(null()), seven]))),
            Query.table("orders").alias("o").planned().filter(col("o.customer").eq(7)),
            Query.table("orders").planned().filter(seven).select("n", count()),
        ]
        for one in ones {
            XCTAssertEqual(route(statement(one)), on(7), "\(one)")
        }
        XCTAssertEqual(route(statement(Update.table("orders").planned().filter(seven).set("item", 4))), on(7))
        XCTAssertEqual(route(statement(Delete.from("orders").planned().filter(seven))), on(7))
        XCTAssertEqual(route(Prepared(Query.table("orders").planned().filter(col("customer").eq(param(0)))).run([7])), on(7))
        // Not one value, a filter that may fail on a row another shard has,
        // a way in asked for, a join, or another query's column: every
        // shard.
        let everywhere: [Query] = [
            Query.table("orders").planned().filter(col("customer").inList(Value.list([.int(7), .int(8)]))),
            Query.table("orders").planned().filter(seven.or(col("customer").eq(8))),
            Query.table("orders").planned().filter(col("customer").ge(7)),
            Query.table("orders").planned().filter(col("customer").eq(col("n"))),
            Query.table("orders").planned().filter(col("customer").eq("7")),
            Query.table("orders").planned().filter(col("customer").eq(null())),
            Query.table("orders").planned().filter(seven.and(col("item").div(col("n")).eq(1))),
            Query.table("orders").planned().filter(seven.and(col("item").eq("x"))),
            Query.table("orders").planned().filter(seven.and(col("price").eq(1))),
            Query.table("orders").planned().filter(seven.and(seven.not())),
            Query.table("orders").planned().filter(col("x.customer").eq(7)),
            Query.table("orders").whole().filter(seven),
            Query.table("orders").planned().filter(seven).join(Query.table("items").key([col("item")])),
        ]
        for query in everywhere {
            XCTAssertEqual(route(statement(query)), .everywhere, "\(query)")
        }
        // A query inside a statement, by its filter, as by its key.
        var other: Int64 = 8
        while on(other) == on(7) {
            other += 1
        }
        let theirs = scalar(Query.table("orders").planned().filter(col("customer").eq(other)).select("n", count()))
        XCTAssertEqual(route(statement(Query.table("items").key([3]).select("x", theirs))), on(other))
        XCTAssertEqual(route(statement(Update.table("orders").key([7, 1]).set("item", theirs))), on(7, other))
    }

    func testABatchRunsWhereItsStatementsDo() {
        let one = Batch()
            .add(Query.table("items").key([3]))
            .add(Update.table("orders").key([1, 1]).set("item", 4))
            .add(Delete.from("orders").key([1, 2]))
            .addPrepared(Prepared(Query.table("orders").key([param(0), 3])), [1])
        XCTAssertEqual(route(.batch(one.items)), on(1))
        XCTAssertEqual(route(.batch(Batch().add(Query.table("items").key([3])).items)), .anywhere)
        XCTAssertEqual(route(.batch(Batch().add(Delete.from("orders").key([1, 2])).add(Delete.from("orders").key([2, 2])).items)), on(1, 2))
        XCTAssertEqual(route(.batch(Batch().add(Delete.from("orders").key([1, 2])).add(Query.table("orders").planned()).items)), .everywhere)
    }
}

// MARK: - Over a transport

private func playedFrame(_ w: Writer) -> [UInt8] {
    let length = UInt32(w.buf.count)
    return [UInt8(length & 0xFF), UInt8(length >> 8 & 0xFF), UInt8(length >> 16 & 0xFF), UInt8(length >> 24)] + w.buf
}

/// A result of one row, as a frame.
private func playedRows() -> [UInt8] {
    let w = Writer()
    w.u8(rRows)
    w.flag(false)
    w.texts(["item"])
    w.varint(1)
    w.flag(false)
    w.varint(1)
    try! putValue(w, .int(1))
    return playedFrame(w)
}

/// The servers of a sharded database `shop`, as the connections a client
/// opens see them: each answers its greeting as a server does, the
/// database itself with a name that says it is sharded unless the test
/// says otherwise, and every other request as below. Every request is
/// noted with the database its connection greeted, by its tag.
private final class PlayedCluster {
    private let lock = NSLock()
    private var asked: [String] = []
    /// Whether the database is a sharded one.
    var sharded = true
    /// The error a shard answers a statement with, if any.
    var fromShards: ErrorCode?

    /// What was asked, each as its database and its tag, and forgets it.
    func taken() -> [String] {
        lock.lock()
        defer {
            lock.unlock()
        }
        let out = asked
        asked = []
        return out
    }

    var connector: Connector {
        return { PlayedConnection(self) }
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
            w.text(sharded && !database.contains("--") ? "played (sharded)" : "played")
            return playedFrame(w)
        }
        lock.lock()
        asked.append("\(database) \(tag)")
        let refusing = fromShards
        lock.unlock()
        switch tag {
        case kShard:
            w.u8(rText)
            w.text("map 1\nshards 2,2,2,2\n" + mapLines([("orders", 1), ("items", 0)]))
            return playedFrame(w)
        case kDescribe:
            w.u8(rTables)
            w.count(2)
            try putTable(w, shardedOrders().spec)
            try putTable(w, shardedItems().spec)
            return playedFrame(w)
        default:
            break
        }
        if let code = refusing, database.contains("--") {
            w.u8(rError)
            w.u8(code.rawValue)
            w.text("refused by \(database)")
            w.optText(nil)
            w.optText(nil)
            return playedFrame(w)
        }
        switch tag {
        case kPing, kCommit, kRollback:
            w.u8(rOk)
            return playedFrame(w)
        case kBatch:
            let statements = try r.varint()
            return Array((0..<Int(statements)).map { _ in playedRows() }.joined())
        case kExplain:
            w.u8(rRows)
            w.flag(false)
            w.texts(["index_entries", "rows_read", "rows_returned", "micros"])
            w.varint(1)
            w.flag(false)
            w.varint(1)
            for _ in 0..<4 {
                try putValue(w, .int(0))
            }
            return playedFrame(w)
        default:
            return playedRows()
        }
    }
}

private final class PlayedConnection: Transport {
    let cluster: PlayedCluster
    var database = ""

    init(_ cluster: PlayedCluster) {
        self.cluster = cluster
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        return try cluster.reply(&database, frame)
    }

    func close() {}
}

final class ShardRoutingTests: XCTestCase {
    private func client(_ cluster: PlayedCluster) throws -> Client {
        return try Client.lazy(Config(host: "", port: 0, database: "shop", password: "pw"), connector: cluster.connector)
    }

    func testAStatementForOneShardIsSentOnAConnectionToThatShard() throws {
        let cluster = PlayedCluster()
        let db = try client(cluster)
        // The first request goes to the database itself, whose greeting
        // says it is sharded; the map is read for the first statement, once.
        try db.ping()
        XCTAssertEqual(try db.query(Query.table("orders").key([1, 1])).count, 1)
        _ = try db.update(Update.table("orders").key([2, 1]).set("item", 4))
        _ = try db.delete(Delete.from("orders").key([1, 2]))
        _ = try db.insert(Insert.into("orders").set("customer", 2).set("n", 3).set("item", 1))
        _ = try db.execute(Prepared(Query.table("orders").key([param(0), param(1)])), [2, 1])
        XCTAssertEqual(try db.batch(Batch().add(Update.table("orders").key([1, 1]).set("item", 5)).add(Delete.from("orders").key([1, 2]))).count, 2)
        // What any shard answers alike goes to each in turn.
        _ = try db.query(Query.table("items").key([3]))
        _ = try db.query(Query.table("items").key([3]))
        // Everything else to the database itself: a statement for several
        // shards, a batch for two, a transaction, and what is not a
        // statement.
        _ = try db.query(Query.table("orders").planned())
        _ = try db.batch(Batch().add(Delete.from("orders").key([1, 2])).add(Delete.from("orders").key([2, 2])))
        try db.transaction { tx -> Void in
            _ = try tx.query(Query.table("orders").key([1, 1]))
        }
        _ = try db.explain(Query.table("orders").key([1, 1]))
        XCTAssertEqual(cluster.taken(), [
            "shop \(kPing)",
            "shop \(kShard)",
            "shop \(kDescribe)",
            "shop--2 \(kQuery)",
            "shop--1 \(kUpdate)",
            "shop--2 \(kDelete)",
            "shop--1 \(kInsert)",
            "shop--1 \(kPrepared)",
            "shop--2 \(kBatch)",
            "shop--0 \(kQuery)",
            "shop--1 \(kQuery)",
            "shop \(kQuery)",
            "shop \(kBatch)",
            "shop \(kBeginWith)",
            "shop \(kCommit)",
            "shop \(kExplain)",
        ])
    }

    func testOnWrongShardTheMapIsReadAgainAndTheStatementGoesToTheDatabase() throws {
        let cluster = PlayedCluster()
        cluster.fromShards = .wrongShard
        let db = try client(cluster)
        try db.ping()
        XCTAssertEqual(try db.update(Update.table("orders").key([1, 1]).set("item", 4)).affected, 1)
        XCTAssertEqual(cluster.taken(), ["shop \(kPing)", "shop \(kShard)", "shop \(kDescribe)", "shop--2 \(kUpdate)", "shop \(kShard)", "shop \(kDescribe)", "shop \(kUpdate)"])
        // Any other error of a shard is the caller's, and the statement is
        // not sent again.
        cluster.fromShards = .conflict
        XCTAssertThrowsError(try db.update(Update.table("orders").key([2, 1]).set("item", 4))) { error in
            XCTAssertEqual((error as? DbError)?.code, .conflict, "\(error)")
        }
        XCTAssertEqual(cluster.taken(), ["shop--1 \(kUpdate)"])
    }

    func testADatabaseThatIsNotShardedIsAskedNothingMore() throws {
        let cluster = PlayedCluster()
        cluster.sharded = false
        let db = try client(cluster)
        try db.ping()
        _ = try db.query(Query.table("orders").key([1, 1]))
        _ = try db.batch(Batch().add(Delete.from("orders").key([1, 2])))
        XCTAssertEqual(cluster.taken(), ["shop \(kPing)", "shop \(kQuery)", "shop \(kBatch)"])
    }
}
