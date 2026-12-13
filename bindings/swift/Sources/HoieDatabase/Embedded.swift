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
        // Whole milliseconds, at least one: 0 would mean no limit.
        var millis: UInt64 = 0
        if let timeout = timeout {
            let wanted = (timeout * 1000).rounded(.up)
            if wanted < 1 {
                millis = 1
            } else if wanted < 18_446_744_073_709_551_616.0 {
                millis = UInt64(wanted)
            }
        }
        var answer: UnsafeMutablePointer<UInt8>? = nil
        var length: Int = 0
        var error: UnsafeMutablePointer<CChar>? = nil
        let status: Int32 = frame.withUnsafeBufferPointer { buffer -> Int32 in
            return hoie_db_call(handle, buffer.baseAddress, buffer.count, millis, &answer, &length, &error)
        }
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
    public static func open(_ path: String) throws -> Embedded {
        if path.utf8.contains(0) {
            throw DbError(.io, "the path \(path) holds a zero byte")
        }
        var error: UnsafeMutablePointer<CChar>? = nil
        guard let directory = hoie_db_open(path, &error) else {
            throw DbError(.io, taken(error))
        }
        return Embedded(directory)
    }

    /// A client of the database `name`, as its owner: the database is
    /// created if there is none of that name. It is a client of the
    /// database as it is now: if the database is dropped, or restored
    /// over, ask again. The settings are a `Config`'s, in seconds.
    public func database(_ name: String, poolSize: Int? = nil, statementTimeout: Double? = nil, lockWait: Double? = nil) throws -> Client {
        if name.utf8.contains(0) {
            throw DbError(.invalidRequest, "a database's name cannot hold a zero byte")
        }
        var error: UnsafeMutablePointer<CChar>? = nil
        guard let pointer = hoie_db_database(directory, name, &error) else {
            throw DbError(.io, taken(error))
        }
        return try client(DatabaseHandle(pointer), name, poolSize, statementTimeout, lockWait)
    }

    /// A client on no database: for creating, dropping and listing them,
    /// and restoring.
    public func admin() throws -> Client {
        var error: UnsafeMutablePointer<CChar>? = nil
        guard let pointer = hoie_db_admin(directory, &error) else {
            throw DbError(.io, taken(error))
        }
        return try client(DatabaseHandle(pointer), "", nil, nil, nil)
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

    private func client(_ database: DatabaseHandle, _ name: String, _ poolSize: Int?, _ statementTimeout: Double?, _ lockWait: Double?) throws -> Client {
        var config = Config(host: "", port: 0, database: name)
        if let poolSize = poolSize {
            config.poolSize = poolSize
        }
        if let statementTimeout = statementTimeout {
            config.statementTimeout = statementTimeout
        }
        if let lockWait = lockWait {
            config.lockWait = lockWait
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
