// What a request costs, and how to send fewer of them, against a real
// server, as server/tests/requests.rs proves it of the Rust client:
// statements the server keeps (R-X11), a transaction sent whole as a
// batch (R-X12), a transaction that begins with its first statement, a
// client that goes straight to the write lock where conflicts are the
// rule, what a query read (explain), roles, and a Unix domain socket.

using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text.RegularExpressions;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;
using Xunit;
using static Hoie.Database.Client.Expr;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

[Collection("server")]
public sealed class RequestsTests : IClassFixture<ServerFixture>
{
    private readonly ServerFixture _fixture;

    public RequestsTests(ServerFixture fixture) => _fixture = fixture;

    private Server Server => _fixture.Server;

    private static string NewName() => $"t_{Convert.ToHexString(System.Security.Cryptography.RandomNumberGenerator.GetBytes(6)).ToLowerInvariant()}";

    /// <summary>A database of its own for each test, and a client on it.</summary>
    private async Task<(string Name, DbClient Db)> FreshAsync(Func<Config, Config>? settings = null)
    {
        ServerFixture.NeedAny();
        string name = NewName();
        return (name, _fixture.Keep(await Server.ClientAsync(name, settings)));
    }

    private async Task<DbClient> AnotherAsync(string name, Func<Config, Config>? settings = null) => _fixture.Keep(await Server.ClientAsync(name, settings));

    /// <summary>A client that keeps to one connection, so that what one request leaves on the connection the next one meets.</summary>
    private static Config OneConnection(Config config) => config with { PoolSize = 1 };

    private static async Task AccountsAsync(Db db, int n, long balance)
    {
        await db.CreateTableAsync(new TableDef("accounts").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("balance", ColumnType.Int)).PrimaryKey(["id"]).Check("not_negative", Col("balance").Ge(0)));
        await db.CreateTableAsync(new TableDef("ledger").Column(new ColumnDef("id", ColumnType.Int).AutoIncrement()).Column(new ColumnDef("from_id", ColumnType.Int)).Column(new ColumnDef("to_id", ColumnType.Int)).Column(new ColumnDef("amount", ColumnType.Int)).PrimaryKey(["id"]));
        Insert insert = Insert.Into("accounts").Columns(["id", "balance"]);
        for (int id = 0; id < n; id++)
        {
            insert = insert.Values([id, balance]);
        }
        await db.InsertAsync(insert);
    }

    private static async Task<long> BalanceAsync(Db db, long id) => (await db.GetAsync("accounts", [id]))!.Get<long>("balance");

    private static async Task<long> TotalAsync(Db db) => (await db.QueryOneAsync(Query.Table("accounts").Planned().Select("total", Sum(Col("balance"))))).Get<long>("total");

    /// <summary>A number from the server's counters: the <paramref name="nth"/> on the line that starts with <paramref name="label"/>.</summary>
    private static async Task<long> StatAsync(DbClient db, string label, int nth)
    {
        string stats = await db.Admin.StatsAsync();
        string line = stats.Split('\n').FirstOrDefault(l => l.StartsWith(label, StringComparison.Ordinal)) ?? throw new InvalidOperationException($"no line {label} in {stats}");
        return long.Parse(Regex.Matches(line, "[0-9]+")[nth].Value, CultureInfo.InvariantCulture);
    }

    /// <summary>Requests the server has received.</summary>
    private static Task<long> RequestsAsync(DbClient db) => StatAsync(db, "requests:", 0);

    /// <summary>Commits of optimistic transactions that ended in conflict.</summary>
    private static Task<long> ConflictsAsync(DbClient db) => StatAsync(db, "optimistic transactions:", 2);

    private static Task<DbException> CodeAsync(ErrorCode expected, Func<Task> attempt) => Check.CodeAsync(expected, attempt);

    // ------------------------------------------------------------ prepared

    // R-X11
    [Fact]
    public async Task APreparedStatementRunsAgainWithOtherValues()
    {
        var (_, db) = await FreshAsync();
        await AccountsAsync(db, 5, 100);
        var byId = new Prepared(Query.Table("accounts").Key([Param(0)]).Columns(["balance"]));
        for (int id = 0; id < 5; id++)
        {
            Assert.Equal(100L, (await db.ExecuteAsync(byId, [id])).One()["balance"]);
        }
        Assert.Empty(await db.ExecuteAsync(byId, [99]));

        // Every kind of statement, with values in keys, filters, assignments
        // and inserted rows.
        var add = new Prepared(Insert.Into("accounts").Columns(["id", "balance"]).Values([Param(0), Param(1)]).Returning(["id", "balance"]));
        Row row = (await db.ExecuteAsync(add, [7, 70])).One();
        Assert.Equal((7L, 70L), (row.Get<long>("id"), row.Get<long>("balance")));
        var credit = new Prepared(Update.Table("accounts").Key([Param(0)]).Filter(Col("balance").Lt(Param(2))).Set("balance", Col("balance").Add(Param(1))).Returning(["balance"]));
        Assert.Equal(75L, (await db.ExecuteAsync(credit, [7, 5, 1000])).One()["balance"]);
        Assert.Equal(0, (await db.ExecuteAsync(credit, [7, 5, 10])).Affected);
        var remove = new Prepared(Delete.From("accounts").Key([Param(0)]));
        Assert.Equal(1, (await db.ExecuteAsync(remove, [7])).Affected);
        Assert.Equal(0, (await db.ExecuteAsync(remove, [7])).Affected);

        // A value of the wrong kind is the error it would be if written into
        // the statement, and a constraint is named as usual.
        await CodeAsync(ErrorCode.TypeMismatch, () => db.ExecuteAsync(byId, ["seven"]));
        await CodeAsync(ErrorCode.UniqueViolation, () => db.ExecuteAsync(add, [1, 1]));
        Assert.Equal("not_negative", (await CodeAsync(ErrorCode.CheckViolation, () => db.ExecuteAsync(add, [8, -1]))).Constraint);

        // Too few values is said so; a value nothing reads is ignored.
        await CodeAsync(ErrorCode.InvalidRequest, () => db.ExecuteAsync(credit, [1, 1]));
        Assert.Single(await db.ExecuteAsync(byId, [1, 2, 3]));
        // A statement sent as it is has no values to read.
        await CodeAsync(ErrorCode.InvalidRequest, () => db.QueryAsync(Query.Table("accounts").Key([Param(0)])));
        // Nor has a definition.
        await CodeAsync(ErrorCode.InvalidRequest, () => db.CreateTableAsync(new TableDef("t").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]).Check("known", Col("id").Lt(Param(0)))));
        await db.Admin.CheckAsync();
    }

    // R-X11
    [Fact]
    public async Task APreparedStatementIsSentOnceToEachConnection()
    {
        var (name, db) = await FreshAsync(OneConnection);
        await AccountsAsync(db, 3, 100);
        var byId = new Prepared(Query.Table("accounts").Key([Param(0)]).Columns(["balance"]));
        Assert.Single(await db.ExecuteAsync(byId, [1]));
        // From here on its number is enough. Asked for by a number the
        // connection was never sent, the server says so.
        await CodeAsync(ErrorCode.NotPrepared, () => db.CallAsync(new Request.Prepared(ulong.MaxValue, null, [1L])));
        Assert.Equal(100L, (await db.ExecuteAsync(byId, [2])).One()["balance"]);

        // A new connection is sent the statement again, without being asked.
        db.Close();
        Assert.Single(await db.ExecuteAsync(byId, [0]));
        // So is another client's.
        DbClient other = await AnotherAsync(name);
        Assert.Single(await other.ExecuteAsync(byId, [0]));

        // A connection keeps 256. Past that the ones used longest ago make
        // way: the client, which took them for kept, is told so and sends
        // them again whole. Nothing the caller sees.
        Prepared[] many = Enumerable.Range(0, 300).Select(n => new Prepared(Query.Table("accounts").Key([Param(0)]).Select("n", Val(n)))).ToArray();
        for (int round = 0; round < 2; round++)
        {
            for (int n = 0; n < many.Length; n++)
            {
                Assert.Equal((long)n, (await db.ExecuteAsync(many[n], [1])).One()["n"]);
            }
            Assert.Single(await db.ExecuteAsync(byId, [1]));
        }

        // What cannot be kept is refused, and nothing is kept in its place.
        await CodeAsync(ErrorCode.InvalidRequest, () => db.CallAsync(new Request.Prepared(1UL << 40, new Request.Describe(), [])));
        if (Server.Embedded)
        {
            // In the application's process a prepared query is run where it
            // is asked, and kept by no connection: no size is too large.
            return;
        }
        var huge = new Prepared(Query.Table("accounts").Planned().Filter(Col("id").InList(Enumerable.Range(0, 200_000).Select(i => (object?)(long)i).ToArray())));
        await CodeAsync(ErrorCode.InvalidRequest, () => db.ExecuteAsync(huge, []));
        Assert.Single(await db.ExecuteAsync(byId, [1]));
        await CodeAsync(ErrorCode.InvalidRequest, () => db.ExecuteAsync(huge, []));
    }

    // R-X11
    [Fact]
    public async Task PreparedStatementsRunInEveryKindOfTransaction()
    {
        var (_, db) = await FreshAsync();
        await AccountsAsync(db, 4, 100);
        var read = new Prepared(Query.Table("accounts").Key([Param(0)]).Columns(["balance"]));
        var add = new Prepared(Update.Table("accounts").Key([Param(0)]).Set("balance", Col("balance").Add(Param(1))));
        var log = new Prepared(Insert.Into("ledger").Columns(["from_id", "to_id", "amount"]).Values([Param(0), Param(1), Param(2)]).Returning(["id"]));

        // The first statement of a transaction, and later ones.
        async Task Work(Transaction tx)
        {
            long before = (await tx.ExecuteAsync(read, [0])).One().Get<long>("balance");
            await tx.ExecuteAsync(add, [0, -10]);
            await tx.ExecuteAsync(add, [1, 10]);
            await tx.ExecuteAsync(log, [0, 1, 10]);
            Assert.Equal(before - 10, (await tx.ExecuteAsync(read, [0])).One().Get<long>("balance"));
        }
        await db.TransactionAsync(Work);
        await db.ExclusiveAsync(Work);
        Assert.Equal((80L, 120L), (await BalanceAsync(db, 0), await BalanceAsync(db, 1)));
        Assert.Equal(120L, await db.ReadAsync(async tx => (await tx.ExecuteAsync(read, [1])).One().Get<long>("balance")));

        // A transaction that ran beside another writer is run again by the
        // server with the values each statement had, and what it drew: the
        // ledger's number it was told is the number stored.
        Transaction t = await db.BeginOptimisticAsync();
        await t.ExecuteAsync(add, [2, -1]);
        long told = (await t.ExecuteAsync(log, [2, 3, 1])).One().Get<long>("id");
        await db.ExecuteAsync(add, [3, 1000]);
        await t.ExecuteAsync(add, [3, 1]);
        await t.CommitAsync();
        Assert.Equal((99L, 1101L), (await BalanceAsync(db, 2), await BalanceAsync(db, 3)));
        Assert.Equal(told, (await db.QueryOneAsync(Query.Table("ledger").Planned().Filter(Col("from_id").Eq(2)))).Get<long>("id"));

        // And one that read what the other changed conflicts, as ever.
        t = await db.BeginOptimisticAsync();
        long seen = (await t.ExecuteAsync(read, [3])).One().Get<long>("balance");
        await db.ExecuteAsync(add, [3, 1]);
        await t.ExecuteAsync(add, [2, seen]);
        await CodeAsync(ErrorCode.Conflict, () => t.CommitAsync());
        Assert.Equal(99L, await BalanceAsync(db, 2));
        await db.Admin.CheckAsync();
    }

    // R-X11
    [Fact]
    public async Task AStatementTheServerLetGoIsSentAgainAsATransactionBegins()
    {
        var (_, db) = await FreshAsync(OneConnection);
        await AccountsAsync(db, 2, 100);
        var credit = new Prepared(Update.Table("accounts").Key([Param(0)]).Set("balance", Col("balance").Add(Param(1))));
        await db.ExecuteAsync(credit, [0, 1]);
        // Enough other statements that the connection lets that one go.
        for (int n = 0; n < 300; n++)
        {
            await db.ExecuteAsync(new Prepared(Query.Table("accounts").Key([Param(0)]).Select("n", Val(n))), [0]);
        }
        foreach (bool exclusive in new[] { false, true })
        {
            async Task Work(Transaction tx)
            {
                await tx.ExecuteAsync(credit, [0, 1]);
                await tx.ExecuteAsync(credit, [1, 1]);
            }
            await (exclusive ? db.ExclusiveAsync(Work) : db.TransactionAsync(Work));
            for (int n = 0; n < 300 && !exclusive; n++)
            {
                await db.ExecuteAsync(new Prepared(Query.Table("accounts").Key([Param(0)]).Select("n", Val(n))), [0]);
            }
        }
        Assert.Equal((103L, 102L), (await BalanceAsync(db, 0), await BalanceAsync(db, 1)));
        // Nothing was left open by the request that was refused and sent again.
        await (await db.BeginAsync()).CommitAsync();
    }

    // ---------------------------------------------------------------- batch

    private static Batch Transfer(long from, long to, long amount) =>
        new Batch()
            .Add(Update.Table("accounts").Key([from]).Filter(Col("balance").Ge(amount)).Set("balance", Col("balance").Sub(amount)))
            .Expect(1)
            .Add(Update.Table("accounts").Key([to]).Set("balance", Col("balance").Add(amount)))
            .Expect(1)
            .Add(Insert.Into("ledger").Set("from_id", from).Set("to_id", to).Set("amount", amount).Returning(["id"]));

    // R-X12
    [Fact]
    public async Task ABatchIsOneTransactionInOneRequest()
    {
        ServerFixture.NeedServer();
        var (_, db) = await FreshAsync(OneConnection);
        await AccountsAsync(db, 3, 100);
        long before = await RequestsAsync(db);
        IReadOnlyList<Rows> answers = await db.BatchAsync(Transfer(0, 1, 30));
        // One request for the three statements (and one to ask how many).
        Assert.Equal(before + 2, await RequestsAsync(db));
        Assert.Equal([1, 1, 1], answers.Select(a => a.Affected));
        Assert.Equal(1L, answers[2].One()["id"]);
        Assert.Equal((70L, 130L), (await BalanceAsync(db, 0), await BalanceAsync(db, 1)));

        // A statement that does not affect the rows it must ends the batch,
        // and what ran before it is undone.
        await CodeAsync(ErrorCode.Unmet, () => db.BatchAsync(Transfer(0, 1, 500)));
        var unmet = await CodeAsync(ErrorCode.Unmet, () => db.BatchAsync(Transfer(1, 99, 10)));
        Assert.Contains("statement 2", unmet.Message, StringComparison.Ordinal);
        Assert.Equal((70L, 130L), (await BalanceAsync(db, 0), await BalanceAsync(db, 1)));

        // So does one that fails, with the error it would give alone.
        await CodeAsync(ErrorCode.UniqueViolation, () => db.BatchAsync(new Batch().Add(Update.Table("accounts").Key([0]).Set("balance", 0)).Add(Insert.Into("accounts").Set("id", 1).Set("balance", 5)).Add(Update.Table("accounts").Key([2]).Set("balance", 0))));
        var check = await CodeAsync(ErrorCode.CheckViolation, () => db.BatchAsync(new Batch().Add(Update.Table("accounts").Key([2]).Set("balance", 1)).Add(Update.Table("accounts").Key([0]).Set("balance", Col("balance").Sub(1000)))));
        Assert.Equal("not_negative", check.Constraint);
        Assert.Equal((70L, 100L), (await BalanceAsync(db, 0), await BalanceAsync(db, 2)));
        Assert.Single(await db.QueryAsync(Query.Table("ledger").Planned()));

        // Statements see what those before them did; results come in order.
        answers = await db.BatchAsync(
            new Batch()
                .Add(Insert.Into("accounts").Set("id", 10).Set("balance", 1))
                .Add(Query.Table("accounts").Key([10]).Columns(["balance"]))
                .Expect(1)
                .Add(Delete.From("accounts").Key([10]).Returning(["id"]))
                .Add(Query.Table("accounts").Key([10])));
        Assert.Equal(1L, answers[1].One()["balance"]);
        Assert.Equal((1, 0), (answers[2].Count, answers[3].Count));

        // Prepared statements in a batch: sent the first time, named after.
        var credit = new Prepared(Update.Table("accounts").Key([Param(0)]).Set("balance", Col("balance").Add(Param(1))));
        for (int n = 0; n < 3; n++)
        {
            Assert.Equal(2, (await db.BatchAsync(new Batch().AddPrepared(credit, [0, 1]).Expect(1).AddPrepared(credit, [1, -1]).Expect(1))).Count);
        }
        Assert.Equal((73L, 127L), (await BalanceAsync(db, 0), await BalanceAsync(db, 1)));

        // No statements, no request.
        before = await RequestsAsync(db);
        Assert.Empty(await db.BatchAsync(new Batch()));
        Assert.Equal(before + 1, await RequestsAsync(db));
        Assert.Equal(300L, await TotalAsync(db));
        await db.Admin.CheckAsync();
    }

    // R-X12: results of several megabytes each come whole, in order.
    [Fact]
    public async Task ABatchOfQueriesReadsOneMomentAndLargeResultsComeWhole()
    {
        var (_, db) = await FreshAsync();
        await db.CreateTableAsync(new TableDef("notes").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("body", ColumnType.Text)).PrimaryKey(["id"]));
        string body = new('x', 100_000);
        for (int chunk = 0; chunk < 4; chunk++)
        {
            Insert insert = Insert.Into("notes").Columns(["id", "body"]);
            for (int id = chunk * 25; id < (chunk + 1) * 25; id++)
            {
                insert = insert.Values([id, body]);
            }
            await db.InsertAsync(insert);
        }
        IReadOnlyList<Rows> answers = await db.BatchAsync(new Batch().Add(Query.Table("notes").Planned()).Add(Query.Table("notes").Planned().Select("n", Count())).Expect(1).Add(Query.Table("notes").Planned().Reverse().Limit(60)));
        Assert.Equal((100, 60), (answers[0].Count, answers[2].Count));
        Assert.Equal(100L, answers[1].One()["n"]);
        Assert.Equal(99L, answers[2].First()["id"]);
        Assert.All(answers[0], row => Assert.Equal(100_000, row.Get<string>("body").Length));
        answers = await db.BatchAsync(new Batch().Add(Query.Table("notes").Planned()).Add(Delete.From("notes").Key([0])).Add(Query.Table("notes").Planned()));
        Assert.Equal((100, 1, 99), (answers[0].Count, answers[1].Affected, answers[2].Count));
    }

    // ------------------------------------------------- begin with a statement

    [Fact]
    public async Task ATransactionBeginsWithItsFirstStatement()
    {
        ServerFixture.NeedServer();
        var (name, db) = await FreshAsync(OneConnection);
        await AccountsAsync(db, 3, 100);
        // Two statements are three requests: the first brings the begin.
        long before = await RequestsAsync(db);
        await db.TransactionAsync(async tx =>
        {
            await tx.UpdateAsync(Update.Table("accounts").Key([0]).Set("balance", Col("balance").Sub(1)));
            await tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", Col("balance").Add(1)));
        });
        Assert.Equal(before + 4, await RequestsAsync(db));
        Assert.Equal((99L, 101L), (await BalanceAsync(db, 0), await BalanceAsync(db, 1)));

        // One that runs no statement sends nothing, and still ends well.
        before = await RequestsAsync(db);
        await db.TransactionAsync(_ => Task.CompletedTask);
        await db.ReadAsync(_ => Task.FromResult(0));
        await Assert.ThrowsAsync<InvalidOperationException>(() => db.ExclusiveAsync(_ => throw new InvalidOperationException("changed my mind")));
        Assert.Equal(before + 1, await RequestsAsync(db));

        // What it sees is the database as of its first statement.
        DbClient other = await AnotherAsync(name);
        await db.ReadAsync(async tx =>
        {
            await other.UpdateAsync(Update.Table("accounts").Key([2]).Set("balance", 7));
            Assert.Equal(7L, await BalanceAsync(tx, 2));
            await other.UpdateAsync(Update.Table("accounts").Key([2]).Set("balance", 8));
            Assert.Equal(7L, await BalanceAsync(tx, 2));
            return 0;
        });

        // Every kind of first statement.
        await db.ExclusiveAsync(async tx =>
        {
            await tx.SavepointAsync("start");
            await tx.AddColumnAsync("accounts", new ColumnDef("note", ColumnType.Text).Default(""));
            await tx.RollbackToAsync("start");
            Assert.Equal(2, (await tx.DescribeTableAsync("accounts"))!.Columns.Count);
        });
        await db.TransactionAsync(async tx =>
        {
            Timestamp now = await tx.NowAsync();
            Assert.Equal(now, await tx.NowAsync());
        });
        await db.Admin.CheckAsync();
    }

    [Fact]
    public async Task AFirstStatementThatFailsLeavesATransactionToEndNotAStatementRunAlone()
    {
        var (name, db) = await FreshAsync(OneConnection);
        await AccountsAsync(db, 2, 100);

        // The statement fails: the transaction is open and can only be
        // rolled back, as after any failed statement.
        await CodeAsync(ErrorCode.TransactionAborted, () => db.TransactionAsync(async tx =>
        {
            await CodeAsync(ErrorCode.UniqueViolation, () => tx.InsertAsync(Insert.Into("accounts").Set("id", 0).Set("balance", 1)));
            // Swallowed, and the work carries on: nothing of it may stay.
            await CodeAsync(ErrorCode.TransactionAborted, () => tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 0)));
        }));
        Assert.Equal(100L, await BalanceAsync(db, 1));

        // The transaction cannot begin: another holds the write lock for
        // longer than this one waits. What follows the first statement was
        // meant for the transaction too, and must not run outside one.
        if (!Server.Embedded)
        {
            Transaction holder = await (await AnotherAsync(name)).BeginAsync();
            await holder.UpdateAsync(Update.Table("accounts").Key([0]).Set("balance", 50));
            DbClient impatient = await AnotherAsync(name, config => config with { PoolSize = 1, LockWait = TimeSpan.FromMilliseconds(50) });
            await CodeAsync(ErrorCode.LockTimeout, () => impatient.ExclusiveAsync(async tx =>
            {
                await CodeAsync(ErrorCode.LockTimeout, () => tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 1)));
                await CodeAsync(ErrorCode.TransactionAborted, () => tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 2)));
                await CodeAsync(ErrorCode.TransactionAborted, () => tx.QueryAsync(Query.Table("accounts").Planned()));
            }));
            await holder.RollbackAsync();
            Assert.Equal(100L, await BalanceAsync(db, 1));
            // The connection it was on is as good as new.
            await impatient.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 3));
            Assert.Equal(3L, await BalanceAsync(impatient, 1));
        }
        else
        {
            await db.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 3));
        }

        // The first statement is refused before the transaction could begin:
        // here one too large for a connection to keep. The statements after
        // it find a transaction that can only be ended.
        var tooLarge = new Prepared(Query.Table("accounts").Planned().Filter(Col("id").Ne(Val(new string('x', 70_000)))));
        // In the application's process no statement is too large to keep.
        foreach (bool exclusive in Server.Embedded ? [] : new[] { true, false })
        {
            async Task Work(Transaction tx)
            {
                await CodeAsync(ErrorCode.InvalidRequest, () => tx.ExecuteAsync(tooLarge, []));
                await CodeAsync(ErrorCode.TransactionAborted, () => tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 0)));
            }
            await CodeAsync(ErrorCode.InvalidRequest, () => exclusive ? db.ExclusiveAsync(Work) : db.TransactionAsync(Work));
            Assert.Equal(3L, await BalanceAsync(db, 1));
        }

        // The first statement is refused by the client itself, before it is
        // sent: it nests deeper than the server reads. The server has heard
        // of no transaction, so the client must not take one for begun: the
        // next statement begins it, and is undone with it.
        Expr deep = Col("id").Eq(1);
        for (int n = 0; n <= Protocol.MaxDepth; n++)
        {
            deep = deep.Not();
        }
        foreach (bool commit in new[] { false, true })
        {
            var outcome = await Record.ExceptionAsync(() => db.ExclusiveAsync(async tx =>
            {
                await CodeAsync(ErrorCode.InvalidRequest, () => tx.QueryAsync(Query.Table("accounts").Planned().Filter(deep)));
                await tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", Col("balance").Add(10)));
                Assert.Equal(13L, await BalanceAsync(tx, 1));
                if (!commit)
                {
                    throw new InvalidOperationException("on second thoughts");
                }
            }));
            Assert.Equal(commit, outcome is null);
            Assert.Equal(commit ? 13L : 3L, await BalanceAsync(db, 1));
        }
    }

    // ------------------------------------------------- straight to the lock

    /// <summary>
    /// Runs a transaction that reads account 0 and adds one to it. On a
    /// run beside the other writers that <paramref name="meddle"/> picks
    /// (counted from 1), another client changes the account between the
    /// read and the write, so that the run conflicts. Returns how each run
    /// was made, in order.
    /// </summary>
    private static async Task<List<TxnKind>> BumpAsync(DbClient db, DbClient other, Func<int, bool> meddle)
    {
        var runs = new List<TxnKind>();
        await db.TransactionAsync(async tx =>
        {
            runs.Add(tx.Kind);
            long seen = await BalanceAsync(tx, 0);
            if (tx.Kind == TxnKind.Optimistic && meddle(runs.Count))
            {
                await other.UpdateAsync(Update.Table("accounts").Key([0]).Set("balance", Col("balance").Add(1000)));
            }
            await tx.UpdateAsync(Update.Table("accounts").Key([0]).Set("balance", seen + 1));
        });
        return runs;
    }

    private const TxnKind Opt = TxnKind.Optimistic, Excl = TxnKind.Exclusive;

    [Fact]
    public async Task HowOftenATransactionRunsBesideTheOthersIsTheClientsToSay()
    {
        ServerFixture.NeedServer();
        var (name, other) = await FreshAsync();
        await AccountsAsync(other, 1, 0);
        // The server counts the conflicts of all its databases.
        long conflicted = await ConflictsAsync(other);

        // Two runs beside the others unless told otherwise: the second, left
        // alone, commits.
        DbClient db = await AnotherAsync(name);
        Assert.Equal([Opt, Opt], await BumpAsync(db, other, run => run == 1));
        Assert.Equal(conflicted + 1, await ConflictsAsync(other));
        Assert.Equal(1001L, await BalanceAsync(other, 0));

        // One: after its first conflict it is the only writer. (Had it run
        // beside the others again, the meddler would have made it conflict
        // again.)
        DbClient once = await AnotherAsync(name, config => config with { OptimisticRuns = 1 });
        Assert.Equal([Opt, Excl], await BumpAsync(once, other, _ => true));
        Assert.Equal(conflicted + 2, await ConflictsAsync(other));
        Assert.Equal(2002L, await BalanceAsync(other, 0));

        // None: it takes the lock from the start, and conflicts with nothing.
        DbClient never = _fixture.Keep(await DbClient.ConnectAsync($"database://{name}:{Server.Password}@127.0.0.1:{Server.Port}?optimistic_runs=0"));
        Assert.Equal([Excl], await BumpAsync(never, other, _ => true));
        Assert.Equal(conflicted + 2, await ConflictsAsync(other));
        Assert.Equal(2003L, await BalanceAsync(other, 0));
    }

    [Fact]
    public async Task WhereConflictsAreTheRuleATransactionGoesStraightToTheLock()
    {
        ServerFixture.NeedServer();
        var (name, other) = await FreshAsync();
        await AccountsAsync(other, 1, 0);
        // The server counts the conflicts of all its databases.
        long conflicted = await ConflictsAsync(other);
        DbClient db = await AnotherAsync(name);

        // While first runs mostly commit, a transaction that conflicts is run
        // beside the others once more: here that run conflicts too, and the
        // third is alone. Each first run that conflicted counts against the
        // next.
        for (int n = 0; n < 3; n++)
        {
            Assert.Equal([Opt, Opt, Excl], await BumpAsync(db, other, _ => true));
        }
        Assert.Equal(conflicted + 6, await ConflictsAsync(other));
        // After several, the client stops trying twice: one conflict, then
        // the lock.
        Assert.Equal([Opt, Excl], await BumpAsync(db, other, _ => true));
        Assert.Equal(conflicted + 7, await ConflictsAsync(other));
        // From here on, while conflicts stay the rule, one transaction in
        // eight is run beside the others first, so that the client notices
        // when the conflicts are over, and the others take the lock from the
        // start: their only run is as the only writer.
        Assert.Equal([Opt, Excl], await BumpAsync(db, other, _ => true));
        for (int n = 1; n < Pool.ProbeEvery; n++)
        {
            Assert.Equal([Excl], await BumpAsync(db, other, _ => true));
        }
        Assert.Equal(conflicted + 8, await ConflictsAsync(other));
        // The next that runs beside the others commits: the conflicts are
        // over, and so is going straight to the lock.
        Assert.Equal([Opt], await BumpAsync(db, other, _ => false));
        Assert.Equal([Opt], await BumpAsync(db, other, _ => false));
        Assert.Equal([Opt, Opt, Excl], await BumpAsync(db, other, _ => true));
        Assert.Equal(conflicted + 10, await ConflictsAsync(other));
        Assert.Equal(15L + (10 * 1000), await BalanceAsync(other, 0));
    }

    // ------------------------------------------------------------- explain

    [Fact]
    public async Task ExplainSaysWhatAQueryReadAndTheWayIn()
    {
        var (_, db) = await FreshAsync();
        await AccountsAsync(db, 3, 100);
        Explained byKey = await db.ExplainAsync(Query.Table("accounts").Key([1]));
        Assert.Equal((0L, 1L, 1L), (byKey.IndexEntries, byKey.RowsRead, byKey.RowsReturned));
        Assert.Equal("\"accounts\" by its primary key", byKey.Way);
        Assert.True(byKey.Took >= TimeSpan.Zero);
        // Asked for as the whole table, the whole table is read, however
        // few rows the filter keeps; left to the server, the key is chosen.
        Explained whole = await db.ExplainAsync(Query.Table("accounts").Whole().Filter(Col("id").Eq(1)));
        Assert.Equal((0L, 3L, 1L), (whole.IndexEntries, whole.RowsRead, whole.RowsReturned));
        Assert.Equal("\"accounts\" by the whole table", whole.Way);
        Explained chosen = await db.ExplainAsync(Query.Table("accounts").Planned().Filter(Col("id").Eq(1)));
        Assert.Equal((1L, 1L), (chosen.RowsRead, chosen.RowsReturned));
        Assert.Equal("\"accounts\" by its primary key, chosen", chosen.Way);
        // The rows themselves are the same either way.
        Assert.Equal((await db.QueryAsync(Query.Table("accounts").Planned().Filter(Col("id").Eq(1)))).Column("id"), (await db.QueryAsync(Query.Table("accounts").Whole().Filter(Col("id").Eq(1)))).Column("id"));
        Assert.Equal(3, (await db.QueryAsync(Query.Table("accounts").Whole())).Count);

        // A prepared statement, explained with its values, and inside a transaction.
        var byId = new Prepared(Query.Table("accounts").Key([Param(0)]));
        for (int n = 0; n < 2; n++)
        {
            Explained prepared = await db.ExplainPreparedAsync(byId, [2]);
            Assert.Equal((1L, 1L, "\"accounts\" by its primary key"), (prepared.RowsRead, prepared.RowsReturned, prepared.Way));
        }
        Explained inside = await db.ReadAsync(tx => tx.ExplainAsync(Query.Table("accounts").Whole()));
        Assert.Equal((3L, 3L), (inside.RowsRead, inside.RowsReturned));
        // Only a query is explained.
        await CodeAsync(ErrorCode.InvalidRequest, () => db.ExplainPreparedAsync(new Prepared(Delete.From("accounts").Key([Param(0)])), [1]));
        Assert.Equal(3, (await db.QueryAsync(Query.Table("accounts").Planned())).Count);
    }

    // --------------------------------------------------------------- roles

    [Fact]
    public async Task RolesAreMadeGrantedListedAndDropped()
    {
        ServerFixture.NeedServer();
        var (name, db) = await FreshAsync();
        await AccountsAsync(db, 2, 100);
        Assert.Empty(await db.Roles.ListAsync());
        await db.Roles.CreateAsync("clerk", "first-password");
        await CodeAsync(ErrorCode.AlreadyExists, () => db.Roles.CreateAsync("clerk", "other-password"));
        // Left as it is: password and rights.
        await db.Roles.CreateIfNotExistsAsync("clerk", "other-password");
        await db.Roles.GrantAsync("clerk", Rights.Read | Rights.Update, "accounts");
        await db.Roles.GrantEverywhereAsync("clerk", Rights.Insert);
        Assert.Equal(
            [new RoleRights("clerk", null, Rights.Insert), new RoleRights("clerk", "accounts", Rights.Read | Rights.Update)],
            await db.Roles.ListAsync());

        // The password it was made with opens it; a new one replaces it.
        string Url(string password) => $"database://{name}:{password}@127.0.0.1:{Server.Port}?role=clerk";
        DbClient clerk = _fixture.Keep(await DbClient.ConnectAsync(Url("first-password")));
        Assert.Equal(100L, await BalanceAsync(clerk, 0));
        await clerk.InsertAsync(Insert.Into("ledger").Set("from_id", 0).Set("to_id", 1).Set("amount", 1));
        await CodeAsync(ErrorCode.AccessDenied, () => clerk.DeleteAsync(Delete.From("accounts").Key([0])));
        await db.Roles.SetPasswordAsync("clerk", "second-password");
        await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync(Url("first-password")));
        _fixture.Keep(await DbClient.ConnectAsync(Url("second-password")));

        // A right held on every table is not taken on one table.
        await CodeAsync(ErrorCode.InvalidRequest, () => db.Roles.RevokeAsync("clerk", Rights.Insert, "ledger"));
        await db.Roles.RevokeAsync("clerk", Rights.Update, "accounts");
        await db.Roles.RevokeEverywhereAsync("clerk", Rights.Insert);
        Assert.Equal(
            [new RoleRights("clerk", null, Rights.None), new RoleRights("clerk", "accounts", Rights.Read)],
            await db.Roles.ListAsync());
        await CodeAsync(ErrorCode.AccessDenied, () => clerk.InsertAsync(Insert.Into("ledger").Set("from_id", 0).Set("to_id", 1).Set("amount", 1)));

        await db.Roles.DropAsync("clerk");
        await CodeAsync(ErrorCode.NotFound, () => db.Roles.DropAsync("clerk"));
        await db.Roles.DropIfExistsAsync("clerk");
        Assert.Empty(await db.Roles.ListAsync());
        await CodeAsync(ErrorCode.AccessDenied, () => clerk.QueryAsync(Query.Table("accounts").Planned()));
    }

    // --------------------------------------------------------- unix socket

    // R-O6
    [Fact]
    public async Task ClientsOnTheSameHostConnectThroughAUnixSocket()
    {
        string path = ServerFixture.NeedServer();
        Server server = await Server.StartAsync(path, at => new Dictionary<string, string> { ["DATABASE_SOCKET"] = Path.Combine(at.Dir, "s.sock") });
        try
        {
            string socket = Path.Combine(server.Dir, "s.sock");
            (await server.ClientAsync("shop")).Close();
            // The port is one nothing listens on: only the socket is used.
            string url = $"database://shop:{Server.Password}@localhost:1?socket={Uri.EscapeDataString(socket)}";
            await using DbClient db = await DbClient.ConnectAsync(url);
            Assert.Equal(socket, db.Config.Socket);
            await AccountsAsync(db, 3, 100);
            // Everything a connection does, it does here.
            await db.BatchAsync(Transfer(0, 1, 10));
            await db.TransactionAsync(async tx => await tx.UpdateAsync(Update.Table("accounts").Key([2]).Set("balance", await BalanceAsync(tx, 2) + 1)));
            Assert.Equal(101L, (await db.ExecuteAsync(new Prepared(Query.Table("accounts").Key([Param(0)])), [2])).One()["balance"]);
            await db.CreateTableAsync(new TableDef("notes").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("body", ColumnType.Text)).PrimaryKey(["id"]));
            for (int id = 0; id < 12; id++)
            {
                await db.InsertAsync(Insert.Into("notes").Set("id", id).Set("body", new string('y', 1_000_000)));
            }
            Assert.Equal(12, (await db.QueryAsync(Query.Table("notes").Planned())).Count);
            await using (LockGuard guard = await db.LockAsync("job"))
            {
                Assert.Null(await db.TryLockAsync("job"));
            }
            // The password is asked for here as on TCP.
            await CodeAsync(ErrorCode.AccessDenied, () => DbClient.ConnectAsync($"database://shop:wrong@localhost:1?socket={Uri.EscapeDataString(socket)}"));
            // TCP still answers, and both see the same database.
            await using DbClient tcp = await server.ClientAsync("shop");
            Assert.Equal(90L, await BalanceAsync(tcp, 0));

            // A socket nobody listens on is said so, by its path.
            string nowhere = Path.Combine(server.Dir, "nowhere.sock");
            var lost = await CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(new Config("localhost", 1, "shop", Server.Password) { Socket = nowhere }));
            Assert.Contains(nowhere, lost.Message, StringComparison.Ordinal);
            // So is a path the system cannot take: longer than it allows, or none.
            string tooLong = Path.Combine(server.Dir, new string('s', 200) + ".sock");
            var unfit = await CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(new Config("localhost", 1, "shop", Server.Password) { Socket = tooLong }));
            Assert.StartsWith($"cannot reach the database at {tooLong}: ", unfit.Message, StringComparison.Ordinal);
            var none = await CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(new Config("localhost", 1, "shop", Server.Password) { Socket = "" }));
            Assert.StartsWith("cannot reach the database at : ", none.Message, StringComparison.Ordinal);
            // A socket is never encrypted: asked for both, the client refuses.
            Assert.Equal(ErrorCode.InvalidRequest, Assert.Throws<DbException>(() => Config.FromUrl($"{url}&tls=on")).Code);
            await CodeAsync(ErrorCode.InvalidRequest, () => DbClient.ConnectAsync(new Config("localhost", 1, "shop", Server.Password) { Socket = socket, Tls = new Tls(Server.Fixture("ca.pem")) }));
        }
        finally
        {
            await server.StopAsync();
        }
    }
}
