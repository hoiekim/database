package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.List;

/**
 * What a role may do on a table, or on every table: a set of the five
 * rights. Immutable: {@code Rights.READ.and(Rights.INSERT)} is a new value.
 */
public final class Rights {
    public static final Rights NONE = new Rights(0);
    /** Reading rows. */
    public static final Rights READ = new Rights(1);
    public static final Rights INSERT = new Rights(2);
    public static final Rights UPDATE = new Rights(4);
    public static final Rights DELETE = new Rights(8);
    /** Changing a table's definition; on every table, also creating tables. */
    public static final Rights SCHEMA = new Rights(16);
    /** Inserting, updating and deleting: every change to rows. */
    public static final Rights WRITE = new Rights(2 | 4 | 8);
    public static final Rights ALL = new Rights(31);

    private static final String[] NAMES = {"read", "insert", "update", "delete", "schema"};

    private final int bits;

    private Rights(int bits) {
        this.bits = bits;
    }

    /**
     * The set a number stands for, as the wire carries it: bit 0 is
     * {@code read}, then {@code insert}, {@code update}, {@code delete} and
     * {@code schema}.
     *
     * @throws IllegalArgumentException for a bit that is no right
     */
    public static Rights of(int bits) {
        if ((bits & ~ALL.bits) != 0) {
            throw new IllegalArgumentException(bits + " names a right that does not exist");
        }
        return new Rights(bits);
    }

    /**
     * Reads names separated by commas: the five rights, {@code write} for
     * the three that change rows, {@code all} for every one.
     *
     * @throws IllegalArgumentException for a word that is no right
     */
    public static Rights parse(String text) {
        int bits = 0;
        for (String word : text.split(",", -1)) {
            String name = word.strip();
            switch (name) {
                case "write" -> bits |= WRITE.bits;
                case "all" -> bits |= ALL.bits;
                default -> {
                    int found = List.of(NAMES).indexOf(name);
                    if (found < 0) {
                        throw new IllegalArgumentException("\"" + name + "\" is not a right: the rights are read, insert,"
                                + " update, delete and schema, with write for the middle three and all for every one");
                    }
                    bits |= 1 << found;
                }
            }
        }
        return new Rights(bits);
    }

    /** The set as a number: see {@link #of}. */
    public int bits() {
        return bits;
    }

    public boolean isEmpty() {
        return bits == 0;
    }

    /** These rights and those of {@code other}. */
    public Rights and(Rights other) {
        return new Rights(bits | other.bits);
    }

    /** These rights without those of {@code other}. */
    public Rights without(Rights other) {
        return new Rights(bits & ~other.bits);
    }

    /** Whether every right of {@code other} is in this set. */
    public boolean contains(Rights other) {
        return (bits & other.bits) == other.bits;
    }

    /** Whether any right of {@code other} is in this set. */
    public boolean intersects(Rights other) {
        return (bits & other.bits) != 0;
    }

    /** The names of the rights in the set, in the order of their bits. */
    public List<String> names() {
        List<String> out = new ArrayList<>();
        for (int i = 0; i < NAMES.length; i++) {
            if ((bits & (1 << i)) != 0) {
                out.add(NAMES[i]);
            }
        }
        return List.copyOf(out);
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Rights r && r.bits == bits;
    }

    @Override
    public int hashCode() {
        return bits;
    }

    /** The names, as {@code read, insert}. */
    @Override
    public String toString() {
        return String.join(", ", names());
    }
}
