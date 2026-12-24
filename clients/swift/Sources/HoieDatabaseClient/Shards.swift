// A sharded database, as its client sees it: one database, whose
// statements the client sends each to the shard that has its rows.
//
// A sharded database is made of shards, each a database on some server of
// a cluster. A connection that names the database itself reaches a server
// that answers for all of it, at the price of that server sending each
// statement on. So a client that is told the database is sharded (the
// server's name in its answer to the greeting says so) asks once for its
// map, which says how many shards there are and which columns of each
// table decide a row's shard, and from then on sends a statement that
// names those columns straight to its shard: it then costs what it costs
// on any database. Whatever names no one shard still goes to the server
// the client is connected to, which answers for the whole database. A
// transaction is begun on each shard a statement of it comes to, and its
// statements go straight to their shards too (`Across`, below).
//
// A shard that is sent a row that is not its own, or a statement for rows
// by a key that is not its own, refuses it (`.wrongShard`): the map
// changed, as a split changes it. The client reads the map again, and the
// statement goes the long way that once.
//
// Where a statement goes is decided by the rules of the server's
// protocol/src/shard.rs, which this follows rule for rule: where they do
// not say one shard, the statement goes to the database itself, which is
// always right, only slower.

import Foundation

/// What the server's name in its answer to the greeting ends in on a
/// connection to a sharded database.
let shardedSuffix = " (sharded)"

/// The hash of a shard key: FNV-1a over the bytes its values have on the
/// wire, then mixed, so that keys that differ only in their last byte
/// (numbers in a row) do not share their low bits.
func shardHash(_ key: [Value]) throws -> UInt32 {
    let w = Writer()
    for value in key {
        try putValue(w, value)
    }
    var h: UInt32 = 0x811c_9dc5
    for byte in w.buf {
        h = (h ^ UInt32(byte)) &* 0x0100_0193
    }
    h ^= h >> 16
    h = h &* 0x85eb_ca6b
    h ^= h >> 13
    h = h &* 0xc2b2_ae35
    return h ^ (h >> 16)
}

private func low(_ bits: UInt8) -> UInt32 {
    return bits >= 32 ? UInt32.max : (UInt32(1) << UInt32(bits)) - 1
}

/// Whether the shard of this number, which holds the keys whose hash ends
/// in the low `bits` bits of its number, holds a key of this hash.
func holds(_ number: UInt32, _ bits: UInt8, _ hash: UInt32) -> Bool {
    return hash & low(bits) == number & low(bits)
}

/// The shard that holds a key of this hash, among shards that each hold
/// the low `bits[n]` bits of their number `n`.
func holder(of hash: UInt32, among bits: [UInt8]) -> UInt32? {
    for n in bits.indices where holds(UInt32(n), bits[n], hash) {
        return UInt32(n)
    }
    return nil
}

/// Whether a column of a shard key of this type holds `value` as it is
/// given: a value of the column's own type. Any other is for the server
/// to make of what it can, and no client can say which shard it falls in.
func stored(_ type: DataType, _ value: Value) -> Bool {
    switch (type, value) {
    case (.bool, .bool(_)), (.int, .int(_)), (.text, .text(_)), (.bytes, .bytes(_)), (.uuid, .uuid(_)), (.timestamp, .timestamp(_)), (.date, .date(_)):
        return true
    default:
        return false
    }
}

/// Where a statement of a sharded database is to run.
enum Route: Equatable {
    /// On any one shard: it reads reference tables alone, or no table.
    case anywhere
    /// On these shards, which hold every row it names.
    case shards(Set<UInt32>)
    /// On every shard: it does not say which rows it is for by their
    /// shard key, or it writes a reference table.
    case everywhere

    /// Where two statements run together, or a statement and a query
    /// inside it.
    func with(_ other: Route) -> Route {
        switch (self, other) {
        case (.anywhere, _):
            return other
        case (_, .anywhere):
            return self
        case (.shards(let a), .shards(let b)):
            return .shards(a.union(b))
        default:
            return .everywhere
        }
    }

    /// The one shard a statement is for, if it is for one.
    var one: UInt32? {
        if case .shards(let shards) = self, shards.count == 1 {
            return shards.first
        }
        return nil
    }
}

/// A column of a table, with its type.
struct TypedColumn: Equatable {
    var name: String
    var type: DataType
}

/// How one table of a sharded database is split.
struct Split: Equatable {
    /// The columns of its shard key, the first of its primary key; none
    /// for a reference table, which every shard holds whole.
    var key: [TypedColumn]
    /// Its indexes whose first columns are the shard key's.
    var leading: [String]
    /// All its columns, with their types.
    var columns: [TypedColumn]
}

private func unreadable() -> DbError {
    return DbError(.invalidRequest, "the shard map is not one this client can read")
}

/// A table's name, as the map writes it: its bytes in hexadecimal.
private func unhex(_ text: String) throws -> String {
    let digits = Array(text.utf8)
    guard digits.count % 2 == 0 else {
        throw unreadable()
    }
    var bytes: [UInt8] = []
    var at = 0
    while at < digits.count {
        guard let pair = String(bytes: digits[at..<at + 2], encoding: .utf8), let byte = UInt8(pair, radix: 16) else {
            throw unreadable()
        }
        bytes.append(byte)
        at += 2
    }
    guard let name = String(bytes: bytes, encoding: .utf8) else {
        throw unreadable()
    }
    return name
}

/// The value an expression gives without a row: one written in the
/// statement, or the one given for a parameter.
private func known(_ expr: ExprNode, _ params: [Value]) -> Value? {
    switch expr {
    case .lit(let value):
        return value
    case .param(let n):
        return Int(n) < params.count ? params[Int(n)] : nil
    default:
        return nil
    }
}

/// The values the first of `exprs` give the columns of a shard key.
private func given(_ split: Split, _ exprs: [ExprNode], _ params: [Value]) -> [Value]? {
    if exprs.count < split.key.count {
        return nil
    }
    var key: [Value] = []
    for (column, expr) in zip(split.key, exprs) {
        guard let value = known(expr, params), stored(column.type, value) else {
            return nil
        }
        key.append(value)
    }
    return key
}

/// The values of one end of a range: none for an end that is unbounded.
private func ends(_ bound: BoundSpec) -> [ExprNode]? {
    switch bound {
    case .included(let values), .excluded(let values):
        return values
    case .unbounded:
        return nil
    }
}

/// The ranges a query reads by, if they are of its primary key or of an
/// index that begins with the shard key.
private func rangesOf(_ split: Split, _ access: Access) -> [KeyRangeSpec]? {
    switch access {
    case .primary(let ranges, _):
        return ranges
    case .index(let index, let ranges, _) where split.leading.contains(index):
        return ranges
    default:
        return nil
    }
}

/// Whether a query names no way in: every key of its primary key, in
/// order, as `planned` gives it.
func unnamed(_ access: Access) -> Bool {
    guard case .primary(let ranges, let reverse) = access, !reverse, ranges.count == 1 else {
        return false
    }
    return ranges[0].lower == .unbounded && ranges[0].upper == .unbounded
}

/// One condition of a filter that names a shard key: the column of the
/// query's own table it compares, how (none for `IS NULL`), and with what.
private struct Compared {
    var op: CmpOp?
    var column: String
    var value: Value
}

/// The shard key a query names by its filter alone, where it names no way
/// in: its filter is a comparison, or an `and` of comparisons, each of a
/// column of its table with a value of that column's own type, written
/// out or given as a parameter, and some say each column of the shard key
/// `=` one value. `typeOf` gives the types of the table's columns. Such a
/// filter fails on no row, so the rows of other shards, which it would
/// leave out, are not read for it. A query that joins is left to every
/// shard.
func keyedByFilter(_ q: QuerySpec, _ key: [TypedColumn], _ typeOf: (String) -> DataType?, _ params: [Value]) -> [Value]? {
    guard !key.isEmpty, unnamed(q.access), q.joins.isEmpty, q.unnest == nil, let filter = q.filter else {
        return nil
    }
    var conditions: [ExprNode] = []
    var all: [ExprNode] = [filter]
    while let expr = all.popLast() {
        if case .and(let parts) = expr {
            all += parts
        } else {
            conditions.append(expr)
        }
    }
    // Each condition, as the column it compares, how, and with what: a
    // column of this table only, not one of a query it is inside.
    func ownColumn(_ expr: ExprNode) -> String? {
        guard case .column(let table, let name) = expr else {
            return nil
        }
        if let table = table, table != q.table, table != q.alias {
            return nil
        }
        return name
    }
    var compared: [Compared] = []
    for condition in conditions {
        let found: Compared
        switch condition {
        case .cmp(let how, let a, let b):
            if let left = ownColumn(a), ownColumn(b) == nil, let value = known(b, params) {
                found = Compared(op: how, column: left, value: value)
            } else if ownColumn(a) == nil, let right = ownColumn(b), let value = known(a, params) {
                found = Compared(op: how, column: right, value: value)
            } else {
                return nil
            }
        case .isNull(let a, _):
            guard let nulled = ownColumn(a) else {
                return nil
            }
            found = Compared(op: nil, column: nulled, value: .null)
        default:
            return nil
        }
        guard let type = typeOf(found.column) else {
            return nil
        }
        var fits = found.value == .null || stored(type, found.value)
        if case .float = type, case .float = found.value {
            fits = true
        }
        guard fits else {
            return nil
        }
        compared.append(found)
    }
    var values: [Value] = []
    for column in key {
        guard let given = compared.first(where: { ($0.op == .eq || $0.op == .isNotDistinctFrom) && $0.column == column.name }), stored(column.type, given.value) else {
            return nil
        }
        values.append(given.value)
    }
    return values
}

/// The query that names the rows of a statement, for a query, an update
/// or a delete.
private func own(_ statement: Request) -> QuerySpec? {
    switch statement {
    case .query(let q):
        return q
    case .update(let u):
        return u.rows
    case .delete(let d):
        return d.rows
    default:
        return nil
    }
}

/// Calls `f` with every query inside a statement beside the one that
/// names its rows: those it joins, and those in its expressions, at any
/// depth.
func innerQueries(_ statement: Request, _ f: (QuerySpec) -> Void) {
    switch statement {
    case .query(let q):
        inside(q, f)
    case .update(let u):
        inside(u.rows, f)
        for assign in u.set {
            inExpr(assign.value, f)
        }
        selects(u.returning, f)
    case .delete(let d):
        inside(d.rows, f)
        selects(d.returning, f)
    case .insert(let insert):
        switch insert.source {
        case .rows(let rows):
            for row in rows {
                for expr in row {
                    inExpr(expr, f)
                }
            }
        case .query(let q):
            f(q)
            inside(q, f)
        }
        if case .update(_, let set, let filter) = insert.onConflict {
            for assign in set {
                inExpr(assign.value, f)
            }
            if let filter = filter {
                inExpr(filter, f)
            }
        }
        selects(insert.returning, f)
    default:
        break
    }
}

private func selects(_ selected: [Select], _ f: (QuerySpec) -> Void) {
    for select in selected {
        inExpr(select.expr, f)
    }
}

/// The queries inside a query: see `innerQueries`.
private func inside(_ q: QuerySpec, _ f: (QuerySpec) -> Void) {
    switch q.access {
    case .primary(let ranges, _), .index(_, let ranges, _):
        for range in ranges {
            for expr in (ends(range.lower) ?? []) + (ends(range.upper) ?? []) {
                inExpr(expr, f)
            }
        }
    case .walk(let walk):
        for start in walk.start {
            for expr in start {
                inExpr(expr, f)
            }
        }
        if let prune = walk.prune {
            inExpr(prune, f)
        }
        if let stop = walk.stop {
            inExpr(stop, f)
        }
    case .search(let search):
        for expr in search.prefix {
            inExpr(expr, f)
        }
        inExpr(search.query, f)
    case .whole:
        break
    }
    for join in q.joins {
        f(join.query)
        inside(join.query, f)
    }
    var exprs: [ExprNode] = []
    if let unnest = q.unnest {
        exprs.append(unnest.expr)
    }
    if let filter = q.filter {
        exprs.append(filter)
    }
    exprs += q.groupBy
    if let having = q.having {
        exprs.append(having)
    }
    exprs += q.orderBy.map { $0.expr }
    exprs += q.select.map { $0.expr }
    for expr in exprs {
        inExpr(expr, f)
    }
}

/// The queries in an expression, and those inside them.
private func inExpr(_ expr: ExprNode, _ f: (QuerySpec) -> Void) {
    let parts: [ExprNode?]
    switch expr {
    case .subquery(_, let q):
        f(q)
        inside(q, f)
        return
    case .not(let e), .isNull(let e, _), .neg(let e), .cast(let e, _, _):
        parts = [e]
    case .and(let all), .or(let all), .listOf(let all), .call(_, let all):
        parts = all
    case .cmp(_, let a, let b), .arith(_, let a, let b), .inList(let a, let b, _), .like(let a, let b, _, _):
        parts = [a, b]
    case .caseWhen(let branches, let otherwise):
        var all: [ExprNode?] = []
        for branch in branches {
            all.append(branch.condition)
            all.append(branch.value)
        }
        all.append(otherwise)
        parts = all
    case .agg(_, let arg, let filter, _):
        parts = [arg, filter]
    case .lit, .column, .excluded, .old, .depth, .rank, .param:
        parts = []
    }
    for case let part? in parts {
        inExpr(part, f)
    }
}

/// A sharded database's shard map: its shards, and how each of its tables
/// is split.
struct ShardMap {
    /// One more with each change of the tables' keys or of the shards.
    var version: UInt64 = 0
    /// For each shard, by its number: how many low bits of a key's hash
    /// say that the key is its own.
    var bits: [UInt8] = []
    var tables: [String: Split] = [:]

    /// Reads the answer to the request for the map: a line `map
    /// <version>`, a line `shards <bits>,<bits>,...`, and for each table a
    /// line `table <columns of its shard key> <its name, in
    /// hexadecimal>`; and takes from the tables' definitions what the map
    /// needs of them.
    static func parse(_ text: String, _ definitions: [TableSpec]) throws -> ShardMap {
        var map = ShardMap()
        var lines = Array(text.utf8).split(separator: 10, omittingEmptySubsequences: false)
        // A line feed ends each line: none follows the last.
        if lines.last?.isEmpty == true {
            lines.removeLast()
        }
        for var bytes in lines {
            if bytes.last == 13 {
                bytes.removeLast()
            }
            let line = String(decoding: bytes, as: UTF8.self)
            guard let space = line.firstIndex(of: " ") else {
                throw unreadable()
            }
            let word = line[..<space]
            let rest = String(line[line.index(after: space)...])
            switch word {
            case "map":
                guard let version = UInt64(rest) else {
                    throw unreadable()
                }
                map.version = version
            case "shards":
                map.bits = try rest.split(separator: ",", omittingEmptySubsequences: false).map { part -> UInt8 in
                    guard let bits = UInt8(part) else {
                        throw unreadable()
                    }
                    return bits
                }
            case "table":
                guard let gap = rest.firstIndex(of: " "), let key = UInt64(rest[..<gap]) else {
                    throw unreadable()
                }
                let name = try unhex(String(rest[rest.index(after: gap)...]))
                // A table the definitions do not hold was dropped, or
                // made, between the two answers: it is found when the map
                // is read again.
                guard let def = definitions.first(where: { $0.name == name }) else {
                    continue
                }
                let columns = Array(def.primaryKey.prefix(Int(Swift.min(key, UInt64(def.primaryKey.count)))))
                let typed = try columns.map { column -> TypedColumn in
                    guard let spec = def.column(named: column) else {
                        throw unreadable()
                    }
                    return TypedColumn(name: column, type: spec.type)
                }
                let leading = def.indexes.filter { index in
                    guard case .ordered = index.kind, UInt64(index.keys.count) >= key else {
                        return false
                    }
                    return zip(index.keys, columns).allSatisfy { indexKey, column in
                        !indexKey.each && indexKey.expr == .column(table: nil, name: column)
                    }
                }.map { $0.name }
                map.tables[name] = Split(key: typed, leading: leading, columns: def.columns.map { TypedColumn(name: $0.name, type: $0.type) })
            default:
                // What a later version says, and this one does not need.
                break
            }
        }
        if map.bits.isEmpty {
            throw unreadable()
        }
        return map
    }

    /// The shard that holds the rows whose shard key has these values.
    func shardOf(_ key: [Value]) -> UInt32? {
        guard let hash = try? shardHash(key) else {
            return nil
        }
        return holder(of: hash, among: bits)
    }

    /// The shard a run of keys falls in, if the range says so: its bounds
    /// begin with the same values for every column of the shard key, each
    /// given as it is or as a parameter.
    private func fixed(_ split: Split, _ range: KeyRangeSpec, _ params: [Value]) -> UInt32? {
        guard let lower = ends(range.lower), let upper = ends(range.upper), let key = given(split, lower, params), given(split, upper, params) == key else {
            return nil
        }
        return shardOf(key)
    }

    /// Where the rows one query reads are, by its way in.
    private func ofQuery(_ q: QuerySpec, _ params: [Value]) -> Route {
        if q.table.isEmpty {
            return .anywhere
        }
        guard let split = tables[q.table] else {
            return .everywhere
        }
        if split.key.isEmpty {
            return .anywhere
        }
        if unnamed(q.access) {
            let columns = split.columns
            guard let key = keyedByFilter(q, split.key, { name in columns.first(where: { $0.name == name })?.type }, params), let shard = shardOf(key) else {
                return .everywhere
            }
            return .shards([shard])
        }
        guard let ranges = rangesOf(split, q.access) else {
            return .everywhere
        }
        var shards = Set<UInt32>()
        for range in ranges {
            guard let shard = fixed(split, range, params) else {
                return .everywhere
            }
            shards.insert(shard)
        }
        return shards.isEmpty ? .everywhere : .shards(shards)
    }

    /// Where a statement is to run. A statement that names its shard by
    /// the key of the rows it is for, with every query inside it either on
    /// a reference table or on the same shard by its own key, runs there
    /// and costs what it costs on any database. Anything else is for a
    /// server that answers for the whole database to take apart.
    func route(_ statement: Request, _ params: [Value]) -> Route {
        switch statement {
        case .prepared(_, let inner?, let values):
            return route(inner, values)
        case .batch(let items):
            return items.reduce(Route.anywhere) { all, item in all.with(route(item.statement, [])) }
        case .query(let q):
            return withInner(ofQuery(q, params), statement, params)
        case .update(let u):
            return withInner(written(u.rows, params), statement, params)
        case .delete(let d):
            return withInner(written(d.rows, params), statement, params)
        case .insert(let insert):
            return withInner(inserted(insert, params), statement, params)
        case .describe, .now, .ping:
            return .anywhere
        default:
            return .everywhere
        }
    }

    /// Where an update or a delete of these rows runs: a reference table
    /// is written on every shard.
    private func written(_ rows: QuerySpec, _ params: [Value]) -> Route {
        let route = ofQuery(rows, params)
        return route == .anywhere ? .everywhere : route
    }

    private func inserted(_ insert: InsertSpec, _ params: [Value]) -> Route {
        guard let shards = rowsOf(insert, params), !shards.isEmpty else {
            return .everywhere
        }
        return .shards(Set(shards))
    }

    /// The shard each row of an insert into a table that is split falls
    /// in, if every row gives its shard key: each column of it as a value
    /// of the column's type, written out or as a parameter.
    func rowsOf(_ insert: InsertSpec, _ params: [Value]) -> [UInt32]? {
        guard let split = tables[insert.table], !split.key.isEmpty, case .rows(let rows) = insert.source else {
            return nil
        }
        var places: [Int] = []
        for column in split.key {
            guard let at = insert.columns.firstIndex(of: column.name) else {
                return nil
            }
            places.append(at)
        }
        var shards: [UInt32] = []
        for row in rows {
            var key: [Value] = []
            for (place, column) in zip(places, split.key) {
                guard place < row.count, let value = known(row[place], params), stored(column.type, value) else {
                    return nil
                }
                key.append(value)
            }
            guard let shard = shardOf(key) else {
                return nil
            }
            shards.append(shard)
        }
        return shards
    }

    /// `route`, held to the queries inside the statement: each must be on
    /// a reference table, on the one shard the statement is for, or on the
    /// shard of the statement's own row, whichever that is.
    private func withInner(_ route: Route, _ statement: Request, _ params: [Value]) -> Route {
        let ownRows = own(statement)
        var inner: [QuerySpec] = []
        innerQueries(statement) { inner.append($0) }
        // Every other table the statement reads: a column of the
        // statement's own table is known for one only if none of these has
        // a column of its name.
        let others = inner.map { $0.table }
        var all = route
        for q in inner {
            var its = ofQuery(q, params)
            if its == .everywhere, let ownRows = ownRows, follows(q, ownRows, others) {
                its = .anywhere
            }
            all = all.with(its)
        }
        return all
    }

    /// Whether the rows `inner` reads are in the shard of the row of `own`
    /// it is read for: both tables are split by keys of the same types,
    /// and `inner` names its shard key by the columns of `own`'s shard
    /// key, in order. A join on the shard key is this.
    private func follows(_ inner: QuerySpec, _ own: QuerySpec, _ others: [String]) -> Bool {
        guard let theirs = tables[inner.table], let ours = tables[own.table] else {
            return false
        }
        if theirs.key.isEmpty || theirs.key.count != ours.key.count || zip(theirs.key, ours.key).contains(where: { $0.type != $1.type }) {
            return false
        }
        guard let ranges = rangesOf(theirs, inner.access) else {
            return false
        }
        // A column of the statement's own table, and of no other it reads:
        // the bounds of a query inside it are worked out for each of its
        // rows, before any row of the query's own is read.
        func ofOwn(_ expr: ExprNode, _ column: String) -> Bool {
            guard case .column(let table, let name) = expr, name == column else {
                return false
            }
            if let table = table {
                return table == (own.alias ?? own.table)
            }
            return !others.contains { other in
                guard other != inner.table else {
                    return false
                }
                guard let split = tables[other] else {
                    return true
                }
                return split.columns.contains(where: { $0.name == name })
            }
        }
        func begins(_ exprs: [ExprNode]?) -> Bool {
            guard let exprs = exprs, exprs.count >= ours.key.count else {
                return false
            }
            return zip(exprs, ours.key).allSatisfy { ofOwn($0, $1.name) }
        }
        return !ranges.isEmpty && ranges.allSatisfy { begins(ends($0.lower)) && begins(ends($0.upper)) }
    }
}

/// What a client keeps of the sharded database it is connected to.
final class Shards {
    private let lock = NSLock()
    private var kept: ShardMap
    /// The connections to each shard this client has sent something, by
    /// its number.
    private var pools: [UInt32: Pool] = [:]
    /// Which shard is next asked what any shard can answer.
    private var next: UInt32 = 0

    init(_ map: ShardMap) {
        kept = map
    }

    /// Reads the database's map through `whole`, the connections to the
    /// database itself.
    static func read(_ whole: Pool) throws -> Shards {
        return Shards(try readMap(whole))
    }

    /// Reads the map again: a shard has said that the one kept is old.
    func readAgain(_ whole: Pool) throws {
        let map = try Shards.readMap(whole)
        lock.lock()
        kept = map
        lock.unlock()
    }

    private static func readMap(_ whole: Pool) throws -> ShardMap {
        let lease = try whole.acquire()
        defer {
            lease.release()
        }
        guard let conn = lease.conn else {
            throw lost("the connection is closed")
        }
        guard case .text(let text) = try conn.call(.shard(.map)) else {
            throw DbError(.internal, "the server gave no shard map")
        }
        guard case .tables(let tables) = try conn.call(.describe) else {
            throw DbError(.internal, "the server gave no tables with its shard map")
        }
        return try ShardMap.parse(text, tables)
    }

    var map: ShardMap {
        lock.lock()
        defer {
            lock.unlock()
        }
        return kept
    }

    /// The shard a request can be sent straight to, if there is one: the
    /// one that holds every row it names, or any shard for what reads only
    /// tables that every shard holds whole.
    func shardFor(_ request: Request) -> UInt32? {
        let now = map
        let route = now.route(request, [])
        guard route == .anywhere else {
            return route.one
        }
        lock.lock()
        let turn = next
        next &+= 1
        lock.unlock()
        return turn % UInt32(now.bits.count)
    }

    /// The connections to one shard, as `whole`'s are made: shard `n` of
    /// `shop` is the database `shop--n`.
    func pool(_ whole: Pool, _ shard: UInt32) -> Pool {
        lock.lock()
        defer {
            lock.unlock()
        }
        if let pool = pools[shard] {
            return pool
        }
        let pool = whole.of("\(whole.config.database)--\(shard)")
        pools[shard] = pool
        return pool
    }

    /// Closes the idle connections to the shards.
    func clear() {
        lock.lock()
        let all = Array(pools.values)
        lock.unlock()
        for pool in all {
            pool.clear()
        }
    }
}

// MARK: - Transactions

/// A transaction of a sharded database: begun on each shard a statement of
/// it comes to, with the one clock, and ended on all of them at once.
///
/// A statement inside it names its shard, or reads tables every shard
/// holds whole. A transaction that stays on one shard is that shard's, and
/// commits there as on any database. One that came to several commits
/// through the database's order: each shard seals its part (ends it
/// without committing, keeping its requests), and a server that answers
/// for the database has every shard run its part again at one place in the
/// order, where each request must answer as it did.
final class Across {
    /// The connections to the database itself.
    private let whole: Pool
    private let shards: Shards
    private let kind: TxnKind
    private let lockWaitMs: UInt64
    /// What `now()` reads in it, once it has begun somewhere.
    private var time: Int64?
    /// The shards it has begun on, each with the connection it holds, in
    /// the order it came to them.
    private var begun: [(shard: UInt32, lease: Lease)] = []
    /// The ticket each shard gave an optimistic transaction when it began
    /// there, for its part once sealed: the seals go with the commit that
    /// names them.
    private var tickets: [UInt32: [UInt8]] = [:]
    /// The savepoints that stand, the oldest first: a shard it comes to
    /// later is given them before anything else.
    private var savepoints: [String] = []
    /// It was refused a second shard, as its first shard's only writer: it
    /// can only be ended, and nothing of it takes effect.
    private var refused = false
    /// A statement of it failed: only a rollback is left.
    private var failed = false

    init(_ whole: Pool, _ shards: Shards, _ kind: TxnKind, lockWaitMs: UInt64) {
        self.whole = whole
        self.shards = shards
        self.kind = kind
        self.lockWaitMs = lockWaitMs
    }

    /// Whether it has begun on more than one shard.
    var spans: Bool {
        return begun.count > 1
    }

    private static func failedBefore() -> DbError {
        return DbError(.transactionAborted, "an earlier statement failed: the transaction can only be rolled back")
    }

    private static func unexpectedOfShard(_ what: String) -> DbError {
        return DbError(.internal, "a shard gave an unexpected answer to \(what)")
    }

    private static func ok(_ response: Response) throws {
        guard case .ok = response else {
            throw unexpectedOfShard("a command")
        }
    }

    private static func connOf(_ lease: Lease) throws -> Conn {
        guard let conn = lease.conn else {
            throw lost("the connection is closed")
        }
        return conn
    }

    /// The shard a request of the transaction is for.
    private func shardFor(_ request: Request) throws -> UInt32 {
        if case .ddl = request {
            throw DbError(.invalidRequest, "the tables of a sharded database are changed outside a transaction")
        }
        let route = shards.map.route(request, [])
        if route == .anywhere {
            // What any shard answers alike, a shard it is on already does.
            if let first = begun.first {
                return first.shard
            }
            return shards.shardFor(request) ?? 0
        }
        guard let shard = route.one else {
            throw DbError(.invalidRequest, "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: this one is for several shards, or for all of them. Send it on its own, or in a batch")
        }
        return shard
    }

    /// Sends `request` on the connection of each of `parts`, every one
    /// before any answer is read, then reads each answer: one request to
    /// each of several shards takes the time of the slowest, not of all.
    /// Each answer is the response, or the error in its place. For
    /// requests answered in one frame that carry no prepared statement.
    private static func each(_ parts: [(shard: UInt32, lease: Lease)], _ request: Request) -> [Result<Response, Error>] {
        return each(parts.map { (lease: $0.lease, request: request) })
    }

    /// Sends each lease's connection its request, every one before any
    /// answer is read, then reads each answer, as above.
    private static func each(_ asks: [(lease: Lease, request: Request)]) -> [Result<Response, Error>] {
        var answers: [Result<Response, Error>] = []
        var sent: [Conn?] = []
        for ask in asks {
            do {
                let conn = try connOf(ask.lease)
                try conn.send(ask.request)
                sent.append(conn)
                answers.append(.success(.ok))
            } catch {
                sent.append(nil)
                answers.append(.failure(error))
            }
        }
        for (i, conn) in sent.enumerated() {
            guard let conn = conn else {
                continue
            }
            do {
                let response = try conn.receive()
                conn.settle()
                if case .error(let failure) = response {
                    if failure.code == .unavailable {
                        conn.gone = true
                    }
                    answers[i] = .failure(failure)
                } else {
                    answers[i] = .success(response)
                }
            } catch {
                answers[i] = .failure(error)
            }
        }
        return answers
    }

    /// The first error of several answers, if any.
    private static func firstError(_ answers: [Result<Response, Error>]) -> Error? {
        for answer in answers {
            if case .failure(let error) = answer {
                return error
            }
        }
        return nil
    }

    /// Refuses an exclusive transaction a second shard.
    private func second() throws {
        if kind == .exclusive && !begun.isEmpty {
            refused = true
            throw DbError(.severalShards, "a transaction that is its shard's only writer is on one shard: this one has come to a second. Run it with `transaction`, which runs beside other writers and may span shards")
        }
    }

    /// Whether the transaction is begun on `shard` with `request`, its
    /// first statement there, in one round trip: where it has not begun
    /// there yet, is not one that only reads, which goes on past a
    /// statement that failed, and has no savepoint the shard must be given
    /// first.
    private func withBegin(_ shard: UInt32, _ request: Request) -> Bool {
        switch request {
        case .query, .insert, .update, .delete, .prepared:
            return kind != .read && savepoints.isEmpty && !begun.contains(where: { $0.shard == shard })
        default:
            return false
        }
    }

    /// Begins the transaction on `shard` with its first statement there,
    /// and answers what the statement does. Whatever the answer, the shard
    /// holds the transaction from then on, unless the connection was lost.
    private func beginWith(_ shard: UInt32, _ request: Request) throws -> Response {
        try second()
        let pool = shards.pool(whole, shard)
        do {
            return try first(shard, pool.acquire(), request)
        } catch let failure as DbError where failure.code == .connection {
            // As in `on`: the shard was let go where the connection was
            // kept, and what was sent on it was undone with it.
            pool.clear()
            return try first(shard, pool.acquire(), request)
        }
    }

    /// Sends a shard the transaction's begin and its first statement there.
    private func first(_ shard: UInt32, _ lease: Lease, _ statement: Request) throws -> Response {
        let answers: [Response]
        do {
            let conn = try Across.connOf(lease)
            if kind == .optimistic {
                answers = try conn.callBatch(.shard(.beginWith(at: time, statement: statement)), statements: 3)
            } else {
                answers = try [conn.call(.beginWith(kind, lockWaitMs: lockWaitMs, statement: statement))]
            }
        } catch let failure as DbError where failure.code != .connection {
            // The shard holds it, to be ended.
            held(shard, lease)
            throw failure
        } catch {
            // Lost, the connection took the transaction with it.
            lease.release()
            throw error
        }
        held(shard, lease)
        if kind != .optimistic {
            return answers[0]
        }
        try begun(shard, answers)
        return answers[2]
    }

    /// Takes the time and the ticket a shard answered an optimistic
    /// transaction's beginning with.
    private func begun(_ shard: UInt32, _ answers: [Response]) throws {
        guard answers.count >= 2, case .time(let micros) = answers[0], case .chunk(let ticket) = answers[1] else {
            throw Across.unexpectedOfShard("the beginning of a transaction")
        }
        time = micros
        tickets[shard] = ticket
    }

    /// Notes a connection that holds the transaction on its shard.
    private func held(_ shard: UInt32, _ lease: Lease) {
        lease.held = true
        begun.append((shard: shard, lease: lease))
    }

    /// The transaction's connection to a shard, begun there if it has not
    /// been.
    private func on(_ shard: UInt32) throws -> Conn {
        if let found = begun.first(where: { $0.shard == shard }) {
            return try Across.connOf(found.lease)
        }
        try second()
        let pool = shards.pool(whole, shard)
        var lease = try pool.acquire()
        do {
            do {
                try begin(shard, lease)
            } catch let failure as DbError where failure.code == .connection {
                // The shard's server closed the connection: the shard was
                // let go there, as a move does, and the connections kept to
                // it are no good. Nothing of the transaction was on it; it
                // is begun again on a new connection, which finds the shard
                // where it is now.
                lease.release()
                pool.clear()
                lease = try pool.acquire()
                try begin(shard, lease)
            }
            let conn = try Across.connOf(lease)
            for name in savepoints {
                try Across.ok(conn.call(.savepoint(name)))
            }
            begun.append((shard: shard, lease: lease))
            return conn
        } catch {
            // Still held, the connection is closed, and the shard ends
            // what it began.
            lease.release()
            throw error
        }
    }

    /// Begins the transaction on a shard's connection.
    private func begin(_ shard: UInt32, _ lease: Lease) throws {
        let conn = try Across.connOf(lease)
        if kind == .optimistic {
            try begun(shard, conn.callBatch(.shard(.beginWith(at: time, statement: nil)), statements: 2))
        } else {
            guard case .ok = try conn.call(.begin(kind, lockWaitMs: lockWaitMs)) else {
                throw Across.unexpectedOfShard("the beginning of a transaction")
            }
        }
        lease.held = true
    }

    /// A savepoint made, gone back to or let go of: on every shard the
    /// transaction has begun on.
    private func savepoint(_ request: Request, _ name: String, back: Bool) throws -> Response {
        if case .savepoint = request {
            savepoints.append(name)
        } else {
            guard let at = savepoints.lastIndex(of: name) else {
                throw DbError(.notFound, "no savepoint \(String(reflecting: name))")
            }
            savepoints.removeSubrange((back ? at + 1 : at)...)
        }
        for answer in Across.each(begun, request) {
            try Across.ok(answer.get())
        }
        return .ok
    }

    func call(_ request: Request) throws -> Response {
        var name: String? = nil
        var back = false
        switch request {
        case .savepoint(let n), .release(let n):
            name = n
        case .rollbackTo(let n):
            name = n
            back = true
        default:
            break
        }
        // After a statement that failed, only a rollback is left, to the
        // transaction's beginning or to a savepoint: as on one database,
        // where the server holds to it. Here a statement can fail before
        // any shard is sent it, and no shard knows.
        if failed && !back {
            throw Across.failedBefore()
        }
        if let name = name {
            let answer = try savepoint(request, name, back: back)
            // Every savepoint that stands was made before anything failed:
            // back at one, nothing has.
            if back {
                failed = false
            }
            return answer
        }
        do {
            return try statement(request)
        } catch {
            // One that only reads has nothing to commit, and goes on.
            if kind != .read {
                failed = true
            }
            throw error
        }
    }

    private func statement(_ request: Request) throws -> Response {
        let shard = try shardFor(request)
        do {
            if withBegin(shard, request) {
                return try beginWith(shard, request)
            }
            return try on(shard).call(request)
        } catch let failure as DbError where failure.code == .wrongShard {
            // The shards changed under it: nothing was run, and the
            // transaction can be run again by the map as it is now.
            try shards.readAgain(whole)
            throw DbError(.conflict, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again")
        }
    }

    /// Ends each shard's part with a commit or a rollback, all at once,
    /// and gives their connections back. The first error, if any.
    private static func end(_ parts: [(shard: UInt32, lease: Lease)], _ request: Request) -> Error? {
        let answers = each(parts, request)
        for part in parts {
            // Whatever the answer, the shard has ended it.
            part.lease.held = false
            part.lease.release()
        }
        for answer in answers {
            do {
                try ok(answer.get())
            } catch {
                return error
            }
        }
        return nil
    }

    /// Commits the transaction, or rolls it back, on every shard it has
    /// begun on.
    func finish(commit asked: Bool) throws {
        let failedEarlier = asked && failed && !refused
        let refusedCommit = asked && refused
        // Refused a second shard, what it did on the first is undone: also
        // for whoever goes on to commit regardless.
        let commit = asked && !refused && !failed
        let ending = begun
        begun = []
        if !commit || ending.count < 2 || kind != .optimistic {
            // Each shard ends its part at once.
            let outcome = Across.end(ending, commit ? .commit : .rollback)
            if refusedCommit {
                throw DbError(.transactionAborted, "the transaction was refused a second shard: nothing of it took effect")
            }
            if failedEarlier {
                throw Across.failedBefore()
            }
            if let outcome = outcome {
                throw outcome
            }
            return
        }
        // On several shards: each seals its part, under the ticket it gave
        // the transaction when it began there, and the database is asked to
        // commit the parts, at one place in its order or none of them: all
        // at once. A shard brought the commit before the seal waits for it.
        var parts: [SealedPart] = []
        let lease: Lease
        do {
            for part in ending {
                guard let ticket = tickets[part.shard] else {
                    throw Across.unexpectedOfShard("the beginning of a transaction")
                }
                parts.append(SealedPart(shard: part.shard, ticket: ticket))
            }
            lease = try whole.acquire()
        } catch {
            // Where nothing can be asked, each shard's part is rolled back
            // and its connection given back.
            _ = Across.end(ending, .rollback)
            throw error
        }
        defer {
            lease.release()
        }
        var asks = ending.map { (lease: $0.lease, request: Request.shard(.seal)) }
        asks.append((lease: lease, request: .shard(.commit(parts))))
        var answers = Across.each(asks)
        let committed = answers.removeLast()
        var unsealed: [(shard: UInt32, lease: Lease)] = []
        var sealing: Error? = nil
        for (part, answer) in zip(ending, answers) {
            if case .success(.chunk) = answer {
                part.lease.held = false
                part.lease.release()
                continue
            }
            if sealing == nil {
                sealing = Across.firstError([answer]) ?? Across.unexpectedOfShard("the sealing of a transaction")
            }
            unsealed.append(part)
        }
        if let sealing = sealing {
            // A part not sealed is not committed: the database's answer
            // says so, and the seal's says why. What was not sealed is
            // rolled back.
            _ = Across.end(unsealed, .rollback)
            throw sealing
        }
        try Across.ok(committed.get())
    }
}
