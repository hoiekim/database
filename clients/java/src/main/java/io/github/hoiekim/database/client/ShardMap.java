package io.github.hoiekim.database.client;

import io.github.hoiekim.database.client.Ast.Agg;
import io.github.hoiekim.database.client.Ast.And;
import io.github.hoiekim.database.client.Ast.Arith;
import io.github.hoiekim.database.client.Ast.Assign;
import io.github.hoiekim.database.client.Ast.BoundSpec;
import io.github.hoiekim.database.client.Ast.Branch;
import io.github.hoiekim.database.client.Ast.Call;
import io.github.hoiekim.database.client.Ast.Case;
import io.github.hoiekim.database.client.Ast.Cast;
import io.github.hoiekim.database.client.Ast.Cmp;
import io.github.hoiekim.database.client.Ast.Column;
import io.github.hoiekim.database.client.Ast.ColumnSpec;
import io.github.hoiekim.database.client.Ast.DeleteSpec;
import io.github.hoiekim.database.client.Ast.ExprNode;
import io.github.hoiekim.database.client.Ast.In;
import io.github.hoiekim.database.client.Ast.IndexKey;
import io.github.hoiekim.database.client.Ast.IndexSpec;
import io.github.hoiekim.database.client.Ast.InsertSpec;
import io.github.hoiekim.database.client.Ast.IsNull;
import io.github.hoiekim.database.client.Ast.JoinSpec;
import io.github.hoiekim.database.client.Ast.KeyRangeSpec;
import io.github.hoiekim.database.client.Ast.Like;
import io.github.hoiekim.database.client.Ast.ListOf;
import io.github.hoiekim.database.client.Ast.Lit;
import io.github.hoiekim.database.client.Ast.Neg;
import io.github.hoiekim.database.client.Ast.Not;
import io.github.hoiekim.database.client.Ast.OnConflictSpec;
import io.github.hoiekim.database.client.Ast.Or;
import io.github.hoiekim.database.client.Ast.OrderSpec;
import io.github.hoiekim.database.client.Ast.Param;
import io.github.hoiekim.database.client.Ast.Primary;
import io.github.hoiekim.database.client.Ast.QuerySpec;
import io.github.hoiekim.database.client.Ast.Search;
import io.github.hoiekim.database.client.Ast.Select;
import io.github.hoiekim.database.client.Ast.Subquery;
import io.github.hoiekim.database.client.Ast.TableSpec;
import io.github.hoiekim.database.client.Ast.UpdateSpec;
import io.github.hoiekim.database.client.Ast.Walk;
import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeSet;
import java.util.function.Consumer;

/**
 * A sharded database's shard map: its shards, and how each of its tables
 * is split. It says which shard holds a row, by the hash of its shard key,
 * and where a statement is to run ({@code docs/PROTOCOL.md}, "The shard
 * map" and "A client that sends statements to the shards").
 *
 * <p>A shard key is the leading columns of a table's primary key. Its
 * values are hashed as they are written on the wire, in the form their
 * columns store them in, and each shard holds the keys whose hash ends in
 * the bits of its number.
 */
final class ShardMap {
    /** One more with each change of the tables' keys or of the shards. */
    final long version;
    /** For each shard, by its number: how many low bits of a key's hash say that the key is its own. */
    final int[] bits;
    final Map<String, Split> tables;

    /**
     * How one table is split: the columns of its shard key, the first of its
     * primary key, with their types (none for a reference table, which every
     * shard holds whole); its indexes whose first columns are the shard
     * key's; and all its columns, with their types.
     */
    record Split(List<String> key, List<Type> types, List<String> leading, Map<String, Type> columns) {}

    /**
     * Where a statement is to run: on any one shard where it reads
     * reference tables alone, or no table; on the shards of {@code on},
     * which hold every row it names; or, where {@code every} is set, on
     * every shard, since it does not say which rows it is for by their shard
     * key, or it writes a reference table.
     */
    record Route(boolean every, List<Integer> on) {
        static final Route ANY = new Route(false, List.of());
        static final Route EVERY = new Route(true, List.of());

        /** The route of a statement for the rows these shards hold. */
        static Route of(Collection<Integer> shards) {
            return new Route(false, List.copyOf(new TreeSet<>(shards)));
        }

        boolean any() {
            return !every && on.isEmpty();
        }

        /** Where two statements of a batch run together, or a statement and a query inside it. */
        Route with(Route other) {
            if (any()) {
                return other;
            }
            if (other.any()) {
                return this;
            }
            if (every || other.every) {
                return EVERY;
            }
            List<Integer> both = new ArrayList<>(on);
            both.addAll(other.on);
            return of(both);
        }

        /** The one shard a statement is for, or -1 if it is for none alone. */
        int one() {
            return !every && on.size() == 1 ? on.get(0) : -1;
        }
    }

    private ShardMap(long version, int[] bits, Map<String, Split> tables) {
        this.version = version;
        this.bits = bits;
        this.tables = tables;
    }

    // ------------------------------------------------------------ the hash

    /**
     * The hash of a shard key, over the bytes its values have on the wire:
     * FNV-1a, then mixed, so that keys that differ only in their last byte
     * (numbers in a row) do not share their low bits.
     */
    static int hash(byte[] key) {
        int h = 0x811c9dc5;
        for (byte b : key) {
            h = (h ^ (b & 0xFF)) * 0x01000193;
        }
        h ^= h >>> 16;
        h *= 0x85ebca6b;
        h ^= h >>> 13;
        h *= 0xc2b2ae35;
        return h ^ (h >>> 16);
    }

    /**
     * Whether the shard of this number, which holds the keys whose hash ends
     * in the low {@code bits} bits of its number, holds a key of this hash.
     */
    static boolean holds(int number, int bits, int hash) {
        int low = bits >= 32 ? -1 : (1 << bits) - 1;
        return (hash & low) == (number & low);
    }

    /** The shard that holds a key of this hash, among shards that each hold the low {@code bits[n]} bits of their number {@code n}; -1 for none. */
    static int shardOf(int[] bits, int hash) {
        for (int n = 0; n < bits.length; n++) {
            if (holds(n, bits[n], hash)) {
                return n;
            }
        }
        return -1;
    }

    /**
     * The bytes a value given for a column of a shard key is hashed as, if
     * it is a value of the column's own type; else null. Any other is for
     * the server to make of what it can, and no client can say which shard
     * it falls in.
     */
    static byte[] stored(Type type, Object value) {
        int[] tags = switch (type.tag()) {
            case 1 -> new int[] {Codec.TAG_FALSE, Codec.TAG_TRUE};
            case 2 -> new int[] {Codec.TAG_INT};
            case 5 -> new int[] {Codec.TAG_TEXT};
            case 6 -> new int[] {Codec.TAG_BYTES};
            case 7 -> new int[] {Codec.TAG_UUID};
            case 8 -> new int[] {Codec.TAG_TIMESTAMP};
            case 9 -> new int[] {Codec.TAG_DATE};
            default -> null;
        };
        if (tags == null || value == null || value == UNKNOWN || value instanceof List<?> || value instanceof Map<?, ?>) {
            return null;
        }
        Codec.Writer w = new Codec.Writer();
        try {
            Codec.putValue(w, value);
        } catch (IllegalArgumentException e) {
            return null;
        }
        byte[] bytes = w.toByteArray();
        for (int tag : tags) {
            if ((bytes[0] & 0xFF) == tag) {
                return bytes;
            }
        }
        return null;
    }

    /** The shard that holds the rows whose shard key has these bytes, or -1. */
    int shardOf(byte[] key) {
        return shardOf(bits, hash(key));
    }

    // -------------------------------------------------------------- reading

    private static DbException unreadable() {
        return new DbException(ErrorCode.INVALID_REQUEST, "the shard map is not one this client can read");
    }

    /** A number written in decimal digits alone, at most {@code most}, read unsigned. */
    private static long number(String text, long most) {
        if (text.isEmpty() || !text.chars().allMatch(c -> c >= '0' && c <= '9')) {
            throw unreadable();
        }
        long n;
        try {
            n = Long.parseUnsignedLong(text);
        } catch (NumberFormatException e) {
            throw unreadable();
        }
        if (Long.compareUnsigned(n, most) > 0) {
            throw unreadable();
        }
        return n;
    }

    /** The text's lines, each ended by a line feed (and a carriage return before it is not part of the line), the last perhaps by nothing. */
    static List<String> lines(String text) {
        if (text.isEmpty()) {
            return List.of();
        }
        String body = text.endsWith("\n") ? text.substring(0, text.length() - 1) : text;
        List<String> out = new ArrayList<>();
        for (String line : body.split("\n", -1)) {
            out.add(line.endsWith("\r") ? line.substring(0, line.length() - 1) : line);
        }
        return out;
    }

    /** A name written in hexadecimal, two digits to a byte, of UTF-8. */
    private static String unhex(String text) {
        if (text.length() % 2 != 0) {
            throw unreadable();
        }
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        for (int i = 0; i < text.length(); i += 2) {
            int high = Character.digit(text.charAt(i), 16);
            int low = Character.digit(text.charAt(i + 1), 16);
            if (high < 0 || low < 0) {
                throw unreadable();
            }
            bytes.write(high << 4 | low);
        }
        try {
            return StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes.toByteArray())).toString();
        } catch (CharacterCodingException e) {
            throw unreadable();
        }
    }

    /**
     * Reads the answer to a request for the shard map, and takes from the
     * tables' definitions what the map needs of them: a line {@code map
     * <version>}, a line {@code shards <bits>,<bits>,...}, and for each table
     * a line {@code table <columns of its shard key> <its name, in
     * hexadecimal>}. A line whose first word this client does not know is
     * passed over.
     *
     * @throws DbException with {@link ErrorCode#INVALID_REQUEST} for a map
     *     this client cannot read
     */
    static ShardMap parse(String text, List<TableSpec> definitions) {
        long version = 0;
        int[] bits = new int[0];
        Map<String, Split> tables = new HashMap<>();
        for (String line : lines(text)) {
            int space = line.indexOf(' ');
            if (space < 0) {
                throw unreadable();
            }
            String word = line.substring(0, space);
            String rest = line.substring(space + 1);
            switch (word) {
                case "map" -> version = number(rest, -1L);
                case "shards" -> bits = Arrays.stream(rest.split(",", -1)).mapToInt(b -> (int) number(b, 255)).toArray();
                case "table" -> {
                    int at = rest.indexOf(' ');
                    if (at < 0) {
                        throw unreadable();
                    }
                    long key = number(rest.substring(0, at), -1L);
                    String name = unhex(rest.substring(at + 1));
                    // A table the definitions do not hold was dropped, or
                    // made, between the two answers: it is found when the
                    // map is read again.
                    TableSpec def = definitions.stream().filter(t -> t.name().equals(name)).findFirst().orElse(null);
                    if (def == null) {
                        continue;
                    }
                    List<String> columns = Long.compareUnsigned(key, def.primaryKey().size()) < 0
                            ? def.primaryKey().subList(0, (int) key)
                            : def.primaryKey();
                    List<Type> types = new ArrayList<>();
                    for (String column : columns) {
                        ColumnSpec c = def.column(column);
                        if (c == null) {
                            throw unreadable();
                        }
                        types.add(c.type());
                    }
                    List<String> leading = new ArrayList<>();
                    for (IndexSpec index : def.indexes()) {
                        if (index.textConfig() != null || index.summary() != null
                                || Long.compareUnsigned(index.keys().size(), key) < 0) {
                            continue;
                        }
                        boolean leads = true;
                        for (int i = 0; i < columns.size() && leads; i++) {
                            IndexKey k = index.keys().get(i);
                            leads = !k.each() && k.expr() instanceof Column c && c.table() == null
                                    && c.name().equals(columns.get(i));
                        }
                        if (leads) {
                            leading.add(index.name());
                        }
                    }
                    Map<String, Type> all = new HashMap<>();
                    for (ColumnSpec c : def.columns()) {
                        all.put(c.name(), c.type());
                    }
                    tables.put(name, new Split(List.copyOf(columns), List.copyOf(types), List.copyOf(leading), Map.copyOf(all)));
                }
                default -> {
                    // What a later version says, and this one does not need.
                }
            }
        }
        if (bits.length == 0) {
            throw unreadable();
        }
        return new ShardMap(version, bits, Map.copyOf(tables));
    }

    // -------------------------------------------------------------- routing

    /** What {@link #known} gives for an expression whose value needs a row. */
    private static final Object UNKNOWN = new Object();

    /** The value an expression gives without a row: one written in the statement, or the one given for a parameter. */
    private static Object known(ExprNode expr, List<?> params) {
        if (expr instanceof Lit lit) {
            return lit.value();
        }
        if (expr instanceof Param p && p.n() < params.size()) {
            return params.get((int) p.n());
        }
        return UNKNOWN;
    }

    /** The bytes of the values the first of {@code exprs} give the columns of a shard key, or null. */
    private static byte[] given(Split split, List<ExprNode> exprs, List<?> params) {
        if (exprs.size() < split.key().size()) {
            return null;
        }
        ByteArrayOutputStream key = new ByteArrayOutputStream();
        for (int i = 0; i < split.key().size(); i++) {
            byte[] value = stored(split.types().get(i), known(exprs.get(i), params));
            if (value == null) {
                return null;
            }
            key.writeBytes(value);
        }
        return key.toByteArray();
    }

    private static boolean bounded(BoundSpec bound) {
        return bound.kind() != BoundSpec.Kind.UNBOUNDED;
    }

    /**
     * The ranges a way into a table reads, where they are ranges of keys
     * that begin with the shard key: of its primary key, or of an index that
     * begins with the shard key. Else null.
     */
    private static List<KeyRangeSpec> ranges(Split split, Ast.Access access) {
        if (access instanceof Primary p) {
            return p.ranges();
        }
        if (access instanceof Ast.Index i && split.leading().contains(i.index())) {
            return i.ranges();
        }
        return null;
    }

    /**
     * The shard a run of keys falls in, if the range says so: its bounds
     * begin with the same values for every column of the shard key, each
     * given as it is or as a parameter. Else -1.
     */
    private int fixed(Split split, KeyRangeSpec range, List<?> params) {
        if (!bounded(range.lower()) || !bounded(range.upper())) {
            return -1;
        }
        byte[] key = given(split, range.lower().values(), params);
        if (key == null || !Arrays.equals(key, given(split, range.upper().values(), params))) {
            return -1;
        }
        return shardOf(key);
    }

    /**
     * Whether a way into a table names none: every row by its primary key,
     * as {@code planned()} has it, for which the server may read a range
     * that answers the same.
     */
    static boolean unnamed(Ast.Access access) {
        return access instanceof Primary p && !p.reverse() && p.ranges().size() == 1
                && !bounded(p.ranges().get(0).lower()) && !bounded(p.ranges().get(0).upper());
    }

    /**
     * Whether a value compared with a column of this type is NULL, a value
     * of the column's own type, or a float for a float column: one the
     * comparison takes as it is.
     */
    private static boolean fits(Type type, Object value) {
        if (value == null) {
            return true;
        }
        if (type.tag() == 3) {
            return value instanceof Double || value instanceof Float;
        }
        return stored(type, value) != null;
    }

    /** The column a condition compares, how, and with what value. */
    private record Compared(boolean equal, String column, Object value) {}

    /** The name of a column of the query's own table, not of one it is inside; else null. */
    private static String own(QuerySpec q, ExprNode expr) {
        if (expr instanceof Column c && (c.table() == null || c.table().equals(q.table()) || c.table().equals(q.alias()))) {
            return c.name();
        }
        return null;
    }

    /**
     * The bytes of the shard key a query names by its filter alone, where it
     * names no way in: its filter is a comparison, or an and of
     * comparisons, each of a column of its table with a value of that
     * column's own type, written out or given as a parameter, and some say
     * each column of the shard key = one value. Such a filter fails on no
     * row, so the rows of other shards, which it would leave out, are not
     * read for it. A query that joins is left to every shard. Else null.
     */
    static byte[] keyedByFilter(QuerySpec q, Split split, List<?> params) {
        if (split.key().isEmpty() || !unnamed(q.access()) || !q.joins().isEmpty() || q.unnest() != null || q.filter() == null) {
            return null;
        }
        List<ExprNode> conds = new ArrayList<>();
        List<ExprNode> all = new ArrayList<>(List.of(q.filter()));
        while (!all.isEmpty()) {
            ExprNode e = all.remove(all.size() - 1);
            if (e instanceof And and) {
                all.addAll(and.parts());
            } else {
                conds.add(e);
            }
        }
        List<Compared> compared = new ArrayList<>(conds.size());
        for (ExprNode cond : conds) {
            Compared c;
            if (cond instanceof Cmp cmp) {
                String left = own(q, cmp.left());
                String right = own(q, cmp.right());
                Object value;
                String column;
                if (left != null && right == null) {
                    column = left;
                    value = known(cmp.right(), params);
                } else if (left == null && right != null) {
                    column = right;
                    value = known(cmp.left(), params);
                } else {
                    return null;
                }
                if (value == UNKNOWN) {
                    return null;
                }
                c = new Compared(cmp.op() == CmpOp.EQ || cmp.op() == CmpOp.IS_NOT_DISTINCT_FROM, column, value);
            } else if (cond instanceof IsNull isNull) {
                String column = own(q, isNull.expr());
                if (column == null) {
                    return null;
                }
                c = new Compared(false, column, null);
            } else {
                return null;
            }
            Type type = split.columns().get(c.column());
            if (type == null || !fits(type, c.value())) {
                return null;
            }
            compared.add(c);
        }
        ByteArrayOutputStream key = new ByteArrayOutputStream();
        for (int i = 0; i < split.key().size(); i++) {
            String column = split.key().get(i);
            Compared found = compared.stream().filter(c -> c.equal() && c.column().equals(column)).findFirst().orElse(null);
            byte[] value = found == null ? null : stored(split.types().get(i), found.value());
            if (value == null) {
                return null;
            }
            key.writeBytes(value);
        }
        return key.toByteArray();
    }

    /** Where the rows one query reads are, by its way in. */
    Route ofQuery(QuerySpec q, List<?> params) {
        if (q.table().isEmpty()) {
            return Route.ANY;
        }
        Split split = tables.get(q.table());
        if (split == null) {
            return Route.EVERY;
        }
        if (split.key().isEmpty()) {
            return Route.ANY;
        }
        if (unnamed(q.access())) {
            byte[] key = keyedByFilter(q, split, params);
            int shard = key == null ? -1 : shardOf(key);
            return shard < 0 ? Route.EVERY : Route.of(List.of(shard));
        }
        List<KeyRangeSpec> ranges = ranges(split, q.access());
        if (ranges == null || ranges.isEmpty()) {
            return Route.EVERY;
        }
        List<Integer> shards = new ArrayList<>();
        for (KeyRangeSpec range : ranges) {
            int shard = fixed(split, range, params);
            if (shard < 0) {
                return Route.EVERY;
            }
            shards.add(shard);
        }
        return Route.of(shards);
    }

    /**
     * Where a statement is to run. A statement that names its shard by the
     * key of the rows it is for, with every query inside it either on a
     * reference table or on the same shard by its own key, runs there and
     * costs what it costs on any database. Anything else is for a server
     * that answers for the whole database to take apart.
     */
    @SuppressWarnings("unchecked")
    Route route(Request request, List<?> params) {
        Object[] args = request.args;
        switch (request.kind) {
            case Codec.PREPARED:
                return args[1] instanceof Request statement ? route(statement, (List<?>) args[2]) : Route.EVERY;
            case Codec.BATCH: {
                Route all = Route.ANY;
                for (Batch.Item item : (List<Batch.Item>) args[0]) {
                    all = all.with(route(item.statement(), List.of()));
                }
                return all;
            }
            case Codec.QUERY:
                return withInner(ofQuery((QuerySpec) args[0], params), args[0], params);
            case Codec.UPDATE:
                return withInner(written(((UpdateSpec) args[0]).rows(), params), args[0], params);
            case Codec.DELETE:
                return withInner(written(((DeleteSpec) args[0]).rows(), params), args[0], params);
            case Codec.INSERT:
                return withInner(inserted((InsertSpec) args[0], params), args[0], params);
            case Codec.DESCRIBE:
            case Codec.NOW:
            case Codec.PING:
                return Route.ANY;
            default:
                return Route.EVERY;
        }
    }

    /** Where an update or a delete of these rows runs: a reference table is written on every shard. */
    private Route written(QuerySpec rows, List<?> params) {
        Route route = ofQuery(rows, params);
        return route.any() ? Route.EVERY : route;
    }

    private Route inserted(InsertSpec insert, List<?> params) {
        List<Integer> shards = rowsOf(insert, params);
        return shards == null || shards.isEmpty() ? Route.EVERY : Route.of(shards);
    }

    /**
     * The shard each row of an insert into a table that is split falls in,
     * if every row gives its shard key: each column of it as a value of the
     * column's type, written out or as a parameter. Else null.
     */
    List<Integer> rowsOf(InsertSpec insert, List<?> params) {
        Split split = tables.get(insert.table());
        if (split == null || split.key().isEmpty() || insert.query() != null) {
            return null;
        }
        int[] places = new int[split.key().size()];
        for (int i = 0; i < places.length; i++) {
            places[i] = insert.columns().indexOf(split.key().get(i));
            if (places[i] < 0) {
                return null;
            }
        }
        List<Integer> shards = new ArrayList<>(insert.rows().size());
        for (List<ExprNode> row : insert.rows()) {
            ByteArrayOutputStream key = new ByteArrayOutputStream();
            for (int i = 0; i < places.length; i++) {
                byte[] value = places[i] < row.size() ? stored(split.types().get(i), known(row.get(places[i]), params)) : null;
                if (value == null) {
                    return null;
                }
                key.writeBytes(value);
            }
            int shard = shardOf(key.toByteArray());
            if (shard < 0) {
                return null;
            }
            shards.add(shard);
        }
        return shards;
    }

    /**
     * {@code route}, held to the queries inside the statement: each must be
     * on a reference table, on the one shard the statement is for, or on the
     * shard of the statement's own row, whichever that is.
     */
    private Route withInner(Route route, Object statement, List<?> params) {
        QuerySpec own = statement instanceof QuerySpec q ? q
                : statement instanceof UpdateSpec u ? u.rows()
                : statement instanceof DeleteSpec d ? d.rows()
                : null;
        // Every other table the statement reads: a column of the
        // statement's own table is known for one only if none of these has
        // a column of its name.
        List<String> others = new ArrayList<>();
        innerQueries(statement, q -> others.add(q.table()));
        Route[] all = {route};
        innerQueries(statement, q -> {
            Route inner = ofQuery(q, params);
            if (inner.every() && own != null && follows(q, own, others)) {
                inner = Route.ANY;
            }
            all[0] = all[0].with(inner);
        });
        return all[0];
    }

    /**
     * Whether the rows {@code inner} reads are in the shard of the row of
     * {@code own} it is read for: both tables are split by keys of the same
     * types, and {@code inner} names its shard key by the columns of
     * {@code own}'s shard key, in order. A join on the shard key is this.
     */
    private boolean follows(QuerySpec inner, QuerySpec own, List<String> others) {
        Split theirs = tables.get(inner.table());
        Split ours = tables.get(own.table());
        if (theirs == null || ours == null || theirs.key().isEmpty() || !theirs.types().equals(ours.types())) {
            return false;
        }
        List<KeyRangeSpec> ranges = ranges(theirs, inner.access());
        if (ranges == null || ranges.isEmpty()) {
            return false;
        }
        String ownName = own.alias() != null ? own.alias() : own.table();
        for (KeyRangeSpec range : ranges) {
            for (BoundSpec bound : List.of(range.lower(), range.upper())) {
                if (!bounded(bound) || bound.values().size() < ours.key().size()) {
                    return false;
                }
                for (int i = 0; i < ours.key().size(); i++) {
                    if (!ofOwn(bound.values().get(i), ours.key().get(i), ownName, inner.table(), others)) {
                        return false;
                    }
                }
            }
        }
        return true;
    }

    /**
     * Whether an expression is the named column of the statement's own
     * table, and of no other it reads: the bounds of a query inside it are
     * worked out for each of its rows, before any row of the query's own is
     * read.
     */
    private boolean ofOwn(ExprNode expr, String column, String ownName, String innerTable, List<String> others) {
        if (!(expr instanceof Column c) || !c.name().equals(column)) {
            return false;
        }
        if (c.table() != null) {
            return c.table().equals(ownName);
        }
        for (String other : others) {
            if (other.equals(innerTable)) {
                continue;
            }
            Split split = tables.get(other);
            if (split == null || split.columns().containsKey(c.name())) {
                return false;
            }
        }
        return true;
    }

    /**
     * Calls {@code f} with every query inside a statement beside the one that
     * names its rows: those it joins, and those in its expressions, at any
     * depth.
     */
    static void innerQueries(Object statement, Consumer<QuerySpec> f) {
        if (statement instanceof QuerySpec q) {
            inside(q, f);
        } else if (statement instanceof UpdateSpec u) {
            inside(u.rows(), f);
            for (Assign assign : u.set()) {
                inExpr(assign.value(), f);
            }
            selects(u.returning(), f);
        } else if (statement instanceof DeleteSpec d) {
            inside(d.rows(), f);
            selects(d.returning(), f);
        } else if (statement instanceof InsertSpec i) {
            if (i.query() == null) {
                for (List<ExprNode> row : i.rows()) {
                    for (ExprNode e : row) {
                        inExpr(e, f);
                    }
                }
            } else {
                f.accept(i.query());
                inside(i.query(), f);
            }
            if (i.onConflict().kind() == OnConflictSpec.Kind.UPDATE) {
                for (Assign assign : i.onConflict().set()) {
                    inExpr(assign.value(), f);
                }
                inExpr(i.onConflict().filter(), f);
            }
            selects(i.returning(), f);
        }
    }

    private static void selects(List<Select> selects, Consumer<QuerySpec> f) {
        for (Select select : selects) {
            inExpr(select.expr(), f);
        }
    }

    /** The queries inside a query: see {@link #innerQueries}. */
    private static void inside(QuerySpec q, Consumer<QuerySpec> f) {
        List<KeyRangeSpec> ranges = q.access() instanceof Primary p ? p.ranges()
                : q.access() instanceof Ast.Index i ? i.ranges()
                : List.of();
        for (KeyRangeSpec range : ranges) {
            for (BoundSpec bound : List.of(range.lower(), range.upper())) {
                if (bounded(bound)) {
                    for (ExprNode e : bound.values()) {
                        inExpr(e, f);
                    }
                }
            }
        }
        if (q.access() instanceof Walk w) {
            for (List<ExprNode> key : w.start()) {
                for (ExprNode e : key) {
                    inExpr(e, f);
                }
            }
            inExpr(w.prune(), f);
            inExpr(w.stop(), f);
        } else if (q.access() instanceof Search s) {
            for (ExprNode e : s.prefix()) {
                inExpr(e, f);
            }
            inExpr(s.query(), f);
        }
        for (JoinSpec join : q.joins()) {
            f.accept(join.query());
            inside(join.query(), f);
        }
        if (q.unnest() != null) {
            inExpr(q.unnest().expr(), f);
        }
        inExpr(q.filter(), f);
        for (ExprNode e : q.groupBy()) {
            inExpr(e, f);
        }
        inExpr(q.having(), f);
        for (OrderSpec order : q.orderBy()) {
            inExpr(order.expr(), f);
        }
        selects(q.select(), f);
    }

    /** The queries in an expression, and inside them. */
    private static void inExpr(ExprNode e, Consumer<QuerySpec> f) {
        if (e instanceof Subquery s) {
            f.accept(s.query());
            inside(s.query(), f);
        } else if (e instanceof Not n) {
            inExpr(n.expr(), f);
        } else if (e instanceof IsNull n) {
            inExpr(n.expr(), f);
        } else if (e instanceof Neg n) {
            inExpr(n.expr(), f);
        } else if (e instanceof Cast c) {
            inExpr(c.expr(), f);
        } else if (e instanceof And a) {
            a.parts().forEach(p -> inExpr(p, f));
        } else if (e instanceof Or o) {
            o.parts().forEach(p -> inExpr(p, f));
        } else if (e instanceof ListOf l) {
            l.items().forEach(p -> inExpr(p, f));
        } else if (e instanceof Call c) {
            c.args().forEach(p -> inExpr(p, f));
        } else if (e instanceof Cmp c) {
            inExpr(c.left(), f);
            inExpr(c.right(), f);
        } else if (e instanceof Arith a) {
            inExpr(a.left(), f);
            inExpr(a.right(), f);
        } else if (e instanceof In i) {
            inExpr(i.expr(), f);
            inExpr(i.list(), f);
        } else if (e instanceof Like l) {
            inExpr(l.expr(), f);
            inExpr(l.pattern(), f);
        } else if (e instanceof Case c) {
            for (Branch branch : c.branches()) {
                inExpr(branch.when(), f);
                inExpr(branch.then(), f);
            }
            inExpr(c.otherwise(), f);
        } else if (e instanceof Agg a) {
            inExpr(a.arg(), f);
            inExpr(a.filter(), f);
        }
    }
}
