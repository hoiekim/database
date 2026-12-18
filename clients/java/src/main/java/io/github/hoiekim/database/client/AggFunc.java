package io.github.hoiekim.database.client;

/** An aggregate. */
public enum AggFunc {
    /** Rows, or non-NULL values when given an argument. */
    COUNT,
    SUM,
    MIN,
    MAX,
    AVG,
    /** The values as a list, in the order the rows were read. */
    COLLECT,
    BOOL_OR,
    BOOL_AND;

    /** The number that stands for this aggregate on the wire. */
    public int wire() {
        return ordinal();
    }
}
