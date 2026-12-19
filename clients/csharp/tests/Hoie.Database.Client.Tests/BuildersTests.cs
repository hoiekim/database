// The builders say what the Rust client's builders say.
//
// Each request here is written with this client's builders the way
// protocol/tests/vectors.rs writes it with the Rust ones, and must come
// out as the same bytes: so Query.Table(..).Planned().Filter(..).Filter(..),
// KeyRange.Within, Returning and the rest mean the same in both.

using System;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using Hoie.Database.Client.Ast;
using Xunit;
using static Hoie.Database.Client.Expr;

namespace Hoie.Database.Client.Tests;

public class BuildersTests
{
    private static void Same(string name, Request request)
    {
        var vector = Describe.Vector($"request.{name}");
        ulong timeout = ulong.Parse((string)vector["timeout_ms"]!, CultureInfo.InvariantCulture);
        Assert.True((string)vector["hex"]! == Describe.Hex(Codec.EncodeRequest(request, timeout)), name);
    }

    private static void SameQuery(string name, Query q) => Same($"query.{name}", new Request.Query(q.Spec));

    private static readonly Guid One = new(Enumerable.Repeat((byte)1, 16).ToArray());

    private static Query SampleQuery() =>
        Query.Table("mails")
            .Alias("m")
            .Index("mails_user_date", KeyRange.Within([One], Bound.Unbounded, Bound.Excluded([5])))
            .Reverse()
            .Join(Query.Table("map").Alias("x").Key([Col("m.user_id"), "INBOX", Col("m.mail_id")]))
            .LeftJoin(Query.Table("users").Alias("u").Key([Col("m.user_id")]).Limit(1))
            .Each("address", Col("to").JsonPluck("address"))
            .Filter(Col("expunged").Eq(false).And(Col("subject").Ilike("%hi%")).And(Col("cc").IsNull().Not()))
            .Filter(Any([Col("a").InList(new object[] { 1, 2 }), Exists(Query.Table("t").Key([Col("m.id")]))]))
            .GroupBy([Col("user_id")])
            .Having(Count().Gt(1))
            .OrderBy(Col("date").Desc().NullsLast())
            .OrderBy(Max(Col("date")).Filter(Col("read").Eq(false)))
            .Offset(3)
            .Limit(10)
            .Select("n", Count().Distinct())
            .Select("score", When(Col("x").Gt(1), Col("x").Mul(2).Add(1), Null).Cast(ColumnType.Float))
            .Select("j", Col("doc").JsonText(["a", 0]))
            .Select("s", Scalar(Query.Table("t").Planned().Select("m", Max(Col("v")))))
            .Distinct()
            .WithTotal();

    private static TableDef SampleTable() =>
        new TableDef("users")
            .Column(new ColumnDef("id", ColumnType.Uuid).DefaultRandomUuid())
            .Column(new ColumnDef("email", ColumnType.Text).Nullable())
            .Column(new ColumnDef("n", ColumnType.Int).AutoIncrement())
            .Column(new ColumnDef("amount", ColumnType.DecimalOf(15, 2)).Default(0))
            .Column(new ColumnDef("ratio", ColumnType.Decimal).Nullable())
            .Column(new ColumnDef("tags", ColumnType.List(ColumnType.Text)).Default(Array.Empty<object>()))
            .Column(new ColumnDef("grid", ColumnType.List(ColumnType.List(ColumnType.Int))).Nullable())
            .Column(new ColumnDef("at", ColumnType.Timestamp).DefaultNow())
            .Column(new ColumnDef("day", ColumnType.Date).Nullable())
            .Column(new ColumnDef("flag", ColumnType.Bool).Default(false))
            .Column(new ColumnDef("score", ColumnType.Float).Default(1.5))
            .Column(new ColumnDef("blob", ColumnType.Bytes).Nullable())
            .Column(new ColumnDef("doc", ColumnType.Json).Nullable())
            .Column(new ColumnDef("account", ColumnType.Uuid).Nullable())
            .Column(new ColumnDef("body", ColumnType.Text).Nullable().KeepStart(256))
            .Column(new ColumnDef("note", ColumnType.Bytes).KeepStart(1024).Default(Array.Empty<byte>()))
            .PrimaryKey(["id"])
            .Unique("users_n", ["n"])
            .Index(new IndexDef("users_email").OnExpr(Col("email").Lower()).Unique().Filter(Col("email").IsNotNull()))
            .Index(new IndexDef("users_tags").On(["id"]).OnEach(Col("tags")).OnDesc("at"))
            .Index(new IndexDef("users_text").On(["id"]).FullText(TextConfig.English, [(Col("email"), 1.0), (Col("doc").JsonText(["bio"]), 0.4)]))
            .Index(new IndexDef("users_words").FullText(TextConfig.Simple, [(Col("email"), 1.0)]))
            .Index(new IndexDef("users_totals").Summary([], [("count", Count())]))
            .Index(
                new IndexDef("users_by_tag")
                    .On(["account"])
                    .OnEach(Col("tags"))
                    .Filter(Col("flag").Eq(false))
                    .Summary(
                        ["account", "tag"],
                        [
                            ("count", Count().Filter(Col("email").IsNotNull())),
                            ("amount", Sum(Col("amount"))),
                            ("first", Min(Col("n"))),
                            ("last", Max(Col("at"))),
                        ]))
            .ForeignKey(["id"], "accounts", OnDelete.Cascade)
            .ForeignKey(["account"], "accounts", OnDelete.SetNull)
            .ForeignKeyTo(["email"], "addresses", ["address"], OnDelete.Restrict)
            .Check("positive", Col("n").Ge(0))
            .Volatile();

    [Fact]
    public void Queries()
    {
        SameQuery("table", Query.Table("mails").Planned());
        SameQuery("key", Query.Table("mails").Key([7]));
        SameQuery("keys", Query.Table("mails").Keys([[1, "a"], [2, "b"]]));
        SameQuery("range", Query.Table("mails").Range(KeyRange.Of(Bound.Excluded([10]), Bound.Unbounded)).Limit(50));
        SameQuery("index", Query.Table("mails").Index("mails_user_date", KeyRange.Eq([One])).Limit(50));
        SameQuery(
            "index_ranges",
            Query.Table("mails").IndexRanges(
                "mails_user_date",
                [KeyRange.Eq([1]), KeyRange.Is([null]), KeyRange.All(), KeyRange.Of(Bound.Included([1, 2]), Bound.Excluded([3])).Nulls()]));
        SameQuery("sample", SampleQuery());
        SameQuery("row", Query.Row().Select("taken", Exists(Query.Table("t").Key([1]))).Select("at", Now()));
        SameQuery("columns", Query.Table("mails").Alias("m").Planned().Columns(["m.subject", "date"]));
        SameQuery("ancestors", Query.Table("pages").Ancestors([[9]], "parent_id"));
        SameQuery(
            "descendants",
            Query.Table("pages")
                .Descendants([[1], [2]], "parent_id", "pages_parent")
                .Prune(Col("deleted_at").IsNull())
                .StopAt(Col("id").Eq(9))
                .MaxDepth(5)
                .Select("d", Depth()));
        SameQuery("search", Query.Table("mails").Search("mails_search", [1], "hello world").MatchPrefix().OrderBy(Rank().Desc()));
        SameQuery(
            "order",
            Query.Table("t").Planned().OrderBy(Col("a")).OrderBy(Col("b").Desc()).OrderBy(Col("c").Asc().NullsFirst()).OrderBy(Col("d").Desc().NullsLast()));
    }

    [Fact]
    public void EveryExpression()
    {
        SameQuery(
            "every_expression",
            Query.Table("t").Planned()
                .Select("value", Val("x"))
                .Select("column", Col("a"))
                .Select("qualified", Col("t.a"))
                .Select("excluded", Excluded("a"))
                .Select("old", Old("a"))
                .Select("depth", Depth())
                .Select("rank", Rank())
                .Select("not", Col("a").Not())
                .Select("and", All([]))
                .Select("or", Any([Col("a"), Col("b"), Col("c")]))
                .Select("is_null", Col("a").IsNull())
                .Select("is_not_null", Col("a").IsNotNull())
                .Select("in", Col("a").InList(new[] { "x", "y" }))
                .Select("not_in", Col("a").NotInList(ListOf(Query.Table("u").Planned().Columns(["a"]))))
                .Select("like", Col("a").Like("a\\%%"))
                .Select("not_like", Col("a").NotLike("_"))
                .Select("ilike", Col("a").Ilike("%A%"))
                .Select("neg", Col("a").Neg())
                .Select("case", Cases([(Col("a").Gt(1), "many"), (Col("a").Eq(1), "one")]))
                .Select("when", When(Col("a").IsNull(), 0, Col("a")))
                .Select("cast", Col("a").Cast(ColumnType.DecimalOf(15, 2)))
                .Select("try_cast", Col("a").TryCast(ColumnType.List(ColumnType.Uuid)))
                .Select("list", List([Col("a"), 1]).Lt(List([2, 3])))
                .Select("count", Count())
                .Select("count_distinct", Count().Distinct().Filter(Col("a").Gt(0)))
                .Select("scalar", Scalar(Query.Table("u").Key([Col("t.a")]).Columns(["b"])))
                .Select("exists", Exists(Query.Table("u").Key([Col("t.a")])))
                .Select("between", Col("a").Between(1, 9))
                .Select("span", Now().Sub(Minutes(5))));
    }

    [Fact]
    public void EveryFunctionAndOperator()
    {
        var every = Query.Row();
        foreach (Func func in Enum.GetValues<Func>())
        {
            every = every.Select(Describe.Snake(func.ToString()), Call(func, [Col("a")]));
        }
        SameQuery("every_function", every);
        every = Query.Table("t").Planned();
        ExprNode a = Col("a").Node;
        foreach (CmpOp op in Enum.GetValues<CmpOp>())
        {
            every = every.Select(Describe.Snake(op.ToString()), new Expr(new ExprNode.Cmp(op, a, Val(1).Node)));
        }
        foreach (ArithOp op in Enum.GetValues<ArithOp>())
        {
            every = every.Select(Describe.Snake(op.ToString()), new Expr(new ExprNode.Arith(op, a, Val(2).Node)));
        }
        foreach (AggFunc func in Enum.GetValues<AggFunc>())
        {
            every = every.Select(Describe.Snake(func.ToString()), new Expr(new ExprNode.Agg(func, a, null, false)));
        }
        SameQuery("every_operator", every);
    }

    [Fact]
    public void TheSmallHelpers()
    {
        Assert.Equal(new ExprNode.Constant(1_500_000L), Seconds(1.5).Node);
        Assert.Equal(new ExprNode.Constant(-1L), Seconds(-0.0000005).Node);
        Assert.Equal(new ExprNode.Constant(86_400_000_000L), Days(1).Node);
        Assert.Equal("50\\%\\_\\\\", LikeEscape("50%_\\"));
        // A builder or a statement is not a value.
        Assert.Throws<ArgumentException>(() => Col("a").Eq(Query.Table("t").Planned()));
        Assert.Throws<ArgumentException>(() => Val(Col("a")));
        Assert.Throws<ArgumentException>(() => Query.Table("t").Key([KeyRange.All()]));
        // A path is a list of steps. A bare string would be a list of its
        // letters, and the compiler refuses one where a list is asked for:
        // string is not an IEnumerable<object?>.
        Assert.False(typeof(IEnumerable<object?>).IsAssignableFrom(typeof(string)));
        Assert.False(typeof(IEnumerable<IEnumerable<object?>>).IsAssignableFrom(typeof(IEnumerable<string>)));
        var path = Col("d").Json(["device"]).Node;
        Assert.Equal(new ExprNode.Call(Func.JsonGet, [Col("d").Node, Val("device").Node]), path, new NodeComparer());
    }

    [Fact]
    public void ANumberPastItsFieldsWidthIsRefusedNotWrapped()
    {
        static byte[] Encode(Query q) => Codec.EncodeRequest(new Request.Query(q.Spec));
        // A span beyond a signed 64-bit count of microseconds.
        Assert.Throws<ArgumentOutOfRangeException>(() => Seconds(1e13));
        Assert.Throws<ArgumentOutOfRangeException>(() => Days(1.1e8));
        Assert.Throws<ArgumentOutOfRangeException>(() => Seconds(double.NaN));
        Assert.Throws<ArgumentOutOfRangeException>(() => Minutes(double.NegativeInfinity));
        Assert.Equal(new ExprNode.Constant(9_200_000_000_000_000_000L), Seconds(9.2e12).Node);
        var walk = Query.Table("t").Ancestors([[1]], "parent");
        Assert.Throws<ArgumentOutOfRangeException>(() => walk.MaxDepth(-1));
        Assert.Throws<ArgumentOutOfRangeException>(() => walk.MaxDepth(1L << 32));
        Encode(walk.MaxDepth(uint.MaxValue));
        Assert.Throws<ArgumentOutOfRangeException>(() => ColumnType.DecimalOf(300, 2));
        Assert.Throws<ArgumentOutOfRangeException>(() => ColumnType.DecimalOf(15, -1));
        Assert.Throws<ArgumentOutOfRangeException>(() => Query.Table("t").Planned().Limit(-1));
        Assert.Throws<ArgumentOutOfRangeException>(() => Query.Table("t").Planned().Offset(-1));
        // The same for values handed over as plain data, in a node built by hand.
        Assert.ThrowsAny<ArgumentException>(() => Encode(Query.Table("t").Planned().Filter(new Expr(new ExprNode.Constant(ulong.MaxValue)))));
        Assert.ThrowsAny<ArgumentException>(() => Encode(Query.Table("t").Planned().Filter(new Expr(new ExprNode.Constant(System.Numerics.BigInteger.Pow(2, 63))))));
        Assert.ThrowsAny<ArgumentException>(() => new DbDecimal(Int128.MinValue, 0));
        Assert.ThrowsAny<ArgumentException>(() => new DbDecimal(1, 31));
        Assert.ThrowsAny<ArgumentException>(() => Encode(Query.Table("t").Planned().Filter(new Expr(new ExprNode.Call((Func)999, [])))));
    }

    [Fact]
    public void Writes()
    {
        Same(
            "insert.upsert",
            new Request.Insert(
                Insert.Into("t")
                    .Columns(["a", "b"])
                    .Values([1, Now().Add(Seconds(5))])
                    .Values([2, null])
                    .OnConflictUpdate(Names.Primary)
                    .Update("b", Excluded("b"))
                    .UpdateExcluded(["a"])
                    .UpdateWhere(Col("b").Lt(Excluded("b")))
                    .Returning(["a"])
                    .ReturningExpr("old_b", Old("b")).Spec));
        Same("insert.set", new Request.Insert(Insert.Into("users").Set("username", "ann").Set("age", 30).Returning(["id", "created"]).Spec));
        Same("insert.from_query", new Request.Insert(Insert.Into("t").Columns(["a"]).FromQuery(Query.Table("s").Planned().Columns(["a"])).OnConflictDoNothing().Spec));
        Same("insert.do_nothing_on", new Request.Insert(Insert.Into("t").Set("a", 1).OnConflictDoNothingOn("t_a").ReturningAll().Spec));
        Same("insert.empty", new Request.Insert(Insert.Into("t").Spec));
        Same("update.rows", new Request.Update(Update.Rows(SampleQuery()).Set("hits", Col("hits").Add(1)).Returning(["hits"]).ReturningExpr("was", Old("hits")).Spec));
        Same(
            "update.key",
            new Request.Update(
                Update.Table("auth_codes").Key([new byte[] { 1, 2, 3 }]).Filter(Col("used_at").IsNull()).Set("used_at", Now()).Returning(["m.client_id"]).Spec));
        Same("delete.index", new Request.Delete(Delete.From("t").Index("t_a", KeyRange.Eq([1])).Filter(Col("b").Lt(Now())).Returning(["a"]).Spec));
        Same("delete.key", new Request.Delete(Delete.From("access").Key(["u", "svc"]).ReturningAll().Spec));
    }

    [Fact]
    public void ABuilderIsNotChangedByWhatIsBuiltFromIt()
    {
        var b = Query.Table("t").Planned().Filter(Col("a").Eq(1));
        var narrowed = b.Filter(Col("b").Eq(2)).Limit(1);
        Assert.Null(b.Spec.Limit);
        Assert.IsType<ExprNode.Cmp>(b.Spec.Filter);
        Assert.IsType<ExprNode.And>(narrowed.Spec.Filter);
        var insert = Insert.Into("t").Set("a", 1);
        insert.Set("b", 2);
        Assert.Equal(["a"], insert.Spec.Columns);
    }

    [Fact]
    public void Schema()
    {
        Same("ddl.create_table", new Request.Schema(new Ddl.CreateTable(SampleTable().Spec, true)));
        Same(
            "ddl.create_table.small",
            new Request.Schema(new Ddl.CreateTable(new TableDef("t").Column(new ColumnDef("a", ColumnType.Int)).PrimaryKey(["a"]).Spec, false)));
        Same("ddl.add_column", new Request.Schema(new Ddl.AddColumn("t", new ColumnDef("c", ColumnType.Json).Nullable().Spec, true)));
        Same("ddl.create_index", new Request.Schema(new Ddl.CreateIndex("t", new IndexDef("i").On(["a"]).Spec, false)));
        Same("ddl.create_index.summary", new Request.Schema(new Ddl.CreateIndex("orders", Summary.OrdersByTag().Spec, true)));
        Same("ddl.add_column.keep_start", new Request.Schema(new Ddl.AddColumn("t", new ColumnDef("body", ColumnType.Text).Nullable().KeepStart(200).Spec, false)));
    }

    // Records compare their lists by reference: two nodes are the same
    // here when they encode to the same bytes.
    private sealed class NodeComparer : IEqualityComparer<ExprNode>
    {
        public bool Equals(ExprNode? x, ExprNode? y) => x is not null && y is not null && Bytes(x).SequenceEqual(Bytes(y));

        public int GetHashCode(ExprNode obj) => 0;

        private static byte[] Bytes(ExprNode node)
        {
            var w = new Writer();
            Codec.PutExpr(w, node);
            return w.ToArray();
        }
    }
}
