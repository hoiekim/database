package io.github.hoiekim.database.client;

/** What a transaction may do, and how it runs beside others. */
public enum TxnKind {
    /** It only reads: one moment of the database, and it holds up nobody. */
    READ,
    /** It is the database's one writer from its beginning to its end. */
    EXCLUSIVE,
    /** It may write, and runs beside other writers on a copy of its own. */
    OPTIMISTIC;

    /** The number that stands for this kind on the wire. */
    public int wire() {
        return ordinal();
    }
}
