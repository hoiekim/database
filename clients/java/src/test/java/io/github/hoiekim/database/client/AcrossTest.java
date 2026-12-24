package io.github.hoiekim.database.client;

import static io.github.hoiekim.database.client.ConnTest.error;
import static io.github.hoiekim.database.client.ConnTest.frames;
import static io.github.hoiekim.database.client.ConnTest.ok;
import static io.github.hoiekim.database.client.ConnTest.rows;
import static io.github.hoiekim.database.client.ShardsTest.IN_ONE;
import static io.github.hoiekim.database.client.ShardsTest.IN_TWO;
import static io.github.hoiekim.database.client.ShardsTest.ITEMS;
import static io.github.hoiekim.database.client.ShardsTest.ORDERS;
import static io.github.hoiekim.database.client.ShardsTest.SHOP_MAP;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.hoiekim.database.client.NewRequestsTest.Recorder;
import io.github.hoiekim.database.client.NewRequestsTest.Sent;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Function;
import java.util.function.Predicate;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.function.Executable;

/**
 * A transaction of a sharded database, on its shards, against a transport
 * played as the database {@code shop} and its shards.
 */
class AcrossTest {
    /** The time a played shard begins a transaction at when it is given none. */
    static final long BEGUN_AT = 1_700_000_000_000_000L;
    static final String AT = "at " + BEGUN_AT;

    /** The ticket a played shard seals its part with: 16 bytes, each its number. */
    static byte[] ticket(int shard) {
        byte[] ticket = new byte[16];
        Arrays.fill(ticket, (byte) shard);
        return ticket;
    }

    static final Map<Integer, String> ASKED = Map.ofEntries(Map.entry(Codec.BEGIN, "begin"), Map.entry(Codec.COMMIT, "commit"),
            Map.entry(Codec.ROLLBACK, "rollback"), Map.entry(Codec.SAVEPOINT, "savepoint"), Map.entry(Codec.ROLLBACK_TO, "rollback_to"),
            Map.entry(Codec.RELEASE, "release"), Map.entry(Codec.QUERY, "query"), Map.entry(Codec.INSERT, "insert"),
            Map.entry(Codec.UPDATE, "update"), Map.entry(Codec.DELETE, "delete"), Map.entry(Codec.DESCRIBE, "describe"),
            Map.entry(Codec.PREPARED, "prepared"), Map.entry(Codec.BEGIN_WITH, "begin_with"), Map.entry(Codec.BATCH, "batch"));
    static final Map<Integer, String> SHARD_ASKED = Map.of(Codec.SHARD_MAP, "shard map", Codec.SHARD_BEGIN, "shard begin",
            Codec.SHARD_SEAL, "shard seal", Codec.SHARD_COMMIT, "shard commit", Codec.SHARD_BEGIN_WITH, "shard begin_with");

    /**
     * The played servers: each request after the greeting is noted in
     * {@code log} as "{@code <database> <request>}", with what a
     * transaction's requests carry: "shard begin at <time>", "shard commit
     * <shard>:<ticket's first byte>,...", the kind of a begin and a
     * savepoint's name. A request named in {@code errors} as "{@code
     * <database> <request>}" is answered with that error.
     */
    static final class Played {
        final List<String> log = new ArrayList<>();
        final Map<String, ErrorCode> errors = new HashMap<>();
        /** The requests whose connection is lost in place of an answer, as a server that lets the database go closes it: once each. */
        final java.util.Set<String> closing = new java.util.HashSet<>();

        synchronized List<String> noted() {
            List<String> noted = new ArrayList<>(log);
            log.clear();
            return noted;
        }

        synchronized byte[] answer(Sent request) {
            Codec.Reader r = new Codec.Reader(request.payload(), false);
            r.varintBits();
            int tag = r.u8();
            String asked = tag == Codec.SHARD ? SHARD_ASKED.get(r.u8()) : ASKED.get(tag);
            StringBuilder noted = new StringBuilder(request.database() + " " + asked);
            switch (asked) {
                case "shard begin", "shard begin_with" -> {
                    if (r.flag()) {
                        noted.append(" at ").append(r.zigzag());
                    }
                }
                case "shard commit" -> {
                    List<String> parts = new ArrayList<>();
                    for (long n = r.varint(); n > 0; n--) {
                        parts.add(r.varint() + ":" + r.blob()[0]);
                    }
                    noted.append(" ").append(String.join(",", parts));
                }
                case "begin", "begin_with" -> noted.append(" ").append(List.of("read", "exclusive", "optimistic").get(r.u8()));
                case "savepoint", "rollback_to", "release" -> noted.append(" ").append(r.text());
                default -> {}
            }
            // Begun with a statement: the statement, as it would be alone.
            String within = null;
            if (asked.equals("begin_with") || (asked.equals("shard begin_with") && r.flag())) {
                if (asked.equals("begin_with")) {
                    r.varint();
                }
                within = ASKED.get(r.u8());
                noted.append(" ").append(within);
            }
            log.add(noted.toString());
            if (closing.remove(request.database() + " " + asked)) {
                return null;
            }
            ErrorCode code = errors.get(request.database() + " " + asked);
            if (code == null && within != null) {
                code = errors.get(request.database() + " " + within);
            }
            Codec.Writer w = new Codec.Writer();
            if (code != null) {
                return frames(error(code));
            }
            switch (asked) {
                case "shard map" -> {
                    w.u8(Codec.R_TEXT);
                    w.text(SHOP_MAP);
                    return frames(w);
                }
                case "describe" -> {
                    w.u8(Codec.R_TABLES);
                    w.varint(2);
                    Codec.putTable(w, ORDERS.spec());
                    Codec.putTable(w, ITEMS.spec());
                    return frames(w);
                }
                case "shard begin" -> {
                    w.u8(Codec.R_TIME);
                    w.zigzag(BEGUN_AT);
                    return frames(w);
                }
                case "shard seal" -> {
                    w.u8(Codec.R_CHUNK);
                    w.blob(ticket(request.database().charAt(request.database().length() - 1) - '0'));
                    return frames(w);
                }
                case "query", "insert", "update", "delete", "prepared", "begin_with" -> {
                    return frames(rows(false));
                }
                case "shard begin_with" -> {
                    // The time and the shard's ticket, then the statement's answer.
                    w.u8(Codec.R_TIME);
                    w.zigzag(BEGUN_AT);
                    Codec.Writer t = new Codec.Writer();
                    t.u8(Codec.R_CHUNK);
                    t.blob(ticket(request.database().charAt(request.database().length() - 1) - '0'));
                    return within == null ? frames(w, t) : frames(w, t, rows(false));
                }
                default -> {
                    return frames(ok());
                }
            }
        }

        synchronized void fail(String request, ErrorCode code) {
            errors.put(request, code);
        }

        synchronized void clear() {
            errors.clear();
        }

        Client client(int optimisticRuns) {
            return Client.connect(new Config("", 0).withDatabase("shop").withPoolSize(1).withOptimisticRuns(optimisticRuns),
                    () -> new Recorder(new ArrayList<>(), this::answer, "shop (sharded)"));
        }
    }

    static Query key(int customer) {
        return Query.table("orders").key(List.of(customer, 1));
    }

    static void refused(ErrorCode code, Executable work, String says) {
        DbException e = assertThrows(DbException.class, work);
        assertEquals(code, e.code(), e.getMessage());
        assertTrue(e.getMessage().contains(says), e.getMessage());
    }

    @Test
    void aTransactionBeginsOnEachShardItComesToAndCommitsOnOneThereAndOnSeveralThroughTheDatabase() {
        Played s = new Played();
        try (Client db = s.client(2)) {
            s.noted();
            // Begun, it has been sent nowhere.
            Transaction tx = db.beginOptimistic();
            assertEquals(List.of(), s.noted());
            // Its first statement begins it on its shard, in the same round
            // trip, with no time: the one that shard answers is the
            // transaction's clock. Each further shard is begun at that time,
            // and given the savepoints that stand, oldest first, before
            // anything else: then it is begun on its own.
            tx.query(key(IN_TWO));
            tx.savepoint("a");
            tx.savepoint("b");
            tx.release("b");
            tx.savepoint("c");
            tx.update(Update.table("orders").key(List.of(IN_ONE, 1)).set("n", 4));
            // What any shard answers goes to one it is on already.
            tx.query(Query.table("items").key(List.of(3)));
            tx.rollbackTo("a");
            tx.insert(Insert.into("orders").set("customer", IN_TWO).set("n", 2));
            assertTrue(tx.spansShards());
            // Each seals its part, and the database commits the parts by their tickets.
            tx.commit();
            assertEquals(List.of("shop shard map", "shop describe", "shop--2 shard begin_with query", "shop--2 savepoint a",
                    "shop--2 savepoint b", "shop--2 release b", "shop--2 savepoint c", "shop--1 shard begin_with " + AT, "shop--1 savepoint a",
                    "shop--1 savepoint c", "shop--1 update", "shop--2 query", "shop--2 rollback_to a", "shop--1 rollback_to a",
                    "shop--2 insert", "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"), s.noted());
            // On one shard it is that shard's transaction, and commits there.
            db.transaction(t -> t.query(key(IN_TWO)));
            assertEquals(List.of("shop--2 shard begin_with query", "shop--2 commit"), s.noted());
            // A transaction that sent nothing has nothing to end.
            db.beginOptimistic().commit();
            assertEquals(List.of(), s.noted());
            // Rolled back, on each shard; a later shard is begun with its
            // first statement at the first shard's time.
            Transaction rolled = db.beginOptimistic();
            rolled.query(key(IN_TWO));
            rolled.query(key(IN_ONE));
            rolled.rollback();
            assertEquals(List.of("shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query", "shop--2 rollback",
                    "shop--1 rollback"), s.noted());
            refused(ErrorCode.TRANSACTION_ABORTED, () -> rolled.query(key(IN_TWO)), "");
            // A reading transaction is begun with Begin on each shard, and
            // committed on each.
            tx = db.beginRead();
            tx.query(key(IN_TWO));
            tx.query(key(IN_ONE));
            tx.commit();
            assertEquals(List.of("shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 commit",
                    "shop--1 commit"), s.noted());

            // The database's answer to the commit is the transaction's.
            s.fail("shop shard commit", ErrorCode.CONFLICT);
            Transaction conflicting = db.beginOptimistic();
            conflicting.query(key(IN_TWO));
            conflicting.query(key(IN_ONE));
            refused(ErrorCode.CONFLICT, conflicting::commit, "");
            assertTrue(conflicting.isConflicted());
            s.clear();
            List<String> log = s.noted();
            assertEquals(List.of("shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"), log.subList(2, log.size()));
            // A shard that cannot seal its part: the seals and the commit go
            // at once, the one that could not seal is rolled back, and the
            // seal's error is the transaction's, whatever the database
            // answered.
            ShardMap map = ShardsTest.shop();
            int third = 3;
            while (List.of(1, 2).contains(map.shardOf(ShardsTest.key((long) third)))) {
                third++;
            }
            s.fail("shop--1 shard seal", ErrorCode.TRANSACTION_ABORTED);
            Transaction sealing = db.beginOptimistic();
            sealing.query(key(IN_TWO));
            sealing.query(key(IN_ONE));
            sealing.query(key(third));
            refused(ErrorCode.TRANSACTION_ABORTED, sealing::commit, "");
            s.clear();
            log = s.noted();
            int last = map.shardOf(ShardsTest.key((long) third));
            assertEquals(List.of("shop--2 shard seal", "shop--1 shard seal", "shop--" + last + " shard seal", "shop shard commit 2:2,1:1," + last + ":" + last,
                    "shop--1 rollback"), log.subList(3, log.size()));
        }
    }

    @Test
    void aTransactionRefusesWhatItCannotRunOnItsShardsAndAfterAFailedStatementOnlyEnds() {
        Played s = new Played();
        try (Client db = s.client(2)) {
            s.noted();
            // The only writer of one shard is not the only writer of two: the
            // second is refused before it is sent anything, and the
            // transaction can then only end, with nothing of it taking effect.
            Transaction alone = db.begin();
            alone.query(key(IN_TWO));
            refused(ErrorCode.SEVERAL_SHARDS, () -> alone.query(key(IN_ONE)), "one shard");
            refused(ErrorCode.TRANSACTION_ABORTED, () -> alone.query(key(IN_TWO)), "");
            refused(ErrorCode.TRANSACTION_ABORTED, alone::commit, "");
            assertEquals(List.of("shop shard map", "shop describe", "shop--2 begin_with exclusive query", "shop--2 rollback"), s.noted());

            // A statement that names no one shard is refused before any shard
            // hears of it, and the transaction can then only be rolled back,
            // or back to a savepoint made before.
            Transaction tx = db.beginOptimistic();
            tx.query(key(IN_TWO));
            tx.savepoint("s");
            refused(ErrorCode.INVALID_REQUEST, () -> tx.query(Query.table("orders").planned()), "names the shard key");
            refused(ErrorCode.TRANSACTION_ABORTED, () -> tx.query(key(IN_TWO)), "");
            refused(ErrorCode.TRANSACTION_ABORTED, () -> tx.savepoint("t"), "");
            tx.rollbackTo("s");
            tx.query(key(IN_ONE));
            refused(ErrorCode.INVALID_REQUEST, () -> tx.createTable(new TableDef("t").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id"))),
                    "outside a transaction");
            refused(ErrorCode.TRANSACTION_ABORTED, tx::commit, "");
            assertEquals(List.of("shop--2 shard begin_with query", "shop--2 savepoint s", "shop--2 rollback_to s",
                    "shop--1 shard begin_with " + AT, "shop--1 savepoint s", "shop--1 query", "shop--2 rollback", "shop--1 rollback"), s.noted());
            // A statement a shard refuses does the same; in a transaction that
            // only reads, it leaves it reading.
            s.fail("shop--2 update", ErrorCode.UNIQUE_VIOLATION);
            Transaction writing = db.beginOptimistic();
            refused(ErrorCode.UNIQUE_VIOLATION, () -> writing.update(Update.table("orders").key(List.of(IN_TWO, 1)).set("n", 1)), "");
            refused(ErrorCode.TRANSACTION_ABORTED, writing::commit, "");
            Transaction reading = db.beginRead();
            refused(ErrorCode.UNIQUE_VIOLATION, () -> reading.update(Update.table("orders").key(List.of(IN_TWO, 1)).set("n", 1)), "");
            reading.query(key(IN_TWO));
            reading.commit();
            s.clear();
            assertEquals(List.of("shop--2 shard begin_with update", "shop--2 rollback", "shop--2 begin read", "shop--2 update",
                    "shop--2 query", "shop--2 commit"), s.noted());

            // A shard whose connection kept in the pool was closed by its
            // server (it was let go there, as a move does): the transaction is
            // begun there again on a new connection, and goes on.
            Transaction before = db.beginOptimistic();
            before.query(key(IN_ONE));
            before.rollback();
            s.noted();
            synchronized (s) {
                s.closing.add("shop--1 shard begin_with");
            }
            Transaction again = db.beginOptimistic();
            again.query(key(IN_ONE));
            again.commit();
            assertEquals(List.of("shop--1 shard begin_with query", "shop--1 shard begin_with query", "shop--1 commit"), s.noted());
            // So does one begun on its own, where a savepoint stands.
            synchronized (s) {
                s.closing.add("shop--1 shard begin_with");
            }
            Transaction saved = db.beginOptimistic();
            saved.savepoint("s");
            saved.query(key(IN_ONE));
            saved.commit();
            assertEquals(List.of("shop--1 shard begin_with", "shop--1 shard begin_with", "shop--1 savepoint s", "shop--1 query", "shop--1 commit"), s.noted());

            // A shard that says the map is old: the map is read again, and the
            // transaction conflicts, to be run again by the map as it is now.
            s.fail("shop--1 query", ErrorCode.WRONG_SHARD);
            Transaction moved = db.beginOptimistic();
            moved.query(key(IN_TWO));
            refused(ErrorCode.CONFLICT, () -> moved.query(key(IN_ONE)), "");
            assertTrue(moved.isConflicted());
            moved.rollback();
            s.clear();
            assertEquals(List.of("shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query", "shop shard map",
                    "shop describe", "shop--2 rollback", "shop--1 rollback"), s.noted());
        }
    }

    @Test
    void transactionRunsOneAcrossShardsAgainWhileItConflictsUpTo24RunsAndOneRefusedASecondShardBesideTheOthers() {
        Played s = new Played();
        s.fail("shop shard commit", ErrorCode.CONFLICT);
        int[] runs = {0};
        Function<Transaction, Object> across = tx -> {
            runs[0]++;
            tx.query(key(IN_TWO));
            return tx.query(key(IN_ONE));
        };
        Predicate<String> exclusive = line -> line.contains(" exclusive");
        try (Client db = s.client(2)) {
            // Every run conflicts at its commit. One that came to two shards
            // is never run as the only writer: 24 runs, each beside the others.
            refused(ErrorCode.CONFLICT, () -> db.transaction(across), "");
            List<String> log = s.noted();
            assertEquals(List.of(24, 0L, 24L), List.of(runs[0], log.stream().filter(exclusive).count(),
                    log.stream().filter("shop shard commit 2:2,1:1"::equals).count()));
            // One that conflicts and stays on one shard goes on to the write lock.
            s.fail("shop--2 commit", ErrorCode.CONFLICT);
            runs[0] = 0;
            db.transaction(tx -> {
                if (++runs[0] == 3) {
                    s.clear();
                }
                return tx.query(key(IN_TWO));
            });
            assertEquals(List.of(3, 1L), List.of(runs[0], s.noted().stream().filter(exclusive).count()));
        }
        // Begun as the only writer, it is refused the second shard and run
        // beside the others: then committed once the commits stop conflicting.
        s.fail("shop shard commit", ErrorCode.CONFLICT);
        try (Client writer = s.client(0)) {
            runs[0] = 0;
            writer.transaction(tx -> {
                if (runs[0] == 2) {
                    s.clear();
                }
                return across.apply(tx);
            });
            assertEquals(3, runs[0]);
            List<String> ends = s.noted().stream().filter(line -> line.matches(".*(begin|commit|rollback|seal).*")).toList();
            assertEquals(List.of("shop--2 begin_with exclusive query", "shop--2 rollback", "shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query",
                    "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1", "shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query",
                    "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"), ends);
        }
    }

    /** The requests of a transaction across shards are the document's bytes ("Requests of version 11, byte by byte"). */
    @Test
    void theRequestsOfATransactionAcrossShardsAreTheDocumentsBytes() {
        Function<Request, String> bytes = request -> {
            Codec.Writer w = new Codec.Writer();
            Codec.putRequest(w, request);
            return Describe.hex(w.toByteArray());
        };
        byte[] first = new byte[16];
        byte[] second = new byte[16];
        for (int i = 0; i < 16; i++) {
            first[i] = (byte) (i + 1);
            second[i] = (byte) (i + 17);
        }
        assertEquals("1706" + "00", bytes.apply(new Request(Codec.SHARD, Codec.SHARD_BEGIN, null)));
        assertEquals("170601" + "8080f2818389850" + "6", bytes.apply(new Request(Codec.SHARD, Codec.SHARD_BEGIN, BEGUN_AT)));
        assertEquals("1707", bytes.apply(new Request(Codec.SHARD, Codec.SHARD_SEAL)));
        assertEquals("170802" + "0010" + "0102030405060708090a0b0c0d0e0f10" + "0310" + "1112131415161718191a1b1c1d1e1f20",
                bytes.apply(new Request(Codec.SHARD, Codec.SHARD_COMMIT, List.of(new Object[] {0, first}, new Object[] {3, second}))));
        // "Requests of version 12, byte by byte": a shard begun with its
        // first statement, prepared as 7 and sent by its number alone.
        Request statement = new Request(Codec.PREPARED, 7L, null, List.of(1L));
        assertEquals("170d00" + "01" + "13070001" + "0302", bytes.apply(new Request(Codec.SHARD, Codec.SHARD_BEGIN_WITH, null, statement)));
        assertEquals("170d01" + "8080f2818389850" + "6" + "01" + "13070001" + "0302",
                bytes.apply(new Request(Codec.SHARD, Codec.SHARD_BEGIN_WITH, BEGUN_AT, statement)));
        assertEquals("170d0000", bytes.apply(new Request(Codec.SHARD, Codec.SHARD_BEGIN_WITH, null, null)));
    }
}
