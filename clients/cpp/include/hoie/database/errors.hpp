// The one error a caller sees from the database, and its codes.

#ifndef HOIE_DATABASE_ERRORS_HPP
#define HOIE_DATABASE_ERRORS_HPP

#include <cstdint>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>

namespace hoie::database {

/// What went wrong, in a form code can branch on. The numbers are the
/// wire protocol's.
enum class ErrorCode : std::uint8_t {
    /// A unique index already holds the key. `DbError::constraint` names it.
    UniqueViolation = 1,
    /// A row points at a parent that is not there, or a parent still has
    /// children that forbid its removal.
    ForeignKeyViolation = 2,
    /// NULL in a column that does not allow it.
    NotNullViolation = 3,
    /// A row fails one of its table's checks.
    CheckViolation = 4,
    /// A value of the wrong type for its column or for an operator.
    TypeMismatch = 5,
    /// No such database, table, column or index.
    NotFound = 6,
    /// A database, table, column or index of that name is already there.
    AlreadyExists = 7,
    /// The request makes no sense as written.
    InvalidRequest = 8,
    /// An index key longer than the engine can store.
    KeyTooLong = 9,
    /// Waited too long for the write lock or a named lock.
    LockTimeout = 10,
    /// The statement ran past its deadline.
    Timeout = 11,
    /// The transaction was already ended, by an error or by the server.
    TransactionAborted = 12,
    /// Wrong name or password, or no right to the database.
    AccessDenied = 13,
    /// The client and the server do not speak the same protocol version.
    ProtocolMismatch = 14,
    /// The connection broke. Whether the last request took effect is not
    /// known.
    Connection = 15,
    /// The disk failed under the server.
    Io = 16,
    /// The server found its own files damaged.
    Corrupt = 17,
    /// The server is shutting down or cannot take the request now.
    Unavailable = 18,
    /// A bug in the server.
    Internal = 19,
    /// Arithmetic that has no answer: division by zero, overflow.
    Arithmetic = 20,
    /// A number too large for its column.
    OutOfRange = 21,
    /// An optimistic transaction was told something that a commit made
    /// beside it has since changed. Nothing of it took effect: run it
    /// again.
    Conflict = 22,
    /// A prepared statement was named by its number alone on a connection
    /// that does not keep it. Only in answer to a request this client
    /// does not send (protocol version 3).
    NotPrepared = 23,
    /// A statement of a batch did not affect as many rows as the batch
    /// said it must. Only in answer to a request this client does not
    /// send (protocol version 3).
    Unmet = 24,
    /// A shard of a sharded database was sent a row whose shard key
    /// another shard holds, and wrote nothing. Only in answer to a
    /// statement sent to a shard by the shard's own name: this client
    /// sends the statements of a sharded database to the database, which
    /// finds their shard (protocol version 11).
    WrongShard = 25,
    /// An exclusive transaction of a sharded database was sent a statement
    /// for a second shard: a transaction that is the only writer is on one
    /// shard. The statement was not run. `Client::transaction`, refused so
    /// in its run as the only writer, runs its work beside the other
    /// writers again, where it may span shards (protocol version 11).
    SeveralShards = 26,
};

/// The code a number on the wire stands for. One this version does not
/// know reads as `Internal`, as the server's own decoder has it.
ErrorCode error_code_from_wire(std::uint8_t number) noexcept;

/// The code's name as the protocol writes it: `UniqueViolation`.
std::string_view name(ErrorCode code) noexcept;

/// An error from the server, or from the connection to it.
class DbError : public std::runtime_error {
public:
    DbError(ErrorCode code, std::string message, std::optional<std::string> constraint = std::nullopt, std::optional<std::string> table = std::nullopt);

    ErrorCode code() const noexcept { return code_; }
    /// The message alone; `what()` adds the constraint, if there is one.
    const std::string& message() const noexcept { return message_; }
    /// The index, column or check that was broken, for the constraint
    /// errors.
    const std::optional<std::string>& constraint() const noexcept { return constraint_; }
    /// The table of the broken constraint.
    const std::optional<std::string>& table() const noexcept { return table_; }

    /// Whether a constraint of this name was the one violated.
    bool violates(std::string_view constraint) const noexcept { return constraint_ && *constraint_ == constraint; }
    bool is_unique_violation() const noexcept { return code_ == ErrorCode::UniqueViolation; }

    friend bool operator==(const DbError& a, const DbError& b) noexcept {
        return a.code_ == b.code_ && a.message_ == b.message_ && a.constraint_ == b.constraint_ && a.table_ == b.table_;
    }

private:
    ErrorCode code_;
    std::string message_;
    std::optional<std::string> constraint_;
    std::optional<std::string> table_;
};

/// The server sent something this client cannot read: a `DbError` of code
/// `Connection`.
class ProtocolError : public DbError {
public:
    explicit ProtocolError(std::string_view what);
};

namespace detail {
/// Text in double quotes, escaped as the server and the Rust client quote
/// names in their messages: `"orders"`.
std::string quoted(std::string_view text);
}  // namespace detail

}  // namespace hoie::database

#endif
