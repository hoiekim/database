package io.github.hoiekim.database.client;

/** What a join does with a row that has no match. */
public enum JoinKind {
    /** Rows without a match are dropped. */
    INNER,
    /** Rows without a match are kept, with NULL for the joined columns. */
    LEFT;

    /** The number that stands for this kind on the wire. */
    public int wire() {
        return ordinal();
    }
}
