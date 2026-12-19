// The vocabulary requests are written in: Query.Table("mails"),
// Col("date").Desc(), Insert.Into("users").Set("name", "ann").
//
// It follows the Rust client's, name for name in PascalCase. Every builder
// is immutable: a method returns a new one, so a query kept in a variable
// can be narrowed twice without the two getting in each other's way.
// .Spec (.Node for an expression) is the plain data the wire carries.
//
// Where an expression is expected, an Expr or a plain value may be given:
// a plain value is a constant, written as Values.ToWire writes it. A list
// of values is an IEnumerable<object?>, so that a string, which is a list
// of characters, is not taken for one.

using System;
using System.Collections.Generic;
using System.Linq;
using System.Text;
using System.Threading;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client;

/// <summary>Names that mean something to the server.</summary>
public static class Names
{
    /// <summary>
    /// The name of a table's primary key where an index name is asked for:
    /// as an upsert's conflict target, or in a unique violation.
    /// </summary>
    public const string Primary = "primary";

    /// <summary>In a returning: every column of the row, under its own name.</summary>
    public const string All = "*";
}

/// <summary>
/// An expression: what a filter tests, what an update assigns, what a
/// query returns. NULL behaves as in SQL. The static members make
/// expressions; <c>using static Hoie.Database.Client.Expr;</c> lets them
/// be written as <c>Col("name")</c>, <c>Count()</c>, <c>Now()</c>.
/// </summary>
public sealed class Expr
{
    public Expr(ExprNode node) => Node = node ?? throw new ArgumentNullException(nameof(node));

    public ExprNode Node { get; }

    /// <summary>The expression a value stands for: an Expr as it is, anything else as a constant.</summary>
    public static ExprNode NodeOf(object? value) => value switch
    {
        Expr e => e.Node,
        ExprNode n => n,
        Query or Order or KeyRange => throw new ArgumentException($"a {value.GetType().Name} is not a value; wrap a query in Scalar(), Exists() or ListOf()", nameof(value)),
        _ => new ExprNode.Constant(Values.ToWire(value)),
    };

    internal static ExprNode[] NodesOf(IEnumerable<object?> values)
    {
        ArgumentNullException.ThrowIfNull(values);
        return values.Select(NodeOf).ToArray();
    }

    // ---- comparisons

    private Expr Cmp(CmpOp op, object? other) => new(new ExprNode.Cmp(op, Node, NodeOf(other)));

    public Expr Eq(object? other) => Cmp(CmpOp.Eq, other);

    public Expr Ne(object? other) => Cmp(CmpOp.Ne, other);

    public Expr Lt(object? other) => Cmp(CmpOp.Lt, other);

    public Expr Le(object? other) => Cmp(CmpOp.Le, other);

    public Expr Gt(object? other) => Cmp(CmpOp.Gt, other);

    public Expr Ge(object? other) => Cmp(CmpOp.Ge, other);

    /// <summary>Not equal, counting NULL as a value. Never NULL.</summary>
    public Expr IsDistinctFrom(object? other) => Cmp(CmpOp.IsDistinctFrom, other);

    /// <summary>Equal, counting NULL as a value. Never NULL.</summary>
    public Expr IsNotDistinctFrom(object? other) => Cmp(CmpOp.IsNotDistinctFrom, other);

    public Expr IsNull() => new(new ExprNode.IsNull(Node, false));

    public Expr IsNotNull() => new(new ExprNode.IsNull(Node, true));

    /// <summary>True unless the value is true: NULL counts as false.</summary>
    public Expr IsNotTrue() => IsDistinctFrom(true);

    public Expr And(object? other)
    {
        IEnumerable<ExprNode> parts = Node is ExprNode.And and ? and.Parts : [Node];
        return new(new ExprNode.And([.. parts, NodeOf(other)]));
    }

    public Expr Or(object? other)
    {
        IEnumerable<ExprNode> parts = Node is ExprNode.Or or ? or.Parts : [Node];
        return new(new ExprNode.Or([.. parts, NodeOf(other)]));
    }

    public Expr Not() => new(new ExprNode.Not(Node));

    /// <summary><c>low &lt;= this AND this &lt;= high</c>.</summary>
    public Expr Between(object? low, object? high) => new(new ExprNode.And([Ge(low).Node, Le(high).Node]));

    /// <summary>Whether the value equals an item of the list: a sequence, a list column, or <c>ListOf(query)</c>.</summary>
    public Expr InList(object? list) => new(new ExprNode.In(Node, NodeOf(list), false));

    public Expr NotInList(object? list) => new(new ExprNode.In(Node, NodeOf(list), true));

    /// <summary>SQL <c>LIKE</c>: <c>%</c> matches any run of characters, <c>_</c> any one, and a backslash makes the next character literal.</summary>
    public Expr Like(object? pattern) => new(new ExprNode.Like(Node, NodeOf(pattern), false, false));

    public Expr NotLike(object? pattern) => new(new ExprNode.Like(Node, NodeOf(pattern), false, true));

    /// <summary><c>LIKE</c> without regard to case.</summary>
    public Expr Ilike(object? pattern) => new(new ExprNode.Like(Node, NodeOf(pattern), true, false));

    // ---- arithmetic

    private Expr Arith(ArithOp op, object? other) => new(new ExprNode.Arith(op, Node, NodeOf(other)));

    public Expr Add(object? other) => Arith(ArithOp.Add, other);

    public Expr Sub(object? other) => Arith(ArithOp.Sub, other);

    public Expr Mul(object? other) => Arith(ArithOp.Mul, other);

    public Expr Div(object? other) => Arith(ArithOp.Div, other);

    public Expr Mod(object? other) => Arith(ArithOp.Mod, other);

    public Expr Neg() => new(new ExprNode.Neg(Node));

    // ---- conversions and functions

    public Expr Cast(ColumnType to) => new(new ExprNode.Cast(Node, to ?? throw new ArgumentNullException(nameof(to)), false));

    /// <summary>Converts, giving NULL where <see cref="Cast"/> would fail.</summary>
    public Expr TryCast(ColumnType to) => new(new ExprNode.Cast(Node, to ?? throw new ArgumentNullException(nameof(to)), true));

    private Expr With(Func func, params object?[] others) => new(new ExprNode.Call(func, [Node, .. others.Select(NodeOf)]));

    public Expr Lower() => With(Func.Lower);

    public Expr Upper() => With(Func.Upper);

    /// <summary>Length in characters.</summary>
    public Expr Length() => With(Func.Length);

    /// <summary>Length in bytes. Does not load a large value.</summary>
    public Expr OctetLength() => With(Func.OctetLength);

    public Expr Trim() => With(Func.Trim);

    /// <summary>The first <paramref name="chars"/> characters.</summary>
    public Expr Left(long chars) => With(Func.Left, chars);

    /// <summary>Counting characters from 1.</summary>
    public Expr Substr(object? start, object? length) => With(Func.Substr, start, length);

    /// <summary>Counting bytes from 1; gives bytes.</summary>
    public Expr SubstrBytes(object? start, object? length) => With(Func.SubstrBytes, start, length);

    public Expr Strpos(object? needle) => With(Func.Strpos, needle);

    /// <summary>This value, or <paramref name="fallback"/> where it is NULL.</summary>
    public Expr OrElse(object? fallback) => With(Func.Coalesce, fallback);

    /// <summary>A member of a JSON value: <c>Col("detail").Json(["device", "name"])</c>.</summary>
    public Expr Json(IEnumerable<object?> path) => new(new ExprNode.Call(Func.JsonGet, [Node, .. NodesOf(path)]));

    /// <summary>The same member as text.</summary>
    public Expr JsonText(IEnumerable<object?> path) => new(new ExprNode.Call(Func.JsonGetText, [Node, .. NodesOf(path)]));

    public Expr JsonContains(object? other) => With(Func.JsonContains, other);

    public Expr JsonHasKey(object? key) => With(Func.JsonHasKey, key);

    public Expr JsonHasAny(object? keys) => With(Func.JsonHasAny, keys);

    public Expr JsonHasAll(object? keys) => With(Func.JsonHasAll, keys);

    public Expr JsonMerge(object? other) => With(Func.JsonMerge, other);

    public Expr JsonLen() => With(Func.JsonLen);

    public Expr JsonPluck(string key) => With(Func.JsonPluck, key);

    /// <summary>A JSON array's items as a list of text.</summary>
    public Expr JsonTexts() => With(Func.JsonTexts);

    public Expr ListOverlaps(object? other) => With(Func.ListOverlaps, other);

    public Expr ListConcat(object? other) => With(Func.ListConcat, other);

    // ---- aggregates

    /// <summary>An aggregate over only the rows where the condition is true.</summary>
    public Expr Filter(object? condition) => Node is ExprNode.Agg agg ? new(agg with { Filter = NodeOf(condition) }) : this;

    /// <summary>An aggregate over each distinct value once.</summary>
    public Expr Distinct() => Node is ExprNode.Agg agg ? new(agg with { Distinct = true }) : this;

    // ---- ordering

    /// <summary>For OrderBy: this expression, descending.</summary>
    public Order Desc() => new(new OrderSpec(Node, true, null));

    public Order Asc() => new(new OrderSpec(Node, false, null));

    // ---- making expressions

    /// <summary>A column: <c>Col("name")</c>, or <c>Col("m.name")</c> for the table named <c>m</c>.</summary>
    public static Expr Col(string name)
    {
        ArgumentNullException.ThrowIfNull(name);
        int dot = name.IndexOf('.', StringComparison.Ordinal);
        return new(dot < 0 ? new ExprNode.Column(null, name) : new ExprNode.Column(name[..dot], name[(dot + 1)..]));
    }

    /// <summary>A constant. Any value the database has a kind for; see <see cref="Values.ToWire"/>.</summary>
    public static Expr Val(object? value) =>
        value is Expr or ExprNode ? throw new ArgumentException("Val() takes a plain value, not an expression", nameof(value)) : new(NodeOf(value));

    /// <summary>SQL's NULL as an expression.</summary>
    public static Expr Null { get; } = new(new ExprNode.Constant(null));

    /// <summary>The server's clock when the transaction began, or for a statement outside one, when the statement began.</summary>
    public static Expr Now() => new(new ExprNode.Call(Func.Now, []));

    /// <summary>In an upsert's update: the value the insert proposed for a column.</summary>
    public static Expr Excluded(string column) => new(new ExprNode.Excluded(column));

    /// <summary>In an update's returning: a column as it was before the update.</summary>
    public static Expr Old(string column) => new(new ExprNode.Old(column));

    /// <summary>In a tree walk: how many steps from a start row.</summary>
    public static Expr Depth() => new(new ExprNode.Depth());

    /// <summary>In a full-text search: how well the row matches.</summary>
    public static Expr Rank() => new(new ExprNode.Rank());

    /// <summary>
    /// In a prepared statement: the <paramref name="n"/>th value it is run
    /// with, counting from 0, as SQL's <c>$1</c> is. A number from 0 to 2^32 - 1.
    /// </summary>
    public static Expr Param(long n) =>
        n is >= 0 and <= uint.MaxValue
            ? new(new ExprNode.Param((uint)n))
            : throw new ArgumentOutOfRangeException(nameof(n), $"{n} is not a whole number from 0 to {uint.MaxValue}");

    public static Expr Call(Func func, IEnumerable<object?> args) => new(new ExprNode.Call(func, NodesOf(args)));

    public static Expr Call(Func func) => new(new ExprNode.Call(func, []));

    /// <summary>True when every part is. An empty list is true.</summary>
    public static Expr All(IEnumerable<object?> parts) => new(new ExprNode.And(NodesOf(parts)));

    /// <summary>True when any part is. An empty list is false.</summary>
    public static Expr Any(IEnumerable<object?> parts) => new(new ExprNode.Or(NodesOf(parts)));

    public static Expr Coalesce(IEnumerable<object?> args) => Call(Func.Coalesce, args);

    public static Expr Least(IEnumerable<object?> args) => Call(Func.Least, args);

    public static Expr Greatest(IEnumerable<object?> args) => Call(Func.Greatest, args);

    public static Expr Concat(IEnumerable<object?> args) => Call(Func.Concat, args);

    /// <summary>
    /// A list of expressions' values: <c>List([Col("date"), Col("id")]).Lt(List([d, id]))</c>
    /// is SQL's <c>(date, id) &lt; ($1, $2)</c>.
    /// </summary>
    public static Expr List(IEnumerable<object?> items) => new(new ExprNode.List(NodesOf(items)));

    /// <summary><c>CASE WHEN condition THEN value ... END</c>: NULL where no branch holds.</summary>
    public static Expr Cases(IEnumerable<(object? When, object? Then)> branches) => new(new ExprNode.Case(Branches(branches), null));

    /// <summary><c>CASE WHEN condition THEN value ... ELSE otherwise END</c>.</summary>
    public static Expr Cases(IEnumerable<(object? When, object? Then)> branches, object? otherwise) =>
        new(new ExprNode.Case(Branches(branches), NodeOf(otherwise)));

    private static CaseBranch[] Branches(IEnumerable<(object? When, object? Then)> branches)
    {
        ArgumentNullException.ThrowIfNull(branches);
        return branches.Select(b => new CaseBranch(NodeOf(b.When), NodeOf(b.Then))).ToArray();
    }

    /// <summary><paramref name="then"/> if the condition is true, else <paramref name="otherwise"/>.</summary>
    public static Expr When(object? condition, object? then, object? otherwise) => Cases([(condition, then)], otherwise);

    /// <summary>The count of rows.</summary>
    public static Expr Count() => new(new ExprNode.Agg(AggFunc.Count, null, null, false));

    private static Expr Aggregate(AggFunc func, object? arg) => new(new ExprNode.Agg(func, NodeOf(arg), null, false));

    public static Expr Sum(object? arg) => Aggregate(AggFunc.Sum, arg);

    public static Expr Min(object? arg) => Aggregate(AggFunc.Min, arg);

    public static Expr Max(object? arg) => Aggregate(AggFunc.Max, arg);

    public static Expr Avg(object? arg) => Aggregate(AggFunc.Avg, arg);

    /// <summary>The values as a list, in the order the rows were read.</summary>
    public static Expr Collect(object? arg) => Aggregate(AggFunc.Collect, arg);

    /// <summary>The first column of a query's first row, or NULL.</summary>
    public static Expr Scalar(Query query) => new(new ExprNode.Subquery(SubqueryKind.Scalar, query.Spec));

    /// <summary>Whether a query has any row.</summary>
    public static Expr Exists(Query query) => new(new ExprNode.Subquery(SubqueryKind.Exists, query.Spec));

    /// <summary>The first column of each of a query's rows, as a list.</summary>
    public static Expr ListOf(Query query) => new(new ExprNode.Subquery(SubqueryKind.List, query.Spec));

    /// <summary>
    /// A span of time in microseconds, to add to a timestamp: <c>Now().Add(Seconds(60))</c>.
    /// Rounded to the microsecond, halves away from zero. An
    /// <see cref="ArgumentOutOfRangeException"/> beyond a signed 64-bit count of microseconds.
    /// </summary>
    public static Expr Seconds(double n)
    {
        double micros = n * 1_000_000;
        // 2^63 is the first a double holds beyond the span.
        if (!(Math.Abs(micros) < 9_223_372_036_854_775_808.0))
        {
            throw new ArgumentOutOfRangeException(nameof(n), $"{n} seconds is not a span the database holds");
        }
        return new(new ExprNode.Constant((long)Math.Round(micros, MidpointRounding.AwayFromZero)));
    }

    public static Expr Minutes(double n) => Seconds(n * 60);

    public static Expr Hours(double n) => Seconds(n * 3600);

    public static Expr Days(double n) => Seconds(n * 86_400);

    /// <summary>Escapes <c>%</c>, <c>_</c> and <c>\</c> so the text matches only itself in a Like.</summary>
    public static string LikeEscape(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        var escaped = new StringBuilder(text.Length);
        foreach (char c in text)
        {
            if (c is '%' or '_' or '\\')
            {
                escaped.Append('\\');
            }
            escaped.Append(c);
        }
        return escaped.ToString();
    }
}

/// <summary>One key of an OrderBy.</summary>
public sealed class Order
{
    public Order(OrderSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public OrderSpec Spec { get; }

    public Order NullsLast() => new(Spec with { NullsLast = true });

    public Order NullsFirst() => new(Spec with { NullsLast = false });
}

/// <summary>One end of a key range: a prefix of the key.</summary>
public static class Bound
{
    public static BoundSpec Unbounded { get; } = new BoundSpec.Unbounded();

    public static BoundSpec Included(IEnumerable<object?> values) => new BoundSpec.Included(Expr.NodesOf(values));

    public static BoundSpec Excluded(IEnumerable<object?> values) => new BoundSpec.Excluded(Expr.NodesOf(values));
}

/// <summary>
/// A span of keys. Each bound is a prefix of the key: with an index on
/// <c>(user_id, date)</c>, <c>KeyRange.Eq([u])</c> is every entry of that user.
/// A bound that holds a NULL names no key, so the range is empty; to read
/// the rows whose key is NULL, say so with <see cref="Is"/> or <see cref="Nulls"/>.
/// </summary>
public sealed class KeyRange
{
    public KeyRange(BoundSpec? lower = null, BoundSpec? upper = null, bool nulls = false) =>
        Spec = new KeyRangeSpec(lower ?? Bound.Unbounded, upper ?? Bound.Unbounded, nulls);

    public KeyRangeSpec Spec { get; }

    public static KeyRange All() => new();

    /// <summary>Every key that starts with these values.</summary>
    public static KeyRange Eq(IEnumerable<object?> prefix)
    {
        ExprNode[] values = Expr.NodesOf(prefix);
        return new(new BoundSpec.Included(values), new BoundSpec.Included(values));
    }

    /// <summary>Like Eq, but a NULL among the values finds the keys that are NULL there: SQL's <c>IS NOT DISTINCT FROM</c>.</summary>
    public static KeyRange Is(IEnumerable<object?> prefix) => Eq(prefix).Nulls();

    public static KeyRange Of(BoundSpec lower, BoundSpec upper) => new(lower, upper);

    /// <summary>Keys starting with <paramref name="prefix"/>, whose next part lies between the two bounds.</summary>
    public static KeyRange Within(IEnumerable<object?> prefix, BoundSpec lower, BoundSpec upper)
    {
        ExprNode[] values = Expr.NodesOf(prefix);
        BoundSpec Extend(BoundSpec bound) => bound switch
        {
            BoundSpec.Included i => new BoundSpec.Included([.. values, .. i.Values]),
            BoundSpec.Excluded x => new BoundSpec.Excluded([.. values, .. x.Values]),
            _ => values.Length == 0 ? bound : new BoundSpec.Included(values),
        };
        return new(Extend(lower), Extend(upper));
    }

    /// <summary>Makes a NULL in a bound stand for the keys that are NULL, instead of emptying the range.</summary>
    public KeyRange Nulls() => new(Spec.Lower, Spec.Upper, true);
}

/// <summary>
/// A table named by <see cref="Query.Table"/> before a way in is chosen.
/// Cannot be filtered or executed until an access method is selected
/// (Key, Keys, Range, Index, IndexRanges, Ancestors, Descendants, Search,
/// Whole, or Planned), preventing accidental unindexed full-table scans
/// at compile time.
/// </summary>
public sealed class TableQuery
{
    private readonly string _table;
    private readonly string? _alias;

    internal TableQuery(string table, string? alias = null)
    {
        _table = table ?? throw new ArgumentNullException(nameof(table));
        _alias = alias;
    }

    public TableQuery Alias(string alias) => new(_table, alias);

    /// <summary>The row with this primary key.</summary>
    public Query Key(IEnumerable<object?> key) => Planned().Key(key);

    /// <summary>The rows with these primary keys, in the order given.</summary>
    public Query Keys(IEnumerable<IEnumerable<object?>> keys) => Planned().Keys(keys);

    /// <summary>Rows whose primary key is in the range.</summary>
    public Query Range(KeyRange keyRange) => Planned().Range(keyRange);

    /// <summary>Rows through an index, in its order.</summary>
    public Query Index(string index, KeyRange keyRange) => Planned().Index(index, keyRange);

    /// <summary>Rows through an index, one range after another: <c>IN</c> over a key.</summary>
    public Query IndexRanges(string index, IEnumerable<KeyRange> ranges) => Planned().IndexRanges(index, ranges);

    /// <summary>
    /// The rows above the start rows: each one's parent, grandparent, and
    /// so on. <paramref name="parent"/> is the column holding the parent's primary key.
    /// </summary>
    public Query Ancestors(IEnumerable<IEnumerable<object?>> start, string parent) => Planned().Ancestors(start, parent);

    /// <summary>The rows below the start rows. <paramref name="index"/> is an index whose first key is the parent column.</summary>
    public Query Descendants(IEnumerable<IEnumerable<object?>> start, string parent, string index) => Planned().Descendants(start, parent, index);

    /// <summary>Rows whose indexed text holds every word of <paramref name="query"/>.</summary>
    public Query Search(string index, IEnumerable<object?> prefix, object? query) => Planned().Search(index, prefix, query);

    /// <summary>
    /// Every row, read from the table itself in primary key order, whatever
    /// the filter: the server chooses no other way in.
    /// </summary>
    public Query Whole() => Planned().Whole();

    /// <summary>
    /// Leaves the way in to the server, which reads a range of the primary
    /// key or of an index where the filter proves the answer is the same,
    /// and otherwise scans the whole table.
    /// </summary>
    public Query Planned()
    {
        QuerySpec spec = Query.SpecOf(_table);
        return new(_alias is null ? spec : spec with { Alias = _alias });
    }
}

/// <summary>
/// A read as the client states it. A query names its way in (the primary
/// key, one index, a tree walk or a full-text search) and the range of
/// keys to read; the server reads those rows in key order and applies the
/// rest in a fixed sequence: joins, Each, filter, grouping, sort, offset
/// and limit, select. A query that says Planned is given a range by the
/// server where its filter is one, and answers the same either way.
/// </summary>
public sealed class Query
{
    public Query(QuerySpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public QuerySpec Spec { get; }

    internal static QuerySpec SpecOf(string table) => new(
        table ?? throw new ArgumentNullException(nameof(table)),
        null,
        EveryRow(),
        [],
        null,
        null,
        [],
        null,
        [],
        0,
        null,
        [],
        false,
        false);

    private static AccessSpec EveryRow() => new AccessSpec.Primary([KeyRange.All().Spec], false);

    private Query With(QuerySpec spec) => new(spec);

    /// <summary>
    /// Starts a query against <paramref name="name"/>. Choose a way in
    /// (Key, Keys, Range, Index, IndexRanges, Ancestors, Descendants,
    /// Search, Whole, or Planned) to obtain a <see cref="Query"/>.
    /// </summary>
    public static TableQuery Table(string name) => new(name);

    /// <summary>One row of no table, to compute what needs none.</summary>
    public static Query Row() => new(SpecOf(""));

    public Query Alias(string alias) => With(Spec with { Alias = alias });

    /// <summary>The row with this primary key.</summary>
    public Query Key(IEnumerable<object?> key) => With(Spec with { Access = new AccessSpec.Primary([KeyRange.Eq(key).Spec], false) });

    /// <summary>The rows with these primary keys, in the order given.</summary>
    public Query Keys(IEnumerable<IEnumerable<object?>> keys)
    {
        ArgumentNullException.ThrowIfNull(keys);
        return With(Spec with { Access = new AccessSpec.Primary(keys.Select(k => KeyRange.Eq(k).Spec).ToArray(), false) });
    }

    /// <summary>Rows whose primary key is in the range.</summary>
    public Query Range(KeyRange keyRange) => With(Spec with { Access = new AccessSpec.Primary([keyRange.Spec], false) });

    /// <summary>
    /// Every row, read from the table itself in primary key order, whatever
    /// the filter: the server chooses no other way in. For a query meant to
    /// read the whole table, and for comparing a chosen way with it.
    /// </summary>
    public Query Whole() => With(Spec with { Access = new AccessSpec.Whole() });

    /// <summary>Rows through an index, in its order.</summary>
    public Query Index(string index, KeyRange keyRange) => With(Spec with { Access = new AccessSpec.Index(index, [keyRange.Spec], false) });

    /// <summary>Rows through an index, one range after another: <c>IN</c> over a key.</summary>
    public Query IndexRanges(string index, IEnumerable<KeyRange> ranges)
    {
        ArgumentNullException.ThrowIfNull(ranges);
        return With(Spec with { Access = new AccessSpec.Index(index, ranges.Select(r => r.Spec).ToArray(), false) });
    }

    /// <summary>Reads the chosen range from its far end.</summary>
    public Query Reverse() => Spec.Access switch
    {
        AccessSpec.Primary p => With(Spec with { Access = p with { Reverse = true } }),
        AccessSpec.Index i => With(Spec with { Access = i with { Reverse = true } }),
        _ => this,
    };

    private static IReadOnlyList<ExprNode>[] Starts(IEnumerable<IEnumerable<object?>> start)
    {
        ArgumentNullException.ThrowIfNull(start);
        return start.Select(s => (IReadOnlyList<ExprNode>)Expr.NodesOf(s)).ToArray();
    }

    /// <summary>
    /// The rows above the start rows: each one's parent, grandparent, and
    /// so on. <paramref name="parent"/> is the column holding the parent's primary key.
    /// </summary>
    public Query Ancestors(IEnumerable<IEnumerable<object?>> start, string parent) =>
        With(Spec with { Access = new AccessSpec.Walk(Starts(start), parent, Direction.Up, null, null, null, 1000) });

    /// <summary>The rows below the start rows. <paramref name="index"/> is an index whose first key is the parent column.</summary>
    public Query Descendants(IEnumerable<IEnumerable<object?>> start, string parent, string index) =>
        With(Spec with { Access = new AccessSpec.Walk(Starts(start), parent, Direction.Down, index, null, null, 1000) });

    /// <summary>In a walk: do not reach rows for which this is false, nor anything beyond them.</summary>
    public Query Prune(object? keep) => Spec.Access is AccessSpec.Walk w ? With(Spec with { Access = w with { Prune = Expr.NodeOf(keep) } }) : this;

    /// <summary>In a walk: reach rows for which this is true, but go no further.</summary>
    public Query StopAt(object? condition) => Spec.Access is AccessSpec.Walk w ? With(Spec with { Access = w with { Stop = Expr.NodeOf(condition) } }) : this;

    /// <summary>In a walk: how many steps from a start row at most. A number from 0 to 2^32 - 1.</summary>
    public Query MaxDepth(long depth)
    {
        if (depth is < 0 or > uint.MaxValue)
        {
            throw new ArgumentOutOfRangeException(nameof(depth), $"{depth} is not a whole number from 0 to {uint.MaxValue}");
        }
        return Spec.Access is AccessSpec.Walk w ? With(Spec with { Access = w with { MaxDepth = (uint)depth } }) : this;
    }

    /// <summary>Rows whose indexed text holds every word of <paramref name="query"/>.</summary>
    public Query Search(string index, IEnumerable<object?> prefix, object? query) =>
        With(Spec with { Access = new AccessSpec.Search(index, Expr.NodesOf(prefix), Expr.NodeOf(query), false) });

    /// <summary>In a search: each word of the query also matches longer words that start with it.</summary>
    public Query MatchPrefix() => Spec.Access is AccessSpec.Search s ? With(Spec with { Access = s with { MatchPrefix = true } }) : this;

    /// <summary>Another query, run once per row so far; rows without a match are dropped.</summary>
    public Query Join(Query query) => With(Spec with { Joins = [.. Spec.Joins, new JoinSpec(JoinKind.Inner, query.Spec)] });

    /// <summary>The same, keeping rows without a match, with NULLs.</summary>
    public Query LeftJoin(Query query) => With(Spec with { Joins = [.. Spec.Joins, new JoinSpec(JoinKind.Left, query.Spec)] });

    /// <summary>
    /// Sees each row once per distinct item of a list computed from it, the
    /// item readable as the column <paramref name="name"/>: SQL's <c>unnest</c>.
    /// </summary>
    public Query Each(string name, object? items) => With(Spec with { Unnest = new SelectSpec(name, Expr.NodeOf(items)) });

    /// <summary>Keeps rows for which the condition is true. Called again, both conditions must hold.</summary>
    public Query Filter(object? condition) => With(AndFilter(Spec, condition));

    internal static QuerySpec AndFilter(QuerySpec spec, object? condition) =>
        spec with { Filter = spec.Filter is null ? Expr.NodeOf(condition) : new Expr(spec.Filter).And(condition).Node };

    public Query GroupBy(IEnumerable<object?> keys) => With(Spec with { GroupBy = [.. Spec.GroupBy, .. Expr.NodesOf(keys)] });

    public Query Having(object? condition) => With(Spec with { Having = Expr.NodeOf(condition) });

    public Query OrderBy(Order by) => With(Spec with { OrderBy = [.. Spec.OrderBy, by.Spec] });

    /// <summary>Ascending by an expression.</summary>
    public Query OrderBy(Expr by) => OrderBy(by.Asc());

    public Query Offset(long n) => n < 0 ? throw new ArgumentOutOfRangeException(nameof(n), "an offset is not negative") : Offset((ulong)n);

    public Query Offset(ulong n) => With(Spec with { Offset = n });

    public Query Limit(long n) => n < 0 ? throw new ArgumentOutOfRangeException(nameof(n), "a limit is not negative") : Limit((ulong)n);

    public Query Limit(ulong n) => With(Spec with { Limit = n });

    /// <summary>Returns these columns of the table instead of all of them.</summary>
    public Query Columns(IEnumerable<string> names) => With(Spec with { Select = [.. Spec.Select, .. Selection.Columns(names, true)] });

    /// <summary>Adds a named expression to what the query returns.</summary>
    public Query Select(string name, object? expr) => With(Spec with { Select = [.. Spec.Select, new SelectSpec(name, Expr.NodeOf(expr))] });

    public Query Distinct() => With(Spec with { Distinct = true });

    /// <summary>Also count the rows the query would give without offset and limit.</summary>
    public Query WithTotal() => With(Spec with { WithTotal = true });
}

internal static class Selection
{
    public static SelectSpec[] Columns(IEnumerable<string> names, bool shortNames)
    {
        ArgumentNullException.ThrowIfNull(names);
        return names.Select(name => new SelectSpec(shortNames ? name[(name.LastIndexOf('.') + 1)..] : name, Expr.Col(name).Node)).ToArray();
    }

    public static readonly SelectSpec[] AllColumns = [new SelectSpec(Names.All, new ExprNode.Column(null, Names.All))];
}

/// <summary>Adds rows to a table.</summary>
public sealed class Insert
{
    public Insert(InsertSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public InsertSpec Spec { get; }

    private Insert With(InsertSpec spec) => new(spec);

    private IReadOnlyList<IReadOnlyList<ExprNode>> RowsSoFar => Spec.Source is InsertSource.Rows rows ? rows.Values : [];

    public static Insert Into(string table) => new(new InsertSpec(
        table ?? throw new ArgumentNullException(nameof(table)),
        [],
        new InsertSource.Rows([]),
        new OnConflictSpec.Error(),
        []));

    /// <summary>The columns the rows give values for. The rest take their defaults.</summary>
    public Insert Columns(IEnumerable<string> names)
    {
        ArgumentNullException.ThrowIfNull(names);
        return With(Spec with { Columns = names.ToArray() });
    }

    /// <summary>Adds a row, its values in the order of Columns.</summary>
    public Insert Values(IEnumerable<object?> row) => With(Spec with { Source = new InsertSource.Rows([.. RowsSoFar, Expr.NodesOf(row)]) });

    /// <summary>Sets one column of a single-row insert.</summary>
    public Insert Set(string column, object? value)
    {
        IReadOnlyList<IReadOnlyList<ExprNode>> rows = RowsSoFar;
        IReadOnlyList<ExprNode> first = [.. rows.Count > 0 ? rows[0] : [], Expr.NodeOf(value)];
        return With(Spec with { Columns = [.. Spec.Columns, column], Source = new InsertSource.Rows([first, .. rows.Skip(1)]) });
    }

    /// <summary>One row per row of the query, its columns in order.</summary>
    public Insert FromQuery(Query query) => With(Spec with { Source = new InsertSource.FromQuery(query.Spec) });

    /// <summary>Skips a row that breaks any unique index.</summary>
    public Insert OnConflictDoNothing() => With(Spec with { OnConflict = new OnConflictSpec.DoNothing(null) });

    /// <summary>Skips a row that conflicts on the named unique index.</summary>
    public Insert OnConflictDoNothingOn(string index) => With(Spec with { OnConflict = new OnConflictSpec.DoNothing(index) });

    /// <summary>On a conflict with the named unique index (<see cref="Names.Primary"/> for the primary key), update the existing row instead.</summary>
    public Insert OnConflictUpdate(string index) => With(Spec with { OnConflict = new OnConflictSpec.DoUpdate(index, [], null) });

    /// <summary>In the conflict update: assign a column.</summary>
    public Insert Update(string column, object? value) =>
        Spec.OnConflict is OnConflictSpec.DoUpdate c ? With(Spec with { OnConflict = c with { Set = [.. c.Set, new AssignSpec(column, Expr.NodeOf(value))] } }) : this;

    /// <summary>In the conflict update: take the proposed values for these columns.</summary>
    public Insert UpdateExcluded(IEnumerable<string> columns)
    {
        ArgumentNullException.ThrowIfNull(columns);
        if (Spec.OnConflict is not OnConflictSpec.DoUpdate c)
        {
            return this;
        }
        return With(Spec with { OnConflict = c with { Set = [.. c.Set, .. columns.Select(column => new AssignSpec(column, new ExprNode.Excluded(column)))] } });
    }

    /// <summary>In the conflict update: only update when this holds for the existing row.</summary>
    public Insert UpdateWhere(object? condition) =>
        Spec.OnConflict is OnConflictSpec.DoUpdate c ? With(Spec with { OnConflict = c with { Filter = Expr.NodeOf(condition) } }) : this;

    public Insert Returning(IEnumerable<string> columns) => With(Spec with { Returning = [.. Spec.Returning, .. Selection.Columns(columns, false)] });

    public Insert ReturningExpr(string name, object? expr) => With(Spec with { Returning = [.. Spec.Returning, new SelectSpec(name, Expr.NodeOf(expr))] });

    /// <summary>Returns every column of each row, as SQL's <c>RETURNING *</c>.</summary>
    public Insert ReturningAll() => With(Spec with { Returning = Selection.AllColumns });
}

/// <summary>
/// A table named by <see cref="Update.Table"/> before a way in is chosen.
/// Cannot be assigned or executed until an access method is selected
/// (Key, Keys, Range, Index, IndexRanges, Whole, or Planned).
/// </summary>
public sealed class TableUpdate
{
    private readonly string _table;
    private readonly string? _alias;

    internal TableUpdate(string table, string? alias = null)
    {
        _table = table ?? throw new ArgumentNullException(nameof(table));
        _alias = alias;
    }

    public TableUpdate Alias(string alias) => new(_table, alias);

    private TableQuery TableQuery() => new(_table, _alias);

    public Update Key(IEnumerable<object?> key) => Update.Rows(TableQuery().Key(key));

    public Update Keys(IEnumerable<IEnumerable<object?>> keys) => Update.Rows(TableQuery().Keys(keys));

    public Update Range(KeyRange keyRange) => Update.Rows(TableQuery().Range(keyRange));

    public Update Index(string index, KeyRange keyRange) => Update.Rows(TableQuery().Index(index, keyRange));

    public Update IndexRanges(string index, IEnumerable<KeyRange> ranges) => Update.Rows(TableQuery().IndexRanges(index, ranges));

    public Update Whole() => Update.Rows(TableQuery().Whole());

    public Update Planned() => Update.Rows(TableQuery().Planned());
}

/// <summary>
/// Changes the rows a query finds. The query's table is the one updated;
/// its joins only help choose rows and supply values.
/// </summary>
public sealed class Update
{
    public Update(UpdateSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public UpdateSpec Spec { get; }

    private Update RowsOf(Query rows) => new(Spec with { Rows = rows.Spec });

    public static Update Rows(Query rows) => new(new UpdateSpec(rows.Spec, [], []));

    /// <summary>
    /// Starts an update against <paramref name="name"/>. Choose a way in
    /// (Key, Keys, Range, Index, IndexRanges, Whole, or Planned) to obtain
    /// an <see cref="Update"/>.
    /// </summary>
    public static TableUpdate Table(string name) => new(name);

    public Update Key(IEnumerable<object?> key) => RowsOf(new Query(Spec.Rows).Key(key));

    public Update Range(KeyRange keyRange) => RowsOf(new Query(Spec.Rows).Range(keyRange));

    public Update Index(string index, KeyRange keyRange) => RowsOf(new Query(Spec.Rows).Index(index, keyRange));

    public Update Filter(object? condition) => RowsOf(new Query(Spec.Rows).Filter(condition));

    public Update Set(string column, object? value) => new(Spec with { Set = [.. Spec.Set, new AssignSpec(column, Expr.NodeOf(value))] });

    public Update Returning(IEnumerable<string> columns) => new(Spec with { Returning = [.. Spec.Returning, .. Selection.Columns(columns, true)] });

    public Update ReturningExpr(string name, object? expr) => new(Spec with { Returning = [.. Spec.Returning, new SelectSpec(name, Expr.NodeOf(expr))] });

    public Update ReturningAll() => new(Spec with { Returning = Selection.AllColumns });
}

/// <summary>
/// A table named by <see cref="Delete.From"/> before a way in is chosen.
/// Cannot be filtered or executed until an access method is selected
/// (Key, Keys, Range, Index, IndexRanges, Whole, or Planned).
/// </summary>
public sealed class TableDelete
{
    private readonly string _table;
    private readonly string? _alias;

    internal TableDelete(string table, string? alias = null)
    {
        _table = table ?? throw new ArgumentNullException(nameof(table));
        _alias = alias;
    }

    public TableDelete Alias(string alias) => new(_table, alias);

    private TableQuery TableQuery() => new(_table, _alias);

    public Delete Key(IEnumerable<object?> key) => Delete.Rows(TableQuery().Key(key));

    public Delete Keys(IEnumerable<IEnumerable<object?>> keys) => Delete.Rows(TableQuery().Keys(keys));

    public Delete Range(KeyRange keyRange) => Delete.Rows(TableQuery().Range(keyRange));

    public Delete Index(string index, KeyRange keyRange) => Delete.Rows(TableQuery().Index(index, keyRange));

    public Delete IndexRanges(string index, IEnumerable<KeyRange> ranges) => Delete.Rows(TableQuery().IndexRanges(index, ranges));

    public Delete Whole() => Delete.Rows(TableQuery().Whole());

    public Delete Planned() => Delete.Rows(TableQuery().Planned());
}

/// <summary>Removes the rows a query finds from the query's table.</summary>
public sealed class Delete
{
    public Delete(DeleteSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public DeleteSpec Spec { get; }

    private Delete RowsOf(Query rows) => new(Spec with { Rows = rows.Spec });

    public static Delete Rows(Query rows) => new(new DeleteSpec(rows.Spec, []));

    /// <summary>
    /// Starts a delete against <paramref name="table"/>. Choose a way in
    /// (Key, Keys, Range, Index, IndexRanges, Whole, or Planned) to obtain
    /// a <see cref="Delete"/>.
    /// </summary>
    public static TableDelete From(string table) => new(table);

    public Delete Key(IEnumerable<object?> key) => RowsOf(new Query(Spec.Rows).Key(key));

    public Delete Range(KeyRange keyRange) => RowsOf(new Query(Spec.Rows).Range(keyRange));

    public Delete Index(string index, KeyRange keyRange) => RowsOf(new Query(Spec.Rows).Index(index, keyRange));

    public Delete Filter(object? condition) => RowsOf(new Query(Spec.Rows).Filter(condition));

    public Delete Returning(IEnumerable<string> columns) => new(Spec with { Returning = [.. Spec.Returning, .. Selection.Columns(columns, false)] });

    public Delete ReturningExpr(string name, object? expr) => new(Spec with { Returning = [.. Spec.Returning, new SelectSpec(name, Expr.NodeOf(expr))] });

    public Delete ReturningAll() => new(Spec with { Returning = Selection.AllColumns });
}

/// <summary>A column that cannot be NULL and has no default, until told otherwise.</summary>
public sealed class ColumnDef
{
    public ColumnDef(string name, ColumnType type)
        : this(new ColumnSpec(name ?? throw new ArgumentNullException(nameof(name)), type ?? throw new ArgumentNullException(nameof(type)), false, null, false))
    {
    }

    public ColumnDef(ColumnSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public ColumnSpec Spec { get; }

    public ColumnDef Nullable() => new(Spec with { Nullable = true });

    /// <summary>What an insert that leaves the column out stores: a constant, or an expression evaluated per row.</summary>
    public ColumnDef Default(object? value) => new(Spec with { Default = Expr.NodeOf(value) });

    public ColumnDef DefaultNow() => Default(Expr.Now());

    public ColumnDef DefaultRandomUuid() => Default(Expr.Call(Func.RandomUuid));

    /// <summary>An integer column that numbers rows.</summary>
    public ColumnDef AutoIncrement() => new(Spec with { AutoIncrement = true });

    /// <summary>
    /// Keeps the first <paramref name="bytes"/> bytes of a large value in its
    /// row, for a text or bytes column (at most 1,024): <c>Left</c>, and
    /// <c>Substr</c> or <c>SubstrBytes</c> from the start, are then answered
    /// from the row when what they ask for lies within those bytes. Given
    /// when the column is created; the row grows by as much.
    /// </summary>
    public ColumnDef KeepStart(uint bytes) => new(Spec with { KeepStart = bytes });
}

public sealed class IndexDef
{
    public IndexDef(string name)
        : this(new IndexSpec(name ?? throw new ArgumentNullException(nameof(name)), [], false, null, new IndexKind.Ordered()))
    {
    }

    public IndexDef(IndexSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public IndexSpec Spec { get; }

    private IndexDef Key(ExprNode expr, bool desc = false, bool each = false) => new(Spec with { Keys = [.. Spec.Keys, new IndexKeySpec(expr, desc, each)] });

    /// <summary>Adds plain columns as keys, ascending.</summary>
    public IndexDef On(IEnumerable<string> columns)
    {
        ArgumentNullException.ThrowIfNull(columns);
        return new(Spec with { Keys = [.. Spec.Keys, .. columns.Select(c => new IndexKeySpec(Expr.Col(c).Node, false, false))] });
    }

    /// <summary>Adds an expression as a key.</summary>
    public IndexDef OnExpr(object? expr) => Key(Expr.NodeOf(expr));

    /// <summary>Adds a column as a key, descending.</summary>
    public IndexDef OnDesc(string column) => Key(Expr.Col(column).Node, desc: true);

    /// <summary>Adds a list-valued expression as a key, indexing the row once under each distinct item.</summary>
    public IndexDef OnEach(object? expr) => Key(Expr.NodeOf(expr), each: true);

    public IndexDef Unique() => new(Spec with { Unique = true });

    /// <summary>Makes the index partial: only rows for which this is true.</summary>
    public IndexDef Filter(object? condition) => new(Spec with { Filter = Expr.NodeOf(condition) });

    /// <summary>
    /// Makes this a full-text index over the given text expressions, each
    /// with the weight a match in it counts for.
    /// </summary>
    public IndexDef FullText(TextConfig config, IEnumerable<(object? Expr, double Weight)> fields)
    {
        ArgumentNullException.ThrowIfNull(fields);
        return new(Spec with { Kind = new IndexKind.FullText(config, fields.Select(f => new FullTextField(Expr.NodeOf(f.Expr), f.Weight)).ToArray()) });
    }

    /// <summary>
    /// Makes this a summary index: one entry per distinct value of its keys
    /// (a group), holding <paramref name="totals"/> of the rows under it that
    /// pass its filter, kept by every write. A query that names it reads one
    /// row per group, whose columns are the keys under <paramref name="names"/>,
    /// then each total under its own name. A total is <c>Count()</c>,
    /// <c>Sum(x)</c>, <c>Min(x)</c> or <c>Max(x)</c>, each with an optional
    /// <c>.Filter(..)</c>.
    /// </summary>
    /// <example>
    /// <code>
    /// new IndexDef("orders_by_customer")
    ///     .On(["customer"])
    ///     .Summary(["customer"], [("count", Count()), ("unpaid", Count().Filter(Col("paid").Eq(false))), ("total", Sum(Col("amount")))])
    /// </code>
    /// </example>
    public IndexDef Summary(IEnumerable<string> names, IEnumerable<(string Name, object? Total)> totals)
    {
        ArgumentNullException.ThrowIfNull(names);
        ArgumentNullException.ThrowIfNull(totals);
        return new(Spec with { Kind = new IndexKind.Summary(names.ToArray(), totals.Select(t => new TotalSpec(t.Name, Expr.NodeOf(t.Total))).ToArray()) });
    }
}

public sealed class TableDef
{
    public TableDef(string name)
        : this(new TableSpec(name ?? throw new ArgumentNullException(nameof(name)), [], [], [], [], [], false))
    {
    }

    public TableDef(TableSpec spec) => Spec = spec ?? throw new ArgumentNullException(nameof(spec));

    public TableSpec Spec { get; }

    public TableDef Column(ColumnDef column) => new(Spec with { Columns = [.. Spec.Columns, column.Spec] });

    public TableDef PrimaryKey(IEnumerable<string> columns)
    {
        ArgumentNullException.ThrowIfNull(columns);
        return new(Spec with { PrimaryKey = columns.ToArray() });
    }

    public TableDef Index(IndexDef index) => new(Spec with { Indexes = [.. Spec.Indexes, index.Spec] });

    /// <summary>A unique index over plain columns.</summary>
    public TableDef Unique(string name, IEnumerable<string> columns) => Index(new IndexDef(name).On(columns).Unique());

    /// <summary>A foreign key to the parent's primary key, named <c>&lt;table&gt;_&lt;column&gt;_fkey</c>.</summary>
    public TableDef ForeignKey(IEnumerable<string> columns, string refTable, OnDelete onDelete) => ForeignKeyTo(columns, refTable, [], onDelete);

    /// <summary>
    /// A foreign key to columns other than the primary key: they must be
    /// the columns of a unique index of <paramref name="refTable"/>.
    /// </summary>
    public TableDef ForeignKeyTo(IEnumerable<string> columns, string refTable, IEnumerable<string> refColumns, OnDelete onDelete)
    {
        ArgumentNullException.ThrowIfNull(columns);
        ArgumentNullException.ThrowIfNull(refColumns);
        string[] own = columns.ToArray();
        var key = new ForeignKeySpec($"{Spec.Name}_{string.Join('_', own)}_fkey", own, refTable, refColumns.ToArray(), onDelete);
        return new(Spec with { ForeignKeys = [.. Spec.ForeignKeys, key] });
    }

    /// <summary>A row is refused when this is false. NULL passes, as in SQL.</summary>
    public TableDef Check(string name, object? expr) => new(Spec with { Checks = [.. Spec.Checks, new CheckSpec(name, Expr.NodeOf(expr))] });

    /// <summary>A table whose rows need not survive a crash or a restart.</summary>
    public TableDef Volatile() => new(Spec with { Volatile = true });
}

/// <summary>
/// A statement to run many times with different values, as a prepared
/// statement is in SQL. Where the values go it says <c>Param(0)</c>,
/// <c>Param(1)</c>, and so on; <see cref="Db.ExecuteAsync"/> then runs it
/// with a value for each.
/// </summary>
/// <remarks>
/// Each connection sends the statement to the server once, which keeps it
/// as it is decoded; after that only its number and the values travel.
/// Build each such statement once, when the application starts, and keep
/// it. It belongs to no client or connection, and may be used with any,
/// inside a transaction or not.
/// </remarks>
public sealed class Prepared
{
    private static long _next;

    private Prepared(Request statement)
    {
        Id = (ulong)Interlocked.Increment(ref _next);
        Statement = statement;
    }

    public Prepared(Query query)
        : this(new Request.Query((query ?? throw new ArgumentNullException(nameof(query))).Spec))
    {
    }

    public Prepared(Insert insert)
        : this(new Request.Insert((insert ?? throw new ArgumentNullException(nameof(insert))).Spec))
    {
    }

    public Prepared(Update update)
        : this(new Request.Update((update ?? throw new ArgumentNullException(nameof(update))).Spec))
    {
    }

    public Prepared(Delete delete)
        : this(new Request.Delete((delete ?? throw new ArgumentNullException(nameof(delete))).Spec))
    {
    }

    /// <summary>What connections know it by: unlike any other's in this process.</summary>
    public ulong Id { get; }

    /// <summary>The statement itself.</summary>
    public Request Statement { get; }

    /// <summary>
    /// The request that runs it with these values, each turned into the
    /// wire's form here, so that a value that cannot be sent throws now.
    /// The statement goes along; a connection that has sent it before
    /// leaves it out.
    /// </summary>
    public Request Run(IEnumerable<object?> parameters)
    {
        ArgumentNullException.ThrowIfNull(parameters);
        return new Request.Prepared(Id, Statement, parameters.Select(Values.ToWire).ToArray());
    }
}

/// <summary>
/// Statements to run as one transaction, sent to the server whole: see
/// <see cref="Client.BatchAsync"/>. Immutable: each method returns a new batch.
/// </summary>
public sealed class Batch
{
    private readonly BatchItem[] _items;

    public Batch()
        : this([])
    {
    }

    private Batch(BatchItem[] items) => _items = items;

    /// <summary>The statements, in order, as the wire carries them.</summary>
    public IReadOnlyList<BatchItem> Items => _items;

    public int Count => _items.Length;

    private Batch Adding(Request statement) => new([.. _items, new BatchItem(statement, null)]);

    /// <summary>Adds a statement, to run after those added before it.</summary>
    public Batch Add(Query query) => Adding(new Request.Query((query ?? throw new ArgumentNullException(nameof(query))).Spec));

    public Batch Add(Insert insert) => Adding(new Request.Insert((insert ?? throw new ArgumentNullException(nameof(insert))).Spec));

    public Batch Add(Update update) => Adding(new Request.Update((update ?? throw new ArgumentNullException(nameof(update))).Spec));

    public Batch Add(Delete delete) => Adding(new Request.Delete((delete ?? throw new ArgumentNullException(nameof(delete))).Spec));

    /// <summary>Adds a prepared statement with the values to run it with.</summary>
    public Batch AddPrepared(Prepared prepared, IEnumerable<object?> parameters) =>
        Adding((prepared ?? throw new ArgumentNullException(nameof(prepared))).Run(parameters));

    /// <summary>
    /// Says how many rows the statement added last must affect (a query:
    /// return). If it affects any other number the batch stops there with
    /// <see cref="ErrorCode.Unmet"/>, and nothing of it takes effect. On an
    /// empty batch it does nothing. A negative number is refused.
    /// </summary>
    public Batch Expect(long rows)
    {
        if (rows < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(rows), $"{rows} is not a number of rows");
        }
        if (_items.Length == 0)
        {
            return this;
        }
        BatchItem[] items = [.. _items];
        items[^1] = items[^1] with { Expect = (ulong)rows };
        return new Batch(items);
    }
}
