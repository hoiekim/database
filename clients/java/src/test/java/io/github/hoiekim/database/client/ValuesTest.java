package io.github.hoiekim.database.client;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.math.BigDecimal;
import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.OptionalLong;
import java.util.Set;
import java.util.UUID;
import org.junit.jupiter.api.Test;

/**
 * How Java values stand for the database's, and the client's own parts that
 * need no server: URLs and rows.
 */
class ValuesTest {
    static byte[] encode(Object value) {
        Codec.Writer w = new Codec.Writer();
        Codec.putValue(w, value);
        return w.toByteArray();
    }

    static Object decode(byte[] data, boolean exact) {
        Codec.Reader r = new Codec.Reader(data, exact);
        Object value = Codec.getValue(r);
        r.finish();
        return value;
    }

    static Object back(Object value) {
        return decode(encode(value), false);
    }

    @Test
    void eachJavaTypeHasOneKind() {
        Map<Integer, Object> tags = new LinkedHashMap<>();
        tags.put(Codec.TAG_TRUE, true);
        tags.put(Codec.TAG_FALSE, false);
        tags.put(Codec.TAG_INT, 7L);
        tags.put(Codec.TAG_FLOAT, 7.0);
        tags.put(Codec.TAG_DECIMAL, new BigDecimal("7"));
        tags.put(Codec.TAG_TEXT, "7");
        tags.put(Codec.TAG_BYTES, new byte[] {7});
        tags.put(Codec.TAG_UUID, new UUID(0, 7));
        tags.put(Codec.TAG_TIMESTAMP, Instant.parse("2026-01-01T00:00:00Z"));
        tags.put(Codec.TAG_DATE, LocalDate.of(2026, 1, 1));
        tags.put(Codec.TAG_JSON, Map.of("seven", 7));
        tags.put(Codec.TAG_LIST, List.of(7));
        for (Map.Entry<Integer, Object> e : tags.entrySet()) {
            assertEquals((int) e.getKey(), encode(e.getValue())[0], String.valueOf(e.getValue()));
        }
        assertEquals(Codec.TAG_NULL, encode(null)[0]);
        // The smaller integers, floats and other ways of naming a moment
        // are the same values.
        assertArrayEquals(encode(7L), encode(7));
        assertArrayEquals(encode(7L), encode((short) 7));
        assertArrayEquals(encode(7L), encode((byte) 7));
        assertArrayEquals(encode(7L), encode(BigInteger.valueOf(7)));
        assertArrayEquals(encode(7.0), encode(7.0f));
        Instant moment = Instant.parse("2026-03-05T10:20:30.123456Z");
        assertArrayEquals(encode(moment), encode(moment.atOffset(ZoneOffset.ofHours(9))));
        assertArrayEquals(encode(moment), encode(moment.atZone(java.time.ZoneId.of("Asia/Tokyo"))));
        assertEquals(Codec.TAG_JSON, encode(new Json(List.of(7)))[0]);
        assertEquals(Codec.TAG_JSON, encode(new Json("7"))[0]);
    }

    @Test
    void integersAre64Bit() {
        for (long n : new long[] {0, 1, -1, 63, 64, -64, -65, 1L << 53, Long.MAX_VALUE, Long.MIN_VALUE}) {
            assertEquals(n, back(n));
        }
        for (BigInteger n : new BigInteger[] {BigInteger.ONE.shiftLeft(63), BigInteger.ONE.shiftLeft(63).negate().subtract(BigInteger.ONE)}) {
            assertThrows(IllegalArgumentException.class, () -> encode(n));
        }
        assertArrayEquals(new byte[] {3, 0}, encode(0));
        assertArrayEquals(new byte[] {3, 1}, encode(-1));
        assertArrayEquals(new byte[] {3, 2}, encode(1));
    }

    @Test
    void decimalsAreExact() {
        for (String text : new String[] {"0", "-12345.67", "0.000001", "5.00", "123456789012345678.90",
                "170141183460469231731687303715884105727", "-0.000000000000000000000000000001"}) {
            assertEquals(text, ((BigDecimal) back(new BigDecimal(text))).toPlainString());
        }
        assertEquals("1000", ((BigDecimal) back(new BigDecimal("1E+3"))).toPlainString());
        assertEquals("0", ((BigDecimal) back(new BigDecimal("-0"))).toPlainString());
        for (String bad : new String[] {"1e-31", "170141183460469231731687303715884105728", "1E+39",
                "1234567890123456789012345678901234567890"}) {
            assertThrows(IllegalArgumentException.class, () -> encode(new BigDecimal(bad)), bad);
        }
        assertEquals(0, new BigDecimal("1E+38").compareTo((BigDecimal) back(new BigDecimal("1E+38"))));
        assertEquals(BigDecimal.ZERO, back(new BigDecimal("0E+100000000")));
        // A large exponent is refused before its power of ten is worked
        // out, which would take minutes: the test would not finish.
        for (String bad : new String[] {"1E+10000000", "1E+999999999"}) {
            assertThrows(IllegalArgumentException.class, () -> encode(new BigDecimal(bad)), bad);
        }
    }

    @Test
    void timestampsAreMicrosecondsInUtc() {
        OffsetDateTime tokyo = OffsetDateTime.of(2026, 3, 5, 19, 20, 30, 123_456_000, ZoneOffset.ofHours(9));
        assertEquals(1_772_706_030_123_456L, Codec.micros(tokyo.toInstant()));
        assertEquals(tokyo.toInstant(), back(tokyo));
        assertEquals(Instant.parse("1969-12-31T23:59:59.999999Z"), back(Instant.parse("1969-12-31T23:59:59.999999Z")));
        // A part finer than a microsecond is dropped, toward the earlier
        // microsecond, before 1970 as after.
        assertEquals(Instant.parse("2026-01-01T00:00:00.000001Z"), back(Instant.parse("2026-01-01T00:00:00.000001999Z")));
        assertEquals(Instant.parse("1969-12-31T23:59:59.999998Z"), back(Instant.parse("1969-12-31T23:59:59.999998001Z")));
        // Exact at the edges of what the database holds, and refused past them.
        for (long micros : new long[] {Long.MAX_VALUE, Long.MIN_VALUE, 0}) {
            assertEquals(micros, Codec.micros((Instant) back(Codec.instant(micros))));
        }
        assertThrows(IllegalArgumentException.class, () -> encode(Codec.instant(Long.MAX_VALUE).plusNanos(1000)));
        assertThrows(IllegalArgumentException.class, () -> encode(Codec.instant(Long.MIN_VALUE).minusNanos(1)));
        // A time with no zone names no moment.
        assertThrows(IllegalArgumentException.class, () -> encode(LocalDateTime.of(2026, 1, 1, 0, 0)));
    }

    @Test
    void datesAreDays() {
        assertEquals(20_517, LocalDate.of(2026, 3, 5).toEpochDay());
        assertEquals(LocalDate.of(1969, 12, 31), back(LocalDate.of(1969, 12, 31)));
        assertEquals(LocalDate.ofEpochDay(Integer.MAX_VALUE), back(LocalDate.ofEpochDay(Integer.MAX_VALUE)));
        assertEquals(LocalDate.ofEpochDay(Integer.MIN_VALUE), back(LocalDate.ofEpochDay(Integer.MIN_VALUE)));
        assertThrows(IllegalArgumentException.class, () -> encode(LocalDate.ofEpochDay(1L << 31)));
    }

    @Test
    void jsonIsWrittenCompactlyAndReadParsed() {
        Map<String, Object> doc = new LinkedHashMap<>();
        Map<String, Object> inner = new LinkedHashMap<>();
        inner.put("b", "c");
        doc.put("a", Arrays.asList(1, 2.5, null, inner));
        doc.put("é", "ü\n\"\\");
        byte[] bytes = encode(doc);
        assertEquals("{\"a\":[1,2.5,null,{\"b\":\"c\"}],\"é\":\"ü\\n\\\"\\\\\"}",
                new String(bytes, 2, bytes.length - 2, StandardCharsets.UTF_8));
        assertEquals(List.of(1L, "two"), back(new Json(List.of(1, "two"))));
        assertNull(back(new Json(null)));
        assertEquals(new Json("text"), decode(encode(new Json("text")), true));
        assertThrows(IllegalArgumentException.class, () -> encode(Map.of("x", Double.NaN)));
        // The server keeps JSON integers within 64 bits, signed or not, and
        // reads a larger one as a float: one is refused, not changed.
        BigInteger most = BigInteger.ONE.shiftLeft(64).subtract(BigInteger.ONE);
        Map<String, Object> edges = new LinkedHashMap<>();
        edges.put("a", List.of(most, Long.MIN_VALUE));
        edges.put("b", true);
        assertEquals(edges, back(edges));
        for (Object bad : new Object[] {Map.of("big", most.add(BigInteger.ONE)),
                Map.of("a", List.of(1, Map.of("b", BigInteger.valueOf(Long.MIN_VALUE).subtract(BigInteger.ONE)))),
                new Json(List.of(BigInteger.ONE.shiftLeft(70))), new Json(BigInteger.ONE.shiftLeft(70))}) {
            assertThrows(IllegalArgumentException.class, () -> encode(bad));
        }
        assertEquals(Map.of("big", Math.pow(2, 70)), back(Map.of("big", Math.pow(2, 70))));
        List<Object> looped = new ArrayList<>();
        looped.add(looped);
        assertThrows(IllegalArgumentException.class, () -> encode(new Json(looped)));
        // As deep as the server allows, and no deeper.
        Object deep = 1L;
        for (int i = 0; i < Json.MAX_NESTING; i++) {
            deep = List.of(deep);
        }
        assertEquals(deep, back(new Json(deep)));
        Object deeper = List.of(deep);
        assertThrows(IllegalArgumentException.class, () -> encode(new Json(deeper)));
        // Half a surrogate pair has no UTF-8 form.
        for (Object bad : new Object[] {"a\ud800b", new Json("\udc00"), Map.of("\ud800", 1)}) {
            assertThrows(IllegalArgumentException.class, () -> encode(bad));
        }
    }

    @Test
    void jsonThatHasNoValueIsRefusedAndReadOffTheWireIsAProtocolError() {
        // A number too large for a double, half of a surrogate pair, and
        // digits of another script in an escape.
        for (String bad : new String[] {"1e400", "[-1e400]", "\"\\uD800\"", "{\"\\udc00\":1}", "\"a\\uD83Db\"",
                "\"\\u\u0660\u0660\u0664\u0661\"", "\"\\u\uFF10\uFF10\uFF14\uFF11\""}) {
            assertThrows(IllegalArgumentException.class, () -> Json.parse(bad), bad);
            Codec.Writer w = new Codec.Writer();
            w.u8(Codec.TAG_JSON);
            w.text(bad);
            assertThrows(ProtocolError.class, () -> decode(w.toByteArray(), true), bad);
        }
        assertEquals("\ud83d\ude00", Json.parse("\"\\uD83D\\uDE00\"").value());
        assertEquals("A", Json.parse("\"\\u0041\"").value());
        assertEquals(1e308, Json.parse("1e308").value());
        assertEquals(0.0, Json.parse("1e-400").value());
    }

    /** The bytes this thread allocates while {@code work} runs. */
    private static long allocatedBy(Runnable work) {
        com.sun.management.ThreadMXBean threads =
                (com.sun.management.ThreadMXBean) java.lang.management.ManagementFactory.getThreadMXBean();
        long before = threads.getCurrentThreadAllocatedBytes();
        work.run();
        return threads.getCurrentThreadAllocatedBytes() - before;
    }

    @Test
    void aCountFromTheWireMakesRoomForNoMoreThanItFinds() {
        // Sixteen million elements claimed, and the frame long enough for
        // that count to pass, but the first is no value: room for them all
        // would be 64 MiB or more before it is read.
        int n = 16 << 20;
        byte[] filler = new byte[n];
        Arrays.fill(filler, (byte) 0xFF);
        Codec.Writer list = new Codec.Writer();
        list.u8(Codec.TAG_LIST);
        list.varint(n);
        list.raw(filler);
        byte[] listBytes = list.toByteArray();
        Codec.Writer rows = new Codec.Writer();
        rows.u8(Codec.R_ROWS);
        rows.flag(false);
        rows.texts(List.of("a"));
        rows.varint(0);
        rows.flag(false);
        rows.varintBits(n);
        rows.raw(filler);
        byte[] rowsBytes = rows.toByteArray();
        Codec.Writer names = new Codec.Writer();
        names.u8(Codec.R_NAMES);
        names.varint(n);
        names.raw(filler);
        byte[] namesBytes = names.toByteArray();
        for (Runnable read : new Runnable[] {
            () -> assertThrows(ProtocolError.class, () -> decode(listBytes, false)),
            () -> assertThrows(ProtocolError.class, () -> Codec.decodeResponse(rowsBytes, false)),
            () -> assertThrows(ProtocolError.class, () -> Codec.decodeResponse(namesBytes, false)),
        }) {
            long allocated = allocatedBy(read);
            assertTrue(allocated < 4 << 20, allocated + " bytes allocated");
        }
    }

    @Test
    void whatHasNoKindIsRefused() {
        for (Object bad : new Object[] {new Object(), Set.of(1, 2), LocalTime.of(1, 2), Duration.ofDays(1), Optional.of(1)}) {
            assertThrows(IllegalArgumentException.class, () -> encode(bad), String.valueOf(bad));
        }
    }

    @Test
    void readsAUrl() {
        Config c = Config.fromUrl("database://shop:s3cr%40t@db:6000?pool=3&statement_timeout=1.5&name=shop-1");
        assertEquals(List.of("db", 6000, "shop", "s3cr@t"), List.of(c.host(), c.port(), c.database(), c.password()));
        assertEquals(List.of(3, Duration.ofMillis(1500), "shop-1"), List.of(c.poolSize(), c.statementTimeout(), c.name()));
        c = Config.fromUrl("database://anything:pw@localhost/blog");
        assertEquals(List.of(5454, "blog"), List.of(c.port(), c.database()));
        Config admin = Config.fromUrl("database://adminpw@localhost");
        assertEquals(List.of("", "adminpw"), List.of(admin.database(), admin.password()));
        c = Config.fromUrl("database://d:a%3Ab%40c@h?connect_timeout=2&lock_wait=0.25");
        assertEquals(List.of("a:b@c", Duration.ofSeconds(2), Duration.ofMillis(250)),
                List.of(c.password(), c.connectTimeout(), c.lockWait()));
        assertNull(c.tls());
        assertNull(Config.fromUrl("database://shop:pw@db?tls=off").tls());
        assertEquals(Tls.system(), Config.fromUrl("database://shop:pw@db?tls=on").tls());
        assertEquals(Tls.authority("/etc/database/ca.pem").name("db.example.com"),
                Config.fromUrl("database://shop:pw@10.0.0.5?tls_ca=%2Fetc%2Fdatabase%2Fca.pem&tls_name=db.example.com").tls());
        assertEquals(Tls.system().name("db.example.com"), Config.fromUrl("database://shop:pw@db?tls_name=db.example.com&tls=on").tls());
        assertNull(c.role());
        // A role is a setting, and the password before the host is then the role's.
        Config role = Config.fromUrl("database://shop:rolepw@db?role=reader");
        assertEquals(List.of("shop", "reader", "rolepw"), List.of(role.database(), role.role(), role.password()));
        assertEquals("night reader", Config.fromUrl("database://rolepw@db/shop?role=night%20reader").role());
        for (String bad : new String[] {
            "database://a:b@h/d?statement_timeout=-1",
            "database://a:b@h/d?lock_wait=NaN",
            "database://a:b@h/d?connect_timeout=1e400",
            "database://a:b@h/d?connect_timeout=18446744073709551616",
            "postgres://a:b@h/d",
            "database://nohost",
            "database://a:b@:1/d",
            "database://a:b@h:x/d",
            "database://a:b@h:65536/d",
            "database://a:b@h/d?pool=0",
            "database://a:b@h/d?what=1",
            "database://a:%zz@h/d",
            "database://a:%ff@h/d",
            "database://a:b@h/d?name",
            "database://a:b@h/d?tls=yes",
            "database://a:b@h/d?tls=",
            "database://a:b@h/d?tls=off&tls_ca=ca.pem",
            "database://a:b@h/d?tls_name=db&tls=off",
            "database://a:b@h/d?tls_ca=",
            "database://a:b@h/d?tls_name=",
            "database://a:b@h/d?tls_cert=server.pem&tls_ca=ca.pem",
            "database://a:b@h/d?role=",
            "database://a:b@h/d?role",
            // A role is a role of a database, and this URL names none.
            "database://adminpw@h?role=reader",
        }) {
            DbException e = assertThrows(DbException.class, () -> Config.fromUrl(bad), bad);
            assertEquals(ErrorCode.INVALID_REQUEST, e.code(), bad);
        }
    }

    @Test
    void rowsAndTheirColumns() {
        Rows rows = new Rows(new Response.RowSet(List.of("id", "name"),
                List.of(List.of(1L, "ann"), List.of(2L, "bob")), 2, 10L));
        assertEquals(List.of(2, 2L, OptionalLong.of(10), List.of("id", "name")),
                List.of(rows.size(), rows.affected(), rows.total(), rows.columns()));
        Row first = rows.get(0);
        assertEquals(List.of(1L, "ann", "ann", 0), List.of(first.get("id"), first.get(1), first.getOr("name", 0), first.getOr("nothing", 0)));
        assertEquals(Map.of("id", 1L, "name", "ann"), first.asMap());
        assertEquals(List.of(1L, "ann"), first.values());
        assertEquals(1L, first.getLong("id"));
        assertEquals("ann", first.getString("name"));
        assertThrows(IllegalArgumentException.class, () -> first.get("nothing"));
        assertThrows(ClassCastException.class, () -> first.getLong("name"));
        assertEquals(List.of(1L, 2L), rows.column());
        assertEquals(List.of("ann", "bob"), rows.column("name"));
        assertEquals(Map.of("id", 2L, "name", "bob"), rows.maps().get(1));
        assertEquals(Optional.of(first), rows.first());
        assertEquals(Optional.of(first), rows.opt());
        DbException several = assertThrows(DbException.class, rows::one);
        assertEquals(ErrorCode.INVALID_REQUEST, several.code());
        Rows empty = new Rows(new Response.RowSet(List.of(), List.of(), 0, null));
        assertTrue(empty.opt().isEmpty());
        assertFalse(empty.total().isPresent());
        DbException none = assertThrows(DbException.class, empty::one);
        assertEquals(ErrorCode.NOT_FOUND, none.code());
    }

    @Test
    void anErrorCodeThisVersionDoesNotKnowIsInternal() {
        assertEquals(ErrorCode.INTERNAL, ErrorCode.fromWire(200));
        assertEquals(ErrorCode.INTERNAL, ErrorCode.fromWire(0));
        assertEquals(ErrorCode.CONFLICT, ErrorCode.fromWire(22));
        assertEquals(ErrorCode.WRONG_SHARD, ErrorCode.fromWire(25));
        assertEquals(ErrorCode.SEVERAL_SHARDS, ErrorCode.fromWire(26));
    }

    @Test
    void anErrorShowsTheConstraintItBroke() {
        DbException e = new DbException(ErrorCode.UNIQUE_VIOLATION, "duplicate key", "users_name_key", "users");
        assertEquals("duplicate key (users_name_key)", e.getMessage());
        assertEquals("duplicate key", e.message());
        assertTrue(e.isUniqueViolation());
        assertTrue(e.violates("users_name_key"));
        assertFalse(e.violates("users_pkey"));
    }
}
