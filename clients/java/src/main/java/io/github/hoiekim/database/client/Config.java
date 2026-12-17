package io.github.hoiekim.database.client;

import java.io.ByteArrayOutputStream;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.Objects;
import java.util.regex.Pattern;

/**
 * Where the server is and how to talk to it. Immutable: each
 * {@code with...} method returns a new value.
 */
public final class Config {
    public static final int DEFAULT_PORT = 5454;

    /** What stands between a database's name and a role's in the greeting: {@code shop/reader}. */
    static final String ROLE_SEPARATOR = "/";

    private final String host;
    private final int port;
    private final String database;
    private final String password;
    private final int poolSize;
    private final Duration connectTimeout;
    private final Duration statementTimeout;
    private final Duration lockWait;
    private final String name;
    private final String role;
    private final Tls tls;
    private final String socket;
    private final int optimisticRuns;

    /** The server at this host, on the default port. */
    public Config(String host) {
        this(host, DEFAULT_PORT);
    }

    /**
     * The server at this host and port, to be administered (no database
     * named, no password) until told otherwise: 8 connections at most, 10
     * seconds to connect, 60 for a statement and 30 to wait for the write
     * lock, in the clear, and two runs of a transaction beside other writers
     * before it runs as the only one.
     */
    public Config(String host, int port) {
        this(host, port, "", "", 8, Duration.ofSeconds(10), Duration.ofSeconds(60), Duration.ofSeconds(30), "", null,
                null, null, 2);
    }

    private Config(String host, int port, String database, String password, int poolSize, Duration connectTimeout,
            Duration statementTimeout, Duration lockWait, String name, String role, Tls tls, String socket,
            int optimisticRuns) {
        this.host = Objects.requireNonNull(host);
        this.port = port;
        this.database = Objects.requireNonNull(database);
        this.password = Objects.requireNonNull(password);
        this.poolSize = poolSize;
        this.connectTimeout = nonNegative(connectTimeout);
        this.statementTimeout = nonNegative(statementTimeout);
        this.lockWait = nonNegative(lockWait);
        this.name = Objects.requireNonNull(name);
        this.role = role;
        this.tls = tls;
        if (socket != null && socket.isEmpty()) {
            throw new IllegalArgumentException("socket must be a path");
        }
        if (socket != null && tls != null) {
            throw new IllegalArgumentException("a Unix domain socket is not encrypted: configure a socket or TLS, not both");
        }
        this.socket = socket;
        if (optimisticRuns < 0) {
            throw new IllegalArgumentException("optimisticRuns cannot be negative: " + optimisticRuns);
        }
        this.optimisticRuns = optimisticRuns;
    }

    private static Duration nonNegative(Duration d) {
        if (d.isNegative()) {
            throw new IllegalArgumentException("a negative time: " + d);
        }
        return d;
    }

    public String host() {
        return host;
    }

    public int port() {
        return port;
    }

    /** The database; empty for a connection that only administers the server. */
    public String database() {
        return database;
    }

    public String password() {
        return password;
    }

    /**
     * Connections kept at most. A transaction or a held lock occupies one
     * until it ends.
     */
    public int poolSize() {
        return poolSize;
    }

    public Duration connectTimeout() {
        return connectTimeout;
    }

    /**
     * How long the server may spend on one statement. Zero for no limit
     * beyond the server's own.
     */
    public Duration statementTimeout() {
        return statementTimeout;
    }

    /**
     * How long a write waits for the database's write lock before it fails
     * with {@link ErrorCode#LOCK_TIMEOUT}.
     */
    public Duration lockWait() {
        return lockWait;
    }

    /** Sent to the server in the greeting. */
    public String name() {
        return name;
    }

    /**
     * The role of the database to connect as, or null: the password is then
     * the role's, and the client may do what the role was granted and
     * nothing else. Null connects with the database's own password, which
     * may do anything in it.
     */
    public String role() {
        return role;
    }

    /**
     * Whether connections are encrypted, and how the server is then known
     * to be the server. Null sends everything in the clear, the password
     * included, which is right only on a network nobody else can listen on.
     * A server may refuse such a connection (its {@code DATABASE_TLS}).
     */
    public Tls tls() {
        return tls;
    }

    /**
     * A Unix domain socket the server listens on (its
     * {@code DATABASE_SOCKET}), to connect through instead of the host and
     * port; null for the host and port. For a client on the same host: no
     * network is crossed, and the socket file's permissions say who may
     * connect. A Unix domain socket is never encrypted, so a configuration
     * cannot have both this and {@link #tls()}.
     */
    public String socket() {
        return socket;
    }

    /**
     * How many times {@link Client#transaction} runs its work beside other
     * writers before it runs it as the database's only writer: 2 unless set.
     * With 1 a transaction goes straight to the write lock after its first
     * conflict, which is right where conflicts are the rule (many
     * transactions changing the same row): a second run beside the others
     * would only conflict again. With 0 every transaction takes the lock
     * from the start.
     */
    public int optimisticRuns() {
        return optimisticRuns;
    }

    /** Where connections go: the socket's path, or {@code host:port}. */
    String address() {
        return socket != null ? socket : host + ":" + port;
    }

    public Config withHost(String host) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withPort(int port) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withDatabase(String database) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withPassword(String password) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /** At least one: a smaller number is taken as one. */
    public Config withPoolSize(int poolSize) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withConnectTimeout(Duration connectTimeout) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withStatementTimeout(Duration statementTimeout) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withLockWait(Duration lockWait) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    public Config withName(String name) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /** Connects as this role of the database; null for none. */
    public Config withRole(String role) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /**
     * Encrypts connections and verifies the server so; null for the clear.
     *
     * @throws IllegalArgumentException beside a {@link #socket()}, which is
     *     never encrypted
     */
    public Config withTls(Tls tls) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /**
     * Connects through this Unix domain socket instead of the host and port;
     * null for the host and port. See {@link #socket()}.
     *
     * @throws IllegalArgumentException for an empty path, or beside
     *     {@link #tls()}
     */
    public Config withSocket(String socket) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /**
     * See {@link #optimisticRuns()}.
     *
     * @throws IllegalArgumentException for a negative number
     */
    public Config withOptimisticRuns(int optimisticRuns) {
        return new Config(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /** What the greeting names: the database, and the role after it if the connection is a role's. */
    String greetingDatabase() {
        return role == null ? database : database + ROLE_SEPARATOR + role;
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Config c && c.host.equals(host) && c.port == port && c.database.equals(database)
                && c.password.equals(password) && c.poolSize == poolSize && c.connectTimeout.equals(connectTimeout)
                && c.statementTimeout.equals(statementTimeout) && c.lockWait.equals(lockWait) && c.name.equals(name)
                && Objects.equals(c.role, role) && Objects.equals(c.tls, tls) && Objects.equals(c.socket, socket)
                && c.optimisticRuns == optimisticRuns;
    }

    @Override
    public int hashCode() {
        return Objects.hash(host, port, database, password, poolSize, connectTimeout, statementTimeout, lockWait, name, role, tls, socket, optimisticRuns);
    }

    /** Leaves the password out. */
    @Override
    public String toString() {
        return "Config(" + host + ":" + port + ", database=" + database + ", role=" + role + ", tls=" + tls + ")";
    }

    // -------------------------------------------------------------------- URL

    private static final Pattern SECONDS = Pattern.compile("(\\d+\\.?\\d*|\\.\\d+)([eE][+-]?\\d+)?");
    private static final BigDecimal MOST_SECONDS = BigDecimal.valueOf(Long.MAX_VALUE);
    /** The first number of seconds refused, as the other clients refuse it: 2^64. */
    private static final BigDecimal TOO_MANY_SECONDS = new BigDecimal(BigInteger.ONE.shiftLeft(64));

    private static DbException bad(String why) {
        return new DbException(ErrorCode.INVALID_REQUEST, "invalid database URL: " + why);
    }

    /**
     * Percent-decoding that refuses what the server's own client refuses: a
     * {@code %} not followed by two hex digits, and bytes that are not
     * UTF-8.
     */
    private static String decode(String text) {
        ByteArrayOutputStream raw = new ByteArrayOutputStream();
        byte[] bytes = text.getBytes(StandardCharsets.UTF_8);
        for (int i = 0; i < bytes.length; i++) {
            if (bytes[i] != '%') {
                raw.write(bytes[i]);
                continue;
            }
            int high = i + 1 < bytes.length ? Character.digit(bytes[i + 1], 16) : -1;
            int low = i + 2 < bytes.length ? Character.digit(bytes[i + 2], 16) : -1;
            if (high < 0 || low < 0) {
                throw bad("a bad % escape");
            }
            raw.write(high * 16 + low);
            i += 2;
        }
        try {
            return StandardCharsets.UTF_8.newDecoder()
                    .onMalformedInput(CodingErrorAction.REPORT)
                    .onUnmappableCharacter(CodingErrorAction.REPORT)
                    .decode(ByteBuffer.wrap(raw.toByteArray()))
                    .toString();
        } catch (CharacterCodingException e) {
            throw bad("an escape that is not UTF-8");
        }
    }

    private static Duration seconds(String value) {
        if (!SECONDS.matcher(value).matches()) {
            throw bad("a time that is not a number of seconds");
        }
        BigDecimal s;
        try {
            s = new BigDecimal(value);
        } catch (NumberFormatException e) {
            // An exponent beyond an int: a time too small to be anything
            // but none, or one too large to be had.
            if (value.matches(".*[eE]-.*")) {
                return Duration.ZERO;
            }
            throw bad("a time that is not a number of seconds");
        }
        // The exponent is looked at before the number is worked out in full.
        // 2^64 seconds or more is refused, as the other clients refuse it; a
        // time between the longest a Duration holds and that is the longest.
        if (s.precision() - s.scale() > 20 || s.compareTo(TOO_MANY_SECONDS) >= 0) {
            throw bad("a time that is not a number of seconds");
        }
        if (s.compareTo(MOST_SECONDS) > 0) {
            return Duration.ofSeconds(Long.MAX_VALUE, 999_999_999);
        }
        // Less than a tenth of a nanosecond rounds to none, and is not
        // worked out to its last digit.
        if (s.precision() - s.scale() < -9) {
            return Duration.ZERO;
        }
        long whole = s.longValue();
        long nanos = s.subtract(BigDecimal.valueOf(whole)).movePointRight(9).setScale(0, java.math.RoundingMode.HALF_EVEN).longValue();
        return Duration.ofSeconds(whole, nanos);
    }

    private static String after(String s, int index) {
        return index < 0 ? "" : s.substring(index + 1);
    }

    /**
     * Reads
     * {@code database://<database>:<password>@<host>[:<port>][/<database>]}
     * with optional
     * {@code ?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app}
     * (times in seconds), and {@code &role=reader} to connect as a role of
     * the database, with the role's password in the password's place.
     * {@code &tls=on} encrypts the connection and verifies the server
     * against the system's certificate authorities; {@code &tls_ca=<file>}
     * against the authorities in that file instead; {@code &tls_name=<name>}
     * names what the certificate must be for, where that is not the host.
     * Each of the last two turns TLS on by itself, and {@code &tls=off} is
     * the default: see {@link #tls()}. {@code &tls_cert=<file>} verifies the
     * server by its presenting exactly the first certificate of that file
     * (see {@link Tls#certificate}), in place of {@code tls_ca}.
     * {@code &socket=/run/database/database.sock} connects through the
     * server's Unix domain socket instead of the host and port, and cannot
     * stand beside TLS. {@code &optimistic_runs=1} sets
     * {@link #optimisticRuns()}. The database may be named before the
     * password or as the path; an administrator's URL names none
     * ({@code database://<password>@<host>}), and so can name no role.
     * Percent-encoding is decoded in the database, the password and the
     * settings.
     *
     * @throws DbException with {@link ErrorCode#INVALID_REQUEST} if the URL
     *     is malformed
     */
    public static Config fromUrl(String url) {
        String prefix = "database://";
        if (!url.startsWith(prefix)) {
            throw bad("it must start with database://");
        }
        String rest = url.substring(prefix.length());
        int question = rest.indexOf('?');
        String query = question < 0 ? "" : rest.substring(question + 1);
        rest = question < 0 ? rest : rest.substring(0, question);
        int at = rest.lastIndexOf('@');
        if (at < 0) {
            throw bad("no password before the host");
        }
        String userinfo = rest.substring(0, at);
        String address = rest.substring(at + 1);
        int colon = userinfo.indexOf(':');
        String user = colon < 0 ? "" : userinfo.substring(0, colon);
        String password = colon < 0 ? userinfo : userinfo.substring(colon + 1);
        int slash = address.indexOf('/');
        String hostport = slash < 0 ? address : address.substring(0, slash);
        String path = after(address, slash);
        int portColon = hostport.lastIndexOf(':');
        String host;
        int port;
        if (portColon >= 0) {
            host = hostport.substring(0, portColon);
            String portText = hostport.substring(portColon + 1);
            if (portText.isEmpty() || !portText.chars().allMatch(c -> c >= '0' && c <= '9')
                    || new BigInteger(portText).compareTo(BigInteger.valueOf(65535)) > 0) {
                throw bad("the port is not a number");
            }
            port = Integer.parseInt(portText.replaceFirst("^0+(?=.)", ""));
        } else {
            host = hostport;
            port = DEFAULT_PORT;
        }
        if (host.isEmpty()) {
            throw bad("no host");
        }
        Config config = new Config(host, port).withDatabase(decode(path.isEmpty() ? user : path)).withPassword(decode(password));
        Boolean on = null;
        Tls trust = null;
        String tlsName = null;
        String socket = null;
        for (String pair : query.split("&")) {
            if (pair.isEmpty()) {
                continue;
            }
            int eq = pair.indexOf('=');
            if (eq < 0) {
                throw bad("a setting without a value");
            }
            String key = pair.substring(0, eq);
            String value = decode(pair.substring(eq + 1));
            switch (key) {
                case "pool" -> {
                    if (value.isEmpty() || !value.chars().allMatch(c -> c >= '0' && c <= '9')
                            || new BigInteger(value).signum() == 0
                            || new BigInteger(value).compareTo(BigInteger.valueOf(Integer.MAX_VALUE)) > 0) {
                        throw bad("pool must be a positive number");
                    }
                    config = config.withPoolSize(Integer.parseInt(value));
                }
                case "connect_timeout" -> config = config.withConnectTimeout(seconds(value));
                case "statement_timeout" -> config = config.withStatementTimeout(seconds(value));
                case "lock_wait" -> config = config.withLockWait(seconds(value));
                case "name" -> config = config.withName(value);
                case "tls" -> {
                    if (!value.equals("on") && !value.equals("off")) {
                        throw bad("tls must be on or off");
                    }
                    on = value.equals("on");
                }
                case "tls_ca", "tls_cert" -> {
                    if (value.isEmpty() || trust != null) {
                        throw bad("one of tls_ca and tls_cert, which must be a path");
                    }
                    trust = key.equals("tls_ca") ? Tls.authority(value) : Tls.certificate(value);
                }
                case "socket" -> {
                    if (value.isEmpty()) {
                        throw bad("socket must be a path");
                    }
                    socket = value;
                }
                case "optimistic_runs" -> {
                    // A count, read as the server's own client reads one: an
                    // optional +, then digits, up to 2^64 - 1. More runs than
                    // an int holds are as many as there will ever be.
                    String digits = value.startsWith("+") ? value.substring(1) : value;
                    if (digits.isEmpty() || !digits.chars().allMatch(c -> c >= '0' && c <= '9')
                            || new BigInteger(digits).bitLength() > 64) {
                        throw bad("optimistic_runs must be a number");
                    }
                    config = config.withOptimisticRuns(new BigInteger(digits).min(BigInteger.valueOf(Integer.MAX_VALUE)).intValue());
                }
                case "tls_name" -> {
                    if (value.isEmpty()) {
                        throw bad("tls_name must be a name");
                    }
                    tlsName = value;
                }
                case "role" -> {
                    if (value.isEmpty() || config.database().isEmpty()) {
                        throw bad("role must be the name of a role, of a database the URL names");
                    }
                    config = config.withRole(value);
                }
                default -> throw bad("an unknown setting");
            }
        }
        // A setting that says how to verify the server is not one to drop
        // quietly: with tls=off beside it, the URL contradicts itself.
        boolean verifies = trust != null || tlsName != null;
        if (Boolean.FALSE.equals(on) && verifies) {
            throw bad("tls=off beside a setting that only TLS uses");
        }
        Tls tls = null;
        if (Boolean.TRUE.equals(on) || verifies) {
            Tls how = trust == null ? Tls.system() : trust;
            tls = tlsName == null ? how : how.name(tlsName);
        }
        if (tls != null && socket != null) {
            throw bad("a Unix domain socket is not encrypted: give socket or TLS, not both");
        }
        return config.withTls(tls).withSocket(socket);
    }
}
