package io.github.hoiekim.database.client;

/** An arithmetic operator. */
public enum ArithOp {
    ADD, SUB, MUL, DIV, MOD;

    /** The number that stands for this operator on the wire. */
    public int wire() {
        return ordinal();
    }
}
