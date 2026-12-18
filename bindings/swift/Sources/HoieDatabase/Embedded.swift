// The database held in the application's process: the client of
// `HoieDatabaseClient`, the one an application connects to a server
// with, on a data directory it holds itself.
//
//     import HoieDatabase
//
//     let here = try Embedded.open("./data")
//     let db = try here.database("shop")   // a `Client`; the database is created if it is not there
//     try db.createTableIfNotExists(TableDef("items").column(ColumnDef("id", .int)).primaryKey(["id"]))
//     try here.close()
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the library of `bindings/c` answers them as a server would, in this
// process, on threads of its own.

import CHoieDatabase
import Foundation
@_exported import HoieDatabaseClient

/// The message the library wrote, freed once read.
private func taken(_ message: UnsafeMutablePointer<CChar>?) -> String {
    guard let message = message else {
        return "the library gave no reason"
    }
    let text = String(cString: message)
    hoie_db_string_free(message)
    return text
}

/// A failure of the library under a connection, which ends the
/// connection as a socket's error does.
struct EmbeddedFailure: Error, CustomStringConvertible {
    let description: String
}

/// One connection of a database of the directory.
final class EmbeddedConnection: Transport {
    private let handle: OpaquePointer?

    init(_ handle: OpaquePointer?) {
        self.handle = handle
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        guard let handle = handle else {
            throw EmbeddedFailure(description: "the library made no connection")
        }
        let millis = Self.libraryWait(timeout)
        return try Self.answered { answer, length, error in
            frame.withUnsafeBufferPointer { buffer -> Int32 in
                return hoie_db_call(handle, buffer.baseAddress, buffer.count, millis, answer, length, error)
            }
        }
    }

    func beginSerial(lockWait: Double, timeout: Double?) throws -> [UInt8]? {
        guard let handle = handle else {
            throw EmbeddedFailure(description: "the library made no connection")
        }
        let millis = Self.libraryWait(timeout)
        // Whole milliseconds, as a client's lock wait is sent to a server.
        var wait: UInt64 = 0
        if lockWait > 0 {
            let wanted = lockWait * 1000
            wait = wanted < 18_446_744_073_709_551_616.0 ? UInt64(wanted) : UInt64.max
        }
        return try Self.answered { answer, length, error in
            return hoie_db_begin_serial(handle, wait, millis, answer, length, error)
        }
    }

    /// A timeout as the library takes it: whole milliseconds, at least
    /// one, since 0 means no limit.
    private static func libraryWait(_ timeout: Double?) -> UInt64 {
        guard let timeout = timeout else {
            return 0
        }
        let wanted = (timeout * 1000).rounded(.up)
        if wanted < 1 {
            return 1
        }
        return wanted < 18_446_744_073_709_551_616.0 ? UInt64(wanted) : 0
    }

    /// What a call of the library answered, its copy freed; or the
    /// connection's end, thrown.
    private static func answered(
        _ call: (UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>, UnsafeMutablePointer<Int>, UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>) -> Int32
    ) throws -> [UInt8] {
        var answer: UnsafeMutablePointer<UInt8>? = nil
        var length: Int = 0
        var error: UnsafeMutablePointer<CChar>? = nil
        let status = call(&answer, &length, &error)
        if status == HOIE_DB_OK {
            guard let bytes = answer else {
                return []
            }
            let copied = Array(UnsafeBufferPointer(start: bytes, count: length))
            hoie_db_bytes_free(bytes, length)
            return copied
        }
        let message = taken(error)
        if status == HOIE_DB_TIMED_OUT {
            throw TransportTimeout()
        }
        throw EmbeddedFailure(description: message)
    }

    func close() {
        if let handle = handle {
            hoie_db_connection_close(handle)
        }
    }

    deinit {
        if let handle = handle {
            hoie_db_connection_free(handle)
        }
    }
}

/// A database of the directory, as it was when asked for.
final class DatabaseHandle {
    private let pointer: OpaquePointer

    init(_ pointer: OpaquePointer) {
        self.pointer = pointer
    }

    func connect() -> any Transport {
        return EmbeddedConnection(hoie_db_connect(pointer))
    }

    /// Makes no more connections; the ones made go on until they close.
    func release() {
        hoie_db_database_release(pointer)
    }

    deinit {
        hoie_db_database_free(pointer)
    }
}

/// A client made here and the database it was made on, to be closed with
/// the directory; neither is kept alive by being remembered.
private struct Made {
    weak var client: Client?
    weak var database: DatabaseHandle?
}

/// The databases of one data directory, open in this process.
public final class Embedded {
    /// The longest an archive keeps commits for, in seconds, short of for
    /// ever: 36500 days.
    public static let longestArchiveKeep: Double = 36_500 * 86_400

    private let directory: OpaquePointer
    private let lock = NSLock()
    private var made: [Made] = []
    /// Set under `lock` once `close` has taken `made`, so that a client
    /// made while it closes is not added after it.
    private var closed = false

    private init(_ directory: OpaquePointer) {
        self.directory = directory
    }

    /// Opens the databases of the directory at `path`, creating it if it
    /// is not there and recovering each database, as a server does when
    /// it starts. One process has a directory at a time: while this one
    /// holds it, another process, or a server, cannot open it, and this
    /// throws a `DbError` with the code `.io` saying so.
    ///
    /// The settings are a server's (docs/OPERATIONS.md in the repository),
    /// times in seconds; what is left nil is a server's default:
    ///
    /// - `cacheMB`: memory for cached pages, shared by every database, in
    ///   MB (DATABASE_CACHE_MB): 32.
    /// - `sync`: whether a commit waits for the disk: true. False is for
    ///   tests: a crash can then lose the last moments of commits, never
    ///   corrupt them.
    /// - `lockWait`: how long a write that is not in a transaction waits
    ///   for the database's write lock: 30. A client's own `lockWait` is
    ///   how long its transactions wait.
    /// - `slowStatement`: a statement that takes this long or longer is
    ///   written to the process's standard error, with what it read
    ///   (DATABASE_SLOW_MS). Nil writes none.
    /// - `plan`: whether a query that names no way in has one chosen for
    ///   it (DATABASE_PLAN): true. False: it reads its whole table.
    /// - `archive`: a directory to keep the log in beyond its checkpoints,
    ///   so that a database can be restored as it stood at a moment
    ///   (DATABASE_ARCHIVE). Nil keeps none.
    /// - `archiveEvery`: with an archive, the longest a commit waits
    ///   before its log file is copied there (DATABASE_ARCHIVE_SECONDS):
    ///   60; zero leaves it to the ordinary checkpoints.
    /// - `archiveKeep`: with an archive, how far back it restores to
    ///   (DATABASE_ARCHIVE_DAYS): 7 days; zero keeps everything, for ever.
    ///   At most `longestArchiveKeep`.
    ///
    /// Settings that cannot be, such as a negative time, throw a `DbError`
    /// with the code `.invalidRequest`, and nothing is opened.
    public static func open(
        _ path: String, cacheMB: UInt64? = nil, sync: Bool? = nil, lockWait: Double? = nil, slowStatement: Double? = nil, plan: Bool? = nil,
        archive: String? = nil, archiveEvery: Double? = nil, archiveKeep: Double? = nil
    ) throws -> Embedded {
        if path.utf8.contains(0) {
            throw DbError(.io, "the path \(path) holds a zero byte")
        }
        var settings = HoieDbSettings()
        settings.size = MemoryLayout<HoieDbSettings>.size
        guard hoie_db_settings_default(&settings) == HOIE_DB_OK else {
            throw DbError(.internal, "the library did not fill the settings of the directory")
        }
        if let cacheMB = cacheMB {
            guard cacheMB <= UInt64(Int.max) >> 20 else {
                throw invalidSetting("a page cache of \(cacheMB) MB is more than this machine can address")
            }
            settings.cache_mb = cacheMB
        }
        if let sync = sync {
            settings.sync = sync ? 1 : 0
        }
        if let lockWait = lockWait {
            settings.lock_wait_ms = try millis(lockWait, "the lock wait")
        }
        if let slowStatement = slowStatement {
            settings.slow_ms = try Int64(clamping: millis(slowStatement, "the slow statement"))
        }
        if let plan = plan {
            settings.plan = plan ? 1 : 0
        }
        if let archiveEvery = archiveEvery {
            settings.archive_every_ms = try millis(archiveEvery, "the archive's wait")
        }
        if let archiveKeep = archiveKeep {
            guard archiveKeep <= longestArchiveKeep else {
                throw invalidSetting("an archive keeps commits for at most 36500 days, or for ever (zero)")
            }
            settings.archive_keep_ms = try millis(archiveKeep, "the archive's keep")
        }
        var error: UnsafeMutablePointer<CChar>? = nil
        let opened: OpaquePointer?
        if let archive = archive {
            guard !archive.isEmpty && !archive.utf8.contains(0) else {
                throw invalidSetting("the archive is not the path of a directory")
            }
            opened = archive.withCString { named -> OpaquePointer? in
                settings.archive = named
                return hoie_db_open_with(path, &settings, &error)
            }
        } else {
            opened = hoie_db_open_with(path, &settings, &error)
        }
        guard let directory = opened else {
            throw DbError(.io, taken(error))
        }
        return Embedded(directory)
    }

    private static func invalidSetting(_ why: String) -> DbError {
        return DbError(.invalidRequest, "invalid setting of the directory: \(why)")
    }

    /// Seconds of the settings as whole milliseconds, as the library takes them.
    private static func millis(_ seconds: Double, _ what: String) throws -> UInt64 {
        guard seconds.isFinite && seconds >= 0 && seconds < 18_446_744_073_709_551_616.0 else {
            throw invalidSetting("\(what) is not a time: \(seconds) seconds")
        }
        let wanted = (seconds * 1000).rounded()
        return wanted < 18_446_744_073_709_551_616.0 ? UInt64(wanted) : UInt64.max
    }

    /// A client of the database `name`, as its owner: the database is
    /// created if there is none of that name. It is a client of the
    /// database as it is now: if the database is dropped, or restored
    /// over, ask again. The settings are a `Config`'s, times in seconds;
    /// what is left nil is a `Config`'s default.
    public func database(
        _ name: String, poolSize: Int? = nil, statementTimeout: Double? = nil, lockWait: Double? = nil, optimisticRuns: Int? = nil
    ) throws -> Client {
        return try client(handle(name), name, Settings(poolSize: poolSize, statementTimeout: statementTimeout, lockWait: lockWait, optimisticRuns: optimisticRuns))
    }

    /// The database `name` of the directory, created if there is none of
    /// that name.
    func handle(_ name: String) throws -> DatabaseHandle {
        if name.utf8.contains(0) {
            throw DbError(.invalidRequest, "a database's name cannot hold a zero byte")
        }
        var error: UnsafeMutablePointer<CChar>? = nil
        guard let pointer = hoie_db_database(directory, name, &error) else {
            throw DbError(.io, taken(error))
        }
        return DatabaseHandle(pointer)
    }

    /// A client on no database: for creating, dropping and listing them,
    /// and restoring.
    public func admin() throws -> Client {
        var error: UnsafeMutablePointer<CChar>? = nil
        guard let pointer = hoie_db_admin(directory, &error) else {
            throw DbError(.io, taken(error))
        }
        return try client(DatabaseHandle(pointer), "", Settings())
    }

    /// Writes a checkpoint of every database, so that the next opening
    /// has nothing to replay, and closes the clients made here. A
    /// transaction or a lock still held keeps the files open until it
    /// ends. Not calling this loses nothing: what was committed is in the
    /// log, and the next opening replays it.
    public func close() throws {
        lock.lock()
        closed = true
        let all = made
        made = []
        lock.unlock()
        // Each database makes no more connections before its client is
        // closed, so that a connection its pool asks for in between is
        // refused and not left open.
        for entry in all {
            entry.database?.release()
        }
        for entry in all {
            entry.client?.close()
        }
        var code: UInt8 = 0
        var error: UnsafeMutablePointer<CChar>? = nil
        let status = hoie_db_close(directory, &code, &error)
        if status == HOIE_DB_REFUSED {
            throw DbError(ErrorCode.fromWire(code), taken(error))
        }
        if status != HOIE_DB_OK {
            throw DbError(.io, taken(error))
        }
    }

    /// The settings of a `Config` a client made here takes.
    private struct Settings {
        var poolSize: Int? = nil
        var statementTimeout: Double? = nil
        var lockWait: Double? = nil
        var optimisticRuns: Int? = nil
    }

    private func client(_ database: DatabaseHandle, _ name: String, _ settings: Settings) throws -> Client {
        var config = Config(host: "", port: 0, database: name)
        if let poolSize = settings.poolSize {
            config.poolSize = poolSize
        }
        if let statementTimeout = settings.statementTimeout {
            config.statementTimeout = statementTimeout
        }
        if let lockWait = settings.lockWait {
            config.lockWait = lockWait
        }
        if let optimisticRuns = settings.optimisticRuns {
            config.optimisticRuns = optimisticRuns
        }
        let connected = try Client.connect(config, connector: { database.connect() })
        lock.lock()
        if closed {
            lock.unlock()
            // The directory was closed while this client was made: it is
            // closed here, as `close` would have closed it.
            database.release()
            connected.close()
            throw DbError(.unavailable, "the directory was closed")
        }
        made = made.filter { $0.client != nil }
        made.append(Made(client: connected, database: database))
        lock.unlock()
        return connected
    }

    deinit {
        hoie_db_directory_free(directory)
    }
}
