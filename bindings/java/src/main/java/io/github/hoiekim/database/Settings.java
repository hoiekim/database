package io.github.hoiekim.database;

import java.nio.file.Path;
import java.time.Duration;
import java.time.temporal.ChronoUnit;

/**
 * How {@link Embedded#open(Path, Settings)} opens a directory: the settings a
 * server takes from its environment (see {@code docs/OPERATIONS.md}), each a
 * server's default until changed. A {@code Settings} is not changed by its
 * {@code with} methods: each returns a new one.
 *
 * <pre>{@code
 * Embedded.open(Path.of("data"), new Settings().withCacheMb(256).withSlowStatement(Duration.ofMillis(100)))
 * }</pre>
 */
public final class Settings {
    /** The longest an archive keeps commits for, short of for ever: what {@code DATABASE_ARCHIVE_DAYS} takes. */
    public static final long ARCHIVE_KEEP_DAYS = 36_500;

    private final long cacheMb;
    private final boolean sync;
    private final Duration lockWait;
    private final Duration slowStatement;
    private final boolean plan;
    private final Path archive;
    private final Duration archiveEvery;
    private final Duration archiveKeep;

    /** A server's defaults. */
    public Settings() {
        this(32, true, Duration.ofSeconds(30), null, true, null, Duration.ofSeconds(60), Duration.ofDays(7));
    }

    private Settings(long cacheMb, boolean sync, Duration lockWait, Duration slowStatement, boolean plan, Path archive,
            Duration archiveEvery, Duration archiveKeep) {
        this.cacheMb = cacheMb;
        this.sync = sync;
        this.lockWait = lockWait;
        this.slowStatement = slowStatement;
        this.plan = plan;
        this.archive = archive;
        this.archiveEvery = archiveEvery;
        this.archiveKeep = archiveKeep;
    }

    private static Duration nonNegative(String setting, Duration d) {
        if (d.isNegative()) {
            throw new IllegalArgumentException("invalid setting of the directory: " + setting + " is a negative time, " + d);
        }
        return d;
    }

    /** What the native library is given for {@code d}: its nanoseconds, or as many as a {@code long} holds. */
    static long nanos(Duration d) {
        try {
            return d.toNanos();
        } catch (ArithmeticException e) {
            return Long.MAX_VALUE;
        }
    }

    /**
     * Memory for cached pages, shared by all the databases, in MB
     * ({@code DATABASE_CACHE_MB}); 32 unless changed.
     */
    public Settings withCacheMb(long cacheMb) {
        if (cacheMb < 0) {
            throw new IllegalArgumentException("invalid setting of the directory: cacheMb is negative, " + cacheMb);
        }
        return new Settings(cacheMb, sync, lockWait, slowStatement, plan, archive, archiveEvery, archiveKeep);
    }

    /**
     * Whether a commit waits for the disk; true unless changed. Off, a crash
     * can lose the last moments of commits (never corrupt them): for tests.
     */
    public Settings withSync(boolean sync) {
        return new Settings(cacheMb, sync, lockWait, slowStatement, plan, archive, archiveEvery, archiveKeep);
    }

    /**
     * How long a write that is not in a transaction waits for the database's
     * write lock; 30 seconds unless changed. A client's own
     * {@code Config.withLockWait} is how long its transactions wait.
     */
    public Settings withLockWait(Duration lockWait) {
        return new Settings(cacheMb, sync, nonNegative("lockWait", lockWait), slowStatement, plan, archive, archiveEvery, archiveKeep);
    }

    /**
     * A statement that takes this long or longer is written to the process's
     * standard error with what it read ({@code DATABASE_SLOW_MS}); null, as
     * unless changed, writes none.
     */
    public Settings withSlowStatement(Duration slowStatement) {
        return new Settings(cacheMb, sync, lockWait, slowStatement == null ? null : nonNegative("slowStatement", slowStatement),
                plan, archive, archiveEvery, archiveKeep);
    }

    /**
     * Whether a query that names no way in has one chosen for it
     * ({@code DATABASE_PLAN}); true unless changed. Off, it reads its whole
     * table.
     */
    public Settings withPlan(boolean plan) {
        return new Settings(cacheMb, sync, lockWait, slowStatement, plan, archive, archiveEvery, archiveKeep);
    }

    /**
     * A directory to keep the log in beyond its checkpoints, with bases of
     * the data files, so that a database can be restored as it stood at a
     * moment ({@code DATABASE_ARCHIVE}); null, as unless changed, keeps none.
     */
    public Settings withArchive(Path archive) {
        if (archive != null && archive.toString().isEmpty()) {
            throw new IllegalArgumentException("invalid setting of the directory: the archive is an empty path");
        }
        return new Settings(cacheMb, sync, lockWait, slowStatement, plan, archive, archiveEvery, archiveKeep);
    }

    /**
     * With an archive: the longest a commit waits before its log file is
     * copied there ({@code DATABASE_ARCHIVE_SECONDS}); 60 seconds unless
     * changed. Zero leaves it to the ordinary checkpoints.
     */
    public Settings withArchiveEvery(Duration archiveEvery) {
        return new Settings(cacheMb, sync, lockWait, slowStatement, plan, archive, nonNegative("archiveEvery", archiveEvery), archiveKeep);
    }

    /**
     * With an archive: how far back it restores to
     * ({@code DATABASE_ARCHIVE_DAYS}); 7 days unless changed. Zero keeps
     * everything, for ever; more than {@link #ARCHIVE_KEEP_DAYS} days is
     * refused.
     */
    public Settings withArchiveKeep(Duration archiveKeep) {
        nonNegative("archiveKeep", archiveKeep);
        if (archiveKeep.compareTo(ChronoUnit.DAYS.getDuration().multipliedBy(ARCHIVE_KEEP_DAYS)) > 0) {
            throw new IllegalArgumentException("invalid setting of the directory: an archive keeps commits for at most "
                    + ARCHIVE_KEEP_DAYS + " days, or for ever (zero)");
        }
        return new Settings(cacheMb, sync, lockWait, slowStatement, plan, archive, archiveEvery, archiveKeep);
    }

    public long cacheMb() {
        return cacheMb;
    }

    public boolean sync() {
        return sync;
    }

    public Duration lockWait() {
        return lockWait;
    }

    /** Null for none. */
    public Duration slowStatement() {
        return slowStatement;
    }

    public boolean plan() {
        return plan;
    }

    /** Null for none. */
    public Path archive() {
        return archive;
    }

    public Duration archiveEvery() {
        return archiveEvery;
    }

    public Duration archiveKeep() {
        return archiveKeep;
    }

    /** Opens {@code path} with these settings. */
    long open(Path path) throws java.io.IOException {
        return Native.open(path.toString(), cacheMb, sync, nanos(lockWait), slowStatement == null ? -1 : nanos(slowStatement), plan,
                archive == null ? null : archive.toString(), nanos(archiveEvery), nanos(archiveKeep));
    }
}
