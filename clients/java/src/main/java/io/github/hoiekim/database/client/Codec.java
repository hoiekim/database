package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Access;
import io.github.hoiekim.database.client.Ast.Agg;
import io.github.hoiekim.database.client.Ast.And;
import io.github.hoiekim.database.client.Ast.Arith;
import io.github.hoiekim.database.client.Ast.Assign;
import io.github.hoiekim.database.client.Ast.BoundSpec;
import io.github.hoiekim.database.client.Ast.Branch;
import io.github.hoiekim.database.client.Ast.Call;
import io.github.hoiekim.database.client.Ast.Case;
import io.github.hoiekim.database.client.Ast.Cast;
import io.github.hoiekim.database.client.Ast.Check;
import io.github.hoiekim.database.client.Ast.Cmp;
import io.github.hoiekim.database.client.Ast.Column;
import io.github.hoiekim.database.client.Ast.ColumnSpec;
import io.github.hoiekim.database.client.Ast.DeleteSpec;
import io.github.hoiekim.database.client.Ast.Depth;
import io.github.hoiekim.database.client.Ast.Excluded;
import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.ForeignKey;
import io.github.hoiekim.database.client.Ast.In;
import io.github.hoiekim.database.client.Ast.Index;
import io.github.hoiekim.database.client.Ast.IndexKey;
import io.github.hoiekim.database.client.Ast.IndexSpec;
import io.github.hoiekim.database.client.Ast.InsertSpec;
import io.github.hoiekim.database.client.Ast.IsNull;
import io.github.hoiekim.database.client.Ast.JoinSpec;
import io.github.hoiekim.database.client.Ast.KeyRangeSpec;
import io.github.hoiekim.database.client.Ast.Like;
import io.github.hoiekim.database.client.Ast.ListOf;
import io.github.hoiekim.database.client.Ast.Lit;
import io.github.hoiekim.database.client.Ast.Neg;
import io.github.hoiekim.database.client.Ast.Not;
import io.github.hoiekim.database.client.Ast.Old;
import io.github.hoiekim.database.client.Ast.OnConflictSpec;
import io.github.hoiekim.database.client.Ast.Or;
import io.github.hoiekim.database.client.Ast.Param;
import io.github.hoiekim.database.client.Ast.OrderSpec;
import io.github.hoiekim.database.client.Ast.Primary;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Rank;
import io.github.hoiekim.database.client.Ast.Search;
import io.github.hoiekim.database.client.Ast.Select;
import io.github.hoiekim.database.client.Ast.Subquery;
import io.github.hoiekim.database.client.Ast.Summary;
import io.github.hoiekim.database.client.Ast.TableSpec;
import io.github.hoiekim.database.client.Ast.TextField;
import io.github.hoiekim.database.client.Ast.Total;
import io.github.hoiekim.database.client.Ast.UpdateSpec;
import io.github.hoiekim.database.client.Ast.Walk;
import io.github.hoiekim.database.client.Ast.Whole;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZonedDateTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import java.util.function.BiConsumer;
import java.util.function.Function;

/**
 * How values, expressions, queries and definitions are written as bytes.
 *
 * <p>This is {@code docs/PROTOCOL.md} in code, and the counterpart of the
 * server's {@code protocol/src/codec.rs}: integers are little-endian or
 * varints, strings and lists carry their length first, and every choice
 * between kinds is one tag byte. {@code protocol/fixtures/vectors.json}
 * holds messages and the bytes they must come out as; the tests check this
 * class against it.
 *
 * <p>What cannot be written (a number its field cannot hold, a value the
 * database has no kind for) is refused with
 * {@link IllegalArgumentException} before anything is sent. What cannot be
 * read is refused with {@link ProtocolError}.
 */
final class Codec {
    private Codec() {}

    /** The version of the protocol this client speaks. */
    static final int PROTOCOL_VERSION = 12;
    /** The largest frame either side accepts. */
    static final int MAX_FRAME = 256 * 1024 * 1024;
    /**
     * The most elements a list read off the wire is made room for before
     * they are read: a count is only checked against the frame, and a frame
     * claiming millions of elements would otherwise have room made for all
     * of them before the first is found missing. A longer list grows as it
     * is read.
     */
    static final int RESERVE = 1024;
    /** How deep expressions, queries, lists and list types may nest. */
    static final int MAX_DEPTH = 100;
    /** The most digits a decimal keeps after the point. */
    static final int MAX_SCALE = 30;

    static final int HELLO = 1, PING = 2, BEGIN = 3, COMMIT = 4, ROLLBACK = 5, SAVEPOINT = 6, ROLLBACK_TO = 7,
            RELEASE = 8, QUERY = 9, INSERT = 10, UPDATE = 11, DELETE = 12, DDL = 13, DESCRIBE = 14, LOCK = 15,
            UNLOCK = 16, NOW = 17, ADMIN = 18, PREPARED = 19, BEGIN_WITH = 20, BATCH = 21, EXPLAIN = 22, SHARD = 23;

    static final int CREATE_TABLE = 1, DROP_TABLE = 2, ADD_COLUMN = 3, DROP_COLUMN = 4, CREATE_INDEX = 5,
            DROP_INDEX = 6;

    static final int CREATE_DATABASE = 1, DROP_DATABASE = 2, SET_PASSWORD = 3, LIST_DATABASES = 4, CHECKPOINT = 5,
            CHECK = 6, STATS = 7, DUMP = 8, RESTORE_BEGIN = 9, RESTORE_CHUNK = 10, RESTORE_END = 11, CREATE_ROLE = 12,
            DROP_ROLE = 13, SET_ROLE_PASSWORD = 14, GRANT = 15, REVOKE = 16, LIST_ROLES = 17, BASE = 18, ARCHIVE = 19,
            RECOVER = 20, HOLD = 21, ATTACH = 22, DETACH = 23, CREATE_SHARDED = 24;
    /** The admin request {@code Shard}, named apart from the request {@link #SHARD}. */
    static final int SHARD_DATABASE = 25;

    /** Under {@link #SHARD}: the shard map of a sharded database. */
    static final int SHARD_MAP = 1;
    /** Under {@link #SHARD}: a table of a sharded database, made with how it is split. */
    static final int SHARD_CREATE_TABLE = 2;
    /**
     * Under {@link #SHARD}, of a transaction across shards: its beginning on
     * a shard, at the time it began at on the first or, null, at the shard's
     * own (answered with that time); the sealing of its part on a shard
     * (answered with a ticket); and its commit by the database itself, from
     * each shard's number and ticket.
     */
    static final int SHARD_BEGIN = 6, SHARD_SEAL = 7, SHARD_COMMIT = 8, SHARD_BEGIN_WITH = 13;

    static final int R_OK = 1, R_HELLO = 2, R_ROWS = 3, R_TABLES = 4, R_FLAG = 5, R_TIME = 6, R_NAMES = 7,
            R_TEXT = 8, R_CHUNK = 9, R_ERROR = 10;

    static final int TAG_NULL = 0, TAG_FALSE = 1, TAG_TRUE = 2, TAG_INT = 3, TAG_FLOAT = 4, TAG_DECIMAL = 5,
            TAG_TEXT = 6, TAG_BYTES = 7, TAG_UUID = 8, TAG_TIMESTAMP = 9, TAG_DATE = 10, TAG_JSON = 11,
            TAG_LIST = 12;

    private static final BigInteger I64_MIN = BigInteger.valueOf(Long.MIN_VALUE);
    private static final BigInteger I64_MAX = BigInteger.valueOf(Long.MAX_VALUE);
    private static final BigInteger I128_MIN = BigInteger.ONE.shiftLeft(127).negate();
    private static final BigInteger I128_MAX = BigInteger.ONE.shiftLeft(127).subtract(BigInteger.ONE);

    // ------------------------------------------------------------------ writer

    /** A growing buffer that refuses a number its field cannot hold. */
    static final class Writer {
        private byte[] buf = new byte[64];
        private int len;

        private void room(int n) {
            if (len + n > buf.length) {
                buf = Arrays.copyOf(buf, Math.max(buf.length * 2, len + n));
            }
        }

        int length() {
            return len;
        }

        byte[] toByteArray() {
            return Arrays.copyOf(buf, len);
        }

        void raw(byte[] bytes) {
            room(bytes.length);
            System.arraycopy(bytes, 0, buf, len, bytes.length);
            len += bytes.length;
        }

        private void put(int b) {
            room(1);
            buf[len++] = (byte) b;
        }

        private static long fits(long v, long most) {
            if (v < 0 || v > most) {
                throw new IllegalArgumentException(v + " is not a whole number from 0 to " + most);
            }
            return v;
        }

        void u8(long v) {
            put((int) fits(v, 0xFF));
        }

        void flag(boolean v) {
            put(v ? 1 : 0);
        }

        void u16(long v) {
            fits(v, 0xFFFF);
            put((int) v);
            put((int) (v >>> 8));
        }

        void u32(long v) {
            fits(v, 0xFFFF_FFFFL);
            for (int i = 0; i < 4; i++) {
                put((int) (v >>> (8 * i)));
            }
        }

        /** Eight bytes, little-endian, of the number's bits as they are. */
        void u64Bits(long v) {
            for (int i = 0; i < 8; i++) {
                put((int) (v >>> (8 * i)));
            }
        }

        void f64(double v) {
            u64Bits(Double.doubleToRawLongBits(v));
        }

        /** A count or other number that cannot be negative. */
        void varint(long v) {
            if (v < 0) {
                throw new IllegalArgumentException(v + " is not an unsigned 64-bit number");
            }
            varintBits(v);
        }

        /** A varint of the number's 64 bits read as unsigned. */
        void varintBits(long v) {
            while ((v & ~0x7FL) != 0) {
                put((int) ((v & 0x7F) | 0x80));
                v >>>= 7;
            }
            put((int) v);
        }

        /** A signed integer, small in either direction staying short. */
        void zigzag(long v) {
            varintBits((v << 1) ^ (v >> 63));
        }

        void blob(byte[] v) {
            varint(v.length);
            raw(v);
        }

        void text(String v) {
            blob(utf8(v));
        }

        void optText(String v) {
            if (v == null) {
                put(0);
            } else {
                put(1);
                text(v);
            }
        }

        void texts(List<String> v) {
            varint(v.size());
            for (String s : v) {
                text(s);
            }
        }
    }

    /**
     * Text as UTF-8. A string holding half of a surrogate pair has no
     * UTF-8 form and is refused, rather than written as a question mark.
     */
    static byte[] utf8(String v) {
        try {
            ByteBuffer bytes = StandardCharsets.UTF_8.newEncoder()
                    .onMalformedInput(CodingErrorAction.REPORT)
                    .onUnmappableCharacter(CodingErrorAction.REPORT)
                    .encode(CharBuffer.wrap(v));
            byte[] out = new byte[bytes.remaining()];
            bytes.get(out);
            return out;
        } catch (CharacterCodingException e) {
            throw new IllegalArgumentException("text holds half of a surrogate pair, which has no UTF-8 form");
        }
    }

    // ------------------------------------------------------------------ reader

    /** Reads one message, refusing anything malformed with {@link ProtocolError}. */
    static final class Reader {
        private final byte[] buf;
        int pos;
        private int depth;
        /** Read JSON as {@link Json}, which keeps it apart from lists and text, instead of the plain value. */
        final boolean exact;

        Reader(byte[] buf, boolean exact) {
            this.buf = buf;
            this.exact = exact;
        }

        int remaining() {
            return buf.length - pos;
        }

        byte[] take(int n) {
            if (remaining() < n) {
                throw new ProtocolError("ends early");
            }
            byte[] out = Arrays.copyOfRange(buf, pos, pos + n);
            pos += n;
            return out;
        }

        int u8() {
            if (remaining() < 1) {
                throw new ProtocolError("ends early");
            }
            return buf[pos++] & 0xFF;
        }

        boolean flag() {
            int v = u8();
            if (v > 1) {
                throw new ProtocolError("flag is neither 0 nor 1");
            }
            return v == 1;
        }

        int u16() {
            return u8() | (u8() << 8);
        }

        long u32() {
            long v = 0;
            for (int i = 0; i < 4; i++) {
                v |= (long) u8() << (8 * i);
            }
            return v;
        }

        long u64Bits() {
            long v = 0;
            for (int i = 0; i < 8; i++) {
                v |= (long) u8() << (8 * i);
            }
            return v;
        }

        double f64() {
            return Double.longBitsToDouble(u64Bits());
        }

        /** A varint's 64 bits, unsigned. */
        long varintBits() {
            long v = 0;
            int shift = 0;
            while (true) {
                int b = u8();
                if (shift == 63 && b > 1) {
                    throw new ProtocolError("number too large");
                }
                v |= (long) (b & 0x7F) << shift;
                if ((b & 0x80) == 0) {
                    return v;
                }
                shift += 7;
                if (shift > 63) {
                    throw new ProtocolError("number too long");
                }
            }
        }

        /** A varint that must fit a Java {@code long}. */
        long varint() {
            long v = varintBits();
            if (v < 0) {
                throw new ProtocolError("number too large");
            }
            return v;
        }

        long zigzag() {
            long v = varintBits();
            return (v >>> 1) ^ -(v & 1);
        }

        /**
         * A count of items that each take at least one byte, so a count
         * larger than what is left is a lie.
         */
        int count() {
            long n = varintBits();
            if (n < 0 || n > remaining()) {
                throw new ProtocolError("count exceeds the message");
            }
            return (int) n;
        }

        byte[] blob() {
            return take(count());
        }

        String text() {
            try {
                return StandardCharsets.UTF_8.newDecoder()
                        .onMalformedInput(CodingErrorAction.REPORT)
                        .onUnmappableCharacter(CodingErrorAction.REPORT)
                        .decode(ByteBuffer.wrap(blob()))
                        .toString();
            } catch (CharacterCodingException e) {
                throw new ProtocolError("text is not UTF-8");
            }
        }

        String optText() {
            return flag() ? text() : null;
        }

        List<String> texts() {
            int n = count();
            List<String> out = new ArrayList<>(Math.min(n, RESERVE));
            for (int i = 0; i < n; i++) {
                out.add(text());
            }
            return List.copyOf(out);
        }

        void enter() {
            if (++depth > MAX_DEPTH) {
                throw new ProtocolError("nested too deeply");
            }
        }

        void leave() {
            depth--;
        }

        void finish() {
            if (remaining() != 0) {
                throw new ProtocolError("bytes left over");
            }
        }
    }

    private static <T> void putList(Writer w, List<T> items, BiConsumer<Writer, T> put) {
        w.varint(items.size());
        for (T item : items) {
            put.accept(w, item);
        }
    }

    private static <T> List<T> getList(Reader r, Function<Reader, T> get) {
        int n = r.count();
        List<T> out = new ArrayList<>(Math.min(n, RESERVE));
        for (int i = 0; i < n; i++) {
            out.add(get.apply(r));
        }
        return out;
    }

    private static <T extends Enum<T>> T enumOf(T[] values, int number, String what) {
        if (number >= values.length) {
            throw new ProtocolError("unknown " + what);
        }
        return values[number];
    }

    // ------------------------------------------------------------------ values

    static void putValue(Writer w, Object v) {
        if (v == null) {
            w.u8(TAG_NULL);
        } else if (v instanceof Boolean b) {
            w.u8(b ? TAG_TRUE : TAG_FALSE);
        } else if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) {
            w.u8(TAG_INT);
            w.zigzag(((Number) v).longValue());
        } else if (v instanceof BigInteger big) {
            if (big.compareTo(I64_MIN) < 0 || big.compareTo(I64_MAX) > 0) {
                throw new IllegalArgumentException(big + " does not fit the database's 64-bit integers");
            }
            w.u8(TAG_INT);
            w.zigzag(big.longValue());
        } else if (v instanceof Double || v instanceof Float) {
            w.u8(TAG_FLOAT);
            w.f64(((Number) v).doubleValue());
        } else if (v instanceof BigDecimal decimal) {
            BigDecimal exact = decimalParts(decimal);
            w.u8(TAG_DECIMAL);
            w.u8(exact.scale());
            byte[] big = exact.unscaledValue().toByteArray();
            byte[] le = new byte[16];
            byte fill = (byte) (exact.signum() < 0 ? 0xFF : 0);
            for (int i = 0; i < 16; i++) {
                le[i] = i < big.length ? big[big.length - 1 - i] : fill;
            }
            w.raw(le);
        } else if (v instanceof String s) {
            w.u8(TAG_TEXT);
            w.text(s);
        } else if (v instanceof byte[] bytes) {
            w.u8(TAG_BYTES);
            w.blob(bytes);
        } else if (v instanceof UUID uuid) {
            w.u8(TAG_UUID);
            for (long half : new long[] {uuid.getMostSignificantBits(), uuid.getLeastSignificantBits()}) {
                for (int i = 7; i >= 0; i--) {
                    w.u8((half >>> (8 * i)) & 0xFF);
                }
            }
        } else if (v instanceof Instant instant) {
            w.u8(TAG_TIMESTAMP);
            w.zigzag(micros(instant));
        } else if (v instanceof OffsetDateTime moment) {
            w.u8(TAG_TIMESTAMP);
            w.zigzag(micros(moment.toInstant()));
        } else if (v instanceof ZonedDateTime moment) {
            w.u8(TAG_TIMESTAMP);
            w.zigzag(micros(moment.toInstant()));
        } else if (v instanceof LocalDate day) {
            long days = day.toEpochDay();
            if (days < Integer.MIN_VALUE || days > Integer.MAX_VALUE) {
                throw new IllegalArgumentException("day " + days + " is beyond what a date can hold");
            }
            w.u8(TAG_DATE);
            w.zigzag(days);
        } else if (v instanceof Json json) {
            w.u8(TAG_JSON);
            w.text(json.text());
        } else if (v instanceof Map<?, ?>) {
            w.u8(TAG_JSON);
            w.text(new Json(v).text());
        } else if (v instanceof List<?> list) {
            w.u8(TAG_LIST);
            w.varint(list.size());
            for (Object item : list) {
                putValue(w, item);
            }
        } else if (v instanceof LocalDateTime) {
            throw new IllegalArgumentException(
                    "a LocalDateTime names no moment until it is given a zone: write an Instant or an OffsetDateTime");
        } else {
            throw new IllegalArgumentException("the database has no value for a " + v.getClass().getName() + ": " + v);
        }
    }

    /**
     * Microseconds since 1970 for an instant. A part finer than a
     * microsecond is dropped, which moves the instant to the microsecond at
     * or before it.
     */
    static long micros(Instant instant) {
        long seconds = instant.getEpochSecond();
        long micros = instant.getNano() / 1000;
        // Before 1970 the seconds are one fewer than the microseconds need,
        // which near the earliest timestamp would overflow on the way.
        if (seconds < 0 && micros > 0) {
            seconds += 1;
            micros -= 1_000_000L;
        }
        try {
            return Math.addExact(Math.multiplyExact(seconds, 1_000_000L), micros);
        } catch (ArithmeticException e) {
            throw new IllegalArgumentException(instant + " is beyond the 64-bit microseconds a timestamp holds");
        }
    }

    static Instant instant(long micros) {
        return Instant.ofEpochSecond(Math.floorDiv(micros, 1_000_000L), Math.floorMod(micros, 1_000_000L) * 1000);
    }

    /**
     * A decimal as the wire carries it: an unscaled value of at most 127
     * bits and a scale from 0 to 30.
     */
    static BigDecimal decimalParts(BigDecimal number) {
        int scale = Math.max(0, number.scale());
        if (scale > MAX_SCALE) {
            throw new IllegalArgumentException(
                    "a decimal keeps at most " + MAX_SCALE + " digits after the point; " + number + " has " + scale);
        }
        if (number.signum() == 0) {
            return BigDecimal.valueOf(0, scale);
        }
        // 2**127 has 39 digits. Counted before the power of ten is made,
        // which for a scale of minus millions would take seconds.
        if ((long) number.precision() + Math.max(0L, -(long) number.scale()) > 39) {
            throw new IllegalArgumentException(number + " has more digits than a decimal can hold");
        }
        BigDecimal exact = number.setScale(scale);
        if (exact.unscaledValue().abs().compareTo(I128_MAX) > 0) {
            throw new IllegalArgumentException(number + " has more digits than a decimal can hold");
        }
        return exact;
    }

    static Object getValue(Reader r) {
        int tag = r.u8();
        switch (tag) {
            case TAG_NULL:
                return null;
            case TAG_FALSE:
                return Boolean.FALSE;
            case TAG_TRUE:
                return Boolean.TRUE;
            case TAG_INT:
                return r.zigzag();
            case TAG_FLOAT:
                return r.f64();
            case TAG_DECIMAL: {
                int scale = r.u8();
                byte[] le = r.take(16);
                byte[] be = new byte[16];
                for (int i = 0; i < 16; i++) {
                    be[i] = le[15 - i];
                }
                BigInteger mantissa = new BigInteger(be);
                if (scale > MAX_SCALE || mantissa.equals(I128_MIN)) {
                    throw new ProtocolError("decimal out of range");
                }
                return new BigDecimal(mantissa, scale);
            }
            case TAG_TEXT:
                return r.text();
            case TAG_BYTES:
                return r.blob();
            case TAG_UUID: {
                byte[] b = r.take(16);
                ByteBuffer bb = ByteBuffer.wrap(b);
                return new UUID(bb.getLong(), bb.getLong());
            }
            case TAG_TIMESTAMP:
                return instant(r.zigzag());
            case TAG_DATE: {
                long days = r.zigzag();
                if (days < Integer.MIN_VALUE || days > Integer.MAX_VALUE) {
                    throw new ProtocolError("date out of range");
                }
                return LocalDate.ofEpochDay(days);
            }
            case TAG_JSON: {
                String text = r.text();
                Json json;
                try {
                    json = Json.parse(text);
                } catch (IllegalArgumentException e) {
                    throw new ProtocolError("invalid JSON");
                }
                return r.exact ? json : json.value();
            }
            case TAG_LIST: {
                r.enter();
                int n = r.count();
                List<Object> items = new ArrayList<>(Math.min(n, RESERVE));
                for (int i = 0; i < n; i++) {
                    items.add(getValue(r));
                }
                r.leave();
                return items;
            }
            default:
                throw new ProtocolError("unknown value tag");
        }
    }

    static void putType(Writer w, Type t) {
        w.u8(t.tag());
        if (t.tag() == 11) {
            putType(w, t.of());
        } else if (t.tag() == 12) {
            w.u8(t.precision());
            w.u8(t.scale());
        }
    }

    static Type getType(Reader r) {
        int tag = r.u8();
        Type plain = Type.plain(tag);
        if (plain != null) {
            return plain;
        }
        if (tag == 11) {
            r.enter();
            Type of = getType(r);
            r.leave();
            return Type.list(of);
        }
        if (tag == 12) {
            int precision = r.u8();
            int scale = r.u8();
            if (scale > precision || scale > MAX_SCALE) {
                throw new ProtocolError("decimal precision and scale do not fit");
            }
            return Type.decimal(precision, scale);
        }
        throw new ProtocolError("unknown type tag");
    }

    // ------------------------------------------------------------- expressions

    static void putExprs(Writer w, List<ExprNode> exprs) {
        putList(w, exprs, Codec::putExpr);
    }

    static List<ExprNode> getExprs(Reader r) {
        return getList(r, Codec::getExpr);
    }

    static void putOptExpr(Writer w, ExprNode e) {
        if (e == null) {
            w.u8(0);
        } else {
            w.u8(1);
            putExpr(w, e);
        }
    }

    static ExprNode getOptExpr(Reader r) {
        return r.flag() ? getExpr(r) : null;
    }

    static void putExpr(Writer w, ExprNode e) {
        if (e instanceof Lit lit) {
            w.u8(1);
            putValue(w, lit.value());
        } else if (e instanceof Column c) {
            w.u8(2);
            w.optText(c.table());
            w.text(c.name());
        } else if (e instanceof Excluded x) {
            w.u8(3);
            w.text(x.name());
        } else if (e instanceof Old o) {
            w.u8(4);
            w.text(o.name());
        } else if (e instanceof Depth) {
            w.u8(5);
        } else if (e instanceof Rank) {
            w.u8(6);
        } else if (e instanceof Not n) {
            w.u8(7);
            putExpr(w, n.expr());
        } else if (e instanceof And a) {
            w.u8(8);
            putExprs(w, a.parts());
        } else if (e instanceof Or o) {
            w.u8(9);
            putExprs(w, o.parts());
        } else if (e instanceof Cmp c) {
            w.u8(10);
            w.u8(c.op().wire());
            putExpr(w, c.left());
            putExpr(w, c.right());
        } else if (e instanceof IsNull n) {
            w.u8(11);
            w.flag(n.negated());
            putExpr(w, n.expr());
        } else if (e instanceof In in) {
            w.u8(12);
            w.flag(in.negated());
            putExpr(w, in.expr());
            putExpr(w, in.list());
        } else if (e instanceof Like like) {
            w.u8(13);
            w.flag(like.caseInsensitive());
            w.flag(like.negated());
            putExpr(w, like.expr());
            putExpr(w, like.pattern());
        } else if (e instanceof Arith a) {
            w.u8(14);
            w.u8(a.op().wire());
            putExpr(w, a.left());
            putExpr(w, a.right());
        } else if (e instanceof Neg n) {
            w.u8(15);
            putExpr(w, n.expr());
        } else if (e instanceof Call c) {
            w.u8(16);
            w.u16(c.func().wire());
            putExprs(w, c.args());
        } else if (e instanceof Case c) {
            w.u8(17);
            w.varint(c.branches().size());
            for (Branch b : c.branches()) {
                putExpr(w, b.when());
                putExpr(w, b.then());
            }
            putOptExpr(w, c.otherwise());
        } else if (e instanceof Cast c) {
            w.u8(18);
            w.flag(c.lenient());
            putType(w, c.to());
            putExpr(w, c.expr());
        } else if (e instanceof ListOf l) {
            w.u8(19);
            putExprs(w, l.items());
        } else if (e instanceof Agg a) {
            w.u8(20);
            w.u8(a.func().wire());
            w.flag(a.distinct());
            putOptExpr(w, a.arg());
            putOptExpr(w, a.filter());
        } else if (e instanceof Subquery s) {
            w.u8(21);
            w.u8(s.kind().wire());
            putQuery(w, s.query());
        } else if (e instanceof Param p) {
            w.u8(22);
            w.varint(p.n());
        }
    }

    static ExprNode getExpr(Reader r) {
        r.enter();
        int tag = r.u8();
        ExprNode e;
        switch (tag) {
            case 1 -> e = new Lit(getValue(r));
            case 2 -> {
                String table = r.optText();
                e = new Column(table, r.text());
            }
            case 3 -> e = new Excluded(r.text());
            case 4 -> e = new Old(r.text());
            case 5 -> e = new Depth();
            case 6 -> e = new Rank();
            case 7 -> e = new Not(getExpr(r));
            case 8 -> e = new And(getExprs(r));
            case 9 -> e = new Or(getExprs(r));
            case 10 -> {
                CmpOp op = enumOf(CmpOp.values(), r.u8(), "comparison");
                ExprNode left = getExpr(r);
                e = new Cmp(op, left, getExpr(r));
            }
            case 11 -> {
                boolean negated = r.flag();
                e = new IsNull(getExpr(r), negated);
            }
            case 12 -> {
                boolean negated = r.flag();
                ExprNode expr = getExpr(r);
                e = new In(expr, getExpr(r), negated);
            }
            case 13 -> {
                boolean caseInsensitive = r.flag();
                boolean negated = r.flag();
                ExprNode expr = getExpr(r);
                e = new Like(expr, getExpr(r), caseInsensitive, negated);
            }
            case 14 -> {
                ArithOp op = enumOf(ArithOp.values(), r.u8(), "operator");
                ExprNode left = getExpr(r);
                e = new Arith(op, left, getExpr(r));
            }
            case 15 -> e = new Neg(getExpr(r));
            case 16 -> {
                Func func = Func.fromWire(r.u16());
                if (func == null) {
                    throw new ProtocolError("unknown function");
                }
                e = new Call(func, getExprs(r));
            }
            case 17 -> {
                List<Branch> branches = getList(r, x -> {
                    ExprNode when = getExpr(x);
                    return new Branch(when, getExpr(x));
                });
                e = new Case(branches, getOptExpr(r));
            }
            case 18 -> {
                boolean lenient = r.flag();
                Type to = getType(r);
                e = new Cast(getExpr(r), to, lenient);
            }
            case 19 -> e = new ListOf(getExprs(r));
            case 20 -> {
                AggFunc func = enumOf(AggFunc.values(), r.u8(), "aggregate");
                boolean distinct = r.flag();
                ExprNode arg = getOptExpr(r);
                e = new Agg(func, arg, getOptExpr(r), distinct);
            }
            case 21 -> {
                SubqueryKind kind = enumOf(SubqueryKind.values(), r.u8(), "subquery kind");
                e = new Subquery(getQuery(r), kind);
            }
            case 22 -> {
                long n = r.varintBits();
                if (n < 0 || n > 0xFFFF_FFFFL) {
                    throw new ProtocolError("a parameter's number does not fit 32 bits");
                }
                e = new Param(n);
            }
            default -> throw new ProtocolError("unknown expression tag");
        }
        r.leave();
        return e;
    }

    // ----------------------------------------------------------------- queries

    static void putSelect(Writer w, Select item) {
        w.text(item.name());
        putExpr(w, item.expr());
    }

    static Select getSelect(Reader r) {
        String name = r.text();
        return new Select(name, getExpr(r));
    }

    static void putSelects(Writer w, List<Select> items) {
        putList(w, items, Codec::putSelect);
    }

    static List<Select> getSelects(Reader r) {
        return getList(r, Codec::getSelect);
    }

    static void putBound(Writer w, BoundSpec b) {
        w.u8(b.kind().ordinal());
        if (b.kind() != BoundSpec.Kind.UNBOUNDED) {
            putExprs(w, b.values());
        }
    }

    static BoundSpec getBound(Reader r) {
        int kind = r.u8();
        if (kind == 0) {
            return new BoundSpec(BoundSpec.Kind.UNBOUNDED, List.of());
        }
        if (kind == 1 || kind == 2) {
            return new BoundSpec(BoundSpec.Kind.values()[kind], getExprs(r));
        }
        throw new ProtocolError("unknown bound");
    }

    static void putRange(Writer w, KeyRangeSpec k) {
        putBound(w, k.lower());
        putBound(w, k.upper());
        w.flag(k.nulls());
    }

    static KeyRangeSpec getRange(Reader r) {
        BoundSpec lower = getBound(r);
        BoundSpec upper = getBound(r);
        return new KeyRangeSpec(lower, upper, r.flag());
    }

    static void putAccess(Writer w, Access a) {
        if (a instanceof Primary p) {
            w.u8(1);
            w.flag(p.reverse());
            putList(w, p.ranges(), Codec::putRange);
        } else if (a instanceof Index i) {
            w.u8(2);
            w.text(i.index());
            w.flag(i.reverse());
            putList(w, i.ranges(), Codec::putRange);
        } else if (a instanceof Walk walk) {
            w.u8(3);
            putList(w, walk.start(), Codec::putExprs);
            w.text(walk.parent());
            w.u8(walk.direction().wire());
            w.optText(walk.index());
            putOptExpr(w, walk.prune());
            putOptExpr(w, walk.stop());
            w.u32(walk.maxDepth());
        } else if (a instanceof Search s) {
            w.u8(4);
            w.text(s.index());
            putExprs(w, s.prefix());
            putExpr(w, s.query());
            w.flag(s.matchPrefix());
        } else if (a instanceof Whole) {
            w.u8(5);
        }
    }

    static Access getAccess(Reader r) {
        int tag = r.u8();
        switch (tag) {
            case 1: {
                boolean reverse = r.flag();
                return new Primary(getList(r, Codec::getRange), reverse);
            }
            case 2: {
                String index = r.text();
                boolean reverse = r.flag();
                return new Index(index, getList(r, Codec::getRange), reverse);
            }
            case 3: {
                List<List<ExprNode>> start = getList(r, Codec::getExprs);
                String parent = r.text();
                Direction direction = enumOf(Direction.values(), r.u8(), "direction");
                String index = r.optText();
                ExprNode prune = getOptExpr(r);
                ExprNode stop = getOptExpr(r);
                return new Walk(start, parent, direction, index, prune, stop, r.u32());
            }
            case 4: {
                String index = r.text();
                List<ExprNode> prefix = getExprs(r);
                ExprNode query = getExpr(r);
                return new Search(index, prefix, query, r.flag());
            }
            case 5:
                return new Whole();
            default:
                throw new ProtocolError("unknown access");
        }
    }

    private static void putOrder(Writer w, OrderSpec order) {
        putExpr(w, order.expr());
        w.flag(order.desc());
        w.u8(order.nullsLast() == null ? 0 : order.nullsLast() ? 2 : 1);
    }

    private static OrderSpec getOrder(Reader r) {
        ExprNode expr = getExpr(r);
        boolean desc = r.flag();
        int nulls = r.u8();
        if (nulls > 2) {
            throw new ProtocolError("unknown null order");
        }
        return new OrderSpec(expr, desc, nulls == 0 ? null : nulls == 2);
    }

    static void putQuery(Writer w, QuerySpec q) {
        w.text(q.table());
        w.optText(q.alias());
        putAccess(w, q.access());
        putList(w, q.joins(), (x, join) -> {
            x.u8(join.kind().wire());
            putQuery(x, join.query());
        });
        if (q.unnest() == null) {
            w.u8(0);
        } else {
            w.u8(1);
            putSelect(w, q.unnest());
        }
        putOptExpr(w, q.filter());
        putExprs(w, q.groupBy());
        putOptExpr(w, q.having());
        putList(w, q.orderBy(), Codec::putOrder);
        w.varint(q.offset());
        if (q.limit() == null) {
            w.u8(0);
        } else {
            w.u8(1);
            w.varint(q.limit());
        }
        putSelects(w, q.select());
        w.flag(q.distinct());
        w.flag(q.withTotal());
    }

    static QuerySpec getQuery(Reader r) {
        r.enter();
        String table = r.text();
        String alias = r.optText();
        Access access = getAccess(r);
        List<JoinSpec> joins = getList(r, x -> {
            JoinKind kind = enumOf(JoinKind.values(), x.u8(), "join kind");
            return new JoinSpec(kind, getQuery(x));
        });
        Select unnest = r.flag() ? getSelect(r) : null;
        ExprNode filter = getOptExpr(r);
        List<ExprNode> groupBy = getExprs(r);
        ExprNode having = getOptExpr(r);
        List<OrderSpec> orderBy = getList(r, Codec::getOrder);
        long offset = r.varint();
        Long limit = r.flag() ? (Long) r.varint() : null;
        List<Select> select = getSelects(r);
        boolean distinct = r.flag();
        boolean withTotal = r.flag();
        r.leave();
        return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, offset, limit, select,
                distinct, withTotal);
    }

    private static void putAssign(Writer w, Assign a) {
        w.text(a.column());
        putExpr(w, a.value());
    }

    private static Assign getAssign(Reader r) {
        String column = r.text();
        return new Assign(column, getExpr(r));
    }

    static void putInsert(Writer w, InsertSpec i) {
        w.text(i.table());
        w.texts(i.columns());
        if (i.query() == null) {
            w.u8(0);
            putList(w, i.rows(), Codec::putExprs);
        } else {
            w.u8(1);
            putQuery(w, i.query());
        }
        OnConflictSpec c = i.onConflict();
        switch (c.kind()) {
            case FAIL -> w.u8(0);
            case SKIP -> {
                w.u8(1);
                w.optText(c.target());
            }
            case UPDATE -> {
                if (c.target() == null) {
                    throw new IllegalArgumentException("an upsert must name the unique index it updates on");
                }
                w.u8(2);
                w.text(c.target());
                putList(w, c.set(), Codec::putAssign);
                putOptExpr(w, c.filter());
            }
        }
        putSelects(w, i.returning());
    }

    static InsertSpec getInsert(Reader r) {
        String table = r.text();
        List<String> columns = r.texts();
        List<List<ExprNode>> rows = List.of();
        QuerySpec query = null;
        int source = r.u8();
        if (source == 0) {
            rows = getList(r, Codec::getExprs);
        } else if (source == 1) {
            query = getQuery(r);
        } else {
            throw new ProtocolError("unknown insert source");
        }
        OnConflictSpec onConflict;
        int action = r.u8();
        if (action == 0) {
            onConflict = OnConflictSpec.FAIL_ON_CONFLICT;
        } else if (action == 1) {
            onConflict = new OnConflictSpec(OnConflictSpec.Kind.SKIP, r.optText(), List.of(), null);
        } else if (action == 2) {
            String target = r.text();
            List<Assign> set = getList(r, Codec::getAssign);
            onConflict = new OnConflictSpec(OnConflictSpec.Kind.UPDATE, target, set, getOptExpr(r));
        } else {
            throw new ProtocolError("unknown conflict action");
        }
        return new InsertSpec(table, columns, rows, query, onConflict, getSelects(r));
    }

    static void putUpdate(Writer w, UpdateSpec u) {
        putQuery(w, u.rows());
        putList(w, u.set(), Codec::putAssign);
        putSelects(w, u.returning());
    }

    static UpdateSpec getUpdate(Reader r) {
        QuerySpec rows = getQuery(r);
        List<Assign> set = getList(r, Codec::getAssign);
        return new UpdateSpec(rows, set, getSelects(r));
    }

    static void putDelete(Writer w, DeleteSpec d) {
        putQuery(w, d.rows());
        putSelects(w, d.returning());
    }

    static DeleteSpec getDelete(Reader r) {
        QuerySpec rows = getQuery(r);
        return new DeleteSpec(rows, getSelects(r));
    }

    // ------------------------------------------------------------------ schema

    /** In a column's last byte: it numbers rows. */
    private static final int COLUMN_AUTO_INCREMENT = 1;
    /** In a column's last byte: a {@code keepStart} follows. */
    private static final int COLUMN_KEEP_START = 2;

    /**
     * A column ends in a byte of flags (from version 5): bit 0 is
     * {@code autoIncrement}, bit 1 a {@code keepStart} that follows as a
     * varint. A column without {@code keepStart} is the byte it was in
     * version 2, 0 or 1.
     */
    static void putColumn(Writer w, ColumnSpec c) {
        w.text(c.name());
        putType(w, c.type());
        w.flag(c.nullable());
        putOptExpr(w, c.defaultValue());
        long keepStart = c.keepStart();
        if (keepStart < 0 || keepStart > 0xFFFF_FFFFL) {
            throw new IllegalArgumentException("keepStart must be a whole number of bytes from 0 to " + 0xFFFF_FFFFL
                    + ": " + keepStart);
        }
        w.u8((c.autoIncrement() ? COLUMN_AUTO_INCREMENT : 0) | (keepStart > 0 ? COLUMN_KEEP_START : 0));
        if (keepStart > 0) {
            w.varint(keepStart);
        }
    }

    static ColumnSpec getColumn(Reader r) {
        String name = r.text();
        Type type = getType(r);
        boolean nullable = r.flag();
        ExprNode defaultValue = getOptExpr(r);
        int flags = r.u8();
        if ((flags & ~(COLUMN_AUTO_INCREMENT | COLUMN_KEEP_START)) != 0) {
            throw new ProtocolError("a column has a setting this version does not know");
        }
        long keepStart = 0;
        if ((flags & COLUMN_KEEP_START) != 0) {
            keepStart = r.varintBits();
            if (keepStart == 0 || Long.compareUnsigned(keepStart, 0xFFFF_FFFFL) > 0) {
                throw new ProtocolError("a column keeps a start of no length, or of too great a one");
            }
        }
        return new ColumnSpec(name, type, nullable, defaultValue, (flags & COLUMN_AUTO_INCREMENT) != 0, keepStart);
    }

    static void putIndex(Writer w, IndexSpec i) {
        w.text(i.name());
        putList(w, i.keys(), (x, key) -> {
            putExpr(x, key.expr());
            x.flag(key.desc());
            x.flag(key.each());
        });
        w.flag(i.unique());
        putOptExpr(w, i.filter());
        if (i.summary() != null) {
            w.u8(2);
            w.texts(i.summary().names());
            putList(w, i.summary().totals(), (x, total) -> {
                x.text(total.name());
                putExpr(x, total.expr());
            });
        } else if (i.textConfig() == null) {
            w.u8(0);
        } else {
            w.u8(1);
            w.u8(i.textConfig().wire());
            putList(w, i.textFields(), (x, field) -> {
                putExpr(x, field.expr());
                x.f64(field.weight());
            });
        }
    }

    static IndexSpec getIndex(Reader r) {
        String name = r.text();
        List<IndexKey> keys = getList(r, x -> {
            ExprNode expr = getExpr(x);
            boolean desc = x.flag();
            return new IndexKey(expr, desc, x.flag());
        });
        boolean unique = r.flag();
        ExprNode filter = getOptExpr(r);
        int kind = r.u8();
        if (kind == 0) {
            return new IndexSpec(name, keys, unique, filter, null, List.of());
        }
        if (kind == 1) {
            TextConfig config = enumOf(TextConfig.values(), r.u8(), "text config");
            List<TextField> fields = getList(r, x -> {
                ExprNode expr = getExpr(x);
                return new TextField(expr, x.f64());
            });
            return new IndexSpec(name, keys, unique, filter, config, fields);
        }
        if (kind == 2) {
            List<String> names = r.texts();
            List<Total> totals = getList(r, x -> {
                String total = x.text();
                return new Total(total, getExpr(x));
            });
            return new IndexSpec(name, keys, unique, filter, null, List.of(), new Summary(names, totals));
        }
        throw new ProtocolError("unknown index kind");
    }

    static void putTable(Writer w, TableSpec t) {
        w.text(t.name());
        putList(w, t.columns(), Codec::putColumn);
        w.texts(t.primaryKey());
        putList(w, t.indexes(), Codec::putIndex);
        putList(w, t.foreignKeys(), (x, fk) -> {
            x.text(fk.name());
            x.texts(fk.columns());
            x.text(fk.refTable());
            x.texts(fk.refColumns());
            x.u8(fk.onDelete().wire());
        });
        putList(w, t.checks(), (x, check) -> {
            x.text(check.name());
            putExpr(x, check.expr());
        });
        w.flag(t.isVolatile());
    }

    static TableSpec getTable(Reader r) {
        String name = r.text();
        List<ColumnSpec> columns = getList(r, Codec::getColumn);
        List<String> primaryKey = r.texts();
        List<IndexSpec> indexes = getList(r, Codec::getIndex);
        List<ForeignKey> foreignKeys = getList(r, x -> {
            String fkName = x.text();
            List<String> fkColumns = x.texts();
            String refTable = x.text();
            List<String> refColumns = x.texts();
            return new ForeignKey(fkName, fkColumns, refTable, refColumns,
                    enumOf(OnDelete.values(), x.u8(), "delete action"));
        });
        List<Check> checks = getList(r, x -> {
            String checkName = x.text();
            return new Check(checkName, getExpr(x));
        });
        return new TableSpec(name, columns, primaryKey, indexes, foreignKeys, checks, r.flag());
    }

    // ---------------------------------------------------------------- messages

    private static void putDdl(Writer w, Object[] args) {
        int sub = (Integer) args[0];
        w.u8(sub);
        switch (sub) {
            case CREATE_TABLE -> {
                putTable(w, (TableSpec) args[1]);
                w.flag((Boolean) args[2]);
            }
            case DROP_TABLE -> {
                w.text((String) args[1]);
                w.flag((Boolean) args[2]);
            }
            case ADD_COLUMN -> {
                w.text((String) args[1]);
                putColumn(w, (ColumnSpec) args[2]);
                w.flag((Boolean) args[3]);
            }
            case DROP_COLUMN, DROP_INDEX -> {
                w.text((String) args[1]);
                w.text((String) args[2]);
                w.flag((Boolean) args[3]);
            }
            case CREATE_INDEX -> {
                w.text((String) args[1]);
                putIndex(w, (IndexSpec) args[2]);
                w.flag((Boolean) args[3]);
            }
            default -> throw new IllegalArgumentException("no schema change has the tag " + sub);
        }
    }

    @SuppressWarnings("unchecked")
    private static void putAdmin(Writer w, Object[] args) {
        int sub = (Integer) args[0];
        w.u8(sub);
        switch (sub) {
            case CREATE_DATABASE -> {
                w.text((String) args[1]);
                w.text((String) args[2]);
                w.flag((Boolean) args[3]);
            }
            case DROP_DATABASE -> {
                w.text((String) args[1]);
                w.flag((Boolean) args[2]);
            }
            case SET_PASSWORD -> {
                w.text((String) args[1]);
                w.text((String) args[2]);
            }
            case LIST_DATABASES, CHECKPOINT, CHECK, STATS, RESTORE_END -> {}
            case DUMP, BASE -> w.texts((List<String>) args[1]);
            case RESTORE_BEGIN -> w.flag((Boolean) args[1]);
            case RESTORE_CHUNK -> w.blob((byte[]) args[1]);
            case CREATE_ROLE -> {
                w.text((String) args[1]);
                w.text((String) args[2]);
                w.flag((Boolean) args[3]);
            }
            case DROP_ROLE -> {
                w.text((String) args[1]);
                w.flag((Boolean) args[2]);
            }
            case SET_ROLE_PASSWORD -> {
                w.text((String) args[1]);
                w.text((String) args[2]);
            }
            case GRANT, REVOKE -> {
                w.text((String) args[1]);
                w.optText((String) args[2]);
                w.u8(((Rights) args[3]).bits());
            }
            case LIST_ROLES -> {}
            case ARCHIVE -> {
                w.text((String) args[1]);
                w.flag((Boolean) args[2]);
            }
            case RECOVER -> {
                w.text((String) args[1]);
                putMoment(w, (Moment) args[2]);
                w.text((String) args[3]);
                w.flag((Boolean) args[4]);
                w.text((String) args[5]);
            }
            case HOLD, DETACH -> w.text((String) args[1]);
            case ATTACH -> {
                w.text((String) args[1]);
                w.flag((Boolean) args[2]);
            }
            case CREATE_SHARDED -> {
                w.text((String) args[1]);
                w.text((String) args[2]);
                w.varint((Long) args[3]);
                w.flag((Boolean) args[4]);
            }
            case SHARD_DATABASE -> {
                // The tables in the order the caller gave them.
                w.text((String) args[1]);
                w.varint((Long) args[2]);
                List<ShardKey> tables = (List<ShardKey>) args[3];
                w.varint(tables.size());
                for (ShardKey t : tables) {
                    w.text(t.table());
                    w.texts(t.columns());
                }
            }
            default -> throw new IllegalArgumentException("no admin request has the tag " + sub);
        }
    }

    /**
     * What a sharded database is asked: its map, or a table, made with the
     * number of leading columns of its primary key that are its shard key, 0
     * for a reference table.
     */
    private static void putShard(Writer w, Object[] args) {
        int sub = (Integer) args[0];
        w.u8(sub);
        switch (sub) {
            case SHARD_MAP -> {}
            case SHARD_CREATE_TABLE -> {
                putTable(w, (TableSpec) args[1]);
                w.varint((Long) args[2]);
                w.flag((Boolean) args[3]);
            }
            case SHARD_BEGIN -> {
                Long at = (Long) args[1];
                w.flag(at != null);
                if (at != null) {
                    w.zigzag(at);
                }
            }
            case SHARD_BEGIN_WITH -> {
                // SHARD_BEGIN, which also gives the transaction the ticket
                // its part will be sealed under, and its first statement on
                // the shard if there is one (null: none), in one round trip.
                // From protocol version 12.
                Long at = (Long) args[1];
                w.flag(at != null);
                if (at != null) {
                    w.zigzag(at);
                }
                w.flag(args[2] != null);
                if (args[2] != null) {
                    putRequest(w, (Request) args[2]);
                }
            }
            case SHARD_SEAL -> {}
            case SHARD_COMMIT -> {
                @SuppressWarnings("unchecked")
                List<Object[]> parts = (List<Object[]>) args[1];
                w.varint(parts.size());
                for (Object[] part : parts) {
                    w.varint(Integer.toUnsignedLong((Integer) part[0]));
                    w.blob((byte[]) part[1]);
                }
            }
            default -> throw new IllegalArgumentException("nothing asked of a sharded database has the tag " + sub);
        }
    }

    /** A moment of a database's history, as {@code Recover} takes it. */
    static void putMoment(Writer w, Moment moment) {
        w.u8(moment.kind());
        switch (moment.kind()) {
            case Moment.END -> {}
            case Moment.TIME -> w.zigzag(moment.micros());
            case Moment.POSITION -> {
                w.varint(moment.generation());
                w.varint(moment.offset());
            }
            default -> throw new IllegalArgumentException("no moment has the tag " + moment.kind());
        }
    }

    /**
     * A request as the payload of one frame: how long the server may spend
     * on it, in milliseconds (0 for no limit beyond the server's own; the
     * 64 bits are read as unsigned), then the request.
     */
    static byte[] encodeRequest(Request req, long timeoutMs) {
        Writer w = new Writer();
        w.varintBits(timeoutMs);
        putRequest(w, req);
        return w.toByteArray();
    }

    /**
     * A request without a {@code timeout_ms}: its tag, then its fields. This
     * is a frame's request after its {@code timeout_ms}, and a request that
     * stands inside another (tags 19 to 22).
     */
    @SuppressWarnings("unchecked")
    static void putRequest(Writer w, Request req) {
        Object[] args = req.args;
        w.u8(req.kind);
        switch (req.kind) {
            case HELLO -> {
                w.u32((Long) args[0]);
                w.text((String) args[1]);
                w.text((String) args[2]);
                w.text((String) args[3]);
            }
            case PING, COMMIT, ROLLBACK, DESCRIBE, NOW -> {}
            case BEGIN -> {
                w.u8(((TxnKind) args[0]).wire());
                w.varint((Long) args[1]);
            }
            case SAVEPOINT, ROLLBACK_TO, RELEASE, UNLOCK -> w.text((String) args[0]);
            case QUERY -> putQuery(w, (QuerySpec) args[0]);
            case INSERT -> putInsert(w, (InsertSpec) args[0]);
            case UPDATE -> putUpdate(w, (UpdateSpec) args[0]);
            case DELETE -> putDelete(w, (DeleteSpec) args[0]);
            case DDL -> putDdl(w, args);
            case LOCK -> {
                w.text((String) args[0]);
                w.varint((Long) args[1]);
            }
            case ADMIN -> putAdmin(w, args);
            case PREPARED -> {
                w.varint((Long) args[0]);
                Request statement = (Request) args[1];
                if (statement == null) {
                    w.u8(0);
                } else {
                    w.u8(1);
                    putRequest(w, statement);
                }
                List<?> params = (List<?>) args[2];
                w.varint(params.size());
                for (Object param : params) {
                    putValue(w, param);
                }
            }
            case BEGIN_WITH -> {
                w.u8(((TxnKind) args[0]).wire());
                w.varint((Long) args[1]);
                putRequest(w, (Request) args[2]);
            }
            case BATCH -> {
                List<Batch.Item> items = (List<Batch.Item>) args[0];
                w.varint(items.size());
                for (Batch.Item item : items) {
                    putRequest(w, item.statement());
                    if (item.expect() == null) {
                        w.u8(0);
                    } else {
                        w.u8(1);
                        w.varint(item.expect());
                    }
                }
            }
            case EXPLAIN -> putRequest(w, (Request) args[0]);
            case SHARD -> putShard(w, args);
            default -> throw new IllegalArgumentException("no request has the tag " + req.kind);
        }
    }

    /** Reads the payload of one frame from the server. */
    static Response decodeResponse(byte[] frame, boolean exact) {
        Reader r = new Reader(frame, exact);
        int tag = r.u8();
        Response response;
        switch (tag) {
            case R_OK -> response = new Response(R_OK, null, false);
            case R_HELLO -> {
                long version = r.u32();
                response = new Response(R_HELLO, new Object[] {version, r.text()}, false);
            }
            case R_ROWS -> {
                boolean more = r.flag();
                List<String> columns = r.texts();
                long affected = r.varint();
                Long total = r.flag() ? (Long) r.varint() : null;
                long n = r.varintBits();
                int width = columns.size();
                // A row of no columns takes no bytes, so its count cannot be
                // checked against the frame.
                if (n < 0 || (width == 0 ? n > 1_000_000 : n > r.remaining())) {
                    throw new ProtocolError(width == 0 ? "too many empty rows" : "count exceeds the message");
                }
                List<List<Object>> rows = new ArrayList<>((int) Math.min(n, RESERVE));
                for (long i = 0; i < n; i++) {
                    List<Object> row = new ArrayList<>(Math.min(width, RESERVE));
                    for (int c = 0; c < width; c++) {
                        row.add(getValue(r));
                    }
                    rows.add(row);
                }
                response = new Response(R_ROWS, new Response.RowSet(columns, rows, affected, total), more);
            }
            case R_TABLES -> response = new Response(R_TABLES, List.copyOf(getList(r, Codec::getTable)), false);
            case R_FLAG -> response = new Response(R_FLAG, r.flag(), false);
            case R_TIME -> response = new Response(R_TIME, r.zigzag(), false);
            case R_NAMES -> response = new Response(R_NAMES, r.texts(), false);
            case R_TEXT -> response = new Response(R_TEXT, r.text(), false);
            case R_CHUNK -> response = new Response(R_CHUNK, r.blob(), false);
            case R_ERROR -> {
                ErrorCode code = ErrorCode.fromWire(r.u8());
                String message = r.text();
                String constraint = r.optText();
                response = new Response(R_ERROR, new DbException(code, message, constraint, r.optText()), false);
            }
            default -> throw new ProtocolError("unknown response");
        }
        r.finish();
        return response;
    }
}
