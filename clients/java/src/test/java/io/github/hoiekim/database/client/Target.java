package io.github.hoiekim.database.client;

import java.util.function.UnaryOperator;

/** What the tests run against: a server, or a directory held in this process. */
interface Target {
    /** A client with the administrator's password, on no database. */
    Client admin();

    /**
     * A client on the named database, which is created if it is not
     * there yet, with {@code settings} applied to its configuration.
     */
    Client client(String database, UnaryOperator<Config> settings);

    default Client client(String database) {
        return client(database, UnaryOperator.identity());
    }

    void stop();
}
