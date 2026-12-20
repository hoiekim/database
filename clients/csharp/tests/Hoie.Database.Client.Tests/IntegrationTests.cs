// This client against a real server: every kind of request, over TCP.
// Or, with DATABASE_TEST_EMBEDDED (Server.cs), against a directory held
// in this process, but for what only a server has.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net.Security;
using System.Net.Sockets;
using System.Numerics;
using System.Security.Authentication;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text.Json.Nodes;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;
using Xunit;
using static Hoie.Database.Client.Expr;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

// The servers of the two classes are not started at once, and their tests
// do not run beside each other's: a test that times a statement, or weighs
// this process's memory, is not disturbed by the other class's work.
[CollectionDefinition("server", DisableParallelization = true)]
public sealed class ServerCollection
{
}

internal static class Check
{
    public static async Task<DbException> CodeAsync(ErrorCode expected, Func<Task> attempt)
    {
        var e = await Assert.ThrowsAsync<DbException>(attempt);
        Assert.True(e.Code == expected, $"expected {expected}, got {e.Code}: {e.Message}");
        return e;
    }

    public static string[] Text(IEnumerable<object?> values) => values.Select(v => v?.ToString() ?? "null").ToArray();

    public static string TableBytes(TableSpec table)
    {
        var w = new Writer();
        Codec.PutTable(w, table);
        return Describe.Hex(w.ToArray());
    }

    public static string IndexBytes(IndexSpec index)
    {
        var w = new Writer();
        Codec.PutIndex(w, index);
        return Describe.Hex(w.ToArray());
    }
}

[Collection("server")]
public sealed class IntegrationTests : IClassFixture<ServerFixture>
{
    private readonly ServerFixture _fixture;

    public IntegrationTests(ServerFixture fixture) => _fixture = fixture;

    private Server Server => _fixture.Server;

    private static Task<DbException> CodeAsync(ErrorCode expected, Func<Task> attempt) => Check.CodeAsync(expected, attempt);

    private static string[] Text(IEnumerable<object?> values) => Check.Text(values);

    private static TableDef Users() =>
        new TableDef("users")
            .Column(new ColumnDef("id", ColumnType.Int).AutoIncrement())
            .Column(new ColumnDef("name", ColumnType.Text))
            .Column(new ColumnDef("email", ColumnType.Text).Nullable())
            .Column(new ColumnDef("age", ColumnType.Int).Default(0))
            .Column(new ColumnDef("created", ColumnType.Timestamp).DefaultNow())
            .PrimaryKey(["id"])
            .Unique("users_name_key", ["name"])
            .Index(new IndexDef("users_email").OnExpr(Col("email").Lower()).Unique().Filter(Col("email").IsNotNull()))
            .Check("age_not_negative", Col("age").Ge(0));

    private static TableDef Orders() =>
        new TableDef("orders")
            .Column(new ColumnDef("id", ColumnType.Uuid).DefaultRandomUuid())
            .Column(new ColumnDef("user_id", ColumnType.Int))
            .Column(new ColumnDef("day", ColumnType.Date))
            .Column(new ColumnDef("amount", ColumnType.DecimalOf(15, 2)))
            .Column(new ColumnDef("paid", ColumnType.Bool).Default(false))
            .PrimaryKey(["id"])
            .Index(new IndexDef("orders_user_day").On(["user_id"]).OnDesc("day").On(["id"]))
            .ForeignKey(["user_id"], "users", OnDelete.Cascade);

    private static CalendarDate Day(int n) => CalendarDate.FromYmd(2026, 1, n);

    /// <summary>A database of its own for each test.</summary>
    private async Task<(string Name, DbClient Db)> FreshAsync()
    {
        ServerFixture.NeedAny();
        string name = $"t_{Convert.ToHexString(System.Security.Cryptography.RandomNumberGenerator.GetBytes(6)).ToLowerInvariant()}";
        return (name, _fixture.Keep(await Server.ClientAsync(name)));
    }

    private async Task<DbClient> AnotherAsync(string name, Func<Config, Config>? settings = null) =>
        _fixture.Keep(await Server.ClientAsync(name, settings));

    [Fact]
    public async Task TablesColumnsAndIndexes()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(Users());
        await db.CreateTableAsync(Orders());
        await CodeAsync(ErrorCode.AlreadyExists, () => db.CreateTableAsync(Users()));
        await db.CreateTableIfNotExistsAsync(Users());

        // What the server holds is what was sent, read back through the
        // decoders for definitions, expressions and types.
        var described = (await db.DescribeAsync()).ToDictionary(t => t.Name);
        Assert.Equal(["orders", "users"], described.Keys.Order());
        Assert.Equal(Check.TableBytes(Users().Spec), Check.TableBytes(described["users"]));
        // But for a foreign key to a primary key, whose columns the server has filled in.
        TableSpec sent = Orders().Spec;
        Assert.Empty(sent.ForeignKeys[0].RefColumns);
        TableSpec stored = sent with { ForeignKeys = [sent.ForeignKeys[0] with { RefColumns = ["id"] }] };
        Assert.Equal(Check.TableBytes(stored), Check.TableBytes(described["orders"]));
        Assert.Equal(Check.TableBytes(stored), Check.TableBytes((await db.DescribeTableAsync("orders"))!));
        Assert.Null(await db.DescribeTableAsync("nothing"));

        await db.AddColumnAsync("users", new ColumnDef("tags", ColumnType.List(ColumnType.Text)).Default(new[] { "new" }));
        await db.AddColumnIfNotExistsAsync("users", new ColumnDef("tags", ColumnType.List(ColumnType.Text)));
        await db.CreateIndexAsync("users", new IndexDef("users_tags").OnEach(Col("tags")));
        await db.CreateIndexIfNotExistsAsync("users", new IndexDef("users_tags").OnEach(Col("tags")));
        await db.InsertAsync(Insert.Into("users").Set("name", "ann"));
        var tagged = await db.QueryAsync(Query.Table("users").Index("users_tags", KeyRange.Eq(["new"])));
        Assert.Equal(["ann"], tagged.Column("name"));
        TableSpec? table = await db.DescribeTableAsync("users");
        Assert.Equal(ColumnType.List(ColumnType.Text), table!.Columns.Single(c => c.Name == "tags").Type);
        Assert.Contains(table.Indexes, i => i.Name == "users_tags");

        await db.DropIndexAsync("users", "users_tags");
        await db.DropIndexIfExistsAsync("users", "users_tags");
        await CodeAsync(ErrorCode.NotFound, () => db.DropIndexAsync("users", "users_tags"));
        await db.DropColumnAsync("users", "tags");
        await db.DropColumnIfExistsAsync("users", "tags");
        await db.DropTableAsync("orders");
        await db.DropTableIfExistsAsync("orders");
        await CodeAsync(ErrorCode.NotFound, () => db.DropTableAsync("orders"));
        await CodeAsync(ErrorCode.NotFound, () => db.QueryAsync(Query.Table("orders").Planned()));
    }

    [Fact]
    public async Task SummaryIndexesMadeWithATableAndOnOneDescribedKeptByEveryWrite()
    {
        var (_, db) = await FreshAsync();
        // With its table: the index of the golden vector, which the Rust
        // client builds to the same bytes (BuildersTests).
        var table = new TableDef("orders")
            .Column(new ColumnDef("id", ColumnType.Int))
            .Column(new ColumnDef("customer", ColumnType.Text))
            .Column(new ColumnDef("tags", ColumnType.List(ColumnType.Text)).Default(Array.Empty<object>()))
            .Column(new ColumnDef("amount", ColumnType.Int))
            .Column(new ColumnDef("paid", ColumnType.Bool).Default(false))
            .Column(new ColumnDef("note", ColumnType.Text).Nullable().KeepStart(64))
            .PrimaryKey(["id"])
            .Index(Summary.OrdersByTag());
        await db.CreateTableAsync(table);
        Assert.Equal(Check.TableBytes(table.Spec), Check.TableBytes((await db.DescribeTableAsync("orders"))!));

        Task<Rows> Add(long id, string customer, string[] tags, long amount, bool paid = false) =>
            db.InsertAsync(Insert.Into("orders").Set("id", id).Set("customer", customer).Set("tags", tags).Set("amount", amount).Set("paid", paid));
        await Add(1, "ann", ["a", "b"], 10);
        await Add(2, "ann", ["a"], 5, true);
        await Add(3, "bob", ["b"], 7);
        await Add(4, "bob", [], 3); // Under no tag: in no group of orders_by_tag.
        await Add(5, "ann", ["a"], -1); // Left out by the index's filter.

        // On a table that exists, and has rows: they are counted at once.
        var byCustomer = new IndexDef("orders_by_customer").On(["customer"]).Summary(["customer"], [("count", Count()), ("total", Sum(Col("amount")))]);
        await db.CreateIndexAsync("orders", byCustomer);
        await db.CreateIndexIfNotExistsAsync("orders", byCustomer);
        TableSpec described = (await db.DescribeTableAsync("orders"))!;
        Assert.Equal([Check.IndexBytes(Summary.OrdersByTag().Spec), Check.IndexBytes(byCustomer.Spec)], described.Indexes.Select(Check.IndexBytes));
        Assert.Equal(64u, described.Columns.Single(c => c.Name == "note").KeepStart);

        async Task<Dictionary<string, object?>[]> Groups(string index, KeyRange? range = null) =>
            (await db.QueryAsync(Query.Table("orders").Index(index, range ?? KeyRange.All()))).Objects();
        static Dictionary<string, object?> Tag(string tag, long count, long unpaid, long total, long least, long most) =>
            new() { ["customer"] = "ann", ["tag"] = tag, ["count"] = count, ["unpaid"] = unpaid, ["total"] = total, ["least"] = least, ["most"] = most };
        static Dictionary<string, object?> Customer(string customer, long count, long total) =>
            new() { ["customer"] = customer, ["count"] = count, ["total"] = total };
        Assert.Equal([Tag("a", 2, 1, 15, 5, 10), Tag("b", 1, 1, 10, 10, 10)], await Groups("orders_by_tag", KeyRange.Eq(["ann"])));
        Assert.Equal(
            [new Dictionary<string, object?> { ["customer"] = "bob", ["tag"] = "b", ["count"] = 1L, ["unpaid"] = 1L, ["total"] = 7L, ["least"] = 7L, ["most"] = 7L }],
            await Groups("orders_by_tag", KeyRange.Eq(["bob"])));
        Assert.Equal([Customer("ann", 3, 14), Customer("bob", 2, 10)], await Groups("orders_by_customer"));

        // An update moves a row between groups and changes its totals.
        await db.UpdateAsync(Update.Table("orders").Key([2]).Set("amount", 20).Set("tags", new[] { "b" }));
        Assert.Equal([Tag("a", 1, 1, 10, 10, 10), Tag("b", 2, 1, 30, 10, 20)], await Groups("orders_by_tag", KeyRange.Eq(["ann"])));
        await db.UpdateAsync(Update.Table("orders").Key([1]).Set("paid", true));
        Assert.Equal([Tag("a", 1, 0, 10, 10, 10), Tag("b", 2, 0, 30, 10, 20)], await Groups("orders_by_tag", KeyRange.Eq(["ann"])));
        // A delete takes a row out, and a group with no rows left goes.
        await db.DeleteAsync(Delete.From("orders").Key([1]));
        Assert.Equal([Tag("b", 1, 0, 20, 20, 20)], await Groups("orders_by_tag", KeyRange.Eq(["ann"])));
        Assert.Equal([Customer("ann", 2, 19), Customer("bob", 2, 10)], await Groups("orders_by_customer"));
        // The rows of a summary are filtered and ordered as any table's.
        var busiest = await db.QueryAsync(Query.Table("orders").Index("orders_by_customer", KeyRange.All()).Filter(Col("total").Gt(15)).OrderBy(Col("total").Desc()));
        Assert.Equal(["ann"], Text(busiest.Column("customer")));

        await db.DropIndexAsync("orders", "orders_by_customer");
        Assert.Equal([Check.IndexBytes(Summary.OrdersByTag().Spec)], (await db.DescribeTableAsync("orders"))!.Indexes.Select(Check.IndexBytes));
    }

    [Fact]
    public async Task EveryKindOfValueComesBackAsItWent()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(
            new TableDef("things")
                .Column(new ColumnDef("id", ColumnType.Int))
                .Column(new ColumnDef("flag", ColumnType.Bool).Nullable())
                .Column(new ColumnDef("n", ColumnType.Int).Nullable())
                .Column(new ColumnDef("x", ColumnType.Float).Nullable())
                .Column(new ColumnDef("money", ColumnType.DecimalOf(15, 2)).Nullable())
                .Column(new ColumnDef("exact", ColumnType.Decimal).Nullable())
                .Column(new ColumnDef("text", ColumnType.Text).Nullable())
                .Column(new ColumnDef("blob", ColumnType.Bytes).Nullable())
                .Column(new ColumnDef("uid", ColumnType.Uuid).Nullable())
                .Column(new ColumnDef("at", ColumnType.Timestamp).Nullable())
                .Column(new ColumnDef("day", ColumnType.Date).Nullable())
                .Column(new ColumnDef("doc", ColumnType.Json).Nullable())
                .Column(new ColumnDef("tags", ColumnType.List(ColumnType.Text)).Nullable())
                .Column(new ColumnDef("grid", ColumnType.List(ColumnType.List(ColumnType.Int))).Nullable())
                .PrimaryKey(["id"]));
        string[] columns = ["id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day", "doc", "tags", "grid"];
        var uid = Guid.Parse("6f9619ff-8b86-d011-b42d-00c04fc964ff");
        var at = new Timestamp(1_772_706_030_123_456);
        var doc = new Dictionary<string, object?> { ["b"] = 1, ["a"] = new object?[] { 1, 2.5, null, new Dictionary<string, object?> { ["k"] = "v" } } };
        await db.InsertAsync(
            Insert.Into("things")
                .Columns(columns)
                .Values([1, true, long.MinValue, 1.5, DbDecimal.Parse("12.34"), DbDecimal.Parse("-0.000001"), "héllo, wörld: 日本語 🚀", new byte[] { 0, 255, 7 }, uid, at, Day(5), doc, new[] { "a", "b" }, new[] { new[] { 1, 2 }, [], [3] }])
                .Values([2, false, long.MaxValue, double.NegativeInfinity, DbDecimal.Parse("5"), DbDecimal.Parse("123456789012345678.90"), "", Array.Empty<byte>(), Guid.Empty, DateTime.UnixEpoch.AddMilliseconds(1500), CalendarDate.Parse("0001-01-01"), Json.Of("just text"), Array.Empty<string>(), null])
                .Values([3, .. Enumerable.Repeat<object?>(null, 13)]));

        var rows = await db.QueryAsync(Query.Table("things").Planned());
        Assert.Equal(columns, rows.Columns);
        Assert.Equal(3, rows.Affected);
        var (one, two, three) = (rows[0], rows[1], rows[2]);
        Assert.Equal(new object?[] { 1L, true, long.MinValue, 1.5 }, new[] { one["id"], one["flag"], one["n"], one["x"] });
        Assert.Equal("12.34", one["money"]!.ToString());
        Assert.Equal("-0.000001", one["exact"]!.ToString());
        Assert.Equal("héllo, wörld: 日本語 🚀", one["text"]);
        Assert.Equal(new byte[] { 0, 255, 7 }, one["blob"]);
        Assert.Equal(uid, one["uid"]);
        // A timestamp keeps its microseconds, which a DateTime would cut to a tenth.
        Assert.Equal(at, one["at"]);
        Assert.Equal("2026-03-05T10:20:30.123456Z", one["at"]!.ToString());
        Assert.Equal("2026-01-05", one["day"]!.ToString());
        // JSON comes back as its text, its keys in the stored order.
        var json = one.Get<Json>("doc");
        Assert.Equal("{\"a\":[1,2.5,null,{\"k\":\"v\"}],\"b\":1}", json.Text);
        Assert.Equal("v", json.Element.GetProperty("a")[3].GetProperty("k").GetString());
        Assert.Equal(new object?[] { "a", "b" }, one["tags"]);
        Assert.Equal(new object?[] { new object?[] { 1L, 2L }, Array.Empty<object?>(), new object?[] { 3L } }, one["grid"]);

        Assert.Equal(long.MaxValue, two.Get<long>("n"));
        Assert.Equal(double.NegativeInfinity, two["x"]);
        // A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
        Assert.Equal("5.00", two["money"]!.ToString());
        Assert.Equal("123456789012345678.90", two["exact"]!.ToString());
        Assert.Equal(("", 0, "00000000-0000-0000-0000-000000000000"), (two["text"], two.Get<byte[]>("blob").Length, two["uid"]!.ToString()));
        // A DateTime was written to its microsecond.
        Assert.Equal(1_500_000, two.Get<Timestamp>("at").Micros);
        Assert.Equal("0001-01-01", two["day"]!.ToString());
        Assert.Equal("just text", two.Get<Json>("doc").Deserialize<string>());
        Assert.Equal(Array.Empty<object?>(), two["tags"]);
        Assert.Equal(new object?[] { 3L }.Concat(Enumerable.Repeat<object?>(null, 13)), three.Values);

        // Values as keys and in expressions.
        Assert.Equal(uid, (await db.GetAsync("things", [1]))!["uid"]);
        async Task<object?[]> IdsAsync(Query q) => (await db.QueryAsync(q.Select("id", Col("id")))).Column();
        Assert.Equal([1L], await IdsAsync(Query.Table("things").Planned().Filter(Col("at").Eq(at))));
        Assert.Equal([1L], await IdsAsync(Query.Table("things").Planned().Filter(Col("money").Gt(DbDecimal.Parse("5.001")))));
        Assert.Equal([1L], await IdsAsync(Query.Table("things").Planned().Filter(Col("doc").JsonText(["a", 3, "k"]).Eq("v"))));
        Assert.Equal([2L], await IdsAsync(Query.Table("things").Planned().Filter(Col("at").Eq(DateTimeOffset.FromUnixTimeMilliseconds(1500)))));
        // A whole number given to a float column is widened by the server.
        await db.UpdateAsync(Update.Table("things").Key([3]).Set("x", 2));
        Assert.Equal(2.0, (await db.GetAsync("things", [3]))!["x"]);

        // The keys of a JSON value come back in the order the server keeps
        // them, in the value and in its text alike.
        await db.UpdateAsync(Update.Table("things").Key([3]).Set("doc", new Dictionary<string, object?> { ["2"] = 1, ["b"] = 2, ["10"] = 3 }));
        var kept = await db.QueryOneAsync(Query.Table("things").Key([3]).Select("doc", Col("doc")).Select("text", Col("doc").Cast(ColumnType.Text)));
        static string[] Keys(string text) => Regex.Matches(text, "\"(\\w+)\":").Select(m => m.Groups[1].Value).ToArray();
        Assert.Equal(["2", "b", "10"], Keys(kept.Get<string>("text")));
        Assert.Equal(["2", "b", "10"], Keys(kept.Get<Json>("doc").Text));

        // What .NET cannot send is refused before it is sent.
        Assert.Throws<ArgumentOutOfRangeException>(() => Query.Row().Select("v", Val(BigInteger.Pow(2, 63))));
        Assert.Throws<ArgumentException>(() => Query.Row().Select("v", Val(new Uri("https://example.com"))));
        Assert.Equal(1L, (await db.QueryOneAsync(Query.Row().Select("v", Val(1))))["v"]);
    }

    [Fact]
    public async Task ATextThatBeginsWithAByteOrderMarkComesBackWithIt()
    {
        // A mail body can begin with U+FEFF. The server keeps it; so must
        // what reads it back.
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(
            new TableDef("mails")
                .Column(new ColumnDef("id", ColumnType.Int))
                .Column(new ColumnDef("body", ColumnType.Text))
                .Column(new ColumnDef("doc", ColumnType.Json))
                .Column(new ColumnDef("tags", ColumnType.List(ColumnType.Text)))
                .PrimaryKey(["id"]));
        const string only = "﻿", letter = "﻿Dear Ann,", twice = "﻿﻿twice";
        await db.InsertAsync(
            Insert.Into("mails")
                .Columns(["id", "body", "doc", "tags"])
                .Values([1, only, Json.Of(only), new[] { only }])
                .Values([2, letter, new Dictionary<string, object?> { ["body"] = letter }, new[] { "﻿a", "b" }])
                .Values([3, twice, Json.Of(twice), Array.Empty<string>()]));

        var rows = await db.QueryAsync(
            Query.Table("mails").Planned()
                .Select("body", Col("body"))
                .Select("doc", Col("doc"))
                .Select("tags", Col("tags"))
                .Select("bytes", Col("body").OctetLength())
                .Select("chars", Col("body").Length()));
        Assert.Equal([only, letter, twice], rows.Column("body"));
        // What the server holds, measured there: the mark is three bytes and one character.
        Assert.Equal([3L, 12L, 11L], rows.Column("bytes"));
        Assert.Equal([1L, 10L, 7L], rows.Column("chars"));
        var docs = rows.Column("doc").Cast<Json>().ToArray();
        Assert.Equal(only, docs[0].Deserialize<string>());
        Assert.Equal(letter, docs[1].Deserialize<Dictionary<string, string>>()!["body"]);
        Assert.Equal(twice, docs[2].Deserialize<string>());
        Assert.Equal(new object?[] { new object?[] { only }, new object?[] { "﻿a", "b" }, Array.Empty<object?>() }, rows.Column("tags"));

        // A member of a JSON value read out as text, and a row found by the mark alone.
        var member = await db.QueryOneAsync(Query.Table("mails").Key([2]).Select("v", Col("doc").JsonText(["body"])));
        Assert.Equal(letter, member["v"]);
        Assert.Equal(only, (await db.GetAsync("mails", [1]))!["body"]);
        var found = await db.QueryAsync(Query.Table("mails").Planned().Filter(Col("body").Eq(only)).Select("id", Col("id")));
        Assert.Equal([1L], found.Column("id"));
    }

    [Fact]
    public async Task InsertUpsertUpdateAndDeleteWithReturning()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(Users());
        var inserted = await db.InsertAsync(Insert.Into("users").Set("name", "ann").Set("email", "Ann@Example.com").Returning(["id", "created"]));
        Assert.Equal(1, inserted.Affected);
        var ann = inserted.One();
        Assert.Equal(1L, ann["id"]);
        var created = ann.Get<Timestamp>("created");
        Assert.True(Math.Abs(created.Micros - (await db.NowAsync()).Micros) < 60_000_000);

        var several = await db.InsertAsync(Insert.Into("users").Columns(["name", "age"]).Values(["bob", 30]).Values(["cy", 40]).ReturningAll());
        Assert.Equal(2, several.Affected);
        Assert.Equal(["id", "name", "email", "age", "created"], several.Columns);
        Assert.Equal(["bob", "cy"], several.Column("name"));

        // An upsert on the name: the existing row is updated, the proposed
        // values read through Excluded().
        var upsert = Insert.Into("users")
            .Set("name", "bob")
            .Set("age", 31)
            .OnConflictUpdate("users_name_key")
            .Update("age", Excluded("age").Add(Col("age")))
            .Returning(["id", "age"])
            .ReturningExpr("was", Old("age"));
        Assert.Equal(new Dictionary<string, object?> { ["id"] = 2L, ["age"] = 61L, ["was"] = 30L }, (await db.InsertAsync(upsert)).One().ToDictionary());
        var skipped = await db.InsertAsync(Insert.Into("users").Set("name", "bob").OnConflictDoNothing());
        Assert.Equal((0L, 0), (skipped.Affected, skipped.Count));
        var copied = await db.InsertAsync(
            Insert.Into("users")
                .Columns(["name", "age"])
                .FromQuery(Query.Table("users").Planned().Select("name", Concat([Col("name"), "2"])).Select("age", Col("age"))));
        Assert.Equal(3, copied.Affected);

        // Compare-and-swap: the count is the answer.
        var swap = Update.Table("users").Key([1]).Filter(Col("age").Eq(0)).Set("age", Col("age").Add(1)).Returning(["age"]).ReturningExpr("was", Old("age"));
        Assert.Equal(new Dictionary<string, object?> { ["age"] = 1L, ["was"] = 0L }, (await db.UpdateAsync(swap)).One().ToDictionary());
        Assert.Equal(0, (await db.UpdateAsync(swap)).Affected);
        Assert.Equal(4, (await db.UpdateAsync(Update.Table("users").Planned().Filter(Col("age").Ge(30)).Set("age", Col("age").Add(100)))).Affected);

        var gone = await db.DeleteAsync(Delete.From("users").Key([3]).Returning(["name"]));
        Assert.Equal("cy", gone.One()["name"]);
        Assert.Null(await db.GetAsync("users", [3]));
        Assert.Equal(3, (await db.DeleteAsync(Delete.From("users").Planned().Filter(Col("name").Like("%2")))).Affected);
        Assert.Equal(["ann", "bob"], (await db.QueryAsync(Query.Table("users").Planned())).Column("name"));
    }

    [Fact]
    public async Task AQueryWithARangeAJoinAFilterAndAggregates()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(Users());
        await db.CreateTableAsync(Orders());
        await db.InsertAsync(Insert.Into("users").Columns(["name", "age"]).Values(["ann", 30]).Values(["bob", 40]).Values(["cy", 50]));
        var insert = Insert.Into("orders").Columns(["user_id", "day", "amount", "paid"]);
        foreach (int user in new[] { 1, 2, 3 })
        {
            for (int n = 1; n <= 10; n++)
            {
                insert = insert.Values([user, Day(n), new DbDecimal(n * user * 25, 2), n % 2 == 0]);
            }
        }
        Assert.Equal(30, (await db.InsertAsync(insert)).Affected);

        // The newest five of one user, through the index, in its order.
        var page = await db.QueryAsync(Query.Table("orders").Index("orders_user_day", KeyRange.Eq([2])).Limit(5).Columns(["day", "amount"]));
        Assert.Equal(new[] { 10, 9, 8, 7, 6 }.Select(n => Day(n).ToString()), Text(page.Column("day")));
        Assert.Equal("5.00", page[0]["amount"]!.ToString());
        // The next page: the entries after a cursor (on a descending key, earlier days).
        var cursor = KeyRange.Within([2], Bound.Excluded([Day(6)]), Bound.Unbounded);
        Assert.Equal(["2026-01-05", "2026-01-04"], Text((await db.QueryAsync(Query.Table("orders").Index("orders_user_day", cursor).Limit(2))).Column("day")));
        var backwards = await db.QueryAsync(Query.Table("orders").Index("orders_user_day", KeyRange.Eq([2])).Reverse().Limit(1));
        Assert.Equal(["2026-01-01"], Text(backwards.Column("day")));

        // Two users' orders joined to their users, filtered, grouped, counted.
        var report = await db.QueryAsync(
            Query.Table("orders")
                .Alias("o")
                .IndexRanges("orders_user_day", [KeyRange.Eq([1]), KeyRange.Eq([3])])
                .Join(Query.Table("users").Alias("u").Key([Col("o.user_id")]).Filter(Col("u.age").Ge(30)))
                .Filter(Col("o.day").Between(Day(3), Day(8)))
                .GroupBy([Col("u.name")])
                .Select("name", Col("u.name"))
                .Select("orders", Count())
                .Select("paid", Count().Filter(Col("o.paid")))
                .Select("total", Sum(Col("o.amount")))
                .Select("largest", Max(Col("o.amount")))
                .Select("days", Collect(Col("o.day")).Distinct())
                .OrderBy(Col("name").Desc()));
        Assert.Equal(["name", "orders", "paid", "total", "largest", "days"], report.Columns);
        var (cy, ann) = (report[0], report[1]);
        Assert.Equal(["cy", "6", "3", "24.75", "6.00"], Text(cy.Values.Take(5)));
        Assert.Equal(["ann", "6", "3", "8.25", "2.00"], Text(ann.Values.Take(5)));
        Assert.Equal(new[] { 3, 4, 5, 6, 7, 8 }.Select(n => Day(n).ToString()), Text(ann.Get<object?[]>("days")).Order());

        // A left join keeps the rows without a match; a subquery reads the enclosing row.
        await db.InsertAsync(Insert.Into("users").Set("name", "dee"));
        static Query Own() => Query.Table("orders").Index("orders_user_day", KeyRange.Eq([Col("u.id")]));
        var counted = await db.QueryAsync(
            Query.Table("users")
                .Alias("u").Planned()
                .LeftJoin(Own().Alias("o").Limit(1))
                .Select("name", Col("u.name"))
                .Select("latest", Col("o.day"))
                .Select("orders", Scalar(Own().Select("n", Count())))
                .Select("any", Exists(Own())));
        var objects = counted.Objects();
        Assert.Equal(new Dictionary<string, object?> { ["name"] = "ann", ["latest"] = Day(10), ["orders"] = 10L, ["any"] = true }, objects[0]);
        Assert.Equal(new Dictionary<string, object?> { ["name"] = "dee", ["latest"] = null, ["orders"] = 0L, ["any"] = false }, objects[3]);

        var paged = await db.QueryAsync(Query.Table("orders").Planned().Filter(Col("paid")).OrderBy(Col("amount").Desc()).OrderBy(Col("day")).Offset(2).Limit(3).WithTotal().Columns(["amount"]));
        Assert.Equal((3, 3L, (long?)15L), (paged.Count, paged.Affected, paged.Total));
        Assert.Equal(["5.00", "4.50", "4.00"], Text(paged.Column()));
        var row = await db.QueryOneAsync(Query.Row().Select("sum", Val(1).Add(2)).Select("text", Val("a").Upper()).Select("list", List([1, "b"])));
        Assert.Equal((3L, "A"), (row["sum"], row["text"]));
        Assert.Equal(new object?[] { 1L, "b" }, row["list"]);
        Assert.Null(await db.QueryOptAsync(Query.Table("users").Key([99])));
        await CodeAsync(ErrorCode.NotFound, () => db.QueryOneAsync(Query.Table("users").Key([99])));
        await CodeAsync(ErrorCode.InvalidRequest, () => db.QueryOneAsync(Query.Table("users").Planned()));
    }

    [Fact]
    public async Task TreesAndFullTextSearch()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(
            new TableDef("pages")
                .Column(new ColumnDef("id", ColumnType.Int))
                .Column(new ColumnDef("parent_id", ColumnType.Int).Nullable())
                .Column(new ColumnDef("title", ColumnType.Text))
                .PrimaryKey(["id"])
                .Index(new IndexDef("pages_parent").On(["parent_id", "id"]))
                .Index(new IndexDef("pages_search").FullText(TextConfig.English, [(Col("title"), 1.0)])));
        var insert = Insert.Into("pages").Columns(["id", "parent_id", "title"]);
        foreach (object?[] page in new object?[][]
        {
            [1, null, "Invoices"],
            [2, 1, "Overdue invoices"],
            [3, 1, "Paid"],
            [4, 2, "An overdue invoice from March"],
            [5, 4, "Notes"],
        })
        {
            insert = insert.Values(page);
        }
        await db.InsertAsync(insert);
        var up = await db.QueryAsync(Query.Table("pages").Ancestors([[5]], "parent_id").Select("id", Col("id")).Select("depth", Depth()));
        Assert.Equal(new[] { new object?[] { 5L, 0L }, [4L, 1L], [2L, 2L], [1L, 3L] }, up.Select(r => r.Values.ToArray()));
        var down = await db.QueryAsync(Query.Table("pages").Descendants([[1]], "parent_id", "pages_parent").StopAt(Col("id").Eq(4)).MaxDepth(3).Select("id", Col("id")));
        Assert.Equal([1L, 2L, 3L, 4L], down.Column());
        Assert.Equal([1L], (await db.QueryAsync(Query.Table("pages").Index("pages_parent", KeyRange.Is([null])))).Column("id"));
        Assert.Empty(await db.QueryAsync(Query.Table("pages").Index("pages_parent", KeyRange.Eq([null]))));
        var hits = await db.QueryAsync(Query.Table("pages").Search("pages_search", [], "invoice overdue").Select("id", Col("id")).Select("rank", Rank()).OrderBy(Rank().Desc()));
        Assert.Equal([2L, 4L], hits.Column("id").Order());
        Assert.All(hits, r => Assert.True(r.Get<double>("rank") > 0));
        var prefixed = await db.QueryAsync(Query.Table("pages").Search("pages_search", [], "inv").MatchPrefix().Select("id", Col("id")));
        Assert.Equal([1L, 2L, 4L], prefixed.Column().Order());
    }

    [Fact]
    public async Task AResultLargerThanAFrameArrivesWhole()
    {
        var (name, db) = await FreshAsync();
        await db.CreateTableAsync(new TableDef("big").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("body", ColumnType.Text)).PrimaryKey(["id"]));
        string body = string.Concat(Enumerable.Repeat("0123456789abcdef", 8192)); // 128 KiB
        for (int start = 0; start < 48; start += 8)
        {
            var insert = Insert.Into("big").Columns(["id", "body"]);
            for (int n = start; n < start + 8; n++)
            {
                insert = insert.Values([n, $"{n}:{body}"]);
            }
            await db.InsertAsync(insert);
        }
        var rows = await db.QueryAsync(Query.Table("big").Planned());
        Assert.Equal((48, 48L), (rows.Count, rows.Affected));
        Assert.All(rows, row => Assert.Equal($"{row.Get<long>("id")}:{body}", row["body"]));

        // On the wire it was several frames, all but the last marked so.
        if (Server.Embedded)
        {
            return;
        }
        Conn conn = await Conn.OpenAsync(Server.Config(name), null, CancellationToken.None);
        try
        {
            await conn.SendAsync(new Request.Query(Query.Table("big").Planned().Spec), CancellationToken.None);
            var frames = new List<Response.Rows>();
            do
            {
                frames.Add(Assert.IsType<Response.Rows>(await conn.ReceiveAsync(null, CancellationToken.None)));
            }
            while (frames[^1].More);
            conn.Settle();
            Assert.True(frames.Count > 1);
            Assert.All(frames, f => Assert.Equal(48UL, f.Set.Affected));
            Assert.Equal(48, frames.Sum(f => f.Set.Values.Count));
        }
        finally
        {
            conn.Close();
        }
    }

    [Fact]
    public async Task ADumpWrittenSlowlyIsReadAFrameAtATime()
    {
        ServerFixture.NeedServer();
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(new TableDef("blobs").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("body", ColumnType.Bytes)).PrimaryKey(["id"]));
        for (int id = 0; id < 24; id++)
        {
            await db.InsertAsync(Insert.Into("blobs").Set("id", id).Set("body", System.Security.Cryptography.RandomNumberGenerator.GetBytes(1 << 20)));
        }

        // A dump handed to a writer slower than the server sends it: the
        // next piece is read only once the writer is done with the last, so
        // what this process holds stays near one piece instead of growing
        // to the whole dump while the server waits.
        long before = GC.GetTotalMemory(forceFullCollection: true);
        long most = 0;
        long written = 0;
        int pieces = 0;
        long counted = await db.Admin.DumpAsync(async (piece, _) =>
        {
            written += piece.Length;
            if (++pieces % 4 == 0)
            {
                most = Math.Max(most, GC.GetTotalMemory(forceFullCollection: true) - before);
            }
            await Task.Delay(5);
        });
        Assert.Equal(written, counted);
        Assert.True(written > 24 << 20, $"{written}");
        Assert.True(pieces > 8, $"{pieces} pieces");
        Assert.True(most < 12 << 20, $"{most} bytes held while the dump was written");
    }

    [Fact]
    public async Task ErrorsCarryTheirCodeAndWhatWasBroken()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(Users());
        await db.CreateTableAsync(Orders());
        await db.InsertAsync(Insert.Into("users").Set("name", "ann").Set("email", "ann@example.com"));
        var duplicate = await CodeAsync(ErrorCode.UniqueViolation, () => db.InsertAsync(Insert.Into("users").Set("name", "ann")));
        Assert.Equal(("users_name_key", "users"), (duplicate.Constraint, duplicate.Table));
        Assert.True(duplicate.Violates("users_name_key") && duplicate.IsUniqueViolation);
        var primary = await CodeAsync(ErrorCode.UniqueViolation, () => db.InsertAsync(Insert.Into("users").Set("id", 1).Set("name", "other")));
        Assert.Equal(Names.Primary, primary.Constraint);
        var expression = await CodeAsync(ErrorCode.UniqueViolation, () => db.InsertAsync(Insert.Into("users").Set("name", "ann2").Set("email", "ANN@example.com")));
        Assert.Equal("users_email", expression.Constraint);
        Assert.Equal("name", (await CodeAsync(ErrorCode.NotNullViolation, () => db.InsertAsync(Insert.Into("users").Set("email", "x@example.com")))).Constraint);
        Assert.Equal("age_not_negative", (await CodeAsync(ErrorCode.CheckViolation, () => db.InsertAsync(Insert.Into("users").Set("name", "neg").Set("age", -1)))).Constraint);
        var orphan = Insert.Into("orders").Set("user_id", 99).Set("day", Day(1)).Set("amount", 1);
        Assert.Equal("orders_user_id_fkey", (await CodeAsync(ErrorCode.ForeignKeyViolation, () => db.InsertAsync(orphan))).Constraint);
        await CodeAsync(ErrorCode.TypeMismatch, () => db.InsertAsync(Insert.Into("users").Set("name", 5)));
        await CodeAsync(ErrorCode.TypeMismatch, () => db.QueryAsync(Query.Table("users").Planned().Filter(Col("name").Eq(5))));
        await CodeAsync(ErrorCode.NotFound, () => db.QueryAsync(Query.Table("nothing").Planned()));
        await CodeAsync(ErrorCode.NotFound, () => db.QueryAsync(Query.Table("users").Index("no_such_index", KeyRange.All())));
        await CodeAsync(ErrorCode.Arithmetic, () => db.QueryAsync(Query.Row().Select("x", Val(1).Div(0))));
        await CodeAsync(ErrorCode.OutOfRange, () => db.InsertAsync(Insert.Into("orders").Set("user_id", 1).Set("day", Day(1)).Set("amount", DbDecimal.Parse("1e14"))));
        // An error is an answer: the connection carries on, and nothing was written.
        Assert.Equal(["ann"], (await db.QueryAsync(Query.Table("users").Planned())).Column("name"));
        // A delete takes its children with it, as the foreign key says.
        await db.InsertAsync(Insert.Into("orders").Set("user_id", 1).Set("day", Day(1)).Set("amount", 1));
        Assert.Equal(1, (await db.DeleteAsync(Delete.From("users").Key([1]))).Affected);
        Assert.Empty(await db.QueryAsync(Query.Table("orders").Planned()));
    }

    private async Task<(string Name, DbClient Db)> AccountsAsync()
    {
        var (name, db) = await FreshAsync();
        await db.CreateTableAsync(new TableDef("accounts").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("balance", ColumnType.Int)).PrimaryKey(["id"]));
        await db.InsertAsync(Insert.Into("accounts").Columns(["id", "balance"]).Values([1, 100]).Values([2, 100]));
        return (name, db);
    }

    private static async Task<long> BalanceAsync(Db db, int account) => (await db.GetAsync("accounts", [account]))!.Get<long>("balance");

    private static Update SetBalance(int account, long value) => Update.Table("accounts").Key([account]).Set("balance", value);

    private static readonly Update Bump = Update.Table("accounts").Key([1]).Set("balance", Col("balance").Add(1));

    [Fact]
    public async Task CommitAndRollback()
    {
        var (_, db) = await AccountsAsync();
        Transaction tx = await db.BeginAsync();
        await tx.UpdateAsync(SetBalance(1, 50));
        Assert.Equal(50, await BalanceAsync(tx, 1));
        // Nobody else sees it until the commit.
        Assert.Equal(100, await BalanceAsync(db, 1));
        await tx.CommitAsync();
        Assert.Equal(50, await BalanceAsync(db, 1));
        Assert.True(tx.Ended);
        await CodeAsync(ErrorCode.TransactionAborted, () => tx.QueryAsync(Query.Table("accounts").Planned()));
        await CodeAsync(ErrorCode.TransactionAborted, () => tx.CommitAsync());

        tx = await db.BeginOptimisticAsync();
        await tx.UpdateAsync(SetBalance(1, 0));
        await tx.RollbackAsync();
        Assert.Equal(50, await BalanceAsync(db, 1));
        Assert.Equal(1, await db.ExclusiveAsync(async tx => (await tx.UpdateAsync(SetBalance(1, 60))).Affected));
        Assert.Equal(60, await BalanceAsync(db, 1));
        var mind = await Assert.ThrowsAsync<InvalidOperationException>(() => db.ExclusiveAsync(async tx =>
        {
            await tx.UpdateAsync(SetBalance(1, 0));
            throw new InvalidOperationException("changed my mind");
        }));
        Assert.Equal("changed my mind", mind.Message);
        Assert.Equal(60, await BalanceAsync(db, 1));
        // Requests made at once on one transaction go one after another.
        long[] both = await db.ExclusiveAsync(tx => Task.WhenAll(BalanceAsync(tx, 1), BalanceAsync(tx, 2)));
        Assert.Equal([60L, 100L], both);
        // A transaction disposed while open is rolled back.
        await using (Transaction left = await db.BeginAsync())
        {
            await left.UpdateAsync(SetBalance(1, 0));
        }
        Assert.Equal(60, await BalanceAsync(db, 1));
    }

    // Against a server SerialAsync is ExclusiveAsync; against a directory
    // held in this process (DATABASE_TEST_EMBEDDED) it begins a serial
    // transaction, and the same holds of it.
    [Fact]
    public async Task SerialRunsItsWorkOnceAloneAndGivesTheCallerItsOutcome()
    {
        var (_, db) = await AccountsAsync();
        int runs = 0;
        long seen = await db.SerialAsync(async tx =>
        {
            runs++;
            long before = await BalanceAsync(tx, 1);
            await tx.UpdateAsync(SetBalance(1, before - 30));
            return before;
        });
        Assert.Equal((100L, 1), (seen, runs));
        Assert.Equal(70, await BalanceAsync(db, 1));
        // What the work throws is the caller's, and nothing of it is written.
        var refused = await Assert.ThrowsAsync<InvalidOperationException>(() => db.SerialAsync(async tx =>
        {
            await tx.UpdateAsync(SetBalance(1, 0));
            throw new InvalidOperationException("insufficient funds");
        }));
        Assert.Equal("insufficient funds", refused.Message);
        Assert.Equal(70, await BalanceAsync(db, 1));
        // A statement that fails fails the call, and the rest goes with it.
        await CodeAsync(ErrorCode.UniqueViolation, () => db.SerialAsync(async tx =>
        {
            await tx.UpdateAsync(SetBalance(2, 0));
            await tx.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 0));
        }));
        Assert.Equal(100, await BalanceAsync(db, 2));
        // Work that ends the transaction itself: its rollback is kept, and what it throws given.
        var byHand = await Assert.ThrowsAsync<InvalidOperationException>(() => db.SerialAsync(async tx =>
        {
            await tx.UpdateAsync(SetBalance(2, 0));
            await tx.RollbackAsync();
            throw new InvalidOperationException("rolled back by hand");
        }));
        Assert.Equal("rolled back by hand", byHand.Message);
        Assert.Equal(100, await BalanceAsync(db, 2));
        // The connection it ran on goes back to the pool holding nothing.
        Assert.Equal(100, await db.ExclusiveAsync(tx => BalanceAsync(tx, 2)));
    }

    [Fact]
    public async Task AFailedStatementEndsTheTransactionUnlessASavepointWasTaken()
    {
        var (_, db) = await AccountsAsync();
        Transaction tx = await db.BeginAsync();
        await tx.UpdateAsync(SetBalance(1, 10));
        await tx.SavepointAsync("before");
        await CodeAsync(ErrorCode.UniqueViolation, () => tx.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 0)));
        await CodeAsync(ErrorCode.TransactionAborted, () => tx.QueryAsync(Query.Table("accounts").Planned()));
        await tx.RollbackToAsync("before");
        await tx.UpdateAsync(SetBalance(2, 20));
        await tx.SavepointAsync("again");
        await tx.UpdateAsync(SetBalance(2, 0));
        await tx.RollbackToAsync("again");
        await tx.ReleaseAsync("again");
        await tx.CommitAsync();
        Assert.Equal((10L, 20L), (await BalanceAsync(db, 1), await BalanceAsync(db, 2)));

        tx = await db.BeginAsync();
        await CodeAsync(ErrorCode.NotFound, () => tx.QueryAsync(Query.Table("nothing").Planned()));
        await CodeAsync(ErrorCode.TransactionAborted, () => tx.CommitAsync());
        Assert.True(tx.Ended);
    }

    [Fact]
    public async Task ATransactionThatConflictsIsRunAgain()
    {
        var (name, db) = await AccountsAsync();
        DbClient other = await AnotherAsync(name);

        // By hand: what this one read was changed by a commit made beside it.
        Transaction tx = await db.BeginOptimisticAsync();
        long seen = await BalanceAsync(tx, 1);
        await other.UpdateAsync(Bump);
        await tx.UpdateAsync(SetBalance(1, seen - 30));
        Assert.False(tx.Conflicted);
        await CodeAsync(ErrorCode.Conflict, () => tx.CommitAsync());
        Assert.True(tx.Conflicted);
        Assert.Equal(101, await BalanceAsync(db, 1));

        // TransactionAsync does the running again by itself.
        int runs = 0;
        long transferred = await db.TransactionAsync(async tx =>
        {
            runs++;
            long available = await BalanceAsync(tx, 1);
            // Another writer gets in between the read and the write.
            if (runs == 1)
            {
                await other.UpdateAsync(Bump);
            }
            await tx.UpdateAsync(SetBalance(1, available - 30));
            await tx.UpdateAsync(Update.Table("accounts").Key([2]).Set("balance", Col("balance").Add(30)));
            return available;
        });
        Assert.Equal((102L, 2), (transferred, runs));
        Assert.Equal((72L, 130L), (await BalanceAsync(db, 1), await BalanceAsync(db, 2)));

        // Beaten twice, the third run is the database's only writer: it
        // cannot conflict.
        runs = 0;
        await db.TransactionAsync(async tx =>
        {
            runs++;
            long available = await BalanceAsync(tx, 1);
            if (runs <= 2)
            {
                await other.UpdateAsync(Bump);
            }
            await tx.UpdateAsync(SetBalance(1, available - 1));
        });
        Assert.Equal(3, runs);
        Assert.Equal(73, await BalanceAsync(db, 1));

        // An error of the work's own is not a conflict: it is thrown, once.
        runs = 0;
        await Assert.ThrowsAsync<ArgumentOutOfRangeException>(() => db.TransactionAsync(async tx =>
        {
            runs++;
            await tx.UpdateAsync(SetBalance(2, 0));
            throw new ArgumentOutOfRangeException(nameof(tx), "no");
        }));
        Assert.Equal((1, 130L), (runs, await BalanceAsync(db, 2)));
        // And so is an error of the database's that is not a conflict.
        runs = 0;
        await CodeAsync(ErrorCode.NotFound, () => db.TransactionAsync(async tx =>
        {
            runs++;
            await tx.QueryAsync(Query.Table("nothing").Planned());
        }));
        Assert.Equal(1, runs);
    }

    [Fact]
    public async Task ATransactionThatConflictsBeforeItsCommitIsRunAgain()
    {
        var (name, db) = await AccountsAsync();
        DbClient other = await AnotherAsync(name);
        // More than eight rows in one insert is more than the server does
        // twice: a transaction asked for it becomes the database's writer
        // there and then, running what it did again on the newest version.
        // If another commit has changed what it read, that fails with
        // Conflict at the insert, before any commit.
        static Insert Many(int from)
        {
            var insert = Insert.Into("accounts").Columns(["id", "balance"]);
            for (int id = from; id < from + 9; id++)
            {
                insert = insert.Values([id, 0]);
            }
            return insert;
        }

        Transaction tx = await db.BeginOptimisticAsync();
        await BalanceAsync(tx, 1);
        await other.UpdateAsync(Bump);
        await CodeAsync(ErrorCode.Conflict, () => tx.InsertAsync(Many(10)));
        Assert.True(tx.Conflicted);
        await CodeAsync(ErrorCode.Conflict, () => tx.CommitAsync());

        // TransactionAsync runs the work again when that happens.
        int runs = 0;
        await db.TransactionAsync(async tx =>
        {
            runs++;
            long available = await BalanceAsync(tx, 1);
            if (runs == 1)
            {
                await other.UpdateAsync(Bump);
            }
            await tx.InsertAsync(Many(10 * runs));
            await tx.UpdateAsync(SetBalance(1, available - 1));
        });
        Assert.Equal(2, runs);
        Assert.Equal(101, await BalanceAsync(db, 1));
        var ids = (await db.QueryAsync(Query.Table("accounts").Planned().Filter(Col("id").Ge(10)))).Column("id");
        Assert.Equal([20L, 21L, 22L, 23L, 24L, 25L, 26L, 27L, 28L], ids);
    }

    [Fact]
    public async Task AReadingTransactionSeesOneMoment()
    {
        var (_, db) = await AccountsAsync();
        Transaction tx = await db.BeginReadAsync();
        Assert.Equal(100, await BalanceAsync(tx, 1));
        await db.UpdateAsync(SetBalance(1, 7));
        await db.InsertAsync(Insert.Into("accounts").Set("id", 3).Set("balance", 1));
        Assert.Equal(100, await BalanceAsync(tx, 1));
        Assert.Equal(2, (await tx.QueryAsync(Query.Table("accounts").Planned())).Count);
        await CodeAsync(ErrorCode.InvalidRequest, () => tx.UpdateAsync(SetBalance(1, 0)));
        Timestamp moment = await tx.NowAsync();
        await Task.Delay(10);
        Assert.Equal(moment, await tx.NowAsync());
        await tx.RollbackAsync();
        Assert.Equal(7, await BalanceAsync(db, 1));
        long total = await db.ReadAsync(async tx => (await tx.QueryAsync(Query.Table("accounts").Planned())).Sum(row => row.Get<long>("balance")));
        Assert.Equal(108, total);
    }

    [Fact]
    public async Task ManyTasksShareThePool()
    {
        var (name, _) = await AccountsAsync();
        DbClient db = await AnotherAsync(name, config => config with { PoolSize = 3 });
        async Task WorkAsync()
        {
            for (int i = 0; i < 10; i++)
            {
                await db.TransactionAsync(async tx => await tx.UpdateAsync(SetBalance(2, await BalanceAsync(tx, 2) + 1)));
            }
        }
        await Task.WhenAll(Enumerable.Range(0, 8).Select(_ => Task.Run(WorkAsync)));
        Assert.Equal(180, await BalanceAsync(db, 2));
    }

    [Fact]
    public async Task ANamedLockIsHeldByOneAtATime()
    {
        var (name, db) = await FreshAsync();
        DbClient other = await AnotherAsync(name);
        LockGuard? guard = await db.TryLockAsync("migrate");
        Assert.NotNull(guard);
        Assert.Equal("migrate", guard.Name);
        Assert.Null(await other.TryLockAsync("migrate"));
        LockGuard? elsewhere = await other.TryLockAsync("something else");
        Assert.NotNull(elsewhere);
        await elsewhere.UnlockAsync();

        var began = Stopwatch.StartNew();
        long? waited = null;
        Task waiting = Task.Run(async () =>
        {
            await using LockGuard held = await other.LockAsync("migrate");
            waited = began.ElapsedMilliseconds;
        });
        await Task.Delay(200);
        Assert.Null(waited);
        await guard.UnlockAsync();
        await waiting;
        Assert.True(waited > 150, $"{waited}");
        LockGuard again = await db.LockAsync("migrate");
        Assert.Null(await other.TryLockAsync("migrate"));
        await again.UnlockAsync();
        await again.UnlockAsync();
        Assert.NotNull(await other.TryLockAsync("migrate"));
    }

    [Fact]
    public async Task AStatementPastItsDeadlineIsStopped()
    {
        var (name, db) = await FreshAsync();
        await db.CreateTableAsync(new TableDef("big").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("text", ColumnType.Text)).PrimaryKey(["id"]));
        string text = string.Concat(Enumerable.Repeat("lorem ipsum dolor sit amet ", 40));
        for (int batch = 0; batch < 8; batch++)
        {
            var insert = Insert.Into("big").Columns(["id", "text"]);
            for (int n = 0; n < 500; n++)
            {
                insert = insert.Values([batch * 500 + n, text]);
            }
            await db.InsertAsync(insert);
        }
        // Every row is read and matched against a pattern that never matches.
        Expr never = Col("text").Ilike("%a%b%c%d%e%f%g%h%zzz%");
        Query slow = Query.Table("big").Planned().Filter(never).Select("n", Count());
        double quickest = double.PositiveInfinity;
        for (int i = 0; i < 3; i++)
        {
            var began = Stopwatch.StartNew();
            Assert.Equal(0L, (await db.QueryOneAsync(slow))["n"]);
            quickest = Math.Min(quickest, began.Elapsed.TotalMilliseconds);
        }
        // The deadline must fall while the statement runs, however fast the machine is.
        DbClient hurried = await AnotherAsync(name, config => config with { StatementTimeout = TimeSpan.FromMilliseconds(Math.Max(quickest / 8, 1)) });
        await CodeAsync(ErrorCode.Timeout, () => hurried.QueryAsync(slow));
        await CodeAsync(ErrorCode.Timeout, () => hurried.UpdateAsync(Update.Table("big").Planned().Filter(never.Not()).Set("text", "x")));
        // The connection is still good, and nothing was changed.
        Assert.Equal(27 * 40, (await hurried.GetAsync("big", [1]))!.Get<string>("text").Length);
    }

    [Fact]
    public async Task AConnectionLeftMidAnswerIsNotUsedAgain()
    {
        ServerFixture.NeedServer();
        var (name, _) = await FreshAsync();
        Conn conn = await Conn.OpenAsync(Server.Config(name), null, CancellationToken.None);
        try
        {
            await conn.SendAsync(new Request.Ping(), CancellationToken.None);
            await CodeAsync(ErrorCode.Connection, () => conn.CallAsync(new Request.Ping(), CancellationToken.None));
        }
        finally
        {
            conn.Close();
        }
    }

    [Fact]
    public async Task DatabasesAndPasswords()
    {
        ServerFixture.NeedServer();
        var (name, db) = await FreshAsync();
        DbClient admin = _fixture.Keep(await Server.AdminAsync());
        string at = $"127.0.0.1:{Server.Port}";
        Assert.Contains(name, await admin.Admin.ListDatabasesAsync());
        string other = $"{name}_other";
        await admin.Admin.CreateDatabaseAsync(other, "first");
        await CodeAsync(ErrorCode.AlreadyExists, () => admin.Admin.CreateDatabaseAsync(other, "first"));
        await admin.Admin.CreateDatabaseIfNotExistsAsync(other, "ignored");
        (await DbClient.ConnectAsync($"database://{other}:first@{at}")).Close();
        await admin.Admin.SetPasswordAsync(other, "s3cr@t/2");
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync($"database://{other}:first@{at}"));
        (await DbClient.ConnectAsync($"database://anything:s3cr%40t%2F2@{at}/{other}?pool=1&name=test")).Close();
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync($"database://nothing:{Server.Password}@{at}"));
        // A database's own password does not administer the server.
        await CodeAsync(ErrorCode.AccessDenied, () => db.Admin.ListDatabasesAsync());
        await CodeAsync(ErrorCode.AccessDenied, () => db.Admin.CreateDatabaseAsync("x", "y"));
        await admin.Admin.DropDatabaseAsync(other);
        await admin.Admin.DropDatabaseIfExistsAsync(other);
        await CodeAsync(ErrorCode.NotFound, () => admin.Admin.DropDatabaseAsync(other));
        Assert.DoesNotContain(other, await admin.Admin.ListDatabasesAsync());
        var unreachable = await CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync("database://a:b@127.0.0.1:1"));
        Assert.Contains("127.0.0.1:1", unreachable.Message, StringComparison.Ordinal);

        // A connect timeout longer than a timer holds is waited in full, not
        // cut short: a connection made under it is made.
        for (int i = 0; i < 5; i++)
        {
            (await DbClient.ConnectAsync($"database://{Server.Password}@{at}/{name}?connect_timeout=3000000")).Close();
        }
    }

    [Fact]
    public async Task ClientLazyDefersConnectingUntilTheFirstRequest()
    {
        ServerFixture.NeedServer();
        var (name, _) = await FreshAsync();
        Assert.Equal(ErrorCode.InvalidRequest, Assert.Throws<DbException>(() => DbClient.Lazy("not-a-url")).Code);

        DbClient unreachable = DbClient.Lazy("database://a:b@127.0.0.1:1");
        await CodeAsync(ErrorCode.Connection, () => unreachable.PingAsync());

        DbClient byUrl = _fixture.Keep(DbClient.Lazy($"database://{name}:{Server.Password}@127.0.0.1:{Server.Port}"));
        await byUrl.CreateTableAsync(new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]));
        await byUrl.InsertAsync(Insert.Into("items").Set("id", 7));

        DbClient byConfig = _fixture.Keep(DbClient.Lazy(Server.Config(name)));
        Row? row = await byConfig.GetAsync("items", [7]);
        Assert.Equal(7L, row?.Get<long>("id"));
        byConfig.Close();
        await byConfig.PingAsync();
    }

    /// <summary>A database with users and orders, and a role reader that may read users.</summary>
    private async Task<(string Name, DbClient Db)> WithReaderAsync()
    {
        var (name, db) = await FreshAsync();
        await db.CreateTableAsync(Users());
        await db.CreateTableAsync(Orders());
        await db.InsertAsync(Insert.Into("users").Set("name", "ann"));
        await db.Roles.CreateAsync("reader", "reader-password");
        await db.Roles.GrantAsync("reader", Rights.Read, "users");
        return (name, db);
    }

    private async Task<DbClient> AsRoleAsync(string name, string role, string password) =>
        _fixture.Keep(await DbClient.ConnectAsync(Server.Config(name, password) with { Role = role, PoolSize = 1 }));

    [Fact]
    public async Task ARoleDoesWhatItWasGrantedAndNothingElse()
    {
        ServerFixture.NeedServer();
        var (name, db) = await WithReaderAsync();
        // R-A1: the role is named in the greeting's database, which this
        // client's protocol version has like every other.
        DbClient reader = await AsRoleAsync(name, "reader", "reader-password");
        Assert.Equal(["ann"], (await reader.QueryAsync(Query.Table("users").Planned().Columns(["name"]))).Column());
        DbClient byUrl = _fixture.Keep(await DbClient.ConnectAsync($"database://{name}:reader-password@127.0.0.1:{Server.Port}?role=reader"));
        Assert.Single(await byUrl.QueryAsync(Query.Table("users").Planned()));

        // R-A2: no statement reads or changes a table without the right, and
        // the refusal names the role.
        var read = await CodeAsync(ErrorCode.AccessDenied, () => reader.QueryAsync(Query.Table("orders").Planned()));
        Assert.Contains("role \"reader\"", read.Message, StringComparison.Ordinal);
        Assert.Contains("\"orders\"", read.Message, StringComparison.Ordinal);
        foreach (Func<Task> write in new Func<Task>[]
        {
            () => reader.InsertAsync(Insert.Into("users").Set("name", "bob")),
            () => reader.UpdateAsync(Update.Table("users").Planned().Filter(Col("name").Eq("ann")).Set("age", 1)),
            () => reader.DeleteAsync(Delete.From("users").Planned().Filter(Col("name").Eq("ann"))),
            () => reader.DropTableAsync("users"),
        })
        {
            var refused = await CodeAsync(ErrorCode.AccessDenied, write);
            Assert.Contains("role \"reader\"", refused.Message, StringComparison.Ordinal);
        }
        // The role is still served after a refusal, and nothing was changed.
        var left = (await reader.QueryAsync(Query.Table("users").Planned().Columns(["name", "age"]))).Objects();
        Assert.Equal([new Dictionary<string, object?> { ["name"] = "ann", ["age"] = 0L }], left);

        // The database's own password does beside the role what it always did.
        await db.InsertAsync(Insert.Into("users").Set("name", "bob"));
        Assert.Empty(await db.QueryAsync(Query.Table("orders").Planned()));
        Assert.Equal(["ann", "bob"], (await reader.QueryAsync(Query.Table("users").Planned().Columns(["name"]).OrderBy(Col("name")))).Column());
    }

    [Fact]
    public async Task ARoleConnectsWithItsOwnPasswordAndNoOther()
    {
        ServerFixture.NeedServer();
        var (name, _) = await WithReaderAsync();
        // R-A1: the password that opens a role's connection is the role's.
        (await AsRoleAsync(name, "reader", "reader-password")).Close();
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Server.Config(name, "not-the-password") with { Role = "reader" }));
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Server.Config(name, Server.Password) with { Role = "reader" }));
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Server.Config(name, "reader-password") with { Role = "nobody" }));
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync($"database://{name}:{Server.Password}@127.0.0.1:{Server.Port}?role=reader"));
        // The role's password is not the database's.
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Server.Config(name, "reader-password")));
        // A role that was dropped connects no more.
        await _fixture.Keep(await Server.ClientAsync(name)).Roles.DropAsync("reader");
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Server.Config(name, "reader-password") with { Role = "reader" }));
    }

    [Fact]
    public async Task ARevokeBindsTheNextStatementOfARoleAlreadyConnected()
    {
        ServerFixture.NeedServer();
        var (name, db) = await WithReaderAsync();
        DbClient reader = await AsRoleAsync(name, "reader", "reader-password");
        Assert.Single(await reader.QueryAsync(Query.Table("users").Planned()));
        // R-A4: the revoke is answered when the call returns, and the read
        // that begins after it goes over the connection made before it.
        await db.Roles.RevokeAsync("reader", Rights.Read, "users");
        var refused = await CodeAsync(ErrorCode.AccessDenied, () => reader.QueryAsync(Query.Table("users").Planned()));
        Assert.Contains("role \"reader\"", refused.Message, StringComparison.Ordinal);
        await db.Roles.GrantEverywhereAsync("reader", Rights.Read);
        Assert.Single(await reader.QueryAsync(Query.Table("users").Planned()));
        Assert.Empty(await reader.QueryAsync(Query.Table("orders").Planned()));
    }

    private static async IAsyncEnumerable<ReadOnlyMemory<byte>> PiecesAsync(params ReadOnlyMemory<byte>[] pieces)
    {
        foreach (var piece in pieces)
        {
            await Task.Yield();
            yield return piece;
        }
    }

    [Fact]
    public async Task CheckCheckpointStatsDumpAndRestore()
    {
        ServerFixture.NeedServer();
        var (name, db) = await FreshAsync();
        await db.CreateTableAsync(Users());
        await db.InsertAsync(Insert.Into("users").Columns(["name", "age"]).Values(["ann", 30]).Values(["bob", 40]));
        await db.Admin.CheckpointAsync();
        Assert.Contains("users", await db.Admin.CheckAsync(), StringComparison.Ordinal);
        Assert.Contains("optimistic transactions", await db.Admin.StatsAsync(), StringComparison.Ordinal);

        var buffer = new MemoryStream();
        long written = await db.Admin.DumpAsync(buffer);
        byte[] dump = buffer.ToArray();
        Assert.Equal(dump.Length, written);
        Assert.True(written > 0);

        DbClient admin = _fixture.Keep(await Server.AdminAsync());
        await db.DeleteAsync(Delete.From("users").Key([1]));
        await CodeAsync(ErrorCode.AlreadyExists, () => admin.Admin.RestoreAsync(dump));
        await admin.Admin.RestoreAsync(PiecesAsync(dump.AsMemory(0, 100), dump.AsMemory(100)), replace: true);
        // The database was replaced under the old connections: they are told
        // to reconnect, and a new client reads what the dump held.
        await CodeAsync(ErrorCode.Unavailable, () => db.QueryAsync(Query.Table("users").Planned()));
        DbClient restored = _fixture.Keep(await DbClient.ConnectAsync(Server.Config(name)));
        Assert.Equal(["ann", "bob"], (await restored.QueryAsync(Query.Table("users").Planned())).Column("name"));
        await CodeAsync(ErrorCode.InvalidRequest, () => admin.Admin.RestoreAsync(new MemoryStream(dump, 0, (int)(written >> 1)), replace: true));
        Assert.Equal(["ann", "bob"], (await restored.QueryAsync(Query.Table("users").Planned())).Column("name"));
    }

    [Fact]
    public async Task APooledConnectionFromBeforeARestartIsReplaced()
    {
        string path = ServerFixture.NeedServer();
        Server own = await Server.StartAsync(path);
        try
        {
            DbClient db = await own.ClientAsync("kept");
            await db.CreateTableAsync(new TableDef("t").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]));
            await db.InsertAsync(Insert.Into("t").Set("id", 1));
            await own.RestartAsync();
            // The pooled connection is dead, and a client cannot know before
            // it tries: that request fails, and the next has a new connection.
            await CodeAsync(ErrorCode.Connection, () => db.PingAsync());
            Assert.Equal([1L], (await db.QueryAsync(Query.Table("t").Planned())).Column());
            // A connection that has sat idle is tried with a ping first, so
            // its caller sees nothing of the restart.
            await own.RestartAsync();
            foreach (Conn conn in db.Pool.Idle())
            {
                conn.LastUsed -= 60_000;
            }
            Assert.Equal([1L], (await db.QueryAsync(Query.Table("t").Planned())).Column());
            db.Close();
        }
        finally
        {
            await own.StopAsync();
        }
    }

    [Fact]
    public async Task AClientWhoseDatabaseIsGoneFromTheServerFindsTheOneThatIsThereNext()
    {
        // What a database moved to another server looks like to a client
        // that goes by its name: the server it was on answers Unavailable,
        // and the next connection leads to where the database now is.
        string path = ServerFixture.NeedServer();
        Server own = await Server.StartAsync(path);
        try
        {
            DbClient db = await own.ClientAsync("moved", config => config with { PoolSize = 1 });
            DbClient admin = await own.AdminAsync();
            TableDef table = new TableDef("t").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]);
            await db.CreateTableAsync(table);
            await db.InsertAsync(Insert.Into("t").Set("id", 1));
            await admin.Admin.DropDatabaseAsync("moved");
            await admin.Admin.CreateDatabaseAsync("moved", Server.Password);
            // The connection it had is told so once, and is not kept.
            await CodeAsync(ErrorCode.Unavailable, () => db.QueryAsync(Query.Table("t").Planned()));
            await db.CreateTableAsync(table);
            await db.InsertAsync(Insert.Into("t").Set("id", 2));
            Assert.Equal([2L], (await db.QueryAsync(Query.Table("t").Planned())).Column());
            db.Close();
            admin.Close();
        }
        finally
        {
            await own.StopAsync();
        }
    }
}

/// <summary>One server that serves nothing in the clear, one that serves both, and one that serves no TLS.</summary>
public sealed class TlsServers : IAsyncLifetime
{
    private readonly List<DbClient> _opened = [];

    internal Server? Required { get; private set; }

    internal Server? Optional { get; private set; }

    internal Server? Open { get; private set; }

    public async ValueTask InitializeAsync()
    {
        string? path = Server.Binary();
        if (Server.Embedded || path is null)
        {
            return;
        }
        Server[] started = await Task.WhenAll(Server.StartAsync(path, TlsMode.Required), Server.StartAsync(path, TlsMode.Optional), Server.StartAsync(path));
        (Required, Optional, Open) = (started[0], started[1], started[2]);
        foreach (Server server in started)
        {
            (await server.ClientAsync("test")).Close();
        }
    }

    public async ValueTask DisposeAsync()
    {
        foreach (DbClient client in _opened)
        {
            client.Close();
        }
        foreach (Server? server in new[] { Required, Optional, Open })
        {
            if (server is not null)
            {
                await server.StopAsync();
            }
        }
    }

    internal async Task<DbClient> ConnectAsync(string url) => Keep(await DbClient.ConnectAsync(url));

    internal async Task<DbClient> ConnectAsync(Config config) => Keep(await DbClient.ConnectAsync(config));

    private DbClient Keep(DbClient client)
    {
        _opened.Add(client);
        return client;
    }
}

[Collection("server")]
public sealed class TlsTests : IClassFixture<TlsServers>
{
    private readonly TlsServers _servers;

    public TlsTests(TlsServers servers)
    {
        ServerFixture.NeedServer();
        _servers = servers;
    }

    private Server Required => _servers.Required!;

    private Server Optional => _servers.Optional!;

    private Server Open => _servers.Open!;

    private static string Url(Server server, string host, string settings) => $"database://test:{Server.Password}@{host}:{server.Port}?{settings}";

    private static readonly string Ca = $"tls_ca={Uri.EscapeDataString(Server.Fixture("ca.pem"))}";

    // R-O12: everything a connection does, it does under TLS.
    [Fact]
    public async Task AClientThatVerifiesTheServerRunsItsStatementsUnderTls()
    {
        DbClient db = await _servers.ConnectAsync(Url(Required, "localhost", Ca));
        await db.CreateTableAsync(new TableDef("notes").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("body", ColumnType.Text)).PrimaryKey(["id"]));
        // A result of several frames, each far larger than a TLS record, and
        // requests as large.
        string body = new('y', 500_000);
        for (int id = 0; id < 12; id++)
        {
            await db.InsertAsync(Insert.Into("notes").Set("id", id).Set("body", $"{id}:{body}"));
        }
        var rows = await db.QueryAsync(Query.Table("notes").Planned());
        Assert.Equal(12, rows.Count);
        Assert.All(rows, row => Assert.Equal($"{row.Get<long>("id")}:{body}", row["body"]));
        await db.TransactionAsync(async tx =>
        {
            Row row = await tx.QueryOneAsync(Query.Table("notes").Key([3]));
            await tx.UpdateAsync(Update.Table("notes").Key([3]).Set("body", $"{row.Get<string>("body")[..4]}!"));
        });
        Assert.Equal("3:yy!", (await db.QueryOneAsync(Query.Table("notes").Key([3])))["body"]);

        Config config = Required.Config("test");
        Conn conn = await Conn.OpenAsync(config, new TlsContext(config.Tls!), CancellationToken.None);
        try
        {
            await conn.SendAsync(new Request.Query(Query.Table("notes").Planned().Spec), CancellationToken.None);
            int frames = 0;
            for (bool more = true; more; frames++)
            {
                more = Assert.IsType<Response.Rows>(await conn.ReceiveAsync(null, CancellationToken.None)).More;
            }
            conn.Settle();
            Assert.True(frames > 1);
        }
        finally
        {
            conn.Close();
        }

        // The certificate carries the loopback address too, and a name the
        // host is not reached by can be given.
        DbClient byAddress = await _servers.ConnectAsync(Url(Required, "127.0.0.1", Ca));
        Assert.Single(await byAddress.QueryAsync(Query.Table("notes").Key([3])));
        DbClient byName = await _servers.ConnectAsync(Url(Required, "127.0.0.1", $"{Ca}&tls_name=database.test"));
        Assert.Single(await byName.QueryAsync(Query.Table("notes").Key([3])));
        DbClient byNamedAddress = await _servers.ConnectAsync(Required.Config("test") with { Host = "localhost", Tls = new Tls(Server.Fixture("ca.pem"), "::1") });
        Assert.Single(await byNamedAddress.QueryAsync(Query.Table("notes").Key([3])));
    }

    // R-O13: with TLS required, a greeting in the clear is refused whatever
    // password it carries, and the answer says why.
    [Fact]
    public async Task AServerThatRequiresTlsRefusesAClientInTheClear()
    {
        foreach (string password in new[] { Server.Password, "not-the-password" })
        {
            var refused = await Check.CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Required.Config("test", password, Server.NoTls)));
            Assert.Contains("only under TLS", refused.Message, StringComparison.Ordinal);
        }
    }

    // R-O13: where TLS is optional, one port serves both, and both see the
    // same data.
    [Fact]
    public async Task AServerWhereTlsIsOptionalServesBoth()
    {
        DbClient secured = await _servers.ConnectAsync(Optional.Config("test"));
        DbClient clear = await _servers.ConnectAsync(Optional.Config("test", Server.Password, Server.NoTls));
        await secured.CreateTableAsync(new TableDef("notes").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]));
        await secured.InsertAsync(Insert.Into("notes").Set("id", 1));
        await clear.InsertAsync(Insert.Into("notes").Set("id", 2));
        Assert.Equal([1L, 2L], (await secured.QueryAsync(Query.Table("notes").Planned())).Column());
        Assert.Equal([1L, 2L], (await clear.QueryAsync(Query.Table("notes").Planned())).Column());
    }

    // R-O12: a server the client cannot verify is not sent a greeting, also
    // where the server would have served the client in the clear.
    [Fact]
    public async Task AClientRefusesAServerItCannotVerify()
    {
        foreach (Server server in new[] { Required, Optional })
        {
            foreach (string settings in new[]
            {
                // Signed by an authority the client was not given.
                $"tls_ca={Uri.EscapeDataString(Server.Fixture("stranger-ca.pem"))}",
                // The system's authorities have not signed it either.
                "tls=on",
                // The right authority, for a name the certificate does not carry.
                $"{Ca}&tls_name=elsewhere.test",
            })
            {
                var refused = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(Url(server, "localhost", settings)));
                Assert.Matches($"the TLS handshake with the database at localhost:{server.Port} failed: .", refused.Message);
            }
        }
        var unread = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(Url(Required, "localhost", "tls_ca=%2Fnowhere%2Fca.pem")));
        Assert.Matches("TLS cannot be set up: .*/nowhere/ca\\.pem", unread.Message);
        var empty = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(Url(Required, "localhost", $"tls_ca={Uri.EscapeDataString(Server.Fixture("server.key"))}")));
        Assert.Matches("TLS cannot be set up: .*server\\.key holds no certificate", empty.Message);
    }

    // R-O12: a client given the server's certificate takes that one and no
    // other, whoever signed the other and whatever name it carries.
    [Fact]
    public async Task AClientGivenTheCertificateTakesExactlyThatOne()
    {
        string Cert(string file) => $"tls_cert={Uri.EscapeDataString(Server.Fixture(file))}";

        // No name is compared: the address is not asked to be in it.
        DbClient byAddress = await _servers.ConnectAsync(Url(Required, "127.0.0.1", $"{Cert("server.pem")}&tls_name=not-in-the-certificate.test"));
        await byAddress.PingAsync();
        DbClient byConfig = await _servers.ConnectAsync(Required.Config("test") with { Host = "127.0.0.1", Tls = new Tls(Cert: Server.Fixture("server.pem")) });
        await byConfig.PingAsync();
        // Signed by the same authority, or by another, or the authority
        // itself: not the certificate, so not the server.
        foreach (string other in new[] { "renewed.pem", "stranger.pem", "ca.pem" })
        {
            var refused = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(Url(Required, "localhost", Cert(other))));
            Assert.Matches($"the TLS handshake with the database at localhost:{Required.Port} failed: .", refused.Message);
        }
        var empty = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(Url(Required, "localhost", Cert("server.key"))));
        Assert.Matches("TLS cannot be set up: .*server\\.key holds no certificate", empty.Message);
        // A file of authorities and a certificate are two ways to trust; the
        // client takes one.
        await Check.CodeAsync(ErrorCode.InvalidRequest, () => DbClient.ConnectAsync(Required.Config("test") with { Tls = new Tls(Server.Fixture("ca.pem"), Cert: Server.Fixture("server.pem")) }));

        // A file may hold a key beside the certificate: only the certificate is read.
        string combined = Path.Combine(Path.GetTempPath(), $"database-csharp-combined-{Guid.NewGuid():N}.pem");
        await File.WriteAllTextAsync(combined, await File.ReadAllTextAsync(Server.Fixture("server.key")) + await File.ReadAllTextAsync(Server.Fixture("server.pem")));
        try
        {
            DbClient withKey = await _servers.ConnectAsync(Url(Required, "localhost", $"tls_cert={Uri.EscapeDataString(combined)}"));
            await withKey.PingAsync();
        }
        finally
        {
            File.Delete(combined);
        }
    }

    // R-O12: the authorities of tls_ca and the names a certificate is for
    // are read as the Rust client reads them. The certificates are issued
    // by intermediate-ca.pem, itself issued by chain-ca.pem, and each
    // server sends its own and the intermediate's.
    [Fact]
    public async Task AuthoritiesAndNamesAreReadAsTheRustClientReadsThem()
    {
        string path = ServerFixture.NeedServer();
        Task<Server> Serving(string certificate) => Server.StartAsync(
            path,
            _ => new Dictionary<string, string>
            {
                ["DATABASE_TLS_CERT"] = Server.Fixture($"{certificate}.pem"),
                ["DATABASE_TLS_KEY"] = Server.Fixture($"{certificate}.key"),
            },
            TlsMode.Required);
        Server[] servers = await Task.WhenAll(Serving("intermediate"), Serving("common-name"), Serving("partial-wildcard"));
        (Server chained, Server commonName, Server partial) = (servers[0], servers[1], servers[2]);
        string leaf = Path.Combine(Path.GetTempPath(), $"database-csharp-leaf-{Guid.NewGuid():N}.pem");
        try
        {
            async Task ServedAsync(Server server, Tls tls)
            {
                await using DbClient db = await DbClient.ConnectAsync(server.Config(tls: tls));
                await db.PingAsync();
            }
            async Task RefusedAsync(Server server, Tls tls)
            {
                var refused = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(server.Config(tls: tls)));
                Assert.Matches($"the TLS handshake with the database at 127\\.0\\.0\\.1:{server.Port} failed: .", refused.Message);
            }

            // An intermediate authority is one to trust by itself, without
            // the root above it; the root is one too.
            foreach (string authority in new[] { "intermediate-ca.pem", "chain-ca.pem" })
            {
                foreach (string name in new[] { "database.test", "127.0.0.1", "LocalHost" })
                {
                    await ServedAsync(chained, new Tls(Server.Fixture(authority), name));
                }
            }
            await RefusedAsync(chained, new Tls(Server.Fixture("ca.pem")));
            // The server's own certificate is no authority, the intermediate
            // it sends above it being in no file, nor is it where it is the
            // only certificate the server sends.
            string text = await File.ReadAllTextAsync(Server.Fixture("intermediate.pem"));
            const string end = "-----END CERTIFICATE-----";
            await File.WriteAllTextAsync(leaf, text[..(text.IndexOf(end, StringComparison.Ordinal) + end.Length)] + "\n");
            var alone = new X509Certificate2Collection();
            alone.ImportFromPemFile(leaf);
            Assert.Equal(new X509Certificate2(Server.Fixture("intermediate.pem")).RawData, Assert.Single(alone).RawData);
            await RefusedAsync(chained, new Tls(leaf, "database.test"));
            await RefusedAsync(Required, new Tls(Server.Fixture("server.pem"), "database.test"));

            // A certificate whose subject's common name is the name, with no
            // names of its own, is for nothing.
            await RefusedAsync(commonName, new Tls(Server.Fixture("chain-ca.pem"), "database.test"));
            // Exactly that certificate is still the server's.
            await ServedAsync(commonName, new Tls(Cert: Server.Fixture("common-name.pem"), Name: "database.test"));

            // A wildcard is the whole leftmost label or nothing:
            // d*.example.test is for no name.
            foreach (string name in new[] { "database.example.test", "d.example.test" })
            {
                await RefusedAsync(partial, new Tls(Server.Fixture("chain-ca.pem"), name));
            }
        }
        finally
        {
            File.Delete(leaf);
            await Task.WhenAll(servers.Select(server => server.StopAsync()));
        }
    }

    // R-O12: a client told to use TLS never talks in the clear instead.
    [Fact]
    public async Task AClientAskedForTlsDoesNotTalkToAServerThatServesNone()
    {
        var refused = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(Url(Open, "127.0.0.1", Ca)));
        Assert.Matches("the TLS handshake with the database at 127\\.0\\.0\\.1:\\d+ failed: .*does not serve TLS", refused.Message);
        // The same client without the setting is served: it was the TLS.
        DbClient clear = await _servers.ConnectAsync(Open.Config("test"));
        await clear.PingAsync();
    }

    // R-O12: the server speaks TLS 1.3 and nothing older.
    [Fact]
    public async Task APeerLimitedToTls12IsRefused()
    {
        async Task<SslProtocols> HandshakeAsync(SslProtocols newest)
        {
            using var socket = new TcpClient();
            await socket.ConnectAsync("127.0.0.1", Required.Port);
            await using var secured = new SslStream(socket.GetStream());
            var policy = new X509ChainPolicy { TrustMode = X509ChainTrustMode.CustomRootTrust, RevocationMode = X509RevocationMode.NoCheck };
            policy.CustomTrustStore.ImportFromPemFile(Server.Fixture("ca.pem"));
            await secured.AuthenticateAsClientAsync(new SslClientAuthenticationOptions
            {
                TargetHost = "localhost",
                EnabledSslProtocols = newest,
                CertificateChainPolicy = policy,
            });
            return secured.SslProtocol;
        }

        var refused = await Record.ExceptionAsync(() => HandshakeAsync(SslProtocols.Tls12));
        Assert.True(refused is AuthenticationException or IOException, refused?.ToString() ?? "the handshake succeeded");
        // The same peer without the limit is served: it was the version.
        Assert.Equal(SslProtocols.Tls13, await HandshakeAsync(SslProtocols.Tls13));
    }
}

/// <summary>How a certificate's names and a chain to the authorities of tls_ca are read, without a server.</summary>
public sealed class TlsReadingTests
{
    // The names of webpki's own table that a server's certificate can
    // carry: presented, asked for, and whether the one is for the other.
    [Theory]
    [InlineData("example.com", "example.com", true)]
    [InlineData("Example.COM", "eXample.com", true)]
    [InlineData("example.com", "example.com.", true)]
    [InlineData("example.com", "www.example.com", false)]
    [InlineData("*.example.com", "www.example.com", true)]
    [InlineData("*.Example.Com", "WWW.example.com", true)]
    [InlineData("*.example.com", "example.com", false)]
    [InlineData("*.example.com", "a.b.example.com", false)]
    [InlineData("*.example.com", ".example.com", false)]
    [InlineData("*.com", "example.com", false)]
    [InlineData("d*.example.com", "d.example.com", false)]
    [InlineData("d*.example.com", "db.example.com", false)]
    [InlineData("d*.example.com", "d*.example.com", false)]
    [InlineData("*d.example.com", "d.example.com", false)]
    [InlineData("w.*.example.com", "w.x.example.com", false)]
    [InlineData("**.example.com", "x.example.com", false)]
    [InlineData("example.com.", "example.com", false)]
    [InlineData("1.2.3.4", "1.2.3.4", false)]
    [InlineData("-a.example.com", "-a.example.com", false)]
    [InlineData("under_score.example.com", "under_score.example.com", true)]
    public void ANameIsForTheNameAskedForAsWebpkiReadsIt(string presented, string reference, bool matches) =>
        Assert.Equal(matches, CertificateNames.Matches(presented, reference));

    [Fact]
    public void AnAddressIsReadAsTheRustClientReadsOne()
    {
        Assert.Equal(System.Net.IPAddress.Loopback, CertificateNames.Address("127.0.0.1"));
        Assert.Equal(System.Net.IPAddress.IPv6Loopback, CertificateNames.Address("::1"));
        foreach (string name in new[] { "1", "127.1", "01.2.3.4", "1.2.3.256", "database.test", "1.2.3.4.5", "fe80::1%2", "::1%0", "[::1]", "[::1]:80" })
        {
            Assert.Null(CertificateNames.Address(name));
        }
    }

    // What rustls-pki-types' ServerName::try_from takes, as the name a
    // certificate must be for: a last label that is a number, decimal or
    // 0x and hexadecimal digits, is none, nor is an address in brackets,
    // with a port or with a zone.
    [Theory]
    [InlineData("0x1f", false)]
    [InlineData("db.0xab", false)]
    [InlineData("a.0X", false)]
    [InlineData("0x", false)]
    [InlineData("0X1F", false)]
    [InlineData("0x7f000001", false)]
    [InlineData("example.0x1f.", false)]
    [InlineData("a.1", false)]
    [InlineData("[::1]", false)]
    [InlineData("[::1]:80", false)]
    [InlineData("::1%0", false)]
    [InlineData("fe80::1%2", false)]
    [InlineData("0xg", true)]
    [InlineData("a.0xg", true)]
    [InlineData("example.0x1g", true)]
    [InlineData("example.00x1", true)]
    [InlineData("0x1f.example", true)]
    [InlineData("0x.a", true)]
    [InlineData("::1", true)]
    [InlineData("1.2.3.4", true)]
    [InlineData("localhost", true)]
    public void ANameIsOneACertificateCanBeForAsRustlsReadsIt(string name, bool taken)
    {
        var context = new TlsContext(new Tls(Name: name));
        if (taken)
        {
            Assert.Equal(name, context.NameFor("unused"));
        }
        else
        {
            var e = Assert.Throws<DbException>(() => context.NameFor("unused"));
            Assert.Equal($"TLS cannot be set up: \"{name}\" is not a name a certificate can be for", e.Message);
        }
    }

    // Its own issuer means signed by its own key, with an algorithm the
    // Rust client takes: a certificate named as its own issuer and signed
    // by another key is not, nor is one signed by an algorithm it does not
    // take.
    [Fact]
    public void ACertificateSignedByItselfIsToldFromOneOnlyNamedSo()
    {
        DateTimeOffset now = DateTimeOffset.UtcNow;
        var name = new X500DistinguishedName("CN=self");
        using ECDsa ec = ECDsa.Create(ECCurve.NamedCurves.nistP256), otherEc = ECDsa.Create(ECCurve.NamedCurves.nistP256);
        using RSA rsa = RSA.Create(2048), otherRsa = RSA.Create(2048);
        X509Certificate2 Made(CertificateRequest request, X509SignatureGenerator signer) => request.Create(name, signer, now.AddDays(-1), now.AddDays(1), [1]);
        foreach (HashAlgorithmName hash in new[] { HashAlgorithmName.SHA256, HashAlgorithmName.SHA384 })
        {
            using X509Certificate2 self = Made(new CertificateRequest(name, ec, hash), X509SignatureGenerator.CreateForECDsa(ec));
            Assert.True(TlsContext.SignedBySelf(self));
            using X509Certificate2 other = Made(new CertificateRequest(name, ec, hash), X509SignatureGenerator.CreateForECDsa(otherEc));
            Assert.False(TlsContext.SignedBySelf(other));
        }
        // ECDSA with SHA-512 is not among them.
        using (X509Certificate2 sha512 = Made(new CertificateRequest(name, ec, HashAlgorithmName.SHA512), X509SignatureGenerator.CreateForECDsa(ec)))
        {
            Assert.False(TlsContext.SignedBySelf(sha512));
        }
        foreach (HashAlgorithmName hash in new[] { HashAlgorithmName.SHA256, HashAlgorithmName.SHA384, HashAlgorithmName.SHA512 })
        {
            var request = new CertificateRequest(name, rsa, hash, RSASignaturePadding.Pkcs1);
            using X509Certificate2 self = Made(request, X509SignatureGenerator.CreateForRSA(rsa, RSASignaturePadding.Pkcs1));
            Assert.True(TlsContext.SignedBySelf(self), $"PKCS#1 {hash}");
            using X509Certificate2 other = Made(request, X509SignatureGenerator.CreateForRSA(otherRsa, RSASignaturePadding.Pkcs1));
            Assert.False(TlsContext.SignedBySelf(other), $"PKCS#1 {hash}");
            // PSS with its parameters as webpki knows them; .NET's own
            // leave out the NULL of each hash, which webpki does not take.
            request = new CertificateRequest(name, rsa, hash, RSASignaturePadding.Pss);
            using X509Certificate2 pss = Made(request, new WebpkiPss(rsa, hash));
            Assert.True(TlsContext.SignedBySelf(pss), $"PSS {hash}");
            using X509Certificate2 pssOther = Made(request, new WebpkiPss(otherRsa, hash));
            Assert.False(TlsContext.SignedBySelf(pssOther), $"PSS {hash}");
            using X509Certificate2 dotnet = Made(request, X509SignatureGenerator.CreateForRSA(rsa, RSASignaturePadding.Pss));
            Assert.False(TlsContext.SignedBySelf(dotnet), $".NET's PSS {hash}");
        }
    }

    /// <summary>RSA-PSS signatures, with the AlgorithmIdentifier webpki compares a certificate's with.</summary>
    private sealed class WebpkiPss(RSA key, HashAlgorithmName hash) : X509SignatureGenerator
    {
        public override byte[] GetSignatureAlgorithmIdentifier(HashAlgorithmName hashAlgorithm)
        {
            (string oid, int length) = hash.Name switch
            {
                "SHA256" => ("2.16.840.1.101.3.4.2.1", 32),
                "SHA384" => ("2.16.840.1.101.3.4.2.2", 48),
                _ => ("2.16.840.1.101.3.4.2.3", 64),
            };
            void Hash(System.Formats.Asn1.AsnWriter writer)
            {
                using (writer.PushSequence())
                {
                    writer.WriteObjectIdentifier(oid);
                    writer.WriteNull();
                }
            }
            var writer = new System.Formats.Asn1.AsnWriter(System.Formats.Asn1.AsnEncodingRules.DER);
            using (writer.PushSequence())
            {
                writer.WriteObjectIdentifier("1.2.840.113549.1.1.10");
                using (writer.PushSequence())
                {
                    using (writer.PushSequence(new System.Formats.Asn1.Asn1Tag(System.Formats.Asn1.TagClass.ContextSpecific, 0, true)))
                    {
                        Hash(writer);
                    }
                    using (writer.PushSequence(new System.Formats.Asn1.Asn1Tag(System.Formats.Asn1.TagClass.ContextSpecific, 1, true)))
                    using (writer.PushSequence())
                    {
                        writer.WriteObjectIdentifier("1.2.840.113549.1.1.8");
                        Hash(writer);
                    }
                    using (writer.PushSequence(new System.Formats.Asn1.Asn1Tag(System.Formats.Asn1.TagClass.ContextSpecific, 2, true)))
                    {
                        writer.WriteInteger(length);
                    }
                }
            }
            return writer.Encode();
        }

        public override byte[] SignData(byte[] data, HashAlgorithmName hashAlgorithm) => key.SignData(data, hash, RSASignaturePadding.Pss);

        protected override PublicKey BuildPublicKey() => CreateForRSA(key, RSASignaturePadding.Pss).PublicKey;
    }

    // A chain that the system calls partial at an authority of the file
    // is taken only if that is its one fault: one also out of date is not.
    [Fact]
    public void APartialChainWithAnotherFaultIsRefused()
    {
        using ECDsa rootKey = ECDsa.Create(ECCurve.NamedCurves.nistP256), middleKey = ECDsa.Create(ECCurve.NamedCurves.nistP256), leafKey = ECDsa.Create(ECCurve.NamedCurves.nistP256);
        DateTimeOffset now = DateTimeOffset.UtcNow;
        CertificateRequest Authority(string name, ECDsa key)
        {
            var request = new CertificateRequest(name, key, HashAlgorithmName.SHA256);
            request.CertificateExtensions.Add(new X509BasicConstraintsExtension(true, false, 0, true));
            request.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.KeyCertSign, true));
            request.CertificateExtensions.Add(new X509SubjectKeyIdentifierExtension(request.PublicKey, false));
            return request;
        }
        using X509Certificate2 root = Authority("CN=root", rootKey).CreateSelfSigned(now.AddDays(-2), now.AddDays(30));
        using X509Certificate2 middle = Authority("CN=middle", middleKey).Create(root, now.AddDays(-1), now.AddDays(20), [1]);
        X509Certificate2 Leaf(DateTimeOffset until)
        {
            var request = new CertificateRequest("CN=leaf", leafKey, HashAlgorithmName.SHA256);
            request.CertificateExtensions.Add(new X509BasicConstraintsExtension(false, false, 0, true));
            return request.Create(middle.SubjectName, X509SignatureGenerator.CreateForECDsa(middleKey), now.AddDays(-1).AddHours(-1), until, [2, (byte)until.Day]);
        }
        string file = Path.Combine(Path.GetTempPath(), $"database-csharp-middle-{Guid.NewGuid():N}.pem");
        File.WriteAllText(file, middle.ExportCertificatePem() + "\n");
        try
        {
            var context = new TlsContext(new Tls(file));
            (bool, X509ChainStatusFlags) Verified(X509Certificate2 leaf)
            {
                using var chain = new X509Chain { ChainPolicy = context.Options("leaf").CertificateChainPolicy! };
                bool built = chain.Build(leaf);
                var errors = built ? SslPolicyErrors.None : SslPolicyErrors.RemoteCertificateChainErrors;
                return (context.Trusted(chain, errors), chain.ChainStatus.Aggregate(X509ChainStatusFlags.NoError, (all, status) => all | status.Status));
            }
            using X509Certificate2 current = Leaf(now.AddDays(10)), expired = Leaf(now.AddHours(-1));
            Assert.Equal((true, X509ChainStatusFlags.PartialChain), Verified(current));
            (bool trusted, X509ChainStatusFlags faults) = Verified(expired);
            Assert.True(faults.HasFlag(X509ChainStatusFlags.PartialChain) && faults.HasFlag(X509ChainStatusFlags.NotTimeValid), faults.ToString());
            Assert.False(trusted);
        }
        finally
        {
            File.Delete(file);
        }
    }

    // R-O12, as the Rust client: a name no certificate can be for (an
    // empty one among them: no host, a URL's [], or a name given as "") is
    // refused before anything is dialed, whichever way the server is
    // trusted, so nothing reaches whatever listens there.
    [Fact]
    public async Task ANameNoCertificateCanBeForIsRefusedBeforeDialing()
    {
        var listener = new TcpListener(System.Net.IPAddress.Loopback, 0);
        listener.Start();
        int dialed = 0;
        using var stop = new CancellationTokenSource();
        Task accepting = Task.Run(async () =>
        {
            try
            {
                while (true)
                {
                    using TcpClient accepted = await listener.AcceptTcpClientAsync(stop.Token);
                    Interlocked.Increment(ref dialed);
                }
            }
            catch (Exception e) when (e is OperationCanceledException or SocketException or ObjectDisposedException)
            {
            }
        });
        int port = ((System.Net.IPEndPoint)listener.LocalEndpoint).Port;
        try
        {
            const string empty = "TLS cannot be set up: \"\" is not a name a certificate can be for";
            string ca = Server.Fixture("ca.pem"), cert = Server.Fixture("server.pem");
            var modes = new (string Url, Tls Tls)[]
            {
                ("tls=on", new Tls()),
                ($"tls_ca={Uri.EscapeDataString(ca)}", new Tls(ca)),
                ($"tls_cert={Uri.EscapeDataString(cert)}", new Tls(Cert: cert)),
            };
            foreach ((string url, Tls tls) in modes)
            {
                var config = new Config("127.0.0.1", port, "test", "secret") { Tls = tls };
                foreach (Config refused in new[] { config with { Host = "" }, config with { Host = "[]" }, config with { Tls = tls with { Name = "" } } })
                {
                    var e = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(refused));
                    Assert.Equal(empty, e.Message);
                    e = await Check.CodeAsync(ErrorCode.Connection, async () => await Conn.OpenAsync(refused, null, CancellationToken.None));
                    Assert.Equal(empty, e.Message);
                }
                var byUrl = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync($"database://test:secret@[]:{port}?{url}"));
                Assert.Equal(empty, byUrl.Message);
                // Not empty, and still no name a certificate can be for:
                // quoted as Rust quotes it.
                var quoted = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(config with { Tls = tls with { Name = "a \"name\"\\\n\u00a0\u0301\u200b\u00e9\u0b3e" } }));
                Assert.Equal("TLS cannot be set up: \"a \\\"name\\\"\\\\\\n\\u{a0}\\u{301}\\u{200b}\u00e9\\u{b3e}\" is not a name a certificate can be for", quoted.Message);
            }
            Assert.Equal(0, Volatile.Read(ref dialed));
            // Without TLS, an empty host is one nobody can reach.
            var clear = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(new Config("", port, "test", "secret")));
            Assert.StartsWith("cannot reach the database at ", clear.Message);
            // The listener counts what is dialed: a name a certificate can
            // be for is dialed, and refused by the handshake.
            var dialing = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(new Config("127.0.0.1", port, "test", "secret") { Tls = new Tls(ca, "database.test") }));
            Assert.StartsWith("the TLS handshake with the database at ", dialing.Message);
            Assert.Equal(1, Volatile.Read(ref dialed));
        }
        finally
        {
            await stop.CancelAsync();
            listener.Stop();
            await accepting;
        }
    }
}
