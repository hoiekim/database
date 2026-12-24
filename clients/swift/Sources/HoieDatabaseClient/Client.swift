// The client: statements, transactions, named locks, administration.

import Foundation

/// The size of the pieces `Admin.restore` sends a dump in.
let restoreChunkSize = 1 << 20

/// How many times `Client.transaction` runs its work at most, when the
/// transaction proves to span shards of a sharded database, where it
/// cannot be the only writer and can only be run again after each
/// conflict.
let runsAcrossShards = 24

private func unexpected(_ what: String) -> DbError {
    return DbError(.connection, "the server answered \(what) with something else")
}

private func endedError() -> DbError {
    return DbError(.transactionAborted, "the transaction has already ended")
}

private func expectOk(_ response: Response) throws {
    guard case .ok = response else {
        throw unexpected("a command")
    }
}

// MARK: - Results

/// One row of a result: its values in order, also read by column name
/// (`row["name"]`).
public struct Row: Equatable {
    public let columns: [String]
    public let values: [Value]

    public init(columns: [String], values: [Value]) {
        self.columns = columns
        self.values = values
    }

    public var count: Int {
        return values.count
    }

    public subscript(index: Int) -> Value {
        return values[index]
    }

    /// The value of the named column. Naming a column the result does not
    /// have is a mistake in the program, and stops it, as an index past
    /// the end does; `get` asks instead.
    public subscript(name: String) -> Value {
        guard let index = columns.firstIndex(of: name) else {
            preconditionFailure("no column \(name) in the result, which has \(columns)")
        }
        return values[index]
    }

    /// The column's value, or nil if the result has no such column.
    public func get(_ name: String) -> Value? {
        guard let index = columns.firstIndex(of: name) else {
            return nil
        }
        return values[index]
    }

    public var dictionary: [String: Value] {
        var out: [String: Value] = [:]
        for (index, name) in columns.enumerated() {
            out[name] = values[index]
        }
        return out
    }
}

/// The rows a statement returned, and how many rows it touched.
public struct Rows: RandomAccessCollection, Equatable {
    public let columns: [String]
    /// Rows a write inserted, updated or deleted, whether or not it
    /// returned them; rows a read returned.
    public let affected: UInt64
    /// For a query built `withTotal`: how many rows there are before
    /// offset and limit.
    public let total: UInt64?
    public let rows: [Row]

    init(_ set: RowSet) {
        columns = set.columns
        affected = set.affected
        total = set.total
        let names = set.columns
        rows = set.rows.map { Row(columns: names, values: $0) }
    }

    public var startIndex: Int {
        return rows.startIndex
    }

    public var endIndex: Int {
        return rows.endIndex
    }

    public subscript(position: Int) -> Row {
        return rows[position]
    }

    /// The first row, if there is one.
    public func opt() -> Row? {
        return rows.first
    }

    /// The only row. An error if there is none or more than one.
    public func one() throws -> Row {
        if rows.count == 1 {
            return rows[0]
        }
        if rows.isEmpty {
            throw DbError(.notFound, "expected one row, got none")
        }
        throw DbError(.invalidRequest, "expected one row, got several")
    }

    /// One column of every row.
    public func column(_ name: String) -> [Value] {
        return rows.map { $0[name] }
    }

    /// One column of every row, by its place: the first unless told.
    public func column(at index: Int = 0) -> [Value] {
        return rows.map { $0[index] }
    }

    public func dictionaries() -> [[String: Value]] {
        return rows.map { $0.dictionary }
    }
}

private func rowsOf(_ response: Response) throws -> Rows {
    guard case .rows(let set, _) = response else {
        throw unexpected("a statement")
    }
    return Rows(set)
}

// MARK: - Prepared statements, batches, explain

/// What a query made the server read: the answer of `Db.explain`.
///
/// A query reads the range it names, in order, and filters what that
/// gives; one that names none reads a range the server chose from its
/// filter, or the whole table. What can be wrong with either is that far
/// more is read than the query returns, and these figures say so, with
/// the way in that was taken.
public struct Explained: Equatable {
    /// Entries read from indexes: those of an ordered index's range, the
    /// children a tree walk found, a search's hits.
    public let indexEntries: UInt64
    /// Rows read from tables: in key order, through an index, and by
    /// joins and subqueries.
    public let rowsRead: UInt64
    /// Rows the query returned.
    public let rowsReturned: UInt64
    /// How long the server took over it, in microseconds.
    public let micros: UInt64
    /// The way into each table: the query's own if it named one, then
    /// each the server chose, for the query or for a join or subquery of
    /// it, marked `chosen`. For example `"mails" by index
    /// "mails_user_date", chosen`, or `"mails" by the whole table, chosen`
    /// where nothing fit.
    public let way: String

    public init(indexEntries: UInt64, rowsRead: UInt64, rowsReturned: UInt64, micros: UInt64, way: String) {
        self.indexEntries = indexEntries
        self.rowsRead = rowsRead
        self.rowsReturned = rowsReturned
        self.micros = micros
        self.way = way
    }

    /// How long the server took over it, in seconds.
    public var took: Double {
        return Double(micros) / 1_000_000
    }
}

func explained(_ response: Response) throws -> Explained {
    let row = try rowsOf(response).one()
    func figure(_ column: String) throws -> UInt64 {
        guard case .some(.int(let n)) = row.get(column) else {
            throw unexpected("explain")
        }
        return UInt64(Swift.max(0, n))
    }
    // A server older than version 7 names no way.
    let way: String
    switch row.get("way") {
    case .some(.text(let text)):
        way = text
    case .none:
        way = ""
    default:
        throw unexpected("explain")
    }
    return Explained(indexEntries: try figure("index_entries"), rowsRead: try figure("rows_read"), rowsReturned: try figure("rows_returned"), micros: try figure("micros"), way: way)
}

/// A statement as the wire carries it: what `Statement` gives.
public struct StatementSpec {
    let request: Request
}

/// A query, an insert, an update or a delete: what can be prepared, and
/// what a batch holds.
public protocol Statement {
    var statementSpec: StatementSpec { get }
}

extension Query: Statement {
    public var statementSpec: StatementSpec {
        return StatementSpec(request: .query(spec))
    }
}

extension Insert: Statement {
    public var statementSpec: StatementSpec {
        return StatementSpec(request: .insert(spec))
    }
}

extension Update: Statement {
    public var statementSpec: StatementSpec {
        return StatementSpec(request: .update(spec))
    }
}

extension Delete: Statement {
    public var statementSpec: StatementSpec {
        return StatementSpec(request: .delete(spec))
    }
}

private let preparedNumbers = NSLock()
private var nextPrepared: UInt64 = 1

/// A statement to run many times with different values, as a prepared
/// statement is in SQL. Where the values go it says `param(0)`,
/// `param(1)`, and so on; `Db.execute` then runs it with a value for
/// each.
///
/// Each connection sends the statement to the server once, which keeps it
/// as it is decoded; after that only its number and the values travel.
/// That is most of what a small request costs either side, so it is worth
/// doing for whatever an application runs often: build each such
/// statement once, when the application starts, and keep it.
///
/// ```swift
/// let byToken = Prepared(Query.table("sessions").index("sessions_token", KeyRange.eq([param(0)])).filter(col("expires_at").gt(now())))
/// let session = try db.execute(byToken, [tokenHash]).opt()
/// ```
///
/// Safe to share between threads. It belongs to no client or connection,
/// and may be used with any, inside a transaction or not.
public final class Prepared {
    /// What connections know it by: unlike any other's in this process.
    let id: UInt64
    let statement: Request

    public init(_ statement: any Statement) {
        preparedNumbers.lock()
        id = nextPrepared
        nextPrepared += 1
        preparedNumbers.unlock()
        self.statement = statement.statementSpec.request
    }

    /// The request that runs it with these values. The statement goes
    /// along; a connection that has sent it before leaves it out.
    func run(_ params: [any ValueConvertible]) -> Request {
        return .prepared(id: id, statement: statement, params: params.map { $0.databaseValue })
    }
}

/// Statements to run as one transaction, sent to the server whole: see
/// `Client.batch`.
public struct Batch {
    var items: [BatchItemSpec] = []

    public init() {}

    private func with(_ change: (inout [BatchItemSpec]) -> Void) -> Batch {
        var copy = self
        change(&copy.items)
        return copy
    }

    /// Adds a statement, to run after those added before it.
    public func add(_ statement: any Statement) -> Batch {
        let request = statement.statementSpec.request
        return with { $0.append(BatchItemSpec(statement: request, expect: nil)) }
    }

    /// Adds a prepared statement with the values to run it with.
    public func addPrepared(_ prepared: Prepared, _ params: [any ValueConvertible] = []) -> Batch {
        let request = prepared.run(params)
        return with { $0.append(BatchItemSpec(statement: request, expect: nil)) }
    }

    /// Says how many rows the statement added last must affect (a query:
    /// return). If it affects any other number the batch stops there with
    /// `.unmet`, and nothing of it takes effect. This is how a later
    /// statement is made to depend on an earlier one: debit an account
    /// `filter`ed on its balance and `expect(1)`, and the credit after it
    /// happens only if the debit did. Said before any statement is added,
    /// it says nothing.
    public func expect(_ rows: UInt64) -> Batch {
        return with { items in
            if !items.isEmpty {
                items[items.count - 1].expect = rows
            }
        }
    }

    public var count: Int {
        return items.count
    }

    public var isEmpty: Bool {
        return items.isEmpty
    }
}

// MARK: - Statements

/// What a `Client` and a `Transaction` have in common, so code that reads
/// and writes can be handed either.
///
/// On a `Client` each statement is its own transaction: it takes effect
/// whole or not at all, and is durable when the call returns.
public class Db {
    init() {}

    func exchange(_ request: Request) throws -> Response {
        preconditionFailure("each kind of Db answers requests its own way")
    }

    /// Runs a query.
    public func query(_ query: Query) throws -> Rows {
        return try rowsOf(exchange(.query(query.spec)))
    }

    /// Runs a prepared statement with a value for each of its `param`s, in
    /// order: see `Prepared`. The result is what the statement gives when
    /// run as it is: a query's rows, or what a write returns.
    public func execute(_ prepared: Prepared, _ params: [any ValueConvertible] = []) throws -> Rows {
        return try rowsOf(exchange(prepared.run(params)))
    }

    /// Runs a query and says what it made the server read, instead of
    /// giving its rows: see `Explained`. For finding out why a query is
    /// slow, or whether one will be when the table has grown.
    public func explain(_ query: Query) throws -> Explained {
        return try explained(exchange(.explain(.query(query.spec))))
    }

    /// The same for a prepared query run with these values.
    public func explainPrepared(_ prepared: Prepared, _ params: [any ValueConvertible] = []) throws -> Explained {
        return try explained(exchange(.explain(prepared.run(params))))
    }

    /// Runs a query and gives its first row, if it has one.
    public func queryOpt(_ query: Query) throws -> Row? {
        return try self.query(query).opt()
    }

    /// Runs a query that must give exactly one row.
    public func queryOne(_ query: Query) throws -> Row {
        return try self.query(query).one()
    }

    /// The row with this primary key.
    public func get(_ table: String, _ key: [any Expressible]) throws -> Row? {
        return try queryOpt(Query.table(table).key(key))
    }

    /// Inserts rows. The result holds what `returning` asked for and, as
    /// `affected`, how many rows were inserted or updated.
    public func insert(_ insert: Insert) throws -> Rows {
        return try rowsOf(exchange(.insert(insert.spec)))
    }

    public func update(_ update: Update) throws -> Rows {
        return try rowsOf(exchange(.update(update.spec)))
    }

    public func delete(_ delete: Delete) throws -> Rows {
        return try rowsOf(exchange(.delete(delete.spec)))
    }

    private func ddl(_ request: DdlRequest) throws {
        try expectOk(exchange(.ddl(request)))
    }

    /// Creates a table. An error if one of that name exists.
    public func createTable(_ table: TableDef) throws {
        try ddl(.createTable(table.spec, ifNotExists: false))
    }

    /// Creates a table unless one of that name exists. Does not compare
    /// the definitions.
    public func createTableIfNotExists(_ table: TableDef) throws {
        try ddl(.createTable(table.spec, ifNotExists: true))
    }

    public func dropTable(_ name: String) throws {
        try ddl(.dropTable(name, ifExists: false))
    }

    public func dropTableIfExists(_ name: String) throws {
        try ddl(.dropTable(name, ifExists: true))
    }

    /// Adds a column. Existing rows read its default, or NULL.
    public func addColumn(_ table: String, _ column: ColumnDef) throws {
        try ddl(.addColumn(table, column.spec, ifNotExists: false))
    }

    public func addColumnIfNotExists(_ table: String, _ column: ColumnDef) throws {
        try ddl(.addColumn(table, column.spec, ifNotExists: true))
    }

    public func dropColumn(_ table: String, _ column: String) throws {
        try ddl(.dropColumn(table, column, ifExists: false))
    }

    public func dropColumnIfExists(_ table: String, _ column: String) throws {
        try ddl(.dropColumn(table, column, ifExists: true))
    }

    /// Adds an index and fills it from the rows already there.
    public func createIndex(_ table: String, _ index: IndexDef) throws {
        try ddl(.createIndex(table, index.spec, ifNotExists: false))
    }

    public func createIndexIfNotExists(_ table: String, _ index: IndexDef) throws {
        try ddl(.createIndex(table, index.spec, ifNotExists: true))
    }

    public func dropIndex(_ table: String, _ index: String) throws {
        try ddl(.dropIndex(table, index, ifExists: false))
    }

    public func dropIndexIfExists(_ table: String, _ index: String) throws {
        try ddl(.dropIndex(table, index, ifExists: true))
    }

    /// Every table's definition as the server holds it.
    public func describe() throws -> [TableSpec] {
        guard case .tables(let tables) = try exchange(.describe) else {
            throw unexpected("describe")
        }
        return tables
    }

    /// One table's definition, if the table exists.
    public func describeTable(_ name: String) throws -> TableSpec? {
        return try describe().first { $0.name == name }
    }

    /// The server's clock. Inside a transaction, the moment it began.
    public func now() throws -> Timestamp {
        return Timestamp(micros: try nowMicros())
    }

    /// The server's clock, in microseconds since 1970-01-01T00:00:00Z.
    public func nowMicros() throws -> Int64 {
        guard case .time(let micros) = try exchange(.now) else {
            throw unexpected("now")
        }
        return micros
    }
}

// MARK: - Transactions

/// An open transaction. Statements run through it see each other's
/// effects; nobody else sees them until `commit`.
///
/// After a statement fails, the transaction can only be rolled back, or
/// rolled back to a savepoint taken before the failure. A transaction
/// that is dropped without `commit` or `rollback` closes its connection,
/// which rolls it back.
public final class Transaction: Db {
    private var lease: Lease?
    /// In a sharded database: the transaction as it is on each shard it
    /// has come to, in place of `lease`. Nil once it has ended.
    private var across: Across?
    private let lock = NSLock()
    private var conflictSeen = false
    private var severalShardsSeen = false
    private var spannedSeen = false
    /// How to begin it, while it has not begun on the server: its first
    /// statement takes the begin along.
    private var pending: (kind: TxnKind, lockWaitMs: UInt64)?

    init(_ lease: Lease, pending: (kind: TxnKind, lockWaitMs: UInt64)? = nil) {
        self.lease = lease
        self.pending = pending
    }

    /// A transaction of a sharded database, which has begun nowhere: it
    /// begins on each shard its statements come to.
    init(_ across: Across) {
        self.across = across
    }

    /// Whether, in a sharded database, it has come to more than one shard:
    /// no run of its work can then be the only writer.
    var spanned: Bool {
        lock.lock()
        defer { lock.unlock() }
        return spannedSeen
    }

    /// Whether the server has ended the transaction because a commit made
    /// beside it changed something it had read: it can be run again. Only
    /// an optimistic transaction ever is.
    public var conflicted: Bool {
        lock.lock()
        defer { lock.unlock() }
        return conflictSeen
    }

    /// Whether the server has refused the transaction a statement for a
    /// second shard of a sharded database, which one that is its shard's
    /// only writer cannot have: an optimistic one can.
    var spansShards: Bool {
        lock.lock()
        defer { lock.unlock() }
        return severalShardsSeen
    }

    private func note(_ error: Error) {
        if let failure = error as? DbError, failure.code == .conflict {
            conflictSeen = true
        }
        if let failure = error as? DbError, failure.code == .severalShards {
            severalShardsSeen = true
        }
    }

    override func exchange(_ request: Request) throws -> Response {
        lock.lock()
        defer { lock.unlock() }
        if let across = across {
            defer { spannedSeen = spannedSeen || across.spans }
            do {
                return try across.call(request)
            } catch {
                note(error)
                throw error
            }
        }
        guard let current = lease, let conn = current.conn else {
            throw endedError()
        }
        let begin = pending
        pending = nil
        var sent = request
        if let begin = begin {
            // Its first statement: the server begins the transaction and
            // runs the statement in it. Whatever it answers, the
            // connection then carries a transaction that has to be ended.
            current.held = true
            sent = .beginWith(begin.kind, lockWaitMs: begin.lockWaitMs, statement: request)
        }
        do {
            return try conn.call(sent)
        } catch {
            if begin != nil && conn.unsent {
                // Refused here, before it was sent (it was too large to
                // send): the server has begun nothing. The transaction is
                // still to begin, with whatever statement comes next.
                pending = begin
                current.held = false
            }
            note(error)
            throw error
        }
    }

    private func finish(_ request: Request) throws {
        lock.lock()
        defer { lock.unlock() }
        if let ending = across {
            across = nil
            do {
                try ending.finish(commit: request == .commit)
            } catch {
                note(error)
                throw error
            }
            return
        }
        let taken = lease
        lease = nil
        guard let current = taken, let conn = current.conn else {
            throw endedError()
        }
        if pending != nil {
            // It ran no statement, so it never began: there is nothing on
            // the server to end.
            pending = nil
            current.release()
            return
        }
        // Whatever the answer, the server has ended the transaction: an
        // error on commit means it was rolled back.
        defer {
            current.held = false
            current.release()
        }
        let response: Response
        do {
            response = try conn.call(request)
        } catch {
            note(error)
            throw error
        }
        try expectOk(response)
    }

    public var ended: Bool {
        lock.lock()
        defer { lock.unlock() }
        return lease == nil && across == nil
    }

    /// Makes the transaction's changes permanent and visible. When this
    /// returns they are on disk.
    public func commit() throws {
        try finish(.commit)
    }

    public func rollback() throws {
        try finish(.rollback)
    }

    /// Marks a point to return to with `rollbackTo`.
    public func savepoint(_ name: String) throws {
        try expectOk(exchange(.savepoint(name)))
    }

    /// Undoes everything since the savepoint, which stays in place. Also
    /// clears the failed state a statement error left behind.
    public func rollbackTo(_ name: String) throws {
        try expectOk(exchange(.rollbackTo(name)))
    }

    /// Forgets the savepoint, keeping what was done since.
    public func release(_ name: String) throws {
        try expectOk(exchange(.release(name)))
    }

    /// Rolls back unless already ended, ignoring a failure to: the
    /// connection then closes, which rolls back too.
    func abandon() {
        if !ended {
            _ = try? rollback()
        }
    }
}

/// A named lock held on the server. See `Client.lock`. A guard that is
/// dropped without `unlock` closes its connection, which gives the lock
/// up.
public final class LockGuard {
    private var lease: Lease?
    public let name: String

    init(_ lease: Lease, _ name: String) {
        self.lease = lease
        self.name = name
    }

    /// Gives the lock up.
    public func unlock() throws {
        let taken = lease
        lease = nil
        guard let current = taken, let conn = current.conn else {
            return
        }
        // Still held, the connection is closed, which gives the lock up
        // too.
        defer {
            current.release()
        }
        try expectOk(conn.call(.unlock(name)))
        current.held = false
    }
}

// MARK: - The client

/// How often a client's transactions conflict on their first run beside
/// the other writers, so that `Client.transaction` stops making runs that
/// would mostly conflict. A count that a conflict raises by 2 and a run
/// that conflicted on nothing lowers by 1: past `many`, more than a third
/// of the first runs conflict.
final class Contention {
    private let lock = NSLock()
    private var conflicts: UInt32 = 0
    private var begunContended: UInt32 = 0
    /// The most the count reaches, so that it falls back soon after the
    /// conflicts end.
    static let most: UInt32 = 16
    static let many: UInt32 = 8
    /// While conflicts are the rule, one transaction in this many still
    /// runs beside the others, to notice when they are over.
    static let probeEvery: UInt32 = 8

    /// Notes how a first run ended. A run that stood for `stoodFor` runs
    /// (a probe stands for those not made) lowers the count by as many.
    func noteFirstRun(conflicted: Bool, stoodFor: UInt32) {
        lock.lock()
        if conflicted {
            conflicts = Swift.min(conflicts + 2, Contention.most)
        } else {
            conflicts = conflicts > stoodFor ? conflicts - stoodFor : 0
        }
        lock.unlock()
    }

    /// Whether more than a third of the first runs conflict.
    var contended: Bool {
        lock.lock()
        defer { lock.unlock() }
        return conflicts >= Contention.many
    }

    /// Whether a transaction's first run is made beside the others: nil
    /// if not, else how many runs it stands for.
    func firstRun() -> UInt32? {
        lock.lock()
        defer { lock.unlock() }
        if conflicts < Contention.many {
            return 1
        }
        let probe = begunContended % Contention.probeEvery == 0
        begunContended &+= 1
        return probe ? Contention.probeEvery : nil
    }
}

/// A handle on the database, safe to share between threads. It keeps a
/// small pool of connections and opens them as they are needed.
public final class Client: Db {
    public let config: Config
    let pool: Pool
    let contention = Contention()
    private let lockWaitMs: UInt64

    /// With a `connector`, the connections are the ones it opens and the
    /// address in `config` is not used. Times in `config` that the wire
    /// cannot carry are refused here.
    public init(config: Config, connector: Connector? = nil) throws {
        _ = try millis(config.connectTimeout, "a connect timeout")
        _ = try millis(config.statementTimeout, "a statement timeout")
        lockWaitMs = try millis(config.lockWait, "a lock wait")
        guard config.optimisticRuns >= 0 else {
            throw ValueError("optimisticRuns of \(config.optimisticRuns) is not a number of runs")
        }
        self.config = config
        self.pool = Pool(config, connector: connector)
        super.init()
    }

    /// Builds a client from a `database://` URL without opening a
    /// connection. A malformed URL still throws here; connections open on
    /// the first request, so a service can start while the database is
    /// temporarily unreachable.
    public static func lazy(_ url: String, connector: Connector? = nil) throws -> Client {
        return try Client(config: Config(url: url), connector: connector)
    }

    public static func lazy(_ config: Config, connector: Connector? = nil) throws -> Client {
        return try Client(config: config, connector: connector)
    }

    /// Connects to a `database://` URL, checking the address and the
    /// password with one connection.
    public static func connect(_ url: String, connector: Connector? = nil) throws -> Client {
        let client = try Client.lazy(url, connector: connector)
        try client.ping()
        return client
    }

    public static func connect(_ config: Config, connector: Connector? = nil) throws -> Client {
        let client = try Client.lazy(config, connector: connector)
        try client.ping()
        return client
    }

    override func exchange(_ request: Request) throws -> Response {
        return try send(request) { conn in try conn.call(request) }
    }

    /// Sends `request` with `call` on a connection of the pool. Of a
    /// sharded database, a statement or a batch goes straight to the shard
    /// that holds every row it names, if there is one.
    private func send<T>(_ request: Request, _ call: (Conn) throws -> T) throws -> T {
        if forAShard(request), let shards = try pool.shards(), let shard = shards.shardFor(request) {
            do {
                return try on(shards.pool(pool, shard), call)
            } catch let failure as DbError where failure.code == .wrongShard {
                // The map this client keeps is old: it is read again, and
                // the statement, which the shard did not run, goes the long
                // way this once.
                try shards.readAgain(pool)
            }
        }
        return try on(pool, call)
    }

    /// Runs `call` with a connection of `pool`, which goes back after.
    private func on<T>(_ pool: Pool, _ call: (Conn) throws -> T) throws -> T {
        let lease = try pool.acquire()
        defer {
            lease.release()
        }
        guard let conn = lease.conn else {
            throw lost("the connection is closed")
        }
        return try call(conn)
    }

    /// Whether a request may go straight to a shard: a statement or a
    /// batch, which on a client is outside a transaction.
    private func forAShard(_ request: Request) -> Bool {
        switch request {
        case .query, .insert, .update, .delete, .prepared, .batch:
            return true
        default:
            return false
        }
    }

    /// Whether the server answers.
    public func ping() throws {
        try expectOk(exchange(.ping))
    }

    /// In a sharded database: creates a table whose rows are split
    /// between the shards by `key`, the first columns of its primary
    /// key. Rows that agree on it are in one shard, and a statement that
    /// names it runs on that shard alone. A `key` that is empty, or is
    /// not the first columns of the primary key, is refused here with
    /// `.invalidRequest`, and nothing is sent.
    public func createShardedTable(_ table: TableDef, key: [String]) throws {
        let primaryKey = table.spec.primaryKey
        guard !key.isEmpty && primaryKey.starts(with: key) else {
            throw DbError(.invalidRequest, "the shard key of table \(String(reflecting: table.spec.name)) is the first columns of its primary key \(String(reflecting: primaryKey)): not \(String(reflecting: key))")
        }
        try expectOk(exchange(.shard(.createTable(table.spec, key: UInt32(key.count), ifNotExists: false))))
    }

    /// In a sharded database: creates a reference table, copied whole
    /// into every shard. For small tables read beside the others and
    /// seldom written: every statement finds it on its own shard, and a
    /// write to it is made on all of them at once.
    public func createReferenceTable(_ table: TableDef) throws {
        try expectOk(exchange(.shard(.createTable(table.spec, key: 0, ifNotExists: false))))
    }

    /// Closes idle connections. The client can still be used and will
    /// reconnect.
    public func close() {
        pool.clear()
    }

    // Transactions

    private func begin(_ kind: TxnKind) throws -> Transaction {
        let lease = try pool.acquire()
        if let transaction = try beginAcross(kind, lease) {
            return transaction
        }
        do {
            guard let conn = lease.conn else {
                throw lost("the connection is closed")
            }
            try expectOk(conn.call(.begin(kind, lockWaitMs: lockWaitMs)))
        } catch {
            lease.release()
            throw error
        }
        lease.held = true
        return Transaction(lease)
    }

    /// Starts a transaction that is the database's only writer until it
    /// ends. It waits for any other writer to finish, and every other
    /// writer then waits for it: keep it short. Its commit cannot
    /// conflict.
    public func begin() throws -> Transaction {
        return try begin(.exclusive)
    }

    /// Starts a transaction that may write and holds nobody up: it runs
    /// beside other writers, on a copy of the database that only it sees.
    /// Its `commit` checks that no commit made meanwhile has changed
    /// anything it was told; if one has, the commit fails with
    /// `.conflict`, nothing of the transaction takes effect, and it can be
    /// run again. `transaction` does all of that.
    public func beginOptimistic() throws -> Transaction {
        return try begin(.optimistic)
    }

    /// Starts a transaction that only reads. It sees the database as of
    /// this moment whatever is written meanwhile, and blocks nobody.
    public func beginRead() throws -> Transaction {
        return try begin(.read)
    }

    /// A transaction that begins on the server with its first statement:
    /// the two travel as one request. Until then nothing has been sent,
    /// and it reads and holds nothing.
    private func beginLater(_ kind: TxnKind) throws -> Transaction {
        let lease = try pool.acquire()
        if let transaction = try beginAcross(kind, lease) {
            return transaction
        }
        return Transaction(lease, pending: (kind: kind, lockWaitMs: lockWaitMs))
    }

    /// In a sharded database, a transaction that has begun nowhere: it
    /// begins on each shard its statements come to, and on none before.
    /// `lease`, which found the database sharded, is given back first. Nil
    /// for a database that is not sharded.
    private func beginAcross(_ kind: TxnKind, _ lease: Lease) throws -> Transaction? {
        guard lease.conn?.sharded == true else {
            return nil
        }
        lease.release()
        guard let shards = try pool.shards() else {
            throw DbError(.internal, "the database is no longer sharded")
        }
        return Transaction(Across(pool, shards, kind, lockWaitMs: lockWaitMs))
    }

    /// Runs `work(tx)` in a writing transaction: commits if it returns,
    /// rolls back if it throws. The result is as if nothing else had
    /// written while it ran.
    ///
    /// `work` may be called more than once. It runs first beside other
    /// writers (see `beginOptimistic`), so that it holds nobody up while
    /// it waits for its statements' answers. If another writer's commit
    /// then proves to have changed something it read, that run is undone
    /// whole and `work` is called again: once more the same way, and
    /// after that as the database's only writer, which cannot fail so.
    /// `work` should therefore do nothing but talk to the database through
    /// the transaction it is given; use `exclusive` for work that must run
    /// exactly once.
    ///
    /// How many runs it gets beside the others is `Config.optimisticRuns`,
    /// 2 unless set. While more than a third of this client's transactions
    /// conflict on their first run, a second such run would mostly
    /// conflict again, and a transaction that conflicts goes straight to
    /// the write lock instead; and only one transaction in eight is then
    /// run beside the others at all, which is enough to notice when the
    /// conflicts are over.
    ///
    /// The transaction begins on the server with its first statement, not
    /// when `work` is called: the two are sent as one request. What it
    /// sees of the database is as of that statement. (For statements that
    /// need no answers from each other, `batch` sends the whole
    /// transaction as one.)
    ///
    /// On a sharded database a transaction whose statements come to two
    /// shards cannot be the only writer of both, and is refused as one
    /// with `.severalShards`. Once a run has come to two, or has been
    /// refused so, `work` is run beside the other writers again, after
    /// each conflict, until it commits or it has been run 24 times in all;
    /// after that the last conflict is thrown.
    public func transaction<T>(_ work: (Transaction) throws -> T) throws -> T {
        // Where conflicts are the rule, a run beside the others mostly
        // conflicts: a second such run is not made, and of the first runs
        // only enough to notice when that is over.
        let first = contention.firstRun()
        // The runs made, and what the last of them that conflicted threw.
        var runs = 0
        var conflict: Error? = nil
        for run in 0..<config.optimisticRuns {
            let stop = run == 0 ? first == nil : contention.contended
            if stop {
                break
            }
            runs += 1
            let tx = try beginLater(.optimistic)
            let value: T
            do {
                value = try work(tx)
            } catch {
                let conflicted = tx.conflicted
                tx.abandon()
                if !conflicted {
                    throw error
                }
                conflict = error
                if run == 0 {
                    contention.noteFirstRun(conflicted: true, stoodFor: 1)
                }
                // One that came to several shards cannot be their only writer.
                if tx.spanned {
                    return try acrossShards(work, made: runs, last: error)
                }
                continue
            }
            do {
                try tx.commit()
            } catch let failure as DbError where failure.code == .conflict {
                conflict = failure
                if run == 0 {
                    contention.noteFirstRun(conflicted: true, stoodFor: 1)
                }
                if tx.spanned {
                    return try acrossShards(work, made: runs, last: failure)
                }
                continue
            }
            if run == 0 {
                contention.noteFirstRun(conflicted: false, stoodFor: first ?? 1)
            }
            return value
        }
        // As the database's only writer: what `exclusive` does, but for
        // a transaction that proves to span shards.
        let tx = try beginLater(.exclusive)
        let value: T
        do {
            value = try work(tx)
            try tx.commit()
        } catch {
            let spans = tx.spansShards
            tx.abandon()
            if !spans {
                throw error
            }
            return try acrossShards(work, made: runs + 1, last: conflict ?? error)
        }
        return value
    }

    /// The rest of `transaction` for one that spans shards of a sharded
    /// database, which came to several or whose run as the only writer was
    /// refused for it: `work` is run beside the other writers, again after each conflict, until
    /// it commits or `runsAcrossShards` runs were made in all, `made` of
    /// them before these. Then what the last conflict threw is thrown,
    /// which is `last` if none of these runs conflicted.
    private func acrossShards<T>(_ work: (Transaction) throws -> T, made: Int, last: Error) throws -> T {
        var runs = made
        var conflict = last
        while runs < runsAcrossShards {
            if runs > 1 {
                // After the second run each waits a moment first, more each
                // time up to 10 ms, for the commits it conflicts with to be
                // over.
                Thread.sleep(forTimeInterval: Double(min(runs, 10)) / 1000)
            }
            runs += 1
            let tx = try beginLater(.optimistic)
            let value: T
            do {
                value = try work(tx)
            } catch {
                let conflicted = tx.conflicted
                tx.abandon()
                if !conflicted {
                    throw error
                }
                conflict = error
                continue
            }
            do {
                try tx.commit()
            } catch let failure as DbError where failure.code == .conflict {
                conflict = failure
                continue
            }
            return value
        }
        throw conflict
    }

    /// Runs the statements of `batch` as one transaction, in one request:
    /// all of them take effect or none does, nothing else is written
    /// between them, and they are on disk when this returns. Gives one
    /// result for each statement, in order.
    ///
    /// This is for a transaction whose statements need nothing from each
    /// other's answers. Where `transaction` talks to the server once per
    /// statement and may be run again after a conflict, a batch is one
    /// round trip and runs once, as the database's only writer for the
    /// moment it takes. A statement can still be made a condition of the
    /// rest: see `Batch.expect`. A batch of queries alone reads one moment
    /// of the database and holds nobody up.
    ///
    /// ```swift
    /// try db.batch(Batch()
    ///     .add(Update.table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance").sub(amount)))
    ///     .expect(1)
    ///     .add(Update.table("accounts").key([to]).set("balance", col("balance").add(amount)))
    ///     .expect(1)
    ///     .add(Insert.into("ledger").set("from_id", from).set("to_id", to).set("amount", amount)))
    /// ```
    public func batch(_ batch: Batch) throws -> [Rows] {
        if batch.items.isEmpty {
            return []
        }
        let request = Request.batch(batch.items)
        let answers = try send(request) { conn in try conn.callBatch(request, statements: batch.items.count) }
        return try answers.map { try rowsOf($0) }
    }

    /// Runs `work(tx)`, once, in a transaction that is the database's
    /// only writer while it runs (see `begin`): commits if it returns,
    /// rolls back if it throws. It becomes the writer with its first
    /// statement, which is when it begins on the server.
    public func exclusive<T>(_ work: (Transaction) throws -> T) throws -> T {
        let tx = try beginLater(.exclusive)
        let value: T
        do {
            value = try work(tx)
        } catch {
            tx.abandon()
            throw error
        }
        try tx.commit()
        return value
    }

    /// Runs `work(tx)`, once, in a transaction that is the database's only
    /// writer while it runs, as `exclusive` does, but without first
    /// waiting for the commits before it to reach the disk: for
    /// transactions that queue for the same rows.
    ///
    /// An `exclusive` transaction shows `work` only what is on disk, so
    /// each begins by waiting for the sync of the one before it, and a
    /// queue of them moves at one sync apiece. Here `work` reads the
    /// newest commit as it stands, which a crash in the next moment may
    /// still take back, and nothing leaves this call until that cannot
    /// happen: the value `work` returns, or what it throws, is given to the
    /// caller only once every commit the transaction read is on disk, and
    /// its own with them. The transactions then follow each other as fast
    /// as they run and share the syncs.
    ///
    /// If that never comes to pass, because the disk fails first, the call
    /// throws the disk's error whatever `work` did: what `work` made of a
    /// commit that may never have been is nobody's to act on.
    ///
    /// The price is a rule for `work`: it must do nothing but talk to the
    /// database through the transaction it is given. Whatever else it did
    /// with what it read (a message sent, a line written) could be about a
    /// commit that, after a crash, was never made. What it returns is safe
    /// to act on, as with any other transaction.
    ///
    /// Only a database held in this process (the module `HoieDatabase`)
    /// has such transactions. Over a connection to a server this is
    /// `exclusive`.
    public func serial<T>(_ work: (Transaction) throws -> T) throws -> T {
        guard let tx = try beginSerial() else {
            return try exclusive(work)
        }
        let value: T
        do {
            value = try work(tx)
        } catch {
            // What the work threw is given once its rollback is on disk; a
            // rollback that fails is thrown in its place, as the disk's
            // error. Work that ended the transaction itself keeps what it did.
            if !tx.ended {
                try tx.rollback()
            }
            throw error
        }
        try tx.commit()
        return value
    }

    /// A serial transaction, if the connection is one that has them (see
    /// `serial`); nil, having begun nothing, if not.
    private func beginSerial() throws -> Transaction? {
        let lease = try pool.acquire()
        do {
            guard let conn = lease.conn else {
                throw lost("the connection is closed")
            }
            guard try conn.beginSerial(lockWait: config.lockWait) else {
                lease.release()
                return nil
            }
        } catch {
            lease.release()
            throw error
        }
        lease.held = true
        return Transaction(lease)
    }

    /// The same for a transaction that only reads: `work` sees one moment
    /// of the database, that of its first statement.
    public func read<T>(_ work: (Transaction) throws -> T) throws -> T {
        let tx = try beginLater(.read)
        defer {
            tx.abandon()
        }
        return try work(tx)
    }

    // Named locks

    /// Takes the named lock, waiting as long as it takes. The lock belongs
    /// to the guard, not to a transaction: it is held until `unlock`. For
    /// work that only one process should do at a time, such as
    /// migrations.
    public func lock(_ name: String) throws -> LockGuard {
        while true {
            // Wait in slices, so a statement timeout cannot cut the wait.
            if let guarded = try lock(name, waitMs: 5_000) {
                return guarded
            }
        }
    }

    /// Takes the named lock if nobody holds it.
    public func tryLock(_ name: String) throws -> LockGuard? {
        return try lock(name, waitMs: 0)
    }

    private func lock(_ name: String, waitMs: UInt64) throws -> LockGuard? {
        let lease = try pool.acquire()
        let taken: Bool
        do {
            guard let conn = lease.conn else {
                throw lost("the connection is closed")
            }
            guard case .flag(let flag) = try conn.call(.lock(name, waitMs: waitMs)) else {
                throw unexpected("lock")
            }
            taken = flag
        } catch {
            lease.release()
            throw error
        }
        if taken {
            lease.held = true
            return LockGuard(lease, name)
        }
        lease.release()
        return nil
    }

    /// Server-wide operations. Most need the administrator's password.
    public var admin: Admin {
        return Admin(self)
    }

    /// The roles of this client's database: who else may connect to it,
    /// and what they may do. For a client that connected with the
    /// database's own password or the administrator's, not as a role.
    public var roles: Roles {
        return Roles(self)
    }
}

// MARK: - Administration

/// Server-wide operations. See `Client.admin`.
public struct Admin {
    private let client: Client

    init(_ client: Client) {
        self.client = client
    }

    private func call(_ request: AdminRequest) throws -> Response {
        return try client.exchange(.admin(request))
    }

    public func createDatabase(_ name: String, password: String) throws {
        try expectOk(call(.createDatabase(name, password: password, ifNotExists: false)))
    }

    public func createDatabaseIfNotExists(_ name: String, password: String) throws {
        try expectOk(call(.createDatabase(name, password: password, ifNotExists: true)))
    }

    /// Removes a database and its files.
    public func dropDatabase(_ name: String) throws {
        try expectOk(call(.dropDatabase(name, ifExists: false)))
    }

    public func dropDatabaseIfExists(_ name: String) throws {
        try expectOk(call(.dropDatabase(name, ifExists: true)))
    }

    public func setPassword(_ name: String, password: String) throws {
        try expectOk(call(.setPassword(name, password: password)))
    }

    public func listDatabases() throws -> [String] {
        guard case .names(let names) = try call(.listDatabases) else {
            throw unexpected("list databases")
        }
        return names
    }

    /// Moves everything the log holds into the data file.
    public func checkpoint() throws {
        try expectOk(call(.checkpoint))
    }

    /// Verifies the files of the connection's database, or of every
    /// database on an administering connection. Returns a report; throws
    /// if anything is wrong.
    public func check() throws -> String {
        guard case .text(let text) = try call(.check) else {
            throw unexpected("check")
        }
        return text
    }

    public func stats() throws -> String {
        guard case .text(let text) = try call(.stats) else {
            throw unexpected("stats")
        }
        return text
    }

    private func text(_ request: AdminRequest, _ what: String) throws -> String {
        guard case .text(let text) = try call(request) else {
            throw unexpected(what)
        }
        return text
    }

    /// Writes a base of each named database, or of every one when none is
    /// named, to the server's archive (its `DATABASE_ARCHIVE`): a copy of
    /// its data file, from which `recover` replays the log. Returns a line
    /// for each base written.
    public func base(_ databases: [String] = []) throws -> String {
        return try text(.base(databases), "base")
    }

    /// Reads the archive and reports what it holds of the histories
    /// `history` names: a database's name, the name of one history as a
    /// report gives it, or "" for all of them. With `commits`, a line for
    /// each commit: its position as `generation:offset`, its time, and its
    /// size. Fails with `.corrupt` if one of them is not whole.
    public func archive(_ history: String = "", commits: Bool = false) throws -> String {
        return try text(.archive(history: history, commits: commits), "archive")
    }

    /// Makes the database `target` what the history `from` held at a
    /// moment of the archive. `target` must not exist unless `replace`;
    /// one that is replaced keeps its password, and one that is new takes
    /// `password`. Returns what was restored.
    public func recover(from: String, to moment: Moment = .end, target: String, replace: Bool = false, password: String = "") throws -> String {
        return try text(.recover(from: from, to: moment, target: target, replace: replace, password: password), "recover")
    }

    /// Holds the named database for a move to another server: once this
    /// returns it takes no write, and a dump taken from then on holds
    /// every commit it ever acknowledged. Reads go on. The hold lasts as
    /// long as the `Held`: released, or lost with its connection or with
    /// the server, the database takes writes again. See `moveDatabase`.
    /// A server built without `cluster` refuses it.
    public func hold(_ name: String) throws -> Held {
        let lease = try client.pool.acquire()
        // Closed when the hold ends, never used again by another.
        lease.held = true
        do {
            guard let conn = lease.conn else {
                throw lost("the connection is closed")
            }
            try expectOk(conn.call(.admin(.hold(name))))
        } catch {
            lease.release()
            throw error
        }
        return Held(lease, name)
    }

    /// Asks a server of a cluster to have the named database, restoring it
    /// from the cluster's archive if no server has it. With `force`, also
    /// when another server has it: for a server that is gone for good, at
    /// the price of what it committed since its last log file reached the
    /// archive.
    public func attach(_ name: String, force: Bool = false) throws {
        try expectOk(call(.attach(name, force: force)))
    }

    /// Asks a server of a cluster to let the named database go: all of it
    /// is then in the cluster's archive, and the next connection to it has
    /// it restored on whichever server is given it.
    public func detach(_ name: String) throws {
        try expectOk(call(.detach(name)))
    }

    /// Asks a server of a cluster to make a sharded database: one
    /// database to whoever connects to it by its name, split into
    /// `shards` shards, a power of two from 1 to 1024, which the cluster
    /// spreads over its servers. Its tables are made with
    /// `Client.createShardedTable` and `Client.createReferenceTable`.
    public func createShardedDatabase(_ name: String, password: String, shards: UInt32) throws {
        try expectOk(call(.createSharded(name, password: password, shards: shards, ifNotExists: false)))
    }

    /// The same, unless a database of that name exists, which is left as
    /// it is.
    public func createShardedDatabaseIfNotExists(_ name: String, password: String, shards: UInt32) throws {
        try expectOk(call(.createSharded(name, password: password, shards: shards, ifNotExists: true)))
    }

    /// Asks a server of a cluster to make database `name` sharded where it
    /// is, of at least `shards` shards, with nothing copied and writes
    /// refused only for moments. A database that is not sharded names
    /// each of its tables in `tables` with the columns it is split by, the
    /// first of its primary key, or none for a reference table; a table
    /// that may not be what that makes it is refused by name, and nothing
    /// is changed. Of a sharded database, `tables` is empty, and shards
    /// are split until there are `shards`.
    public func shardDatabase(_ name: String, shards: UInt32, tables: [(String, [String])]) throws {
        try expectOk(call(.shard(name, shards: shards, tables: tables.map { ShardKeys(table: $0.0, columns: $0.1) })))
    }

    /// Hands a dump of the named databases, or of all of them when none is
    /// named, to `sink` piece by piece. The dump is each database as of
    /// one moment, taken without stopping writers. Returns the bytes
    /// handed over.
    public func dump(databases: [String] = [], to sink: ([UInt8]) throws -> Void) throws -> UInt64 {
        let lease = try client.pool.acquire()
        defer {
            lease.release()
        }
        guard let conn = lease.conn else {
            throw lost("the connection is closed")
        }
        var written: UInt64 = 0
        try conn.send(.admin(.dump(databases)))
        while true {
            let response = try conn.receive()
            switch response {
            case .chunk(let bytes):
                try sink(bytes)
                written += UInt64(bytes.count)
            case .ok:
                conn.settle()
                return written
            case .error(let failure):
                conn.settle()
                // An unavailable database is not asked again on this
                // connection, as with any other request.
                if failure.code == .unavailable {
                    conn.gone = true
                }
                throw failure
            default:
                throw unexpected("dump")
            }
        }
    }

    /// Loads a dump that `source` hands over piece by piece, an empty
    /// piece marking its end. Each database in it is created; one that
    /// already exists is an error unless `replace`, which swaps it for the
    /// dump's. Nothing is changed unless the whole dump is read and
    /// verified.
    public func restore(replace: Bool = false, from source: () throws -> [UInt8]) throws {
        let lease = try client.pool.acquire()
        defer {
            lease.release()
        }
        guard let conn = lease.conn else {
            throw lost("the connection is closed")
        }
        // Until the restore ends, the connection holds a half-loaded dump.
        lease.held = true
        try expectOk(conn.call(.admin(.restoreBegin(replace: replace))))
        while true {
            let piece = try source()
            if piece.isEmpty {
                break
            }
            var at = 0
            while at < piece.count {
                let end = Swift.min(piece.count, at + restoreChunkSize)
                try expectOk(conn.call(.admin(.restoreChunk(Array(piece[at..<end])))))
                at = end
            }
        }
        defer {
            lease.held = false
        }
        try expectOk(conn.call(.admin(.restoreEnd)))
    }
}

/// A moment of the archive to recover to: see `Admin.recover`.
public enum Moment: Equatable {
    /// Every commit the archive has.
    case end
    /// The commits made at or before this time.
    case time(Timestamp)
    /// The commits up to the one `Admin.archive` lists at this position
    /// (`generation:offset`).
    case position(generation: UInt64, offset: UInt64)
}

/// A database held for a move: see `Admin.hold`. Released, or dropped
/// itself, it lets go of the database, which takes writes again.
public final class Held {
    public let name: String
    private let lock = NSLock()
    private var lease: Lease?

    init(_ lease: Lease, _ name: String) {
        self.lease = lease
        self.name = name
    }

    private func take() -> Lease? {
        lock.lock()
        defer { lock.unlock() }
        let taken = lease
        lease = nil
        return taken
    }

    /// Drops the held database, on the connection that holds it. If the
    /// hold was lost meanwhile (the server restarted, the connection
    /// broke), so was the connection, and nothing is dropped: a database
    /// that took writes since it was copied is never removed by this.
    /// The hold ends with it.
    public func dropDatabase() throws {
        guard let current = take(), let conn = current.conn else {
            throw DbError(.invalidRequest, "the hold on \(String(reflecting: name)) was let go of already: nothing was dropped")
        }
        // Still marked held, the connection is closed when released.
        defer {
            current.release()
        }
        try expectOk(conn.call(.admin(.dropDatabase(name, ifExists: false))))
    }

    /// Lets go of the database, which takes writes again.
    public func release() {
        take()?.release()
    }
}

/// What a role may do: rights on tables, each one bit. Combined with
/// `union` or `|`, or written as a list: `[.read, .insert]`.
public struct Rights: Hashable, CustomStringConvertible, ExpressibleByArrayLiteral {
    /// The bits as the wire carries them.
    public let bits: UInt8

    public init(bits: UInt8) {
        self.bits = bits
    }

    public init(arrayLiteral rights: Rights...) {
        var bits: UInt8 = 0
        for right in rights {
            bits |= right.bits
        }
        self.bits = bits
    }

    public static let none = Rights(bits: 0)
    public static let read = Rights(bits: 1)
    public static let insert = Rights(bits: 2)
    public static let update = Rights(bits: 4)
    public static let delete = Rights(bits: 8)
    /// Creating, changing and dropping tables, columns and indexes.
    public static let schema = Rights(bits: 16)
    /// Insert, update and delete.
    public static let write = Rights(bits: 2 | 4 | 8)
    public static let all = Rights(bits: 31)

    /// Each right and its name, in the order of their bits.
    public static let named: [(right: Rights, name: String)] = [(Rights.read, "read"), (Rights.insert, "insert"), (Rights.update, "update"), (Rights.delete, "delete"), (Rights.schema, "schema")]

    public var isEmpty: Bool {
        return bits == 0
    }

    /// Whether these rights hold every one of `other`.
    public func contains(_ other: Rights) -> Bool {
        return bits & other.bits == other.bits
    }

    public func union(_ other: Rights) -> Rights {
        return Rights(bits: bits | other.bits)
    }

    public static func | (left: Rights, right: Rights) -> Rights {
        return left.union(right)
    }

    /// The names of the rights held, in the order of their bits.
    public var names: [String] {
        return Rights.named.filter { self.contains($0.right) }.map { $0.name }
    }

    public var description: String {
        return names.joined(separator: ", ")
    }

    /// Rights from their names, separated by commas: `read`, `insert`,
    /// `update`, `delete` and `schema`, with `write` for the middle three
    /// and `all` for every one.
    public static func parse(_ text: String) throws -> Rights {
        var rights = Rights.none
        for part in text.split(separator: ",", omittingEmptySubsequences: false) {
            let word = String(part).trimmingCharacters(in: .whitespaces)
            if word == "write" {
                rights = rights.union(Rights.write)
            } else if word == "all" {
                rights = rights.union(Rights.all)
            } else if let found = Rights.named.first(where: { $0.name == word }) {
                rights = rights.union(found.right)
            } else {
                throw DbError(.invalidRequest, "\(String(reflecting: word)) is not a right: the rights are read, insert, update, delete and schema, with write for the middle three and all for every one")
            }
        }
        return rights
    }

    /// The bits for the wire: refused if one is no right.
    func wire() throws -> UInt8 {
        if bits & ~Rights.all.bits != 0 {
            throw ValueError("\(bits) names a right that does not exist")
        }
        return bits
    }
}

/// What a role may do on one table, or on every table: one entry of
/// `Roles.list`.
public struct RoleRights: Equatable {
    public let role: String
    /// The table the rights are on; nil for the rights the role holds on
    /// every table, which every role is listed with, held or not.
    public let table: String?
    public let rights: Rights

    public init(role: String, table: String?, rights: Rights) {
        self.role = role
        self.table = table
        self.rights = rights
    }
}

/// The roles of a database. See `Client.roles`.
///
/// A role is a name with a password of its own and rights on tables. A
/// client connects as one by naming it in its configuration (`role`,
/// `?role=`) with the role's password: it may then do what the role was
/// granted and nothing else. Rights on every table and rights on one
/// table add up.
public struct Roles {
    private let client: Client

    init(_ client: Client) {
        self.client = client
    }

    private func call(_ request: AdminRequest) throws -> Response {
        return try client.exchange(.admin(request))
    }

    /// Makes a role with this password and no rights. An error if one of
    /// that name exists.
    public func create(_ name: String, password: String) throws {
        try expectOk(call(.createRole(name, password: password, ifNotExists: false)))
    }

    /// Makes a role unless one of that name exists, whose password is then
    /// left as it is.
    public func createIfNotExists(_ name: String, password: String) throws {
        try expectOk(call(.createRole(name, password: password, ifNotExists: true)))
    }

    /// Drops a role: its connections are refused from then on.
    public func drop(_ name: String) throws {
        try expectOk(call(.dropRole(name, ifExists: false)))
    }

    public func dropIfExists(_ name: String) throws {
        try expectOk(call(.dropRole(name, ifExists: true)))
    }

    /// Changes a role's password.
    public func setPassword(_ name: String, password: String) throws {
        try expectOk(call(.setRolePassword(name, password: password)))
    }

    /// Grants the rights on one table, beside those the role holds.
    public func grant(_ role: String, _ rights: Rights, on table: String) throws {
        try expectOk(call(.grant(role: role, table: table, rights: rights.wire())))
    }

    /// Grants the rights on every table, those made later included.
    public func grantEverywhere(_ role: String, _ rights: Rights) throws {
        try expectOk(call(.grant(role: role, table: nil, rights: rights.wire())))
    }

    /// Takes rights on one table from a role. Fails with
    /// `.invalidRequest`, having changed nothing, if the role holds one of
    /// them on every table: such a right is taken with `revokeEverywhere`.
    public func revoke(_ role: String, _ rights: Rights, on table: String) throws {
        try expectOk(call(.revoke(role: role, table: table, rights: rights.wire())))
    }

    /// Takes rights from a role on every table, however they were granted,
    /// those granted on one table included. When this returns, no statement
    /// that begins runs by them.
    public func revokeEverywhere(_ role: String, _ rights: Rights) throws {
        try expectOk(call(.revoke(role: role, table: nil, rights: rights.wire())))
    }

    /// Every role and what it may do: for each, its rights on every table,
    /// then its rights on each table it was granted something on.
    public func list() throws -> [RoleRights] {
        guard case .rows(let set, _) = try call(.listRoles) else {
            throw unexpected("list roles")
        }
        var listed: [RoleRights] = []
        for row in set.rows {
            guard row.count == 3, case .text(let role) = row[0], case .list(let names) = row[2] else {
                throw unexpected("list roles")
            }
            var table: String? = nil
            if case .text(let name) = row[1] {
                table = name
            }
            var rights = Rights.none
            for name in names {
                guard case .text(let word) = name else {
                    throw unexpected("list roles")
                }
                rights = rights.union(try Rights.parse(word))
            }
            listed.append(RoleRights(role: role, table: table, rights: rights))
        }
        return listed
    }
}

// MARK: - Moving a database

/// The end of the dump that a move reads: the dump failed.
private struct DumpStopped: Error {}

/// The bytes of a dump on their way from the thread that reads them from
/// the source to the restore at the destination, at most `limit` of them
/// held at a time.
private final class DumpPipe {
    private let condition = NSCondition()
    private var pieces: [[UInt8]] = []
    private var held = 0
    private let limit: Int
    private var ended = false
    private var failed = false
    private var closed = false

    init(limit: Int) {
        self.limit = limit
    }

    /// Hands a piece on, waiting while the restore is behind. Throws once
    /// the restore has stopped reading.
    func write(_ piece: [UInt8]) throws {
        if piece.isEmpty {
            return
        }
        condition.lock()
        defer { condition.unlock() }
        while !closed && held >= limit {
            condition.wait()
        }
        if closed {
            throw DbError(.io, "writing the dump: the destination stopped taking it")
        }
        pieces.append(piece)
        held += piece.count
        condition.broadcast()
    }

    /// The whole dump has been handed on.
    func end() {
        condition.lock()
        ended = true
        condition.broadcast()
        condition.unlock()
    }

    /// The dump failed: the restore stops without loading anything.
    func fail() {
        condition.lock()
        failed = true
        condition.broadcast()
        condition.unlock()
    }

    /// The restore stopped reading.
    func close() {
        condition.lock()
        closed = true
        condition.broadcast()
        condition.unlock()
    }

    /// The next piece, or none at the end of the dump.
    func read() throws -> [UInt8] {
        condition.lock()
        defer { condition.unlock() }
        while pieces.isEmpty && !ended && !failed {
            condition.wait()
        }
        if failed {
            throw DumpStopped()
        }
        if pieces.isEmpty {
            return []
        }
        let piece = pieces.removeFirst()
        held -= piece.count
        condition.broadcast()
        return piece
    }
}

/// What the thread that reads the dump ends with.
private final class DumpOutcome {
    var result: Result<UInt64, Error>? = nil
}

private func asDbError(_ error: Error) -> DbError {
    if let failure = error as? DbError {
        return failure
    }
    if let failure = error as? ValueError {
        return DbError(.invalidRequest, failure.message)
    }
    return DbError(.io, String(describing: error))
}

/// Moves a database from one server to another, with everything it holds:
/// tables, rows, counters, roles and its password. `source` and
/// `destination` are clients with each server's administrator's password.
/// Returns the bytes copied.
///
/// The database takes no write from the moment the move begins: a write
/// is answered `.unavailable`, and reads go on. It is then copied as it
/// stands, and dropped from the source only once the destination holds
/// all of it. So every commit acknowledged before the move is at the
/// destination after it, and none was acknowledged during it. A move that
/// fails, or is cut off, before the destination has been sent the end of
/// the restore leaves the database on the source, taking writes again,
/// and nothing at the destination.
///
/// The outcomes that are not one of those two come after that. The
/// connection to the source lost while it is asked to drop the database:
/// whether it did is then not known here. The connection to the
/// destination lost once it has been sent the end of the restore: whether
/// the destination put the database in place is not known here. Either
/// error says so and what to look at, and nothing is removed. And a move
/// cut off once the destination has been sent that end (its process or
/// the source killed) may leave the database on both; the source's then
/// takes writes again and is the one to keep.
///
/// The source must be a server built with `cluster`, which holds a
/// database for a move (see `Admin.hold`).
public func moveDatabase(_ name: String, from source: Client, to destination: Client) throws -> UInt64 {
    let quoted = String(reflecting: name)
    if try destination.admin.listDatabases().contains(name) {
        throw DbError(.alreadyExists, "the destination already has a database \(quoted): nothing was moved")
    }
    let held = try source.admin.hold(name)
    defer {
        held.release()
    }
    // The dump is read on a thread of its own and restored on this one, a
    // megabyte at most between them.
    let pipe = DumpPipe(limit: restoreChunkSize)
    let dumped = DumpOutcome()
    let finished = DispatchSemaphore(value: 0)
    DispatchQueue.global().async {
        do {
            let bytes = try source.admin.dump(databases: [name]) { piece in
                try pipe.write(piece)
            }
            pipe.end()
            dumped.result = .success(bytes)
        } catch {
            pipe.fail()
            dumped.result = .failure(error)
        }
        finished.signal()
    }
    var restoreFailure: Error? = nil
    do {
        try destination.admin.restore(replace: false) {
            try pipe.read()
        }
    } catch {
        restoreFailure = error
        // The dump stops at its next piece instead of waiting for a
        // reader.
        pipe.close()
    }
    finished.wait()
    // A restore that failed stopped the dump too: its reason is the one.
    if let failure = restoreFailure, !(failure is DumpStopped) {
        let e = asDbError(failure)
        if e.code == .connection {
            // Lost on the way, the restore's end may have reached the
            // destination, which then put the database in place.
            throw DbError(e.code, "database \(quoted) was not moved: the connection to the destination was lost (\(e.message)); it takes writes again here; if the destination now has \(quoted) (`database list` there), drop it there")
        }
        throw DbError(e.code, "database \(quoted) was not moved: the destination did not take it: \(e.message)")
    }
    let bytes: UInt64
    switch dumped.result {
    case .some(.success(let copied)):
        bytes = copied
    case .some(.failure(let failure)):
        // The restore stopped before its end: it loaded nothing. Nothing
        // is left to chance.
        _ = try? destination.admin.dropDatabaseIfExists(name)
        let e = asDbError(failure)
        throw DbError(e.code, "database \(quoted) was not moved: the source did not give it whole: \(e.message)")
    case .none:
        preconditionFailure("the dump's thread ended without an outcome")
    }
    do {
        try held.dropDatabase()
        return bytes
    } catch let failure as DbError where failure.code == .connection {
        throw DbError(.connection, "database \(quoted) was copied to the destination, and the connection to the source was lost as it was asked to drop it: \(failure.message). Look at the source (`database list`). If it no longer has \(quoted), the move is done. If it has, it takes writes again and is the one to keep: drop the copy at the destination")
    } catch {
        // The source refused, and keeps the database: the copy goes.
        let e = asDbError(error)
        let copy: String
        do {
            try destination.admin.dropDatabase(name)
            copy = "the copy at the destination was removed"
        } catch {
            copy = "the copy at the destination could not be removed (\(asDbError(error).message)): drop it there"
        }
        throw DbError(e.code, "database \(quoted) was not moved: the source would not drop it (\(e.message)); it takes writes again, and \(copy)")
    }
}
