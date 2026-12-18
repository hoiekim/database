package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.TableSpec;
import java.time.Instant;
import java.util.List;
import java.util.Optional;

/**
 * What a {@link Client} and a {@link Transaction} have in common, so code
 * that reads and writes can be handed either.
 *
 * <p>On a {@code Client} each statement is its own transaction: it takes
 * effect whole or not at all, and is durable when the call returns.
 *
 * <p>Every method throws {@link DbException} for an error from the server
 * or the connection, and {@link IllegalArgumentException} for a request
 * that cannot be written (a value the database has no kind for, a number
 * its field cannot hold), before anything is sent.
 */
public abstract class Db {
    Db() {}

    abstract Response call(Request request);

    static DbException unexpected(String what) {
        return new DbException(ErrorCode.CONNECTION, "the server answered " + what + " with something else");
    }

    static Rows rows(Response response) {
        if (response.kind != Codec.R_ROWS) {
            throw unexpected("a statement");
        }
        return new Rows((Response.RowSet) response.value);
    }

    static void ok(Response response) {
        if (response.kind != Codec.R_OK) {
            throw unexpected("a command");
        }
    }

    /** Runs a query. */
    public Rows query(Query query) {
        return rows(call(new Request(Codec.QUERY, query.spec())));
    }

    /** Runs a query and gives its first row, if it has one. */
    public Optional<Row> queryOpt(Query query) {
        return query(query).opt();
    }

    /** Runs a query that must give exactly one row; see {@link Rows#one()}. */
    public Row queryOne(Query query) {
        return query(query).one();
    }

    /** The row with this primary key. A key of one column is written {@code List.of(value)}. */
    public Optional<Row> get(String table, List<?> key) {
        return queryOpt(Query.table(table).key(key));
    }

    /**
     * Inserts rows. The result holds what {@code returning} asked for and,
     * as {@link Rows#affected()}, how many rows were inserted or updated.
     */
    public Rows insert(Insert insert) {
        return rows(call(new Request(Codec.INSERT, insert.spec())));
    }

    public Rows update(Update update) {
        return rows(call(new Request(Codec.UPDATE, update.spec())));
    }

    public Rows delete(Delete delete) {
        return rows(call(new Request(Codec.DELETE, delete.spec())));
    }

    /**
     * Runs a prepared statement with a value for each of its
     * {@link Expr#param param}s, in order: see {@link Prepared}. The result
     * is what the statement gives when run as it is: a query's rows, or what
     * a write returns.
     */
    public Rows execute(Prepared prepared, List<?> params) {
        return rows(call(prepared.run(params)));
    }

    /**
     * Runs a query and says what it made the server read, instead of giving
     * its rows: see {@link Explained}. For finding out why a query is slow,
     * or whether one will be when the table has grown.
     */
    public Explained explain(Query query) {
        return Explained.of(rows(call(new Request(Codec.EXPLAIN, Prepared.request(query)))));
    }

    /**
     * The same for a prepared query run with these values. A prepared
     * insert, update or delete is refused with
     * {@link ErrorCode#INVALID_REQUEST}, and nothing runs.
     */
    public Explained explainPrepared(Prepared prepared, List<?> params) {
        return Explained.of(rows(call(new Request(Codec.EXPLAIN, prepared.run(params)))));
    }

    private void ddl(Object... args) {
        ok(call(new Request(Codec.DDL, args)));
    }

    /** Creates a table. An error if one of that name exists. */
    public void createTable(TableDef table) {
        ddl(Codec.CREATE_TABLE, table.spec(), false);
    }

    /** Creates a table unless one of that name exists. Does not compare the definitions. */
    public void createTableIfNotExists(TableDef table) {
        ddl(Codec.CREATE_TABLE, table.spec(), true);
    }

    public void dropTable(String name) {
        ddl(Codec.DROP_TABLE, name, false);
    }

    public void dropTableIfExists(String name) {
        ddl(Codec.DROP_TABLE, name, true);
    }

    /** Adds a column. Existing rows read its default, or NULL. */
    public void addColumn(String table, ColumnDef column) {
        ddl(Codec.ADD_COLUMN, table, column.spec(), false);
    }

    public void addColumnIfNotExists(String table, ColumnDef column) {
        ddl(Codec.ADD_COLUMN, table, column.spec(), true);
    }

    public void dropColumn(String table, String column) {
        ddl(Codec.DROP_COLUMN, table, column, false);
    }

    public void dropColumnIfExists(String table, String column) {
        ddl(Codec.DROP_COLUMN, table, column, true);
    }

    /** Adds an index and fills it from the rows already there. */
    public void createIndex(String table, IndexDef index) {
        ddl(Codec.CREATE_INDEX, table, index.spec(), false);
    }

    public void createIndexIfNotExists(String table, IndexDef index) {
        ddl(Codec.CREATE_INDEX, table, index.spec(), true);
    }

    public void dropIndex(String table, String index) {
        ddl(Codec.DROP_INDEX, table, index, false);
    }

    public void dropIndexIfExists(String table, String index) {
        ddl(Codec.DROP_INDEX, table, index, true);
    }

    /** Every table's definition as the server holds it. */
    @SuppressWarnings("unchecked")
    public List<TableSpec> describe() {
        Response response = call(new Request(Codec.DESCRIBE));
        if (response.kind != Codec.R_TABLES) {
            throw unexpected("describe");
        }
        return (List<TableSpec>) response.value;
    }

    /** One table's definition, if the table exists. */
    public Optional<TableSpec> describeTable(String name) {
        return describe().stream().filter(t -> t.name().equals(name)).findFirst();
    }

    /** The server's clock. Inside a transaction, the moment it began. */
    public Instant now() {
        return Codec.instant(nowMicros());
    }

    /** The server's clock, in microseconds since 1970-01-01T00:00:00Z. */
    public long nowMicros() {
        Response response = call(new Request(Codec.NOW));
        if (response.kind != Codec.R_TIME) {
            throw unexpected("now");
        }
        return (Long) response.value;
    }
}
