package io.github.hoiekim.database.client;

import java.io.IOException;
import java.time.Duration;

/**
 * A connection to the database that is not a socket to a server: the
 * database held in this process, as the package
 * {@code kim.hoie:database} gives it. A request goes in as the
 * bytes a client writes to a socket, its frame after the frame's length,
 * and the answer comes back as the bytes a server writes back: one frame or
 * several, each after its length.
 */
public interface Transport {
    /**
     * Answers {@code frame}.
     *
     * @param timeout how long to wait for the answer; null for no limit
     * @throws java.net.SocketTimeoutException once the timeout has passed
     *     without an answer; the connection is then of no further use
     * @throws IOException if the connection is lost
     */
    byte[] call(byte[] frame, Duration timeout) throws IOException;

    /**
     * Begins a serial transaction on the connection (see
     * {@link Client#serial}), waiting up to {@code lockWait} for the write
     * lock, and answers as {@link #call} does: the frame of an ok, or of the
     * error that stopped it. Null if the database behind the connection has
     * no serial transactions, as by default.
     *
     * @param timeout how long to wait for the answer; null for no limit
     * @throws java.net.SocketTimeoutException as {@link #call} does
     * @throws IOException if the connection is lost
     */
    default byte[] beginSerial(Duration lockWait, Duration timeout) throws IOException {
        return null;
    }

    /**
     * Ends the connection: its transaction is rolled back and its named
     * locks are let go of, as a server does when a socket closes.
     */
    void close();
}
