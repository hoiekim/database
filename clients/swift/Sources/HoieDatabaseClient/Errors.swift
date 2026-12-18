// The one error a caller sees from the database, and its codes.

import Foundation

/// What went wrong, in a form code can branch on. The raw values are the
/// numbers the wire gives them.
public enum ErrorCode: UInt8, CaseIterable {
    /// A unique index already holds the key. `DbError.constraint` names it.
    case uniqueViolation = 1
    /// A row points at a parent that is not there, or a parent still has
    /// children that forbid its removal.
    case foreignKeyViolation = 2
    /// NULL in a column that does not allow it.
    case notNullViolation = 3
    /// A row fails one of its table's checks.
    case checkViolation = 4
    /// A value of the wrong type for its column or for an operator.
    case typeMismatch = 5
    /// No such database, table, column or index.
    case notFound = 6
    /// A database, table, column or index of that name is already there.
    case alreadyExists = 7
    /// The request makes no sense as written.
    case invalidRequest = 8
    /// An index key longer than the engine can store.
    case keyTooLong = 9
    /// Waited too long for the write lock or a named lock.
    case lockTimeout = 10
    /// The statement ran past its deadline.
    case timeout = 11
    /// The transaction was already ended, by an error or by the server.
    case transactionAborted = 12
    /// Wrong name or password, or no right to the database.
    case accessDenied = 13
    /// The client and the server do not speak the same protocol version.
    case protocolMismatch = 14
    /// The connection broke. Whether the last request took effect is not
    /// known.
    case connection = 15
    /// The disk failed under the server.
    case io = 16
    /// The server found its own files damaged.
    case corrupt = 17
    /// The server is shutting down or cannot take the request now.
    case unavailable = 18
    /// A bug in the server.
    case `internal` = 19
    /// Arithmetic that has no answer: division by zero, overflow.
    case arithmetic = 20
    /// A number too large for its column.
    case outOfRange = 21
    /// An optimistic transaction was told something that a commit made
    /// beside it has since changed. Nothing of it took effect: run it
    /// again.
    case conflict = 22
    /// A prepared statement was named by its number alone on a connection
    /// that does not keep it. The client sends it again with the
    /// statement, so a caller does not see this.
    case notPrepared = 23
    /// A statement of a batch did not affect as many rows as
    /// `Batch.expect` said it must: nothing of the batch took effect.
    case unmet = 24
    /// A shard of a sharded database was sent a row whose shard key
    /// another shard holds. Nothing was written. Only a statement sent
    /// to a shard by the shard's own name is answered so: one sent to
    /// the database, as this client sends them, is taken to its shard
    /// by the server.
    case wrongShard = 25
    /// A transaction that is its shard's only writer (`begin`,
    /// `exclusive`) was sent a statement for a second shard of a sharded
    /// database. The statement was not run: end the transaction, and run
    /// it as an optimistic one, which may span shards. `transaction`
    /// does so by itself.
    case severalShards = 26

    /// The code a number on the wire stands for. One this version does not
    /// know reads as `.internal`, as the server's own decoder has it.
    public static func fromWire(_ number: UInt8) -> ErrorCode {
        return ErrorCode(rawValue: number) ?? .internal
    }
}

/// An error from the server, or from the connection to it.
public struct DbError: Error, Equatable, CustomStringConvertible {
    public let code: ErrorCode
    public let message: String
    /// The index, column or check that was broken, for the constraint
    /// errors.
    public let constraint: String?
    public let table: String?

    public init(_ code: ErrorCode, _ message: String, constraint: String? = nil, table: String? = nil) {
        self.code = code
        self.message = message
        self.constraint = constraint
        self.table = table
    }

    /// Whether a constraint of this name was the one violated.
    public func violates(_ constraint: String) -> Bool {
        return self.constraint == constraint
    }

    public var isUniqueViolation: Bool {
        return code == .uniqueViolation
    }

    /// The message, and the constraint in brackets when there is one.
    public var description: String {
        if let constraint = constraint {
            return "\(message) (\(constraint))"
        }
        return message
    }
}

extension DbError: LocalizedError {
    public var errorDescription: String? {
        return description
    }
}

/// The error for a message from the server that this client cannot read.
func malformed(_ what: String) -> DbError {
    return DbError(.connection, "malformed message: \(what)")
}
