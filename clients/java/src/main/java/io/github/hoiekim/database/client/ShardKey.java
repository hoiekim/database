package io.github.hoiekim.database.client;

import java.util.List;
import java.util.Objects;

/**
 * A table of a database that {@link Admin#shardDatabase} makes sharded,
 * with the columns it is split by.
 *
 * @param table the table's name
 * @param columns the first columns of its primary key, in their order; none
 *     for a reference table, copied whole into every shard
 */
public record ShardKey(String table, List<String> columns) {
    public ShardKey {
        Objects.requireNonNull(table, "table");
        columns = List.copyOf(columns);
    }
}
