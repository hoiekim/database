package io.github.hoiekim.database;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.hoiekim.database.client.Client;
import io.github.hoiekim.database.client.ColumnDef;
import io.github.hoiekim.database.client.Config;
import io.github.hoiekim.database.client.DbException;
import io.github.hoiekim.database.client.ErrorCode;
import io.github.hoiekim.database.client.Expr;
import io.github.hoiekim.database.client.Insert;
import io.github.hoiekim.database.client.LockGuard;
import io.github.hoiekim.database.client.Prepared;
import io.github.hoiekim.database.client.Query;
import io.github.hoiekim.database.client.TableDef;
import io.github.hoiekim.database.client.Transaction;
import io.github.hoiekim.database.client.Transport;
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
import java.util.Collections;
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
 * of it is the client of {@code kim.hoie:database-client}. That the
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
        return db.query(Query.table("accounts").planned()).column("balance");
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
        return elsewhere(action, path);
    }

    /** The same, on the directory at {@code on}. What the JVM wrote to its standard error is then in {@link #errors()}. */
    String elsewhere(String action, Path on) throws IOException, InterruptedException {
        String java = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        String classPath = System.getProperty("surefire.test.class.path", System.getProperty("java.class.path"));
        List<String> command = new ArrayList<>(List.of(java, "-cp", classPath));
        for (String property : List.of("java.library.path", "hoie.database.library")) {
            String value = System.getProperty(property);
            if (value != null) {
                command.add("-D" + property + "=" + value);
            }
        }
        command.addAll(List.of(Elsewhere.class.getName(), action, on.toString()));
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

    /** What the last JVM {@link #elsewhere} ran wrote to its standard error. */
    String errors() throws IOException {
        return Files.readString(dir.resolve("elsewhere.err"));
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
            code(ErrorCode.UNAVAILABLE, () -> db.query(Query.table("accounts").planned()));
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

    /** The number in {@code report} right before {@code after}, on the line that begins with {@code line}. */
    static long numberBefore(String report, String line, String after) {
        String found = report.lines().filter(l -> l.startsWith(line)).findFirst()
                .orElseThrow(() -> new AssertionError("no line " + line + " in " + report));
        String[] words = found.substring(0, found.indexOf(after)).trim().split("[ ,]+");
        return Long.parseLong(words[words.length - 1]);
    }

    @Test
    void aDirectoryIsOpenedAsItsSettingsSay() throws IOException {
        for (boolean sync : List.of(false, true)) {
            long cacheMb = sync ? 5 : 3;
            Path archive = dir.resolve("archive-" + sync);
            Settings settings = new Settings().withCacheMb(cacheMb).withSync(sync).withLockWait(Duration.ofMillis(200))
                    .withArchive(archive);
            try (Embedded here = Embedded.open(dir.resolve("data-" + sync), settings)) {
                Client db = here.database("shop");
                db.createTable(accounts());
                long before = numberBefore(db.admin().stats(), "database shop:", "syncs of the log");
                for (int id = 1; id <= 5; id++) {
                    db.insert(Insert.into("accounts").set("id", id).set("balance", 0));
                }
                String report = db.admin().stats();
                assertEquals(cacheMb * (1 << 20) / 8192, numberBefore(report, "cache:", "pages"), report);
                // Each of the five commits is synced, or none is.
                long synced = numberBefore(report, "database shop:", "syncs of the log") - before;
                assertTrue(sync ? synced >= 5 : synced == 0, synced + " syncs of the log for five commits, with sync " + sync);
                assertTrue(report.lines().anyMatch(line -> line.startsWith("archive of shop:")), report);
                // A write waits for the write lock as long as the directory says.
                try (Transaction tx = db.begin()) {
                    tx.update(Update.table("accounts").key(List.of(1)).set("balance", 1));
                    DbException waited = code(ErrorCode.LOCK_TIMEOUT,
                            () -> here.database("shop").insert(Insert.into("accounts").set("id", 9).set("balance", 0)));
                    assertTrue(waited.message().contains("waited 200ms for the write lock"), waited::message);
                }
            }
            try (Stream<Path> archived = Files.list(archive)) {
                assertTrue(archived.findAny().isPresent(), "nothing was archived in " + archive);
            }
        }
        // Unless changed, each setting is a server's.
        try (Embedded here = Embedded.open(path)) {
            assertEquals(32L * (1 << 20) / 8192, numberBefore(here.admin().admin().stats(), "cache:", "pages"));
        }
    }

    @Test
    void aDirectoryLogsItsSlowStatementsAndPlansItsQueriesAsItsSettingsSay() throws Exception {
        // Planned, the query reads the one row its key names; not, the whole table.
        assertTrue(slowQuery("planned").contains("read 0 index entries and 1 rows; chose "), () -> "planned");
        assertTrue(slowQuery("unplanned").endsWith("read 0 index entries and 10 rows"), () -> "unplanned");
        elsewhere("quiet", dir.resolve("quiet"));
        assertTrue(!errors().contains("database: slow:"), () -> "logged with no slow-statement setting");
    }

    /** The line Elsewhere's {@code action} logged for its query. */
    String slowQuery(String action) throws Exception {
        elsewhere(action, dir.resolve(action));
        String log = errors();
        return log.lines().filter(line -> line.startsWith("database: slow:") && line.contains("query")).findFirst()
                .orElseThrow(() -> new AssertionError("no slow query in " + log));
    }

    @Test
    void settingsThatCannotBeAreRefusedBeforeAnythingIsOpened() {
        Settings settings = new Settings();
        for (Executable refused : List.<Executable>of(
                () -> settings.withCacheMb(-1),
                () -> settings.withLockWait(Duration.ofMillis(-1)),
                () -> settings.withSlowStatement(Duration.ofMillis(-1)),
                () -> settings.withArchiveEvery(Duration.ofSeconds(-1)),
                () -> settings.withArchive(Path.of("")),
                () -> settings.withArchiveKeep(Duration.ofDays(Settings.ARCHIVE_KEEP_DAYS).plusSeconds(1)))) {
            IllegalArgumentException why = assertThrows(IllegalArgumentException.class, refused);
            assertTrue(why.getMessage().startsWith("invalid setting of the directory: "), why::getMessage);
        }
        // What only the native library knows is refused by it, as an
        // argument that cannot be, with nothing opened.
        IllegalArgumentException tooLarge = assertThrows(IllegalArgumentException.class,
                () -> Embedded.open(path, settings.withCacheMb(Long.MAX_VALUE)));
        assertTrue(tooLarge.getMessage().contains("more than this machine can address"), tooLarge::getMessage);
        assertTrue(!Files.exists(path), "a directory was made for settings that were refused");
        // A null archive and slow-statement log are none.
        assertEquals(null, settings.withArchive(null).withSlowStatement(null).archive());
    }

    @Test
    void serialBeginsASerialTransactionOnTheDirectorysConnection() throws Exception {
        try (Embedded here = Embedded.open(path)) {
            Field field = Embedded.class.getDeclaredField("directory");
            field.setAccessible(true);
            NativeDatabase shop = new NativeDatabase(Native.database(field.getLong(here), "shop"));
            // A client of the directory as Embedded makes one, on connections
            // that count the serial transactions they begin.
            List<Duration> begun = new ArrayList<>();
            Client db = Client.connect(new Config("", 0).withDatabase("shop").withLockWait(Duration.ofSeconds(7)), () -> {
                NativeConnection connection = shop.connect();
                return new Transport() {
                    @Override
                    public byte[] call(byte[] frame, Duration timeout) throws IOException {
                        return connection.call(frame, timeout);
                    }

                    @Override
                    public byte[] beginSerial(Duration lockWait, Duration timeout) throws IOException {
                        begun.add(lockWait);
                        return connection.beginSerial(lockWait, timeout);
                    }

                    @Override
                    public void close() {
                        connection.close();
                    }
                };
            });
            db.createTable(accounts());
            db.insert(Insert.into("accounts").set("id", 1).set("balance", 100));
            long seen = db.serial(tx -> {
                long before = tx.get("accounts", List.of(1)).orElseThrow().getLong("balance");
                tx.update(Update.table("accounts").key(List.of(1)).set("balance", Expr.col("balance").sub(30)));
                return before;
            });
            assertEquals(List.of(100L, List.of(Duration.ofSeconds(7))), List.of(seen, begun));
            assertEquals(List.of(70L), balances(db));
            assertThrows(IllegalStateException.class, () -> db.serial(tx -> {
                tx.update(Update.table("accounts").key(List.of(1)).set("balance", 0));
                throw new IllegalStateException("insufficient funds");
            }));
            assertEquals(List.of(List.of(70L), 2), List.of(balances(db), begun.size()));
            db.close();
            shop.release();
            // A client of Embedded does the same.
            Client held = here.database("other");
            held.createTable(accounts());
            assertEquals(1L, (long) held.serial(tx -> tx.insert(Insert.into("accounts").set("id", 1).set("balance", 1)).affected()));
        }
    }

    @Test
    void aPreparedStatementIsSentWholeWithEveryRun() throws Exception {
        try (Embedded here = Embedded.open(path)) {
            here.database("shop").createTable(accounts());
            Field field = Embedded.class.getDeclaredField("directory");
            field.setAccessible(true);
            NativeDatabase shop = new NativeDatabase(Native.database(field.getLong(here), "shop"));
            // A client of the directory as Embedded makes one, on a
            // connection that notes the size of each request it carries.
            List<Integer> sizes = new ArrayList<>();
            Client db = Client.connect(new Config("", 0).withDatabase("shop").withPoolSize(1), () -> {
                NativeConnection connection = shop.connect();
                return new Transport() {
                    @Override
                    public byte[] call(byte[] frame, Duration timeout) throws IOException {
                        sizes.add(frame.length);
                        return connection.call(frame, timeout);
                    }

                    @Override
                    public void close() {
                        connection.close();
                    }
                };
            });
            Prepared byKey = new Prepared(Query.table("accounts").key(List.of(Expr.param(0))));
            db.execute(byKey, List.of(1));
            int whole = sizes.get(sizes.size() - 1);
            sizes.clear();
            int runs = 5;
            for (int n = 0; n < runs; n++) {
                db.execute(byKey, List.of(1));
            }
            // The process keeps no statement: one call a run, each the
            // size of the first, which brought the statement.
            assertEquals(Collections.nCopies(runs, whole), sizes);
            db.close();
            shop.release();
        }
    }
}
