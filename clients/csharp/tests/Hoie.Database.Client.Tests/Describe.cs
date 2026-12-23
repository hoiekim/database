// Between the golden vectors' JSON descriptions and this client's data.
//
// protocol/fixtures/vectors.json describes each message in JSON (the form
// protocol/tests/vectors.rs writes). This client's plain data (Ast.cs) has
// the same shape with PascalCase names; Describe writes it in the
// vectors' form, so the two can be compared as JSON. The leaves JSON
// cannot hold are as the vectors have them: 64-bit integers as strings,
// bytes as hex, floats as their bits.

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client.Tests;

internal static class Describe
{
    /// <summary>The repository's root: the directory above this one that holds the protocol's fixtures.</summary>
    public static readonly string Repository = FindRepository();

    private static string FindRepository()
    {
        for (DirectoryInfo? dir = new(AppContext.BaseDirectory); dir is not null; dir = dir.Parent)
        {
            if (File.Exists(Path.Combine(dir.FullName, "protocol", "fixtures", "vectors.json")))
            {
                return dir.FullName;
            }
        }
        throw new InvalidOperationException("the repository holding protocol/fixtures/vectors.json is not above " + AppContext.BaseDirectory);
    }

    private static JsonNode? fixtures;

    public static JsonNode Fixtures => fixtures ??= JsonNode.Parse(File.ReadAllText(Path.Combine(Repository, "protocol", "fixtures", "vectors.json")))!;

    public static IEnumerable<JsonNode> Vectors => Fixtures["vectors"]!.AsArray().Select(v => v!);

    public static JsonNode Vector(string name) => Vectors.Single(v => (string)v["name"]! == name);

    public static string Hex(ReadOnlySpan<byte> bytes) => Convert.ToHexString(bytes).ToLowerInvariant();

    public static byte[] Unhex(string text) => Convert.FromHexString(text);

    /// <summary>A name as the vectors spell it: <c>IsDistinctFrom</c> is <c>is_distinct_from</c>.</summary>
    public static string Snake(string name)
    {
        var text = new StringBuilder();
        foreach (char c in name)
        {
            if (char.IsUpper(c) && text.Length > 0)
            {
                text.Append('_');
            }
            text.Append(char.ToLowerInvariant(c));
        }
        return text.ToString();
    }

    private static string Bits(double value)
    {
        byte[] bytes = new byte[8];
        System.Buffers.Binary.BinaryPrimitives.WriteDoubleBigEndian(bytes, value);
        return Hex(bytes);
    }

    private static JsonObject Kind(string kind, params (string Key, JsonNode? Value)[] fields)
    {
        var o = new JsonObject { ["kind"] = kind };
        foreach ((string key, JsonNode? value) in fields)
        {
            o[key] = value;
        }
        return o;
    }

    private static JsonArray Many<T>(IEnumerable<T> items, Func<T, JsonNode?> describe) => new(items.Select(describe).ToArray());

    private static JsonArray Strings(IEnumerable<string> items) => new(items.Select(s => (JsonNode?)JsonValue.Create(s)).ToArray());

    private static JsonNode? Opt<T>(T? item, Func<T, JsonNode> describe)
        where T : class => item is null ? null : describe(item);

    public static JsonNode Value(object? v) => v switch
    {
        null => Kind("null"),
        bool b => Kind("bool", ("value", b)),
        long l => Kind("int", ("value", l.ToString(System.Globalization.CultureInfo.InvariantCulture))),
        double d => Kind("float", ("bits", Bits(d))),
        DbDecimal m => Kind("decimal", ("mantissa", m.Mantissa.ToString(System.Globalization.CultureInfo.InvariantCulture)), ("scale", (int)m.Scale)),
        string s => Kind("text", ("value", s)),
        byte[] bytes => Kind("bytes", ("hex", Hex(bytes))),
        Guid g => Kind("uuid", ("hex", Hex(Values.UuidBytes(g)))),
        Timestamp t => Kind("timestamp", ("micros", t.Micros.ToString(System.Globalization.CultureInfo.InvariantCulture))),
        CalendarDate date => Kind("date", ("days", date.Days)),
        Json json => Kind("json", ("text", json.Text)),
        object?[] items => Kind("list", ("items", Many(items, Value))),
        _ => throw new ArgumentException($"not a value as the wire holds it: {v.GetType()}"),
    };

    public static JsonNode Type(ColumnType t) => t switch
    {
        ColumnType.Primitive p => Kind(Snake(p.Kind.ToString())),
        ColumnType.DecimalType d => Kind("decimal", ("precision", d.Precision is byte p ? (JsonNode)(int)p : null), ("scale", d.Scale is byte s ? (JsonNode)(int)s : null)),
        ColumnType.ListType l => Kind("list", ("of", Type(l.Of))),
        _ => throw new ArgumentException(t.ToString()),
    };

    public static JsonNode Expr(ExprNode e) => e switch
    {
        ExprNode.Constant c => Kind("value", ("value", Value(c.Value))),
        ExprNode.Column c => Kind("column", ("table", c.Table), ("name", c.Name)),
        ExprNode.Excluded x => Kind("excluded", ("name", x.Name)),
        ExprNode.Old o => Kind("old", ("name", o.Name)),
        ExprNode.Depth => Kind("depth"),
        ExprNode.Rank => Kind("rank"),
        ExprNode.Not n => Kind("not", ("expr", Expr(n.Expr))),
        ExprNode.And a => Kind("and", ("parts", Many(a.Parts, Expr))),
        ExprNode.Or o => Kind("or", ("parts", Many(o.Parts, Expr))),
        ExprNode.Cmp c => Kind("cmp", ("op", Snake(c.Op.ToString())), ("left", Expr(c.Left)), ("right", Expr(c.Right))),
        ExprNode.IsNull n => Kind("is_null", ("expr", Expr(n.Expr)), ("negated", n.Negated)),
        ExprNode.In i => Kind("in", ("expr", Expr(i.Expr)), ("list", Expr(i.Items)), ("negated", i.Negated)),
        ExprNode.Like l => Kind("like", ("expr", Expr(l.Expr)), ("pattern", Expr(l.Pattern)), ("case_insensitive", l.CaseInsensitive), ("negated", l.Negated)),
        ExprNode.Arith a => Kind("arith", ("op", Snake(a.Op.ToString())), ("left", Expr(a.Left)), ("right", Expr(a.Right))),
        ExprNode.Neg n => Kind("neg", ("expr", Expr(n.Expr))),
        ExprNode.Call c => Kind("call", ("func", Snake(c.Func.ToString())), ("args", Many(c.Args, Expr))),
        ExprNode.Case c => Kind("case", ("branches", Many(c.Branches, b => new JsonObject { ["when"] = Expr(b.When), ["then"] = Expr(b.Then) })), ("otherwise", Opt(c.Otherwise, Expr))),
        ExprNode.Cast c => Kind("cast", ("expr", Expr(c.Expr)), ("to", Type(c.To)), ("lenient", c.Lenient)),
        ExprNode.List l => Kind("list", ("items", Many(l.Items, Expr))),
        ExprNode.Agg a => Kind("agg", ("func", Snake(a.Func.ToString())), ("arg", Opt(a.Arg, Expr)), ("filter", Opt(a.Filter, Expr)), ("distinct", a.Distinct)),
        ExprNode.Subquery s => Kind("subquery", ("subquery", Snake(s.Kind.ToString())), ("query", Query(s.Query))),
        _ => throw new ArgumentException(e.ToString()),
    };

    private static JsonNode Select(SelectSpec s) => new JsonObject { ["name"] = s.Name, ["expr"] = Expr(s.Expr) };

    private static JsonNode Bound(BoundSpec b) => b switch
    {
        BoundSpec.Unbounded => Kind("unbounded"),
        BoundSpec.Included i => Kind("included", ("values", Many(i.Values, Expr))),
        BoundSpec.Excluded x => Kind("excluded", ("values", Many(x.Values, Expr))),
        _ => throw new ArgumentException(b.ToString()),
    };

    private static JsonNode Range(KeyRangeSpec k) => new JsonObject { ["lower"] = Bound(k.Lower), ["upper"] = Bound(k.Upper), ["nulls"] = k.Nulls };

    private static JsonNode Access(AccessSpec a) => a switch
    {
        AccessSpec.Primary p => Kind("primary", ("ranges", Many(p.Ranges, Range)), ("reverse", p.Reverse)),
        AccessSpec.Index i => Kind("index", ("index", i.Name), ("ranges", Many(i.Ranges, Range)), ("reverse", i.Reverse)),
        AccessSpec.Walk w => Kind(
            "walk",
            ("start", Many(w.Start, s => Many(s, Expr))),
            ("parent", w.Parent),
            ("direction", Snake(w.Direction.ToString())),
            ("index", w.IndexName),
            ("prune", Opt(w.Prune, Expr)),
            ("stop", Opt(w.Stop, Expr)),
            ("max_depth", w.MaxDepth)),
        AccessSpec.Search s => Kind("search", ("index", s.IndexName), ("prefix", Many(s.Prefix, Expr)), ("query", Expr(s.Query)), ("match_prefix", s.MatchPrefix)),
        _ => throw new ArgumentException(a.ToString()),
    };

    public static JsonNode Query(QuerySpec q) => new JsonObject
    {
        ["table"] = q.Table,
        ["alias"] = q.Alias,
        ["access"] = Access(q.Access),
        ["joins"] = Many(q.Joins, j => new JsonObject { ["kind"] = Snake(j.Kind.ToString()), ["query"] = Query(j.Query) }),
        ["unnest"] = Opt(q.Unnest, Select),
        ["filter"] = Opt(q.Filter, Expr),
        ["group_by"] = Many(q.GroupBy, Expr),
        ["having"] = Opt(q.Having, Expr),
        ["order_by"] = Many(q.OrderBy, o => new JsonObject { ["expr"] = Expr(o.Expr), ["desc"] = o.Desc, ["nulls_last"] = o.NullsLast }),
        ["offset"] = q.Offset.ToString(System.Globalization.CultureInfo.InvariantCulture),
        ["limit"] = q.Limit?.ToString(System.Globalization.CultureInfo.InvariantCulture),
        ["select"] = Many(q.Select, Select),
        ["distinct"] = q.Distinct,
        ["with_total"] = q.WithTotal,
    };

    private static JsonNode Assign(AssignSpec a) => new JsonObject { ["column"] = a.Column, ["value"] = Expr(a.Value) };

    public static JsonNode Insert(InsertSpec i) => new JsonObject
    {
        ["table"] = i.Table,
        ["columns"] = Strings(i.Columns),
        ["source"] = i.Source switch
        {
            InsertSource.Rows rows => Kind("values", ("rows", Many(rows.Values, row => Many(row, Expr)))),
            InsertSource.FromQuery q => Kind("query", ("query", Query(q.Query))),
            _ => throw new ArgumentException(i.Source.ToString()),
        },
        ["on_conflict"] = i.OnConflict switch
        {
            OnConflictSpec.Error => Kind("error"),
            OnConflictSpec.DoNothing n => Kind("do_nothing", ("target", n.Target)),
            OnConflictSpec.DoUpdate u => Kind("do_update", ("target", u.Target), ("set", Many(u.Set, Assign)), ("filter", Opt(u.Filter, Expr))),
            _ => throw new ArgumentException(i.OnConflict.ToString()),
        },
        ["returning"] = Many(i.Returning, Select),
    };

    public static JsonNode Update(UpdateSpec u) => new JsonObject { ["rows"] = Query(u.Rows), ["set"] = Many(u.Set, Assign), ["returning"] = Many(u.Returning, Select) };

    public static JsonNode Delete(DeleteSpec d) => new JsonObject { ["rows"] = Query(d.Rows), ["returning"] = Many(d.Returning, Select) };

    private static JsonNode Column(ColumnSpec c) => new JsonObject
    {
        ["name"] = c.Name,
        ["type"] = Type(c.Type),
        ["nullable"] = c.Nullable,
        ["default"] = Opt(c.Default, Expr),
        ["auto_increment"] = c.AutoIncrement,
        ["keep_start"] = c.KeepStart,
    };

    private static JsonNode Index(IndexSpec i) => new JsonObject
    {
        ["name"] = i.Name,
        ["keys"] = Many(i.Keys, k => new JsonObject { ["expr"] = Expr(k.Expr), ["desc"] = k.Desc, ["each"] = k.Each }),
        ["unique"] = i.Unique,
        ["filter"] = Opt(i.Filter, Expr),
        ["index"] = i.Kind switch
        {
            IndexKind.Ordered => Kind("ordered"),
            IndexKind.FullText f => Kind("full_text", ("config", Snake(f.Config.ToString())), ("fields", Many(f.Fields, field => new JsonObject { ["expr"] = Expr(field.Expr), ["weight_bits"] = Bits(field.Weight) }))),
            IndexKind.Summary s => Kind("summary", ("names", Strings(s.Names)), ("totals", Many(s.Totals, t => new JsonObject { ["name"] = t.Name, ["expr"] = Expr(t.Expr) }))),
            _ => throw new ArgumentException(i.Kind.ToString()),
        },
    };

    public static JsonNode Table(TableSpec t) => new JsonObject
    {
        ["name"] = t.Name,
        ["columns"] = Many(t.Columns, Column),
        ["primary_key"] = Strings(t.PrimaryKey),
        ["indexes"] = Many(t.Indexes, Index),
        ["foreign_keys"] = Many(t.ForeignKeys, fk => new JsonObject
        {
            ["name"] = fk.Name,
            ["columns"] = Strings(fk.Columns),
            ["ref_table"] = fk.RefTable,
            ["ref_columns"] = Strings(fk.RefColumns),
            ["on_delete"] = Snake(fk.OnDelete.ToString()),
        }),
        ["checks"] = Many(t.Checks, c => new JsonObject { ["name"] = c.Name, ["expr"] = Expr(c.Expr) }),
        ["volatile"] = t.Volatile,
    };

    private static JsonNode Ddl(Ddl d) => d switch
    {
        Ast.Ddl.CreateTable c => Kind("create_table", ("def", Table(c.Def)), ("if_not_exists", c.IfNotExists)),
        Ast.Ddl.DropTable c => Kind("drop_table", ("name", c.Name), ("if_exists", c.IfExists)),
        Ast.Ddl.AddColumn c => Kind("add_column", ("table", c.Table), ("column", Column(c.Column)), ("if_not_exists", c.IfNotExists)),
        Ast.Ddl.DropColumn c => Kind("drop_column", ("table", c.Table), ("column", c.Column), ("if_exists", c.IfExists)),
        Ast.Ddl.CreateIndex c => Kind("create_index", ("table", c.Table), ("index", Index(c.Index)), ("if_not_exists", c.IfNotExists)),
        Ast.Ddl.DropIndex c => Kind("drop_index", ("table", c.Table), ("index", c.Index), ("if_exists", c.IfExists)),
        _ => throw new ArgumentException(d.ToString()),
    };

    private static JsonNode Admin(AdminRequest a) => a switch
    {
        AdminRequest.CreateDatabase c => Kind("create_database", ("name", c.Name), ("password", c.Password), ("if_not_exists", c.IfNotExists)),
        AdminRequest.DropDatabase c => Kind("drop_database", ("name", c.Name), ("if_exists", c.IfExists)),
        AdminRequest.SetPassword c => Kind("set_password", ("name", c.Name), ("password", c.Password)),
        AdminRequest.ListDatabases => Kind("list_databases"),
        AdminRequest.Checkpoint => Kind("checkpoint"),
        AdminRequest.Check => Kind("check"),
        AdminRequest.Stats => Kind("stats"),
        AdminRequest.Dump c => Kind("dump", ("databases", Strings(c.Databases))),
        AdminRequest.RestoreBegin c => Kind("restore_begin", ("replace", c.Replace)),
        AdminRequest.RestoreChunk c => Kind("restore_chunk", ("hex", Hex(c.Bytes.Span))),
        AdminRequest.RestoreEnd => Kind("restore_end"),
        _ => throw new ArgumentException(a.ToString()),
    };

    public static JsonNode Request(Request r) => r switch
    {
        Ast.Request.Hello h => Kind("hello", ("version", h.Version), ("database", h.Database), ("password", h.Password), ("client", h.Client)),
        Ast.Request.Ping => Kind("ping"),
        Ast.Request.Begin b => Kind("begin", ("txn", Snake(b.Txn.ToString())), ("lock_wait_ms", b.LockWaitMs.ToString(System.Globalization.CultureInfo.InvariantCulture))),
        Ast.Request.Commit => Kind("commit"),
        Ast.Request.Rollback => Kind("rollback"),
        Ast.Request.Savepoint s => Kind("savepoint", ("name", s.Name)),
        Ast.Request.RollbackTo s => Kind("rollback_to", ("name", s.Name)),
        Ast.Request.Release s => Kind("release", ("name", s.Name)),
        Ast.Request.Query q => Kind("query", ("query", Query(q.Spec))),
        Ast.Request.Insert i => Kind("insert", ("insert", Insert(i.Spec))),
        Ast.Request.Update u => Kind("update", ("update", Update(u.Spec))),
        Ast.Request.Delete d => Kind("delete", ("delete", Delete(d.Spec))),
        Ast.Request.Schema s => Kind("ddl", ("ddl", Ddl(s.Change))),
        Ast.Request.Describe => Kind("describe"),
        Ast.Request.Lock l => Kind("lock", ("name", l.Name), ("wait_ms", l.WaitMs.ToString(System.Globalization.CultureInfo.InvariantCulture))),
        Ast.Request.Unlock u => Kind("unlock", ("name", u.Name)),
        Ast.Request.Now => Kind("now"),
        Ast.Request.Admin a => Kind("admin", ("admin", Admin(a.Command))),
        Ast.Request.Batch b => Kind("batch", ("items", Many(b.Items, item => new JsonObject { ["statement"] = Request(item.Statement), ["expect"] = item.Expect?.ToString(System.Globalization.CultureInfo.InvariantCulture) }))),
        Ast.Request.Shard { Asked: ShardRequest.Moment m } => Kind("moment", ("request", Request(m.Asked))),
        _ => throw new ArgumentException(r.ToString()),
    };

    /// <summary>Describes a response as this client decoded it.</summary>
    public static JsonNode Response(Response r) => r switch
    {
        Ast.Response.Ok => Kind("ok"),
        Ast.Response.Hello h => Kind("hello", ("version", h.Version), ("server", h.Server)),
        Ast.Response.Rows rows => Kind(
            "rows",
            ("more", rows.More),
            ("columns", Strings(rows.Set.Columns)),
            ("affected", rows.Set.Affected.ToString(System.Globalization.CultureInfo.InvariantCulture)),
            ("total", rows.Set.Total?.ToString(System.Globalization.CultureInfo.InvariantCulture)),
            ("rows", Many(rows.Set.Values, row => Many(row, Value)))),
        Ast.Response.Tables t => Kind("tables", ("tables", Many(t.List, Table))),
        Ast.Response.Flag f => Kind("flag", ("value", f.Value)),
        Ast.Response.Time t => Kind("time", ("micros", t.Micros.ToString(System.Globalization.CultureInfo.InvariantCulture))),
        Ast.Response.Names n => Kind("names", ("names", Strings(n.List))),
        Ast.Response.Text t => Kind("text", ("text", t.Value)),
        Ast.Response.Chunk c => Kind("chunk", ("hex", Hex(c.Bytes))),
        Ast.Response.Error e => Kind(
            "error",
            ("code", (int)e.Exception.Code),
            ("code_name", e.Exception.Code.ToString()),
            ("message", e.Exception.Message),
            ("constraint", e.Exception.Constraint),
            ("table", e.Exception.Table)),
        _ => throw new ArgumentException(r.ToString()),
    };

    /// <summary>JSON with every object's keys in order, so that two descriptions compare as text.</summary>
    public static string Canonical(JsonNode? node)
    {
        static JsonNode? Sorted(JsonNode? n) => n switch
        {
            JsonObject o => new JsonObject(o.OrderBy(p => p.Key, StringComparer.Ordinal).Select(p => KeyValuePair.Create(p.Key, Sorted(p.Value)))),
            JsonArray a => new JsonArray(a.Select(Sorted).ToArray()),
            null => null,
            _ => JsonNode.Parse(n.ToJsonString()),
        };
        return Sorted(node)?.ToJsonString(new JsonSerializerOptions { Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping }) ?? "null";
    }

    // ------------------------------------------------- reading requests back

    /// <summary>
    /// A request read back from its payload with the client's own readers
    /// (the ones the server's answers need) and a few more for the
    /// requests a client never reads.
    /// </summary>
    /// <summary>One request, without a timeout of its own: the whole of one, or one inside another.</summary>
    public static Request GetRequest(Reader r)
    {
        return r.U8() switch
        {
            1 => new Ast.Request.Hello(r.U32(), r.Text(), r.Text(), r.Text()),
            2 => new Ast.Request.Ping(),
            3 => new Ast.Request.Begin(r.Choice<TxnKind>("kind of transaction"), r.Varint()),
            4 => new Ast.Request.Commit(),
            5 => new Ast.Request.Rollback(),
            6 => new Ast.Request.Savepoint(r.Text()),
            7 => new Ast.Request.RollbackTo(r.Text()),
            8 => new Ast.Request.Release(r.Text()),
            9 => new Ast.Request.Query(Codec.GetQuery(r)),
            10 => new Ast.Request.Insert(Codec.GetInsert(r)),
            11 => new Ast.Request.Update(Codec.GetUpdate(r)),
            12 => new Ast.Request.Delete(Codec.GetDelete(r)),
            13 => new Ast.Request.Schema(r.U8() switch
            {
                1 => new Ast.Ddl.CreateTable(Codec.GetTable(r), r.Flag()),
                2 => new Ast.Ddl.DropTable(r.Text(), r.Flag()),
                3 => new Ast.Ddl.AddColumn(r.Text(), Codec.GetColumn(r), r.Flag()),
                4 => new Ast.Ddl.DropColumn(r.Text(), r.Text(), r.Flag()),
                5 => new Ast.Ddl.CreateIndex(r.Text(), Codec.GetIndex(r), r.Flag()),
                6 => new Ast.Ddl.DropIndex(r.Text(), r.Text(), r.Flag()),
                _ => throw new ProtocolException("unknown schema change"),
            }),
            14 => new Ast.Request.Describe(),
            15 => new Ast.Request.Lock(r.Text(), r.Varint()),
            16 => new Ast.Request.Unlock(r.Text()),
            17 => new Ast.Request.Now(),
            18 => new Ast.Request.Admin(r.U8() switch
            {
                1 => new AdminRequest.CreateDatabase(r.Text(), r.Text(), r.Flag()),
                2 => new AdminRequest.DropDatabase(r.Text(), r.Flag()),
                3 => new AdminRequest.SetPassword(r.Text(), r.Text()),
                4 => new AdminRequest.ListDatabases(),
                5 => new AdminRequest.Checkpoint(),
                6 => new AdminRequest.Check(),
                7 => new AdminRequest.Stats(),
                8 => new AdminRequest.Dump(r.Texts()),
                9 => new AdminRequest.RestoreBegin(r.Flag()),
                10 => new AdminRequest.RestoreChunk(r.Blob()),
                11 => new AdminRequest.RestoreEnd(),
                12 => new AdminRequest.CreateRole(r.Text(), r.Text(), r.Flag()),
                13 => new AdminRequest.DropRole(r.Text(), r.Flag()),
                14 => new AdminRequest.SetRolePassword(r.Text(), r.Text()),
                15 => new AdminRequest.Grant(r.Text(), r.OptText(), Rights.FromBits(r.U8())),
                16 => new AdminRequest.Revoke(r.Text(), r.OptText(), Rights.FromBits(r.U8())),
                17 => new AdminRequest.ListRoles(),
                18 => new AdminRequest.Base(r.Texts()),
                19 => new AdminRequest.Archive(r.Text(), r.Flag()),
                20 => new AdminRequest.Recover(r.Text(), r.U8() switch
                {
                    0 => new Moment.End(),
                    1 => new Moment.Time(r.Zigzag()),
                    2 => new Moment.Position(r.Varint(), r.Varint()),
                    _ => throw new ProtocolException("unknown moment"),
                }, r.Text(), r.Flag(), r.Text()),
                21 => new AdminRequest.Hold(r.Text()),
                22 => new AdminRequest.Attach(r.Text(), r.Flag()),
                23 => new AdminRequest.Detach(r.Text()),
                24 => new AdminRequest.CreateSharded(r.Text(), r.Text(), checked((uint)r.Varint()), r.Flag()),
                25 => new AdminRequest.Shard(r.Text(), checked((uint)r.Varint()), r.List(static r => (r.Text(), (IReadOnlyList<string>)r.Texts()))),
                _ => throw new ProtocolException("unknown administrative request"),
            }),
            19 => new Ast.Request.Prepared(r.Varint(), r.Flag() ? GetRequest(r) : null, r.List(Codec.GetValue)),
            20 => new Ast.Request.BeginWith(r.Choice<TxnKind>("kind of transaction"), r.Varint(), GetRequest(r)),
            21 => new Ast.Request.Batch(r.List(static r => new BatchItem(GetRequest(r), r.Flag() ? r.Varint() : null))),
            22 => new Ast.Request.Explain(GetRequest(r)),
            23 => new Ast.Request.Shard(r.U8() switch
            {
                1 => new ShardRequest.Map(),
                2 => new ShardRequest.CreateTable(Codec.GetTable(r), checked((uint)r.Varint()), r.Flag()),
                12 => new ShardRequest.Moment(GetRequest(r)),
                _ => throw new ProtocolException("unknown request of a sharded database"),
            }),
            _ => throw new ProtocolException("unknown request"),
        };
    }

    public static Request DecodeRequest(byte[] payload, out ulong timeoutMs)
    {
        var r = new Reader(payload);
        timeoutMs = r.Varint();
        Request request = GetRequest(r);
        r.Finish();
        return request;
    }
}
