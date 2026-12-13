package io.github.hoiekim.database.client;

/** What a query inside an expression gives. */
public enum SubqueryKind {
    /** The first column of the first row, or NULL if there is none. */
    SCALAR,
    /** Whether there is any row. */
    EXISTS,
    /** The first column of every row, as a list. */
    LIST;

    /** The number that stands for this kind on the wire. */
    public int wire() {
        return ordinal();
    }
}
