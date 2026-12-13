package io.github.hoiekim.database.client;

import java.io.File;
import java.io.IOException;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.function.UnaryOperator;
import java.util.stream.Stream;

/**
 * A real server for the integration tests: the {@code database} binary on an
 * empty data directory and a free port, stopped and removed afterwards.
 *
 * <p>The binary is {@code $DATABASE_BIN} if that is set, and otherwise
 * {@code target/debug/database} of this repository, built with TLS, which the
 * tests ask of it ({@code cargo build --features tls -p hoie-database}). With
 * neither there, the tests that need a server are skipped; with
 * {@code DATABASE_BIN} set to something that is not there, they fail, so that
 * CI cannot pass by testing nothing.
 *
 * <p>With {@code DATABASE_TEST_EMBEDDED} set there is no server: the same
 * tests run against a directory held in this process by the embedded package
 * of {@code bindings/java} (see {@link Held}), and the tests about what only
 * a server has are skipped.
 */
final class TestServer implements Target {
    static final boolean EMBEDDED = !System.getenv().getOrDefault("DATABASE_TEST_EMBEDDED", "").isEmpty();

    /** Why a test about what only a server has does not run. */
    static final String SERVER_ALONE = "only a server has this, and with DATABASE_TEST_EMBEDDED there is none";

    static final String ADMIN_PASSWORD = "admin-password";
    static final String PASSWORD = "test-password";

    /** The repository: the tests run in {@code clients/java}. */
    static final Path REPOSITORY = Path.of("../..").toAbsolutePath().normalize();

    /** The server binary, or null if there is none to test against. */
    static Path binary() {
        String named = System.getenv("DATABASE_BIN");
        if (named != null && !named.isEmpty()) {
            Path path = Path.of(named);
            if (!Files.isRegularFile(path)) {
                throw new IllegalStateException("DATABASE_BIN names " + named + ", which is not there");
            }
            return path;
        }
        Path built = REPOSITORY.resolve("target/debug/database");
        return Files.isRegularFile(built) ? built : null;
    }

    /**
     * A file of {@code protocol/fixtures/tls}: the test authority
     * {@code ca.pem}, the server's {@code server.pem} and {@code server.key}
     * signed by it, and a stranger's.
     */
    static String fixture(String name) {
        return REPOSITORY.resolve("protocol/fixtures/tls").resolve(name).toString();
    }

    private static final int FIRST_PORT = 20_000;
    private static final int PORTS = 10_000;
    private static int given;

    /**
     * A port for a server, which is told its port before it starts. Not one
     * the system gives when asked for any (port 0): those it also gives to
     * every connection a client makes, so one asked for and given up could be
     * taken again before the server bound it. These are below the range the
     * system gives from (32768 up on Linux, 49152 up on macOS), each is given
     * once in a process, and a process begins where its number puts it.
     */
    static synchronized int freePort() {
        long pid = ProcessHandle.current().pid();
        for (int i = 0; i < PORTS; i++) {
            int port = FIRST_PORT + (int) Math.floorMod(pid * 7919 + given, (long) PORTS);
            given++;
            // Something else on this machine may hold it.
            try (ServerSocket probe = new ServerSocket()) {
                probe.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), port));
            } catch (IOException e) {
                continue;
            }
            return port;
        }
        throw new IllegalStateException("no port between " + FIRST_PORT + " and " + (FIRST_PORT + PORTS) + " is free");
    }

    /** The server, or the held directory, as {@code DATABASE_TEST_EMBEDDED} says; null if there is no server binary. */
    static Target shared() {
        if (EMBEDDED) {
            return new Held();
        }
        return binary() == null ? null : new TestServer(null);
    }

    final String tls;
    final int port;
    private final Path path;
    private final Path dir;
    private final File log;
    private Process process;

    /**
     * With {@code tls}, {@code "required"} or {@code "optional"}, the server
     * serves TLS with the fixtures' certificate, and connections in the clear
     * only where TLS is optional.
     */
    TestServer(String tls) {
        this.tls = tls;
        Path found = binary();
        if (found == null) {
            throw new IllegalStateException("no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN");
        }
        path = found;
        try {
            dir = Files.createTempDirectory("database-java-test-");
        } catch (IOException e) {
            throw new IllegalStateException(e);
        }
        port = freePort();
        log = dir.resolve("server.log").toFile();
        start();
    }

    private Map<String, String> environment(ProcessBuilder builder) {
        Map<String, String> environment = builder.environment();
        environment.put("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD);
        environment.put("DATABASE_DATA", dir.resolve("data").toString());
        environment.put("DATABASE_LISTEN", "127.0.0.1:" + port);
        if (tls != null) {
            environment.put("DATABASE_TLS_CERT", fixture("server.pem"));
            environment.put("DATABASE_TLS_KEY", fixture("server.key"));
            environment.put("DATABASE_TLS", tls);
        }
        return environment;
    }

    private void start() {
        ProcessBuilder builder = new ProcessBuilder(path.toString(), "serve");
        environment(builder);
        builder.redirectErrorStream(true).redirectOutput(ProcessBuilder.Redirect.appendTo(log));
        try {
            process = builder.start();
        } catch (IOException e) {
            throw new IllegalStateException("the server did not start: " + e.getMessage(), e);
        }
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(60);
        while (true) {
            try {
                admin().close();
                return;
            } catch (DbException e) {
                if (!process.isAlive() || System.nanoTime() > deadline) {
                    stop();
                    throw new IllegalStateException("the server did not start; its log:\n" + readLog());
                }
                pause(50);
            }
        }
    }

    private static void pause(long millis) {
        try {
            Thread.sleep(millis);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IllegalStateException(e);
        }
    }

    String readLog() {
        try {
            return Files.readString(log.toPath(), StandardCharsets.UTF_8);
        } catch (IOException e) {
            return "";
        }
    }

    /**
     * Over TLS, verified against the fixtures' authority, if the server serves
     * it and {@code clear} does not say otherwise.
     */
    Config config(String database, String password, boolean clear) {
        Tls secured = tls != null && !clear ? Tls.authority(fixture("ca.pem")) : null;
        return new Config("127.0.0.1", port)
                .withDatabase(database)
                .withPassword(database.isEmpty() ? ADMIN_PASSWORD : password)
                .withTls(secured);
    }

    Config config(String database, String password) {
        return config(database, password, false);
    }

    Config config(String database) {
        return config(database, PASSWORD, false);
    }

    @Override
    public Client admin() {
        return Client.connect(config(""));
    }

    @Override
    public Client client(String database, UnaryOperator<Config> settings) {
        try (Client admin = admin()) {
            admin.admin().createDatabaseIfNotExists(database, PASSWORD);
        }
        return Client.connect(settings.apply(config(database)));
    }

    /**
     * Runs {@code database role <arguments>} against this server: this client
     * greets with a protocol version that has no request to make a role or
     * grant it anything. {@code password} is the new role's, for
     * {@code create}.
     */
    void role(String password, String... arguments) {
        List<String> command = new ArrayList<>();
        command.add(path.toString());
        command.add("role");
        command.addAll(List.of(arguments));
        ProcessBuilder builder = new ProcessBuilder(command);
        environment(builder).put("DATABASE_PASSWORD", password);
        builder.redirectErrorStream(true);
        try {
            Process done = builder.start();
            String output = new String(done.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
            if (!done.waitFor(60, TimeUnit.SECONDS)) {
                done.destroyForcibly();
                throw new IllegalStateException("database role " + String.join(" ", arguments) + " did not finish");
            }
            if (done.exitValue() != 0) {
                throw new IllegalStateException("database role " + String.join(" ", arguments) + " failed: " + output.strip());
            }
        } catch (IOException e) {
            throw new IllegalStateException(e);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IllegalStateException(e);
        }
    }

    private void stopProcess() {
        if (process == null || !process.isAlive()) {
            return;
        }
        // On Unix, destroy() sends SIGTERM, which the server answers by
        // shutting down in order.
        process.destroy();
        try {
            if (!process.waitFor(30, TimeUnit.SECONDS)) {
                process.destroyForcibly().waitFor();
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            process.destroyForcibly();
        }
    }

    /**
     * Stops the server and starts it again on the same files and port: every
     * connection made before is closed.
     */
    void restart() {
        stopProcess();
        start();
    }

    @Override
    public void stop() {
        stopProcess();
        remove(dir);
    }

    static void remove(Path dir) {
        try (Stream<Path> walk = Files.walk(dir)) {
            walk.sorted(Comparator.reverseOrder()).forEach(p -> p.toFile().delete());
        } catch (IOException e) {
            // What is left is in the system's temporary directory.
        }
    }

    /**
     * No server: the directory of one, held in this process by
     * {@code io.github.hoiekim.database.Embedded}. That class is reached by
     * reflection, so that this package, which the embedded package depends
     * on, does not depend on it; the Maven profile {@code embedded} puts it
     * and its native library where this process finds them.
     */
    static final class Held implements Target {
        private final Path dir;
        private final Object here;
        private final Method database;
        private final Method admin;
        private final Method close;

        Held() {
            try {
                Class<?> embedded = Class.forName("io.github.hoiekim.database.Embedded");
                dir = Files.createTempDirectory("database-java-test-");
                here = unwrap(embedded.getMethod("open", Path.class), null, dir.resolve("data"));
                database = embedded.getMethod("database", String.class, UnaryOperator.class);
                admin = embedded.getMethod("admin");
                close = embedded.getMethod("close");
            } catch (ReflectiveOperationException | IOException e) {
                throw new IllegalStateException("DATABASE_TEST_EMBEDDED is set, but the embedded package is not here: "
                        + "build bindings/java first (" + e + ")", e);
            }
        }

        private static Object unwrap(Method method, Object target, Object... arguments) {
            try {
                return method.invoke(target, arguments);
            } catch (InvocationTargetException e) {
                if (e.getCause() instanceof RuntimeException failure) {
                    throw failure;
                }
                throw new IllegalStateException(e.getCause());
            } catch (IllegalAccessException e) {
                throw new IllegalStateException(e);
            }
        }

        @Override
        public Client admin() {
            return (Client) unwrap(admin, here);
        }

        @Override
        public Client client(String name, UnaryOperator<Config> settings) {
            return (Client) unwrap(database, here, name, settings);
        }

        @Override
        public void stop() {
            unwrap(close, here);
            remove(dir);
        }
    }
}
