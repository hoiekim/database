package io.github.hoiekim.database.client;

/**
 * The functions an expression can call. {@code docs/PROTOCOL.md} says what
 * each takes and gives.
 */
public enum Func {
    LOWER(1),
    UPPER(2),
    LENGTH(3),
    OCTET_LENGTH(4),
    TRIM(5),
    LEFT(6),
    SUBSTR(7),
    SUBSTR_BYTES(8),
    STRPOS(9),
    CONCAT(10),
    REPLACE(11),
    HEX(12),
    SIMILARITY(13),
    ABS(20),
    CEIL(21),
    FLOOR(22),
    ROUND(23),
    POWER(24),
    LEAST(25),
    GREATEST(26),
    SIGN(27),
    COALESCE(30),
    NULLIF(31),
    NOW(40),
    PARSE_TIMESTAMP(41),
    RANDOM_UUID(42),
    DATE_PART(43),
    JSON_GET(50),
    JSON_GET_TEXT(51),
    JSON_TYPEOF(52),
    JSON_LEN(53),
    JSON_CONTAINS(54),
    JSON_HAS_KEY(55),
    JSON_HAS_ANY(56),
    JSON_HAS_ALL(57),
    JSON_MERGE(58),
    JSON_STRIP_NULLS(59),
    JSON_REMOVE(60),
    JSON_ELEMS(61),
    JSON_PLUCK(62),
    JSON_ARRAY(63),
    JSON_OBJECT(64),
    TO_JSON(65),
    JSON_TEXTS(66),
    LIST_LEN(80),
    LIST_OVERLAPS(81),
    LIST_CONCAT(82),
    LIST_DISTINCT(83),
    LIST_POSITION(84),
    MATCHES(90),
    MATCH_RANK(91),
    HEADLINE(92);

    private final int wire;

    Func(int wire) {
        this.wire = wire;
    }

    /** The number that stands for this function on the wire. */
    public int wire() {
        return wire;
    }

    /** The function a number on the wire stands for, or null for none. */
    static Func fromWire(int number) {
        for (Func func : values()) {
            if (func.wire == number) {
                return func;
            }
        }
        return null;
    }
}
