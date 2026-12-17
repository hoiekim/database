// The client: statements, transactions, named locks, administration.

import Foundation

/// How many times `Client.transaction` runs its work beside other writers
/// before it runs it as the only one.
let optimisticRuns = 2

/// The size of the pieces `Admin.restore` sends a dump in.
let restoreChunkSize = 1 << 20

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
    private let lock = NSLock()
    private var conflictSeen = false

    init(_ lease: Lease) {
        self.lease = lease
    }

    /// Whether the server has ended the transaction because a commit made
    /// beside it changed something it had read: it can be run again. Only
    /// an optimistic transaction ever is.
    public var conflicted: Bool {
        lock.lock()
        defer { lock.unlock() }
        return conflictSeen
    }

    private func note(_ error: Error) {
        if let failure = error as? DbError, failure.code == .conflict {
            conflictSeen = true
        }
    }

    override func exchange(_ request: Request) throws -> Response {
        lock.lock()
        defer { lock.unlock() }
        guard let conn = lease?.conn else {
            throw endedError()
        }
        do {
            return try conn.call(request)
        } catch {
            note(error)
            throw error
        }
    }

    private func finish(_ request: Request) throws {
        lock.lock()
        defer { lock.unlock() }
        let taken = lease
        lease = nil
        guard let current = taken, let conn = current.conn else {
            throw endedError()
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
        return lease == nil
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

/// A handle on the database, safe to share between threads. It keeps a
/// small pool of connections and opens them as they are needed.
public final class Client: Db {
    public let config: Config
    let pool: Pool
    private let lockWaitMs: UInt64

    /// With a `connector`, the connections are the ones it opens and the
    /// address in `config` is not used. Times in `config` that the wire
    /// cannot carry are refused here.
    public init(config: Config, connector: Connector? = nil) throws {
        _ = try millis(config.connectTimeout, "a connect timeout")
        _ = try millis(config.statementTimeout, "a statement timeout")
        lockWaitMs = try millis(config.lockWait, "a lock wait")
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
        let lease = try pool.acquire()
        defer {
            lease.release()
        }
        guard let conn = lease.conn else {
            throw lost("the connection is closed")
        }
        return try conn.call(request)
    }

    /// Whether the server answers.
    public func ping() throws {
        try expectOk(exchange(.ping))
    }

    /// Closes idle connections. The client can still be used and will
    /// reconnect.
    public func close() {
        pool.clear()
    }

    // Transactions

    private func begin(_ kind: TxnKind) throws -> Transaction {
        let lease = try pool.acquire()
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

    /// Runs `work(tx)` in a writing transaction: commits if it returns,
    /// rolls back if it throws. The result is as if nothing else had
    /// written while it ran.
    ///
    /// `work` may be called more than once. It runs first beside other
    /// writers (see `beginOptimistic`). If another writer's commit then
    /// proves to have changed something it read, that run is undone whole
    /// and `work` is called again: once more the same way, and after that
    /// as the database's only writer, which cannot fail so. `work` should
    /// therefore do nothing but talk to the database through the
    /// transaction it is given; use `exclusive` for work that must run
    /// exactly once.
    public func transaction<T>(_ work: (Transaction) throws -> T) throws -> T {
        for _ in 0..<optimisticRuns {
            let tx = try beginOptimistic()
            let value: T
            do {
                value = try work(tx)
            } catch {
                let conflicted = tx.conflicted
                tx.abandon()
                if conflicted {
                    continue
                }
                throw error
            }
            do {
                try tx.commit()
                return value
            } catch let failure as DbError {
                if failure.code != .conflict {
                    throw failure
                }
            }
        }
        return try exclusive(work)
    }

    /// Runs `work(tx)`, once, in a transaction that is the database's
    /// only writer while it runs (see `begin`).
    public func exclusive<T>(_ work: (Transaction) throws -> T) throws -> T {
        let tx = try begin()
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
    /// of the database.
    public func read<T>(_ work: (Transaction) throws -> T) throws -> T {
        let tx = try beginRead()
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
