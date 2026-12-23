// Between the golden vectors' JSON descriptions and this client's values.
//
// `protocol/fixtures/vectors.json` describes each message in JSON (the
// form `protocol/tests/vectors.rs` writes). The functions here build this
// client's request, statement or response from a description: a request
// is then encoded and compared with the vector's bytes, and a response
// decoded from the vector's bytes is compared with the one built here.

import Foundation
import XCTest
@testable import HoieDatabaseClient

/// The repository's root, found from where this file is.
let repository: URL = {
    var url = URL(fileURLWithPath: #filePath)
    // Describe.swift, HoieDatabaseClientTests, Tests, swift, clients.
    for _ in 0..<5 {
        url = url.deletingLastPathComponent()
    }
    return url
}()

/// A JSON value as `JSONSerialization` reads it, with the reads the
/// descriptions need. A description that does not have the expected
/// shape stops the test run: the fixture, not the client, is then wrong.
struct J {
    let raw: Any?

    subscript(key: String) -> J {
        guard let object = raw as? [String: Any] else {
            preconditionFailure("not an object where \(key) was looked for: \(String(describing: raw))")
        }
        return J(raw: object[key])
    }

    var isNull: Bool {
        return raw == nil || raw is NSNull
    }

    var string: String {
        guard let text = raw as? String else {
            preconditionFailure("not a string: \(String(describing: raw))")
        }
        return text
    }

    var optString: String? {
        return isNull ? nil : string
    }

    var bool: Bool {
        if let flag = raw as? Bool {
            return flag
        }
        if let number = raw as? NSNumber {
            return number.boolValue
        }
        preconditionFailure("not a boolean: \(String(describing: raw))")
    }

    /// A number, written as one or, for 64-bit values, as a string.
    var int64: Int64 {
        if let text = raw as? String, let number = Int64(text) {
            return number
        }
        if let number = raw as? Int {
            return Int64(number)
        }
        if let number = raw as? NSNumber {
            return number.int64Value
        }
        preconditionFailure("not an integer: \(String(describing: raw))")
    }

    var uint64: UInt64 {
        if let text = raw as? String, let number = UInt64(text) {
            return number
        }
        if let number = raw as? Int, number >= 0 {
            return UInt64(number)
        }
        if let number = raw as? NSNumber {
            return number.uint64Value
        }
        preconditionFailure("not an unsigned integer: \(String(describing: raw))")
    }

    var int: Int {
        return Int(int64)
    }

    var array: [J] {
        guard let items = raw as? [Any] else {
            preconditionFailure("not an array: \(String(describing: raw))")
        }
        return items.map { J(raw: $0) }
    }

    var strings: [String] {
        return array.map { $0.string }
    }

    var keys: [String] {
        guard let object = raw as? [String: Any] else {
            preconditionFailure("not an object: \(String(describing: raw))")
        }
        return Array(object.keys)
    }
}

func loadFixtures() -> J {
    let url = repository.appendingPathComponent("protocol/fixtures/vectors.json")
    guard let data = try? Data(contentsOf: url) else {
        preconditionFailure("cannot read \(url.path)")
    }
    guard let parsed = try? JSONSerialization.jsonObject(with: data, options: []) else {
        preconditionFailure("\(url.path) is not JSON")
    }
    return J(raw: parsed)
}

let fixtures: J = loadFixtures()

/// The vectors by name.
let vectors: [String: J] = {
    var out: [String: J] = [:]
    for vector in fixtures["vectors"].array {
        out[vector["name"].string] = vector
    }
    return out
}()

func bytes(hex: String) -> [UInt8] {
    let digits = Array(hex.utf8)
    var out: [UInt8] = []
    var i = 0
    while i + 1 < digits.count {
        let pair = String(decoding: digits[i..<(i + 2)], as: UTF8.self)
        guard let byte = UInt8(pair, radix: 16) else {
            preconditionFailure("not hex: \(hex)")
        }
        out.append(byte)
        i += 2
    }
    return out
}

func hex(_ bytes: [UInt8]) -> String {
    return bytes.map { byte -> String in
        let text = String(byte, radix: 16)
        return byte < 16 ? "0" + text : text
    }.joined()
}

/// `is_distinct_from` as Swift spells it: `isDistinctFrom`.
func camel(_ name: String) -> String {
    var out = ""
    var upper = false
    for c in name {
        if c == "_" {
            upper = true
        } else if upper {
            out += c.uppercased()
            upper = false
        } else {
            out.append(c)
        }
    }
    return out
}

/// The case of an enum this client spells as `name` is spelt in the
/// fixture, in snake case or, for error codes, in upper camel case.
func named<E: CaseIterable>(_ type: E.Type, _ name: String) -> E {
    var wanted = camel(name)
    if let first = wanted.first {
        wanted = first.lowercased() + wanted.dropFirst()
    }
    for item in E.allCases where String(describing: item) == wanted {
        return item
    }
    preconditionFailure("\(E.self) has no \(name)")
}

func floatFrom(bits: String) -> Double {
    guard let pattern = UInt64(bits, radix: 16) else {
        preconditionFailure("not the bits of a float: \(bits)")
    }
    return Double(bitPattern: pattern)
}

// MARK: - Values and types

func valueFrom(_ d: J) -> Value {
    switch d["kind"].string {
    case "null":
        return .null
    case "bool":
        return .bool(d["value"].bool)
    case "int":
        return .int(d["value"].int64)
    case "float":
        return .float(floatFrom(bits: d["bits"].string))
    case "decimal":
        do {
            return .decimal(try DecimalValue("\(d["mantissa"].string)E-\(d["scale"].int)"))
        } catch {
            preconditionFailure("a decimal this client cannot hold: \(error)")
        }
    case "text":
        return .text(d["value"].string)
    case "bytes":
        return .bytes(bytes(hex: d["hex"].string))
    case "uuid":
        return .uuid(uuidFrom(bytes(hex: d["hex"].string)))
    case "timestamp":
        return .timestamp(Timestamp(micros: d["micros"].int64))
    case "date":
        return .date(CalendarDate(days: Int32(d["days"].int64)))
    case "json":
        do {
            return .json(try JSON.parse(d["text"].string))
        } catch {
            preconditionFailure("JSON this client cannot read: \(error)")
        }
    case "list":
        return .list(d["items"].array.map(valueFrom))
    default:
        preconditionFailure("a value of kind \(d["kind"].string)")
    }
}

func typeFrom(_ d: J) -> DataType {
    switch d["kind"].string {
    case "bool": return .bool
    case "int": return .int
    case "float": return .float
    case "text": return .text
    case "bytes": return .bytes
    case "uuid": return .uuid
    case "timestamp": return .timestamp
    case "date": return .date
    case "json": return .json
    case "list": return .list(typeFrom(d["of"]))
    case "decimal":
        if d["precision"].isNull {
            return .decimal
        }
        return .numeric(precision: UInt8(d["precision"].int), scale: UInt8(d["scale"].int))
    default:
        preconditionFailure("a type of kind \(d["kind"].string)")
    }
}

// MARK: - Expressions

func optExprFrom(_ d: J) -> ExprNode? {
    return d.isNull ? nil : exprFrom(d)
}

func exprsFrom(_ d: J) -> [ExprNode] {
    return d.array.map(exprFrom)
}

func exprFrom(_ d: J) -> ExprNode {
    switch d["kind"].string {
    case "value":
        return .lit(valueFrom(d["value"]))
    case "column":
        return .column(table: d["table"].optString, name: d["name"].string)
    case "excluded":
        return .excluded(d["name"].string)
    case "old":
        return .old(d["name"].string)
    case "depth":
        return .depth
    case "rank":
        return .rank
    case "not":
        return .not(exprFrom(d["expr"]))
    case "and":
        return .and(exprsFrom(d["parts"]))
    case "or":
        return .or(exprsFrom(d["parts"]))
    case "cmp":
        return .cmp(named(CmpOp.self, d["op"].string), exprFrom(d["left"]), exprFrom(d["right"]))
    case "is_null":
        return .isNull(exprFrom(d["expr"]), negated: d["negated"].bool)
    case "in":
        return .inList(exprFrom(d["expr"]), list: exprFrom(d["list"]), negated: d["negated"].bool)
    case "like":
        return .like(exprFrom(d["expr"]), pattern: exprFrom(d["pattern"]), caseInsensitive: d["case_insensitive"].bool, negated: d["negated"].bool)
    case "arith":
        return .arith(named(ArithOp.self, d["op"].string), exprFrom(d["left"]), exprFrom(d["right"]))
    case "neg":
        return .neg(exprFrom(d["expr"]))
    case "call":
        return .call(named(Func.self, d["func"].string), exprsFrom(d["args"]))
    case "case":
        let branches = d["branches"].array.map { CaseBranch(exprFrom($0["when"]), exprFrom($0["then"])) }
        return .caseWhen(branches, otherwise: optExprFrom(d["otherwise"]))
    case "cast":
        return .cast(exprFrom(d["expr"]), to: typeFrom(d["to"]), lenient: d["lenient"].bool)
    case "list":
        return .listOf(exprsFrom(d["items"]))
    case "agg":
        return .agg(named(AggFunc.self, d["func"].string), arg: optExprFrom(d["arg"]), filter: optExprFrom(d["filter"]), distinct: d["distinct"].bool)
    case "subquery":
        return .subquery(named(SubqueryKind.self, d["subquery"].string), queryFrom(d["query"]))
    default:
        preconditionFailure("an expression of kind \(d["kind"].string)")
    }
}

// MARK: - Queries and writes

func selectFrom(_ d: J) -> Select {
    return Select(d["name"].string, exprFrom(d["expr"]))
}

func boundFrom(_ d: J) -> BoundSpec {
    switch d["kind"].string {
    case "unbounded":
        return .unbounded
    case "included":
        return .included(exprsFrom(d["values"]))
    case "excluded":
        return .excluded(exprsFrom(d["values"]))
    default:
        preconditionFailure("a bound of kind \(d["kind"].string)")
    }
}

func rangesFrom(_ d: J) -> [KeyRangeSpec] {
    return d.array.map { KeyRangeSpec(lower: boundFrom($0["lower"]), upper: boundFrom($0["upper"]), nulls: $0["nulls"].bool) }
}

func accessFrom(_ d: J) -> Access {
    switch d["kind"].string {
    case "primary":
        return .primary(ranges: rangesFrom(d["ranges"]), reverse: d["reverse"].bool)
    case "index":
        return .index(d["index"].string, ranges: rangesFrom(d["ranges"]), reverse: d["reverse"].bool)
    case "walk":
        return .walk(WalkSpec(
            start: d["start"].array.map(exprsFrom),
            parent: d["parent"].string,
            direction: named(Direction.self, d["direction"].string),
            index: d["index"].optString,
            prune: optExprFrom(d["prune"]),
            stop: optExprFrom(d["stop"]),
            maxDepth: UInt32(d["max_depth"].int64)
        ))
    case "search":
        return .search(SearchSpec(index: d["index"].string, prefix: exprsFrom(d["prefix"]), query: exprFrom(d["query"]), matchPrefix: d["match_prefix"].bool))
    default:
        preconditionFailure("access of kind \(d["kind"].string)")
    }
}

func queryFrom(_ d: J) -> QuerySpec {
    let joins: [JoinSpec] = d["joins"].array.map { (j: J) -> JoinSpec in
        return JoinSpec(named(JoinKind.self, j["kind"].string), queryFrom(j["query"]))
    }
    let unnest: Select? = d["unnest"].isNull ? nil : selectFrom(d["unnest"])
    let orderBy: [OrderSpec] = d["order_by"].array.map { (o: J) -> OrderSpec in
        let nullsLast: Bool? = o["nulls_last"].isNull ? nil : o["nulls_last"].bool
        return OrderSpec(exprFrom(o["expr"]), desc: o["desc"].bool, nullsLast: nullsLast)
    }
    let limit: UInt64? = d["limit"].isNull ? nil : d["limit"].uint64
    let select: [Select] = d["select"].array.map(selectFrom)
    return QuerySpec(
        table: d["table"].string,
        alias: d["alias"].optString,
        access: accessFrom(d["access"]),
        joins: joins,
        unnest: unnest,
        filter: optExprFrom(d["filter"]),
        groupBy: exprsFrom(d["group_by"]),
        having: optExprFrom(d["having"]),
        orderBy: orderBy,
        offset: d["offset"].uint64,
        limit: limit,
        select: select,
        distinct: d["distinct"].bool,
        withTotal: d["with_total"].bool
    )
}

func assignsFrom(_ d: J) -> [Assign] {
    return d.array.map { Assign($0["column"].string, exprFrom($0["value"])) }
}

func insertFrom(_ d: J) -> InsertSpec {
    let source: InsertSource
    if d["source"]["kind"].string == "values" {
        source = .rows(d["source"]["rows"].array.map(exprsFrom))
    } else {
        source = .query(queryFrom(d["source"]["query"]))
    }
    let conflict = d["on_conflict"]
    let onConflict: OnConflictSpec
    switch conflict["kind"].string {
    case "error":
        onConflict = .fail
    case "do_nothing":
        onConflict = .doNothing(target: conflict["target"].optString)
    case "do_update":
        onConflict = .update(target: conflict["target"].string, set: assignsFrom(conflict["set"]), filter: optExprFrom(conflict["filter"]))
    default:
        preconditionFailure("a conflict action of kind \(conflict["kind"].string)")
    }
    return InsertSpec(table: d["table"].string, columns: d["columns"].strings, source: source, onConflict: onConflict, returning: d["returning"].array.map(selectFrom))
}

func updateFrom(_ d: J) -> UpdateSpec {
    return UpdateSpec(rows: queryFrom(d["rows"]), set: assignsFrom(d["set"]), returning: d["returning"].array.map(selectFrom))
}

func deleteFrom(_ d: J) -> DeleteSpec {
    return DeleteSpec(rows: queryFrom(d["rows"]), returning: d["returning"].array.map(selectFrom))
}

// MARK: - Schema

func columnFrom(_ d: J) -> ColumnSpec {
    return ColumnSpec(
        name: d["name"].string,
        type: typeFrom(d["type"]),
        nullable: d["nullable"].bool,
        defaultValue: optExprFrom(d["default"]),
        autoIncrement: d["auto_increment"].bool,
        keepStart: UInt32(d["keep_start"].int64)
    )
}

func indexFrom(_ d: J) -> IndexSpec {
    let kind = d["index"]
    let indexKind: IndexKind
    switch kind["kind"].string {
    case "full_text":
        let fields = kind["fields"].array.map { TextField(exprFrom($0["expr"]), weight: floatFrom(bits: $0["weight_bits"].string)) }
        indexKind = .fullText(named(TextConfig.self, kind["config"].string), fields: fields)
    case "summary":
        let totals = kind["totals"].array.map { SummaryTotal($0["name"].string, exprFrom($0["expr"])) }
        indexKind = .summary(names: kind["names"].strings, totals: totals)
    case "ordered":
        indexKind = .ordered
    default:
        preconditionFailure("an index of kind \(kind["kind"].string)")
    }
    let keys: [IndexKey] = d["keys"].array.map { (k: J) -> IndexKey in
        return IndexKey(exprFrom(k["expr"]), desc: k["desc"].bool, each: k["each"].bool)
    }
    return IndexSpec(
        name: d["name"].string,
        keys: keys,
        unique: d["unique"].bool,
        filter: optExprFrom(d["filter"]),
        kind: indexKind
    )
}

func tableFrom(_ d: J) -> TableSpec {
    let foreignKeys: [ForeignKey] = d["foreign_keys"].array.map { (f: J) -> ForeignKey in
        return ForeignKey(name: f["name"].string, columns: f["columns"].strings, refTable: f["ref_table"].string, refColumns: f["ref_columns"].strings, onDelete: named(OnDelete.self, f["on_delete"].string))
    }
    let checks: [Check] = d["checks"].array.map { (c: J) -> Check in
        return Check(name: c["name"].string, expr: exprFrom(c["expr"]))
    }
    return TableSpec(
        name: d["name"].string,
        columns: d["columns"].array.map(columnFrom),
        primaryKey: d["primary_key"].strings,
        indexes: d["indexes"].array.map(indexFrom),
        foreignKeys: foreignKeys,
        checks: checks,
        volatile: d["volatile"].bool
    )
}

// MARK: - Messages

func requestFrom(_ d: J) -> Request {
    switch d["kind"].string {
    case "hello":
        return .hello(version: UInt32(d["version"].int64), database: d["database"].string, password: d["password"].string, client: d["client"].string)
    case "ping":
        return .ping
    case "begin":
        return .begin(named(TxnKind.self, d["txn"].string), lockWaitMs: d["lock_wait_ms"].uint64)
    case "commit":
        return .commit
    case "rollback":
        return .rollback
    case "savepoint":
        return .savepoint(d["name"].string)
    case "rollback_to":
        return .rollbackTo(d["name"].string)
    case "release":
        return .release(d["name"].string)
    case "query":
        return .query(queryFrom(d["query"]))
    case "insert":
        return .insert(insertFrom(d["insert"]))
    case "update":
        return .update(updateFrom(d["update"]))
    case "delete":
        return .delete(deleteFrom(d["delete"]))
    case "describe":
        return .describe
    case "lock":
        return .lock(d["name"].string, waitMs: d["wait_ms"].uint64)
    case "unlock":
        return .unlock(d["name"].string)
    case "now":
        return .now
    case "ddl":
        return .ddl(ddlFrom(d["ddl"]))
    case "admin":
        return .admin(adminFrom(d["admin"]))
    case "batch":
        return .batch(d["items"].array.map { BatchItemSpec(statement: requestFrom($0["statement"]), expect: $0["expect"].isNull ? nil : $0["expect"].uint64) })
    case "moment":
        return .shard(.moment(requestFrom(d["request"])))
    default:
        preconditionFailure("a request of kind \(d["kind"].string)")
    }
}

func ddlFrom(_ d: J) -> DdlRequest {
    switch d["kind"].string {
    case "create_table":
        return .createTable(tableFrom(d["def"]), ifNotExists: d["if_not_exists"].bool)
    case "drop_table":
        return .dropTable(d["name"].string, ifExists: d["if_exists"].bool)
    case "add_column":
        return .addColumn(d["table"].string, columnFrom(d["column"]), ifNotExists: d["if_not_exists"].bool)
    case "drop_column":
        return .dropColumn(d["table"].string, d["column"].string, ifExists: d["if_exists"].bool)
    case "create_index":
        return .createIndex(d["table"].string, indexFrom(d["index"]), ifNotExists: d["if_not_exists"].bool)
    case "drop_index":
        return .dropIndex(d["table"].string, d["index"].string, ifExists: d["if_exists"].bool)
    default:
        preconditionFailure("a schema change of kind \(d["kind"].string)")
    }
}

func adminFrom(_ d: J) -> AdminRequest {
    switch d["kind"].string {
    case "create_database":
        return .createDatabase(d["name"].string, password: d["password"].string, ifNotExists: d["if_not_exists"].bool)
    case "drop_database":
        return .dropDatabase(d["name"].string, ifExists: d["if_exists"].bool)
    case "set_password":
        return .setPassword(d["name"].string, password: d["password"].string)
    case "dump":
        return .dump(d["databases"].strings)
    case "restore_begin":
        return .restoreBegin(replace: d["replace"].bool)
    case "restore_chunk":
        return .restoreChunk(bytes(hex: d["hex"].string))
    case "list_databases":
        return .listDatabases
    case "checkpoint":
        return .checkpoint
    case "check":
        return .check
    case "stats":
        return .stats
    case "restore_end":
        return .restoreEnd
    default:
        preconditionFailure("an admin request of kind \(d["kind"].string)")
    }
}

func responseFrom(_ d: J) -> Response {
    switch d["kind"].string {
    case "ok":
        return .ok
    case "hello":
        return .hello(version: UInt32(d["version"].int64), server: d["server"].string)
    case "rows":
        let values: [[Value]] = d["rows"].array.map { (row: J) -> [Value] in
            return row.array.map(valueFrom)
        }
        let total: UInt64? = d["total"].isNull ? nil : d["total"].uint64
        let rows = RowSet(columns: d["columns"].strings, rows: values, affected: d["affected"].uint64, total: total)
        return .rows(rows, more: d["more"].bool)
    case "tables":
        return .tables(d["tables"].array.map(tableFrom))
    case "flag":
        return .flag(d["value"].bool)
    case "time":
        return .time(d["micros"].int64)
    case "names":
        return .names(d["names"].strings)
    case "text":
        return .text(d["text"].string)
    case "chunk":
        return .chunk(bytes(hex: d["hex"].string))
    case "error":
        return .error(DbError(ErrorCode.fromWire(UInt8(d["code"].int64)), d["message"].string, constraint: d["constraint"].optString, table: d["table"].optString))
    default:
        preconditionFailure("a response of kind \(d["kind"].string)")
    }
}

/// Whether two values are the same as the wire carries them: a decimal's
/// scale counts, where `==` compares numbers.
func sameOnTheWire(_ a: Value, _ b: Value) -> Bool {
    switch (a, b) {
    case (.decimal(let x), .decimal(let y)):
        return x.mantissa == y.mantissa && x.scale == y.scale
    case (.list(let xs), .list(let ys)):
        return xs.count == ys.count && zip(xs, ys).allSatisfy { sameOnTheWire($0.0, $0.1) }
    default:
        return a == b
    }
}
