package io.github.hoiekim.database.client;

/** Which way a tree walk goes. */
public enum Direction {
    /** From a row to its parent, and on up. */
    UP,
    /** From a row to its children, and on down. */
    DOWN;

    /** The number that stands for this direction on the wire. */
    public int wire() {
        return ordinal();
    }
}
