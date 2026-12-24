// A sharded database, as its client sees it: one database, whose
// statements the client sends each to the shard that has its rows.
//
// A sharded database is made of shards, each a database on some server of
// a cluster. A connection that names the database itself reaches a server
// that answers for all of it, at the price of that server sending each
// statement on. So a client that is told the database is sharded (the
// server's name in its answer to the greeting says so) asks once for its
// map, which says how many shards there are and which columns of each
// table decide a row's shard, and from then on sends a statement that
// names those columns straight to its shard: it then costs what it costs
// on any database. Whatever names no one shard still goes to the server
// the client is connected to, which answers for the whole database. A
// transaction is begun on each shard a statement of it comes to, and its
// statements go straight to their shards too (Across.cs).
//
// A shard that is sent a row that is not its own, or a statement for rows
// by a key that is not its own, refuses it (ErrorCode.WrongShard): the map
// changed, as a split changes it. The client reads the map again, and the
// statement goes the long way that once.
//
// Where a statement goes is decided by the rules of the server's
// protocol/src/shard.rs, which this follows rule for rule: where they do
// not say one shard, the statement goes to the database itself, which is
// always right, only slower.

using System;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client;

/// <summary>Where a statement of a sharded database is to run.</summary>
internal sealed class Route
{
    /// <summary>On any one shard: it reads reference tables alone, or no table.</summary>
    public static readonly Route Any = new(null);

    /// <summary>On every shard: it does not say which rows it is for by their shard key, or it writes a reference table.</summary>
    public static readonly Route Every = new(null);

    private Route(SortedSet<uint>? shards) => Shards = shards;

    /// <summary>The shards that hold every row it names; null for <see cref="Any"/> and <see cref="Every"/>.</summary>
    public SortedSet<uint>? Shards { get; }

    public static Route On(IEnumerable<uint> shards) => new(new SortedSet<uint>(shards));

    /// <summary>Where two statements run together, or a statement and a query inside it.</summary>
    public Route With(Route other)
    {
        if (ReferenceEquals(this, Any))
        {
            return other;
        }
        if (ReferenceEquals(other, Any))
        {
            return this;
        }
        return Shards is null || other.Shards is null ? Every : On(Shards.Concat(other.Shards));
    }

    /// <summary>The one shard a statement is for, if it is for one.</summary>
    public uint? One => Shards is { Count: 1 } ? Shards.Min : null;
}

/// <summary>How one table of a sharded database is split.</summary>
/// <param name="Key">The columns of its shard key, the first of its primary key, with their types; none for a reference table, which every shard holds whole.</param>
/// <param name="Leading">Its indexes whose first columns are the shard key's.</param>
/// <param name="Columns">All its columns, with their types.</param>
internal sealed record Split(IReadOnlyList<(string Column, ColumnType Type)> Key, IReadOnlyList<string> Leading, IReadOnlyList<(string Column, ColumnType Type)> Columns);

/// <summary>A sharded database's shard map: its shards, and how each of its tables is split.</summary>
internal sealed class ShardMap
{
    private ShardMap(ulong version, byte[] bits, Dictionary<string, Split> tables)
    {
        Version = version;
        Bits = bits;
        Tables = tables;
    }

    /// <summary>One more with each change of the tables' keys or of the shards.</summary>
    public ulong Version { get; }

    /// <summary>For each shard, by its number: how many low bits of a key's hash say that the key is its own.</summary>
    public IReadOnlyList<byte> Bits { get; }

    public IReadOnlyDictionary<string, Split> Tables { get; }

    /// <summary>
    /// The hash of a shard key: FNV-1a over the bytes its values have on the
    /// wire, then mixed, so that keys that differ only in their last byte
    /// (numbers in a row) do not share their low bits.
    /// </summary>
    public static uint Hash(IReadOnlyList<object?> key)
    {
        var w = new Writer();
        foreach (object? value in key)
        {
            Codec.PutValue(w, value);
        }
        uint h = 0x811c9dc5;
        foreach (byte b in w.ToArray())
        {
            h = unchecked((h ^ b) * 0x01000193);
        }
        h ^= h >> 16;
        h = unchecked(h * 0x85ebca6b);
        h ^= h >> 13;
        h = unchecked(h * 0xc2b2ae35);
        return h ^ (h >> 16);
    }

    /// <summary>Whether the shard of this number, which holds the keys whose hash ends in the low <paramref name="bits"/> bits of its number, holds a key of this hash.</summary>
    public static bool Holds(uint number, byte bits, uint hash) => (hash & Low(bits)) == (number & Low(bits));

    private static uint Low(byte bits) => bits >= 32 ? uint.MaxValue : (1u << bits) - 1;

    /// <summary>The shard that holds a key of this hash, among shards that each hold the low <c>bits[n]</c> bits of their number <c>n</c>.</summary>
    public static uint? ShardOf(IReadOnlyList<byte> bits, uint hash)
    {
        for (uint n = 0; n < bits.Count; n++)
        {
            if (Holds(n, bits[(int)n], hash))
            {
                return n;
            }
        }
        return null;
    }

    /// <summary>The shard that holds the rows whose shard key has these values.</summary>
    public uint? ShardOf(IReadOnlyList<object?> key) => ShardOf(Bits, Hash(key));

    /// <summary>
    /// The value a column of a shard key holds when it is given
    /// <paramref name="value"/>, if that can be said without the server: a
    /// value of the column's own type. Any other is for the server to make of
    /// what it can, and no client can say which shard it falls in.
    /// </summary>
    public static bool Stored(ColumnType type, object? value) =>
        type is ColumnType.Primitive primitive && primitive.Kind switch
        {
            PrimitiveType.Bool => value is bool,
            PrimitiveType.Int => value is long,
            PrimitiveType.Text => value is string,
            PrimitiveType.Bytes => value is byte[],
            PrimitiveType.Uuid => value is Guid,
            PrimitiveType.Timestamp => value is Timestamp,
            PrimitiveType.Date => value is CalendarDate,
            _ => false,
        };

    private static DbException Bad() => new(ErrorCode.InvalidRequest, "the shard map is not one this client can read");

    /// <summary>
    /// Reads the answer to <see cref="ShardRequest.Map"/>, a line <c>map
    /// &lt;version&gt;</c>, a line <c>shards &lt;bits&gt;,&lt;bits&gt;,...</c>, and for each
    /// table a line <c>table &lt;columns of its shard key&gt; &lt;its name, in
    /// hexadecimal&gt;</c>, and takes from the tables' definitions what the map
    /// needs of them.
    /// </summary>
    public static ShardMap Parse(string text, IReadOnlyList<TableSpec> tables)
    {
        ulong version = 0;
        byte[] bits = [];
        var split = new Dictionary<string, Split>();
        string[] lines = text.Split('\n');
        // A line feed ends each line: none follows the last.
        int count = lines[^1].Length == 0 ? lines.Length - 1 : lines.Length;
        for (int i = 0; i < count; i++)
        {
            string line = lines[i].EndsWith('\r') ? lines[i][..^1] : lines[i];
            int space = line.IndexOf(' ');
            if (space < 0)
            {
                throw Bad();
            }
            string rest = line[(space + 1)..];
            switch (line[..space])
            {
                case "map":
                    if (!ulong.TryParse(rest, NumberStyles.None, CultureInfo.InvariantCulture, out version))
                    {
                        throw Bad();
                    }
                    break;
                case "shards":
                    bits = rest.Split(',').Select(n => byte.TryParse(n, NumberStyles.None, CultureInfo.InvariantCulture, out byte b) ? b : throw Bad()).ToArray();
                    break;
                case "table":
                    {
                        int at = rest.IndexOf(' ');
                        if (at < 0 || !ulong.TryParse(rest[..at], NumberStyles.None, CultureInfo.InvariantCulture, out ulong key))
                        {
                            throw Bad();
                        }
                        string name = Unhex(rest[(at + 1)..]);
                        // A table the definitions do not hold was dropped, or
                        // made, between the two answers: it is found when the
                        // map is read again.
                        if (tables.FirstOrDefault(t => t.Name == name) is not TableSpec def)
                        {
                            continue;
                        }
                        string[] columns = def.PrimaryKey.Take((int)Math.Min(key, (ulong)def.PrimaryKey.Count)).ToArray();
                        (string, ColumnType)[] typed = columns.Select(column => (column, def.Columns.FirstOrDefault(c => c.Name == column)?.Type ?? throw Bad())).ToArray();
                        string[] leading = def.Indexes
                            .Where(index => index.Kind is IndexKind.Ordered
                                && (ulong)index.Keys.Count >= key
                                && index.Keys.Zip(columns).All(pair => !pair.First.Each && pair.First.Expr is ExprNode.Column { Table: null } c && c.Name == pair.Second))
                            .Select(index => index.Name)
                            .ToArray();
                        split[name] = new Split(typed, leading, def.Columns.Select(c => (c.Name, c.Type)).ToArray());
                        break;
                    }
                default:
                    // What a later version says, and this one does not need.
                    break;
            }
        }
        if (bits.Length == 0)
        {
            throw Bad();
        }
        return new ShardMap(version, bits, split);
    }

    private static string Unhex(string text)
    {
        if (text.Length % 2 != 0)
        {
            throw Bad();
        }
        byte[] bytes = new byte[text.Length / 2];
        for (int i = 0; i < bytes.Length; i++)
        {
            if (!byte.TryParse(text.AsSpan(2 * i, 2), NumberStyles.AllowHexSpecifier, CultureInfo.InvariantCulture, out bytes[i]))
            {
                throw Bad();
            }
        }
        try
        {
            return Values.Utf8.GetString(bytes);
        }
        catch (DecoderFallbackException)
        {
            throw Bad();
        }
    }

    /// <summary>The value an expression gives without a row: one written in the statement, or the one given for a parameter.</summary>
    private static bool Known(ExprNode expr, IReadOnlyList<object?> parameters, out object? value)
    {
        switch (expr)
        {
            case ExprNode.Constant c:
                value = c.Value;
                return true;
            case ExprNode.Param p when p.N < parameters.Count:
                value = parameters[(int)p.N];
                return true;
            default:
                value = null;
                return false;
        }
    }

    /// <summary>The values the first of <paramref name="exprs"/> give the columns of a shard key.</summary>
    private static object?[]? Given(Split split, IReadOnlyList<ExprNode> exprs, IReadOnlyList<object?> parameters)
    {
        if (exprs.Count < split.Key.Count)
        {
            return null;
        }
        object?[] key = new object?[split.Key.Count];
        for (int i = 0; i < key.Length; i++)
        {
            if (!Known(exprs[i], parameters, out key[i]) || !Stored(split.Key[i].Type, key[i]))
            {
                return null;
            }
        }
        return key;
    }

    private static bool Same(object? a, object? b) => a is byte[] x && b is byte[] y ? x.AsSpan().SequenceEqual(y) : Equals(a, b);

    private static IReadOnlyList<ExprNode>? Ends(BoundSpec bound) => bound switch
    {
        BoundSpec.Included included => included.Values,
        BoundSpec.Excluded excluded => excluded.Values,
        _ => null,
    };

    /// <summary>
    /// The shard a run of keys falls in, if the range says so: its bounds
    /// begin with the same values for every column of the shard key, each
    /// given as it is or as a parameter.
    /// </summary>
    private uint? Fixed(Split split, KeyRangeSpec range, IReadOnlyList<object?> parameters)
    {
        if (Ends(range.Lower) is not { } lower || Ends(range.Upper) is not { } upper)
        {
            return null;
        }
        if (Given(split, lower, parameters) is not { } key || Given(split, upper, parameters) is not { } last)
        {
            return null;
        }
        for (int i = 0; i < key.Length; i++)
        {
            if (!Same(key[i], last[i]))
            {
                return null;
            }
        }
        return ShardOf(key);
    }

    /// <summary>Whether a query names no way in: every key of its primary key, in order, as <c>Planned</c> gives it.</summary>
    private static bool Unnamed(AccessSpec access) =>
        access is AccessSpec.Primary { Reverse: false } primary
            && primary.Ranges.Count == 1
            && primary.Ranges[0].Lower is BoundSpec.Unbounded
            && primary.Ranges[0].Upper is BoundSpec.Unbounded;

    /// <summary>
    /// The shard key a query names by its filter alone, where it names no
    /// way in: its filter is a comparison, or an <c>and</c> of comparisons,
    /// each of a column of its table with a value of that column's own type,
    /// written out or given as a parameter, and some say each column of the
    /// shard key <c>=</c> one value. Such a filter fails on no row, so the
    /// rows of other shards, which it would leave out, are not read for it.
    /// A query that joins is left to every shard.
    /// </summary>
    public static object?[]? KeyedByFilter(QuerySpec q, IReadOnlyList<(string Column, ColumnType Type)> key, Func<string, ColumnType?> typeOf, IReadOnlyList<object?> parameters)
    {
        if (key.Count == 0 || !Unnamed(q.Access) || q.Joins.Count > 0 || q.Unnest is not null || q.Filter is null)
        {
            return null;
        }
        var conditions = new List<ExprNode>();
        var all = new List<ExprNode> { q.Filter };
        while (all.Count > 0)
        {
            ExprNode expr = all[^1];
            all.RemoveAt(all.Count - 1);
            if (expr is ExprNode.And and)
            {
                all.AddRange(and.Parts);
            }
            else
            {
                conditions.Add(expr);
            }
        }
        // Each condition, as the column it compares, how, and with what: a
        // column of this table only, not one of a query it is inside.
        string? Own(ExprNode expr) =>
            expr is ExprNode.Column c && (c.Table is null || c.Table == q.Table || c.Table == q.Alias) ? c.Name : null;
        var compared = new List<(CmpOp? Op, string Column, object? Value)>(conditions.Count);
        foreach (ExprNode condition in conditions)
        {
            CmpOp? op;
            string column;
            object? value;
            switch (condition)
            {
                case ExprNode.Cmp cmp when Own(cmp.Left) is string left && Own(cmp.Right) is null:
                    if (!Known(cmp.Right, parameters, out value))
                    {
                        return null;
                    }
                    (op, column) = (cmp.Op, left);
                    break;
                case ExprNode.Cmp cmp when Own(cmp.Left) is null && Own(cmp.Right) is string right:
                    if (!Known(cmp.Left, parameters, out value))
                    {
                        return null;
                    }
                    (op, column) = (cmp.Op, right);
                    break;
                case ExprNode.IsNull isNull when Own(isNull.Expr) is string nulled:
                    (op, column, value) = (null, nulled, null);
                    break;
                default:
                    return null;
            }
            if (typeOf(column) is not { } type)
            {
                return null;
            }
            if (value is not null && !Stored(type, value) && !(type == ColumnType.Float && value is double))
            {
                return null;
            }
            compared.Add((op, column, value));
        }
        object?[] values = new object?[key.Count];
        for (int i = 0; i < key.Count; i++)
        {
            int at = compared.FindIndex(c => c.Op is CmpOp.Eq or CmpOp.IsNotDistinctFrom && c.Column == key[i].Column);
            if (at < 0 || !Stored(key[i].Type, compared[at].Value))
            {
                return null;
            }
            values[i] = compared[at].Value;
        }
        return values;
    }

    /// <summary>The ranges a query reads by, if they are of its primary key or of an index that begins with the shard key.</summary>
    private static IReadOnlyList<KeyRangeSpec>? Ranges(Split split, AccessSpec access) => access switch
    {
        AccessSpec.Primary primary => primary.Ranges,
        AccessSpec.Index index when split.Leading.Contains(index.Name) => index.Ranges,
        _ => null,
    };

    /// <summary>Where the rows one query reads are, by its way in.</summary>
    private Route OfQuery(QuerySpec q, IReadOnlyList<object?> parameters)
    {
        if (q.Table.Length == 0)
        {
            return Route.Any;
        }
        if (!Tables.TryGetValue(q.Table, out Split? split))
        {
            return Route.Every;
        }
        if (split.Key.Count == 0)
        {
            return Route.Any;
        }
        if (Unnamed(q.Access))
        {
            ColumnType? TypeOf(string name) => split.Columns.FirstOrDefault(column => column.Column == name).Type;
            return KeyedByFilter(q, split.Key, TypeOf, parameters) is { } key && ShardOf(key) is uint one ? Route.On([one]) : Route.Every;
        }
        if (Ranges(split, q.Access) is not { } ranges)
        {
            return Route.Every;
        }
        var shards = new SortedSet<uint>();
        foreach (KeyRangeSpec range in ranges)
        {
            if (Fixed(split, range, parameters) is not uint shard)
            {
                return Route.Every;
            }
            shards.Add(shard);
        }
        return shards.Count == 0 ? Route.Every : Route.On(shards);
    }

    /// <summary>
    /// Where a statement is to run. A statement that names its shard by the
    /// key of the rows it is for, with every query inside it either on a
    /// reference table or on the same shard by its own key, runs there and
    /// costs what it costs on any database. Anything else is for a server
    /// that answers for the whole database to take apart.
    /// </summary>
    public Route RouteOf(Request statement, IReadOnlyList<object?> parameters) => statement switch
    {
        Request.Prepared { Statement: { } inner } prepared => RouteOf(inner, prepared.Params),
        Request.Batch batch => batch.Items.Aggregate(Route.Any, (route, item) => route.With(RouteOf(item.Statement, []))),
        Request.Query q => WithInner(OfQuery(q.Spec, parameters), statement, parameters),
        Request.Update u => WithInner(Written(u.Spec.Rows, parameters), statement, parameters),
        Request.Delete d => WithInner(Written(d.Spec.Rows, parameters), statement, parameters),
        Request.Insert i => WithInner(Inserted(i.Spec, parameters), statement, parameters),
        Request.Describe or Request.Now or Request.Ping => Route.Any,
        _ => Route.Every,
    };

    /// <summary>Where an update or a delete of these rows runs: a reference table is written on every shard.</summary>
    private Route Written(QuerySpec rows, IReadOnlyList<object?> parameters)
    {
        Route route = OfQuery(rows, parameters);
        return ReferenceEquals(route, Route.Any) ? Route.Every : route;
    }

    private Route Inserted(InsertSpec insert, IReadOnlyList<object?> parameters) =>
        RowsOf(insert, parameters) is { Count: > 0 } shards ? Route.On(shards) : Route.Every;

    /// <summary>
    /// The shard each row of an insert into a table that is split falls in,
    /// if every row gives its shard key: each column of it as a value of the
    /// column's type, written out or as a parameter.
    /// </summary>
    public List<uint>? RowsOf(InsertSpec insert, IReadOnlyList<object?> parameters)
    {
        if (!Tables.TryGetValue(insert.Table, out Split? split) || split.Key.Count == 0 || insert.Source is not InsertSource.Rows rows)
        {
            return null;
        }
        int[] places = new int[split.Key.Count];
        for (int i = 0; i < places.Length; i++)
        {
            places[i] = IndexOf(insert.Columns, split.Key[i].Column);
            if (places[i] < 0)
            {
                return null;
            }
        }
        var shards = new List<uint>();
        foreach (IReadOnlyList<ExprNode> row in rows.Values)
        {
            object?[] key = new object?[places.Length];
            for (int i = 0; i < key.Length; i++)
            {
                if (places[i] >= row.Count || !Known(row[places[i]], parameters, out key[i]) || !Stored(split.Key[i].Type, key[i]))
                {
                    return null;
                }
            }
            if (ShardOf(key) is not uint shard)
            {
                return null;
            }
            shards.Add(shard);
        }
        return shards;
    }

    private static int IndexOf(IReadOnlyList<string> names, string name)
    {
        for (int i = 0; i < names.Count; i++)
        {
            if (names[i] == name)
            {
                return i;
            }
        }
        return -1;
    }

    /// <summary>The query that names the rows of a statement, for a query, an update or a delete.</summary>
    private static QuerySpec? Own(Request statement) => statement switch
    {
        Request.Query q => q.Spec,
        Request.Update u => u.Spec.Rows,
        Request.Delete d => d.Spec.Rows,
        _ => null,
    };

    /// <summary>
    /// <paramref name="route"/>, held to the queries inside the statement:
    /// each must be on a reference table, on the one shard the statement is
    /// for, or on the shard of the statement's own row, whichever that is.
    /// </summary>
    private Route WithInner(Route route, Request statement, IReadOnlyList<object?> parameters)
    {
        QuerySpec? own = Own(statement);
        var inner = new List<QuerySpec>();
        InnerQueries(statement, inner.Add);
        // Every other table the statement reads: a column of the statement's
        // own table is known for one only if none of these has a column of
        // its name.
        string[] others = inner.Select(q => q.Table).ToArray();
        Route all = route;
        foreach (QuerySpec q in inner)
        {
            Route its = OfQuery(q, parameters);
            if (ReferenceEquals(its, Route.Every) && own is not null && Follows(q, own, others))
            {
                its = Route.Any;
            }
            all = all.With(its);
        }
        return all;
    }

    /// <summary>
    /// Whether the rows <paramref name="inner"/> reads are in the shard of
    /// the row of <paramref name="own"/> it is read for: both tables are
    /// split by keys of the same types, and <paramref name="inner"/> names
    /// its shard key by the columns of <paramref name="own"/>'s shard key, in
    /// order. A join on the shard key is this.
    /// </summary>
    private bool Follows(QuerySpec inner, QuerySpec own, IReadOnlyList<string> others)
    {
        if (!Tables.TryGetValue(inner.Table, out Split? theirs) || !Tables.TryGetValue(own.Table, out Split? ours))
        {
            return false;
        }
        if (theirs.Key.Count == 0 || theirs.Key.Count != ours.Key.Count || theirs.Key.Zip(ours.Key).Any(pair => pair.First.Type != pair.Second.Type))
        {
            return false;
        }
        if (Ranges(theirs, inner.Access) is not { } ranges)
        {
            return false;
        }
        // A column of the statement's own table, and of no other it reads:
        // the bounds of a query inside it are worked out for each of its
        // rows, before any row of the query's own is read.
        bool OfOwn(ExprNode expr, string column) =>
            expr is ExprNode.Column c && c.Name == column && (c.Table is string table
                ? table == (own.Alias ?? own.Table)
                : !others.Where(other => other != inner.Table).Any(other => !Tables.TryGetValue(other, out Split? split) || split.Columns.Any(column => column.Column == c.Name)));
        bool Begins(IReadOnlyList<ExprNode>? exprs) =>
            exprs is not null && exprs.Count >= ours.Key.Count && exprs.Zip(ours.Key).All(pair => OfOwn(pair.First, pair.Second.Column));
        return ranges.Count > 0 && ranges.All(range => Begins(Ends(range.Lower)) && Begins(Ends(range.Upper)));
    }

    /// <summary>
    /// Calls <paramref name="f"/> with every query inside a statement beside
    /// the one that names its rows: those it joins, and those in its
    /// expressions, at any depth.
    /// </summary>
    public static void InnerQueries(Request statement, Action<QuerySpec> f)
    {
        switch (statement)
        {
            case Request.Query q:
                Inside(q.Spec, f);
                break;
            case Request.Update u:
                Inside(u.Spec.Rows, f);
                foreach (AssignSpec assign in u.Spec.Set)
                {
                    InExpr(assign.Value, f);
                }
                Selects(u.Spec.Returning, f);
                break;
            case Request.Delete d:
                Inside(d.Spec.Rows, f);
                Selects(d.Spec.Returning, f);
                break;
            case Request.Insert i:
                switch (i.Spec.Source)
                {
                    case InsertSource.Rows rows:
                        foreach (ExprNode e in rows.Values.SelectMany(row => row))
                        {
                            InExpr(e, f);
                        }
                        break;
                    case InsertSource.FromQuery from:
                        f(from.Query);
                        Inside(from.Query, f);
                        break;
                }
                if (i.Spec.OnConflict is OnConflictSpec.DoUpdate update)
                {
                    foreach (AssignSpec assign in update.Set)
                    {
                        InExpr(assign.Value, f);
                    }
                    if (update.Filter is not null)
                    {
                        InExpr(update.Filter, f);
                    }
                }
                Selects(i.Spec.Returning, f);
                break;
        }
    }

    private static void Selects(IReadOnlyList<SelectSpec> selects, Action<QuerySpec> f)
    {
        foreach (SelectSpec select in selects)
        {
            InExpr(select.Expr, f);
        }
    }

    /// <summary>The queries inside a query: see <see cref="InnerQueries"/>.</summary>
    private static void Inside(QuerySpec q, Action<QuerySpec> f)
    {
        void Bounds(IReadOnlyList<KeyRangeSpec> ranges)
        {
            foreach (KeyRangeSpec range in ranges)
            {
                foreach (ExprNode e in (Ends(range.Lower) ?? []).Concat(Ends(range.Upper) ?? []))
                {
                    InExpr(e, f);
                }
            }
        }
        switch (q.Access)
        {
            case AccessSpec.Primary primary:
                Bounds(primary.Ranges);
                break;
            case AccessSpec.Index index:
                Bounds(index.Ranges);
                break;
            case AccessSpec.Walk walk:
                foreach (ExprNode e in walk.Start.SelectMany(start => start))
                {
                    InExpr(e, f);
                }
                if (walk.Prune is not null)
                {
                    InExpr(walk.Prune, f);
                }
                if (walk.Stop is not null)
                {
                    InExpr(walk.Stop, f);
                }
                break;
            case AccessSpec.Search search:
                foreach (ExprNode e in search.Prefix)
                {
                    InExpr(e, f);
                }
                InExpr(search.Query, f);
                break;
        }
        foreach (JoinSpec join in q.Joins)
        {
            f(join.Query);
            Inside(join.Query, f);
        }
        if (q.Unnest is not null)
        {
            InExpr(q.Unnest.Expr, f);
        }
        if (q.Filter is not null)
        {
            InExpr(q.Filter, f);
        }
        foreach (ExprNode e in q.GroupBy)
        {
            InExpr(e, f);
        }
        if (q.Having is not null)
        {
            InExpr(q.Having, f);
        }
        foreach (OrderSpec order in q.OrderBy)
        {
            InExpr(order.Expr, f);
        }
        Selects(q.Select, f);
    }

    /// <summary>The queries in an expression, and those inside them.</summary>
    private static void InExpr(ExprNode expr, Action<QuerySpec> f)
    {
        void Each(IEnumerable<ExprNode?> parts)
        {
            foreach (ExprNode? part in parts)
            {
                if (part is not null)
                {
                    InExpr(part, f);
                }
            }
        }
        switch (expr)
        {
            case ExprNode.Subquery s:
                f(s.Query);
                Inside(s.Query, f);
                break;
            case ExprNode.Not n:
                Each([n.Expr]);
                break;
            case ExprNode.IsNull n:
                Each([n.Expr]);
                break;
            case ExprNode.Neg n:
                Each([n.Expr]);
                break;
            case ExprNode.Cast c:
                Each([c.Expr]);
                break;
            case ExprNode.And a:
                Each(a.Parts);
                break;
            case ExprNode.Or o:
                Each(o.Parts);
                break;
            case ExprNode.List l:
                Each(l.Items);
                break;
            case ExprNode.Call c:
                Each(c.Args);
                break;
            case ExprNode.Cmp c:
                Each([c.Left, c.Right]);
                break;
            case ExprNode.Arith a:
                Each([a.Left, a.Right]);
                break;
            case ExprNode.In i:
                Each([i.Expr, i.Items]);
                break;
            case ExprNode.Like l:
                Each([l.Expr, l.Pattern]);
                break;
            case ExprNode.Case c:
                Each(c.Branches.SelectMany(branch => new[] { branch.When, branch.Then }));
                Each([c.Otherwise]);
                break;
            case ExprNode.Agg a:
                Each([a.Arg, a.Filter]);
                break;
        }
    }
}

/// <summary>What a client keeps of the sharded database it is connected to.</summary>
internal sealed class Shards
{
    private ShardMap _map;

    /// <summary>The connections to each shard this client has sent something, by its number.</summary>
    private readonly Dictionary<uint, Pool> _pools = [];

    /// <summary>Which shard is next asked what any shard can answer.</summary>
    private int _next;

    private Shards(ShardMap map) => _map = map;

    public ShardMap Map => Volatile.Read(ref _map);

    /// <summary>Reads the database's map through <paramref name="whole"/>, the connections to the database itself.</summary>
    public static async Task<Shards> ReadAsync(Pool whole, CancellationToken cancellationToken) =>
        new(await ReadMapAsync(whole, cancellationToken).ConfigureAwait(false));

    /// <summary>Reads the map again: a shard has said that the one kept is old.</summary>
    public async Task ReadAgainAsync(Pool whole, CancellationToken cancellationToken)
    {
        ShardMap map = await ReadMapAsync(whole, cancellationToken).ConfigureAwait(false);
        Volatile.Write(ref _map, map);
    }

    private static Task<ShardMap> ReadMapAsync(Pool whole, CancellationToken cancellationToken) =>
        whole.WithAsync(async conn =>
        {
            string text = await conn.CallAsync(new Request.Shard(new ShardRequest.Map()), cancellationToken).ConfigureAwait(false) is Response.Text map
                ? map.Value
                : throw new DbException(ErrorCode.Internal, "the server gave no shard map");
            IReadOnlyList<TableSpec> tables = await conn.CallAsync(new Request.Describe(), cancellationToken).ConfigureAwait(false) is Response.Tables described
                ? described.List
                : throw new DbException(ErrorCode.Internal, "the server gave no tables with its shard map");
            return ShardMap.Parse(text, tables);
        }, cancellationToken);

    /// <summary>
    /// The shard a request can be sent straight to, if there is one: the one
    /// that holds every row it names, or any shard for what reads only
    /// tables that every shard holds whole.
    /// </summary>
    public uint? ShardFor(Request request)
    {
        ShardMap map = Map;
        Route route = map.RouteOf(request, []);
        if (ReferenceEquals(route, Route.Any))
        {
            return unchecked((uint)Interlocked.Increment(ref _next) - 1) % (uint)map.Bits.Count;
        }
        return route.One;
    }

    /// <summary>The connections to one shard, as <paramref name="whole"/>'s are made: shard <c>n</c> of <c>shop</c> is the database <c>shop--n</c>.</summary>
    public Pool PoolOf(Pool whole, uint shard)
    {
        lock (_pools)
        {
            if (!_pools.TryGetValue(shard, out Pool? pool))
            {
                pool = whole.Of($"{whole.Config.Database}--{shard}");
                _pools.Add(shard, pool);
            }
            return pool;
        }
    }

    /// <summary>Closes the idle connections to the shards.</summary>
    public void Clear()
    {
        lock (_pools)
        {
            foreach (Pool pool in _pools.Values)
            {
                pool.Clear();
            }
        }
    }
}
