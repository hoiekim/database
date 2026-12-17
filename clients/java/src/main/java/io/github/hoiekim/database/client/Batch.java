package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * Statements to run as one transaction, sent to the server whole: see
 * {@link Client#batch}.
 *
 * <pre>{@code
 * db.batch(new Batch()
 *         .add(Update.table("accounts").key(List.of(from)).filter(col("balance").ge(amount))
 *                 .set("balance", col("balance").sub(amount)))
 *         .expect(1)
 *         .add(Update.table("accounts").key(List.of(to)).set("balance", col("balance").add(amount)))
 *         .expect(1)
 *         .add(Insert.into("ledger").set("from_id", from).set("to_id", to).set("amount", amount)));
 * }</pre>
 *
 * <p>Immutable: a method returns a new batch.
 */
public final class Batch {
    /** One statement of a batch, and how many rows it must affect, or null. */
    record Item(Request statement, Long expect) {}

    private final List<Item> items;

    /** A batch of no statements. */
    public Batch() {
        this(List.of());
    }

    private Batch(List<Item> items) {
        this.items = items;
    }

    private Batch plus(Item item) {
        return new Batch(Query.plus(items, item));
    }

    /** Adds a statement, to run after those added before it. */
    public Batch add(Statement statement) {
        return plus(new Item(Prepared.request(statement), null));
    }

    /** Adds a prepared statement with the values to run it with, one for each of its {@code param}s, in order. */
    public Batch addPrepared(Prepared prepared, List<?> params) {
        return plus(new Item(Objects.requireNonNull(prepared, "prepared").run(params), null));
    }

    /**
     * Says how many rows the statement added last must affect (a query:
     * return). If it affects any other number the batch stops there with
     * {@link ErrorCode#UNMET}, and nothing of it takes effect. This is how a
     * later statement is made to depend on an earlier one: debit an account
     * {@code filter}ed on its balance and {@code expect(1)}, and the credit
     * after it happens only if the debit did. On a batch of no statements it
     * changes nothing.
     *
     * @throws IllegalArgumentException if {@code rows} is negative
     */
    public Batch expect(long rows) {
        if (rows < 0) {
            throw new IllegalArgumentException("a statement cannot affect " + rows + " rows");
        }
        if (items.isEmpty()) {
            return this;
        }
        List<Item> out = new ArrayList<>(items);
        Item last = out.remove(out.size() - 1);
        out.add(new Item(last.statement(), rows));
        return new Batch(List.copyOf(out));
    }

    /** How many statements it holds. */
    public int size() {
        return items.size();
    }

    public boolean isEmpty() {
        return items.isEmpty();
    }

    /**
     * The statements as one request. A prepared statement's request is made
     * new for it, as a connection takes out of it what the server keeps.
     */
    Request request() {
        List<Item> fresh = new ArrayList<>(items.size());
        for (Item item : items) {
            Request statement = item.statement();
            if (statement.kind == Codec.PREPARED) {
                statement = new Request(Codec.PREPARED, statement.args.clone());
            }
            fresh.add(new Item(statement, item.expect()));
        }
        return new Request(Codec.BATCH, fresh);
    }

    @Override
    public String toString() {
        return "Batch(" + items + ")";
    }
}
