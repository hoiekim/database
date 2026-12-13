package io.github.hoiekim.database.client;

import java.io.IOException;

/** Opens a {@link Transport} for each connection a client makes, in place of a socket to a server. */
@FunctionalInterface
public interface Connector {
    Transport open() throws IOException;
}
