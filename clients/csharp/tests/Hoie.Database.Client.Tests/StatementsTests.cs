// The requests of protocol versions 3 to 9 and of version 11, byte by
// byte as docs/PROTOCOL.md writes them, and what the builders refuse
// before anything is sent.

using System;
using System.Collections.Generic;
using System.Linq;
using Hoie.Database.Client.Ast;
using Xunit;
using static Hoie.Database.Client.Expr;

namespace Hoie.Database.Client.Tests;

public class StatementsTests
{
    private static string Bytes(Request request) => Describe.Hex(Codec.EncodeRequest(request, 1000));

    private static string Unspaced(string text) => text.Replace(" ", "", StringComparison.Ordinal);

    /// <summary>The answer to Explain of a query of the whole of <c>t</c>, as PROTOCOL.md writes it.</summary>
    internal const string ExplainAnswer =
        "03 00 05 0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73 09 72 6f 77 73 5f 72 65 61 64 " +
        "0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64 06 6d 69 63 72 6f 73 03 77 61 79 01 00 01 " +
        "03 00 03 64 03 64 03 e0 03 06 16 22 74 22 20 62 79 20 74 68 65 20 77 68 6f 6c 65 20 74 61 62 6c 65";

    private static readonly string Zeros = string.Concat(Enumerable.Repeat("00", 11));

    // Query::table("t").key([param(0)]), as PROTOCOL.md writes it.
    private const string KeyedQuery = "09 01 74 00 01 00 01 01 01 16 00 01 01 16 00 00";

    private static Request.Prepared Seven(bool withStatement) =>
        new(7, withStatement ? new Request.Query(Query.Table("t").Key([Param(0)]).Spec) : null, [5L]);

    [Fact]
    public void APreparedStatementIsSentAsTheProtocolWritesIt()
    {
        Assert.Equal(Unspaced($"e8 07 13 07 01 {KeyedQuery} {Zeros} 01 03 0a"), Bytes(Seven(true)));
        Assert.Equal(Unspaced("e8 07 13 07 00 01 03 0a"), Bytes(Seven(false)));
    }

    [Fact]
    public void ATransactionBegunWithItsFirstStatementIsSentAsTheProtocolWritesIt() =>
        Assert.Equal(Unspaced("e8 07 14 02 88 27 13 07 00 01 03 0a"), Bytes(new Request.BeginWith(TxnKind.Optimistic, 5000, Seven(false))));

    [Fact]
    public void ABatchIsSentAsTheProtocolWritesIt()
    {
        var batch = new Batch()
            .Add(Update.Table("t").Key([1]).Set("a", Col("a").Sub(1)))
            .Expect(1);
        var withSeven = new Request.Batch([.. batch.Items, new BatchItem(Seven(false), null)]);
        Assert.Equal(
            Unspaced($"e8 07 15 02 0b 01 74 00 01 00 01 01 01 01 03 02 01 01 01 03 02 00 {Zeros} 01 01 61 0e 01 02 00 01 61 01 03 02 00 01 01 13 07 00 01 03 0a 00"),
            Bytes(withSeven));
    }

    [Fact]
    public void AnExplainedStatementIsSentAsTheProtocolWritesIt()
    {
        Assert.Equal(Unspaced("e8 07 16 13 07 00 01 03 0a"), Bytes(new Request.Explain(Seven(false))));
        Assert.Equal(Unspaced($"e8 07 16 09 01 74 00 05 {Zeros}"), Bytes(new Request.Explain(new Request.Query(Query.Table("t").Whole().Spec))));
    }

    [Fact]
    public void AGrantIsSentAsTheProtocolWritesIt() =>
        Assert.Equal(
            Unspaced("e8 07 12 0f 06 72 65 61 64 65 72 01 06 6f 72 64 65 72 73 03"),
            Bytes(new Request.Admin(new AdminRequest.Grant("reader", "orders", Rights.Read | Rights.Insert))));

    [Fact]
    public void AShardedDatabaseIsMadeAsTheProtocolWritesIt() =>
        Assert.Equal(
            Unspaced("e8 07 12 18 04 73 68 6f 70 02 70 77 40 01"),
            Bytes(new Request.Admin(new AdminRequest.CreateSharded("shop", "pw", 64, true))));

    [Fact]
    public void ADatabaseIsMadeShardedWhereItIsAsTheProtocolWritesIt()
    {
        // Not sharded: its table accounts split by its column id, its table items a reference table.
        Assert.Equal(
            Unspaced("e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"),
            Bytes(new Request.Admin(new AdminRequest.Shard("shop", 4, [("accounts", ["id"]), ("items", [])]))));
        // Sharded already: no tables.
        Assert.Equal(
            Unspaced("e8 07 12 19 04 73 68 6f 70 08 00"),
            Bytes(new Request.Admin(new AdminRequest.Shard("shop", 8, []))));
    }

    [Fact]
    public void TheTablesOfAShardedDatabaseAreMadeAsTheProtocolWritesThem()
    {
        // Split by the first column of its primary key.
        TableDef orders = new TableDef("orders").Column(new ColumnDef("customer", ColumnType.Int)).Column(new ColumnDef("n", ColumnType.Int)).PrimaryKey(["customer", "n"]);
        Assert.Equal(
            Unspaced("e8 07 17 02 06 6f 72 64 65 72 73 02 08 63 75 73 74 6f 6d 65 72 02 00 00 00 01 6e 02 00 00 00 02 08 63 75 73 74 6f 6d 65 72 01 6e 00 00 00 00 01 00"),
            Bytes(new Request.Shard(new ShardRequest.CreateTable(orders.Spec, 1, false))));
        // A reference table, made unless it exists.
        TableDef items = new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]);
        Assert.Equal(
            Unspaced("e8 07 17 02 05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00 00 01"),
            Bytes(new Request.Shard(new ShardRequest.CreateTable(items.Spec, 0, true))));
    }

    // The errors of a sharded database are the last this client knows: the
    // number after them reads as Internal, as any it does not know.
    [Fact]
    public void ACodePastTheLastThisClientKnowsReadsAsInternal()
    {
        Assert.Equal(ErrorCode.WrongShard, DbException.CodeFromWire(25));
        Assert.Equal(ErrorCode.SeveralShards, DbException.CodeFromWire(26));
        Assert.Equal(ErrorCode.Internal, DbException.CodeFromWire(27));
    }

    [Fact]
    public void TheAnswerToExplainIsReadWithTheWayIn()
    {
        string answer = Unspaced(ExplainAnswer);
        Explained explained = Explained.Of(Codec.DecodeResponse(Describe.Unhex(answer)));
        Assert.Equal(new Explained(0, 50, 50, TimeSpan.FromMicroseconds(240), "\"t\" by the whole table"), explained);
    }

    // Every request this client added reads back as itself: the test's own
    // reader and the client's writer agree on each field.
    [Fact]
    public void EveryNewRequestReadsBackAsWritten()
    {
        Request[] requests =
        [
            Seven(true),
            new Request.BeginWith(TxnKind.Read, 0, new Request.Query(Query.Table("t").Whole().Filter(Col("a").Eq(Param(3))).Spec)),
            new Request.BeginWith(TxnKind.Exclusive, ulong.MaxValue, new Request.Batch([new BatchItem(Seven(false), 0)])),
            new Request.Explain(new Request.BeginWith(TxnKind.Optimistic, 1, Seven(true))),
            new Request.Admin(new AdminRequest.CreateRole("r", "pw", true)),
            new Request.Admin(new AdminRequest.DropRole("r", false)),
            new Request.Admin(new AdminRequest.SetRolePassword("r", "pw2")),
            new Request.Admin(new AdminRequest.Grant("r", null, Rights.All)),
            new Request.Admin(new AdminRequest.Revoke("r", "t", Rights.Write)),
            new Request.Admin(new AdminRequest.ListRoles()),
            new Request.Admin(new AdminRequest.Base(["a", "b"])),
            new Request.Admin(new AdminRequest.Archive("a", true)),
            new Request.Admin(new AdminRequest.Recover("a", Moment.Latest, "b", false, "pw")),
            new Request.Admin(new AdminRequest.Recover("a", new Moment.Time(-5), "a", true, "")),
            new Request.Admin(new AdminRequest.Recover("a", new Moment.Position(3, ulong.MaxValue), "c", false, "pw")),
            new Request.Admin(new AdminRequest.Hold("a")),
            new Request.Admin(new AdminRequest.Attach("a", true)),
            new Request.Admin(new AdminRequest.Detach("a")),
            new Request.Admin(new AdminRequest.CreateSharded("a", "pw", 1024, false)),
            new Request.Admin(new AdminRequest.Shard("a", 1024, [("t", ["a", "b"]), ("u", [])])),
            new Request.Admin(new AdminRequest.Shard("a", 2, [])),
            new Request.Shard(new ShardRequest.CreateTable(new TableDef("t").Column(new ColumnDef("a", ColumnType.Int)).PrimaryKey(["a"]).Spec, 1, false)),
            new Request.Shard(new ShardRequest.CreateTable(new TableDef("t").Column(new ColumnDef("a", ColumnType.Int)).PrimaryKey(["a"]).Spec, 0, true)),
        ];
        foreach (Request request in requests)
        {
            byte[] bytes = Codec.EncodeRequest(request, 1000);
            Request read = Describe.DecodeRequest(bytes, out ulong timeout);
            Assert.Equal(1000UL, timeout);
            Assert.Equal(Describe.Hex(bytes), Describe.Hex(Codec.EncodeRequest(read, 1000)));
        }
        // The moments, by their tags.
        Assert.EndsWith("14016100016200027064", Bytes(new Request.Admin(new AdminRequest.Recover("a", Moment.Latest, "b", false, "pd"))), StringComparison.Ordinal);
        Assert.Contains("01610109", Bytes(new Request.Admin(new AdminRequest.Recover("a", new Moment.Time(-5), "b", false, "pd"))), StringComparison.Ordinal);
        Assert.Contains("0161020304", Bytes(new Request.Admin(new AdminRequest.Recover("a", new Moment.Position(3, 4), "b", false, "pd"))), StringComparison.Ordinal);
        Assert.Equal(new Moment.Time(1_700_000_000_000_000), Moment.At(new Timestamp(1_700_000_000_000_000)));
    }

    [Fact]
    public void ParamsAreNumberedFromZeroAndNoFurtherThanTheWireCarries()
    {
        Assert.Equal(new ExprNode.Param(0), Param(0).Node);
        Assert.Equal(new ExprNode.Param(uint.MaxValue), Param(uint.MaxValue).Node);
        Assert.Throws<ArgumentOutOfRangeException>(() => Param(-1));
        Assert.Throws<ArgumentOutOfRangeException>(() => Param((long)uint.MaxValue + 1));
    }

    [Fact]
    public void APreparedStatementTurnsItsValuesIntoTheWiresWhenItIsRun()
    {
        var a = new Prepared(Query.Table("t").Key([Param(0)]));
        var b = new Prepared(Insert.Into("t").Set("a", Param(0)));
        Assert.NotEqual(a.Id, b.Id);
        Assert.NotEqual(a.Id, new Prepared(Query.Table("t").Key([Param(0)])).Id);
        var run = Assert.IsType<Request.Prepared>(a.Run([5]));
        Assert.Equal(a.Id, run.Id);
        Assert.Same(a.Statement, run.Statement);
        Assert.Equal([5L], run.Params);
        // A value the wire cannot carry is refused here, not by the server.
        Assert.Throws<ArgumentException>(() => a.Run([new object()]));
        Assert.Throws<ArgumentException>(() => new Batch().AddPrepared(a, [new object()]));
    }

    [Fact]
    public void ABatchSaysWhatEachStatementMustAffect()
    {
        Batch empty = new();
        Assert.Same(empty, empty.Expect(3));
        Assert.Empty(empty.Items);
        Assert.Throws<ArgumentOutOfRangeException>(() => empty.Expect(-1));
        Batch one = empty.Add(Delete.From("t").Key([1]));
        Batch two = one.Expect(1).Add(Query.Table("t").Planned());
        Assert.Equal([1UL, null], two.Items.Select(i => i.Expect));
        // Each method returned a new batch.
        Assert.Equal([(ulong?)null], one.Items.Select(i => i.Expect));
        Assert.Equal(2, two.Expect(0).Items.Count);
        Assert.Equal([1UL, 0UL], two.Expect(0).Items.Select(i => i.Expect));
        Assert.Throws<ArgumentOutOfRangeException>(() => two.Expect(-1));
    }

    [Fact]
    public void RightsAreReadFromTheirNamesAndWrittenBack()
    {
        Assert.Equal(Rights.Read, Rights.Parse("read"));
        Assert.Equal(Rights.Read | Rights.Insert, Rights.Parse("read, insert"));
        Assert.Equal(Rights.Insert | Rights.Update | Rights.Delete, Rights.Parse("write"));
        Assert.Equal(Rights.All, Rights.Parse("all"));
        Assert.Equal(["read", "schema"], Rights.Parse("schema,read").Names());
        Assert.Equal("read, schema", Rights.Parse("schema,read").ToString());
        Assert.Equal(ErrorCode.InvalidRequest, Assert.Throws<DbException>(() => Rights.Parse("drop")).Code);
        Assert.Equal(ErrorCode.InvalidRequest, Assert.Throws<DbException>(() => Rights.Parse("")).Code);
        Assert.True(Rights.All.Contains(Rights.Write) && !Rights.Write.Contains(Rights.Read));
        Assert.True(Rights.Write.Intersects(Rights.Update) && !Rights.Write.Intersects(Rights.Schema));
        Assert.Equal(Rights.Read | Rights.Schema, Rights.All.Without(Rights.Write));
        Assert.True(Rights.None.IsEmpty && !Rights.Read.IsEmpty);
    }

    [Fact]
    public void ABitThatIsNoRightIsRefused()
    {
        for (int bits = 0; bits <= 255; bits++)
        {
            bool ok = Record.Exception(() => Rights.FromBits(bits)) is null;
            Assert.True(ok == bits < 32, $"{bits}");
        }
        Assert.Equal(Rights.Read | Rights.Delete, Rights.FromBits(9));
    }
}
