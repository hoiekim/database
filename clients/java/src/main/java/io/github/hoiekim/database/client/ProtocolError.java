package io.github.hoiekim.database.client;

/** The server sent something this client cannot read. */
final class ProtocolError extends DbException {
    private static final long serialVersionUID = 1L;

    ProtocolError(String what) {
        super(ErrorCode.CONNECTION, "malformed message: " + what);
    }
}
