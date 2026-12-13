package io.github.hoiekim.database.client;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.TableSpec;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TreeMap;
import java.util.function.BiConsumer;
import java.util.function.Function;
import org.junit.jupiter.api.Test;

/**
 * The golden vectors: this client writes the bytes the server's own code
 * writes, and reads what it writes as the same messages.
 *
 * <p>{@code protocol/fixtures/vectors.json} is kept by a test of the Rust
 * crate ({@code protocol/tests/vectors.rs}). Every request in it is built
 * here from its description and must encode to the same bytes; every
 * response is decoded here from its bytes and must come out as described.
 */
class VectorsTest {
    private static final Map<String, Object> FIXTURES = Describe.load();
    private static final List<Map<String, Object>> VECTORS = Describe.vectors();

    @SuppressWarnings("unchecked")
    private static Map<String, Object> table(String name) {
        return (Map<String, Object>) ((Map<String, Object>) FIXTURES.get("tables")).get(name);
    }

    private static Map<String, Long> ours(Enum<?>[] members, Function<Enum<?>, Integer> wire, Function<String, String> rename) {
        Map<String, Long> out = new TreeMap<>();
        for (Enum<?> member : members) {
            out.put(rename.apply(member.name()), (long) wire.apply(member));
        }
        return out;
    }

    private static Map<String, Long> theirs(String name, Function<String, String> rename) {
        Map<String, Long> out = new TreeMap<>();
        table(name).forEach((k, v) -> out.put(rename.apply(k), (Long) v));
        return out;
    }

    private static String snake(String camel) {
        return camel.replaceAll("(?<!^)(?=[A-Z])", "_").toUpperCase(Locale.ROOT);
    }

    @Test
    void everyNameHasTheServersNumber() {
        Function<String, String> upper = s -> s.toUpperCase(Locale.ROOT);
        Function<String, String> same = s -> s;
        assertEquals(theirs("functions", upper), ours(Func.values(), f -> ((Func) f).wire(), same));
        assertEquals(theirs("comparisons", upper), ours(CmpOp.values(), f -> ((CmpOp) f).wire(), same));
        assertEquals(theirs("arithmetic", upper), ours(ArithOp.values(), f -> ((ArithOp) f).wire(), same));
        assertEquals(theirs("aggregates", upper), ours(AggFunc.values(), f -> ((AggFunc) f).wire(), same));
        assertEquals(theirs("subqueries", upper), ours(SubqueryKind.values(), f -> ((SubqueryKind) f).wire(), same));
        assertEquals(theirs("error_codes", VectorsTest::snake), ours(ErrorCode.values(), f -> ((ErrorCode) f).wire(), same));
    }

    @Test
    void theLimitsAreTheServers() {
        assertEquals((long) Codec.PROTOCOL_VERSION, FIXTURES.get("protocol_version"));
        assertEquals((long) Codec.MAX_FRAME, FIXTURES.get("max_frame"));
        assertEquals((long) Codec.MAX_DEPTH, FIXTURES.get("max_nesting"));
        assertEquals((long) Json.MAX_NESTING, FIXTURES.get("max_json_nesting"));
        assertEquals((long) Codec.MAX_SCALE, FIXTURES.get("max_decimal_scale"));
    }

    @Test
    void everyRequestEncodesToTheServersBytes() {
        int seen = 0;
        for (Map<String, Object> vector : VECTORS) {
            if (!vector.get("kind").equals("request")) {
                continue;
            }
            Request request = Describe.requestFrom(vector.get("message"));
            byte[] encoded = Codec.encodeRequest(request, Long.parseUnsignedLong((String) vector.get("timeout_ms")));
            assertEquals(vector.get("hex"), Describe.hex(encoded), (String) vector.get("name"));
            seen++;
        }
        assertTrue(seen > 50, "only " + seen + " requests");
    }

    /**
     * The statements and definitions inside requests, read back with this
     * client's own decoders (which the server's answers to {@code describe}
     * need) and written again.
     */
    @Test
    @SuppressWarnings("unchecked")
    void whatIsEncodedDecodesToTheSame() {
        Map<Integer, Function<Codec.Reader, Object>> readers = new HashMap<>();
        readers.put(Codec.QUERY, Codec::getQuery);
        readers.put(Codec.INSERT, Codec::getInsert);
        readers.put(Codec.UPDATE, Codec::getUpdate);
        readers.put(Codec.DELETE, Codec::getDelete);
        Map<Integer, BiConsumer<Codec.Writer, Object>> writers = new HashMap<>();
        writers.put(Codec.QUERY, (w, x) -> Codec.putQuery(w, (QuerySpec) x));
        writers.put(Codec.INSERT, (w, x) -> Codec.putInsert(w, (Ast.InsertSpec) x));
        writers.put(Codec.UPDATE, (w, x) -> Codec.putUpdate(w, (Ast.UpdateSpec) x));
        writers.put(Codec.DELETE, (w, x) -> Codec.putDelete(w, (Ast.DeleteSpec) x));
        int seen = 0;
        for (Map<String, Object> vector : VECTORS) {
            if (!vector.get("kind").equals("request")) {
                continue;
            }
            byte[] frame = Describe.hex((String) vector.get("hex"));
            Codec.Reader r = new Codec.Reader(frame, true);
            r.varintBits();
            int tag = r.u8();
            if (!readers.containsKey(tag)) {
                continue;
            }
            String name = (String) vector.get("name");
            int start = r.pos;
            Object decoded = readers.get(tag).apply(r);
            r.finish();
            Codec.Writer w = new Codec.Writer();
            writers.get(tag).accept(w, decoded);
            assertArrayEquals(Arrays.copyOfRange(frame, start, frame.length), w.toByteArray(), name);
            if (tag == Codec.QUERY) {
                assertEquals(((Map<String, Object>) vector.get("message")).get("query"), Describe.queryTo((QuerySpec) decoded), name);
            }
            seen++;
        }
        assertTrue(seen > 20, "only " + seen + " statements");
    }

    @Test
    void everyResponseDecodesToWhatItDescribes() {
        Map<Long, String> names = new HashMap<>();
        table("error_codes").forEach((k, v) -> names.put((Long) v, k));
        int seen = 0;
        for (Map<String, Object> vector : VECTORS) {
            if (!vector.get("kind").equals("response")) {
                continue;
            }
            Response response = Codec.decodeResponse(Describe.hex((String) vector.get("hex")), true);
            assertEquals(vector.get("message"), Describe.responseTo(response, names), (String) vector.get("name"));
            seen++;
        }
        assertTrue(seen > 30, "only " + seen + " responses");
    }

    @Test
    @SuppressWarnings("unchecked")
    void tablesSurviveARoundTrip() {
        int seen = 0;
        for (Map<String, Object> vector : VECTORS) {
            if (!vector.get("name").equals("response.tables")) {
                continue;
            }
            byte[] frame = Describe.hex((String) vector.get("hex"));
            List<TableSpec> tables = (List<TableSpec>) Codec.decodeResponse(frame, true).value;
            Codec.Writer w = new Codec.Writer();
            w.u8(Codec.R_TABLES);
            w.varint(tables.size());
            for (TableSpec t : tables) {
                Codec.putTable(w, t);
            }
            assertArrayEquals(frame, w.toByteArray());
            List<TableSpec> described = new ArrayList<>();
            for (Object t : (List<Object>) ((Map<String, Object>) vector.get("message")).get("tables")) {
                described.add(Describe.tableFrom(t));
            }
            assertEquals(described, tables);
            seen++;
        }
        assertEquals(1, seen);
    }

    @Test
    void aDamagedFrameIsAnErrorNeverACrash() {
        List<byte[]> frames = new ArrayList<>();
        for (Map<String, Object> vector : VECTORS) {
            if (!vector.get("kind").equals("response")) {
                continue;
            }
            byte[] frame = Describe.hex((String) vector.get("hex"));
            for (int cut = 0; cut < frame.length; cut++) {
                byte[] part = Arrays.copyOf(frame, cut);
                assertThrows(ProtocolError.class, () -> Codec.decodeResponse(part, false), vector.get("name") + " cut at " + cut);
            }
            byte[] longer = Arrays.copyOf(frame, frame.length + 1);
            assertThrows(ProtocolError.class, () -> Codec.decodeResponse(longer, false));
            if (frame.length > 20) {
                frames.add(frame);
            }
        }
        long state = 0x1234_5678_9ABC_DEF0L;
        for (int i = 0; i < 5_000; i++) {
            state ^= state << 13;
            state ^= state >>> 7;
            state ^= state << 17;
            byte[] bad = frames.get(i % frames.size()).clone();
            bad[(int) Long.remainderUnsigned(state, bad.length)] ^= (byte) (((state >>> 32) & 0xFF) | 1);
            try {
                Codec.decodeResponse(bad, false);
            } catch (ProtocolError e) {
                // Refused as malformed: what a damaged frame may be.
            }
        }
    }
}
