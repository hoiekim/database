// The wire format of `docs/PROTOCOL.md`: requests written, responses read.
//
// Every message is the payload of one frame. Numbers are little-endian,
// counts and lengths are LEB128 varints, signed integers are zigzag
// varints, and every value, expression and statement starts with a tag
// byte. `protocol/fixtures/vectors.json` holds messages and the bytes the
// server's own code writes for them; the tests check this file against
// every one.

import Foundation

/// The version of the protocol this client speaks.
public let protocolVersion: UInt32 = 12
/// The largest frame either side accepts.
public let maxFrame: Int = 256 * 1024 * 1024
/// How deep expressions, queries, lists and list types may nest.
let maxDepth = 100

// MARK: - Writer

final class Writer {
    var buf: [UInt8] = []

    func u8(_ v: UInt8) {
        buf.append(v)
    }

    func flag(_ v: Bool) {
        buf.append(v ? 1 : 0)
    }

    func u16(_ v: UInt16) {
        buf.append(UInt8(truncatingIfNeeded: v))
        buf.append(UInt8(truncatingIfNeeded: v >> 8))
    }

    func u32(_ v: UInt32) {
        var rest = v
        for _ in 0..<4 {
            buf.append(UInt8(truncatingIfNeeded: rest))
            rest >>= 8
        }
    }

    func u64(_ v: UInt64) {
        var rest = v
        for _ in 0..<8 {
            buf.append(UInt8(truncatingIfNeeded: rest))
            rest >>= 8
        }
    }

    func f64(_ v: Double) {
        u64(v.bitPattern)
    }

    func varint(_ v: UInt64) {
        var rest = v
        while rest >= 0x80 {
            buf.append(UInt8(truncatingIfNeeded: rest) | 0x80)
            rest >>= 7
        }
        buf.append(UInt8(rest))
    }

    /// A count of items; an `Int` count is never negative.
    func count(_ n: Int) {
        varint(UInt64(n))
    }

    /// A signed integer, small in either direction staying short.
    func zigzag(_ v: Int64) {
        varint(UInt64(bitPattern: (v << 1) ^ (v >> 63)))
    }

    func blob(_ v: [UInt8]) {
        count(v.count)
        buf.append(contentsOf: v)
    }

    func text(_ v: String) {
        blob(Array(v.utf8))
    }

    func optText(_ v: String?) {
        if let v = v {
            u8(1)
            text(v)
        } else {
            u8(0)
        }
    }

    func texts(_ v: [String]) {
        count(v.count)
        for s in v {
            text(s)
        }
    }
}

// MARK: - Reader

final class Reader {
    let buf: [UInt8]
    var pos: Int = 0
    var depth: Int = 0

    init(_ buf: [UInt8]) {
        self.buf = buf
    }

    var remaining: Int {
        return buf.count - pos
    }

    func take(_ n: Int) throws -> [UInt8] {
        guard n <= remaining else {
            throw malformed("ends early")
        }
        let out = Array(buf[pos..<(pos + n)])
        pos += n
        return out
    }

    func u8() throws -> UInt8 {
        guard pos < buf.count else {
            throw malformed("ends early")
        }
        let v = buf[pos]
        pos += 1
        return v
    }

    func flag() throws -> Bool {
        let v = try u8()
        guard v <= 1 else {
            throw malformed("flag is neither 0 nor 1")
        }
        return v == 1
    }

    func u16() throws -> UInt16 {
        let b = try take(2)
        return UInt16(b[0]) | (UInt16(b[1]) << 8)
    }

    func u32() throws -> UInt32 {
        let b = try take(4)
        var v: UInt32 = 0
        for i in 0..<4 {
            v |= UInt32(b[i]) << UInt32(8 * i)
        }
        return v
    }

    func u64() throws -> UInt64 {
        let b = try take(8)
        var v: UInt64 = 0
        for i in 0..<8 {
            v |= UInt64(b[i]) << UInt64(8 * i)
        }
        return v
    }

    func f64() throws -> Double {
        return Double(bitPattern: try u64())
    }

    func varint() throws -> UInt64 {
        var v: UInt64 = 0
        var shift: UInt64 = 0
        while true {
            let byte = try u8()
            if shift == 63 && byte > 1 {
                throw malformed("number too large")
            }
            v |= UInt64(byte & 0x7F) << shift
            if byte & 0x80 == 0 {
                return v
            }
            shift += 7
            if shift > 63 {
                throw malformed("number too long")
            }
        }
    }

    func zigzag() throws -> Int64 {
        let v = try varint()
        return Int64(bitPattern: (v >> 1) ^ (0 &- (v & 1)))
    }

    /// A count of items that each take at least one byte, so a count
    /// larger than what is left is a lie.
    func count() throws -> Int {
        let n = try varint()
        guard n <= UInt64(remaining) else {
            throw malformed("count exceeds the message")
        }
        return Int(n)
    }

    func blob() throws -> [UInt8] {
        return try take(try count())
    }

    func text() throws -> String {
        let bytes = try blob()
        let text = String(decoding: bytes, as: UTF8.self)
        // Decoding replaces bad UTF-8; text that changed was not UTF-8.
        guard text.utf8.elementsEqual(bytes) else {
            throw malformed("text is not UTF-8")
        }
        return text
    }

    func optText() throws -> String? {
        return try flag() ? text() : nil
    }

    func texts() throws -> [String] {
        let n = try count()
        var out: [String] = []
        for _ in 0..<n {
            out.append(try text())
        }
        return out
    }

    func enter() throws {
        depth += 1
        if depth > maxDepth {
            throw malformed("nested too deeply")
        }
    }

    func leave() {
        depth -= 1
    }

    func finish() throws {
        if remaining != 0 {
            throw malformed("bytes left over")
        }
    }
}

/// `n` items read by `get`, `n` checked against the frame first.
private func getList<T>(_ r: Reader, _ get: (Reader) throws -> T) throws -> [T] {
    let n = try r.count()
    var out: [T] = []
    for _ in 0..<n {
        out.append(try get(r))
    }
    return out
}

// MARK: - Values

let tagNull: UInt8 = 0
let tagFalse: UInt8 = 1
let tagTrue: UInt8 = 2
let tagInt: UInt8 = 3
let tagFloat: UInt8 = 4
let tagDecimal: UInt8 = 5
let tagText: UInt8 = 6
let tagBytes: UInt8 = 7
let tagUuid: UInt8 = 8
let tagTimestamp: UInt8 = 9
let tagDate: UInt8 = 10
let tagJson: UInt8 = 11
let tagList: UInt8 = 12

func putValue(_ w: Writer, _ v: Value) throws {
    switch v {
    case .null:
        w.u8(tagNull)
    case .bool(let b):
        w.u8(b ? tagTrue : tagFalse)
    case .int(let i):
        w.u8(tagInt)
        w.zigzag(i)
    case .float(let d):
        w.u8(tagFloat)
        w.f64(d)
    case .decimal(let d):
        w.u8(tagDecimal)
        w.u8(d.scale)
        var low = d.magnitude.low
        var high = d.magnitude.high
        if d.negative {
            // Two's complement across both words.
            low = ~low
            high = ~high
            let sum = low.addingReportingOverflow(1)
            low = sum.partialValue
            if sum.overflow {
                high = high &+ 1
            }
        }
        w.u64(low)
        w.u64(high)
    case .text(let s):
        w.u8(tagText)
        w.text(s)
    case .bytes(let b):
        w.u8(tagBytes)
        w.blob(b)
    case .uuid(let u):
        w.u8(tagUuid)
        w.buf.append(contentsOf: uuidBytes(u))
    case .timestamp(let t):
        w.u8(tagTimestamp)
        w.zigzag(t.micros)
    case .date(let d):
        w.u8(tagDate)
        w.zigzag(Int64(d.days))
    case .json(let j):
        w.u8(tagJson)
        w.text(try j.serialized())
    case .list(let items):
        w.u8(tagList)
        w.count(items.count)
        for item in items {
            try putValue(w, item)
        }
    }
}

func uuidBytes(_ u: UUID) -> [UInt8] {
    let t = u.uuid
    return [t.0, t.1, t.2, t.3, t.4, t.5, t.6, t.7, t.8, t.9, t.10, t.11, t.12, t.13, t.14, t.15]
}

func uuidFrom(_ b: [UInt8]) -> UUID {
    return UUID(uuid: (b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]))
}

func getValue(_ r: Reader) throws -> Value {
    let tag = try r.u8()
    switch tag {
    case tagNull:
        return .null
    case tagFalse:
        return .bool(false)
    case tagTrue:
        return .bool(true)
    case tagInt:
        return .int(try r.zigzag())
    case tagFloat:
        return .float(try r.f64())
    case tagDecimal:
        let scale = try r.u8()
        var low = try r.u64()
        var high = try r.u64()
        let negative = high >> 63 == 1
        if negative {
            if high == 0x8000_0000_0000_0000 && low == 0 {
                throw malformed("decimal out of range")
            }
            low = ~low
            high = ~high
            let sum = low.addingReportingOverflow(1)
            low = sum.partialValue
            if sum.overflow {
                high = high &+ 1
            }
        }
        guard scale <= maxDecimalScale else {
            throw malformed("decimal out of range")
        }
        return .decimal(DecimalValue(negative: negative, magnitude: Magnitude128(high: high, low: low), scale: scale))
    case tagText:
        return .text(try r.text())
    case tagBytes:
        return .bytes(try r.blob())
    case tagUuid:
        return .uuid(uuidFrom(try r.take(16)))
    case tagTimestamp:
        return .timestamp(Timestamp(micros: try r.zigzag()))
    case tagDate:
        let days = try r.zigzag()
        guard let small = Int32(exactly: days) else {
            throw malformed("date out of range")
        }
        return .date(CalendarDate(days: small))
    case tagJson:
        let text = try r.text()
        do {
            return .json(try JSON.parse(text))
        } catch {
            throw malformed("invalid JSON")
        }
    case tagList:
        try r.enter()
        let items = try getList(r, getValue)
        r.leave()
        return .list(items)
    default:
        throw malformed("unknown value tag")
    }
}

// MARK: - Types

func putType(_ w: Writer, _ t: DataType) {
    switch t {
    case .bool: w.u8(1)
    case .int: w.u8(2)
    case .float: w.u8(3)
    case .decimal: w.u8(4)
    case .text: w.u8(5)
    case .bytes: w.u8(6)
    case .uuid: w.u8(7)
    case .timestamp: w.u8(8)
    case .date: w.u8(9)
    case .json: w.u8(10)
    case .list(let of):
        w.u8(11)
        putType(w, of)
    case .numeric(let precision, let scale):
        w.u8(12)
        w.u8(precision)
        w.u8(scale)
    }
}

func getType(_ r: Reader) throws -> DataType {
    let tag = try r.u8()
    switch tag {
    case 1: return .bool
    case 2: return .int
    case 3: return .float
    case 4: return .decimal
    case 5: return .text
    case 6: return .bytes
    case 7: return .uuid
    case 8: return .timestamp
    case 9: return .date
    case 10: return .json
    case 11:
        try r.enter()
        let of = try getType(r)
        r.leave()
        return .list(of)
    case 12:
        let precision = try r.u8()
        let scale = try r.u8()
        guard scale <= precision && scale <= maxDecimalScale else {
            throw malformed("decimal precision and scale do not fit")
        }
        return .numeric(precision: precision, scale: scale)
    default:
        throw malformed("unknown type tag")
    }
}

// MARK: - Expressions

func putExprs(_ w: Writer, _ exprs: [ExprNode]) throws {
    w.count(exprs.count)
    for e in exprs {
        try putExpr(w, e)
    }
}

func getExprs(_ r: Reader) throws -> [ExprNode] {
    return try getList(r, getExpr)
}

func putOptExpr(_ w: Writer, _ e: ExprNode?) throws {
    if let e = e {
        w.u8(1)
        try putExpr(w, e)
    } else {
        w.u8(0)
    }
}

func getOptExpr(_ r: Reader) throws -> ExprNode? {
    return try r.flag() ? getExpr(r) : nil
}

func putExpr(_ w: Writer, _ e: ExprNode) throws {
    switch e {
    case .lit(let v):
        w.u8(1)
        try putValue(w, v)
    case .column(let table, let name):
        w.u8(2)
        w.optText(table)
        w.text(name)
    case .excluded(let name):
        w.u8(3)
        w.text(name)
    case .old(let name):
        w.u8(4)
        w.text(name)
    case .depth:
        w.u8(5)
    case .rank:
        w.u8(6)
    case .not(let inner):
        w.u8(7)
        try putExpr(w, inner)
    case .and(let parts):
        w.u8(8)
        try putExprs(w, parts)
    case .or(let parts):
        w.u8(9)
        try putExprs(w, parts)
    case .cmp(let op, let left, let right):
        w.u8(10)
        w.u8(op.rawValue)
        try putExpr(w, left)
        try putExpr(w, right)
    case .isNull(let inner, let negated):
        w.u8(11)
        w.flag(negated)
        try putExpr(w, inner)
    case .inList(let inner, let list, let negated):
        w.u8(12)
        w.flag(negated)
        try putExpr(w, inner)
        try putExpr(w, list)
    case .like(let inner, let pattern, let caseInsensitive, let negated):
        w.u8(13)
        w.flag(caseInsensitive)
        w.flag(negated)
        try putExpr(w, inner)
        try putExpr(w, pattern)
    case .arith(let op, let left, let right):
        w.u8(14)
        w.u8(op.rawValue)
        try putExpr(w, left)
        try putExpr(w, right)
    case .neg(let inner):
        w.u8(15)
        try putExpr(w, inner)
    case .call(let fn, let args):
        w.u8(16)
        w.u16(fn.rawValue)
        try putExprs(w, args)
    case .caseWhen(let branches, let otherwise):
        w.u8(17)
        w.count(branches.count)
        for branch in branches {
            try putExpr(w, branch.condition)
            try putExpr(w, branch.value)
        }
        try putOptExpr(w, otherwise)
    case .cast(let inner, let to, let lenient):
        w.u8(18)
        w.flag(lenient)
        putType(w, to)
        try putExpr(w, inner)
    case .listOf(let items):
        w.u8(19)
        try putExprs(w, items)
    case .agg(let fn, let arg, let filter, let distinct):
        w.u8(20)
        w.u8(fn.rawValue)
        w.flag(distinct)
        try putOptExpr(w, arg)
        try putOptExpr(w, filter)
    case .subquery(let kind, let query):
        w.u8(21)
        w.u8(kind.rawValue)
        try putQuery(w, query)
    case .param(let n):
        w.u8(22)
        w.varint(UInt64(n))
    }
}

func getExpr(_ r: Reader) throws -> ExprNode {
    try r.enter()
    let tag = try r.u8()
    let e: ExprNode
    switch tag {
    case 1:
        e = .lit(try getValue(r))
    case 2:
        let table = try r.optText()
        let name = try r.text()
        e = .column(table: table, name: name)
    case 3:
        e = .excluded(try r.text())
    case 4:
        e = .old(try r.text())
    case 5:
        e = .depth
    case 6:
        e = .rank
    case 7:
        e = .not(try getExpr(r))
    case 8:
        e = .and(try getExprs(r))
    case 9:
        e = .or(try getExprs(r))
    case 10:
        guard let op = CmpOp(rawValue: try r.u8()) else {
            throw malformed("unknown comparison")
        }
        let left = try getExpr(r)
        let right = try getExpr(r)
        e = .cmp(op, left, right)
    case 11:
        let negated = try r.flag()
        e = .isNull(try getExpr(r), negated: negated)
    case 12:
        let negated = try r.flag()
        let inner = try getExpr(r)
        let list = try getExpr(r)
        e = .inList(inner, list: list, negated: negated)
    case 13:
        let caseInsensitive = try r.flag()
        let negated = try r.flag()
        let inner = try getExpr(r)
        let pattern = try getExpr(r)
        e = .like(inner, pattern: pattern, caseInsensitive: caseInsensitive, negated: negated)
    case 14:
        guard let op = ArithOp(rawValue: try r.u8()) else {
            throw malformed("unknown operator")
        }
        let left = try getExpr(r)
        let right = try getExpr(r)
        e = .arith(op, left, right)
    case 15:
        e = .neg(try getExpr(r))
    case 16:
        guard let fn = Func(rawValue: try r.u16()) else {
            throw malformed("unknown function")
        }
        e = .call(fn, try getExprs(r))
    case 17:
        let n = try r.count()
        var branches: [CaseBranch] = []
        for _ in 0..<n {
            let condition = try getExpr(r)
            let value = try getExpr(r)
            branches.append(CaseBranch(condition, value))
        }
        e = .caseWhen(branches, otherwise: try getOptExpr(r))
    case 18:
        let lenient = try r.flag()
        let to = try getType(r)
        e = .cast(try getExpr(r), to: to, lenient: lenient)
    case 19:
        e = .listOf(try getExprs(r))
    case 20:
        guard let fn = AggFunc(rawValue: try r.u8()) else {
            throw malformed("unknown aggregate")
        }
        let distinct = try r.flag()
        let arg = try getOptExpr(r)
        let filter = try getOptExpr(r)
        e = .agg(fn, arg: arg, filter: filter, distinct: distinct)
    case 21:
        guard let kind = SubqueryKind(rawValue: try r.u8()) else {
            throw malformed("unknown subquery kind")
        }
        e = .subquery(kind, try getQuery(r))
    case 22:
        let n = try r.varint()
        guard n <= UInt64(UInt32.max) else {
            throw malformed("a parameter number past 32 bits")
        }
        e = .param(UInt32(n))
    default:
        throw malformed("unknown expression tag")
    }
    r.leave()
    return e
}

// MARK: - Queries

func putSelect(_ w: Writer, _ s: Select) throws {
    w.text(s.name)
    try putExpr(w, s.expr)
}

func getSelect(_ r: Reader) throws -> Select {
    let name = try r.text()
    return Select(name, try getExpr(r))
}

func putSelects(_ w: Writer, _ items: [Select]) throws {
    w.count(items.count)
    for s in items {
        try putSelect(w, s)
    }
}

func getSelects(_ r: Reader) throws -> [Select] {
    return try getList(r, getSelect)
}

func putBound(_ w: Writer, _ b: BoundSpec) throws {
    switch b {
    case .unbounded:
        w.u8(0)
    case .included(let values):
        w.u8(1)
        try putExprs(w, values)
    case .excluded(let values):
        w.u8(2)
        try putExprs(w, values)
    }
}

func getBound(_ r: Reader) throws -> BoundSpec {
    switch try r.u8() {
    case 0:
        return .unbounded
    case 1:
        return .included(try getExprs(r))
    case 2:
        return .excluded(try getExprs(r))
    default:
        throw malformed("unknown bound")
    }
}

func putRanges(_ w: Writer, _ ranges: [KeyRangeSpec]) throws {
    w.count(ranges.count)
    for k in ranges {
        try putBound(w, k.lower)
        try putBound(w, k.upper)
        w.flag(k.nulls)
    }
}

func getRange(_ r: Reader) throws -> KeyRangeSpec {
    let lower = try getBound(r)
    let upper = try getBound(r)
    return KeyRangeSpec(lower: lower, upper: upper, nulls: try r.flag())
}

func putAccess(_ w: Writer, _ a: Access) throws {
    switch a {
    case .primary(let ranges, let reverse):
        w.u8(1)
        w.flag(reverse)
        try putRanges(w, ranges)
    case .index(let index, let ranges, let reverse):
        w.u8(2)
        w.text(index)
        w.flag(reverse)
        try putRanges(w, ranges)
    case .walk(let walk):
        w.u8(3)
        w.count(walk.start.count)
        for key in walk.start {
            try putExprs(w, key)
        }
        w.text(walk.parent)
        w.u8(walk.direction.rawValue)
        w.optText(walk.index)
        try putOptExpr(w, walk.prune)
        try putOptExpr(w, walk.stop)
        w.u32(walk.maxDepth)
    case .search(let search):
        w.u8(4)
        w.text(search.index)
        try putExprs(w, search.prefix)
        try putExpr(w, search.query)
        w.flag(search.matchPrefix)
    case .whole:
        w.u8(5)
    }
}

func getAccess(_ r: Reader) throws -> Access {
    switch try r.u8() {
    case 1:
        let reverse = try r.flag()
        return .primary(ranges: try getList(r, getRange), reverse: reverse)
    case 2:
        let index = try r.text()
        let reverse = try r.flag()
        return .index(index, ranges: try getList(r, getRange), reverse: reverse)
    case 3:
        let start = try getList(r, getExprs)
        let parent = try r.text()
        guard let direction = Direction(rawValue: try r.u8()) else {
            throw malformed("unknown direction")
        }
        let index = try r.optText()
        let prune = try getOptExpr(r)
        let stop = try getOptExpr(r)
        let maxDepth = try r.u32()
        return .walk(WalkSpec(start: start, parent: parent, direction: direction, index: index, prune: prune, stop: stop, maxDepth: maxDepth))
    case 4:
        let index = try r.text()
        let prefix = try getExprs(r)
        let query = try getExpr(r)
        return .search(SearchSpec(index: index, prefix: prefix, query: query, matchPrefix: try r.flag()))
    case 5:
        return .whole
    default:
        throw malformed("unknown access")
    }
}

func putQuery(_ w: Writer, _ q: QuerySpec) throws {
    w.text(q.table)
    w.optText(q.alias)
    try putAccess(w, q.access)
    w.count(q.joins.count)
    for join in q.joins {
        w.u8(join.kind.rawValue)
        try putQuery(w, join.query)
    }
    if let unnest = q.unnest {
        w.u8(1)
        try putSelect(w, unnest)
    } else {
        w.u8(0)
    }
    try putOptExpr(w, q.filter)
    try putExprs(w, q.groupBy)
    try putOptExpr(w, q.having)
    w.count(q.orderBy.count)
    for order in q.orderBy {
        try putExpr(w, order.expr)
        w.flag(order.desc)
        if let last = order.nullsLast {
            w.u8(last ? 2 : 1)
        } else {
            w.u8(0)
        }
    }
    w.varint(q.offset)
    if let limit = q.limit {
        w.u8(1)
        w.varint(limit)
    } else {
        w.u8(0)
    }
    try putSelects(w, q.select)
    w.flag(q.distinct)
    w.flag(q.withTotal)
}

private func getJoin(_ r: Reader) throws -> JoinSpec {
    guard let kind = JoinKind(rawValue: try r.u8()) else {
        throw malformed("unknown join kind")
    }
    return JoinSpec(kind, try getQuery(r))
}

private func getOrder(_ r: Reader) throws -> OrderSpec {
    let expr = try getExpr(r)
    let desc = try r.flag()
    let nulls = try r.u8()
    switch nulls {
    case 0:
        return OrderSpec(expr, desc: desc, nullsLast: nil)
    case 1:
        return OrderSpec(expr, desc: desc, nullsLast: false)
    case 2:
        return OrderSpec(expr, desc: desc, nullsLast: true)
    default:
        throw malformed("unknown null order")
    }
}

func getQuery(_ r: Reader) throws -> QuerySpec {
    try r.enter()
    let table = try r.text()
    let alias = try r.optText()
    let access = try getAccess(r)
    let joins = try getList(r, getJoin)
    let unnest: Select? = try r.flag() ? getSelect(r) : nil
    let filter = try getOptExpr(r)
    let groupBy = try getExprs(r)
    let having = try getOptExpr(r)
    let orderBy = try getList(r, getOrder)
    let offset = try r.varint()
    let limit: UInt64? = try r.flag() ? r.varint() : nil
    let select = try getSelects(r)
    let distinct = try r.flag()
    let withTotal = try r.flag()
    r.leave()
    return QuerySpec(table: table, alias: alias, access: access, joins: joins, unnest: unnest, filter: filter, groupBy: groupBy, having: having, orderBy: orderBy, offset: offset, limit: limit, select: select, distinct: distinct, withTotal: withTotal)
}

// MARK: - Writes

private func putAssigns(_ w: Writer, _ assigns: [Assign]) throws {
    w.count(assigns.count)
    for a in assigns {
        w.text(a.column)
        try putExpr(w, a.value)
    }
}

private func getAssign(_ r: Reader) throws -> Assign {
    let column = try r.text()
    return Assign(column, try getExpr(r))
}

func putInsert(_ w: Writer, _ i: InsertSpec) throws {
    w.text(i.table)
    w.texts(i.columns)
    switch i.source {
    case .rows(let rows):
        w.u8(0)
        w.count(rows.count)
        for row in rows {
            try putExprs(w, row)
        }
    case .query(let query):
        w.u8(1)
        try putQuery(w, query)
    }
    switch i.onConflict {
    case .fail:
        w.u8(0)
    case .doNothing(let target):
        w.u8(1)
        w.optText(target)
    case .update(let target, let set, let filter):
        w.u8(2)
        w.text(target)
        try putAssigns(w, set)
        try putOptExpr(w, filter)
    }
    try putSelects(w, i.returning)
}

func getInsert(_ r: Reader) throws -> InsertSpec {
    let table = try r.text()
    let columns = try r.texts()
    let source: InsertSource
    switch try r.u8() {
    case 0:
        source = .rows(try getList(r, getExprs))
    case 1:
        source = .query(try getQuery(r))
    default:
        throw malformed("unknown insert source")
    }
    let onConflict: OnConflictSpec
    switch try r.u8() {
    case 0:
        onConflict = .fail
    case 1:
        onConflict = .doNothing(target: try r.optText())
    case 2:
        let target = try r.text()
        let set = try getList(r, getAssign)
        onConflict = .update(target: target, set: set, filter: try getOptExpr(r))
    default:
        throw malformed("unknown conflict action")
    }
    return InsertSpec(table: table, columns: columns, source: source, onConflict: onConflict, returning: try getSelects(r))
}

func putUpdate(_ w: Writer, _ u: UpdateSpec) throws {
    try putQuery(w, u.rows)
    try putAssigns(w, u.set)
    try putSelects(w, u.returning)
}

func getUpdate(_ r: Reader) throws -> UpdateSpec {
    let rows = try getQuery(r)
    let set = try getList(r, getAssign)
    return UpdateSpec(rows: rows, set: set, returning: try getSelects(r))
}

func putDelete(_ w: Writer, _ d: DeleteSpec) throws {
    try putQuery(w, d.rows)
    try putSelects(w, d.returning)
}

func getDelete(_ r: Reader) throws -> DeleteSpec {
    let rows = try getQuery(r)
    return DeleteSpec(rows: rows, returning: try getSelects(r))
}

// MARK: - Schema

/// In a column's last byte: it numbers rows.
let columnAutoIncrement: UInt8 = 1
/// In a column's last byte: a `keepStart` follows.
let columnKeepStart: UInt8 = 2

/// A column ends in a byte of flags (from version 5): bit 0 is
/// `autoIncrement`, bit 1 a `keepStart` that follows as a varint. A
/// column without `keepStart` is the byte it was in version 2, 0 or 1.
func putColumn(_ w: Writer, _ c: ColumnSpec) throws {
    w.text(c.name)
    putType(w, c.type)
    w.flag(c.nullable)
    try putOptExpr(w, c.defaultValue)
    var flags: UInt8 = 0
    if c.autoIncrement {
        flags |= columnAutoIncrement
    }
    if c.keepStart > 0 {
        flags |= columnKeepStart
    }
    w.u8(flags)
    if c.keepStart > 0 {
        w.varint(UInt64(c.keepStart))
    }
}

func getColumn(_ r: Reader) throws -> ColumnSpec {
    let name = try r.text()
    let type = try getType(r)
    let nullable = try r.flag()
    let defaultValue = try getOptExpr(r)
    let flags = try r.u8()
    guard flags & ~(columnAutoIncrement | columnKeepStart) == 0 else {
        throw malformed("a column has a setting this version does not know")
    }
    var keepStart: UInt32 = 0
    if flags & columnKeepStart != 0 {
        let bytes = try r.varint()
        guard bytes > 0 && bytes <= UInt64(UInt32.max) else {
            throw malformed("a column keeps a start of no length, or of too great a one")
        }
        keepStart = UInt32(bytes)
    }
    return ColumnSpec(
        name: name,
        type: type,
        nullable: nullable,
        defaultValue: defaultValue,
        autoIncrement: flags & columnAutoIncrement != 0,
        keepStart: keepStart
    )
}

func putIndex(_ w: Writer, _ i: IndexSpec) throws {
    w.text(i.name)
    w.count(i.keys.count)
    for key in i.keys {
        try putExpr(w, key.expr)
        w.flag(key.desc)
        w.flag(key.each)
    }
    w.flag(i.unique)
    try putOptExpr(w, i.filter)
    switch i.kind {
    case .ordered:
        w.u8(0)
    case .fullText(let config, let fields):
        w.u8(1)
        w.u8(config.rawValue)
        w.count(fields.count)
        for field in fields {
            try putExpr(w, field.expr)
            w.f64(field.weight)
        }
    case .summary(let names, let totals):
        w.u8(2)
        w.texts(names)
        w.count(totals.count)
        for total in totals {
            w.text(total.name)
            try putExpr(w, total.expr)
        }
    }
}

private func getIndexKey(_ r: Reader) throws -> IndexKey {
    let expr = try getExpr(r)
    let desc = try r.flag()
    return IndexKey(expr, desc: desc, each: try r.flag())
}

private func getTextField(_ r: Reader) throws -> TextField {
    let expr = try getExpr(r)
    return TextField(expr, weight: try r.f64())
}

private func getSummaryTotal(_ r: Reader) throws -> SummaryTotal {
    let name = try r.text()
    return SummaryTotal(name, try getExpr(r))
}

func getIndex(_ r: Reader) throws -> IndexSpec {
    let name = try r.text()
    let keys = try getList(r, getIndexKey)
    let unique = try r.flag()
    let filter = try getOptExpr(r)
    switch try r.u8() {
    case 0:
        return IndexSpec(name: name, keys: keys, unique: unique, filter: filter, kind: .ordered)
    case 1:
        guard let config = TextConfig(rawValue: try r.u8()) else {
            throw malformed("unknown text config")
        }
        let fields = try getList(r, getTextField)
        return IndexSpec(name: name, keys: keys, unique: unique, filter: filter, kind: .fullText(config, fields: fields))
    case 2:
        let names = try r.texts()
        let totals = try getList(r, getSummaryTotal)
        return IndexSpec(name: name, keys: keys, unique: unique, filter: filter, kind: .summary(names: names, totals: totals))
    default:
        throw malformed("unknown index kind")
    }
}

private func getForeignKey(_ r: Reader) throws -> ForeignKey {
    let name = try r.text()
    let columns = try r.texts()
    let refTable = try r.text()
    let refColumns = try r.texts()
    guard let onDelete = OnDelete(rawValue: try r.u8()) else {
        throw malformed("unknown delete action")
    }
    return ForeignKey(name: name, columns: columns, refTable: refTable, refColumns: refColumns, onDelete: onDelete)
}

private func getCheck(_ r: Reader) throws -> Check {
    let name = try r.text()
    return Check(name: name, expr: try getExpr(r))
}

func putTable(_ w: Writer, _ t: TableSpec) throws {
    w.text(t.name)
    w.count(t.columns.count)
    for c in t.columns {
        try putColumn(w, c)
    }
    w.texts(t.primaryKey)
    w.count(t.indexes.count)
    for i in t.indexes {
        try putIndex(w, i)
    }
    w.count(t.foreignKeys.count)
    for fk in t.foreignKeys {
        w.text(fk.name)
        w.texts(fk.columns)
        w.text(fk.refTable)
        w.texts(fk.refColumns)
        w.u8(fk.onDelete.rawValue)
    }
    w.count(t.checks.count)
    for c in t.checks {
        w.text(c.name)
        try putExpr(w, c.expr)
    }
    w.flag(t.volatile)
}

func getTable(_ r: Reader) throws -> TableSpec {
    let name = try r.text()
    let columns = try getList(r, getColumn)
    let primaryKey = try r.texts()
    let indexes = try getList(r, getIndex)
    let foreignKeys = try getList(r, getForeignKey)
    let checks = try getList(r, getCheck)
    let volatile = try r.flag()
    return TableSpec(name: name, columns: columns, primaryKey: primaryKey, indexes: indexes, foreignKeys: foreignKeys, checks: checks, volatile: volatile)
}

// MARK: - Messages

let kHello: UInt8 = 1
let kPing: UInt8 = 2
let kBegin: UInt8 = 3
let kCommit: UInt8 = 4
let kRollback: UInt8 = 5
let kSavepoint: UInt8 = 6
let kRollbackTo: UInt8 = 7
let kRelease: UInt8 = 8
let kQuery: UInt8 = 9
let kInsert: UInt8 = 10
let kUpdate: UInt8 = 11
let kDelete: UInt8 = 12
let kDdl: UInt8 = 13
let kDescribe: UInt8 = 14
let kLock: UInt8 = 15
let kUnlock: UInt8 = 16
let kNow: UInt8 = 17
let kAdmin: UInt8 = 18
let kPrepared: UInt8 = 19
let kBeginWith: UInt8 = 20
let kBatch: UInt8 = 21
let kExplain: UInt8 = 22
let kShard: UInt8 = 23

private func putDdl(_ w: Writer, _ d: DdlRequest) throws {
    switch d {
    case .createTable(let table, let ifNotExists):
        w.u8(1)
        try putTable(w, table)
        w.flag(ifNotExists)
    case .dropTable(let name, let ifExists):
        w.u8(2)
        w.text(name)
        w.flag(ifExists)
    case .addColumn(let table, let column, let ifNotExists):
        w.u8(3)
        w.text(table)
        try putColumn(w, column)
        w.flag(ifNotExists)
    case .dropColumn(let table, let column, let ifExists):
        w.u8(4)
        w.text(table)
        w.text(column)
        w.flag(ifExists)
    case .createIndex(let table, let index, let ifNotExists):
        w.u8(5)
        w.text(table)
        try putIndex(w, index)
        w.flag(ifNotExists)
    case .dropIndex(let table, let index, let ifExists):
        w.u8(6)
        w.text(table)
        w.text(index)
        w.flag(ifExists)
    }
}

private func putAdmin(_ w: Writer, _ a: AdminRequest) {
    switch a {
    case .createDatabase(let name, let password, let ifNotExists):
        w.u8(1)
        w.text(name)
        w.text(password)
        w.flag(ifNotExists)
    case .dropDatabase(let name, let ifExists):
        w.u8(2)
        w.text(name)
        w.flag(ifExists)
    case .setPassword(let name, let password):
        w.u8(3)
        w.text(name)
        w.text(password)
    case .listDatabases:
        w.u8(4)
    case .checkpoint:
        w.u8(5)
    case .check:
        w.u8(6)
    case .stats:
        w.u8(7)
    case .dump(let databases):
        w.u8(8)
        w.texts(databases)
    case .restoreBegin(let replace):
        w.u8(9)
        w.flag(replace)
    case .restoreChunk(let chunk):
        w.u8(10)
        w.blob(chunk)
    case .restoreEnd:
        w.u8(11)
    case .createRole(let name, let password, let ifNotExists):
        w.u8(12)
        w.text(name)
        w.text(password)
        w.flag(ifNotExists)
    case .dropRole(let name, let ifExists):
        w.u8(13)
        w.text(name)
        w.flag(ifExists)
    case .setRolePassword(let name, let password):
        w.u8(14)
        w.text(name)
        w.text(password)
    case .grant(let role, let table, let rights):
        w.u8(15)
        w.text(role)
        w.optText(table)
        w.u8(rights)
    case .revoke(let role, let table, let rights):
        w.u8(16)
        w.text(role)
        w.optText(table)
        w.u8(rights)
    case .listRoles:
        w.u8(17)
    case .base(let databases):
        w.u8(18)
        w.texts(databases)
    case .archive(let history, let commits):
        w.u8(19)
        w.text(history)
        w.flag(commits)
    case .recover(let from, let to, let target, let replace, let password):
        w.u8(20)
        w.text(from)
        putMoment(w, to)
        w.text(target)
        w.flag(replace)
        w.text(password)
    case .hold(let name):
        w.u8(21)
        w.text(name)
    case .attach(let name, let force):
        w.u8(22)
        w.text(name)
        w.flag(force)
    case .detach(let name):
        w.u8(23)
        w.text(name)
    case .createSharded(let name, let password, let shards, let ifNotExists):
        w.u8(24)
        w.text(name)
        w.text(password)
        w.varint(UInt64(shards))
        w.flag(ifNotExists)
    case .shard(let name, let shards, let tables):
        w.u8(25)
        w.text(name)
        w.varint(UInt64(shards))
        w.varint(UInt64(tables.count))
        for keys in tables {
            w.text(keys.table)
            w.texts(keys.columns)
        }
    }
}

private func putShard(_ w: Writer, _ s: ShardRequest) throws {
    switch s {
    case .map:
        w.u8(1)
    case .createTable(let table, let key, let ifNotExists):
        w.u8(2)
        try putTable(w, table)
        w.varint(UInt64(key))
        w.flag(ifNotExists)
    case .begin(let at):
        w.u8(6)
        w.flag(at != nil)
        if let at = at {
            w.zigzag(at)
        }
    case .beginWith(let at, let statement):
        w.u8(13)
        w.flag(at != nil)
        if let at = at {
            w.zigzag(at)
        }
        w.flag(statement != nil)
        if let statement = statement {
            try putRequest(w, statement)
        }
    case .seal:
        w.u8(7)
    case .commit(let parts):
        w.u8(8)
        w.varint(UInt64(parts.count))
        for part in parts {
            w.varint(UInt64(part.shard))
            w.blob(part.ticket)
        }
    }
}

private func putMoment(_ w: Writer, _ moment: Moment) {
    switch moment {
    case .end:
        w.u8(0)
    case .time(let at):
        w.u8(1)
        w.zigzag(at.micros)
    case .position(let generation, let offset):
        w.u8(2)
        w.varint(generation)
        w.varint(offset)
    }
}

/// A request as the payload of one frame: how long the server may spend
/// on it, in milliseconds (0 for no limit beyond the server's own), then
/// the request.
func encodeRequest(_ request: Request, timeoutMs: UInt64) throws -> [UInt8] {
    let w = Writer()
    w.varint(timeoutMs)
    try putRequest(w, request)
    return w.buf
}

/// A request without its `timeout_ms`: its tag and its fields, as one
/// stands inside another.
private func putRequest(_ w: Writer, _ request: Request) throws {
    switch request {
    case .hello(let version, let database, let password, let client):
        w.u8(kHello)
        w.u32(version)
        w.text(database)
        w.text(password)
        w.text(client)
    case .ping:
        w.u8(kPing)
    case .begin(let txn, let lockWaitMs):
        w.u8(kBegin)
        w.u8(txn.rawValue)
        w.varint(lockWaitMs)
    case .commit:
        w.u8(kCommit)
    case .rollback:
        w.u8(kRollback)
    case .savepoint(let name):
        w.u8(kSavepoint)
        w.text(name)
    case .rollbackTo(let name):
        w.u8(kRollbackTo)
        w.text(name)
    case .release(let name):
        w.u8(kRelease)
        w.text(name)
    case .query(let q):
        w.u8(kQuery)
        try putQuery(w, q)
    case .insert(let i):
        w.u8(kInsert)
        try putInsert(w, i)
    case .update(let u):
        w.u8(kUpdate)
        try putUpdate(w, u)
    case .delete(let d):
        w.u8(kDelete)
        try putDelete(w, d)
    case .ddl(let d):
        w.u8(kDdl)
        try putDdl(w, d)
    case .describe:
        w.u8(kDescribe)
    case .lock(let name, let waitMs):
        w.u8(kLock)
        w.text(name)
        w.varint(waitMs)
    case .unlock(let name):
        w.u8(kUnlock)
        w.text(name)
    case .now:
        w.u8(kNow)
    case .admin(let a):
        w.u8(kAdmin)
        putAdmin(w, a)
    case .prepared(let id, let statement, let params):
        w.u8(kPrepared)
        w.varint(id)
        if let statement = statement {
            w.u8(1)
            try putRequest(w, statement)
        } else {
            w.u8(0)
        }
        w.count(params.count)
        for value in params {
            try putValue(w, value)
        }
    case .beginWith(let txn, let lockWaitMs, let statement):
        w.u8(kBeginWith)
        w.u8(txn.rawValue)
        w.varint(lockWaitMs)
        try putRequest(w, statement)
    case .batch(let items):
        w.u8(kBatch)
        w.count(items.count)
        for item in items {
            try putRequest(w, item.statement)
            if let expect = item.expect {
                w.u8(1)
                w.varint(expect)
            } else {
                w.u8(0)
            }
        }
    case .explain(let statement):
        w.u8(kExplain)
        try putRequest(w, statement)
    case .shard(let s):
        w.u8(kShard)
        try putShard(w, s)
    }
}

let rOk: UInt8 = 1
let rHello: UInt8 = 2
let rRows: UInt8 = 3
let rTables: UInt8 = 4
let rFlag: UInt8 = 5
let rTime: UInt8 = 6
let rNames: UInt8 = 7
let rText: UInt8 = 8
let rChunk: UInt8 = 9
let rError: UInt8 = 10

/// Reads the payload of one frame from the server.
func decodeResponse(_ frame: [UInt8]) throws -> Response {
    let r = Reader(frame)
    let tag = try r.u8()
    let response: Response
    switch tag {
    case rOk:
        response = .ok
    case rHello:
        let version = try r.u32()
        response = .hello(version: version, server: try r.text())
    case rRows:
        let more = try r.flag()
        let columns = try r.texts()
        let affected = try r.varint()
        let total: UInt64? = try r.flag() ? r.varint() : nil
        let n = try r.varint()
        let width = columns.count
        var rows: [[Value]] = []
        var i: UInt64 = 0
        while i < n {
            var row: [Value] = []
            for _ in 0..<width {
                row.append(try getValue(r))
            }
            rows.append(row)
            // A row of no columns takes no bytes, so its count cannot be
            // checked against the frame.
            if width == 0 && rows.count > 1_000_000 {
                throw malformed("too many empty rows")
            }
            i += 1
        }
        response = .rows(RowSet(columns: columns, rows: rows, affected: affected, total: total), more: more)
    case rTables:
        response = .tables(try getList(r, getTable))
    case rFlag:
        response = .flag(try r.flag())
    case rTime:
        response = .time(try r.zigzag())
    case rNames:
        response = .names(try r.texts())
    case rText:
        response = .text(try r.text())
    case rChunk:
        response = .chunk(try r.blob())
    case rError:
        let code = ErrorCode.fromWire(try r.u8())
        let message = try r.text()
        let constraint = try r.optText()
        let table = try r.optText()
        response = .error(DbError(code, message, constraint: constraint, table: table))
    default:
        throw malformed("unknown response")
    }
    try r.finish()
    return response
}
