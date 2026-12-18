package io.github.hoiekim.database.client;

/**
 * A query, an insert, an update or a delete: what can be prepared (see
 * {@link Prepared}), and what a {@link Batch} holds.
 */
public sealed interface Statement permits Query, Insert, Update, Delete {}
