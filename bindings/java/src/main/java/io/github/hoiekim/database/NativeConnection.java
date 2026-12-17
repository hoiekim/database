package io.github.hoiekim.database;

import io.github.hoiekim.database.client.Transport;
import java.io.IOException;
import java.lang.ref.Reference;
import java.time.Duration;

/** One connection to a database of the directory, in place of a socket. */
final class NativeConnection implements Transport {
    private final long handle;

    NativeConnection(long handle) {
        this.handle = handle;
        Native.CLEANER.register(this, () -> Native.freeConnection(handle));
    }

    @Override
    public byte[] call(byte[] frame, Duration timeout) throws IOException {
        try {
            return Native.call(handle, frame, nanos(timeout));
        } finally {
            Reference.reachabilityFence(this);
        }
    }

    @Override
    public byte[] beginSerial(Duration lockWait, Duration timeout) throws IOException {
        try {
            return Native.beginSerial(handle, Settings.nanos(lockWait), nanos(timeout));
        } finally {
            Reference.reachabilityFence(this);
        }
    }

    /** What the library is given for {@code timeout}: 0 for none, otherwise at least a nanosecond. */
    static long nanos(Duration timeout) {
        if (timeout == null) {
            return 0;
        }
        try {
            return Math.max(1, timeout.toNanos());
        } catch (ArithmeticException e) {
            return Long.MAX_VALUE;
        }
    }

    @Override
    public void close() {
        try {
            Native.closeConnection(handle);
        } finally {
            Reference.reachabilityFence(this);
        }
    }
}
