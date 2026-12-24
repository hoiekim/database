// Requests as plain data: what the builders make and the codec writes.
//
// Each type here is one structure of `docs/PROTOCOL.md`, field for
// field. The fluent builders (`Query`, `Insert`, `col` and the rest)
// produce these; `describe()` returns them. They hold no behaviour.

import Foundation

// MARK: - Enums

public enum CmpOp: UInt8, CaseIterable {
    case eq = 0
    case ne = 1
    case lt = 2
    case le = 3
    case gt = 4
    case ge = 5
    /// Not equal, where NULL counts as a value: never NULL itself.
    case isDistinctFrom = 6
    case isNotDistinctFrom = 7
}

public enum ArithOp: UInt8, CaseIterable {
    case add = 0
    case sub = 1
    case mul = 2
    case div = 3
    case mod = 4
}

public enum AggFunc: UInt8, CaseIterable {
    /// Rows, or non-NULL values when given an argument.
    case count = 0
    case sum = 1
    case min = 2
    case max = 3
    case avg = 4
    /// The values as a list, in the order the rows were read.
    case collect = 5
    case boolOr = 6
    case boolAnd = 7
}

public enum SubqueryKind: UInt8, CaseIterable {
    /// The first column of the first row, or NULL if there is none.
    case scalar = 0
    /// Whether there is any row.
    case exists = 1
    /// The first column of every row, as a list.
    case list = 2
}

/// The functions an expression can call. `docs/PROTOCOL.md` says what
/// each takes and gives.
public enum Func: UInt16, CaseIterable {
    case lower = 1
    case upper = 2
    case length = 3
    case octetLength = 4
    case trim = 5
    case left = 6
    case substr = 7
    case substrBytes = 8
    case strpos = 9
    case concat = 10
    case replace = 11
    case hex = 12
    case similarity = 13
    case abs = 20
    case ceil = 21
    case floor = 22
    case round = 23
    case power = 24
    case least = 25
    case greatest = 26
    case sign = 27
    case coalesce = 30
    case nullif = 31
    case now = 40
    case parseTimestamp = 41
    case randomUuid = 42
    case datePart = 43
    case jsonGet = 50
    case jsonGetText = 51
    case jsonTypeof = 52
    case jsonLen = 53
    case jsonContains = 54
    case jsonHasKey = 55
    case jsonHasAny = 56
    case jsonHasAll = 57
    case jsonMerge = 58
    case jsonStripNulls = 59
    case jsonRemove = 60
    case jsonElems = 61
    case jsonPluck = 62
    case jsonArray = 63
    case jsonObject = 64
    case toJson = 65
    case jsonTexts = 66
    case listLen = 80
    case listOverlaps = 81
    case listConcat = 82
    case listDistinct = 83
    case listPosition = 84
    case matches = 90
    case matchRank = 91
    case headline = 92
}

public enum Direction: UInt8, CaseIterable {
    /// From a row to its parent, and on up.
    case up = 0
    /// From a row to its children, and on down.
    case down = 1
}

public enum JoinKind: UInt8, CaseIterable {
    /// Rows without a match are dropped.
    case inner = 0
    /// Rows without a match are kept, with NULL for the joined columns.
    case left = 1
}

public enum OnDelete: UInt8, CaseIterable {
    /// Refuse to delete a parent that still has children.
    case restrict = 0
    /// Delete the children with it.
    case cascade = 1
    /// Set the children's columns to NULL.
    case setNull = 2
}

public enum TextConfig: UInt8, CaseIterable {
    /// Runs of letters and digits, lower-cased.
    case simple = 0
    /// The same, without common English words and endings.
    case english = 1
}

public enum TxnKind: UInt8, CaseIterable {
    /// It only reads: one moment of the database, and it holds up nobody.
    case read = 0
    /// It is the database's one writer from its beginning to its end.
    case exclusive = 1
    /// It may write, and runs beside other writers on a copy of its own.
    case optimistic = 2
}

// MARK: - Types

/// A column's type: `.int`, `.list(.text)`, `.numeric(precision: 15, scale: 2)`.
public indirect enum DataType: Equatable {
    case bool
    case int
    case float
    /// A decimal with no fixed precision or scale.
    case decimal
    case text
    case bytes
    case uuid
    case timestamp
    case date
    case json
    case list(DataType)
    /// SQL's `NUMERIC(precision, scale)`.
    case numeric(precision: UInt8, scale: UInt8)

    public var name: String {
        switch self {
        case .bool: return "bool"
        case .int: return "int"
        case .float: return "float"
        case .decimal: return "decimal"
        case .text: return "text"
        case .bytes: return "bytes"
        case .uuid: return "uuid"
        case .timestamp: return "timestamp"
        case .date: return "date"
        case .json: return "json"
        case .list(let of): return "list of \(of.name)"
        case .numeric(let precision, let scale): return "decimal(\(precision), \(scale))"
        }
    }
}

// MARK: - Expressions

/// One branch of a `CASE`: when `condition` holds, `value`.
public struct CaseBranch: Equatable {
    public var condition: ExprNode
    public var value: ExprNode

    public init(_ condition: ExprNode, _ value: ExprNode) {
        self.condition = condition
        self.value = value
    }
}

/// An expression as the wire carries it. `Expr` wraps one with the
/// methods that build bigger ones.
public indirect enum ExprNode: Equatable {
    /// A constant.
    case lit(Value)
    /// A column, optionally of one named table of the query.
    case column(table: String?, name: String)
    /// In an upsert's update: the row that could not be inserted.
    case excluded(String)
    /// In an update's `RETURNING`: the column as it was before.
    case old(String)
    /// In a walk: how many steps from the start the row is.
    case depth
    /// In a search: how well the row matches.
    case rank
    case not(ExprNode)
    case and([ExprNode])
    case or([ExprNode])
    case cmp(CmpOp, ExprNode, ExprNode)
    case isNull(ExprNode, negated: Bool)
    case inList(ExprNode, list: ExprNode, negated: Bool)
    case like(ExprNode, pattern: ExprNode, caseInsensitive: Bool, negated: Bool)
    case arith(ArithOp, ExprNode, ExprNode)
    case neg(ExprNode)
    case call(Func, [ExprNode])
    case caseWhen([CaseBranch], otherwise: ExprNode?)
    case cast(ExprNode, to: DataType, lenient: Bool)
    case listOf([ExprNode])
    case agg(AggFunc, arg: ExprNode?, filter: ExprNode?, distinct: Bool)
    case subquery(SubqueryKind, QuerySpec)
    /// The value given for this number when a prepared statement is run:
    /// see `param`.
    case param(UInt32)
}

extension ExprNode: Expressible {
    public var exprNode: ExprNode {
        return self
    }
}

// MARK: - Queries

/// An output column: its name, and what it holds.
public struct Select: Equatable {
    public var name: String
    public var expr: ExprNode

    public init(_ name: String, _ expr: ExprNode) {
        self.name = name
        self.expr = expr
    }
}

public struct OrderSpec: Equatable {
    public var expr: ExprNode
    public var desc: Bool
    /// nil for the default (NULLs last ascending, first descending),
    /// true for NULLs last, false for NULLs first.
    public var nullsLast: Bool?

    public init(_ expr: ExprNode, desc: Bool = false, nullsLast: Bool? = nil) {
        self.expr = expr
        self.desc = desc
        self.nullsLast = nullsLast
    }
}

/// One end of a range of keys: none, or a key prefix with or without it.
public enum BoundSpec: Equatable {
    case unbounded
    case included([ExprNode])
    case excluded([ExprNode])
}

public struct KeyRangeSpec: Equatable {
    public var lower: BoundSpec
    public var upper: BoundSpec
    /// Whether keys holding NULL are in the range.
    public var nulls: Bool

    public init(lower: BoundSpec, upper: BoundSpec, nulls: Bool = false) {
        self.lower = lower
        self.upper = upper
        self.nulls = nulls
    }

    /// Every key, NULLs left out.
    public static let all = KeyRangeSpec(lower: .unbounded, upper: .unbounded, nulls: false)
}

/// A walk along a parent column, up or down a tree of rows.
public struct WalkSpec: Equatable {
    /// The keys to start from.
    public var start: [[ExprNode]]
    /// The column that holds a row's parent key.
    public var parent: String
    public var direction: Direction
    /// The index on `parent`, for a walk down; nil for the default.
    public var index: String?
    /// Rows where this holds are left out, with everything below them.
    public var prune: ExprNode?
    /// Rows where this holds are kept, and the walk goes no further.
    public var stop: ExprNode?
    public var maxDepth: UInt32

    public init(start: [[ExprNode]], parent: String, direction: Direction, index: String? = nil, prune: ExprNode? = nil, stop: ExprNode? = nil, maxDepth: UInt32 = 1000) {
        self.start = start
        self.parent = parent
        self.direction = direction
        self.index = index
        self.prune = prune
        self.stop = stop
        self.maxDepth = maxDepth
    }
}

/// A full-text search of one index.
public struct SearchSpec: Equatable {
    public var index: String
    /// Values for the index's ordinary keys before its text.
    public var prefix: [ExprNode]
    public var query: ExprNode
    /// Whether the last word matches as a prefix.
    public var matchPrefix: Bool

    public init(index: String, prefix: [ExprNode], query: ExprNode, matchPrefix: Bool = false) {
        self.index = index
        self.prefix = prefix
        self.query = query
        self.matchPrefix = matchPrefix
    }
}

/// How a query reaches its table's rows.
public enum Access: Equatable {
    /// Ranges of the primary key.
    case primary(ranges: [KeyRangeSpec], reverse: Bool)
    /// Ranges of an index.
    case index(String, ranges: [KeyRangeSpec], reverse: Bool)
    case walk(WalkSpec)
    case search(SearchSpec)
    /// Every row, read from the table itself in primary key order: the
    /// server chooses no other way in.
    case whole

    /// Every row, by its primary key.
    public static let everyRow = Access.primary(ranges: [KeyRangeSpec.all], reverse: false)
}

public struct JoinSpec: Equatable {
    public var kind: JoinKind
    public var query: QuerySpec

    public init(_ kind: JoinKind, _ query: QuerySpec) {
        self.kind = kind
        self.query = query
    }
}

public struct QuerySpec: Equatable {
    public var table: String
    public var alias: String?
    public var access: Access
    public var joins: [JoinSpec]
    /// A list column whose items become one row each.
    public var unnest: Select?
    public var filter: ExprNode?
    public var groupBy: [ExprNode]
    public var having: ExprNode?
    public var orderBy: [OrderSpec]
    public var offset: UInt64
    public var limit: UInt64?
    /// No columns: every column of the table.
    public var select: [Select]
    public var distinct: Bool
    public var withTotal: Bool

    public init(table: String, alias: String? = nil, access: Access = .everyRow, joins: [JoinSpec] = [], unnest: Select? = nil, filter: ExprNode? = nil, groupBy: [ExprNode] = [], having: ExprNode? = nil, orderBy: [OrderSpec] = [], offset: UInt64 = 0, limit: UInt64? = nil, select: [Select] = [], distinct: Bool = false, withTotal: Bool = false) {
        self.table = table
        self.alias = alias
        self.access = access
        self.joins = joins
        self.unnest = unnest
        self.filter = filter
        self.groupBy = groupBy
        self.having = having
        self.orderBy = orderBy
        self.offset = offset
        self.limit = limit
        self.select = select
        self.distinct = distinct
        self.withTotal = withTotal
    }
}

// MARK: - Writes

public struct Assign: Equatable {
    public var column: String
    public var value: ExprNode

    public init(_ column: String, _ value: ExprNode) {
        self.column = column
        self.value = value
    }
}

/// What an insert does with a row whose key a unique index already holds.
public enum OnConflictSpec: Equatable {
    /// Fail with a unique violation.
    case fail
    /// Skip the row: on any unique index, or on the one named.
    case doNothing(target: String?)
    /// Update the row already there, found by the unique index named.
    case update(target: String, set: [Assign], filter: ExprNode?)
}

/// Where an insert's rows come from.
public enum InsertSource: Equatable {
    case rows([[ExprNode]])
    case query(QuerySpec)
}

public struct InsertSpec: Equatable {
    public var table: String
    public var columns: [String]
    public var source: InsertSource
    public var onConflict: OnConflictSpec
    public var returning: [Select]

    public init(table: String, columns: [String] = [], source: InsertSource = .rows([]), onConflict: OnConflictSpec = .fail, returning: [Select] = []) {
        self.table = table
        self.columns = columns
        self.source = source
        self.onConflict = onConflict
        self.returning = returning
    }
}

public struct UpdateSpec: Equatable {
    public var rows: QuerySpec
    public var set: [Assign]
    public var returning: [Select]

    public init(rows: QuerySpec, set: [Assign] = [], returning: [Select] = []) {
        self.rows = rows
        self.set = set
        self.returning = returning
    }
}

public struct DeleteSpec: Equatable {
    public var rows: QuerySpec
    public var returning: [Select]

    public init(rows: QuerySpec, returning: [Select] = []) {
        self.rows = rows
        self.returning = returning
    }
}

// MARK: - Schema

public struct ColumnSpec: Equatable {
    public var name: String
    public var type: DataType
    public var nullable: Bool
    public var defaultValue: ExprNode?
    public var autoIncrement: Bool
    /// How many bytes of the start of a large text or bytes value the row
    /// keeps, so that a read of its start needs no second lookup: 0 for
    /// none, at most 1,024.
    public var keepStart: UInt32

    public init(name: String, type: DataType, nullable: Bool = false, defaultValue: ExprNode? = nil, autoIncrement: Bool = false, keepStart: UInt32 = 0) {
        self.name = name
        self.type = type
        self.nullable = nullable
        self.defaultValue = defaultValue
        self.autoIncrement = autoIncrement
        self.keepStart = keepStart
    }
}

public struct IndexKey: Equatable {
    public var expr: ExprNode
    public var desc: Bool
    /// The key is a list, and the row is indexed under each of its items.
    public var each: Bool

    public init(_ expr: ExprNode, desc: Bool = false, each: Bool = false) {
        self.expr = expr
        self.desc = desc
        self.each = each
    }
}

/// A field of a full-text index, and how much a match in it counts.
public struct TextField: Equatable {
    public var expr: ExprNode
    public var weight: Double

    public init(_ expr: ExprNode, weight: Double = 1.0) {
        self.expr = expr
        self.weight = weight
    }

    /// Weights compare by their bits, as the wire carries them.
    public static func == (lhs: TextField, rhs: TextField) -> Bool {
        return lhs.expr == rhs.expr && lhs.weight.bitPattern == rhs.weight.bitPattern
    }
}

/// A total a summary index keeps for each group: an aggregate,
/// `count()`, `count(x)`, `sum(x)`, `minOf(x)` or `maxOf(x)`, with or
/// without a filter, read under its name.
public struct SummaryTotal: Equatable {
    public var name: String
    public var expr: ExprNode

    public init(_ name: String, _ expr: ExprNode) {
        self.name = name
        self.expr = expr
    }
}

/// What kind of index: ordered keys, full text, or a summary that keeps
/// totals per group.
public enum IndexKind: Equatable {
    case ordered
    case fullText(TextConfig, fields: [TextField])
    /// One entry per distinct value of the keys, read as a row whose
    /// columns are the keys under `names`, then each total under its own
    /// name.
    case summary(names: [String], totals: [SummaryTotal])
}

public struct IndexSpec: Equatable {
    public var name: String
    public var keys: [IndexKey]
    public var unique: Bool
    /// Only rows where this holds are in the index.
    public var filter: ExprNode?
    public var kind: IndexKind

    public init(name: String, keys: [IndexKey] = [], unique: Bool = false, filter: ExprNode? = nil, kind: IndexKind = .ordered) {
        self.name = name
        self.keys = keys
        self.unique = unique
        self.filter = filter
        self.kind = kind
    }
}

public struct ForeignKey: Equatable {
    public var name: String
    public var columns: [String]
    public var refTable: String
    /// The columns of `refTable` pointed at; none for its primary key.
    public var refColumns: [String]
    public var onDelete: OnDelete

    public init(name: String, columns: [String], refTable: String, refColumns: [String] = [], onDelete: OnDelete = .restrict) {
        self.name = name
        self.columns = columns
        self.refTable = refTable
        self.refColumns = refColumns
        self.onDelete = onDelete
    }
}

public struct Check: Equatable {
    public var name: String
    public var expr: ExprNode

    public init(name: String, expr: ExprNode) {
        self.name = name
        self.expr = expr
    }
}

public struct TableSpec: Equatable {
    public var name: String
    public var columns: [ColumnSpec]
    public var primaryKey: [String]
    public var indexes: [IndexSpec]
    public var foreignKeys: [ForeignKey]
    public var checks: [Check]
    /// Kept in memory only: emptied when the server starts.
    public var volatile: Bool

    public init(name: String, columns: [ColumnSpec] = [], primaryKey: [String] = [], indexes: [IndexSpec] = [], foreignKeys: [ForeignKey] = [], checks: [Check] = [], volatile: Bool = false) {
        self.name = name
        self.columns = columns
        self.primaryKey = primaryKey
        self.indexes = indexes
        self.foreignKeys = foreignKeys
        self.checks = checks
        self.volatile = volatile
    }

    public func column(named name: String) -> ColumnSpec? {
        return columns.first { $0.name == name }
    }

    public func index(named name: String) -> IndexSpec? {
        return indexes.first { $0.name == name }
    }
}

// MARK: - Messages

enum DdlRequest: Equatable {
    case createTable(TableSpec, ifNotExists: Bool)
    case dropTable(String, ifExists: Bool)
    case addColumn(String, ColumnSpec, ifNotExists: Bool)
    case dropColumn(String, String, ifExists: Bool)
    case createIndex(String, IndexSpec, ifNotExists: Bool)
    case dropIndex(String, String, ifExists: Bool)
}

enum AdminRequest: Equatable {
    case createDatabase(String, password: String, ifNotExists: Bool)
    case dropDatabase(String, ifExists: Bool)
    case setPassword(String, password: String)
    case listDatabases
    case checkpoint
    case check
    case stats
    case dump([String])
    case restoreBegin(replace: Bool)
    case restoreChunk([UInt8])
    case restoreEnd
    case createRole(String, password: String, ifNotExists: Bool)
    case dropRole(String, ifExists: Bool)
    case setRolePassword(String, password: String)
    case grant(role: String, table: String?, rights: UInt8)
    case revoke(role: String, table: String?, rights: UInt8)
    case listRoles
    case base([String])
    case archive(history: String, commits: Bool)
    case recover(from: String, to: Moment, target: String, replace: Bool, password: String)
    case hold(String)
    case attach(String, force: Bool)
    case detach(String)
    case createSharded(String, password: String, shards: UInt32, ifNotExists: Bool)
    /// Makes a database sharded where it is, of at least `shards` shards.
    /// `tables` names each table of a database that is not sharded, empty
    /// for one that is sharded already.
    case shard(String, shards: UInt32, tables: [ShardKeys])
}

/// A table of a database made sharded where it is, with the columns it is
/// split by: none for a reference table.
struct ShardKeys: Equatable {
    var table: String
    var columns: [String]
}

/// What a sharded database is asked beside what any database is. Of the
/// requests of that kind, this client sends the one that makes a table and
/// the one for the map of the shards.
enum ShardRequest: Equatable {
    /// The shard map, answered as text: see "The shard map" in
    /// docs/PROTOCOL.md.
    case map
    /// `key` is how many of the first columns of the table's primary key
    /// are its shard key: 0 for a reference table, which every shard
    /// holds whole.
    case createTable(TableSpec, key: UInt32, ifNotExists: Bool)
    /// Begins an optimistic transaction on a shard, its clock at `at`
    /// (microseconds since the epoch, the time it began at on the first
    /// shard it came to) or, with nil, at the shard's own: answered with
    /// that time.
    case begin(at: Int64?)
    /// `begin`, which also gives the transaction the ticket its part will
    /// be sealed under, and the transaction's first statement on the shard
    /// if there is one, in one round trip: answered with the time, the
    /// ticket, then the statement's answer. From protocol version 12.
    indirect case beginWith(at: Int64?, statement: Request?)
    /// Ends a shard's part of a transaction across shards without
    /// committing it: answered with a ticket of 16 bytes.
    case seal
    /// Asked of the database itself: commits a transaction across shards
    /// from each shard's part, on every shard or on none.
    case commit([SealedPart])
}

/// A shard's part of a transaction across shards: the shard's number, and
/// the ticket it sealed the part with.
struct SealedPart: Equatable {
    var shard: UInt32
    var ticket: [UInt8]
}

/// One statement of a batch, and the rows it must affect, if that is
/// said.
struct BatchItemSpec: Equatable {
    var statement: Request
    var expect: UInt64?
}

indirect enum Request: Equatable {
    case hello(version: UInt32, database: String, password: String, client: String)
    case ping
    case begin(TxnKind, lockWaitMs: UInt64)
    case commit
    case rollback
    case savepoint(String)
    case rollbackTo(String)
    case release(String)
    case query(QuerySpec)
    case insert(InsertSpec)
    case update(UpdateSpec)
    case delete(DeleteSpec)
    case ddl(DdlRequest)
    case describe
    case lock(String, waitMs: UInt64)
    case unlock(String)
    case now
    case admin(AdminRequest)
    /// A prepared statement by its number, with the statement unless the
    /// connection keeps it already, and the values of its `param`s.
    case prepared(id: UInt64, statement: Request?, params: [Value])
    /// A transaction begun with its first statement.
    case beginWith(TxnKind, lockWaitMs: UInt64, statement: Request)
    case batch([BatchItemSpec])
    case explain(Request)
    case shard(ShardRequest)
}

/// The rows of one answer, as the wire carries them.
struct RowSet: Equatable {
    var columns: [String]
    var rows: [[Value]]
    var affected: UInt64
    var total: UInt64?
}

enum Response: Equatable {
    case ok
    case hello(version: UInt32, server: String)
    case rows(RowSet, more: Bool)
    case tables([TableSpec])
    case flag(Bool)
    case time(Int64)
    case names([String])
    case text(String)
    case chunk([UInt8])
    case error(DbError)
}
