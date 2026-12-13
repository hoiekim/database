package io.github.hoiekim.database;

import java.lang.ref.Reference;

/**
 * A database of a directory, or none of them, as it was when it was asked
 * for: the connections of one client are made from it.
 */
final class NativeDatabase {
    private final long handle;

    NativeDatabase(long handle) {
        this.handle = handle;
        Native.CLEANER.register(this, () -> Native.freeDatabase(handle));
    }

    NativeConnection connect() {
        try {
            return new NativeConnection(Native.connect(handle));
        } finally {
            Reference.reachabilityFence(this);
        }
    }

    /** Makes no more connections: the ones asked for after this are refused. */
    void release() {
        try {
            Native.release(handle);
        } finally {
            Reference.reachabilityFence(this);
        }
    }
}
