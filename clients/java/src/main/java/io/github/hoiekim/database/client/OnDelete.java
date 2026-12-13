package io.github.hoiekim.database.client;

/** What deleting a parent does to the rows that point at it. */
public enum OnDelete {
    /** Refuse to delete a parent that still has children. */
    RESTRICT,
    /** Delete the children with it. */
    CASCADE,
    /** Set the children's columns to NULL. */
    SET_NULL;

    /** The number that stands for this action on the wire. */
    public int wire() {
        return ordinal();
    }
}
