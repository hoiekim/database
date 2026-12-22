// How this client sends the statements of a sharded database: the hash of
// a shard key and the shard map as docs/PROTOCOL.md gives them, which
// shard a statement is for as protocol/src/shard.rs decides it, and, over
// a transport that stands in for the servers, the database each statement
// is sent to.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Linq;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;
using Xunit;
using static Hoie.Database.Client.Expr;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

public sealed class ShardsTests
{
    // docs/PROTOCOL.md, "The shard map": every client is held to these.
    [Fact]
    public void TheHashIsTheOneTheSpecificationGives()
    {
        Assert.Equal(0xff5386ceu, ShardMap.Hash([1L]));
        Assert.Equal(0x6258b25du, ShardMap.Hash([2L]));
        Assert.Equal(0xa23f0cc3u, ShardMap.Hash(["ann"]));
        Assert.Equal(0x1bbe63a2u, ShardMap.Hash([1L, "ann"]));
        Assert.Equal(0xab3e7c0bu, ShardMap.Hash([]));
        // So of four shards of two bits each, Int(1) is shard 2's and Int(2) shard 1's.
        Assert.Equal(2u, ShardMap.ShardOf([2, 2, 2, 2], ShardMap.Hash([1L])));
        Assert.Equal(1u, ShardMap.ShardOf([2, 2, 2, 2], ShardMap.Hash([2L])));
        Assert.True(ShardMap.Holds(0, 0, 0xdeadbeef), "a database of one shard holds every key");
        Assert.True(ShardMap.Holds(7, 32, 7) && !ShardMap.Holds(7, 32, 8));
    }

    [Fact]
    public void AKeyFallsInAShardOnlyAsAValueOfItsColumnsOwnType()
    {
        Assert.True(ShardMap.Stored(ColumnType.Int, 5L));
        Assert.False(ShardMap.Stored(ColumnType.Int, "5"));
        Assert.False(ShardMap.Stored(ColumnType.Int, 5.0));
        Assert.False(ShardMap.Stored(ColumnType.Timestamp, 5L));
        Assert.False(ShardMap.Stored(ColumnType.Text, null));
        Assert.True(ShardMap.Stored(ColumnType.Uuid, Guid.Empty));
    }

    private static TableDef Orders() =>
        new TableDef("orders")
            .Column(new ColumnDef("customer", ColumnType.Int))
            .Column(new ColumnDef("n", ColumnType.Int))
            .Column(new ColumnDef("item", ColumnType.Int))
            .PrimaryKey(["customer", "n"])
            .Index(new IndexDef("orders_by_item").On(["customer", "item"]))
            .Index(new IndexDef("orders_item").On(["item"]));

    private static TableDef Items() =>
        new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("price", ColumnType.Int)).PrimaryKey(["id"]);

    // Split as the orders are, split by a key of another type, and a
    // reference table with a column `customer`.
    private static TableDef Returns() =>
        new TableDef("returns").Column(new ColumnDef("customer", ColumnType.Int)).Column(new ColumnDef("n", ColumnType.Int)).PrimaryKey(["customer", "n"]);

    private static TableDef Named() =>
        new TableDef("named").Column(new ColumnDef("name", ColumnType.Text)).PrimaryKey(["name"]);

    private static TableDef Customers() =>
        new TableDef("customers").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("customer", ColumnType.Int)).PrimaryKey(["id"]);

    private static string Hex(string name) => Describe.Hex(Encoding.UTF8.GetBytes(name));

    /// <summary>A map line of each table: the number of columns of its shard key, and its name in hexadecimal.</summary>
    private static string Lines(params (string Table, int Key)[] tables) => string.Concat(tables.Select(t => $"table {t.Key} {Hex(t.Table)}\n"));

    /// <summary>The example of docs/PROTOCOL.md: <c>shop</c> of four shards with <c>orders</c> split by one column and the reference table <c>items</c>.</summary>
    private const string Example = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n";

    private static readonly ShardMap Shop = ShardMap.Parse(
        $"map 9\nshards 2,2,2,2\n{Lines(("orders", 1), ("items", 0), ("gone", 1))}later 5\n{Lines(("returns", 1), ("named", 1), ("customers", 0))}",
        [Orders().Spec, Items().Spec, Returns().Spec, Named().Spec, Customers().Spec]);

    [Fact]
    public void TheMapIsReadAsItWasWritten()
    {
        ShardMap map = ShardMap.Parse(Example, [Orders().Spec, Items().Spec]);
        Assert.Equal(3ul, map.Version);
        Assert.Equal(new byte[] { 2, 2, 2, 2 }, map.Bits);
        Split orders = map.Tables["orders"];
        Assert.Equal([("customer", ColumnType.Int)], orders.Key);
        Assert.Equal(["orders_by_item"], orders.Leading);
        Assert.Equal([("customer", ColumnType.Int), ("n", ColumnType.Int), ("item", ColumnType.Int)], orders.Columns);
        Split items = map.Tables["items"];
        Assert.Empty(items.Key);
        Assert.Empty(items.Leading);
        Assert.Equal([("id", ColumnType.Int), ("price", ColumnType.Int)], items.Columns);
        Assert.Equal(["items", "orders"], map.Tables.Keys.Order());

        // A line whose first word it does not know is passed over, and so is
        // a table the definitions do not hold; a name's hexadecimal may be
        // in either case.
        Assert.Equal(9ul, Shop.Version);
        Assert.False(Shop.Tables.ContainsKey("gone"));
        Assert.Equal(5, Shop.Tables.Count);
        Assert.Equal(["customer"], ShardMap.Parse("map 1\nshards 0\ntable 1 6F7264657273\n", [Orders().Spec]).Tables["orders"].Key.Select(k => k.Column));
        Assert.Equal(new byte[] { 0 }, ShardMap.Parse("map 1\nshards 0\nlater 5\n", []).Bits);

        // What it cannot read is refused.
        foreach (string bad in new[] { "map 1\n", "shards 1,x\n", "map 1\nshards 2\nmap\n", "map 1\nshards 2\ntable 1 6f7\n", "map 1\nshards 2\ntable x 6f\n", "map 1\nshards 2\ntable 1 ff\n", "map x\nshards 2\n", "" })
        {
            DbException e = Assert.Throws<DbException>(() => ShardMap.Parse(bad, [Orders().Spec]));
            Assert.Equal(ErrorCode.InvalidRequest, e.Code);
        }
    }

    private static Route RouteOf(Request statement) => Shop.RouteOf(statement, []);

    /// <summary>The route of a statement for the shard that holds these customers.</summary>
    private static uint[] On(params long[] customers) => customers.Select(customer => Shop.ShardOf([customer])!.Value).Distinct().Order().ToArray();

    private static void For(uint[] shards, Request statement)
    {
        Route route = RouteOf(statement);
        Assert.Equal(shards, route.Shards?.ToArray());
        Assert.Equal(shards.Length == 1 ? (uint?)shards[0] : null, route.One);
    }

    private static Request Q(Query query) => new Request.Query(query.Spec);

    private static BatchItem Item(Request statement) => new(statement, null);

    [Fact]
    public void AStatementThatNamesItsShardKeyRunsOnThatShard()
    {
        // By the hash vectors: customer 1 is shard 2's, customer 2 shard 1's.
        Assert.Equal([2u], On(1));
        Assert.Equal([1u], On(2));
        // By the key, by a run of keys under one customer, and by an index
        // that begins with the shard key.
        For(On(1), Q(Query.Table("orders").Key([1, 1])));
        For(On(1), Q(Query.Table("orders").Range(KeyRange.Eq([1]))));
        For(On(1), Q(Query.Table("orders").Index("orders_by_item", KeyRange.Eq([1, 3]))));
        For(On(2), new Request.Update(Update.Table("orders").Key([2, 1]).Set("item", 4).Spec));
        For(On(2), new Request.Delete(Delete.From("orders").Key([2, 1]).Spec));
        For(On(1), new Request.Insert(Insert.Into("orders").Set("customer", 1).Set("n", 2).Set("item", 1).Spec));
        // Rows that all fall in one shard, and rows of two.
        For(On(1), new Request.Insert(Insert.Into("orders").Columns(["customer", "n", "item"]).Values([1, 1, 1]).Values([1, 2, 1]).Spec));
        For(On(1, 2), new Request.Insert(Insert.Into("orders").Columns(["customer", "n", "item"]).Values([1, 1, 1]).Values([2, 1, 1]).Spec));
        // With the key given as a parameter.
        For(On(2), new Prepared(Query.Table("orders").Key([Param(0), Param(1)])).Run([2, 1]));
        For(On(1), new Prepared(Insert.Into("orders").Set("customer", Param(0)).Set("n", 1).Set("item", 1)).Run([1]));
        // Several keys are for the shards that hold them.
        For(On(1, 2, 1), Q(Query.Table("orders").Keys([[1, 1], [2, 1], [1, 2]])));
        // Nothing that fixes the shard key, or a key given as a value of
        // another type than its column's: every shard.
        foreach (Request every in new[]
        {
            Q(Query.Table("orders").Planned()),
            Q(Query.Table("orders").Index("orders_item", KeyRange.Eq([3]))),
            Q(Query.Table("orders").Range(KeyRange.Of(Bound.Included([1]), Bound.Included([3])))),
            Q(Query.Table("orders").Range(KeyRange.Of(Bound.Included([1]), Bound.Unbounded))),
            Q(Query.Table("orders").Key([Col("n"), Col("n")])),
            Q(Query.Table("orders").Key(["1", 1])),
            Q(Query.Table("orders").Key([1.0, 1])),
            Q(Query.Table("orders").Key([null, 1])),
            Q(Query.Table("unknown").Key([1])),
            new Prepared(Query.Table("orders").Key([Param(0), Param(1)])).Run(["1", 1]),
            new Prepared(Query.Table("orders").Key([Param(2), Param(1)])).Run([1, 1]),
            new Request.Insert(Insert.Into("orders").Set("n", 2).Set("item", 1).Spec),
            new Request.Insert(Insert.Into("orders").Columns(["customer", "n", "item"]).Values([1L, 1, 1]).Values([1.5, 2, 1]).Spec),
            new Request.Insert(Insert.Into("orders").Columns(["customer", "n", "item"]).FromQuery(Query.Table("returns").Planned()).Spec),
            new Request.Update(Update.Table("orders").Planned().Set("item", 4).Spec),
        })
        {
            Assert.Same(Route.Every, RouteOf(every));
        }
        // A reference table is read anywhere and written everywhere.
        Assert.Same(Route.Any, RouteOf(Q(Query.Table("items").Key([3]))));
        Assert.Same(Route.Any, RouteOf(Q(Query.Table("items").Planned())));
        Assert.Same(Route.Every, RouteOf(new Request.Update(Update.Table("items").Key([3]).Set("price", 4).Spec)));
        Assert.Same(Route.Every, RouteOf(new Request.Insert(Insert.Into("items").Set("id", 3).Set("price", 4).Spec)));
        Assert.Same(Route.Any, RouteOf(Q(Query.Row().Select("one", 1))));
        // What is not a statement is the database's.
        Assert.Same(Route.Every, RouteOf(new Request.Explain(Q(Query.Table("orders").Key([1, 1])))));
        Assert.Same(Route.Every, RouteOf(new Request.Prepared(1, null, [1L, 1L])));
    }

    [Fact]
    public void TheQueriesInsideAStatementHoldItToTheirShardsToo()
    {
        Expr price = Scalar(Query.Table("items").Key([3]).Columns(["price"]));
        Expr Theirs(long customer) => Scalar(Query.Table("orders").Key([customer, 1]).Columns(["item"]));
        // A reference table inside, and the same shard inside: no matter.
        For(On(1), new Request.Insert(Insert.Into("orders").Set("customer", 1).Set("n", 2).Set("item", price).Spec));
        For(On(1), new Request.Update(Update.Table("orders").Key([1, 1]).Set("item", Theirs(1)).Spec));
        // Another customer's row inside: both shards, wherever it is.
        foreach (Request statement in new[]
        {
            new Request.Update(Update.Table("orders").Key([1, 1]).Set("item", Theirs(2)).Spec),
            Q(Query.Table("orders").Key([1, 1]).Filter(Col("item").Eq(Theirs(2)))),
            Q(Query.Table("orders").Key([1, 1]).Join(Query.Table("orders").Alias("o").Key([2, 1]))),
            Q(Query.Table("orders").Key([Val(1), Theirs(2)])),
            new Request.Delete(Delete.From("orders").Key([1, 1]).ReturningExpr("x", Theirs(2)).Spec),
            Q(Query.Table("items").Key([Theirs(1)]).Select("x", Theirs(2))),
        })
        {
            For(On(1, 2), statement);
        }
        // A table split by the same key and joined on it is read in the
        // shard of each row it is joined to: the statement's own.
        Request Joined(Query inner) => Q(Query.Table("orders").Key([1, 1]).Join(inner));
        For(On(1), Joined(Query.Table("returns").Key([Col("customer"), Col("n")])));
        For(On(1), Joined(Query.Table("returns").Range(KeyRange.Eq([Col("customer")]))));
        Assert.Same(Route.Every, RouteOf(Q(Query.Table("orders").Alias("o").Planned().Join(Query.Table("returns").Key([Col("o.customer"), Col("n")])))));
        For(On(1), new Request.Update(Update.Table("orders").Key([1, 1]).Set("item", Scalar(Query.Table("returns").Key([Col("customer"), Col("n")]).Columns(["n"]))).Spec));
        // Not on the key, on another table's column of its name, or on a key
        // of another type: wherever the rows may be.
        foreach (Query inner in new[]
        {
            Query.Table("returns").Key([Col("n"), Col("n")]),
            Query.Table("returns").Key([Col("x.customer"), Col("n")]),
            Query.Table("returns").Planned().Filter(Col("customer").Eq(Col("n"))),
            Query.Table("named").Key([Col("customer")]),
        })
        {
            Assert.Same(Route.Every, RouteOf(Joined(inner)));
        }
        For(On(1), Q(Query.Table("orders").Key([1, 1]).Join(Query.Table("items").Key([Col("item")])).Join(Query.Table("returns").Key([Col("customer"), Col("n")]))));
        // The customers have a column of that name too.
        Assert.Same(Route.Every, RouteOf(Q(Query.Table("orders").Key([1, 1]).Join(Query.Table("customers").Key([Col("item")])).Join(Query.Table("returns").Key([Col("customer"), Col("n")])))));
        // A query inside that names no shard: every shard.
        Assert.Same(Route.Every, RouteOf(new Request.Update(Update.Table("orders").Key([1, 1]).Set("item", Scalar(Query.Table("orders").Planned().Filter(Col("n").Eq(1)).Columns(["item"]))).Spec)));
    }

    // A query that names no way in, whose filter gives the shard key one
    // value and fails on no row, is for that key's shard: the rows of the
    // others are rows it leaves out.
    [Fact]
    public void AStatementWhoseFilterNamesItsShardKeyRunsOnThatShard()
    {
        Expr seven = Col("customer").Eq(7);
        foreach (Query one in new[]
        {
            Query.Table("orders").Planned().Filter(seven),
            Query.Table("orders").Planned().Filter(Val(7).Eq(Col("customer"))),
            Query.Table("orders").Planned().Filter(Col("customer").IsNotDistinctFrom(7)),
            Query.Table("orders").Planned().Filter(Col("item").Gt(3).And(seven).And(Col("n").IsNull())),
            Query.Table("orders").Planned().Filter(Col("n").Ne(1).And(All([Col("item").Le(null), seven]))),
            Query.Table("orders").Alias("o").Planned().Filter(Col("o.customer").Eq(7)),
            Query.Table("orders").Planned().Filter(seven).Select("n", Count()),
        })
        {
            For(On(7), Q(one));
        }
        For(On(7), new Request.Update(Update.Table("orders").Planned().Filter(seven).Set("item", 4).Spec));
        For(On(7), new Request.Delete(Delete.From("orders").Planned().Filter(seven).Spec));
        For(On(7), new Prepared(Query.Table("orders").Planned().Filter(Col("customer").Eq(Param(0)))).Run([7]));
        // Not one value, a filter that may fail on a row another shard has,
        // a way in asked for, a join, or another query's column: every shard.
        foreach (Query every in new[]
        {
            Query.Table("orders").Planned().Filter(Col("customer").InList(new object?[] { 7L, 8L })),
            Query.Table("orders").Planned().Filter(seven.Or(Col("customer").Eq(8))),
            Query.Table("orders").Planned().Filter(Col("customer").Ge(7)),
            Query.Table("orders").Planned().Filter(Col("customer").Eq(Col("n"))),
            Query.Table("orders").Planned().Filter(Col("customer").Eq("7")),
            Query.Table("orders").Planned().Filter(Col("customer").Eq(null)),
            Query.Table("orders").Planned().Filter(seven.And(Col("item").Div(Col("n")).Eq(1))),
            Query.Table("orders").Planned().Filter(seven.And(Col("item").Eq("x"))),
            Query.Table("orders").Planned().Filter(seven.And(Col("price").Eq(1))),
            Query.Table("orders").Planned().Filter(seven.And(seven.Not())),
            Query.Table("orders").Planned().Filter(Col("x.customer").Eq(7)),
            Query.Table("orders").Whole().Filter(seven),
            Query.Table("orders").Planned().Filter(seven).Join(Query.Table("items").Key([Col("item")])),
        })
        {
            Assert.Same(Route.Every, RouteOf(Q(every)));
        }
        // A query inside a statement, by its filter, as by its key.
        long other = Enumerable.Range(8, 100).Select(n => (long)n).First(c => !On(c).SequenceEqual(On(7)));
        Expr theirs = Scalar(Query.Table("orders").Planned().Filter(Col("customer").Eq(other)).Select("n", Count()));
        For(On(other), Q(Query.Table("items").Key([3]).Select("x", theirs)));
        For(On(7, other), new Request.Update(Update.Table("orders").Key([7, 1]).Set("item", theirs).Spec));
    }

    [Fact]
    public void ABatchRunsWhereItsStatementsDo()
    {
        Request batch = new Request.Batch(
        [
            Item(Q(Query.Table("items").Key([3]))),
            Item(new Request.Update(Update.Table("orders").Key([1, 1]).Set("item", 4).Spec)),
            Item(new Request.Delete(Delete.From("orders").Key([1, 2]).Spec)),
            Item(new Prepared(Query.Table("orders").Key([Param(0), 3])).Run([1])),
        ]);
        For(On(1), batch);
        Assert.Same(Route.Any, RouteOf(new Request.Batch([Item(Q(Query.Table("items").Key([3])))])));
        For(On(1, 2), new Request.Batch([Item(new Request.Delete(Delete.From("orders").Key([1, 2]).Spec)), Item(new Request.Delete(Delete.From("orders").Key([2, 2]).Spec))]));
        Assert.Same(Route.Every, RouteOf(new Request.Batch([Item(new Request.Delete(Delete.From("orders").Key([1, 2]).Spec)), Item(Q(Query.Table("orders").Planned()))])));
    }

    // ---------------------------------------------- over a transport

    /// <summary>
    /// The servers of a sharded database <c>shop</c>, as the connections a
    /// client opens see them: each answers its greeting as a server does, the
    /// database itself with a name that says it is sharded unless the test
    /// says otherwise, and every other request as below. Every request is
    /// noted with the database its connection greeted.
    /// </summary>
    private sealed class Cluster
    {
        private readonly List<(string Database, string Kind)> _asked = [];

        /// <summary>Whether the database is a sharded one.</summary>
        public bool Sharded { get; init; } = true;

        /// <summary>The error a shard answers a statement with, if any.</summary>
        public ErrorCode? FromShards { get; set; }

        public (string Database, string Kind)[] Asked
        {
            get
            {
                lock (_asked)
                {
                    return [.. _asked];
                }
            }
        }

        public Task<ITransport> ConnectAsync(CancellationToken cancellationToken) => Task.FromResult<ITransport>(new Transport(this));

        private byte[] Answer(string database, Request request)
        {
            lock (_asked)
            {
                _asked.Add((database, request.GetType().Name));
            }
            bool shard = database.Contains("--", StringComparison.Ordinal);
            return request switch
            {
                Request.Shard => Framed(w =>
                {
                    w.U8(8);
                    w.Text($"map 1\nshards 2,2,2,2\n{Lines(("orders", 1), ("items", 0))}");
                }),
                Request.Describe => Framed(w =>
                {
                    w.U8(4);
                    w.List(new[] { Orders().Spec, Items().Spec }, Codec.PutTable);
                }),
                _ when shard && FromShards is ErrorCode code => Framed(w =>
                {
                    w.U8(10);
                    w.U8((byte)code);
                    w.Text($"refused by {database}");
                    w.U8(0);
                    w.U8(0);
                }),
                Request.Ping or Request.Commit or Request.Rollback => Framed(w => w.U8(1)),
                Request.Explain => Framed(w => w.Raw(Describe.Unhex(StatementsTests.ExplainAnswer.Replace(" ", "", StringComparison.Ordinal)))),
                Request.Batch batch => [.. batch.Items.SelectMany(_ => Rows())],
                _ => Rows(),
            };
        }

        /// <summary>A result of one row, as a frame.</summary>
        private static byte[] Rows() => Framed(w =>
        {
            w.U8(3);
            w.Flag(false);
            w.Texts(["item"]);
            w.Varint(1);
            w.Flag(false);
            w.Varint(1);
            Codec.PutValue(w, 1L);
        });

        private static byte[] Framed(Action<Writer> put)
        {
            var w = new Writer();
            put(w);
            byte[] payload = w.ToArray();
            byte[] frame = new byte[4 + payload.Length];
            BinaryPrimitives.WriteUInt32LittleEndian(frame, (uint)payload.Length);
            payload.CopyTo(frame, 4);
            return frame;
        }

        private sealed class Transport(Cluster cluster) : ITransport
        {
            private string _database = "";

            public Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame)
            {
                Request request = Describe.DecodeRequest(frame[4..].ToArray(), out _);
                if (request is Request.Hello hello)
                {
                    _database = hello.Database;
                    bool sharded = cluster.Sharded && !hello.Database.Contains("--", StringComparison.Ordinal);
                    return Task.FromResult(Framed(w =>
                    {
                        w.U8(2);
                        w.U32(Protocol.Version);
                        w.Text(sharded ? "database 0.2 (sharded)" : "database 0.2");
                    }));
                }
                return Task.FromResult(cluster.Answer(_database, request));
            }

            public void Close()
            {
            }
        }
    }

    private static DbClient Over(Cluster cluster) => DbClient.Lazy(new Config("", 0, "shop", "pw"), cluster.ConnectAsync);

    [Fact]
    public async Task AStatementForOneShardIsSentOnAConnectionToThatShard()
    {
        var cluster = new Cluster();
        await using DbClient db = Over(cluster);
        // The first request goes to the database itself, whose greeting says
        // it is sharded; the map is read for the first statement, once.
        await db.PingAsync();
        Assert.Single(await db.QueryAsync(Query.Table("orders").Key([1, 1])));
        await db.UpdateAsync(Update.Table("orders").Key([2, 1]).Set("item", 4));
        await db.DeleteAsync(Delete.From("orders").Key([1, 2]));
        await db.InsertAsync(Insert.Into("orders").Set("customer", 2).Set("n", 3).Set("item", 1));
        await db.ExecuteAsync(new Prepared(Query.Table("orders").Key([Param(0), Param(1)])), [2, 1]);
        Assert.Equal(2, (await db.BatchAsync(new Batch().Add(Update.Table("orders").Key([1, 1]).Set("item", 5)).Add(Delete.From("orders").Key([1, 2])))).Count);
        // What any shard answers alike goes to each in turn.
        await db.QueryAsync(Query.Table("items").Key([3]));
        await db.QueryAsync(Query.Table("items").Key([3]));
        // Everything else to the database itself: a statement for several
        // shards, a batch for two, a transaction, and what is not a statement.
        await db.QueryAsync(Query.Table("orders").Planned());
        await db.BatchAsync(new Batch().Add(Delete.From("orders").Key([1, 2])).Add(Delete.From("orders").Key([2, 2])));
        await db.TransactionAsync(tx => tx.QueryAsync(Query.Table("orders").Key([1, 1])));
        await db.ExplainAsync(Query.Table("orders").Key([1, 1]));
        Assert.Equal(
        [
            ("shop", "Ping"),
            ("shop", "Shard"),
            ("shop", "Describe"),
            ("shop--2", "Query"),
            ("shop--1", "Update"),
            ("shop--2", "Delete"),
            ("shop--1", "Insert"),
            ("shop--1", "Prepared"),
            ("shop--2", "Batch"),
            ("shop--0", "Query"),
            ("shop--1", "Query"),
            ("shop", "Query"),
            ("shop", "Batch"),
            ("shop", "BeginWith"),
            ("shop", "Commit"),
            ("shop", "Explain"),
        ], cluster.Asked);
    }

    [Fact]
    public async Task OnWrongShardTheMapIsReadAgainAndTheStatementGoesToTheDatabase()
    {
        var cluster = new Cluster { FromShards = ErrorCode.WrongShard };
        await using DbClient db = Over(cluster);
        await db.PingAsync();
        Assert.Equal(1, (await db.UpdateAsync(Update.Table("orders").Key([1, 1]).Set("item", 4))).Affected);
        Assert.Equal(
        [
            ("shop", "Ping"),
            ("shop", "Shard"),
            ("shop", "Describe"),
            ("shop--2", "Update"),
            ("shop", "Shard"),
            ("shop", "Describe"),
            ("shop", "Update"),
        ], cluster.Asked);

        // Any other error of a shard is the caller's, and the statement is
        // not sent again.
        cluster.FromShards = ErrorCode.Conflict;
        int before = cluster.Asked.Length;
        await Check.CodeAsync(ErrorCode.Conflict, () => db.UpdateAsync(Update.Table("orders").Key([2, 1]).Set("item", 4)));
        Assert.Equal([("shop--1", "Update")], cluster.Asked[before..]);
    }

    [Fact]
    public async Task ADatabaseThatIsNotShardedIsAskedNothingMore()
    {
        var cluster = new Cluster { Sharded = false };
        await using DbClient db = Over(cluster);
        await db.PingAsync();
        await db.QueryAsync(Query.Table("orders").Key([1, 1]));
        await db.BatchAsync(new Batch().Add(Delete.From("orders").Key([1, 2])));
        Assert.Equal([("shop", "Ping"), ("shop", "Query"), ("shop", "Batch")], cluster.Asked);
    }
}
