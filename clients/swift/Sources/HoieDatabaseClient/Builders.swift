// The vocabulary requests are written in: `Query.table("mails")`,
// `col("date").desc()`, `Insert.into("users").set("name", "ann")`.
//
// It follows the Rust client's, name for name in Swift's camel case.
// Where Swift has a name already, the builder takes another: `allOf`,
// `anyOf`, `minOf`, `maxOf`, `caseWhen`, `KeyRange.isNotDistinctFrom`.
//
// Every builder is a value: a method returns a new one, so a query kept
// in a variable can be narrowed twice without the two getting in each
// other's way. `.spec` (`.node` for an expression) is the plain data the
// wire carries.

import Foundation

/// The name of a table's primary key where an index name is asked for: as
/// an upsert's conflict target, or in a unique violation.
public let PRIMARY = "primary"

/// In a `returning`: every column of the row, under its own name.
public let ALL = "*"

private func nodes(_ values: [any Expressible]) -> [ExprNode] {
    return values.map { $0.exprNode }
}

// MARK: - Expressions

/// An expression: what a filter tests, what an update assigns, what a
/// query returns. NULL behaves as in SQL.
public struct Expr: Expressible, Equatable {
    public let node: ExprNode

    public init(_ node: ExprNode) {
        self.node = node
    }

    public var exprNode: ExprNode {
        return node
    }

    // Comparisons

    private func cmp(_ op: CmpOp, _ other: any Expressible) -> Expr {
        return Expr(.cmp(op, node, other.exprNode))
    }

    public func eq(_ other: any Expressible) -> Expr {
        return cmp(.eq, other)
    }

    public func ne(_ other: any Expressible) -> Expr {
        return cmp(.ne, other)
    }

    public func lt(_ other: any Expressible) -> Expr {
        return cmp(.lt, other)
    }

    public func le(_ other: any Expressible) -> Expr {
        return cmp(.le, other)
    }

    public func gt(_ other: any Expressible) -> Expr {
        return cmp(.gt, other)
    }

    public func ge(_ other: any Expressible) -> Expr {
        return cmp(.ge, other)
    }

    /// Not equal, counting NULL as a value. Never NULL.
    public func isDistinctFrom(_ other: any Expressible) -> Expr {
        return cmp(.isDistinctFrom, other)
    }

    /// Equal, counting NULL as a value. Never NULL.
    public func isNotDistinctFrom(_ other: any Expressible) -> Expr {
        return cmp(.isNotDistinctFrom, other)
    }

    public func isNull() -> Expr {
        return Expr(.isNull(node, negated: false))
    }

    public func isNotNull() -> Expr {
        return Expr(.isNull(node, negated: true))
    }

    /// True unless the value is true: NULL counts as false.
    public func isNotTrue() -> Expr {
        return isDistinctFrom(true)
    }

    public func and(_ other: any Expressible) -> Expr {
        if case .and(let parts) = node {
            return Expr(.and(parts + [other.exprNode]))
        }
        return Expr(.and([node, other.exprNode]))
    }

    public func or(_ other: any Expressible) -> Expr {
        if case .or(let parts) = node {
            return Expr(.or(parts + [other.exprNode]))
        }
        return Expr(.or([node, other.exprNode]))
    }

    public func not() -> Expr {
        return Expr(.not(node))
    }

    /// `low <= self AND self <= high`.
    public func between(_ low: any Expressible, _ high: any Expressible) -> Expr {
        return Expr(.and([ge(low).node, le(high).node]))
    }

    /// Whether the value equals an item of the list: an array, a list
    /// column, or `listOf(query)`.
    public func inList(_ items: any Expressible) -> Expr {
        return Expr(.inList(node, list: items.exprNode, negated: false))
    }

    public func notInList(_ items: any Expressible) -> Expr {
        return Expr(.inList(node, list: items.exprNode, negated: true))
    }

    /// SQL `LIKE`: `%` matches any run of characters, `_` any one, and a
    /// backslash makes the next character literal.
    public func like(_ pattern: any Expressible) -> Expr {
        return Expr(.like(node, pattern: pattern.exprNode, caseInsensitive: false, negated: false))
    }

    public func notLike(_ pattern: any Expressible) -> Expr {
        return Expr(.like(node, pattern: pattern.exprNode, caseInsensitive: false, negated: true))
    }

    /// `LIKE` without regard to case.
    public func ilike(_ pattern: any Expressible) -> Expr {
        return Expr(.like(node, pattern: pattern.exprNode, caseInsensitive: true, negated: false))
    }

    // Arithmetic

    private func arith(_ op: ArithOp, _ other: any Expressible) -> Expr {
        return Expr(.arith(op, node, other.exprNode))
    }

    public func add(_ other: any Expressible) -> Expr {
        return arith(.add, other)
    }

    public func sub(_ other: any Expressible) -> Expr {
        return arith(.sub, other)
    }

    public func mul(_ other: any Expressible) -> Expr {
        return arith(.mul, other)
    }

    public func div(_ other: any Expressible) -> Expr {
        return arith(.div, other)
    }

    public func mod(_ other: any Expressible) -> Expr {
        return arith(.mod, other)
    }

    public func neg() -> Expr {
        return Expr(.neg(node))
    }

    // Conversions and functions

    public func cast(_ to: DataType) -> Expr {
        return Expr(.cast(node, to: to, lenient: false))
    }

    /// Converts, giving NULL where `cast` would fail.
    public func tryCast(_ to: DataType) -> Expr {
        return Expr(.cast(node, to: to, lenient: true))
    }

    private func call(_ fn: Func, _ others: [any Expressible] = []) -> Expr {
        return Expr(.call(fn, [node] + nodes(others)))
    }

    public func lower() -> Expr {
        return call(.lower)
    }

    public func upper() -> Expr {
        return call(.upper)
    }

    /// Length in characters.
    public func length() -> Expr {
        return call(.length)
    }

    /// Length in bytes. Does not load a large value.
    public func octetLength() -> Expr {
        return call(.octetLength)
    }

    public func trim() -> Expr {
        return call(.trim)
    }

    /// The first `chars` characters.
    public func left(_ chars: any Expressible) -> Expr {
        return call(.left, [chars])
    }

    /// Counting characters from 1.
    public func substr(_ start: any Expressible, _ length: any Expressible) -> Expr {
        return call(.substr, [start, length])
    }

    /// Counting bytes from 1; gives bytes.
    public func substrBytes(_ start: any Expressible, _ length: any Expressible) -> Expr {
        return call(.substrBytes, [start, length])
    }

    public func strpos(_ needle: any Expressible) -> Expr {
        return call(.strpos, [needle])
    }

    /// This value, or `fallback` where it is NULL.
    public func orElse(_ fallback: any Expressible) -> Expr {
        return call(.coalesce, [fallback])
    }

    /// A member of a JSON value: `col("detail").json(["device", "name"])`.
    public func json(_ path: [any Expressible]) -> Expr {
        return call(.jsonGet, path)
    }

    /// The same member as text.
    public func jsonText(_ path: [any Expressible]) -> Expr {
        return call(.jsonGetText, path)
    }

    public func jsonContains(_ other: any Expressible) -> Expr {
        return call(.jsonContains, [other])
    }

    public func jsonHasKey(_ key: any Expressible) -> Expr {
        return call(.jsonHasKey, [key])
    }

    public func jsonHasAny(_ keys: any Expressible) -> Expr {
        return call(.jsonHasAny, [keys])
    }

    public func jsonHasAll(_ keys: any Expressible) -> Expr {
        return call(.jsonHasAll, [keys])
    }

    public func jsonMerge(_ other: any Expressible) -> Expr {
        return call(.jsonMerge, [other])
    }

    public func jsonLen() -> Expr {
        return call(.jsonLen)
    }

    public func jsonPluck(_ key: String) -> Expr {
        return call(.jsonPluck, [key])
    }

    /// A JSON array's items as a list of text.
    public func jsonTexts() -> Expr {
        return call(.jsonTexts)
    }

    public func listOverlaps(_ other: any Expressible) -> Expr {
        return call(.listOverlaps, [other])
    }

    public func listConcat(_ other: any Expressible) -> Expr {
        return call(.listConcat, [other])
    }

    // Aggregates

    /// An aggregate over only the rows where the condition is true. Not
    /// an aggregate: the expression as it is.
    public func filter(_ condition: any Expressible) -> Expr {
        if case .agg(let fn, let arg, _, let distinct) = node {
            return Expr(.agg(fn, arg: arg, filter: condition.exprNode, distinct: distinct))
        }
        return self
    }

    /// An aggregate over each distinct value once.
    public func distinct() -> Expr {
        if case .agg(let fn, let arg, let filter, _) = node {
            return Expr(.agg(fn, arg: arg, filter: filter, distinct: true))
        }
        return self
    }

    // Ordering

    /// For `orderBy`: this expression, descending.
    public func desc() -> Order {
        return Order(OrderSpec(node, desc: true, nullsLast: nil))
    }

    public func asc() -> Order {
        return Order(OrderSpec(node, desc: false, nullsLast: nil))
    }

    // Operators: `+ - * / %` are `add`, `sub`, `mul`, `div` and `mod`;
    // prefix `-` is `neg` and `!` is `not`.

    public static func + (lhs: Expr, rhs: Expr) -> Expr {
        return lhs.add(rhs)
    }

    public static func + <T: Expressible>(lhs: Expr, rhs: T) -> Expr {
        return lhs.add(rhs)
    }

    public static func + <T: Expressible>(lhs: T, rhs: Expr) -> Expr {
        return Expr(.arith(.add, lhs.exprNode, rhs.node))
    }

    public static func - (lhs: Expr, rhs: Expr) -> Expr {
        return lhs.sub(rhs)
    }

    public static func - <T: Expressible>(lhs: Expr, rhs: T) -> Expr {
        return lhs.sub(rhs)
    }

    public static func - <T: Expressible>(lhs: T, rhs: Expr) -> Expr {
        return Expr(.arith(.sub, lhs.exprNode, rhs.node))
    }

    public static func * (lhs: Expr, rhs: Expr) -> Expr {
        return lhs.mul(rhs)
    }

    public static func * <T: Expressible>(lhs: Expr, rhs: T) -> Expr {
        return lhs.mul(rhs)
    }

    public static func * <T: Expressible>(lhs: T, rhs: Expr) -> Expr {
        return Expr(.arith(.mul, lhs.exprNode, rhs.node))
    }

    public static func / (lhs: Expr, rhs: Expr) -> Expr {
        return lhs.div(rhs)
    }

    public static func / <T: Expressible>(lhs: Expr, rhs: T) -> Expr {
        return lhs.div(rhs)
    }

    public static func / <T: Expressible>(lhs: T, rhs: Expr) -> Expr {
        return Expr(.arith(.div, lhs.exprNode, rhs.node))
    }

    public static func % (lhs: Expr, rhs: Expr) -> Expr {
        return lhs.mod(rhs)
    }

    public static func % <T: Expressible>(lhs: Expr, rhs: T) -> Expr {
        return lhs.mod(rhs)
    }

    public static func % <T: Expressible>(lhs: T, rhs: Expr) -> Expr {
        return Expr(.arith(.mod, lhs.exprNode, rhs.node))
    }

    public static prefix func - (operand: Expr) -> Expr {
        return operand.neg()
    }

    public static prefix func ! (operand: Expr) -> Expr {
        return operand.not()
    }
}

/// One key of an `orderBy`.
public struct Order: Equatable {
    public let spec: OrderSpec

    public init(_ spec: OrderSpec) {
        self.spec = spec
    }

    public func nullsLast() -> Order {
        return Order(OrderSpec(spec.expr, desc: spec.desc, nullsLast: true))
    }

    public func nullsFirst() -> Order {
        return Order(OrderSpec(spec.expr, desc: spec.desc, nullsLast: false))
    }
}

// MARK: - Free functions

/// A column: `col("name")`, or `col("m.name")` for the table named `m`.
public func col(_ name: String) -> Expr {
    if let dot = name.firstIndex(of: ".") {
        let table = String(name[..<dot])
        let column = String(name[name.index(after: dot)...])
        return Expr(.column(table: table, name: column))
    }
    return Expr(.column(table: nil, name: name))
}

/// A constant.
public func val(_ value: any ValueConvertible) -> Expr {
    return Expr(.lit(value.databaseValue))
}

public func null() -> Expr {
    return Expr(.lit(.null))
}

/// The server's clock when the transaction began, or for a statement
/// outside one, when the statement began.
public func now() -> Expr {
    return Expr(.call(.now, []))
}

/// In an upsert's update: the value the insert proposed for a column.
public func excluded(_ column: String) -> Expr {
    return Expr(.excluded(column))
}

/// In an update's `returning`: a column as it was before the update.
public func old(_ column: String) -> Expr {
    return Expr(.old(column))
}

/// In a tree walk: how many steps from a start row.
public func depth() -> Expr {
    return Expr(.depth)
}

/// In a full-text search: how well the row matches.
public func rank() -> Expr {
    return Expr(.rank)
}

/// In a prepared statement: the `n`th value it is run with, counting from
/// 0. The statement is then sent once and run many times with different
/// values, as SQL's `$1` is. See `Prepared`.
public func param(_ n: UInt32) -> Expr {
    return Expr(.param(n))
}

public func call(_ fn: Func, _ args: [any Expressible] = []) -> Expr {
    return Expr(.call(fn, nodes(args)))
}

/// True when every part is. An empty list is true.
public func allOf(_ parts: [any Expressible]) -> Expr {
    return Expr(.and(nodes(parts)))
}

/// True when any part is. An empty list is false.
public func anyOf(_ parts: [any Expressible]) -> Expr {
    return Expr(.or(nodes(parts)))
}

public func coalesce(_ args: [any Expressible]) -> Expr {
    return call(.coalesce, args)
}

public func least(_ args: [any Expressible]) -> Expr {
    return call(.least, args)
}

public func greatest(_ args: [any Expressible]) -> Expr {
    return call(.greatest, args)
}

public func concat(_ args: [any Expressible]) -> Expr {
    return call(.concat, args)
}

/// A list of expressions' values:
/// `list([col("date"), col("id")]).lt(list([d, id]))` is SQL's
/// `(date, id) < ($1, $2)`.
public func list(_ items: [any Expressible]) -> Expr {
    return Expr(.listOf(nodes(items)))
}

/// `CASE WHEN condition THEN value ... ELSE otherwise END`. Without
/// `otherwise`, NULL where no branch holds.
public func caseWhen(_ branches: [(any Expressible, any Expressible)], otherwise: (any Expressible)? = nil) -> Expr {
    let pairs = branches.map { CaseBranch($0.0.exprNode, $0.1.exprNode) }
    return Expr(.caseWhen(pairs, otherwise: otherwise?.exprNode))
}

/// `then` if the condition is true, else `otherwise`.
public func when(_ condition: any Expressible, _ then: any Expressible, _ otherwise: any Expressible) -> Expr {
    return Expr(.caseWhen([CaseBranch(condition.exprNode, then.exprNode)], otherwise: otherwise.exprNode))
}

/// The count of rows.
public func count() -> Expr {
    return Expr(.agg(.count, arg: nil, filter: nil, distinct: false))
}

private func agg(_ fn: AggFunc, _ arg: any Expressible) -> Expr {
    return Expr(.agg(fn, arg: arg.exprNode, filter: nil, distinct: false))
}

public func sum(_ arg: any Expressible) -> Expr {
    return agg(.sum, arg)
}

public func minOf(_ arg: any Expressible) -> Expr {
    return agg(.min, arg)
}

public func maxOf(_ arg: any Expressible) -> Expr {
    return agg(.max, arg)
}

public func avg(_ arg: any Expressible) -> Expr {
    return agg(.avg, arg)
}

/// The values as a list, in the order the rows were read.
public func collect(_ arg: any Expressible) -> Expr {
    return agg(.collect, arg)
}

/// The first column of a query's first row, or NULL.
public func scalar(_ query: Query) -> Expr {
    return Expr(.subquery(.scalar, query.spec))
}

/// Whether a query has any row.
public func exists(_ query: Query) -> Expr {
    return Expr(.subquery(.exists, query.spec))
}

/// The first column of each of a query's rows, as a list.
public func listOf(_ query: Query) -> Expr {
    return Expr(.subquery(.list, query.spec))
}

/// A span of time in microseconds, to add to a timestamp:
/// `now() + seconds(60)`. One beyond 64 bits of microseconds is refused.
public func seconds(_ n: Int) throws -> Expr {
    let micros = Int64(n).multipliedReportingOverflow(by: 1_000_000)
    guard !micros.overflow else {
        throw ValueError("\(n) seconds is beyond 64 bits of microseconds")
    }
    return Expr(.lit(.int(micros.partialValue)))
}

/// The same for a fraction of seconds, to the nearest microsecond.
public func seconds(_ n: Double) throws -> Expr {
    let micros = (n * 1_000_000).rounded()
    guard micros >= -9_223_372_036_854_775_808.0 && micros < 9_223_372_036_854_775_808.0 else {
        throw ValueError("\(n) seconds is beyond 64 bits of microseconds")
    }
    return Expr(.lit(.int(Int64(micros))))
}

private func span(_ n: Int, _ unit: Int64, _ what: String) throws -> Expr {
    let micros = Int64(n).multipliedReportingOverflow(by: unit)
    guard !micros.overflow else {
        throw ValueError("\(n) \(what) is beyond 64 bits of microseconds")
    }
    return Expr(.lit(.int(micros.partialValue)))
}

public func minutes(_ n: Int) throws -> Expr {
    return try span(n, 60_000_000, "minutes")
}

public func hours(_ n: Int) throws -> Expr {
    return try span(n, 3_600_000_000, "hours")
}

public func days(_ n: Int) throws -> Expr {
    return try span(n, 86_400_000_000, "days")
}

/// Escapes `%`, `_` and `\` so the text matches only itself in a `like`.
public func likeEscape(_ text: String) -> String {
    var out = ""
    for c in text {
        if c == "%" || c == "_" || c == "\\" {
            out.append("\\")
        }
        out.append(c)
    }
    return out
}

// MARK: - Key ranges

/// One end of a key range: a prefix of the key.
public enum Bound {
    public static let unbounded = BoundSpec.unbounded

    public static func included(_ values: [any Expressible]) -> BoundSpec {
        return .included(nodes(values))
    }

    public static func excluded(_ values: [any Expressible]) -> BoundSpec {
        return .excluded(nodes(values))
    }
}

/// A span of keys. Each bound is a prefix of the key: with an index on
/// `(user_id, date)`, `KeyRange.eq([u])` is every entry of that user.
///
/// A bound that holds a NULL names no key, so the range is empty; to read
/// the rows whose key is NULL, say so with `KeyRange.isNotDistinctFrom`
/// or `.nulls()`.
public struct KeyRange: Equatable {
    public let spec: KeyRangeSpec

    public init(lower: BoundSpec = .unbounded, upper: BoundSpec = .unbounded, nulls: Bool = false) {
        self.spec = KeyRangeSpec(lower: lower, upper: upper, nulls: nulls)
    }

    public static func all() -> KeyRange {
        return KeyRange()
    }

    /// Every key that starts with these values.
    public static func eq(_ prefix: [any Expressible]) -> KeyRange {
        let values = nodes(prefix)
        return KeyRange(lower: .included(values), upper: .included(values))
    }

    /// Like `eq`, but a NULL among the values finds the keys that are NULL
    /// there: SQL's `IS NOT DISTINCT FROM`.
    public static func isNotDistinctFrom(_ prefix: [any Expressible]) -> KeyRange {
        return eq(prefix).nulls()
    }

    /// Keys starting with `prefix`, whose next part lies between the two
    /// bounds.
    public static func within(_ prefix: [any Expressible], _ lower: BoundSpec, _ upper: BoundSpec) -> KeyRange {
        let values = nodes(prefix)
        func extend(_ bound: BoundSpec) -> BoundSpec {
            switch bound {
            case .unbounded:
                return values.isEmpty ? bound : .included(values)
            case .included(let more):
                return .included(values + more)
            case .excluded(let more):
                return .excluded(values + more)
            }
        }
        return KeyRange(lower: extend(lower), upper: extend(upper))
    }

    /// Makes a NULL in a bound stand for the keys that are NULL, instead
    /// of emptying the range.
    public func nulls() -> KeyRange {
        return KeyRange(lower: spec.lower, upper: spec.upper, nulls: true)
    }
}

// MARK: - Queries

private func selectColumns(_ names: [String], short: Bool) -> [Select] {
    return names.map { name in
        var shown = name
        if short, let dot = name.lastIndex(of: ".") {
            shown = String(name[name.index(after: dot)...])
        }
        return Select(shown, col(name).node)
    }
}

private let allColumns = [Select(ALL, .column(table: nil, name: ALL))]

/// A table named by `Query.table` before a way in is chosen.
///
/// Cannot be filtered or executed until an access method is selected
/// (`key`, `keys`, `range`, `index`, `indexRanges`, `ancestors`,
/// `descendants`, `search`, `whole`, or `planned`), preventing accidental
/// unindexed full-table scans at compile time.
public struct TableQuery: Equatable {
    private let table: String
    private let aliasName: String?

    init(_ table: String, alias: String? = nil) {
        self.table = table
        self.aliasName = alias
    }

    public func alias(_ alias: String) -> TableQuery {
        return TableQuery(table, alias: alias)
    }

    private func withAccess(_ access: Access) -> Query {
        return Query(QuerySpec(table: table, alias: aliasName, access: access))
    }

    /// The row with this primary key.
    public func key(_ key: [any Expressible]) -> Query {
        return withAccess(.primary(ranges: [KeyRange.eq(key).spec], reverse: false))
    }

    /// The rows with these primary keys, in the order given.
    public func keys(_ keys: [[any Expressible]]) -> Query {
        let ranges = keys.map { KeyRange.eq($0).spec }
        return withAccess(.primary(ranges: ranges, reverse: false))
    }

    /// Rows whose primary key is in the range.
    public func range(_ keyRange: KeyRange) -> Query {
        return withAccess(.primary(ranges: [keyRange.spec], reverse: false))
    }

    /// Every row, read from the table itself in primary key order,
    /// whatever the filter: the server chooses no other way in. For a
    /// query meant to read the whole table, and for comparing a chosen
    /// way with it.
    public func whole() -> Query {
        return withAccess(.whole)
    }

    /// Leaves the way in to the server, which reads a range of the primary
    /// key or of an index where the filter proves the answer is the same,
    /// and otherwise scans the whole table.
    public func planned() -> Query {
        return withAccess(.primary(ranges: [KeyRange.all().spec], reverse: false))
    }

    /// Rows through an index, in its order.
    public func index(_ index: String, _ keyRange: KeyRange) -> Query {
        return withAccess(.index(index, ranges: [keyRange.spec], reverse: false))
    }

    /// Rows through an index, one range after another: `IN` over a key.
    public func indexRanges(_ index: String, _ ranges: [KeyRange]) -> Query {
        let specs = ranges.map { $0.spec }
        return withAccess(.index(index, ranges: specs, reverse: false))
    }

    /// The rows above the start rows: each one's parent, grandparent, and
    /// so on. `parent` is the column holding the parent's primary key.
    public func ancestors(_ start: [[any Expressible]], parent: String) -> Query {
        let keys = start.map { nodes($0) }
        return withAccess(.walk(WalkSpec(start: keys, parent: parent, direction: .up)))
    }

    /// The rows below the start rows. `index` is an index whose first key
    /// is the `parent` column.
    public func descendants(_ start: [[any Expressible]], parent: String, index: String) -> Query {
        let keys = start.map { nodes($0) }
        return withAccess(.walk(WalkSpec(start: keys, parent: parent, direction: .down, index: index)))
    }

    /// Rows whose indexed text holds every word of `query`.
    public func search(_ index: String, prefix: [any Expressible], query: any Expressible) -> Query {
        let found = SearchSpec(index: index, prefix: nodes(prefix), query: query.exprNode)
        return withAccess(.search(found))
    }
}

/// A read as the client states it. A query names its way in (the primary
/// key, one index, a tree walk or a full-text search) and the range of
/// keys to read; the server reads those rows in key order and applies the
/// rest in a fixed sequence: joins, `each`, filter, grouping, sort,
/// offset and limit, select. A query that says `planned` is given a range
/// by the server where its filter is one, and answers the same either way.
public struct Query: Equatable {
    public private(set) var spec: QuerySpec

    public init(_ spec: QuerySpec) {
        self.spec = spec
    }

    private func with(_ change: (inout QuerySpec) -> Void) -> Query {
        var copy = spec
        change(&copy)
        return Query(copy)
    }

    /// Starts a query against `name`. Choose a way in (`key`, `keys`,
    /// `range`, `index`, `indexRanges`, `ancestors`, `descendants`,
    /// `search`, `whole`, or `planned`) to obtain a `Query`.
    public static func table(_ name: String) -> TableQuery {
        return TableQuery(name)
    }

    /// One row of no table, to compute what needs none.
    public static func row() -> Query {
        return Query(QuerySpec(table: ""))
    }

    public func alias(_ alias: String) -> Query {
        return with { $0.alias = alias }
    }

    /// The row with this primary key.
    public func key(_ key: [any Expressible]) -> Query {
        let range = KeyRange.eq(key).spec
        return with { $0.access = .primary(ranges: [range], reverse: false) }
    }

    /// The rows with these primary keys, in the order given.
    public func keys(_ keys: [[any Expressible]]) -> Query {
        let ranges = keys.map { KeyRange.eq($0).spec }
        return with { $0.access = .primary(ranges: ranges, reverse: false) }
    }

    /// Rows whose primary key is in the range.
    public func range(_ keyRange: KeyRange) -> Query {
        return with { $0.access = .primary(ranges: [keyRange.spec], reverse: false) }
    }

    /// Every row, read from the table itself in primary key order,
    /// whatever the filter: the server chooses no other way in. For a
    /// query meant to read the whole table, and for comparing a chosen
    /// way with it.
    public func whole() -> Query {
        return with { $0.access = .whole }
    }

    /// Rows through an index, in its order.
    public func index(_ index: String, _ keyRange: KeyRange) -> Query {
        return with { $0.access = .index(index, ranges: [keyRange.spec], reverse: false) }
    }

    /// Rows through an index, one range after another: `IN` over a key.
    public func indexRanges(_ index: String, _ ranges: [KeyRange]) -> Query {
        let specs = ranges.map { $0.spec }
        return with { $0.access = .index(index, ranges: specs, reverse: false) }
    }

    /// Reads the chosen range from its far end.
    public func reverse() -> Query {
        switch spec.access {
        case .primary(let ranges, _):
            return with { $0.access = .primary(ranges: ranges, reverse: true) }
        case .index(let index, let ranges, _):
            return with { $0.access = .index(index, ranges: ranges, reverse: true) }
        default:
            return self
        }
    }

    /// The rows above the start rows: each one's parent, grandparent, and
    /// so on. `parent` is the column holding the parent's primary key.
    public func ancestors(_ start: [[any Expressible]], parent: String) -> Query {
        let keys = start.map { nodes($0) }
        return with { $0.access = .walk(WalkSpec(start: keys, parent: parent, direction: .up)) }
    }

    /// The rows below the start rows. `index` is an index whose first key
    /// is the `parent` column.
    public func descendants(_ start: [[any Expressible]], parent: String, index: String) -> Query {
        let keys = start.map { nodes($0) }
        return with { $0.access = .walk(WalkSpec(start: keys, parent: parent, direction: .down, index: index)) }
    }

    private func walk(_ change: (inout WalkSpec) -> Void) -> Query {
        guard case .walk(var spec) = self.spec.access else {
            return self
        }
        change(&spec)
        let changed = spec
        return with { $0.access = .walk(changed) }
    }

    /// In a walk: do not reach rows for which this is false, nor anything
    /// beyond them.
    public func prune(_ keep: any Expressible) -> Query {
        let node = keep.exprNode
        return walk { $0.prune = node }
    }

    /// In a walk: reach rows for which this is true, but go no further.
    public func stopAt(_ condition: any Expressible) -> Query {
        let node = condition.exprNode
        return walk { $0.stop = node }
    }

    public func maxDepth(_ depth: UInt32) -> Query {
        return walk { $0.maxDepth = depth }
    }

    /// Rows whose indexed text holds every word of `query`.
    public func search(_ index: String, prefix: [any Expressible], query: any Expressible) -> Query {
        let found = SearchSpec(index: index, prefix: nodes(prefix), query: query.exprNode)
        return with { $0.access = .search(found) }
    }

    /// In a search: each word of the query also matches longer words that
    /// start with it.
    public func matchPrefix() -> Query {
        guard case .search(var found) = spec.access else {
            return self
        }
        found.matchPrefix = true
        let changed = found
        return with { $0.access = .search(changed) }
    }

    /// Another query, run once per row so far; rows without a match are
    /// dropped.
    public func join(_ query: Query) -> Query {
        return with { $0.joins.append(JoinSpec(.inner, query.spec)) }
    }

    /// The same, keeping rows without a match, with NULLs.
    public func leftJoin(_ query: Query) -> Query {
        return with { $0.joins.append(JoinSpec(.left, query.spec)) }
    }

    /// Sees each row once per distinct item of a list computed from it,
    /// the item readable as the column `name`: SQL's `unnest`.
    public func each(_ name: String, _ items: any Expressible) -> Query {
        let select = Select(name, items.exprNode)
        return with { $0.unnest = select }
    }

    /// Keeps rows for which the condition is true. Called again, both
    /// conditions must hold.
    public func filter(_ condition: any Expressible) -> Query {
        let combined: ExprNode
        if let existing = spec.filter {
            combined = Expr(existing).and(condition).node
        } else {
            combined = condition.exprNode
        }
        return with { $0.filter = combined }
    }

    public func groupBy(_ keys: [any Expressible]) -> Query {
        let more = nodes(keys)
        return with { $0.groupBy += more }
    }

    public func having(_ condition: any Expressible) -> Query {
        let node = condition.exprNode
        return with { $0.having = node }
    }

    public func orderBy(_ order: Order) -> Query {
        return with { $0.orderBy.append(order.spec) }
    }

    /// Ascending, NULLs where the server puts them by default.
    public func orderBy(_ expr: any Expressible) -> Query {
        let spec = OrderSpec(expr.exprNode)
        return with { $0.orderBy.append(spec) }
    }

    public func offset(_ n: UInt64) -> Query {
        return with { $0.offset = n }
    }

    public func limit(_ n: UInt64) -> Query {
        return with { $0.limit = n }
    }

    /// Returns these columns of the table instead of all of them.
    public func columns(_ names: [String]) -> Query {
        let more = selectColumns(names, short: true)
        return with { $0.select += more }
    }

    /// Adds a named expression to what the query returns.
    public func select(_ name: String, _ expr: any Expressible) -> Query {
        let item = Select(name, expr.exprNode)
        return with { $0.select.append(item) }
    }

    public func distinct() -> Query {
        return with { $0.distinct = true }
    }

    /// Also count the rows the query would give without offset and limit.
    public func withTotal() -> Query {
        return with { $0.withTotal = true }
    }
}

// MARK: - Writes

public struct Insert: Equatable {
    public private(set) var spec: InsertSpec

    public init(_ spec: InsertSpec) {
        self.spec = spec
    }

    private func with(_ change: (inout InsertSpec) -> Void) -> Insert {
        var copy = spec
        change(&copy)
        return Insert(copy)
    }

    public static func into(_ table: String) -> Insert {
        return Insert(InsertSpec(table: table))
    }

    /// The columns the rows give values for. The rest take their defaults.
    public func columns(_ names: [String]) -> Insert {
        return with { $0.columns = names }
    }

    /// Adds a row, its values in the order of `columns`.
    public func values(_ row: [any Expressible]) -> Insert {
        let values = nodes(row)
        return with { spec in
            if case .rows(let rows) = spec.source {
                spec.source = .rows(rows + [values])
            } else {
                spec.source = .rows([values])
            }
        }
    }

    /// Sets one column of a single-row insert.
    public func set(_ column: String, _ value: any Expressible) -> Insert {
        let node = value.exprNode
        return with { spec in
            spec.columns.append(column)
            if case .rows(var rows) = spec.source, !rows.isEmpty {
                rows[0].append(node)
                spec.source = .rows(rows)
            } else {
                spec.source = .rows([[node]])
            }
        }
    }

    /// One row per row of the query, its columns in order.
    public func fromQuery(_ query: Query) -> Insert {
        return with { $0.source = .query(query.spec) }
    }

    /// Skips a row that breaks any unique index.
    public func onConflictDoNothing() -> Insert {
        return with { $0.onConflict = .doNothing(target: nil) }
    }

    /// Skips a row that conflicts on the named unique index.
    public func onConflictDoNothingOn(_ index: String) -> Insert {
        return with { $0.onConflict = .doNothing(target: index) }
    }

    /// On a conflict with the named unique index (`PRIMARY` for the
    /// primary key), update the existing row instead.
    public func onConflictUpdate(_ index: String) -> Insert {
        return with { $0.onConflict = .update(target: index, set: [], filter: nil) }
    }

    private func conflictUpdate(_ change: (inout [Assign], inout ExprNode?) -> Void) -> Insert {
        guard case .update(let target, var set, var filter) = spec.onConflict else {
            return self
        }
        change(&set, &filter)
        let changed = OnConflictSpec.update(target: target, set: set, filter: filter)
        return with { $0.onConflict = changed }
    }

    /// In the conflict update: assign a column.
    public func update(_ column: String, _ value: any Expressible) -> Insert {
        let assign = Assign(column, value.exprNode)
        return conflictUpdate { set, _ in set.append(assign) }
    }

    /// In the conflict update: take the proposed values for these columns.
    public func updateExcluded(_ columns: [String]) -> Insert {
        let assigns = columns.map { Assign($0, .excluded($0)) }
        return conflictUpdate { set, _ in set += assigns }
    }

    /// In the conflict update: only update when this holds for the
    /// existing row.
    public func updateWhere(_ condition: any Expressible) -> Insert {
        let node = condition.exprNode
        return conflictUpdate { _, filter in filter = node }
    }

    public func returning(_ columns: [String]) -> Insert {
        let more = selectColumns(columns, short: false)
        return with { $0.returning += more }
    }

    public func returningExpr(_ name: String, _ expr: any Expressible) -> Insert {
        let item = Select(name, expr.exprNode)
        return with { $0.returning.append(item) }
    }

    /// Returns every column of each row, as SQL's `RETURNING *`.
    public func returningAll() -> Insert {
        return with { $0.returning = allColumns }
    }
}

/// A table named by `Update.table` before a way in is chosen.
///
/// Cannot be assigned or executed until an access method is selected
/// (`key`, `keys`, `range`, `index`, `indexRanges`, `whole`, or
/// `planned`).
public struct TableUpdate: Equatable {
    private let table: String
    private let aliasName: String?

    init(_ table: String, alias: String? = nil) {
        self.table = table
        self.aliasName = alias
    }

    public func alias(_ alias: String) -> TableUpdate {
        return TableUpdate(table, alias: alias)
    }

    private func tableQuery() -> TableQuery {
        return TableQuery(table, alias: aliasName)
    }

    public func key(_ key: [any Expressible]) -> Update {
        return Update.rows(tableQuery().key(key))
    }

    public func keys(_ keys: [[any Expressible]]) -> Update {
        return Update.rows(tableQuery().keys(keys))
    }

    public func range(_ keyRange: KeyRange) -> Update {
        return Update.rows(tableQuery().range(keyRange))
    }

    public func index(_ index: String, _ keyRange: KeyRange) -> Update {
        return Update.rows(tableQuery().index(index, keyRange))
    }

    public func indexRanges(_ index: String, _ ranges: [KeyRange]) -> Update {
        return Update.rows(tableQuery().indexRanges(index, ranges))
    }

    public func whole() -> Update {
        return Update.rows(tableQuery().whole())
    }

    public func planned() -> Update {
        return Update.rows(tableQuery().planned())
    }
}

/// Changes the rows a query finds. The query's table is the one updated;
/// its joins only help choose rows and supply values.
public struct Update: Equatable {
    public private(set) var spec: UpdateSpec

    public init(_ spec: UpdateSpec) {
        self.spec = spec
    }

    private func with(_ change: (inout UpdateSpec) -> Void) -> Update {
        var copy = spec
        change(&copy)
        return Update(copy)
    }

    private func narrowed(_ change: (Query) -> Query) -> Update {
        let rows = change(Query(spec.rows)).spec
        return with { $0.rows = rows }
    }

    public static func rows(_ rows: Query) -> Update {
        return Update(UpdateSpec(rows: rows.spec))
    }

    /// Starts an update against `name`. Choose a way in (`key`, `keys`,
    /// `range`, `index`, `indexRanges`, `whole`, or `planned`) to obtain
    /// an `Update`.
    public static func table(_ name: String) -> TableUpdate {
        return TableUpdate(name)
    }

    public func key(_ key: [any Expressible]) -> Update {
        return narrowed { $0.key(key) }
    }

    public func range(_ keyRange: KeyRange) -> Update {
        return narrowed { $0.range(keyRange) }
    }

    public func index(_ index: String, _ keyRange: KeyRange) -> Update {
        return narrowed { $0.index(index, keyRange) }
    }

    public func filter(_ condition: any Expressible) -> Update {
        return narrowed { $0.filter(condition) }
    }

    public func set(_ column: String, _ value: any Expressible) -> Update {
        let assign = Assign(column, value.exprNode)
        return with { $0.set.append(assign) }
    }

    public func returning(_ columns: [String]) -> Update {
        let more = selectColumns(columns, short: true)
        return with { $0.returning += more }
    }

    public func returningExpr(_ name: String, _ expr: any Expressible) -> Update {
        let item = Select(name, expr.exprNode)
        return with { $0.returning.append(item) }
    }

    public func returningAll() -> Update {
        return with { $0.returning = allColumns }
    }
}

/// A table named by `Delete.from` before a way in is chosen.
///
/// Cannot be filtered or executed until an access method is selected
/// (`key`, `keys`, `range`, `index`, `indexRanges`, `whole`, or
/// `planned`).
public struct TableDelete: Equatable {
    private let table: String
    private let aliasName: String?

    init(_ table: String, alias: String? = nil) {
        self.table = table
        self.aliasName = alias
    }

    public func alias(_ alias: String) -> TableDelete {
        return TableDelete(table, alias: alias)
    }

    private func tableQuery() -> TableQuery {
        return TableQuery(table, alias: aliasName)
    }

    public func key(_ key: [any Expressible]) -> Delete {
        return Delete.rows(tableQuery().key(key))
    }

    public func keys(_ keys: [[any Expressible]]) -> Delete {
        return Delete.rows(tableQuery().keys(keys))
    }

    public func range(_ keyRange: KeyRange) -> Delete {
        return Delete.rows(tableQuery().range(keyRange))
    }

    public func index(_ index: String, _ keyRange: KeyRange) -> Delete {
        return Delete.rows(tableQuery().index(index, keyRange))
    }

    public func indexRanges(_ index: String, _ ranges: [KeyRange]) -> Delete {
        return Delete.rows(tableQuery().indexRanges(index, ranges))
    }

    public func whole() -> Delete {
        return Delete.rows(tableQuery().whole())
    }

    public func planned() -> Delete {
        return Delete.rows(tableQuery().planned())
    }
}

/// Removes the rows a query finds from the query's table.
public struct Delete: Equatable {
    public private(set) var spec: DeleteSpec

    public init(_ spec: DeleteSpec) {
        self.spec = spec
    }

    private func with(_ change: (inout DeleteSpec) -> Void) -> Delete {
        var copy = spec
        change(&copy)
        return Delete(copy)
    }

    private func narrowed(_ change: (Query) -> Query) -> Delete {
        let rows = change(Query(spec.rows)).spec
        return with { $0.rows = rows }
    }

    public static func rows(_ rows: Query) -> Delete {
        return Delete(DeleteSpec(rows: rows.spec))
    }

    /// Starts a delete against `table`. Choose a way in (`key`, `keys`,
    /// `range`, `index`, `indexRanges`, `whole`, or `planned`) to obtain
    /// a `Delete`.
    public static func from(_ table: String) -> TableDelete {
        return TableDelete(table)
    }

    public func key(_ key: [any Expressible]) -> Delete {
        return narrowed { $0.key(key) }
    }

    public func range(_ keyRange: KeyRange) -> Delete {
        return narrowed { $0.range(keyRange) }
    }

    public func index(_ index: String, _ keyRange: KeyRange) -> Delete {
        return narrowed { $0.index(index, keyRange) }
    }

    public func filter(_ condition: any Expressible) -> Delete {
        return narrowed { $0.filter(condition) }
    }

    public func returning(_ columns: [String]) -> Delete {
        let more = selectColumns(columns, short: false)
        return with { $0.returning += more }
    }

    public func returningExpr(_ name: String, _ expr: any Expressible) -> Delete {
        let item = Select(name, expr.exprNode)
        return with { $0.returning.append(item) }
    }

    public func returningAll() -> Delete {
        return with { $0.returning = allColumns }
    }
}

// MARK: - Schema

/// A column that cannot be NULL and has no default, until told otherwise.
public struct ColumnDef: Equatable {
    public private(set) var spec: ColumnSpec

    public init(_ name: String, _ type: DataType) {
        self.spec = ColumnSpec(name: name, type: type)
    }

    private func with(_ change: (inout ColumnSpec) -> Void) -> ColumnDef {
        var copy = self
        change(&copy.spec)
        return copy
    }

    public func nullable() -> ColumnDef {
        return with { $0.nullable = true }
    }

    /// What an insert that leaves the column out stores: a constant, or an
    /// expression evaluated per row.
    public func defaultValue(_ value: any Expressible) -> ColumnDef {
        let node = value.exprNode
        return with { $0.defaultValue = node }
    }

    public func defaultNow() -> ColumnDef {
        return defaultValue(now())
    }

    public func defaultRandomUuid() -> ColumnDef {
        return defaultValue(call(.randomUuid))
    }

    /// An integer column that numbers rows.
    public func autoIncrement() -> ColumnDef {
        return with { $0.autoIncrement = true }
    }

    /// Keeps the first `bytes` bytes of a large value in its row, for a
    /// text or bytes column (at most 1,024): `left`, and `substr` or
    /// `substrBytes` from the start, are then answered from the row when
    /// what they ask for lies within those bytes. Given when the column
    /// is created; the row grows by as much.
    public func keepStart(_ bytes: UInt32) -> ColumnDef {
        return with { $0.keepStart = bytes }
    }
}

public struct IndexDef: Equatable {
    public private(set) var spec: IndexSpec

    public init(_ name: String) {
        self.spec = IndexSpec(name: name)
    }

    private func with(_ change: (inout IndexSpec) -> Void) -> IndexDef {
        var copy = self
        change(&copy.spec)
        return copy
    }

    /// Adds plain columns as keys, ascending.
    public func on(_ columns: [String]) -> IndexDef {
        let keys = columns.map { IndexKey(col($0).node) }
        return with { $0.keys += keys }
    }

    /// Adds an expression as a key.
    public func onExpr(_ expr: any Expressible) -> IndexDef {
        let key = IndexKey(expr.exprNode)
        return with { $0.keys.append(key) }
    }

    /// Adds a column as a key, descending.
    public func onDesc(_ column: String) -> IndexDef {
        let key = IndexKey(col(column).node, desc: true)
        return with { $0.keys.append(key) }
    }

    /// Adds a list-valued expression as a key, indexing the row once under
    /// each distinct item.
    public func onEach(_ expr: any Expressible) -> IndexDef {
        let key = IndexKey(expr.exprNode, each: true)
        return with { $0.keys.append(key) }
    }

    public func unique() -> IndexDef {
        return with { $0.unique = true }
    }

    /// Makes the index partial: only rows for which this is true.
    public func filter(_ condition: any Expressible) -> IndexDef {
        let node = condition.exprNode
        return with { $0.filter = node }
    }

    /// Makes this a full-text index over the given text expressions, each
    /// with the weight a match in it counts for.
    public func fullText(_ config: TextConfig, _ fields: [(any Expressible, Double)]) -> IndexDef {
        let textFields = fields.map { TextField($0.0.exprNode, weight: $0.1) }
        return with { $0.kind = .fullText(config, fields: textFields) }
    }

    /// Makes this a summary index: one entry per distinct value of its
    /// keys (a group), holding `totals` of the rows under it that pass its
    /// filter, kept by every write. A query that names it reads one row
    /// per group, whose columns are the keys under `names`, then each
    /// total under its own name. A total is `count()`, `count(x)`,
    /// `sum(x)`, `minOf(x)` or `maxOf(x)`, each with an optional
    /// `.filter(..)`.
    ///
    ///     IndexDef("orders_by_customer")
    ///         .on(["customer"])
    ///         .summary(["customer"], [("count", count()), ("unpaid", count().filter(col("paid").eq(false))), ("total", sum(col("amount")))])
    public func summary(_ names: [String], _ totals: [(String, any Expressible)]) -> IndexDef {
        let kept = totals.map { SummaryTotal($0.0, $0.1.exprNode) }
        return with { $0.kind = .summary(names: names, totals: kept) }
    }
}

public struct TableDef: Equatable {
    public private(set) var spec: TableSpec

    public init(_ name: String) {
        self.spec = TableSpec(name: name)
    }

    private func with(_ change: (inout TableSpec) -> Void) -> TableDef {
        var copy = self
        change(&copy.spec)
        return copy
    }

    public func column(_ column: ColumnDef) -> TableDef {
        return with { $0.columns.append(column.spec) }
    }

    public func primaryKey(_ columns: [String]) -> TableDef {
        return with { $0.primaryKey = columns }
    }

    public func index(_ index: IndexDef) -> TableDef {
        return with { $0.indexes.append(index.spec) }
    }

    /// A unique index over plain columns.
    public func unique(_ name: String, _ columns: [String]) -> TableDef {
        return index(IndexDef(name).on(columns).unique())
    }

    /// A foreign key to the parent's primary key, named
    /// `<table>_<columns>_fkey`.
    public func foreignKey(_ columns: [String], _ refTable: String, _ onDelete: OnDelete) -> TableDef {
        return foreignKeyTo(columns, refTable, [], onDelete)
    }

    /// A foreign key to columns other than the primary key: they must be
    /// the columns of a unique index of `refTable`.
    public func foreignKeyTo(_ columns: [String], _ refTable: String, _ refColumns: [String], _ onDelete: OnDelete) -> TableDef {
        let name = "\(spec.name)_\(columns.joined(separator: "_"))_fkey"
        let key = ForeignKey(name: name, columns: columns, refTable: refTable, refColumns: refColumns, onDelete: onDelete)
        return with { $0.foreignKeys.append(key) }
    }

    /// A row is refused when this is false. NULL passes, as in SQL.
    public func check(_ name: String, _ expr: any Expressible) -> TableDef {
        let check = Check(name: name, expr: expr.exprNode)
        return with { $0.checks.append(check) }
    }

    /// A table whose rows need not survive a crash or a restart.
    public func volatile() -> TableDef {
        return with { $0.volatile = true }
    }
}
