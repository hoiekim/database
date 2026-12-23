package database

import (
	"errors"
	"fmt"
)

// ErrorCode is what went wrong, in a form code can branch on.
type ErrorCode uint8

// The codes, numbered as on the wire.
const (
	// CodeUniqueViolation: a unique index already holds the key.
	// DbError.Constraint names it.
	CodeUniqueViolation ErrorCode = 1
	// CodeForeignKeyViolation: a row points at a parent that is not
	// there, or a parent still has children that forbid its removal.
	CodeForeignKeyViolation ErrorCode = 2
	// CodeNotNullViolation: NULL in a column that does not allow it.
	CodeNotNullViolation ErrorCode = 3
	// CodeCheckViolation: a row fails one of its table's checks.
	CodeCheckViolation ErrorCode = 4
	// CodeTypeMismatch: a value of the wrong type for its column or for
	// an operator.
	CodeTypeMismatch ErrorCode = 5
	// CodeNotFound: no such database, table, column or index.
	CodeNotFound ErrorCode = 6
	// CodeAlreadyExists: a database, table, column or index of that name
	// is already there.
	CodeAlreadyExists ErrorCode = 7
	// CodeInvalidRequest: the request makes no sense as written.
	CodeInvalidRequest ErrorCode = 8
	// CodeKeyTooLong: an index key longer than the engine can store.
	CodeKeyTooLong ErrorCode = 9
	// CodeLockTimeout: waited too long for the write lock or a named lock.
	CodeLockTimeout ErrorCode = 10
	// CodeTimeout: the statement ran past its deadline.
	CodeTimeout ErrorCode = 11
	// CodeTransactionAborted: the transaction was already ended, by an
	// error or by the server.
	CodeTransactionAborted ErrorCode = 12
	// CodeAccessDenied: wrong name or password, or no right to the request.
	CodeAccessDenied ErrorCode = 13
	// CodeProtocolMismatch: the client and the server do not speak the
	// same protocol version.
	CodeProtocolMismatch ErrorCode = 14
	// CodeConnection: the connection broke. Whether the last request
	// took effect is not known.
	CodeConnection ErrorCode = 15
	// CodeIo: the disk failed under the server.
	CodeIo ErrorCode = 16
	// CodeCorrupt: the server found its own files damaged.
	CodeCorrupt ErrorCode = 17
	// CodeUnavailable: the server cannot take the request now; the
	// database was dropped or replaced, or is being moved to another
	// server.
	CodeUnavailable ErrorCode = 18
	// CodeInternal: a bug in the server.
	CodeInternal ErrorCode = 19
	// CodeArithmetic: arithmetic that has no answer: division by zero,
	// overflow.
	CodeArithmetic ErrorCode = 20
	// CodeOutOfRange: a number too large for its column.
	CodeOutOfRange ErrorCode = 21
	// CodeConflict: an optimistic transaction was told something that a
	// commit made beside it has since changed. Nothing of it took effect:
	// run it again.
	CodeConflict ErrorCode = 22
	// CodeNotPrepared: a prepared statement was named by its number alone
	// on a connection that does not keep it. The client then sends the
	// statement again by itself, so a caller does not see this.
	CodeNotPrepared ErrorCode = 23
	// CodeUnmet: a statement of a batch did not affect as many rows as
	// Batch.Expect said it must. Nothing of the batch took effect.
	CodeUnmet ErrorCode = 24
	// CodeWrongShard: a shard of a sharded database was sent a row whose
	// shard key another shard holds. Nothing was written. Only a
	// connection to a shard itself is told this, never one to the sharded
	// database, whose server finds the shard of each row.
	CodeWrongShard ErrorCode = 25
	// CodeSeveralShards: a transaction that is the only writer (Begin,
	// Exclusive) was sent a statement for a second shard of a sharded
	// database. The statement was not run: such a transaction is on one
	// shard, and one that runs beside other writers (Transaction,
	// BeginOptimistic) may come to several.
	CodeSeveralShards ErrorCode = 26
)

var codeNames = []string{
	"", "UniqueViolation", "ForeignKeyViolation", "NotNullViolation", "CheckViolation", "TypeMismatch",
	"NotFound", "AlreadyExists", "InvalidRequest", "KeyTooLong", "LockTimeout", "Timeout",
	"TransactionAborted", "AccessDenied", "ProtocolMismatch", "Connection", "Io", "Corrupt",
	"Unavailable", "Internal", "Arithmetic", "OutOfRange", "Conflict", "NotPrepared", "Unmet", "WrongShard",
	"SeveralShards",
}

// ErrorCodes is every code this version knows, in the order of their numbers.
func ErrorCodes() []ErrorCode {
	out := make([]ErrorCode, 0, len(codeNames)-1)
	for c := 1; c < len(codeNames); c++ {
		out = append(out, ErrorCode(c))
	}
	return out
}

// errorCodeOf is the code a number on the wire stands for. One this
// version does not know reads as CodeInternal, as the server's own
// decoder has it.
func errorCodeOf(number uint8) ErrorCode {
	if number == 0 || int(number) >= len(codeNames) {
		return CodeInternal
	}
	return ErrorCode(number)
}

// String is the code's name in docs/PROTOCOL.md: "UniqueViolation".
func (c ErrorCode) String() string {
	if c > 0 && int(c) < len(codeNames) {
		return codeNames[c]
	}
	return fmt.Sprintf("ErrorCode(%d)", uint8(c))
}

// DbError is an error from the server, or from the connection to it.
type DbError struct {
	Code    ErrorCode
	Message string
	// Constraint is the index, column or check that was broken, for the
	// constraint errors; empty for the others.
	Constraint string
	// Table is the table of the constraint, where the server names one.
	Table string
	// cause is what ended a connection on this side, where something
	// did: a context's cancellation, or the socket's own error.
	cause error
}

func (e *DbError) Error() string {
	if e.Constraint == "" {
		return e.Message
	}
	return fmt.Sprintf("%s (%s)", e.Message, e.Constraint)
}

// Unwrap is what ended the connection on this side, if anything did:
// errors.Is(err, context.Canceled) holds for a request whose context was
// canceled while it waited for its answer.
func (e *DbError) Unwrap() error { return e.cause }

// Violates reports whether a constraint of this name was the one violated.
func (e *DbError) Violates(constraint string) bool {
	return e.Constraint != "" && e.Constraint == constraint
}

// IsUniqueViolation reports whether the error is a unique index's.
func (e *DbError) IsUniqueViolation() bool { return e.Code == CodeUniqueViolation }

// CodeOf is the code of a *DbError in err's chain, and whether there is one.
func CodeOf(err error) (ErrorCode, bool) {
	var e *DbError
	if errors.As(err, &e) {
		return e.Code, true
	}
	return 0, false
}

func dbError(code ErrorCode, format string, args ...any) *DbError {
	return &DbError{Code: code, Message: fmt.Sprintf(format, args...)}
}
