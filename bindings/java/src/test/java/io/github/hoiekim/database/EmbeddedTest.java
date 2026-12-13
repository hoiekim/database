package io.github.hoiekim.database;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.hoiekim.database.client.Client;
import io.github.hoiekim.database.client.ColumnDef;
import io.github.hoiekim.database.client.DbException;
import io.github.hoiekim.database.client.ErrorCode;
import io.github.hoiekim.database.client.Insert;
import io.github.hoiekim.database.client.LockGuard;
import io.github.hoiekim.database.client.Query;
import io.github.hoiekim.database.client.TableDef;
import io.github.hoiekim.database.client.Type;
import io.github.hoiekim.database.client.Update;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.lang.reflect.Field;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Optional;
import java.util.concurrent.TimeUnit;
import java.util.stream.Stream;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.function.Executable;

/**
 * What a directory held in this process does that a server does not: it is
 * opened and closed by the application, one process at a time, and a client
 * of it is the client of {@code io.github.hoiekim:database-client}. That the
 * client works on it, request by request, is the client's own suite, run in
 * {@code clients/java} with {@code DATABASE_TEST_EMBEDDED}.
 */
class EmbeddedTest {
    private Path dir;
    private Path path;

    @BeforeEach
    void directory() throws IOException {
        dir = Files.createTempDirectory("hoie-database-test-");
        path = dir.resolve("data");
    }

    @AfterEach
    void remove() throws IOException {
        try (Stream<Path> walk = Files.walk(dir)) {
            walk.sorted(Comparator.reverseOrder()).forEach(p -> p.toFile().delete());
        }
    }

    static TableDef accounts() {
        return new TableDef("accounts").column(new ColumnDef("id", Type.INT)).column(new ColumnDef("balance", Type.INT))
                .primaryKey(List.of("id"));
    }

    static List<Object> balances(Client db) {
        return db.query(Query.table("accounts")).column("balance");
    }

    static DbException code(ErrorCode expected, Executable call) {
        DbException caught = assertThrows(DbException.class, call);
        assertEquals(expected, caught.code(), caught.toString());
        return caught;
    }

    /**
     * Runs {@link Elsewhere} with {@code action} on the directory in a JVM of
     * its own, as this one is run: what it printed. It throws if that JVM
     * fails, with what it wrote to its standard error, or if it does not end
     * of itself within a minute.
     */
    String elsewhere(String action) throws IOException, InterruptedException {
        String java = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        String classPath = System.getProperty("surefire.test.class.path", System.getProperty("java.class.path"));
        List<String> command = new ArrayList<>(List.of(java, "-cp", classPath));
        for (String property : List.of("java.library.path", "hoie.database.library")) {
            String value = System.getProperty(property);
            if (value != null) {
                command.add("-D" + property + "=" + value);
            }
        }
        command.addAll(List.of(Elsewhere.class.getName(), action, path.toString()));
        File errors = dir.resolve("elsewhere.err").toFile();
        Process process = new ProcessBuilder(command).redirectError(errors).start();
        String printed = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
        if (!process.waitFor(60, TimeUnit.SECONDS)) {
            process.destroyForcibly();
            throw new IllegalStateException("the other JVM did not end within a minute");
        }
        if (process.exitValue() != 0) {
            throw new IllegalStateException(Files.readString(errors.toPath()));
        }
        return printed.strip();
    }

    @Test
    void aClientOfTheDirectoryIsTheClientOfTheClientPackageAndItsOwner() throws IOException {
        try (Embedded here = Embedded.open(path)) {
            Client db = here.database("shop");
            db.createTable(accounts());
            db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
            db.transaction(tx -> tx.update(Update.table("accounts").key(List.of(1)).set("balance", 11)));
            assertEquals(List.of(11L), balances(db));

            // Whoever holds the directory is its administrator, with no
            // password.
            Client admin = here.admin();
            code(ErrorCode.INVALID_REQUEST, () -> admin.admin().createDatabase("other", ""));
            admin.admin().createDatabase("other", "other-password");
            assertEquals(List.of("other", "shop"), admin.admin().listDatabases().stream().sorted().toList());
            admin.admin().dropDatabase("other");
            assertEquals(List.of("shop"), admin.admin().listDatabases());
            // A dump is a server's, streamed to a connection.
            DbException dump = code(ErrorCode.INVALID_REQUEST, () -> admin.admin().dump(new ByteArrayOutputStream()));
            assertTrue(dump.message().contains("database dump"), dump::message);
            // A name that cannot be a database's is refused as a server
            // refuses it.
            code(ErrorCode.INVALID_REQUEST, () -> here.database("no/such name"));
        }
    }

    @Test
    void whatWasCommittedIsThereWhenTheDirectoryIsOpenedAgain() throws Exception {
        Embedded here = Embedded.open(path);
        Client db = here.database("shop");
        db.createTable(accounts());
        db.insert(Insert.into("accounts").set("id", 1).set("balance", 10));
        here.close();

        // Opened again after a clean close, in this process. Then written to
        // by another that ends without closing, as a process that is killed
        // ends, and with its client idle: an idle client keeps no JVM alive.
        // The next opening replays the log.
        try (Embedded again = Embedded.open(path)) {
            assertEquals(List.of(10L), balances(again.database("shop")));
        }
        elsewhere("insert");
        try (Embedded again = Embedded.open(path)) {
            assertEquals(List.of(10L, 20L), balances(again.database("shop")));
        }
    }

    @Test
    void oneProcessHasTheDirectoryAtATime() throws Exception {
        Embedded here = Embedded.open(path);
        here.database("shop").close();
        IOException held = assertThrows(IOException.class, () -> Embedded.open(path));
        assertTrue(held.getMessage().contains("in use"), held::getMessage);
        IllegalStateException elsewhere = assertThrows(IllegalStateException.class, () -> elsewhere("open"));
        assertTrue(elsewhere.getMessage().contains("in use"), elsewhere::getMessage);
        here.close();
        assertEquals("shop", elsewhere("list"));
    }

    @Test
    void closingTheDirectoryEndsTheClientsMadeFromIt() throws IOException {
        Embedded here = Embedded.open(path);
        Client db = here.database("shop");
        db.ping();
        here.close();
        code(ErrorCode.UNAVAILABLE, db::ping);
        code(ErrorCode.UNAVAILABLE, () -> here.database("shop"));
        here.close();
    }

    @Test
    void aDatabaseThatWasDroppedIsGoneForThoseWhoHeldIt() throws IOException {
        try (Embedded here = Embedded.open(path)) {
            Client db = here.database("shop");
            db.createTable(accounts());
            here.admin().admin().dropDatabase("shop");
            code(ErrorCode.UNAVAILABLE, () -> db.query(Query.table("accounts")));
            // Asked for again, it is a new one.
            assertEquals(List.of(), here.database("shop").describe());
        }
    }

    @Test
    void aClientMadeWhileTheDirectoryClosesIsEndedWithIt() throws Exception {
        Embedded here = Embedded.open(path);
        // The directory closes between the database being had and its
        // client being made: the client is not handed out, and holds
        // nothing open.
        code(ErrorCode.UNAVAILABLE, () -> here.database("shop", settings -> {
            here.close();
            return settings;
        }));
        assertEquals("shop", elsewhere("list"));
    }

    @Test
    void settingsThatThrowLeaveNothingOpen() throws Exception {
        Embedded here = Embedded.open(path);
        IllegalStateException refused = new IllegalStateException("no settings");
        assertEquals(refused, assertThrows(IllegalStateException.class, () -> here.database("shop", settings -> {
            throw refused;
        })));
        here.close();
        assertEquals("shop", elsewhere("list"));
    }

    /** A request frame: its length, the statement timeout of none, its tag and its fields. */
    static byte[] frame(int... payload) {
        byte[] out = new byte[4 + 1 + payload.length];
        int length = out.length - 4;
        for (int i = 0; i < 4; i++) {
            out[i] = (byte) (length >>> (8 * i));
        }
        for (int i = 0; i < payload.length; i++) {
            out[5 + i] = (byte) payload[i];
        }
        return out;
    }

    @Test
    void aConnectionWhoseAnswerCameTooLateIsClosedAndLetsGoOfWhatItTook() throws Exception {
        try (Embedded here = Embedded.open(path)) {
            Client db = here.database("shop");
            LockGuard held = db.lock("x");
            Field field = Embedded.class.getDeclaredField("directory");
            field.setAccessible(true);
            NativeConnection waiting = new NativeDatabase(Native.database(field.getLong(here), "shop")).connect();
            // Hello, protocol version 2, the database "shop", no password and
            // no name.
            waiting.call(frame(1, 2, 0, 0, 0, 4, 's', 'h', 'o', 'p', 0, 0), null);
            // The lock "x", waited for up to 2000 ms, and given up on long
            // before.
            assertThrows(SocketTimeoutException.class,
                    () -> waiting.call(frame(15, 1, 'x', 0xD0, 0x0F), Duration.ofMillis(20)));
            // The request goes on, and takes the lock once it is let go of:
            // the connection ends with it, and lets go of it in turn.
            held.close();
            Optional<LockGuard> again = Optional.empty();
            for (int i = 0; i < 100 && again.isEmpty(); i++) {
                Thread.sleep(50);
                again = db.tryLock("x");
            }
            assertTrue(again.isPresent(), "the lock was never let go of");
            again.get().close();
            // A ping is not answered on it.
            assertThrows(IOException.class, () -> waiting.call(frame(2), null));
        }
    }
}
