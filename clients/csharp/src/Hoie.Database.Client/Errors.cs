// The one error a caller sees, and its codes.

using System;

namespace Hoie.Database.Client;

/// <summary>What went wrong, in a form code can branch on. The numbers are the wire's.</summary>
public enum ErrorCode : byte
{
    /// <summary>A unique index already holds the key. <see cref="DbException.Constraint"/> names it.</summary>
    UniqueViolation = 1,
    /// <summary>A row points at a parent that is not there, or a parent still has children that forbid its removal.</summary>
    ForeignKeyViolation = 2,
    /// <summary>NULL in a column that does not allow it.</summary>
    NotNullViolation = 3,
    /// <summary>A row fails one of its table's checks.</summary>
    CheckViolation = 4,
    /// <summary>A value of the wrong type for its column or for an operator.</summary>
    TypeMismatch = 5,
    /// <summary>No such database, table, column or index.</summary>
    NotFound = 6,
    /// <summary>A database, table, column or index of that name is already there.</summary>
    AlreadyExists = 7,
    /// <summary>The request makes no sense as written.</summary>
    InvalidRequest = 8,
    /// <summary>An index key longer than the engine can store.</summary>
    KeyTooLong = 9,
    /// <summary>Waited too long for the write lock or a named lock.</summary>
    LockTimeout = 10,
    /// <summary>The statement ran past its deadline.</summary>
    Timeout = 11,
    /// <summary>The transaction was already ended, by an error or by the server.</summary>
    TransactionAborted = 12,
    /// <summary>Wrong name or password, or no right to the database.</summary>
    AccessDenied = 13,
    /// <summary>The client and the server do not speak the same protocol version.</summary>
    ProtocolMismatch = 14,
    /// <summary>The connection broke. Whether the last request took effect is not known.</summary>
    Connection = 15,
    /// <summary>The disk failed under the server.</summary>
    Io = 16,
    /// <summary>The server found its own files damaged.</summary>
    Corrupt = 17,
    /// <summary>The server is shutting down or cannot take the request now.</summary>
    Unavailable = 18,
    /// <summary>A bug in the server.</summary>
    Internal = 19,
    /// <summary>Arithmetic that has no answer: division by zero, overflow.</summary>
    Arithmetic = 20,
    /// <summary>A number too large for its column.</summary>
    OutOfRange = 21,
    /// <summary>
    /// An optimistic transaction was told something that a commit made
    /// beside it has since changed. Nothing of it took effect: run it again.
    /// </summary>
    Conflict = 22,
    /// <summary>
    /// A prepared statement was named by its number alone on a connection
    /// that does not keep it. The client sends the statement again by
    /// itself, so this reaches nobody.
    /// </summary>
    NotPrepared = 23,
    /// <summary>
    /// A statement of a batch did not affect as many rows as the batch said
    /// it must (<see cref="Batch.Expect"/>). Nothing of the batch took effect.
    /// </summary>
    Unmet = 24,
    /// <summary>
    /// A shard of a sharded database was sent a row whose shard key another
    /// shard holds. Only a client that sends statements to the shards itself
    /// is told so; this one sends every statement to the database, which
    /// finds the shard.
    /// </summary>
    WrongShard = 25,
    /// <summary>
    /// A transaction that is the only writer was sent a statement for a
    /// second shard of a sharded database, where it is on one. The statement
    /// was not run. A transaction that runs beside the other writers may
    /// span shards, and <see cref="Client.TransactionAsync{T}"/> goes back
    /// to such runs by itself.
    /// </summary>
    SeveralShards = 26,
}

/// <summary>An error from the server, or from the connection to it.</summary>
public class DbException : Exception
{
    public DbException(ErrorCode code, string message, string? constraint = null, string? table = null, Exception? inner = null)
        : base(message, inner)
    {
        Code = code;
        Constraint = constraint;
        Table = table;
    }

    public ErrorCode Code { get; }

    /// <summary>The index, column or check that was broken, for the constraint errors.</summary>
    public string? Constraint { get; }

    public string? Table { get; }

    /// <summary>Whether a constraint of this name was the one violated.</summary>
    public bool Violates(string constraint) => Constraint == constraint;

    public bool IsUniqueViolation => Code == ErrorCode.UniqueViolation;

    /// <summary>
    /// The code a number on the wire stands for. One this version does not
    /// know reads as <see cref="ErrorCode.Internal"/>, as the server's own decoder has it.
    /// </summary>
    public static ErrorCode CodeFromWire(byte code) =>
        code is >= (byte)ErrorCode.UniqueViolation and <= (byte)ErrorCode.SeveralShards ? (ErrorCode)code : ErrorCode.Internal;

    internal static DbException Lost(string what) =>
        new(ErrorCode.Connection, $"connection to the database lost: {what}");

    internal static DbException Unexpected(string what) =>
        new(ErrorCode.Connection, $"the server answered {what} with something else");
}

/// <summary>The server sent something this client cannot read.</summary>
public sealed class ProtocolException : DbException
{
    public ProtocolException(string what)
        : base(ErrorCode.Connection, $"malformed message: {what}")
    {
    }
}
