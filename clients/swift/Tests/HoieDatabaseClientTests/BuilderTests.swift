// The builders say what the Rust client's builders say.
//
// Each request here is written with this client's builders the way
// `protocol/tests/vectors.rs` writes it with the Rust ones, and must come
// out as the same bytes: so `Query.table(..).planned().filter(..).filter(..)`,
// `KeyRange.within`, `returning` and the rest mean the same in both.

import Foundation
import XCTest
@testable import HoieDatabaseClient

/// `isDistinctFrom` as the fixture spells it: `is_distinct_from`.
func snake(_ name: String) -> String {
    var out = ""
    for c in name {
        if c.isUppercase {
            out += "_" + c.lowercased()
        } else {
            out.append(c)
        }
    }
    return out
}

let sixteenOnes: UUID = uuidFrom([UInt8](repeating: 1, count: 16))

func sampleQuery() -> Query {
    return Query.table("mails")
        .alias("m")
        .index("mails_user_date", KeyRange.within([sixteenOnes], Bound.unbounded, Bound.excluded([5])))
        .reverse()
        .join(Query.table("map").alias("x").key([col("m.user_id"), "INBOX", col("m.mail_id")]))
        .leftJoin(Query.table("users").alias("u").key([col("m.user_id")]).limit(1))
        .each("address", col("to").jsonPluck("address"))
        .filter(col("expunged").eq(false).and(col("subject").ilike("%hi%")).and(col("cc").isNull().not()))
        .filter(anyOf([col("a").inList([1, 2]), exists(Query.table("t").key([col("m.id")]))]))
        .groupBy([col("user_id")])
        .having(count().gt(1))
        .orderBy(col("date").desc().nullsLast())
        .orderBy(maxOf(col("date")).filter(col("read").eq(false)))
        .offset(3)
        .limit(10)
        .select("n", count().distinct())
        .select("score", when(col("x").gt(1), col("x").mul(2).add(1), null()).cast(.float))
        .select("j", col("doc").jsonText(["a", 0]))
        .select("s", scalar(Query.table("t").planned().select("m", maxOf(col("v")))))
        .distinct()
        .withTotal()
}

func sampleTable() -> TableDef {
    return TableDef("users")
        .column(ColumnDef("id", .uuid).defaultRandomUuid())
        .column(ColumnDef("email", .text).nullable())
        .column(ColumnDef("n", .int).autoIncrement())
        .column(ColumnDef("amount", .numeric(precision: 15, scale: 2)).defaultValue(0))
        .column(ColumnDef("ratio", .decimal).nullable())
        .column(ColumnDef("tags", .list(.text)).defaultValue([Value]()))
        .column(ColumnDef("grid", .list(.list(.int))).nullable())
        .column(ColumnDef("at", .timestamp).defaultNow())
        .column(ColumnDef("day", .date).nullable())
        .column(ColumnDef("flag", .bool).defaultValue(false))
        .column(ColumnDef("score", .float).defaultValue(1.5))
        .column(ColumnDef("blob", .bytes).nullable())
        .column(ColumnDef("doc", .json).nullable())
        .column(ColumnDef("account", .uuid).nullable())
        .column(ColumnDef("body", .text).nullable().keepStart(256))
        .column(ColumnDef("note", .bytes).keepStart(1024).defaultValue(Data()))
        .primaryKey(["id"])
        .unique("users_n", ["n"])
        .index(IndexDef("users_email").onExpr(col("email").lower()).unique().filter(col("email").isNotNull()))
        .index(IndexDef("users_tags").on(["id"]).onEach(col("tags")).onDesc("at"))
        .index(IndexDef("users_text").on(["id"]).fullText(.english, [(col("email"), 1.0), (col("doc").jsonText(["bio"]), 0.4)]))
        .index(IndexDef("users_words").fullText(.simple, [(col("email"), 1.0)]))
        .index(IndexDef("users_totals").summary([], [("count", count())]))
        .index(
            IndexDef("users_by_tag")
                .on(["account"])
                .onEach(col("tags"))
                .filter(col("flag").eq(false))
                .summary(["account", "tag"], [
                    ("count", count().filter(col("email").isNotNull())),
                    ("amount", sum(col("amount"))),
                    ("first", minOf(col("n"))),
                    ("last", maxOf(col("at"))),
                ])
        )
        .foreignKey(["id"], "accounts", .cascade)
        .foreignKey(["account"], "accounts", .setNull)
        .foreignKeyTo(["email"], "addresses", ["address"], .restrict)
        .check("positive", col("n").ge(0))
        .volatile()
}

final class BuilderTests: XCTestCase {
    private func same(_ name: String, _ request: Request, file: StaticString = #filePath, line: UInt = #line) throws {
        guard let vector = vectors["request." + name] else {
            return XCTFail("no vector request.\(name)", file: file, line: line)
        }
        let encoded = try encodeRequest(request, timeoutMs: vector["timeout_ms"].uint64)
        XCTAssertEqual(hex(encoded), vector["hex"].string, name, file: file, line: line)
    }

    private func query(_ name: String, _ query: Query, file: StaticString = #filePath, line: UInt = #line) throws {
        try same("query." + name, .query(query.spec), file: file, line: line)
    }

    func testQueries() throws {
        try query("table", Query.table("mails").planned())
        try query("key", Query.table("mails").key([7]))
        try query("keys", Query.table("mails").keys([[1, "a"], [2, "b"]]))
        try query("range", Query.table("mails").range(KeyRange(lower: Bound.excluded([10]), upper: Bound.unbounded)).limit(50))
        try query("index", Query.table("mails").index("mails_user_date", KeyRange.eq([sixteenOnes])).limit(50))
        try query(
            "index_ranges",
            Query.table("mails").indexRanges("mails_user_date", [
                KeyRange.eq([1]),
                KeyRange.isNotDistinctFrom([null()]),
                KeyRange.all(),
                KeyRange(lower: Bound.included([1, 2]), upper: Bound.excluded([3])).nulls(),
            ])
        )
        try query("sample", sampleQuery())
        try query("row", Query.row().select("taken", exists(Query.table("t").key([1]))).select("at", now()))
        try query("columns", Query.table("mails").alias("m").planned().columns(["m.subject", "date"]))
        try query("ancestors", Query.table("pages").ancestors([[9]], parent: "parent_id"))
        try query(
            "descendants",
            Query.table("pages")
                .descendants([[1], [2]], parent: "parent_id", index: "pages_parent")
                .prune(col("deleted_at").isNull())
                .stopAt(col("id").eq(9))
                .maxDepth(5)
                .select("d", depth())
        )
        try query("search", Query.table("mails").search("mails_search", prefix: [1], query: "hello world").matchPrefix().orderBy(rank().desc()))
        try query(
            "order",
            Query.table("t").planned().orderBy(col("a")).orderBy(col("b").desc()).orderBy(col("c").asc().nullsFirst()).orderBy(col("d").desc().nullsLast())
        )
    }

    func testEveryExpression() throws {
        let fiveMinutes = try minutes(5)
        let every = Query.table("t").planned()
            .select("value", val("x"))
            .select("column", col("a"))
            .select("qualified", col("t.a"))
            .select("excluded", excluded("a"))
            .select("old", old("a"))
            .select("depth", depth())
            .select("rank", rank())
            .select("not", col("a").not())
            .select("and", allOf([]))
            .select("or", anyOf([col("a"), col("b"), col("c")]))
            .select("is_null", col("a").isNull())
            .select("is_not_null", col("a").isNotNull())
            .select("in", col("a").inList(["x", "y"]))
            .select("not_in", col("a").notInList(listOf(Query.table("u").planned().columns(["a"]))))
            .select("like", col("a").like("a\\%%"))
            .select("not_like", col("a").notLike("_"))
            .select("ilike", col("a").ilike("%A%"))
            .select("neg", -col("a"))
            .select("case", caseWhen([(col("a").gt(1), "many"), (col("a").eq(1), "one")]))
            .select("when", when(col("a").isNull(), 0, col("a")))
            .select("cast", col("a").cast(.numeric(precision: 15, scale: 2)))
            .select("try_cast", col("a").tryCast(.list(.uuid)))
            .select("list", list([col("a"), 1]).lt(list([2, 3])))
            .select("count", count())
            .select("count_distinct", count().distinct().filter(col("a").gt(0)))
            .select("scalar", scalar(Query.table("u").key([col("t.a")]).columns(["b"])))
            .select("exists", exists(Query.table("u").key([col("t.a")])))
            .select("between", col("a").between(1, 9))
            .select("span", now() - fiveMinutes)
        try query("every_expression", every)
    }

    func testEveryFunctionAndOperator() throws {
        let functions = fixtures["tables"]["functions"]
        let named = functions.keys.map { ($0, functions[$0].int) }.sorted { $0.1 < $1.1 }
        var every = Query.row()
        for (name, number) in named {
            guard let fn = Func(rawValue: UInt16(number)) else {
                return XCTFail("no function \(number)")
            }
            every = every.select(name, call(fn, [col("a")]))
        }
        try query("every_function", every)

        every = Query.table("t").planned()
        for op in CmpOp.allCases {
            every = every.select(snake(String(describing: op)), Expr(.cmp(op, col("a").node, val(1).node)))
        }
        for op in ArithOp.allCases {
            every = every.select(snake(String(describing: op)), Expr(.arith(op, col("a").node, val(2).node)))
        }
        for fn in AggFunc.allCases {
            every = every.select(snake(String(describing: fn)), Expr(.agg(fn, arg: col("a").node, filter: nil, distinct: false)))
        }
        try query("every_operator", every)
    }

    func testOperatorsAreTheMethods() throws {
        let a = col("a")
        XCTAssertEqual(a + 1, a.add(1))
        XCTAssertEqual(a - 1, a.sub(1))
        XCTAssertEqual(a * 2, a.mul(2))
        XCTAssertEqual(a / 2, a.div(2))
        XCTAssertEqual(a % 2, a.mod(2))
        XCTAssertEqual(a + a, a.add(a))
        XCTAssertEqual(!a, a.not())
        XCTAssertEqual(-a, a.neg())
        XCTAssertEqual(1 - a, val(1).sub(a))
        XCTAssertEqual(try seconds(1.5).node, .lit(.int(1_500_000)))
        XCTAssertEqual(try seconds(-0.0000005).node, .lit(.int(-1)))
        XCTAssertEqual(try days(1).node, .lit(.int(86_400_000_000)))
        XCTAssertEqual(likeEscape("50%_\\"), "50\\%\\_\\\\")
        XCTAssertEqual(col("d").json(["device"]).node, .call(.jsonGet, [col("d").node, .lit(.text("device"))]))
    }

    /// A span of time that 64 bits of microseconds do not hold is refused
    /// where it is made. The other widths the Python client checks
    /// (a walk's depth, a decimal type's precision) are the types of the
    /// arguments here, so a value past them does not compile.
    func testANumberPastItsFieldsWidthIsRefused() throws {
        XCTAssertThrowsError(try seconds(1e13)) { error in
            XCTAssertTrue(error is ValueError, "\(error)")
        }
        XCTAssertThrowsError(try days(110_000_000)) { error in
            XCTAssertTrue(error is ValueError, "\(error)")
        }
        XCTAssertThrowsError(try seconds(Int.max))
        let walk = Query.table("t").ancestors([[1]], parent: "parent")
        _ = try encodeRequest(.query(walk.maxDepth(UInt32.max).spec), timeoutMs: 0)
    }

    func testWrites() throws {
        let five = try seconds(5)
        try same(
            "insert.upsert",
            .insert(
                Insert.into("t")
                    .columns(["a", "b"])
                    .values([1, now() + five])
                    .values([2, null()])
                    .onConflictUpdate(PRIMARY)
                    .update("b", excluded("b"))
                    .updateExcluded(["a"])
                    .updateWhere(col("b").lt(excluded("b")))
                    .returning(["a"])
                    .returningExpr("old_b", old("b"))
                    .spec
            )
        )
        try same("insert.set", .insert(Insert.into("users").set("username", "ann").set("age", 30).returning(["id", "created"]).spec))
        try same("insert.from_query", .insert(Insert.into("t").columns(["a"]).fromQuery(Query.table("s").planned().columns(["a"])).onConflictDoNothing().spec))
        try same("insert.do_nothing_on", .insert(Insert.into("t").set("a", 1).onConflictDoNothingOn("t_a").returningAll().spec))
        try same("insert.empty", .insert(Insert.into("t").spec))
        try same("update.rows", .update(Update.rows(sampleQuery()).set("hits", col("hits") + 1).returning(["hits"]).returningExpr("was", old("hits")).spec))
        try same(
            "update.key",
            .update(
                Update.table("auth_codes")
                    .key([Value.bytes([1, 2, 3])])
                    .filter(col("used_at").isNull())
                    .set("used_at", now())
                    .returning(["m.client_id"])
                    .spec
            )
        )
        try same("delete.index", .delete(Delete.from("t").index("t_a", KeyRange.eq([1])).filter(col("b").lt(now())).returning(["a"]).spec))
        try same("delete.key", .delete(Delete.from("access").key(["u", "svc"]).returningAll().spec))
    }

    /// A second filter is ANDed to the first, in a new query: the one it
    /// was built from keeps its own.
    func testFiltersAddUpInANewQuery() {
        let base = Query.table("t").planned().filter(col("a").eq(1))
        let narrowed = base.filter(col("b").eq(2)).limit(1)
        XCTAssertNil(base.spec.limit)
        XCTAssertEqual(base.spec.filter, col("a").eq(1).node)
        XCTAssertEqual(narrowed.spec.filter, .and([col("a").eq(1).node, col("b").eq(2).node]))
    }

    func testSchema() throws {
        try same("ddl.create_table", .ddl(.createTable(sampleTable().spec, ifNotExists: true)))
        try same("ddl.create_table.small", .ddl(.createTable(TableDef("t").column(ColumnDef("a", .int)).primaryKey(["a"]).spec, ifNotExists: false)))
        try same("ddl.add_column", .ddl(.addColumn("t", ColumnDef("c", .json).nullable().spec, ifNotExists: true)))
        try same("ddl.create_index", .ddl(.createIndex("t", IndexDef("i").on(["a"]).spec, ifNotExists: false)))
        try same("ddl.create_index.summary", .ddl(.createIndex("orders", ordersByTag().spec, ifNotExists: true)))
        try same("ddl.add_column.keep_start", .ddl(.addColumn("t", ColumnDef("body", .text).nullable().keepStart(200).spec, ifNotExists: false)))
    }
}
