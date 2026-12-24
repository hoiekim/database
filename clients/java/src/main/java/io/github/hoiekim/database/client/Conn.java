package io.github.hoiekim.database.client;

import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketException;
import java.net.SocketTimeoutException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.Iterator;
import java.util.List;
import java.util.Set;
import java.util.function.Consumer;
import javax.net.ssl.SNIHostName;
import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLHandshakeException;
import javax.net.ssl.SSLParameters;
import javax.net.ssl.SSLSocket;

/**
 * One connection: a socket over TCP, a Unix domain socket, or a
 * {@link Transport}, that carries one request at a time.
 */
final class Conn {
    /**
     * How many statements a connection remembers having sent the server to
     * keep before it forgets them all and sends each again when next used.
     * The server keeps fewer (256), and says so when asked for one it let
     * go.
     */
    static final int REMEMBERED_STATEMENTS = 4 * 256;

    /**
     * The longest one wait on a socket is set to; a longer wait is taken in
     * pieces.
     */
    static final long LONGEST_WAIT_MS = 86_400_000L;

    /** The longest span a deadline is set ahead, so deadlines never overflow. */
    private static final long FARTHEST_NANOS = 100L * 365 * 86_400_000_000_000L;

    private final long statementTimeoutMs;
    /**
     * How long to wait for an answer. The server enforces the statement's
     * deadline and answers with an error; this outer limit only catches a
     * server gone silent.
     */
    private final long patienceNanos;
    /**
     * Set while the stream cannot be trusted to be between two requests:
     * after an I/O error, a timeout, or a caller that went away before the
     * answer was read.
     */
    volatile boolean broken;
    /**
     * Set when the server answered {@link ErrorCode#UNAVAILABLE}: the
     * database this connection was opened on was dropped, replaced or moved
     * to another server, or takes no requests for now. The connection is not
     * kept for another request: the next one opens its own, which finds the
     * database where it now is.
     */
    volatile boolean gone;
    /** When the connection last finished an exchange, by {@link System#nanoTime()}. */
    volatile long lastUsed = System.nanoTime();
    /**
     * Whether the last request never left this side: it was refused here,
     * before a byte of it was written, so the server knows nothing of it and
     * the connection is as it was before.
     */
    volatile boolean unsent;
    /**
     * The prepared statements the server keeps for this connection, by
     * number: named again, one is sent without the statement itself.
     */
    private final Set<Long> kept = new HashSet<>();
    /**
     * Whether the connection is a {@link Transport} to the database held in
     * this process, whose sessions keep no prepared statements: each one is
     * sent whole, every time, and none is noted as kept.
     */
    private final boolean near;
    /** Whether the server's greeting said the database is a sharded one. */
    final boolean sharded;

    /** What ends the server's name in its answer to a greeting that named a sharded database. */
    static final String SHARDED = " (sharded)";

    /**
     * A transport that plays a server's part and keeps prepared statements
     * as a server does: for tests of what a connection to a server sends.
     */
    interface KeepsStatements extends Transport {}

    private final Socket socket;
    /** A Unix domain socket, read and written without blocking so that a wait can end. */
    private final SocketChannel channel;
    private final Selector selector;
    private final SelectionKey key;
    private final InputStream in;
    private final OutputStream out;
    private final Transport transport;
    /** What the transport answered and has not been read yet. */
    private byte[] answer = new byte[0];
    private int answerAt;

    static DbException lost(Object what) {
        return new DbException(ErrorCode.CONNECTION, "connection to the database lost: " + what);
    }

    static long nanos(Duration d) {
        try {
            return Math.min(d.toNanos(), FARTHEST_NANOS);
        } catch (ArithmeticException e) {
            return FARTHEST_NANOS;
        }
    }

    static long millis(Duration d) {
        try {
            return d.toMillis();
        } catch (ArithmeticException e) {
            return Long.MAX_VALUE;
        }
    }

    /**
     * Connects and greets the server. {@code context} is what
     * {@code config.tls().context()} made, for a caller that opens more than
     * one connection. With a {@code connector}, the connection is a
     * {@link Transport} it opens, and the address in {@code config} is not
     * used.
     */
    Conn(Config config, SSLContext context, Connector connector) {
        statementTimeoutMs = millis(config.statementTimeout());
        // Each part is at most FARTHEST_NANOS, so their sum cannot overflow
        // however long the times in the configuration are.
        patienceNanos = config.statementTimeout().isZero()
                ? 86_400_000_000_000L
                : Math.min(FARTHEST_NANOS, nanos(config.statementTimeout()) + nanos(config.lockWait()) + 10_000_000_000L);
        if (connector != null) {
            try {
                transport = connector.open();
            } catch (IOException e) {
                throw new DbException(ErrorCode.CONNECTION, "cannot open the database: " + e.getMessage());
            }
            near = !(transport instanceof KeepsStatements);
            socket = null;
            in = null;
            out = null;
            channel = null;
            selector = null;
            key = null;
        } else if (config.socket() != null) {
            transport = null;
            near = false;
            socket = null;
            in = null;
            out = null;
            channel = openUnix(config);
            try {
                selector = Selector.open();
                key = channel.register(selector, SelectionKey.OP_READ);
            } catch (IOException e) {
                closeQuietly(channel);
                throw lost(e.getMessage());
            }
        } else {
            transport = null;
            near = false;
            channel = null;
            selector = null;
            key = null;
            socket = open(config, context);
            try {
                in = socket.getInputStream();
                out = socket.getOutputStream();
            } catch (IOException e) {
                close();
                throw lost(e.getMessage());
            }
        }
        try {
            Request hello = new Request(Codec.HELLO, (long) Codec.PROTOCOL_VERSION, config.greetingDatabase(),
                    config.password(), config.name());
            Response answer = exchange(hello, System.nanoTime() + nanos(config.connectTimeout()));
            if (answer.kind != Codec.R_HELLO) {
                throw lost("unexpected answer to the greeting");
            }
            sharded = ((String) ((Object[]) answer.value)[1]).endsWith(SHARDED);
        } catch (RuntimeException e) {
            close();
            throw e;
        }
    }

    /** A socket to the server, secured if {@code config} asks for TLS. */
    private static Socket open(Config config, SSLContext context) {
        String where = config.host() + ":" + config.port();
        String host = config.host().replaceAll("^\\[|\\]$", "");
        String name = null;
        if (config.tls() != null) {
            if (context == null) {
                context = config.tls().context();
            }
            // As rustls takes a ServerName: a DNS name or an address, else
            // nothing is dialed. An empty one would otherwise have the JDK
            // check a name nobody gave.
            name = config.tls().name() != null ? config.tls().name() : host;
            if (!Verifier.validDnsId(name.getBytes(StandardCharsets.UTF_8), Verifier.IdRole.REFERENCE, false)
                    && Verifier.address(name) == null) {
                throw new DbException(ErrorCode.CONNECTION,
                        "TLS cannot be set up: " + Client.quoted(name) + " is not a name a certificate can be for");
            }
        }
        // A connect that has not succeeded within a day is not going to.
        int timeout = (int) Math.max(1, Math.min(millis(config.connectTimeout()), LONGEST_WAIT_MS));
        InetAddress[] addresses;
        try {
            addresses = InetAddress.getAllByName(host);
        } catch (IOException e) {
            throw new DbException(ErrorCode.CONNECTION, "cannot reach the database at " + where + ": " + e);
        }
        Socket socket = null;
        IOException last = null;
        for (InetAddress address : addresses) {
            Socket attempt = new Socket();
            try {
                attempt.connect(new InetSocketAddress(address, config.port()), timeout);
                socket = attempt;
                break;
            } catch (SocketTimeoutException e) {
                closeQuietly(attempt);
                throw new DbException(ErrorCode.CONNECTION, "timed out connecting to the database at " + where);
            } catch (IOException e) {
                closeQuietly(attempt);
                last = e;
            }
        }
        if (socket == null) {
            throw new DbException(ErrorCode.CONNECTION, "cannot reach the database at " + where + ": " + last);
        }
        try {
            // Requests are small and each waits for its answer: never
            // delay one to batch it with the next.
            socket.setTcpNoDelay(true);
            if (config.tls() != null) {
                // Nothing is sent before the server is known to be the
                // server: the greeting carries the password.
                return secure(socket, context, name, where, timeout);
            }
            return socket;
        } catch (IOException e) {
            closeQuietly(socket);
            throw lost(e);
        } catch (RuntimeException e) {
            closeQuietly(socket);
            throw e;
        }
    }

    private static void closeQuietly(AutoCloseable socket) {
        try {
            socket.close();
        } catch (Exception e) {
            // Closing a socket that failed to connect only frees it.
        }
    }

    /**
     * A Unix domain socket to a server on this host, connected within the
     * configuration's connect timeout. It is left not blocking: reads and
     * writes wait on a selector, which a deadline can end.
     */
    private static SocketChannel openUnix(Config config) {
        String where = config.socket();
        SocketChannel channel;
        try {
            channel = SocketChannel.open(StandardProtocolFamily.UNIX);
        } catch (IOException | UnsupportedOperationException e) {
            throw new DbException(ErrorCode.CONNECTION, "this system has no Unix domain sockets: connect by host and port ("
                    + e.getMessage() + ")");
        }
        long deadline = System.nanoTime() + nanos(config.connectTimeout());
        try (Selector waiting = Selector.open()) {
            channel.configureBlocking(false);
            if (!channel.connect(UnixDomainSocketAddress.of(Path.of(where)))) {
                channel.register(waiting, SelectionKey.OP_CONNECT);
                while (!channel.finishConnect()) {
                    long left = deadline - System.nanoTime();
                    if (left <= 0) {
                        throw new DbException(ErrorCode.CONNECTION, "timed out connecting to the database at " + where);
                    }
                    waiting.select(Math.max(1, Math.min(left / 1_000_000, LONGEST_WAIT_MS)));
                    waiting.selectedKeys().clear();
                }
            }
            return channel;
        } catch (IOException | RuntimeException e) {
            closeQuietly(channel);
            if (e instanceof DbException db) {
                throw db;
            }
            throw new DbException(ErrorCode.CONNECTION, "cannot reach the database at " + where + ": " + e);
        }
    }

    /** Waits on the Unix domain socket for {@code ops}, until the deadline. Returns false once it has passed. */
    private boolean await(int ops, long deadline) throws IOException {
        long left = deadline - System.nanoTime();
        if (left <= 0) {
            return false;
        }
        key.interestOps(ops);
        selector.select(Math.max(1, Math.min(left / 1_000_000, LONGEST_WAIT_MS)));
        selector.selectedKeys().clear();
        return true;
    }

    /**
     * The handshake, over a connection just opened. Returns once the
     * server's certificate is verified (with authorities, also that it is
     * for {@code name}, a name or an address, which the socket is made for).
     */
    private static Socket secure(Socket plain, SSLContext context, String name, String where,
            int timeout) throws IOException {
        SSLSocket socket = (SSLSocket) context.getSocketFactory().createSocket(plain, name, plain.getPort(), true);
        SSLParameters parameters = socket.getSSLParameters();
        // The server speaks TLS 1.3 and nothing older.
        parameters.setProtocols(new String[] {"TLSv1.3"});
        // Java's own check of the name ("HTTPS") also takes the common name
        // and a wildcard inside a label: the context's trust manager checks
        // it instead, against the name the socket is made for, as the Rust
        // client does. A certificate taken because it is the one in a file
        // is not asked what it is for.
        parameters.setEndpointIdentificationAlgorithm(null);
        try {
            parameters.setServerNames(List.of(new SNIHostName(name)));
        } catch (IllegalArgumentException e) {
            // An address is not sent as a server name, and is still checked
            // against the certificate.
            parameters.setServerNames(List.of());
        }
        socket.setSSLParameters(parameters);
        socket.setSoTimeout(timeout);
        try {
            socket.startHandshake();
        } catch (SocketTimeoutException e) {
            closeQuietly(socket);
            throw handshake(where, "no answer in time");
        } catch (IOException e) {
            closeQuietly(socket);
            if (closedByPeer(e)) {
                // A server that does not serve TLS takes the handshake for a
                // frame too large to be a greeting, and closes.
                throw handshake(where, e.getMessage() + ": the server closed the connection, as one that does not serve TLS does");
            }
            throw handshake(where, e instanceof SSLHandshakeException && e.getCause() != null ? e.getCause().getMessage() : e.getMessage());
        }
        return socket;
    }

    private static boolean closedByPeer(Throwable e) {
        for (Throwable t = e; t != null; t = t.getCause()) {
            if (t instanceof EOFException || (t instanceof SocketException && !(t instanceof SocketTimeoutException))) {
                return true;
            }
            if (t.getMessage() != null && t.getMessage().contains("Remote host terminated the handshake")) {
                return true;
            }
        }
        return false;
    }

    private static DbException handshake(String where, String why) {
        return new DbException(ErrorCode.CONNECTION, "the TLS handshake with the database at " + where + " failed: " + why);
    }

    /** Whether the connection is a socket secured by TLS. */
    boolean isTls() {
        return socket instanceof SSLSocket;
    }

    void close() {
        broken = true;
        if (transport != null) {
            transport.close();
        } else if (socket != null) {
            closeQuietly(socket);
        } else if (channel != null) {
            closeQuietly(channel);
            closeQuietly(selector);
        }
    }

    private byte[] read(int n, long deadline) {
        byte[] buf = new byte[n];
        int got = 0;
        if (transport != null) {
            int have = answer.length - answerAt;
            if (have < n) {
                throw lost("the server closed the connection");
            }
            System.arraycopy(answer, answerAt, buf, 0, n);
            answerAt += n;
            return buf;
        }
        if (channel != null) {
            ByteBuffer into = ByteBuffer.wrap(buf);
            try {
                while (into.hasRemaining()) {
                    int r = channel.read(into);
                    if (r < 0) {
                        throw lost("the server closed the connection");
                    }
                    if (r == 0 && !await(SelectionKey.OP_READ, deadline)) {
                        throw lost("no answer in time");
                    }
                }
            } catch (IOException e) {
                throw lost(e.getMessage());
            }
            return buf;
        }
        while (got < n) {
            long left = deadline - System.nanoTime();
            if (left <= 0) {
                throw lost("no answer in time");
            }
            long leftMs = Math.max(1, left / 1_000_000);
            int r;
            try {
                socket.setSoTimeout((int) Math.min(leftMs, LONGEST_WAIT_MS));
                r = in.read(buf, got, Math.min(n - got, 1 << 20));
            } catch (SocketTimeoutException e) {
                if (leftMs > LONGEST_WAIT_MS) {
                    continue;
                }
                throw lost("no answer in time");
            } catch (IOException e) {
                throw lost(e.getMessage());
            }
            if (r < 0) {
                throw lost("the server closed the connection");
            }
            got += r;
        }
        return buf;
    }

    /**
     * Sends a request. The connection is marked broken until its whole
     * answer is read and {@link #settle()} is called. A socket's write has
     * no timeout of its own in Java: a server that stops reading holds the
     * write until the connection breaks.
     */
    void send(Request request, long deadline) {
        unsent = true;
        byte[] payload = Codec.encodeRequest(request, statementTimeoutMs);
        if (payload.length > Codec.MAX_FRAME) {
            throw new DbException(ErrorCode.INVALID_REQUEST,
                    "a request of " + payload.length + " bytes is larger than the " + Codec.MAX_FRAME + " allowed");
        }
        if (broken) {
            // An earlier call that was abandoned midway left its answer
            // unread: the next answer read would be that one.
            throw lost("an earlier request on this connection was abandoned before its answer was read");
        }
        broken = true;
        unsent = false;
        byte[] frame = new byte[4 + payload.length];
        int length = payload.length;
        for (int i = 0; i < 4; i++) {
            frame[i] = (byte) (length >>> (8 * i));
        }
        System.arraycopy(payload, 0, frame, 4, length);
        try {
            if (transport != null) {
                long left = Math.max(1_000_000L, deadline - System.nanoTime());
                answered(transport.call(frame, Duration.ofNanos(left)));
            } else if (channel != null) {
                ByteBuffer from = ByteBuffer.wrap(frame);
                while (from.hasRemaining()) {
                    if (channel.write(from) == 0 && !await(SelectionKey.OP_WRITE, deadline)) {
                        throw new SocketTimeoutException();
                    }
                }
                key.interestOps(SelectionKey.OP_READ);
            } else {
                out.write(frame);
                out.flush();
            }
        } catch (SocketTimeoutException e) {
            // The request may still be under way: the connection is closed,
            // so that what it holds is let go of now and it is not used again.
            close();
            throw lost("the request could not be sent in time");
        } catch (IOException e) {
            throw lost(e.getMessage());
        }
    }

    void send(Request request) {
        send(request, System.nanoTime() + patienceNanos);
    }

    /** Adds what the transport answered to what is still to be read. */
    private void answered(byte[] more) {
        byte[] rest = Arrays.copyOfRange(answer, answerAt, answer.length);
        answer = new byte[rest.length + more.length];
        System.arraycopy(rest, 0, answer, 0, rest.length);
        System.arraycopy(more, 0, answer, rest.length, more.length);
        answerAt = 0;
    }

    /**
     * Begins a serial transaction on the connection, as
     * {@link Transport#beginSerial} does: false, having done nothing, if the
     * connection is a socket or its transport has none. An error from the
     * database is thrown and leaves the connection usable.
     */
    boolean beginSerial(Duration lockWait) {
        if (transport == null) {
            return false;
        }
        if (broken) {
            throw lost("an earlier request on this connection was abandoned before its answer was read");
        }
        broken = true;
        long deadline = System.nanoTime() + patienceNanos;
        byte[] more;
        try {
            more = transport.beginSerial(lockWait, Duration.ofNanos(Math.max(1_000_000L, deadline - System.nanoTime())));
        } catch (SocketTimeoutException e) {
            close();
            throw lost("the request could not be sent in time");
        } catch (IOException e) {
            throw lost(e.getMessage());
        }
        if (more == null) {
            broken = false;
            return false;
        }
        answered(more);
        Response response = receive(deadline);
        if (response.kind == Codec.R_ERROR) {
            settle();
            DbException error = (DbException) response.value;
            if (error.code() == ErrorCode.UNAVAILABLE) {
                gone = true;
            }
            throw error;
        }
        if (response.kind != Codec.R_OK) {
            throw lost("the database answered with something other than the answer to the request");
        }
        settle();
        return true;
    }

    /**
     * Reads one frame. The connection stays marked broken until the caller
     * has read the last frame of the answer and calls {@link #settle()}.
     */
    Response receive(long deadline) {
        byte[] head = read(4, deadline);
        long length = (head[0] & 0xFFL) | (head[1] & 0xFFL) << 8 | (head[2] & 0xFFL) << 16 | (head[3] & 0xFFL) << 24;
        if (length > Codec.MAX_FRAME) {
            throw lost("the server sent a frame larger than allowed");
        }
        try {
            return Codec.decodeResponse(read((int) length, deadline), false);
        } catch (ProtocolError e) {
            throw lost(e.message());
        }
    }

    Response receive() {
        return receive(System.nanoTime() + patienceNanos);
    }

    void settle() {
        broken = false;
        lastUsed = System.nanoTime();
    }

    /**
     * The answer {@code request} is given when it succeeds. Any other, but
     * an error, is out of step with the request: the stream is not where
     * this side thinks it is.
     */
    static int answers(Request request) {
        switch (request.kind) {
            case Codec.HELLO:
                return Codec.R_HELLO;
            case Codec.QUERY:
            case Codec.INSERT:
            case Codec.UPDATE:
            case Codec.DELETE:
            case Codec.PREPARED:
            case Codec.EXPLAIN:
                return Codec.R_ROWS;
            case Codec.BEGIN_WITH:
                return answers((Request) request.args[2]);
            case Codec.DESCRIBE:
                return Codec.R_TABLES;
            case Codec.SHARD:
                return switch ((Integer) request.args[0]) {
                    case Codec.SHARD_MAP -> Codec.R_TEXT;
                    case Codec.SHARD_BEGIN -> Codec.R_TIME;
                    case Codec.SHARD_SEAL -> Codec.R_CHUNK;
                    default -> Codec.R_OK;
                };
            case Codec.LOCK:
                return Codec.R_FLAG;
            case Codec.NOW:
                return Codec.R_TIME;
            case Codec.ADMIN:
                switch ((Integer) request.args[0]) {
                    case Codec.LIST_DATABASES:
                        return Codec.R_NAMES;
                    case Codec.CHECK:
                    case Codec.STATS:
                    case Codec.BASE:
                    case Codec.ARCHIVE:
                    case Codec.RECOVER:
                        return Codec.R_TEXT;
                    case Codec.LIST_ROLES:
                        return Codec.R_ROWS;
                    default:
                        return Codec.R_OK;
                }
            default:
                return Codec.R_OK;
        }
    }

    private Response exchange(Request request, long deadline) {
        int expected = answers(request);
        send(request, deadline);
        Response response = answer(expected, deadline);
        settle();
        return response;
    }

    /**
     * Reads one whole answer, which on success is {@code expected}: a result
     * that came in several frames is put back together. The caller settles
     * the connection once it has read all it was sent; an error from the
     * server between two answers settles it here, and is thrown.
     */
    private Response answer(int expected, long deadline) {
        Response.RowSet merged = null;
        while (true) {
            Response response = receive(deadline);
            if (response.kind == Codec.R_ROWS && expected == Codec.R_ROWS) {
                Response.RowSet rows = (Response.RowSet) response.value;
                if (merged != null) {
                    // A result in several frames: the first frame's head,
                    // every frame's rows.
                    merged.rows.addAll(rows.rows);
                    rows = merged;
                }
                if (response.more) {
                    merged = rows;
                    continue;
                }
                return new Response(Codec.R_ROWS, rows, false);
            }
            if (response.kind == Codec.R_ERROR) {
                DbException error = (DbException) response.value;
                // An error in place of the rest of a result may leave more
                // of it to come: the connection stays broken, and is closed.
                if (merged == null) {
                    settle();
                }
                if (error.code() == ErrorCode.UNAVAILABLE) {
                    gone = true;
                }
                throw error;
            }
            if (response.kind != expected) {
                // The connection stays broken: whatever is read next could
                // be taken for the answer to another request.
                throw lost("the server answered with something other than the answer to the request");
            }
            return response;
        }
    }

    private List<Response> exchangeBatch(Request request, int statements, long deadline) {
        send(request, deadline);
        List<Response> answers = new ArrayList<>(statements);
        for (int i = 0; i < statements; i++) {
            // A batch that failed is answered with its error and nothing
            // else; a shard's beginning, with the time and the ticket first.
            int expected = !beginsShard(request) || i > 1 ? Codec.R_ROWS : i == 0 ? Codec.R_TIME : Codec.R_CHUNK;
            answers.add(answer(expected, deadline));
        }
        settle();
        return answers;
    }

    /** Whether {@code request} begins a transaction on a shard with its first statement. */
    private static boolean beginsShard(Request request) {
        return request.kind == Codec.SHARD && (Integer) request.args[0] == Codec.SHARD_BEGIN_WITH;
    }

    /**
     * Sends each connection its request, every one before any answer is
     * read, then reads each answer: one request to each of several servers
     * takes the time of the slowest, not of all. Each answer is a
     * {@link Response}, or the {@link DbException} in its place. For
     * requests that carry no prepared statement.
     */
    static List<Object> callEach(List<Conn> conns, List<Request> requests) {
        List<Object> answers = new ArrayList<>(conns.size());
        List<Long> deadlines = new ArrayList<>(conns.size());
        for (int i = 0; i < conns.size(); i++) {
            Conn conn = conns.get(i);
            long deadline = System.nanoTime() + conn.patienceNanos;
            deadlines.add(deadline);
            try {
                conn.send(requests.get(i), deadline);
                answers.add(null);
            } catch (DbException e) {
                answers.add(e);
            }
        }
        for (int i = 0; i < conns.size(); i++) {
            if (answers.get(i) != null) {
                continue;
            }
            Conn conn = conns.get(i);
            try {
                Response answer = conn.answer(answers(requests.get(i)), deadlines.get(i));
                conn.settle();
                answers.set(i, answer);
            } catch (DbException e) {
                answers.set(i, e);
            }
        }
        return answers;
    }

    /** Calls {@code f} with each prepared statement a request holds: itself, a transaction's first statement, the statements of a batch. */
    @SuppressWarnings("unchecked")
    private static void preparedIn(Request request, Consumer<Request> f) {
        switch (request.kind) {
            case Codec.PREPARED -> f.accept(request);
            case Codec.BEGIN_WITH -> preparedIn((Request) request.args[2], f);
            case Codec.SHARD -> {
                if (beginsShard(request) && request.args[2] != null) {
                    preparedIn((Request) request.args[2], f);
                }
            }
            case Codec.EXPLAIN -> preparedIn((Request) request.args[0], f);
            case Codec.BATCH -> {
                for (Batch.Item item : (List<Batch.Item>) request.args[0]) {
                    preparedIn(item.statement(), f);
                }
            }
            default -> {}
        }
    }

    /**
     * Takes out of a request the prepared statements the server keeps for
     * this connection: their numbers are enough. Returns what it took, in
     * order.
     */
    private List<Object> holdBack(Request request) {
        List<Object> held = new ArrayList<>();
        if (!kept.isEmpty()) {
            preparedIn(request, prepared -> {
                if (prepared.args[1] != null && kept.contains((Long) prepared.args[0])) {
                    held.add(prepared.args[1]);
                    prepared.args[1] = null;
                }
            });
        }
        return held;
    }

    /** Puts back what {@link #holdBack} took, the connection's note of what the server keeps unchanged. */
    private static void restore(Request request, List<Object> held) {
        Iterator<Object> statements = held.iterator();
        preparedIn(request, prepared -> {
            if (prepared.args[1] == null && statements.hasNext()) {
                prepared.args[1] = statements.next();
            }
        });
    }

    /**
     * Puts back what {@link #holdBack} took: the server keeps fewer
     * statements than this connection thought, and is sent them again.
     */
    private void giveBack(Request request, List<Object> held) {
        Iterator<Object> statements = held.iterator();
        preparedIn(request, prepared -> {
            if (prepared.args[1] == null && statements.hasNext()) {
                prepared.args[1] = statements.next();
                kept.remove((Long) prepared.args[0]);
            }
        });
    }

    /**
     * Remembers which statements the server now keeps: those sent with a
     * request that it took in. A request refused as it stood, before its
     * statements were looked at, proves nothing. The database held in this
     * process keeps nothing.
     */
    private void noteKept(Request request, DbException error) {
        if (near) {
            return;
        }
        if (error != null && (error.code() == ErrorCode.CONNECTION || error.code() == ErrorCode.INVALID_REQUEST
                || error.code() == ErrorCode.NOT_PREPARED || error.code() == ErrorCode.UNAVAILABLE)) {
            return;
        }
        preparedIn(request, prepared -> {
            if (prepared.args[1] != null) {
                if (kept.size() >= REMEMBERED_STATEMENTS) {
                    kept.clear();
                }
                kept.add((Long) prepared.args[0]);
            }
        });
    }

    /** For tests: how many prepared statements this connection takes the server to keep. */
    int keptStatements() {
        return kept.size();
    }

    /**
     * Sends a request and reads its whole answer. An error from the server
     * is thrown and leaves the connection usable.
     */
    Response call(Request request) {
        List<Object> held = holdBack(request);
        try {
            Response answer;
            try {
                answer = exchange(request, System.nanoTime() + patienceNanos);
            } catch (DbException e) {
                if (held.isEmpty() || e.code() != ErrorCode.NOT_PREPARED) {
                    // Whole again, it can be sent on another connection.
                    restore(request, held);
                    throw e;
                }
                giveBack(request, held);
                answer = exchange(request, System.nanoTime() + patienceNanos);
            }
            noteKept(request, null);
            return answer;
        } catch (DbException e) {
            noteKept(request, e);
            throw e;
        }
    }

    /** Sends a batch and reads the answer of each of its {@code statements}. */
    List<Response> callBatch(Request request, int statements) {
        List<Object> held = holdBack(request);
        try {
            List<Response> answers;
            try {
                answers = exchangeBatch(request, statements, System.nanoTime() + patienceNanos);
            } catch (DbException e) {
                if (held.isEmpty() || e.code() != ErrorCode.NOT_PREPARED) {
                    // Whole again, it can be sent on another connection.
                    restore(request, held);
                    throw e;
                }
                giveBack(request, held);
                answers = exchangeBatch(request, statements, System.nanoTime() + patienceNanos);
            }
            noteKept(request, null);
            return answers;
        } catch (DbException e) {
            noteKept(request, e);
            throw e;
        }
    }
}
