package io.github.hoiekim.database.client;

import java.util.Arrays;

/**
 * One request as the codec writes it: its tag and its fields, in the order
 * {@code docs/PROTOCOL.md} gives them.
 */
final class Request {
    final int kind;
    final Object[] args;

    Request(int kind, Object... args) {
        this.kind = kind;
        this.args = args;
    }

    @Override
    public String toString() {
        return "Request(" + kind + ", " + Arrays.deepToString(args) + ")";
    }
}
