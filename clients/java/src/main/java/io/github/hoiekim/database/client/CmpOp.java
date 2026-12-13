package io.github.hoiekim.database.client;

/** A comparison. */
public enum CmpOp {
    EQ, NE, LT, LE, GT, GE,
    /** Not equal, where NULL counts as a value: never NULL itself. */
    IS_DISTINCT_FROM,
    /** Equal, where NULL counts as a value: never NULL itself. */
    IS_NOT_DISTINCT_FROM;

    /** The number that stands for this comparison on the wire. */
    public int wire() {
        return ordinal();
    }
}
