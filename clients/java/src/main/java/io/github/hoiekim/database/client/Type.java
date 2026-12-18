package io.github.hoiekim.database.client;

import java.util.Objects;

/**
 * A column's type. Use the constants and helpers: {@code Type.INT},
 * {@code Type.decimal(15, 2)}, {@code Type.list(Type.TEXT)}.
 */
public final class Type {
    public static final Type BOOL = new Type(1, null, 0, 0);
    public static final Type INT = new Type(2, null, 0, 0);
    public static final Type FLOAT = new Type(3, null, 0, 0);
    /** A decimal with no fixed precision or scale. */
    public static final Type DECIMAL = new Type(4, null, 0, 0);
    public static final Type TEXT = new Type(5, null, 0, 0);
    public static final Type BYTES = new Type(6, null, 0, 0);
    public static final Type UUID = new Type(7, null, 0, 0);
    public static final Type TIMESTAMP = new Type(8, null, 0, 0);
    public static final Type DATE = new Type(9, null, 0, 0);
    public static final Type JSON = new Type(10, null, 0, 0);

    private static final Type[] PLAIN = {null, BOOL, INT, FLOAT, DECIMAL, TEXT, BYTES, UUID, TIMESTAMP, DATE, JSON};
    private static final String[] NAMES = {null, "bool", "int", "float", "decimal", "text", "bytes", "uuid", "timestamp", "date", "json"};

    private final int tag;
    private final Type of;
    private final int precision;
    private final int scale;

    private Type(int tag, Type of, int precision, int scale) {
        this.tag = tag;
        this.of = of;
        this.precision = precision;
        this.scale = scale;
    }

    /** A list whose items are of the given type. */
    public static Type list(Type of) {
        return new Type(11, Objects.requireNonNull(of), 0, 0);
    }

    /**
     * SQL's {@code NUMERIC(precision, scale)}. Each must fit a byte, which is
     * checked when the type is written.
     */
    public static Type decimal(int precision, int scale) {
        return new Type(12, null, precision, scale);
    }

    /**
     * The type with no parts for a tag from 1 to 10, or null for any other.
     */
    static Type plain(int tag) {
        return tag >= 1 && tag <= 10 ? PLAIN[tag] : null;
    }

    /**
     * The tag on the wire: 1 bool, 2 int, 3 float, 4 decimal, 5 text, 6 bytes,
     * 7 uuid, 8 timestamp, 9 date, 10 json, 11 list, 12 decimal with
     * precision and scale.
     */
    public int tag() {
        return tag;
    }

    /** For a list: the type of its items; else null. */
    public Type of() {
        return of;
    }

    /** For a decimal with precision and scale: its precision; else 0. */
    public int precision() {
        return precision;
    }

    /** For a decimal with precision and scale: its scale; else 0. */
    public int scale() {
        return scale;
    }

    /** The type as {@code docs/PROTOCOL.md} names it: {@code list of text}. */
    public String name() {
        if (tag == 11) {
            return "list of " + of.name();
        }
        if (tag == 12) {
            return "decimal(" + precision + ", " + scale + ")";
        }
        return NAMES[tag];
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Type t && t.tag == tag && Objects.equals(t.of, of) && t.precision == precision && t.scale == scale;
    }

    @Override
    public int hashCode() {
        return Objects.hash(tag, of, precision, scale);
    }

    @Override
    public String toString() {
        return name();
    }
}
