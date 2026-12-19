// This client against a real server: every kind of request, over TCP. Or,
// with `DATABASE_TEST_EMBEDDED` (`Harness.swift`), against a directory
// held in this process, but for what only a server has.

import Foundation
import XCTest
@testable import HoieDatabaseClient

func users() -> TableDef {
    return TableDef("users")
        .column(ColumnDef("id", .int).autoIncrement())
        .column(ColumnDef("name", .text))
        .column(ColumnDef("email", .text).nullable())
        .column(ColumnDef("age", .int).defaultValue(0))
        .column(ColumnDef("created", .timestamp).defaultNow())
        .primaryKey(["id"])
        .unique("users_name_key", ["name"])
        .index(IndexDef("users_email").onExpr(col("email").lower()).unique().filter(col("email").isNotNull()))
        .check("age_not_negative", col("age").ge(0))
}

func orders() -> TableDef {
    return TableDef("orders")
        .column(ColumnDef("id", .uuid).defaultRandomUuid())
        .column(ColumnDef("user_id", .int))
        .column(ColumnDef("day", .date))
        .column(ColumnDef("amount", .numeric(precision: 15, scale: 2)))
        .column(ColumnDef("paid", .bool).defaultValue(false))
        .primaryKey(["id"])
        .index(IndexDef("orders_user_day").on(["user_id"]).onDesc("day").on(["id"]))
        .foreignKey(["user_id"], "users", .cascade)
}

/// A day of January 2026.
func january(_ day: Int) throws -> CalendarDate {
    return try CalendarDate(year: 2026, month: 1, day: day)
}

/// A decimal of two places from its hundredths.
func cents(_ n: Int) throws -> DecimalValue {
    return try DecimalValue(mantissa: Int64(n), scale: 2)
}

/// An error of the test's own, not the database's.
struct ChangedMyMind: Error {}

final class SchemaTests: IntegrationCase {
    func testTablesColumnsAndIndexes() throws {
        try db.createTable(users())
        try db.createTable(orders())
        code(.alreadyExists) { try self.db.createTable(users()) }
        try db.createTableIfNotExists(users())

        // What the server holds is what was sent, read back through the
        // decoders for definitions, expressions and types.
        var described: [String: TableSpec] = [:]
        for table in try db.describe() {
            described[table.name] = table
        }
        XCTAssertEqual(Set(described.keys), ["users", "orders"])
        XCTAssertEqual(described["users"], users().spec)
        // But for a foreign key to a primary key, whose columns the server
        // has filled in.
        var stored = orders().spec
        XCTAssertEqual(stored.foreignKeys[0].refColumns, [])
        stored.foreignKeys[0].refColumns = ["id"]
        XCTAssertEqual(described["orders"], stored)
        XCTAssertEqual(try db.describeTable("orders"), stored)
        XCTAssertNil(try db.describeTable("nothing"))

        try db.addColumn("users", ColumnDef("tags", .list(.text)).defaultValue(["new"]))
        try db.addColumnIfNotExists("users", ColumnDef("tags", .list(.text)))
        try db.createIndex("users", IndexDef("users_tags").onEach(col("tags")))
        try db.createIndexIfNotExists("users", IndexDef("users_tags").onEach(col("tags")))
        _ = try db.insert(Insert.into("users").set("name", "ann"))
        let tagged = try db.query(Query.table("users").index("users_tags", KeyRange.eq(["new"])))
        XCTAssertEqual(tagged.column("name"), [.text("ann")])
        let table = try XCTUnwrap(try db.describeTable("users"))
        XCTAssertEqual(table.column(named: "tags")?.type, .list(.text))
        XCTAssertNotNil(table.index(named: "users_tags"))

        try db.dropIndex("users", "users_tags")
        try db.dropIndexIfExists("users", "users_tags")
        code(.notFound) { try self.db.dropIndex("users", "users_tags") }
        try db.dropColumn("users", "tags")
        try db.dropColumnIfExists("users", "tags")
        try db.dropTable("orders")
        try db.dropTableIfExists("orders")
        code(.notFound) { try self.db.dropTable("orders") }
        code(.notFound) { try self.db.query(Query.table("orders").planned()) }
    }
}

final class SummaryIndexTests: IntegrationCase {
    /// Summary indexes: made with a table and on one, described, kept by
    /// every write.
    func testMadeWithATableAndOnOneDescribedKeptByEveryWrite() throws {
        // With its table: the index of the golden vector, which the Rust
        // client builds to the same bytes (`BuilderTests.swift`).
        let table = TableDef("orders")
            .column(ColumnDef("id", .int))
            .column(ColumnDef("customer", .text))
            .column(ColumnDef("tags", .list(.text)).defaultValue([Value]()))
            .column(ColumnDef("amount", .int))
            .column(ColumnDef("paid", .bool).defaultValue(false))
            .column(ColumnDef("note", .text).nullable().keepStart(64))
            .primaryKey(["id"])
            .index(ordersByTag())
        try db.createTable(table)
        XCTAssertEqual(try db.describeTable("orders"), table.spec)

        func add(_ id: Int, _ customer: String, _ tags: [String], _ amount: Int, paid: Bool = false) throws {
            _ = try db.insert(Insert.into("orders").set("id", id).set("customer", customer).set("tags", tags).set("amount", amount).set("paid", paid))
        }
        try add(1, "ann", ["a", "b"], 10)
        try add(2, "ann", ["a"], 5, paid: true)
        try add(3, "bob", ["b"], 7)
        try add(4, "bob", [], 3) // under no tag: in no group of `orders_by_tag`
        try add(5, "ann", ["a"], -1) // left out by the index's filter

        // On a table that exists, and has rows: they are counted at once.
        let byCustomer = IndexDef("orders_by_customer").on(["customer"]).summary(["customer"], [("count", count()), ("total", sum(col("amount")))])
        try db.createIndex("orders", byCustomer)
        try db.createIndexIfNotExists("orders", byCustomer)
        let described = try XCTUnwrap(try db.describeTable("orders"))
        XCTAssertEqual(described.indexes, [ordersByTag().spec, byCustomer.spec])
        XCTAssertEqual(described.column(named: "note")?.keepStart, 64)

        func groups(_ index: String, _ range: KeyRange) throws -> [[String: Value]] {
            return try db.query(Query.table("orders").index(index, range)).dictionaries()
        }
        func ann(_ name: String, _ rows: Int64, _ unpaid: Int64, _ total: Int64, _ least: Int64, _ most: Int64) -> [String: Value] {
            return [
                "customer": .text("ann"),
                "tag": .text(name),
                "count": .int(rows),
                "unpaid": .int(unpaid),
                "total": .int(total),
                "least": .int(least),
                "most": .int(most),
            ]
        }
        func customer(_ name: String, _ rows: Int64, _ total: Int64) -> [String: Value] {
            return ["customer": .text(name), "count": .int(rows), "total": .int(total)]
        }
        XCTAssertEqual(try groups("orders_by_tag", KeyRange.eq(["ann"])), [ann("a", 2, 1, 15, 5, 10), ann("b", 1, 1, 10, 10, 10)])
        var bob = ann("b", 1, 1, 7, 7, 7)
        bob["customer"] = .text("bob")
        XCTAssertEqual(try groups("orders_by_tag", KeyRange.eq(["bob"])), [bob])
        XCTAssertEqual(try groups("orders_by_customer", KeyRange.all()), [customer("ann", 3, 14), customer("bob", 2, 10)])

        // An update moves a row between groups and changes its totals.
        _ = try db.update(Update.table("orders").key([2]).set("amount", 20).set("tags", ["b"] as [String]))
        XCTAssertEqual(try groups("orders_by_tag", KeyRange.eq(["ann"])), [ann("a", 1, 1, 10, 10, 10), ann("b", 2, 1, 30, 10, 20)])
        _ = try db.update(Update.table("orders").key([1]).set("paid", true))
        XCTAssertEqual(try groups("orders_by_tag", KeyRange.eq(["ann"])), [ann("a", 1, 0, 10, 10, 10), ann("b", 2, 0, 30, 10, 20)])
        // A delete takes a row out, and a group with no rows left goes.
        _ = try db.delete(Delete.from("orders").key([1]))
        XCTAssertEqual(try groups("orders_by_tag", KeyRange.eq(["ann"])), [ann("b", 1, 0, 20, 20, 20)])
        XCTAssertEqual(try groups("orders_by_customer", KeyRange.all()), [customer("ann", 2, 19), customer("bob", 2, 10)])
        // The rows of a summary are filtered and ordered as any table's.
        let busiest = try db.query(
            Query.table("orders").index("orders_by_customer", KeyRange.all()).filter(col("total").gt(15)).orderBy(col("total").desc())
        )
        XCTAssertEqual(busiest.column("customer"), [.text("ann")])

        try db.dropIndex("orders", "orders_by_customer")
        XCTAssertEqual(try db.describeTable("orders")?.indexes, [ordersByTag().spec])
    }
}

final class ValuesTests: IntegrationCase {
    func testEveryKindOfValueComesBackAsItWent() throws {
        try db.createTable(
            TableDef("things")
                .column(ColumnDef("id", .int))
                .column(ColumnDef("flag", .bool).nullable())
                .column(ColumnDef("n", .int).nullable())
                .column(ColumnDef("x", .float).nullable())
                .column(ColumnDef("money", .numeric(precision: 15, scale: 2)).nullable())
                .column(ColumnDef("exact", .decimal).nullable())
                .column(ColumnDef("text", .text).nullable())
                .column(ColumnDef("blob", .bytes).nullable())
                .column(ColumnDef("uid", .uuid).nullable())
                .column(ColumnDef("at", .timestamp).nullable())
                .column(ColumnDef("day", .date).nullable())
                .column(ColumnDef("doc", .json).nullable())
                .column(ColumnDef("tags", .list(.text)).nullable())
                .column(ColumnDef("grid", .list(.list(.int))).nullable())
                .primaryKey(["id"])
        )
        let columns = ["id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day", "doc", "tags", "grid"]
        let uid = try XCTUnwrap(UUID(uuidString: "6f9619ff-8b86-d011-b42d-00c04fc964ff"))
        // 12:20:30.123456 in Paris, two hours ahead of UTC.
        let at = Timestamp(micros: 1_772_706_030_123_456)
        let doc: JSON = ["b": 1, "a": [1, 2.5, .null, ["k": "v"]]]
        let money = try DecimalValue("12.34")
        let small = try DecimalValue("-0.000001")
        let large = try DecimalValue("123456789012345678.90")
        let text = "héllo, wörld: 日本語 🚀"
        let march = try CalendarDate(year: 2026, month: 3, day: 5)
        let grid: [[Int]] = [[1, 2], [], [3]]
        let first: [any Expressible] = [
            1, true, Int64.min, 1.5, money, small, text, Data([0, 255, 7]), uid, at, march, doc, ["a", "b"], grid,
        ]
        let zero = uuidFrom([UInt8](repeating: 0, count: 16))
        let firstDay = try CalendarDate(year: 1, month: 1, day: 1)
        let second: [any Expressible] = [
            2, false, Int64.max, -Double.infinity, DecimalValue(5), large, "", Data(), zero, Timestamp(micros: -1), firstDay,
            JSON.string("just text"), [String](), null(),
        ]
        var third: [any Expressible] = [3]
        third.append(contentsOf: [any Expressible](repeating: null(), count: 13))
        _ = try db.insert(Insert.into("things").columns(columns).values(first).values(second).values(third))

        let rows = try db.query(Query.table("things").planned())
        XCTAssertEqual(rows.columns, columns)
        XCTAssertEqual(rows.affected, 3)
        XCTAssertEqual(rows.count, 3)
        let one = rows[0]
        let two = rows[1]
        let three = rows[2]
        let sent: [Value] = [.int(1), .bool(true), .int(Int64.min), .float(1.5), .decimal(money), .decimal(small), .text(text), .bytes([0, 255, 7]), .uuid(uid)]
        XCTAssertEqual(Array(one.values[0..<9]), sent)
        // A timestamp is one instant, read back in UTC.
        XCTAssertEqual(one["at"], .timestamp(at))
        XCTAssertEqual(one["at"].timestampValue?.description, "2026-03-05T10:20:30.123456Z")
        XCTAssertEqual(one["day"], .date(march))
        // JSON comes back parsed, its keys in the order the server keeps.
        XCTAssertEqual(one["doc"], .json(["a": [1, 2.5, .null, ["k": "v"]], "b": 1]))
        XCTAssertEqual(one["tags"], .list([.text("a"), .text("b")]))
        XCTAssertEqual(one["grid"], .list([.list([.int(1), .int(2)]), .list([]), .list([.int(3)])]))

        XCTAssertEqual(two["n"], .int(Int64.max))
        XCTAssertEqual(two["x"], .float(-Double.infinity))
        // A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
        XCTAssertEqual(two["money"].decimalValue?.description, "5.00")
        XCTAssertEqual(two["exact"].decimalValue?.description, "123456789012345678.90")
        XCTAssertEqual(two["text"], .text(""))
        XCTAssertEqual(two["blob"], .bytes([]))
        XCTAssertEqual(two["uid"], .uuid(zero))
        XCTAssertEqual(two["at"].timestampValue?.description, "1969-12-31T23:59:59.999999Z")
        XCTAssertEqual(two["day"].dateValue?.description, "0001-01-01")
        XCTAssertEqual(two["doc"], .json("just text"))
        XCTAssertEqual(two["tags"], .list([]))
        XCTAssertEqual(three.values, [.int(3)] + [Value](repeating: .null, count: 13))

        // Values as keys and in expressions.
        XCTAssertEqual(try db.get("things", [1])?["uid"], .uuid(uid))
        var found = try db.query(Query.table("things").planned().filter(col("at").eq(at)).select("id", col("id")))
        XCTAssertEqual(found.column(at: 0), [.int(1)])
        let threshold = try DecimalValue("5.001")
        found = try db.query(Query.table("things").planned().filter(col("money").gt(threshold)).select("id", col("id")))
        XCTAssertEqual(found.column(at: 0), [.int(1)])
        found = try db.query(Query.table("things").planned().filter(col("doc").jsonText(["a", 3, "k"]).eq("v")).select("id", col("id")))
        XCTAssertEqual(found.column(at: 0), [.int(1)])

        // Times far from now are read as they are held.
        let far = Timestamp(micros: -(1 << 62))
        _ = try db.update(Update.table("things").key([3]).set("at", far).set("day", CalendarDate(days: -1_000_000)))
        let row = try XCTUnwrap(try db.get("things", [3]))
        XCTAssertEqual(row["at"], .timestamp(far))
        XCTAssertEqual(row["day"], .date(CalendarDate(days: -1_000_000)))
    }
}

final class StatementTests: IntegrationCase {
    override func setUpWithError() throws {
        try super.setUpWithError()
        try db.createTable(users())
        try db.createTable(orders())
    }

    func testInsertUpsertUpdateDeleteWithReturning() throws {
        let inserted = try db.insert(Insert.into("users").set("name", "ann").set("email", "Ann@Example.com").returning(["id", "created"]))
        XCTAssertEqual(inserted.affected, 1)
        let ann = try inserted.one()
        XCTAssertEqual(ann["id"], .int(1))
        let created = try XCTUnwrap(ann["created"].timestampValue)
        let now = try db.now()
        XCTAssertLessThan(abs(created.micros - now.micros), 60_000_000)

        let several = try db.insert(Insert.into("users").columns(["name", "age"]).values(["bob", 30]).values(["cy", 40]).returningAll())
        XCTAssertEqual(several.affected, 2)
        XCTAssertEqual(several.columns, ["id", "name", "email", "age", "created"])
        XCTAssertEqual(several.column("name"), [.text("bob"), .text("cy")])

        // An upsert on the name: the existing row is updated, the proposed
        // values read through excluded().
        let upsert = Insert.into("users")
            .set("name", "bob")
            .set("age", 31)
            .onConflictUpdate("users_name_key")
            .update("age", excluded("age") + col("age"))
            .returning(["id", "age"])
            .returningExpr("was", old("age"))
        XCTAssertEqual(try db.insert(upsert).one().dictionary, ["id": .int(2), "age": .int(61), "was": .int(30)])
        let skipped = try db.insert(Insert.into("users").set("name", "bob").onConflictDoNothing())
        XCTAssertEqual(skipped.affected, 0)
        XCTAssertEqual(skipped.count, 0)
        let copied = try db.insert(
            Insert.into("users").columns(["name", "age"]).fromQuery(Query.table("users").planned().select("name", concat([col("name"), "2"])).select("age", col("age")))
        )
        XCTAssertEqual(copied.affected, 3)

        // Compare-and-swap: the count is the answer.
        let swap = Update.table("users").key([1]).filter(col("age").eq(0)).set("age", col("age") + 1).returning(["age"]).returningExpr("was", old("age"))
        XCTAssertEqual(try db.update(swap).one().dictionary, ["age": .int(1), "was": .int(0)])
        XCTAssertEqual(try db.update(swap).affected, 0)
        let raised = try db.update(Update.table("users").planned().filter(col("age").ge(30)).set("age", col("age") + 100))
        XCTAssertEqual(raised.affected, 4)

        let gone = try db.delete(Delete.from("users").key([3]).returning(["name"]))
        XCTAssertEqual(try gone.one()["name"], .text("cy"))
        XCTAssertNil(try db.get("users", [3]))
        XCTAssertEqual(try db.delete(Delete.from("users").planned().filter(col("name").like("%2"))).affected, 3)
        XCTAssertEqual(try db.query(Query.table("users").planned()).column("name"), [.text("ann"), .text("bob")])
    }

    func testAQueryWithARangeAJoinAFilterAndAggregates() throws {
        _ = try db.insert(Insert.into("users").columns(["name", "age"]).values(["ann", 30]).values(["bob", 40]).values(["cy", 50]))
        var insert = Insert.into("orders").columns(["user_id", "day", "amount", "paid"])
        for user in 1...3 {
            for n in 1...10 {
                let day = try january(n)
                let amount = try cents(n * user * 25)
                insert = insert.values([user, day, amount, n % 2 == 0])
            }
        }
        XCTAssertEqual(try db.insert(insert).affected, 30)

        // The newest five of one user, through the index, in its order.
        let page = try db.query(Query.table("orders").index("orders_user_day", KeyRange.eq([2])).limit(5).columns(["day", "amount"]))
        XCTAssertEqual(page.column("day"), try [10, 9, 8, 7, 6].map { Value.date(try january($0)) })
        XCTAssertEqual(page[0]["amount"].decimalValue?.description, "5.00")
        // The next page: the entries after a cursor (on a descending key,
        // earlier days).
        let sixth = try january(6)
        let cursor = KeyRange.within([2], Bound.excluded([sixth]), Bound.unbounded)
        XCTAssertEqual(try db.query(Query.table("orders").index("orders_user_day", cursor).limit(2)).column("day"), [.date(try january(5)), .date(try january(4))])
        let backwards = try db.query(Query.table("orders").index("orders_user_day", KeyRange.eq([2])).reverse().limit(1))
        XCTAssertEqual(backwards.column("day"), [.date(try january(1))])

        // Two users' orders joined to their users, filtered, grouped,
        // counted.
        let report = try db.query(
            Query.table("orders")
                .alias("o")
                .indexRanges("orders_user_day", [KeyRange.eq([1]), KeyRange.eq([3])])
                .join(Query.table("users").alias("u").key([col("o.user_id")]).filter(col("u.age").ge(30)))
                .filter(col("o.day").between(try january(3), try january(8)))
                .groupBy([col("u.name")])
                .select("name", col("u.name"))
                .select("orders", count())
                .select("paid", count().filter(col("o.paid")))
                .select("total", sum(col("o.amount")))
                .select("largest", maxOf(col("o.amount")))
                .select("days", collect(col("o.day")).distinct())
                .orderBy(col("name").desc())
        )
        XCTAssertEqual(report.columns, ["name", "orders", "paid", "total", "largest", "days"])
        XCTAssertEqual(report.count, 2)
        let cy = report[0]
        let ann = report[1]
        XCTAssertEqual(Array(cy.values[0..<5]), [.text("cy"), .int(6), .int(3), .decimal(try cents(2475)), .decimal(try cents(600))])
        XCTAssertEqual(Array(ann.values[0..<5]), [.text("ann"), .int(6), .int(3), .decimal(try cents(825)), .decimal(try cents(200))])
        let days = (ann["days"].listValue ?? []).compactMap { $0.dateValue }.sorted()
        XCTAssertEqual(days, try (3...8).map { try january($0) })

        // A left join keeps the rows without a match; a subquery reads the
        // enclosing row.
        _ = try db.insert(Insert.into("users").set("name", "dee"))
        let counted = try db.query(
            Query.table("users")
                .alias("u").planned()
                .leftJoin(Query.table("orders").alias("o").index("orders_user_day", KeyRange.eq([col("u.id")])).limit(1))
                .select("name", col("u.name"))
                .select("latest", col("o.day"))
                .select("orders", scalar(Query.table("orders").index("orders_user_day", KeyRange.eq([col("u.id")])).select("n", count())))
                .select("any", exists(Query.table("orders").index("orders_user_day", KeyRange.eq([col("u.id")]))))
        )
        XCTAssertEqual(counted.dictionaries()[0], ["name": .text("ann"), "latest": .date(try january(10)), "orders": .int(10), "any": .bool(true)])
        XCTAssertEqual(counted.dictionaries()[3], ["name": .text("dee"), "latest": .null, "orders": .int(0), "any": .bool(false)])

        let paged = try db.query(
            Query.table("orders").planned().filter(col("paid")).orderBy(col("amount").desc()).orderBy(col("day")).offset(2).limit(3).withTotal().columns(["amount"])
        )
        XCTAssertEqual(paged.count, 3)
        XCTAssertEqual(paged.affected, 3)
        XCTAssertEqual(paged.total, 15)
        XCTAssertEqual(paged.column(at: 0), [.decimal(try cents(500)), .decimal(try cents(450)), .decimal(try cents(400))])
        let row = try db.queryOne(Query.row().select("sum", val(1) + 2).select("text", val("a").upper()).select("list", list([1, "b"])))
        XCTAssertEqual(row.dictionary, ["sum": .int(3), "text": .text("A"), "list": .list([.int(1), .text("b")])])
        XCTAssertNil(try db.queryOpt(Query.table("users").key([99])))
        code(.notFound) { try self.db.queryOne(Query.table("users").key([99])) }
        code(.invalidRequest) { try self.db.queryOne(Query.table("users").planned()) }
    }

    func testTreesAndFullTextSearch() throws {
        try db.createTable(
            TableDef("pages")
                .column(ColumnDef("id", .int))
                .column(ColumnDef("parent_id", .int).nullable())
                .column(ColumnDef("title", .text))
                .primaryKey(["id"])
                .index(IndexDef("pages_parent").on(["parent_id", "id"]))
                .index(IndexDef("pages_search").fullText(.english, [(col("title"), 1.0)]))
        )
        let pages: [[any Expressible]] = [
            [1, null(), "Invoices"],
            [2, 1, "Overdue invoices"],
            [3, 1, "Paid"],
            [4, 2, "An overdue invoice from March"],
            [5, 4, "Notes"],
        ]
        var insert = Insert.into("pages").columns(["id", "parent_id", "title"])
        for page in pages {
            insert = insert.values(page)
        }
        _ = try db.insert(insert)
        let up = try db.query(Query.table("pages").ancestors([[5]], parent: "parent_id").select("id", col("id")).select("depth", depth()))
        XCTAssertEqual(up.map { $0.values }, [[.int(5), .int(0)], [.int(4), .int(1)], [.int(2), .int(2)], [.int(1), .int(3)]])
        let down = try db.query(
            Query.table("pages").descendants([[1]], parent: "parent_id", index: "pages_parent").stopAt(col("id").eq(4)).maxDepth(3).select("id", col("id"))
        )
        XCTAssertEqual(down.column(at: 0), [.int(1), .int(2), .int(3), .int(4)])
        let roots = try db.query(Query.table("pages").index("pages_parent", KeyRange.isNotDistinctFrom([null()])))
        XCTAssertEqual(roots.column("id"), [.int(1)])
        XCTAssertEqual(try db.query(Query.table("pages").index("pages_parent", KeyRange.eq([null()]))).count, 0)
        let hits = try db.query(
            Query.table("pages").search("pages_search", prefix: [], query: "invoice overdue").select("id", col("id")).select("rank", rank()).orderBy(rank().desc())
        )
        XCTAssertEqual(hits.column("id").compactMap { $0.intValue }.sorted(), [2, 4])
        for hit in hits {
            XCTAssertGreaterThan(hit["rank"].doubleValue ?? 0, 0)
        }
        let prefixed = try db.query(Query.table("pages").search("pages_search", prefix: [], query: "inv").matchPrefix().select("id", col("id")))
        XCTAssertEqual(prefixed.column(at: 0).compactMap { $0.intValue }.sorted(), [1, 2, 4])
    }

    func testAResultLargerThanAFrameArrivesWhole() throws {
        try db.createTable(TableDef("big").column(ColumnDef("id", .int)).column(ColumnDef("body", .text)).primaryKey(["id"]))
        let body = String(repeating: "0123456789abcdef", count: 8192)  // 128 KiB
        for start in stride(from: 0, to: 48, by: 8) {
            var insert = Insert.into("big").columns(["id", "body"])
            for n in start..<(start + 8) {
                insert = insert.values([n, "\(n):\(body)"])
            }
            _ = try db.insert(insert)
        }
        let rows = try db.query(Query.table("big").planned())
        XCTAssertEqual(rows.count, 48)
        XCTAssertEqual(rows.affected, 48)
        for row in rows {
            XCTAssertEqual(row["body"].stringValue, "\(row["id"].intValue ?? -1):\(body)")
        }

        // On the wire it was several frames, all but the last marked so.
        guard let server = backend as? Server else {
            return
        }
        let conn = try Conn(server.config(dbName), connector: nil)
        defer {
            conn.close()
        }
        try conn.send(.query(Query.table("big").planned().spec))
        var frames: [(RowSet, Bool)] = []
        while frames.isEmpty || frames[frames.count - 1].1 {
            guard case .rows(let set, let more) = try conn.receive() else {
                return XCTFail("an answer that is not rows")
            }
            frames.append((set, more))
        }
        conn.settle()
        XCTAssertGreaterThan(frames.count, 1)
        for (set, _) in frames {
            XCTAssertEqual(set.affected, 48)
        }
        XCTAssertEqual(frames.map { $0.0.rows.count }.reduce(0, +), 48)
    }

    func testErrorsCarryTheirCodeAndWhatWasBroken() throws {
        _ = try db.insert(Insert.into("users").set("name", "ann").set("email", "ann@example.com"))
        let duplicate = try XCTUnwrap(code(.uniqueViolation) { try self.db.insert(Insert.into("users").set("name", "ann")) })
        XCTAssertEqual(duplicate.constraint, "users_name_key")
        XCTAssertEqual(duplicate.table, "users")
        XCTAssertTrue(duplicate.violates("users_name_key") && duplicate.isUniqueViolation)
        XCTAssertTrue(duplicate.description.contains("users_name_key"))
        let primary = code(.uniqueViolation) { try self.db.insert(Insert.into("users").set("id", 1).set("name", "other")) }
        XCTAssertEqual(primary?.constraint, PRIMARY)
        let expression = code(.uniqueViolation) { try self.db.insert(Insert.into("users").set("name", "ann2").set("email", "ANN@example.com")) }
        XCTAssertEqual(expression?.constraint, "users_email")
        let missing = code(.notNullViolation) { try self.db.insert(Insert.into("users").set("email", "x@example.com")) }
        XCTAssertEqual(missing?.constraint, "name")
        let check = code(.checkViolation) { try self.db.insert(Insert.into("users").set("name", "neg").set("age", -1)) }
        XCTAssertEqual(check?.constraint, "age_not_negative")
        let newYear = try january(1)
        let orphan = Insert.into("orders").set("user_id", 99).set("day", newYear).set("amount", 1)
        XCTAssertEqual(code(.foreignKeyViolation) { try self.db.insert(orphan) }?.constraint, "orders_user_id_fkey")
        code(.typeMismatch) { try self.db.insert(Insert.into("users").set("name", 5)) }
        code(.typeMismatch) { try self.db.query(Query.table("users").planned().filter(col("name").eq(5))) }
        code(.notFound) { try self.db.query(Query.table("nothing").planned()) }
        code(.notFound) { try self.db.query(Query.table("users").index("no_such_index", KeyRange.all())) }
        code(.arithmetic) { try self.db.query(Query.row().select("x", val(1) / 0)) }
        let large = try DecimalValue("1e14")
        code(.outOfRange) { try self.db.insert(Insert.into("orders").set("user_id", 1).set("day", newYear).set("amount", large)) }
        // An error is an answer: the connection carries on, and nothing
        // was written.
        XCTAssertEqual(try db.query(Query.table("users").planned()).column("name"), [.text("ann")])
        // A delete takes its children with it, as the foreign key says.
        _ = try db.insert(Insert.into("orders").set("user_id", 1).set("day", newYear).set("amount", 1))
        XCTAssertEqual(try db.delete(Delete.from("users").key([1])).affected, 1)
        XCTAssertEqual(try db.query(Query.table("orders").planned()).count, 0)
    }
}

final class TransactionTests: IntegrationCase {
    override func setUpWithError() throws {
        try super.setUpWithError()
        try db.createTable(TableDef("accounts").column(ColumnDef("id", .int)).column(ColumnDef("balance", .int)).primaryKey(["id"]))
        _ = try db.insert(Insert.into("accounts").columns(["id", "balance"]).values([1, 100]).values([2, 100]))
    }

    private func balance(_ account: Int, _ source: Db? = nil) throws -> Int64 {
        let reader: Db
        if let given = source {
            reader = given
        } else {
            reader = db
        }
        let row = try XCTUnwrap(try reader.get("accounts", [account]))
        return try XCTUnwrap(row["balance"].intValue)
    }

    private func set(_ account: Int, _ balance: any Expressible) -> Update {
        return Update.table("accounts").key([account]).set("balance", balance)
    }

    func testCommitAndRollback() throws {
        let tx = try db.begin()
        _ = try tx.update(set(1, 50))
        XCTAssertEqual(try balance(1, tx), 50)
        // Nobody else sees it until the commit.
        XCTAssertEqual(try balance(1), 100)
        try tx.commit()
        XCTAssertEqual(try balance(1), 50)
        XCTAssertTrue(tx.ended)
        code(.transactionAborted) { try tx.query(Query.table("accounts").planned()) }
        code(.transactionAborted) { try tx.commit() }

        XCTAssertThrowsError(try db.exclusive { tx -> Void in
            _ = try tx.update(self.set(1, 0))
            throw ChangedMyMind()
        }) { error in
            XCTAssertTrue(error is ChangedMyMind, "\(error)")
        }
        XCTAssertEqual(try balance(1), 50)

        let undone = try db.begin()
        _ = try undone.update(set(1, 1))
        try undone.rollback()
        XCTAssertEqual(try balance(1), 50)
        XCTAssertEqual(try db.exclusive { tx in try tx.update(self.set(1, 60)).affected }, 1)
        XCTAssertEqual(try balance(1), 60)
    }

    func testSerialRunsItsWorkOnceAloneAndGivesTheCallerItsOutcome() throws {
        // Over a server this is `exclusive`; on a directory held in this
        // process (DATABASE_TEST_EMBEDDED) it begins a serial transaction.
        // The outcome is the same.
        var runs = 0
        let seen = try db.serial { tx -> Int64 in
            runs += 1
            let before = try self.balance(1, tx)
            _ = try tx.update(self.set(1, before - 30))
            return before
        }
        XCTAssertEqual(seen, 100)
        XCTAssertEqual(runs, 1)
        XCTAssertEqual(try balance(1), 70)
        // What the work throws is the caller's, and nothing of it is written.
        XCTAssertThrowsError(try db.serial { tx -> Void in
            _ = try tx.update(self.set(1, 0))
            throw ChangedMyMind()
        }) { error in
            XCTAssertTrue(error is ChangedMyMind, "\(error)")
        }
        XCTAssertEqual(try balance(1), 70)
        // A statement that fails fails the call, and the rest goes with it.
        code(.uniqueViolation) {
            try self.db.serial { tx -> Void in
                _ = try tx.update(self.set(2, 0))
                _ = try tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0))
            }
        }
        XCTAssertEqual(try balance(2), 100)
        // Work that ends the transaction itself: its rollback is kept, and
        // what it throws given.
        XCTAssertThrowsError(try db.serial { tx -> Void in
            _ = try tx.update(self.set(2, 0))
            try tx.rollback()
            throw ChangedMyMind()
        }) { error in
            XCTAssertTrue(error is ChangedMyMind, "\(error)")
        }
        XCTAssertEqual(try balance(2), 100)
        // The connection it ran on goes back to the pool holding nothing.
        XCTAssertEqual(try db.exclusive { tx in try self.balance(2, tx) }, 100)
    }

    func testAFailedStatementEndsTheTransactionUnlessASavepointWasTaken() throws {
        var tx = try db.begin()
        _ = try tx.update(set(1, 10))
        try tx.savepoint("before")
        code(.uniqueViolation) { try tx.insert(Insert.into("accounts").set("id", 1).set("balance", 0)) }
        code(.transactionAborted) { try tx.query(Query.table("accounts").planned()) }
        try tx.rollbackTo("before")
        _ = try tx.update(set(2, 20))
        try tx.savepoint("again")
        _ = try tx.update(set(2, 0))
        try tx.rollbackTo("again")
        try tx.release("again")
        try tx.commit()
        XCTAssertEqual(try balance(1), 10)
        XCTAssertEqual(try balance(2), 20)

        tx = try db.begin()
        code(.notFound) { try tx.query(Query.table("nothing").planned()) }
        code(.transactionAborted) { try tx.commit() }
        XCTAssertTrue(tx.ended)
    }

    func testATransactionThatConflictsIsRunAgain() throws {
        let other = try another()
        let bump = set(1, col("balance") + 1)

        // By hand: what this one read was changed by a commit made beside
        // it.
        let tx = try db.beginOptimistic()
        let seen = try balance(1, tx)
        _ = try other.update(bump)
        _ = try tx.update(set(1, seen - 30))
        XCTAssertFalse(tx.conflicted)
        code(.conflict) { try tx.commit() }
        XCTAssertTrue(tx.conflicted)
        XCTAssertEqual(try balance(1), 101)

        // `transaction` does the running again by itself.
        var runs: [Int] = []
        let result = try db.transaction { tx -> Int64 in
            runs.append(runs.count)
            let available = try self.balance(1, tx)
            if runs.count == 1 {
                // Another writer gets in between the read and the write.
                _ = try other.update(bump)
            }
            _ = try tx.update(self.set(1, available - 30))
            _ = try tx.update(self.set(2, col("balance") + 30))
            return available
        }
        XCTAssertEqual(result, 102)
        XCTAssertEqual(runs, [0, 1])
        XCTAssertEqual(try balance(1), 72)
        XCTAssertEqual(try balance(2), 130)

        // Beaten twice, the third run is the database's only writer: it
        // cannot conflict, and the other writer waits for it.
        runs = []
        try db.transaction { tx -> Void in
            runs.append(runs.count)
            let available = try self.balance(1, tx)
            if runs.count <= 2 {
                _ = try other.update(bump)
            }
            _ = try tx.update(self.set(1, available - 1))
        }
        XCTAssertEqual(runs, [0, 1, 2])
        XCTAssertEqual(try balance(1), 73)

        // An error of the work's own is not a conflict: it is thrown, once.
        runs = []
        XCTAssertThrowsError(try db.transaction { tx -> Void in
            runs.append(1)
            _ = try tx.update(self.set(2, 0))
            throw ChangedMyMind()
        }) { error in
            XCTAssertTrue(error is ChangedMyMind, "\(error)")
        }
        XCTAssertEqual(runs, [1])
        XCTAssertEqual(try balance(2), 130)
    }

    func testATransactionThatConflictsBeforeItsCommitIsRunAgain() throws {
        let other = try another()
        let bump = set(1, col("balance") + 1)

        // More than eight rows in one insert is more than the server does
        // twice: a transaction asked for it becomes the database's writer
        // there and then, running what it did again on the newest
        // version. If another commit has changed what it read, that fails
        // with CONFLICT at the insert, before any commit.
        func many(_ start: Int) -> Insert {
            var insert = Insert.into("accounts").columns(["id", "balance"])
            for id in start..<(start + 9) {
                insert = insert.values([id, 0])
            }
            return insert
        }

        let tx = try db.beginOptimistic()
        _ = try balance(1, tx)
        _ = try other.update(bump)
        code(.conflict) { try tx.insert(many(10)) }
        XCTAssertTrue(tx.conflicted)
        code(.conflict) { try tx.commit() }

        // `transaction` runs the work again when that happens.
        var runs: [Int] = []
        try db.transaction { tx -> Void in
            runs.append(runs.count)
            let available = try self.balance(1, tx)
            if runs.count == 1 {
                _ = try other.update(bump)
            }
            _ = try tx.insert(many(10 * runs.count))
            _ = try tx.update(self.set(1, available - 1))
        }
        XCTAssertEqual(runs, [0, 1])
        XCTAssertEqual(try balance(1), 101)
        XCTAssertEqual(try db.query(Query.table("accounts").planned().filter(col("id").ge(10))).column("id"), (20..<29).map { Value.int(Int64($0)) })
    }

    func testAReadingTransactionSeesOneMoment() throws {
        let tx = try db.beginRead()
        XCTAssertEqual(try balance(1, tx), 100)
        _ = try db.update(set(1, 7))
        _ = try db.insert(Insert.into("accounts").set("id", 3).set("balance", 1))
        XCTAssertEqual(try balance(1, tx), 100)
        XCTAssertEqual(try tx.query(Query.table("accounts").planned()).count, 2)
        code(.invalidRequest) { try tx.update(self.set(1, 0)) }
        let moment = try tx.nowMicros()
        usleep(10_000)
        XCTAssertEqual(try tx.nowMicros(), moment)
        try tx.commit()
        XCTAssertEqual(try balance(1), 7)
        let total = try db.read { tx -> Int64 in
            return try tx.query(Query.table("accounts").planned()).column("balance").compactMap { $0.intValue }.reduce(0, +)
        }
        XCTAssertEqual(total, 108)
    }

    func testManyThreadsShareThePool() throws {
        let shared = try another(Settings(poolSize: 3))
        let errors = Collected<Error>()
        let group = DispatchGroup()
        for _ in 0..<8 {
            group.enter()
            DispatchQueue.global().async {
                defer {
                    group.leave()
                }
                do {
                    for _ in 0..<10 {
                        _ = try shared.transaction { tx -> Rows in
                            return try tx.update(self.set(2, try self.balance(2, tx) + 1))
                        }
                    }
                } catch {
                    errors.add(error)
                }
            }
        }
        XCTAssertEqual(group.wait(timeout: .now() + 120), .success)
        XCTAssertTrue(errors.all.isEmpty, "\(errors.all)")
        XCTAssertEqual(try balance(2), 180)
    }
}

final class LockAndTimeoutTests: IntegrationCase {
    func testANamedLockIsHeldByOneAtATime() throws {
        let other = try another()
        let guarded = try XCTUnwrap(try db.tryLock("migrate"))
        XCTAssertEqual(guarded.name, "migrate")
        XCTAssertNil(try other.tryLock("migrate"))
        let elsewhere = try XCTUnwrap(try other.tryLock("something else"))
        try elsewhere.unlock()

        let waited = Collected<Double>()
        let failures = Collected<Error>()
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            let began = Date()
            do {
                let held = try other.lock("migrate")
                waited.add(Date().timeIntervalSince(began))
                try held.unlock()
            } catch {
                failures.add(error)
            }
            done.signal()
        }
        usleep(200_000)
        XCTAssertEqual(waited.all, [])
        try guarded.unlock()
        XCTAssertEqual(done.wait(timeout: .now() + 30), .success)
        XCTAssertTrue(failures.all.isEmpty, "\(failures.all)")
        XCTAssertEqual(waited.all.count, 1)
        XCTAssertGreaterThan(waited.all.first ?? 0, 0.15)
        let again = try db.lock("migrate")
        XCTAssertNil(try other.tryLock("migrate"))
        try again.unlock()
    }

    func testAStatementPastItsDeadlineIsStopped() throws {
        try db.createTable(TableDef("big").column(ColumnDef("id", .int)).column(ColumnDef("text", .text)).primaryKey(["id"]))
        let text = String(repeating: "lorem ipsum dolor sit amet ", count: 40)
        for batch in 0..<8 {
            var insert = Insert.into("big").columns(["id", "text"])
            for n in 0..<500 {
                insert = insert.values([batch * 500 + n, text])
            }
            _ = try db.insert(insert)
        }
        // Every row is read and matched against a pattern that never
        // matches.
        let never = col("text").ilike("%a%b%c%d%e%f%g%h%zzz%")
        let slow = Query.table("big").planned().filter(never).select("n", count())
        var quickest = Double.infinity
        for _ in 0..<3 {
            let began = Date()
            XCTAssertEqual(try db.queryOne(slow)["n"], .int(0))
            quickest = min(quickest, Date().timeIntervalSince(began))
        }
        // The deadline must fall while the statement runs, however fast
        // the machine is.
        let hurried = try another(Settings(statementTimeout: max(quickest / 8, 0.001)))
        code(.timeout) { try hurried.query(slow) }
        code(.timeout) { try hurried.update(Update.table("big").planned().filter(never.not()).set("text", "x")) }
        // The connection is still good, and nothing was changed.
        XCTAssertEqual(try hurried.get("big", [1])?["text"].stringValue?.utf8.count, 27 * 40)
    }

    func testAConnectionLeftMidAnswerIsNotUsedAgain() throws {
        let server = try self.server()
        let conn = try Conn(server.config(dbName), connector: nil)
        defer {
            conn.close()
        }
        try conn.send(.ping)
        code(.connection) { try conn.call(.ping) }
    }
}

final class AdministrationTests: IntegrationCase {
    func testDatabasesAndPasswords() throws {
        let server = try self.server()
        let admin = try server.admin()
        defer {
            admin.close()
        }
        XCTAssertTrue(try admin.admin.listDatabases().contains(dbName))
        let other = "\(dbName)_other"
        try admin.admin.createDatabase(other, password: "first")
        code(.alreadyExists) { try admin.admin.createDatabase(other, password: "first") }
        try admin.admin.createDatabaseIfNotExists(other, password: "ignored")
        try Client.connect("database://\(other):first@127.0.0.1:\(server.port)").close()
        try admin.admin.setPassword(other, password: "s3cr@t/2")
        code(.accessDenied) { try Client.connect("database://\(other):first@127.0.0.1:\(server.port)") }
        try Client.connect("database://anything:s3cr%40t%2F2@127.0.0.1:\(server.port)/\(other)?pool=1&name=test").close()
        code(.accessDenied) { try Client.connect("database://nothing:\(testPassword)@127.0.0.1:\(server.port)") }
        // A database's own password does not administer the server.
        code(.accessDenied) { try self.db.admin.listDatabases() }
        code(.accessDenied) { try self.db.admin.createDatabase("x", password: "y") }
        try admin.admin.dropDatabase(other)
        try admin.admin.dropDatabaseIfExists(other)
        code(.notFound) { try admin.admin.dropDatabase(other) }
        XCTAssertFalse(try admin.admin.listDatabases().contains(other))
        let unreachable = code(.connection) { try Client.connect("database://a:b@127.0.0.1:1") }
        XCTAssertTrue(unreachable?.message.contains("127.0.0.1:1") ?? false, "\(String(describing: unreachable))")
        // Times longer than one wait of a socket holds, which a URL may
        // ask for, are waited in pieces.
        let far = try Client.connect("database://\(testPassword)@127.0.0.1:\(server.port)/\(dbName)?connect_timeout=1e10&statement_timeout=1e10")
        defer {
            far.close()
        }
        try far.ping()
    }

    func testALazyClientDefersConnectingUntilTheFirstRequest() throws {
        let server = try self.server()
        code(.invalidRequest) { try Client.lazy("not-a-url") }

        let unreachable = try Client.lazy("database://a:b@127.0.0.1:1")
        code(.connection) { try unreachable.ping() }

        let byUrl = try Client.lazy("database://\(dbName):\(testPassword)@127.0.0.1:\(server.port)")
        defer {
            byUrl.close()
        }
        try byUrl.createTable(TableDef("items").column(ColumnDef("id", .int)).primaryKey(["id"]))
        _ = try byUrl.insert(Insert.into("items").set("id", 7))

        let byConfig = try Client.lazy(server.config(dbName))
        defer {
            byConfig.close()
        }
        let row = try XCTUnwrap(try byConfig.get("items", [7]))
        XCTAssertEqual(row["id"], .int(7))
        byConfig.close()
        try byConfig.ping()
    }

    func testCheckCheckpointStatsDumpAndRestore() throws {
        let server = try self.server()
        try db.createTable(users())
        _ = try db.insert(Insert.into("users").columns(["name", "age"]).values(["ann", 30]).values(["bob", 40]))
        try db.admin.checkpoint()
        XCTAssertTrue(try db.admin.check().contains("users"))
        XCTAssertTrue(try db.admin.stats().contains("optimistic transactions"))

        var dump: [UInt8] = []
        let written = try db.admin.dump { piece in
            dump += piece
        }
        XCTAssertEqual(written, UInt64(dump.count))
        XCTAssertGreaterThan(written, 0)

        /// Hands over `bytes` in one piece, then the empty piece that ends
        /// a dump.
        func once(_ bytes: [UInt8]) -> () -> [UInt8] {
            var given = false
            return {
                if given {
                    return []
                }
                given = true
                return bytes
            }
        }

        let admin = try server.admin()
        defer {
            admin.close()
        }
        _ = try db.delete(Delete.from("users").key([1]))
        code(.alreadyExists) { try admin.admin.restore(from: once(dump)) }
        try admin.admin.restore(replace: true, from: once(dump))
        // The database was replaced under the old connections: they are
        // told to reconnect, and a new client reads what the dump held.
        code(.unavailable) { try self.db.query(Query.table("users").planned()) }
        let restored = try Client.connect(server.config(dbName))
        defer {
            restored.close()
        }
        XCTAssertEqual(try restored.query(Query.table("users").planned()).column("name"), [.text("ann"), .text("bob")])
        code(.invalidRequest) { try admin.admin.restore(replace: true, from: once(Array(dump[0..<(dump.count / 2)]))) }
        XCTAssertEqual(try restored.query(Query.table("users").planned()).column("name"), [.text("ann"), .text("bob")])
    }
}

/// A database with users and orders, and a role `reader` that may read
/// users.
final class RoleTests: IntegrationCase {
    override func setUpWithError() throws {
        try super.setUpWithError()
        let server = try self.server()
        try db.createTable(users())
        try db.createTable(orders())
        _ = try db.insert(Insert.into("users").set("name", "ann"))
        try server.role(["create", dbName, "reader"], password: "reader-password")
        try server.role(["grant", dbName, "reader", "read", "users"])
    }

    private func config(_ role: String?, _ password: String) throws -> Config {
        var config = try server().config(dbName, password: password)
        config.role = role
        config.poolSize = 1
        return config
    }

    private func asRole(_ role: String, _ password: String) throws -> Client {
        let client = try Client.connect(config(role, password))
        addTeardownBlock {
            client.close()
        }
        return client
    }

    func testARoleDoesWhatItWasGrantedAndNothingElse() throws {
        // The role is named in the greeting's database, which this
        // client's protocol version has like every other.
        let reader = try asRole("reader", "reader-password")
        XCTAssertEqual(try reader.query(Query.table("users").planned().columns(["name"])).column(at: 0), [.text("ann")])
        let port = try server().port
        let byUrl = try Client.connect("database://\(dbName):reader-password@127.0.0.1:\(port)?role=reader")
        defer {
            byUrl.close()
        }
        XCTAssertEqual(try byUrl.query(Query.table("users").planned()).count, 1)

        // No statement reads or changes a table without the right, and the
        // refusal names the role.
        let read = code(.accessDenied) { try reader.query(Query.table("orders").planned()) }
        XCTAssertTrue(read?.message.contains("role \"reader\"") ?? false, "\(String(describing: read))")
        XCTAssertTrue(read?.message.contains("\"orders\"") ?? false, "\(String(describing: read))")
        let writes: [() throws -> Void] = [
            { _ = try reader.insert(Insert.into("users").set("name", "bob")) },
            { _ = try reader.update(Update.table("users").planned().filter(col("name").eq("ann")).set("age", 1)) },
            { _ = try reader.delete(Delete.from("users").planned().filter(col("name").eq("ann"))) },
            { try reader.dropTable("users") },
        ]
        for write in writes {
            let refused = code(.accessDenied) { try write() }
            XCTAssertTrue(refused?.message.contains("role \"reader\"") ?? false, "\(String(describing: refused))")
        }
        // The role is still served after a refusal, and nothing was
        // changed.
        XCTAssertEqual(try reader.query(Query.table("users").planned().columns(["name", "age"])).dictionaries(), [["name": .text("ann"), "age": .int(0)]])

        // The database's own password does beside the role what it always
        // did.
        _ = try db.insert(Insert.into("users").set("name", "bob"))
        XCTAssertEqual(try db.query(Query.table("orders").planned()).count, 0)
        XCTAssertEqual(try reader.query(Query.table("users").planned().columns(["name"]).orderBy(col("name"))).column(at: 0), [.text("ann"), .text("bob")])
    }

    func testARoleConnectsWithItsOwnPasswordAndNoOther() throws {
        // The password that opens a role's connection is the role's.
        try asRole("reader", "reader-password").close()
        code(.accessDenied) { try Client.connect(self.config("reader", "not-the-password")) }
        code(.accessDenied) { try Client.connect(self.config("reader", testPassword)) }
        code(.accessDenied) { try Client.connect(self.config("nobody", "reader-password")) }
        let port = try server().port
        code(.accessDenied) { try Client.connect("database://\(self.dbName):\(testPassword)@127.0.0.1:\(port)?role=reader") }
        // The role's password is not the database's.
        code(.accessDenied) { try Client.connect(self.config(nil, "reader-password")) }
        // A role that was dropped connects no more.
        try server().role(["drop", dbName, "reader"])
        code(.accessDenied) { try Client.connect(self.config("reader", "reader-password")) }
    }

    func testARevokeBindsTheNextStatementOfARoleAlreadyConnected() throws {
        let reader = try asRole("reader", "reader-password")
        XCTAssertEqual(try reader.query(Query.table("users").planned()).count, 1)
        // The revoke is answered when the command returns, and the read
        // that begins after it goes over the connection made before it.
        try server().role(["revoke", dbName, "reader", "read", "users"])
        let refused = code(.accessDenied) { try reader.query(Query.table("users").planned()) }
        XCTAssertTrue(refused?.message.contains("role \"reader\"") ?? false, "\(String(describing: refused))")
        try server().role(["grant", dbName, "reader", "read"])
        XCTAssertEqual(try reader.query(Query.table("users").planned()).count, 1)
        XCTAssertEqual(try reader.query(Query.table("orders").planned()).count, 0)
    }
}

final class RestartTests: XCTestCase {
    private func own() throws -> Server {
        if embeddedRun {
            throw XCTSkip(serverAlone)
        }
        let server = try ownServer()
        addTeardownBlock {
            server.stop()
        }
        return server
    }

    func testAPooledConnectionFromBeforeARestartIsReplaced() throws {
        let server = try own()
        let db = try server.client("kept", Settings())
        defer {
            db.close()
        }
        try db.createTable(TableDef("t").column(ColumnDef("id", .int)).primaryKey(["id"]))
        _ = try db.insert(Insert.into("t").set("id", 1))
        try server.restart()
        // The pooled connection is dead, and a client cannot know before
        // it tries: that request fails, and the next has a new connection.
        XCTAssertThrowsError(try db.ping()) { error in
            XCTAssertEqual((error as? DbError)?.code, .connection, "\(error)")
        }
        XCTAssertEqual(try db.query(Query.table("t").planned()).column(at: 0), [.int(1)])
        // A connection that has sat idle is tried with a ping first, so
        // its caller sees nothing of the restart.
        try server.restart()
        for conn in db.pool.idle {
            conn.lastUsed -= 60
        }
        XCTAssertEqual(try db.query(Query.table("t").planned()).column(at: 0), [.int(1)])
    }

    func testAClientWhoseDatabaseIsGoneFromTheServerFindsTheOneThatIsThereNext() throws {
        // What a database moved to another server looks like to a client
        // that goes by its name: the server it was on answers
        // `unavailable`, and the next connection leads to where the
        // database now is.
        let server = try own()
        let db = try server.client("moved", Settings(poolSize: 1))
        defer {
            db.close()
        }
        let admin = try server.admin()
        defer {
            admin.close()
        }
        let table = TableDef("t").column(ColumnDef("id", .int)).primaryKey(["id"])
        try db.createTable(table)
        _ = try db.insert(Insert.into("t").set("id", 1))
        try admin.admin.dropDatabase("moved")
        try admin.admin.createDatabase("moved", password: testPassword)
        // The connection it had is told so once, and is not kept.
        XCTAssertThrowsError(try db.query(Query.table("t").planned())) { error in
            XCTAssertEqual((error as? DbError)?.code, .unavailable, "\(error)")
        }
        try db.createTable(table)
        _ = try db.insert(Insert.into("t").set("id", 2))
        XCTAssertEqual(try db.query(Query.table("t").planned()).column(at: 0), [.int(2)])
        // A dump is told so the same way, and its connection is not kept
        // either.
        try admin.admin.dropDatabase("moved")
        try admin.admin.createDatabase("moved", password: testPassword)
        XCTAssertThrowsError(try db.admin.dump { _ in }) { error in
            XCTAssertEqual((error as? DbError)?.code, .unavailable, "\(error)")
        }
        try db.createTable(table)
    }
}

/// How servers that serve TLS treat a client in the clear. A client under
/// TLS is in `ServerFeatureTests.swift`.
final class TlsServerTests: XCTestCase {
    private func own(tls: String) throws -> Server {
        if embeddedRun {
            throw XCTSkip(serverAlone)
        }
        let server = try ownServer(tls: tls)
        addTeardownBlock {
            server.stop()
        }
        return server
    }

    /// With TLS required, a greeting in the clear is refused whatever
    /// password it carries, and the answer says why.
    func testAServerThatRequiresTlsRefusesAClientInTheClear() throws {
        let server = try own(tls: "required")
        for password in [testPassword, "not-the-password"] {
            XCTAssertThrowsError(try Client.connect(server.config("test", password: password))) { error in
                XCTAssertEqual((error as? DbError)?.code, .accessDenied, "\(error)")
                XCTAssertTrue((error as? DbError)?.message.contains("only under TLS") ?? false, "\(error)")
            }
        }
    }

    /// Where TLS is optional, one port serves this client in the clear.
    func testAServerWhereTlsIsOptionalServesAClientInTheClear() throws {
        let server = try own(tls: "optional")
        let clear = try server.client("test", Settings())
        defer {
            clear.close()
        }
        try clear.createTable(TableDef("notes").column(ColumnDef("id", .int)).primaryKey(["id"]))
        _ = try clear.insert(Insert.into("notes").set("id", 1))
        XCTAssertEqual(try clear.query(Query.table("notes").planned()).column(at: 0), [.int(1)])
    }
}
