package io.github.hoiekim.database.client;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.SocketTimeoutException;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Function;
import org.junit.jupiter.api.Test;

/**
 * Which connections the pool keeps, against a transport that answers what
 * each test tells it to, so that answers no server sends can be sent.
 */
class ConnTest {
    /** One connection: the greeting and pings are answered, and every other request as the test says. */
    static final class Scripted implements Transport {
        private final Function<Integer, byte[]> answer;
        boolean closed;

        Scripted(Function<Integer, byte[]> answer) {
            this.answer = answer;
        }

        @Override
        public byte[] call(byte[] frame, Duration timeout) throws IOException {
            Codec.Reader r = new Codec.Reader(java.util.Arrays.copyOfRange(frame, 4, frame.length), false);
            r.varintBits();
            int kind = r.u8();
            if (kind == Codec.HELLO) {
                Codec.Writer w = new Codec.Writer();
                w.u8(Codec.R_HELLO);
                w.u32(Codec.PROTOCOL_VERSION);
                w.text("scripted");
                return frames(w);
            }
            if (kind == Codec.PING) {
                return frames(ok());
            }
            if (kind == Codec.ADMIN) {
                kind = 100 + r.u8();
            }
            byte[] answered = answer.apply(kind);
            if (answered == null) {
                throw new SocketTimeoutException("no answer in time");
            }
            return answered;
        }

        @Override
        public void close() {
            closed = true;
        }
    }

    /** The connections opened, in order, and a client on them. */
    private final List<Scripted> opened = new ArrayList<>();

    private Client client(Function<Integer, byte[]> answer) {
        return Client.connect(new Config("", 0).withDatabase("shop"), () -> {
            Scripted t = new Scripted(answer);
            opened.add(t);
            return t;
        });
    }

    /** Each payload after its length, as a server writes them. */
    static byte[] frames(Codec.Writer... payloads) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        for (Codec.Writer w : payloads) {
            byte[] payload = w.toByteArray();
            for (int i = 0; i < 4; i++) {
                out.write(payload.length >>> (8 * i));
            }
            out.writeBytes(payload);
        }
        return out.toByteArray();
    }

    static Codec.Writer ok() {
        Codec.Writer w = new Codec.Writer();
        w.u8(Codec.R_OK);
        return w;
    }

    static Codec.Writer rows(boolean more) {
        Codec.Writer w = new Codec.Writer();
        w.u8(Codec.R_ROWS);
        w.flag(more);
        w.texts(List.of("id"));
        w.varint(0);
        w.flag(false);
        w.varintBits(0);
        return w;
    }

    static Codec.Writer error(ErrorCode code) {
        Codec.Writer w = new Codec.Writer();
        w.u8(Codec.R_ERROR);
        w.u8(code.wire());
        w.text("as the test says");
        w.optText(null);
        w.optText(null);
        return w;
    }

    @Test
    void aConnectionWhoseAnswerIsOutOfStepIsNotKept() {
        List<byte[]> answers = List.of(
                // An answer of another kind than the request's.
                frames(ok()),
                // A result cut short by an answer of another kind.
                frames(rows(true), ok()),
                // A result cut short by an error: more of it may follow.
                frames(rows(true), error(ErrorCode.TYPE_MISMATCH)));
        List<ErrorCode> codes = List.of(ErrorCode.CONNECTION, ErrorCode.CONNECTION, ErrorCode.TYPE_MISMATCH);
        for (int i = 0; i < answers.size(); i++) {
            byte[] answer = answers.get(i);
            opened.clear();
            try (Client db = client(kind -> answer)) {
                DbException e = assertThrows(DbException.class, () -> db.query(Query.table("items").planned()));
                assertEquals(codes.get(i), e.code(), "answer " + i);
                assertEquals(List.of(), db.pool.idle(), "answer " + i);
                assertTrue(opened.get(0).closed, "answer " + i);
            }
        }
        // An error in place of the whole result leaves the connection as it was.
        opened.clear();
        try (Client db = client(kind -> frames(error(ErrorCode.TYPE_MISMATCH)))) {
            assertEquals(ErrorCode.TYPE_MISMATCH, assertThrows(DbException.class, () -> db.query(Query.table("items").planned())).code());
            assertEquals(1, db.pool.idle().size());
        }
    }

    @Test
    void aDumpAnsweredUnavailableDoesNotKeepItsConnection() {
        try (Client db = client(kind -> frames(error(ErrorCode.UNAVAILABLE)))) {
            DbException e = assertThrows(DbException.class, () -> db.admin().dump(new ByteArrayOutputStream()));
            assertEquals(ErrorCode.UNAVAILABLE, e.code());
            assertEquals(List.of(), db.pool.idle());
            assertTrue(opened.get(0).closed);
        }
    }

    @Test
    void aTransportThatTimesOutIsClosedAtOnceInsideATransaction() {
        // BEGIN is answered; the query that follows is not answered in time.
        try (Client db = client(kind -> kind == Codec.BEGIN ? frames(ok()) : null)) {
            Transaction tx = db.begin();
            DbException e = assertThrows(DbException.class, () -> tx.query(Query.table("items").planned()));
            assertEquals(ErrorCode.CONNECTION, e.code());
            // The transaction still holds its lease, and its connection is
            // closed already: what it held is let go of now.
            assertTrue(opened.get(0).closed);
            assertThrows(DbException.class, tx::rollback);
        }
    }

    @Test
    void timesTooLongForADurationOrTooShortForANanosecondAreRead() {
        // 2^64 seconds and more are refused, as the other clients refuse them.
        for (String bad : new String[] {"1e9999999999", "18446744073709551616", "1e20"}) {
            DbException e = assertThrows(DbException.class,
                    () -> Config.fromUrl("database://a:b@h/d?statement_timeout=" + bad), bad);
            assertEquals(ErrorCode.INVALID_REQUEST, e.code(), bad);
        }
        // Less than that is the longest time a Duration holds.
        Duration longest = Duration.ofSeconds(Long.MAX_VALUE, 999_999_999);
        for (String far : new String[] {"9223372036854775807", "9223372036854775808", "18446744073709551615"}) {
            Config c = Config.fromUrl("database://a:b@h/d?statement_timeout=" + far + "&lock_wait=" + far);
            assertTrue(c.statementTimeout().compareTo(Duration.ofSeconds(Long.MAX_VALUE)) >= 0, far);
            assertTrue(c.statementTimeout().compareTo(longest) <= 0, far);
        }
        for (String none : new String[] {"1e-1000000000", "1e-9999999999", "0.00000000001"}) {
            assertEquals(Duration.ZERO, Config.fromUrl("database://a:b@h/d?connect_timeout=" + none).connectTimeout(), none);
        }
        assertEquals(Duration.ofNanos(1), Config.fromUrl("database://a:b@h/d?connect_timeout=1e-9").connectTimeout());
        // A connection made with the longest times does not overflow working
        // out how long to wait.
        Config far = new Config("", 0).withStatementTimeout(longest).withLockWait(longest).withConnectTimeout(longest);
        try (Client db = Client.connect(far, () -> new Scripted(kind -> frames(ok())))) {
            db.ping();
        }
    }

    /**
     * A client of one connection that begins serial transactions and
     * answers a rollback with {@code rollback}; the kinds of the requests it
     * is sent, and -1 for each serial transaction begun, go to {@code asked}.
     */
    private static Client serialClient(byte[] rollback, List<Integer> asked) {
        return Client.connect(new Config("", 0).withDatabase("shop").withPoolSize(1), () -> {
            Scripted scripted = new Scripted(kind -> {
                asked.add(kind);
                return kind == Codec.ROLLBACK ? rollback : frames(ok());
            });
            return new Transport() {
                @Override
                public byte[] call(byte[] frame, Duration timeout) throws IOException {
                    return scripted.call(frame, timeout);
                }

                @Override
                public byte[] beginSerial(Duration lockWait, Duration timeout) {
                    asked.add(-1);
                    return frames(ok());
                }

                @Override
                public void close() {
                    scripted.close();
                }
            };
        });
    }

    @Test
    void serialGivesTheRollbacksErrorNotWorksWhenTheRollbackAfterWorkFails() {
        // The rollback waits for what work read to reach the disk: if that
        // fails, the caller is told so, and not what work made of commits
        // that may never have been.
        List<Integer> asked = new ArrayList<>();
        try (Client db = serialClient(frames(error(ErrorCode.IO)), asked)) {
            DbException e = assertThrows(DbException.class, () -> db.serial(tx -> {
                throw new IllegalStateException("insufficient funds");
            }));
            assertEquals(ErrorCode.IO, e.code());
            assertEquals(List.of(-1, Codec.ROLLBACK), asked.subList(asked.size() - 2, asked.size()));
        }
        // Answered, the rollback leaves work's error the caller's.
        asked.clear();
        try (Client db = serialClient(frames(ok()), asked)) {
            IllegalStateException e = assertThrows(IllegalStateException.class, () -> db.serial(tx -> {
                throw new IllegalStateException("insufficient funds");
            }));
            assertEquals("insufficient funds", e.getMessage());
            assertEquals(List.of(-1, Codec.ROLLBACK), asked.subList(asked.size() - 2, asked.size()));
        }
    }
}
