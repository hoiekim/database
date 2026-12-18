package io.github.hoiekim.database.client;

/** What went wrong, in a form code can branch on. */
public enum ErrorCode {
    /** A unique index already holds the key. {@link DbException#constraint()} names it. */
    UNIQUE_VIOLATION(1),
    /**
     * A row points at a parent that is not there, or a parent still has
     * children that forbid its removal.
     */
    FOREIGN_KEY_VIOLATION(2),
    /** NULL in a column that does not allow it. */
    NOT_NULL_VIOLATION(3),
    /** A row fails one of its table's checks. */
    CHECK_VIOLATION(4),
    /** A value of the wrong type for its column or for an operator. */
    TYPE_MISMATCH(5),
    /** No such database, table, column or index. */
    NOT_FOUND(6),
    /** A database, table, column or index of that name is already there. */
    ALREADY_EXISTS(7),
    /** The request makes no sense as written. */
    INVALID_REQUEST(8),
    /** An index key longer than the engine can store. */
    KEY_TOO_LONG(9),
    /** Waited too long for the write lock or a named lock. */
    LOCK_TIMEOUT(10),
    /** The statement ran past its deadline. */
    TIMEOUT(11),
    /** The transaction was already ended, by an error or by the server. */
    TRANSACTION_ABORTED(12),
    /** Wrong name or password, or no right to the database. */
    ACCESS_DENIED(13),
    /** The client and the server do not speak the same protocol version. */
    PROTOCOL_MISMATCH(14),
    /** The connection broke. Whether the last request took effect is not known. */
    CONNECTION(15),
    /** The disk failed under the server. */
    IO(16),
    /** The server found its own files damaged. */
    CORRUPT(17),
    /** The server is shutting down or cannot take the request now. */
    UNAVAILABLE(18),
    /** A bug in the server. */
    INTERNAL(19),
    /** Arithmetic that has no answer: division by zero, overflow. */
    ARITHMETIC(20),
    /** A number too large for its column. */
    OUT_OF_RANGE(21),
    /**
     * An optimistic transaction was told something that a commit made
     * beside it has since changed. Nothing of it took effect: run it again.
     */
    CONFLICT(22),
    /**
     * A prepared statement was named by its number alone on a connection
     * that does not keep it. The client sends the statement again by
     * itself, so this is not thrown to a caller.
     */
    NOT_PREPARED(23),
    /**
     * A statement of a batch did not affect as many rows as the batch said
     * it must (see {@link Batch#expect}); nothing of the batch took effect.
     */
    UNMET(24),
    /**
     * A shard of a sharded database was sent a row whose shard key another
     * shard holds; nothing was written. This is answered to whoever sends
     * statements to the shards themselves, which this client does not: it
     * sends them to the database, and the server it reaches to the shard.
     */
    WRONG_SHARD(25),
    /**
     * A transaction that is the only writer of its shard of a sharded
     * database ({@link Client#begin()}, {@link Client#exclusive}) was sent
     * a statement for a second shard. The statement was not run: end the
     * transaction, and run it beside other writers, where it may come to
     * several shards. {@link Client#transaction} does that by itself.
     */
    SEVERAL_SHARDS(26);

    private final int wire;

    ErrorCode(int wire) {
        this.wire = wire;
    }

    /** The number that stands for this code on the wire. */
    public int wire() {
        return wire;
    }

    /**
     * The code a number on the wire stands for. One this version does not
     * know reads as {@link #INTERNAL}, as the server's own decoder has it.
     */
    public static ErrorCode fromWire(int number) {
        for (ErrorCode code : values()) {
            if (code.wire == number) {
                return code;
            }
        }
        return INTERNAL;
    }
}
