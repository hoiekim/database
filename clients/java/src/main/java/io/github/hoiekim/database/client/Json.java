package io.github.hoiekim.database.client;

import java.math.BigDecimal;
import java.math.BigInteger;
import java.util.ArrayList;
import java.util.Collections;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;

/**
 * A value to be stored as JSON: {@code new Json(List.of(1, 2))},
 * {@code new Json("text")}.
 *
 * <p>JSON has to be told from the other kinds when written: a
 * {@code String} is text and a {@code List} is a list, so a JSON string or
 * array is wrapped in this class. A {@code Map} can only be JSON and needs
 * no wrapper.
 *
 * <p>A JSON value in Java is null, a {@code Boolean}, a number, a
 * {@code String}, a {@code List} of JSON values or a {@code Map} from
 * {@code String} to JSON values. Read back, objects are
 * {@code LinkedHashMap}s in the order of the text, arrays are
 * {@code ArrayList}s, whole numbers are {@code Long}, or
 * {@code BigInteger} beyond it, and other numbers are {@code Double}.
 */
public final class Json {
    /** How deep arrays and objects may nest, here as on the server. */
    static final int MAX_NESTING = 100;

    /** The integers the server keeps exactly in JSON; it reads one beyond them as a float. */
    private static final BigInteger INT_MIN = BigInteger.ONE.shiftLeft(63).negate();
    private static final BigInteger INT_MAX = BigInteger.ONE.shiftLeft(64).subtract(BigInteger.ONE);

    private final Object value;

    /** Wraps a JSON value, which is checked when it is written. */
    public Json(Object value) {
        this.value = value;
    }

    /** The wrapped value. */
    public Object value() {
        return value;
    }

    /**
     * Parses a JSON text into the values described above.
     *
     * @throws IllegalArgumentException if the text is not JSON, or nests
     *     deeper than the server allows
     */
    public static Json parse(String text) {
        return new Json(new Parser(text).document());
    }

    /**
     * JSON as this client writes it: compact, and not escaping what need
     * not be. An integer beyond 64 bits is refused, as the server would
     * read it silently as a float.
     *
     * @throws IllegalArgumentException if the value is not JSON
     */
    public String text() {
        StringBuilder out = new StringBuilder();
        write(out, value, Collections.newSetFromMap(new IdentityHashMap<>()), 0);
        return out.toString();
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Json json && Objects.equals(json.value, value);
    }

    @Override
    public int hashCode() {
        return Objects.hashCode(value);
    }

    @Override
    public String toString() {
        return "Json[" + value + "]";
    }

    // ---------------------------------------------------------------- writing

    private static void write(StringBuilder out, Object v, Set<Object> open, int depth) {
        if (v == null) {
            out.append("null");
        } else if (v instanceof Boolean b) {
            out.append(b ? "true" : "false");
        } else if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) {
            out.append(((Number) v).longValue());
        } else if (v instanceof BigInteger big) {
            if (big.compareTo(INT_MIN) < 0 || big.compareTo(INT_MAX) > 0) {
                throw new IllegalArgumentException(big + " in JSON is beyond the 64-bit integers the database keeps"
                        + " exactly; write it as a double for the nearest float");
            }
            out.append(big);
        } else if (v instanceof Double || v instanceof Float) {
            double d = ((Number) v).doubleValue();
            if (Double.isNaN(d) || Double.isInfinite(d)) {
                throw new IllegalArgumentException("JSON has no " + d);
            }
            out.append(Double.toString(d).replace("E", "e"));
        } else if (v instanceof BigDecimal decimal) {
            out.append(decimal.toString());
        } else if (v instanceof String s) {
            quote(out, s);
        } else if (v instanceof List<?> list) {
            enter(open, v, depth);
            out.append('[');
            boolean first = true;
            for (Object item : list) {
                if (!first) {
                    out.append(',');
                }
                first = false;
                write(out, item, open, depth + 1);
            }
            out.append(']');
            open.remove(v);
        } else if (v instanceof Map<?, ?> map) {
            enter(open, v, depth);
            out.append('{');
            boolean first = true;
            for (Map.Entry<?, ?> entry : map.entrySet()) {
                if (!(entry.getKey() instanceof String key)) {
                    throw new IllegalArgumentException("a JSON object's keys are strings, not " + entry.getKey());
                }
                if (!first) {
                    out.append(',');
                }
                first = false;
                quote(out, key);
                out.append(':');
                write(out, entry.getValue(), open, depth + 1);
            }
            out.append('}');
            open.remove(v);
        } else if (v instanceof Json json) {
            write(out, json.value, open, depth);
        } else {
            throw new IllegalArgumentException("JSON has no value for a " + v.getClass().getName() + ": " + v);
        }
    }

    private static void enter(Set<Object> open, Object container, int depth) {
        if (depth >= MAX_NESTING) {
            throw new IllegalArgumentException("JSON nested deeper than " + MAX_NESTING + " is refused by the database");
        }
        if (!open.add(container)) {
            throw new IllegalArgumentException("JSON cannot hold a list or map that holds itself");
        }
    }

    private static void quote(StringBuilder out, String s) {
        out.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"' -> out.append("\\\"");
                case '\\' -> out.append("\\\\");
                case '\b' -> out.append("\\b");
                case '\f' -> out.append("\\f");
                case '\n' -> out.append("\\n");
                case '\r' -> out.append("\\r");
                case '\t' -> out.append("\\t");
                default -> {
                    if (c < 0x20) {
                        out.append(String.format("\\u%04x", (int) c));
                    } else {
                        out.append(c);
                    }
                }
            }
        }
        out.append('"');
    }

    // ---------------------------------------------------------------- reading

    /** RFC 8259 JSON, with nothing before or after the value but white space. */
    private static final class Parser {
        private final String s;
        private int pos;
        private int depth;

        Parser(String s) {
            this.s = s;
        }

        Object document() {
            Object v = value();
            space();
            if (pos != s.length()) {
                throw fail("text after the value");
            }
            return v;
        }

        private IllegalArgumentException fail(String what) {
            return new IllegalArgumentException("invalid JSON at " + pos + ": " + what);
        }

        private void space() {
            while (pos < s.length()) {
                char c = s.charAt(pos);
                if (c != ' ' && c != '\t' && c != '\n' && c != '\r') {
                    return;
                }
                pos++;
            }
        }

        private Object value() {
            space();
            if (pos >= s.length()) {
                throw fail("ends early");
            }
            char c = s.charAt(pos);
            switch (c) {
                case '{':
                    return object();
                case '[':
                    return array();
                case '"':
                    return string();
                case 't':
                    return word("true", Boolean.TRUE);
                case 'f':
                    return word("false", Boolean.FALSE);
                case 'n':
                    return word("null", null);
                default:
                    if (c == '-' || (c >= '0' && c <= '9')) {
                        return number();
                    }
                    throw fail("unexpected character");
            }
        }

        private Object word(String word, Object v) {
            if (!s.startsWith(word, pos)) {
                throw fail("unexpected character");
            }
            pos += word.length();
            return v;
        }

        private void enter() {
            if (++depth > MAX_NESTING) {
                throw fail("nested too deeply");
            }
        }

        private Map<String, Object> object() {
            enter();
            pos++;
            Map<String, Object> out = new LinkedHashMap<>();
            space();
            if (pos < s.length() && s.charAt(pos) == '}') {
                pos++;
                depth--;
                return out;
            }
            while (true) {
                space();
                if (pos >= s.length() || s.charAt(pos) != '"') {
                    throw fail("expected a key");
                }
                String key = string();
                space();
                if (pos >= s.length() || s.charAt(pos) != ':') {
                    throw fail("expected ':'");
                }
                pos++;
                out.put(key, value());
                space();
                if (pos >= s.length()) {
                    throw fail("ends early");
                }
                char c = s.charAt(pos++);
                if (c == '}') {
                    depth--;
                    return out;
                }
                if (c != ',') {
                    throw fail("expected ',' or '}'");
                }
            }
        }

        private List<Object> array() {
            enter();
            pos++;
            List<Object> out = new ArrayList<>();
            space();
            if (pos < s.length() && s.charAt(pos) == ']') {
                pos++;
                depth--;
                return out;
            }
            while (true) {
                out.add(value());
                space();
                if (pos >= s.length()) {
                    throw fail("ends early");
                }
                char c = s.charAt(pos++);
                if (c == ']') {
                    depth--;
                    return out;
                }
                if (c != ',') {
                    throw fail("expected ',' or ']'");
                }
            }
        }

        private String string() {
            pos++;
            StringBuilder out = new StringBuilder();
            while (true) {
                if (pos >= s.length()) {
                    throw fail("ends early");
                }
                char c = s.charAt(pos++);
                if (c == '"') {
                    return wellFormed(out.toString());
                }
                if (c < 0x20) {
                    throw fail("control character in a string");
                }
                if (c != '\\') {
                    out.append(c);
                    continue;
                }
                if (pos >= s.length()) {
                    throw fail("ends early");
                }
                char e = s.charAt(pos++);
                switch (e) {
                    case '"' -> out.append('"');
                    case '\\' -> out.append('\\');
                    case '/' -> out.append('/');
                    case 'b' -> out.append('\b');
                    case 'f' -> out.append('\f');
                    case 'n' -> out.append('\n');
                    case 'r' -> out.append('\r');
                    case 't' -> out.append('\t');
                    case 'u' -> {
                        if (pos + 4 > s.length()) {
                            throw fail("ends early");
                        }
                        int code = 0;
                        for (int i = 0; i < 4; i++) {
                            int digit = hex(s.charAt(pos++));
                            if (digit < 0) {
                                throw fail("bad \\u escape");
                            }
                            code = code * 16 + digit;
                        }
                        out.append((char) code);
                    }
                    default -> throw fail("bad escape");
                }
            }
        }

        /** A hexadecimal digit's value, or -1: only the ASCII digits and letters are hexadecimal digits. */
        private static int hex(char c) {
            if (c >= '0' && c <= '9') {
                return c - '0';
            }
            if (c >= 'a' && c <= 'f') {
                return c - 'a' + 10;
            }
            if (c >= 'A' && c <= 'F') {
                return c - 'A' + 10;
            }
            return -1;
        }

        /**
         * The string, if every surrogate in it is half of a pair: one alone
         * is no character, and has no UTF-8 for the wire.
         */
        private String wellFormed(String text) {
            for (int i = 0; i < text.length(); i++) {
                char c = text.charAt(i);
                if (Character.isHighSurrogate(c) && i + 1 < text.length() && Character.isLowSurrogate(text.charAt(i + 1))) {
                    i++;
                } else if (Character.isSurrogate(c)) {
                    throw fail("a surrogate that is not half of a pair");
                }
            }
            return text;
        }

        private Object number() {
            int start = pos;
            if (s.charAt(pos) == '-') {
                pos++;
            }
            if (pos >= s.length()) {
                throw fail("ends early");
            }
            if (s.charAt(pos) == '0') {
                pos++;
            } else if (!digits()) {
                throw fail("expected a digit");
            }
            boolean whole = true;
            if (pos < s.length() && s.charAt(pos) == '.') {
                pos++;
                whole = false;
                if (!digits()) {
                    throw fail("expected a digit");
                }
            }
            if (pos < s.length() && (s.charAt(pos) == 'e' || s.charAt(pos) == 'E')) {
                pos++;
                whole = false;
                if (pos < s.length() && (s.charAt(pos) == '+' || s.charAt(pos) == '-')) {
                    pos++;
                }
                if (!digits()) {
                    throw fail("expected a digit");
                }
            }
            String text = s.substring(start, pos);
            if (!whole) {
                double d = Double.parseDouble(text);
                if (Double.isInfinite(d)) {
                    // A number too large for a double has no value here,
                    // and JSON has no infinity to write it as.
                    throw fail("a number too large for a double");
                }
                return d;
            }
            BigInteger big = new BigInteger(text);
            return big.bitLength() < 64 ? (Object) big.longValue() : big;
        }

        private boolean digits() {
            int start = pos;
            while (pos < s.length() && s.charAt(pos) >= '0' && s.charAt(pos) <= '9') {
                pos++;
            }
            return pos > start;
        }
    }
}
