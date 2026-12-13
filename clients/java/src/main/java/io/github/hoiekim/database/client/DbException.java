package io.github.hoiekim.database.client;

import java.util.Objects;

/** An error from the server, or from the connection to it. */
public class DbException extends RuntimeException {
    private static final long serialVersionUID = 1L;

    private final ErrorCode code;
    private final String message;
    private final String constraint;
    private final String table;

    /** An error with no constraint or table. */
    public DbException(ErrorCode code, String message) {
        this(code, message, null, null);
    }

    /**
     * An error; {@code constraint} and {@code table} are null except for the
     * constraint errors.
     */
    public DbException(ErrorCode code, String message, String constraint, String table) {
        super(constraint == null ? message : message + " (" + constraint + ")");
        this.code = Objects.requireNonNull(code);
        this.message = Objects.requireNonNull(message);
        this.constraint = constraint;
        this.table = table;
    }

    /** What went wrong. */
    public ErrorCode code() {
        return code;
    }

    /** The server's message, without the constraint that {@link #getMessage()} adds. */
    public String message() {
        return message;
    }

    /** The index, column or check that was broken, for the constraint errors; else null. */
    public String constraint() {
        return constraint;
    }

    /** The table of the constraint that was broken, for the constraint errors; else null. */
    public String table() {
        return table;
    }

    /** Whether a constraint of this name was the one violated. */
    public boolean violates(String constraint) {
        return constraint.equals(this.constraint);
    }

    /** Whether a unique index already held the key. */
    public boolean isUniqueViolation() {
        return code == ErrorCode.UNIQUE_VIOLATION;
    }

    @Override
    public String toString() {
        return "DbException(" + code + ", " + message + ", constraint=" + constraint + ", table=" + table + ")";
    }
}
