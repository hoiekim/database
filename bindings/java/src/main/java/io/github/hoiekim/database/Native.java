package io.github.hoiekim.database;

import java.io.IOException;
import java.io.InputStream;
import java.io.UncheckedIOException;
import java.lang.ref.Cleaner;
import java.net.URL;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.Locale;

/**
 * The native library, {@code hoie_database_jni}, built from
 * {@code bindings/java/src/lib.rs}: a directory, a database and a connection
 * are each a handle, the address of what the library made. Each is freed
 * once, by {@link #CLEANER}, when the object that holds it can no longer be
 * reached; the objects that hold one keep themselves reachable while they
 * call the library with it.
 *
 * <p>The library is the file the system property
 * {@code hoie.database.library} names, if it is set; otherwise the one this
 * jar carries for the platform, copied to a temporary file to be loaded;
 * otherwise {@code hoie_database_jni} on {@code java.library.path}.
 */
final class Native {
    private Native() {}

    /** Frees the handles of objects that can no longer be reached. */
    static final Cleaner CLEANER = Cleaner.create();

    static final String LIBRARY = "hoie_database_jni";

    static {
        load();
    }

    /** The platform's directory among the jar's native libraries: {@code linux-x86_64}, {@code macos-aarch64} and so on. */
    static String platform() {
        String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
        if (os.startsWith("linux")) {
            os = "linux";
        } else if (os.startsWith("mac")) {
            os = "macos";
        } else if (os.startsWith("windows")) {
            os = "windows";
        } else {
            os = os.replaceAll("[^a-z0-9]", "");
        }
        String arch = System.getProperty("os.arch", "").toLowerCase(Locale.ROOT);
        switch (arch) {
            case "amd64", "x86_64" -> arch = "x86_64";
            case "aarch64", "arm64" -> arch = "aarch64";
            default -> arch = arch.replaceAll("[^a-z0-9_]", "");
        }
        return os + "-" + arch;
    }

    private static void load() {
        String named = System.getProperty("hoie.database.library");
        if (named != null && !named.isEmpty()) {
            System.load(Path.of(named).toAbsolutePath().toString());
            return;
        }
        String file = System.mapLibraryName(LIBRARY);
        URL bundled = Native.class.getResource("native/" + platform() + "/" + file);
        if (bundled != null) {
            System.load(extract(bundled, file).toString());
            return;
        }
        try {
            System.loadLibrary(LIBRARY);
        } catch (UnsatisfiedLinkError e) {
            UnsatisfiedLinkError missing = new UnsatisfiedLinkError("kim.hoie:database carries no native library for "
                    + platform() + ", and " + e.getMessage() + "; set hoie.database.library to the library's file");
            missing.initCause(e);
            throw missing;
        }
    }

    /** A copy of the library in a temporary file, which is removed when the JVM exits. */
    private static Path extract(URL bundled, String file) {
        int dot = file.lastIndexOf('.');
        try (InputStream in = bundled.openStream()) {
            Path copy = Files.createTempFile(file.substring(0, dot) + "-", file.substring(dot));
            copy.toFile().deleteOnExit();
            Files.copy(in, copy, StandardCopyOption.REPLACE_EXISTING);
            return copy;
        } catch (IOException e) {
            throw new UncheckedIOException("the native library cannot be copied out of the jar: " + e.getMessage(), e);
        }
    }

    /**
     * Opens the directory at {@code path}, creating it if it is not there,
     * with the settings given: times in nanoseconds, a negative
     * {@code slowNanos} for none, a null {@code archive} for none.
     *
     * @throws IllegalArgumentException if the settings cannot be, before
     *     anything is opened
     */
    static native long open(String path, long cacheMb, boolean sync, long lockWaitNanos, long slowNanos, boolean plan,
            String archive, long archiveEveryNanos, long archiveKeepNanos) throws IOException;

    /** The database {@code name} of the directory, created if there is none of that name. */
    static native long database(long directory, String name);

    /** No database: for creating, dropping and listing them. */
    static native long admin(long directory);

    /**
     * Writes a last checkpoint and makes no more databases. Null if that was
     * done; otherwise the error's code, a space and its message.
     */
    static native String close(long directory);

    static native void freeDirectory(long directory);

    /** A connection to the database, whose first request is a greeting. */
    static native long connect(long database);

    /** Makes no more connections to the database. */
    static native void release(long database);

    static native void freeDatabase(long database);

    /**
     * Answers a request frame with the frames a server would write back.
     * {@code timeoutNanos} of 0 or less is no limit.
     *
     * @throws java.net.SocketTimeoutException if there was no answer in time
     * @throws IOException if the connection is lost
     */
    static native byte[] call(long connection, byte[] frame, long timeoutNanos) throws IOException;

    /**
     * Begins a serial transaction on the connection, waiting up to
     * {@code lockWaitNanos} for the write lock: the frames of its answer, as
     * {@link #call} gives them, with the same timeout.
     */
    static native byte[] beginSerial(long connection, long lockWaitNanos, long timeoutNanos) throws IOException;

    /** Ends the connection, at once or after the request it is answering. */
    static native void closeConnection(long connection);

    static native void freeConnection(long connection);
}
