package io.github.hoiekim.database.client;

import java.time.Instant;
import java.util.Objects;

/**
 * A moment of a database's history in the server's archive, to recover it
 * to: see {@link Admin#recover}. Immutable.
 */
public final class Moment {
    static final int END = 0, TIME = 1, POSITION = 2;

    /** Every commit the archive holds. */
    public static final Moment LATEST = new Moment(END, 0, 0);

    private final int kind;
    private final long a;
    private final long b;

    private Moment(int kind, long a, long b) {
        this.kind = kind;
        this.a = a;
        this.b = b;
    }

    /** Every commit the archive holds. */
    public static Moment end() {
        return LATEST;
    }

    /** Every commit made at or before this time. A part finer than a microsecond is dropped. */
    public static Moment time(Instant at) {
        return new Moment(TIME, Codec.micros(Objects.requireNonNull(at, "at")), 0);
    }

    /** Every commit made at or before this time, in microseconds since 1970-01-01T00:00:00Z. */
    public static Moment timeMicros(long micros) {
        return new Moment(TIME, micros, 0);
    }

    /**
     * Every commit up to the one whose record ends here: byte {@code offset}
     * of log file {@code generation}. {@link Admin#archive} lists these.
     *
     * @throws IllegalArgumentException if either is negative
     */
    public static Moment position(long generation, long offset) {
        if (generation < 0 || offset < 0) {
            throw new IllegalArgumentException("a position in the log is two whole numbers: " + generation + ", " + offset);
        }
        return new Moment(POSITION, generation, offset);
    }

    int kind() {
        return kind;
    }

    long micros() {
        return a;
    }

    long generation() {
        return a;
    }

    long offset() {
        return b;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Moment m && m.kind == kind && m.a == a && m.b == b;
    }

    @Override
    public int hashCode() {
        return Objects.hash(kind, a, b);
    }

    @Override
    public String toString() {
        return switch (kind) {
            case TIME -> "Moment(" + Codec.instant(a) + ")";
            case POSITION -> "Moment(" + a + ":" + b + ")";
            default -> "Moment(end)";
        };
    }
}
