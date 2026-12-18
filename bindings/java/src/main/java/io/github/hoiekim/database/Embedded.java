package io.github.hoiekim.database;

import io.github.hoiekim.database.client.Client;
import io.github.hoiekim.database.client.Config;
import io.github.hoiekim.database.client.DbException;
import io.github.hoiekim.database.client.ErrorCode;
import java.io.IOException;
import java.lang.ref.Reference;
import java.lang.ref.WeakReference;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.function.UnaryOperator;

/**
 * The databases of one data directory, open in this process, and a
 * {@link Client} of the package {@code kim.hoie:database-client}
 * for each: the client an application connects to a server with, on a
 * directory it holds itself.
 *
 * <pre>{@code
 * try (Embedded here = Embedded.open(Path.of("data"))) {
 *     Client db = here.database("shop"); // the database is created if it is not there
 *     db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id")));
 * }
 * }</pre>
 *
 * <p>Each of the client's connections is a connection of the directory, in
 * place of a socket: the client writes the frames it writes to a server, and
 * the native library answers them as a server would, in this process, on
 * threads of its own. A call blocks its thread until the answer is in.
 */
public final class Embedded implements AutoCloseable {
    private final long directory;
    private final Object lock = new Object();
    /** The clients made here, to be closed with the directory, and their databases. */
    private List<Made> made = new ArrayList<>();
    /** Set by {@link #close()}: a client made after it is ended, not kept. */
    private boolean closed;

    private record Made(WeakReference<Client> client, WeakReference<NativeDatabase> database) {}

    private Embedded(long directory) {
        this.directory = directory;
        Native.CLEANER.register(this, () -> Native.freeDirectory(directory));
    }

    /**
     * Opens the databases of the directory at {@code path}, creating it if it
     * is not there and recovering each database, as a server does when it
     * starts. One process has a directory at a time: while this one holds it,
     * another process, or a server, cannot open it.
     *
     * @throws IOException if the directory cannot be opened, as when another
     *     process holds it
     */
    public static Embedded open(Path path) throws IOException {
        return open(path, new Settings());
    }

    /**
     * The same, with {@code settings}: the page cache, sync, the lock wait,
     * the slow-statement log, the planner and the archive, as a server takes
     * them from its environment.
     *
     * @throws IllegalArgumentException if the settings cannot be, as a page
     *     cache larger than this machine can address; nothing is opened
     * @throws IOException if the directory cannot be opened, as when another
     *     process holds it
     */
    public static Embedded open(Path path, Settings settings) throws IOException {
        return new Embedded(settings.open(path));
    }

    /**
     * A client of the database {@code name}, as its owner: the database is
     * created if there is none of that name. It is a client of the database
     * as it is now: if the database is dropped, or restored over, the client
     * is told so with {@link ErrorCode#UNAVAILABLE}; ask again.
     *
     * @throws DbException if the database cannot be had, as when the name
     *     cannot be a database's ({@link ErrorCode#INVALID_REQUEST}) or the
     *     directory was closed ({@link ErrorCode#UNAVAILABLE})
     */
    public Client database(String name) {
        return database(name, UnaryOperator.identity());
    }

    /**
     * The same, with {@code settings} applied to the client's {@link Config}.
     * Its pool size, statement timeout, lock wait and optimistic runs are
     * used; the rest of a {@code Config} is for reaching a server, and is
     * not.
     */
    public Client database(String name, UnaryOperator<Config> settings) {
        NativeDatabase database;
        try {
            database = new NativeDatabase(Native.database(directory, name));
        } finally {
            Reference.reachabilityFence(this);
        }
        return client(database, name, settings);
    }

    /** A client on no database: for creating, dropping and listing them, and restoring. */
    public Client admin() {
        NativeDatabase database;
        try {
            database = new NativeDatabase(Native.admin(directory));
        } finally {
            Reference.reachabilityFence(this);
        }
        return client(database, "", UnaryOperator.identity());
    }

    private Client client(NativeDatabase database, String name, UnaryOperator<Config> settings) {
        Client client;
        try {
            Config base = new Config("", 0).withDatabase(name);
            Config asked = settings.apply(base);
            Config config = base.withPoolSize(asked.poolSize())
                    .withStatementTimeout(asked.statementTimeout())
                    .withLockWait(asked.lockWait())
                    .withOptimisticRuns(asked.optimisticRuns());
            client = Client.connect(config, database::connect);
        } catch (RuntimeException | Error e) {
            // Refused at its greeting, or never asked: nothing holds the
            // database open.
            database.release();
            throw e;
        }
        synchronized (lock) {
            if (!closed) {
                made.removeIf(m -> m.client().get() == null);
                made.add(new Made(new WeakReference<>(client), new WeakReference<>(database)));
                return client;
            }
        }
        // The directory was closed while the client was being made: it is
        // ended as close ends the others, and none outlives the directory.
        database.release();
        client.close();
        throw new DbException(ErrorCode.UNAVAILABLE, "the directory was closed: open it again");
    }

    /**
     * Writes a checkpoint of every database, so that the next opening has
     * nothing to replay, and closes the clients made here. A transaction or a
     * lock still held keeps the files open until it ends. Not calling this
     * loses nothing: what was committed is in the log, and the next opening
     * replays it. Closing again does nothing more.
     *
     * @throws DbException if the checkpoint could not be written
     */
    @Override
    public void close() {
        List<Made> closing;
        synchronized (lock) {
            closed = true;
            closing = made;
            made = new ArrayList<>();
        }
        // Each database makes no more connections before its client's idle
        // ones are closed: one asked for in between would otherwise be made,
        // and outlive the directory.
        for (Made m : closing) {
            NativeDatabase database = m.database().get();
            if (database != null) {
                database.release();
            }
            Client client = m.client().get();
            if (client != null) {
                client.close();
            }
        }
        String refused;
        try {
            refused = Native.close(directory);
        } finally {
            Reference.reachabilityFence(this);
        }
        if (refused != null) {
            int space = refused.indexOf(' ');
            throw new DbException(ErrorCode.fromWire(Integer.parseInt(refused.substring(0, space))), refused.substring(space + 1));
        }
    }
}
