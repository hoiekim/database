// What the client leaves behind when a request is cancelled midway or
// answered in a way it does not expect: no connection, transaction or
// pool slot. The connections are a transport of the test's own, which
// answers as the test says, so no server is needed.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;
using Xunit;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

public sealed class PoolTests
{
    /// <summary>
    /// One connection: the greeting is answered as a server answers it, and
    /// every other request as the test says. As the database held in the
    /// process, it keeps no prepared statements.
    /// </summary>
    private class Scripted : ITransport
    {
        private readonly Func<Request, Task<byte[]>> _answer;
        private readonly List<string> _asked = [];
        private readonly List<Request> _requests = [];
        private int _closed;

        // Whether it begins serial transactions, as a connection of a
        // directory held in the process does.
        private readonly bool _serial;

        public Scripted(Func<Request, Task<byte[]>> answer, bool serial = false)
        {
            _answer = answer;
            _serial = serial;
        }

        Task<byte[]>? ITransport.BeginSerialAsync(TimeSpan lockWait)
        {
            if (!_serial)
            {
                return null;
            }
            lock (_asked)
            {
                _asked.Add("Serial");
            }
            return Task.FromResult(Answer("response.ok"));
        }

        /// <summary>The requests asked, by the name of their kind, the greeting left out.</summary>
        public string[] Asked
        {
            get
            {
                lock (_asked)
                {
                    return [.. _asked];
                }
            }
        }

        /// <summary>The requests asked, as the client sent them, the greeting left out.</summary>
        public Request[] Requests
        {
            get
            {
                lock (_asked)
                {
                    return [.. _requests];
                }
            }
        }

        public bool Closed => Volatile.Read(ref _closed) != 0;

        public Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame)
        {
            Request request = Describe.DecodeRequest(frame[4..].ToArray(), out _);
            if (request is Request.Hello)
            {
                return Task.FromResult(Answer("response.hello"));
            }
            lock (_asked)
            {
                _asked.Add(request.GetType().Name);
                _requests.Add(request);
            }
            return _answer(request);
        }

        public void Close() => Volatile.Write(ref _closed, 1);
    }

    /// <summary>The same, standing in for a connection to a server, which keeps prepared statements.</summary>
    private sealed class Keeping(Func<Request, Task<byte[]>> answer) : Scripted(answer), IKeepsStatements
    {
    }

    /// <summary>The frame of a response of the golden vectors, its length first.</summary>
    private static byte[] Answer(string vector) => Framed(Describe.Unhex((string)Describe.Vector(vector)["hex"]!));

    private static byte[] Framed(byte[] payload)
    {
        byte[] frame = new byte[4 + payload.Length];
        BinaryPrimitives.WriteUInt32LittleEndian(frame, (uint)payload.Length);
        payload.CopyTo(frame, 4);
        return frame;
    }

    private static readonly Func<Request, Task<byte[]>> Ok = _ => Task.FromResult(Answer("response.ok"));

    /// <summary>A client of one connection at most, over the transports it opens, which are kept in <paramref name="opened"/>.</summary>
    private static DbClient Over(List<Scripted> opened, Func<Request, Task<byte[]>> answer, bool serial = false) =>
        DbClient.Lazy(new Config("", 0, "test", "") with { PoolSize = 1 }, _ =>
        {
            Scripted transport = serial ? new Scripted(answer, serial) : new Keeping(answer);
            opened.Add(transport);
            return Task.FromResult<ITransport>(transport);
        });

    [Fact]
    public async Task ACommitCancelledBeforeItIsSentRollsTheTransactionBack()
    {
        foreach (bool exclusive in new[] { false, true })
        {
            var opened = new List<Scripted>();
            DbClient db = Over(opened, Ok);
            using var cancel = new CancellationTokenSource();
            // The work begins the transaction with its statement and returns,
            // and the token is cancelled before the commit has its turn on
            // the connection.
            async Task<int> Work(Transaction tx)
            {
                await tx.SavepointAsync("s");
                cancel.Cancel();
                return 1;
            }
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => exclusive ? db.ExclusiveAsync(Work, cancel.Token) : db.TransactionAsync(Work, cancel.Token));
            Assert.Equal(["BeginWith", "Rollback"], opened.Single().Asked);
            // The one connection is back in the pool, and takes the next request.
            await db.PingAsync().WaitAsync(TimeSpan.FromSeconds(10));
            Assert.Equal(["BeginWith", "Rollback", "Ping"], opened.Single().Asked);
        }
    }

    [Fact]
    public async Task ADumpAnsweredUnavailableDoesNotKeepItsConnection()
    {
        var opened = new List<Scripted>();
        DbClient db = Over(opened, request => Task.FromResult(Answer(request is Request.Admin ? "response.error.Unavailable" : "response.ok")));
        await Check.CodeAsync(ErrorCode.Unavailable, () => db.Admin.DumpAsync(new MemoryStream()));
        Assert.Empty(db.Pool.Idle());
        Assert.True(opened.Single().Closed);
        // The next request opens a connection of its own.
        await db.PingAsync();
        Assert.Equal(2, opened.Count);
    }

    [Fact]
    public async Task AnAnswerThatCannotBeReadIsAProtocolExceptionAndLosesTheConnection()
    {
        var opened = new List<Scripted>();
        DbClient db = Over(opened, _ => Task.FromResult(Framed([0xff])));
        var e = await Assert.ThrowsAsync<ProtocolException>(() => db.PingAsync());
        Assert.Equal(ErrorCode.Connection, e.Code);
        Assert.Empty(db.Pool.Idle());
        Assert.True(opened.Single().Closed);
    }

    [Fact]
    public async Task AnIdleCheckCancelledMidwayClosesItsConnection()
    {
        var opened = new List<Scripted>();
        var never = new TaskCompletionSource<byte[]>();
        int pings = 0;
        DbClient db = Over(opened, _ => Interlocked.Increment(ref pings) == 1 ? Task.FromResult(Answer("response.ok")) : never.Task);
        await db.PingAsync();
        // Idle long enough to be checked before it is trusted again.
        Conn idle = Assert.Single(db.Pool.Idle());
        idle.LastUsed = Environment.TickCount64 - 60_000;
        using var cancel = new CancellationTokenSource(TimeSpan.FromMilliseconds(200));
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => db.PingAsync(cancel.Token));
        Assert.True(opened.Single().Closed);
        Assert.Empty(db.Pool.Idle());
    }

    [Fact]
    public async Task SerialGivesTheRollbacksErrorNotTheWorksWhenTheRollbackAfterTheWorkFails()
    {
        // The rollback waits for what the work read to reach the disk: if
        // that fails, the caller is told so, and not what the work made of
        // commits that may never have been.
        foreach (bool answered in new[] { false, true })
        {
            var opened = new List<Scripted>();
            DbClient db = Over(opened, request => Task.FromResult(Answer(request is Request.Rollback && !answered ? "response.error.Io" : "response.ok")), serial: true);
            Task Work(Transaction tx) => throw new InvalidOperationException("insufficient funds");
            if (answered)
            {
                // Answered, the rollback leaves the work's error the caller's.
                await Assert.ThrowsAsync<InvalidOperationException>(() => db.SerialAsync(Work));
            }
            else
            {
                DbException e = await Assert.ThrowsAsync<DbException>(() => db.SerialAsync(Work));
                Assert.Equal(ErrorCode.Io, e.Code);
            }
            Assert.Equal(["Serial", "Rollback"], opened.Single().Asked);
        }
    }

    /// <summary>A client of one connection at most, configured further by <paramref name="settings"/>.</summary>
    private static DbClient Over(List<Scripted> opened, Func<Request, Task<byte[]>> answer, Func<Config, Config> settings) =>
        DbClient.Lazy(settings(new Config("", 0, "test", "") with { PoolSize = 1 }), _ =>
        {
            Scripted transport = new Keeping(answer);
            opened.Add(transport);
            return Task.FromResult<ITransport>(transport);
        });

    private static Task<byte[]> Answering(string vector) => Task.FromResult(Answer(vector));

    private static readonly Func<Request, Task<byte[]>> Rows = _ => Answering("response.rows.one");

    private static Prepared ById() => new(Query.Table("t").Key([Expr.Param(0)]));

    private static Request.Prepared Run(Request request) => Assert.IsType<Request.Prepared>(request);

    // R-X11: a statement goes whole to a connection once; after that its
    // number is enough, and a new connection is sent it whole again.
    [Fact]
    public async Task APreparedStatementIsSentWholeOnceToEachConnection()
    {
        var opened = new List<Scripted>();
        DbClient db = Over(opened, Rows);
        Prepared byId = ById();
        for (int n = 0; n < 3; n++)
        {
            await db.ExecuteAsync(byId, [n]);
        }
        Request.Prepared[] sent = opened.Single().Requests.Select(Run).ToArray();
        Assert.Equal([true, false, false], sent.Select(p => p.Statement is not null));
        Assert.All(sent, p => Assert.Equal(byId.Id, p.Id));
        Assert.Equal([0L, 1L, 2L], sent.Select(p => p.Params.Single()));
        Assert.Equal([byId.Id], Assert.Single(db.Pool.Idle()).Kept);

        db.Close();
        await db.ExecuteAsync(byId, [3]);
        Assert.Equal(2, opened.Count);
        Assert.NotNull(Run(opened[1].Requests.Single()).Statement);
    }

    // R-X11: the database held in the process keeps no statements: each
    // request that names one brings it whole, and no request is refused for
    // want of it and sent again.
    [Fact]
    public async Task APreparedStatementIsSentWholeEachTimeToTheDatabaseInTheProcess()
    {
        var opened = new List<Scripted>();
        DbClient db = DbClient.Lazy(new Config("", 0, "test", "") with { PoolSize = 1 }, _ =>
        {
            var transport = new Scripted(request => request switch
            {
                Request.Prepared { Statement: null } => Answering("response.error.NotPrepared"),
                Request.Commit => Answering("response.ok"),
                _ => Answering("response.rows.one"),
            });
            opened.Add(transport);
            return Task.FromResult<ITransport>(transport);
        });
        Prepared byId = ById();
        for (int n = 0; n < 4; n++)
        {
            await db.ExecuteAsync(byId, [n]);
        }
        await db.TransactionAsync(tx => tx.ExecuteAsync(byId, [4]));
        await db.BatchAsync(new Batch().AddPrepared(byId, [5]));
        Request[] sent = opened.Single().Requests;
        Assert.Equal(["Prepared", "Prepared", "Prepared", "Prepared", "BeginWith", "Commit", "Batch"], sent.Select(r => r.GetType().Name));
        Assert.All(sent[..4], r => Assert.IsType<Request.Query>(Run(r).Statement));
        Assert.IsType<Request.Query>(Run(Assert.IsType<Request.BeginWith>(sent[4]).Statement).Statement);
        Assert.IsType<Request.Query>(Run(Assert.IsType<Request.Batch>(sent[6]).Items.Single().Statement).Statement);
        Assert.Empty(Assert.Single(db.Pool.Idle()).Kept);
    }

    // R-X11: a server that has let the statement go says so, and the
    // request goes again whole, once.
    [Fact]
    public async Task AStatementTheServerLetGoIsSentAgainWhole()
    {
        var opened = new List<Scripted>();
        int refusals = 0;
        DbClient db = Over(opened, request =>
            request is Request.Prepared { Statement: null } && Interlocked.Increment(ref refusals) == 1
                ? Answering("response.error.NotPrepared")
                : Answering("response.rows.one"));
        Prepared byId = ById();
        await db.ExecuteAsync(byId, [1]);
        Assert.Single(await db.ExecuteAsync(byId, [2]));
        await db.ExecuteAsync(byId, [3]);
        Assert.Equal([true, false, true, false], opened.Single().Requests.Select(r => Run(r).Statement is not null));
        Assert.Equal([1L, 2L, 2L, 3L], opened.Single().Requests.Select(r => Run(r).Params.Single()));

        // Asked for by a number the connection never sent whole, the answer
        // is the caller's: there was nothing to send again.
        Interlocked.Exchange(ref refusals, 0);
        await Check.CodeAsync(ErrorCode.NotPrepared, () => db.CallAsync(new Request.Prepared(ulong.MaxValue, null, [])));
        Assert.Equal(5, opened.Single().Requests.Length);
    }

    // R-X11: a statement refused as it stood is not taken to be kept; one
    // that failed as it ran is.
    [Fact]
    public async Task OnlyAStatementTheServerTookInIsTakenToBeKept()
    {
        foreach (string refusal in new[] { "response.error.InvalidRequest", "response.error.NotPrepared", "response.error.UniqueViolation" })
        {
            var opened = new List<Scripted>();
            int calls = 0;
            DbClient db = Over(opened, _ => Interlocked.Increment(ref calls) == 1 ? Answering(refusal) : Answering("response.rows.one"));
            Prepared byId = ById();
            await Assert.ThrowsAsync<DbException>(() => db.ExecuteAsync(byId, [1]));
            await db.ExecuteAsync(byId, [1]);
            bool kept = refusal.EndsWith("UniqueViolation", StringComparison.Ordinal);
            Assert.True(kept == (Run(opened.Single().Requests[1]).Statement is null), refusal);
        }
    }

    // R-X11: the server keeps 256 statements a connection; the client
    // remembers four times as many, and past that forgets them all.
    [Fact]
    public async Task AConnectionRemembersAFewHundredStatementsThenStartsAgain()
    {
        var opened = new List<Scripted>();
        DbClient db = Over(opened, Rows);
        Prepared[] many = Enumerable.Range(0, Conn.RememberedStatements + 1).Select(_ => ById()).ToArray();
        foreach (Prepared prepared in many[..Conn.RememberedStatements])
        {
            await db.ExecuteAsync(prepared, [1]);
        }
        Assert.Equal(Conn.RememberedStatements, Assert.Single(db.Pool.Idle()).Kept.Count);
        await db.ExecuteAsync(many[^1], [1]);
        Assert.Equal([many[^1].Id], Assert.Single(db.Pool.Idle()).Kept);
        await db.ExecuteAsync(many[0], [1]);
        Assert.NotNull(Run(opened.Single().Requests[^1]).Statement);
    }

    private static readonly byte[] ExplainAnswer = Framed(Describe.Unhex(StatementsTests.ExplainAnswer.Replace(" ", "", StringComparison.Ordinal)));

    // R-X11: what the connection keeps is left out wherever the statement
    // goes: as a transaction's first, in a batch, explained.
    [Fact]
    public async Task AKeptStatementIsLeftOutWhereverItGoes()
    {
        var opened = new List<Scripted>();
        DbClient db = Over(opened, request => request switch
        {
            Request.Explain => Task.FromResult(ExplainAnswer),
            Request.Batch b => Task.FromResult(b.Items.SelectMany(_ => Answer("response.rows.one")).ToArray()),
            Request.Commit => Answering("response.ok"),
            _ => Answering("response.rows.one"),
        });
        Prepared byId = ById(), other = ById();
        await db.ExecuteAsync(byId, [1]);
        Explained explained = await db.ExplainPreparedAsync(byId, [1]);
        Assert.Equal("\"t\" by the whole table", explained.Way);
        await db.TransactionAsync(tx => tx.ExecuteAsync(byId, [2]));
        Assert.Equal(2, (await db.BatchAsync(new Batch().AddPrepared(byId, [3]).AddPrepared(other, [4]))).Count);
        await db.BatchAsync(new Batch().AddPrepared(other, [5]).AddPrepared(byId, [6]));
        Request[] sent = opened.Single().Requests;
        Assert.Null(Run(Assert.IsType<Request.Explain>(sent[1]).Statement).Statement);
        Assert.Null(Run(Assert.IsType<Request.BeginWith>(sent[2]).Statement).Statement);
        Assert.IsType<Request.Commit>(sent[3]);
        Assert.Equal([false, true], Assert.IsType<Request.Batch>(sent[4]).Items.Select(i => Run(i.Statement).Statement is not null));
        Assert.Equal([false, false], Assert.IsType<Request.Batch>(sent[5]).Items.Select(i => Run(i.Statement).Statement is not null));
    }

    // R-X12: a batch is answered statement by statement, or with the one
    // error that stopped it; an empty one is not sent at all.
    [Fact]
    public async Task ABatchIsAnsweredOnceForEachStatement()
    {
        var opened = new List<Scripted>();
        bool fail = false;
        DbClient db = Over(opened, request => fail
            ? Answering("response.error.Unmet")
            : Task.FromResult(Answer("response.rows.affected").Concat(Answer("response.rows.one")).Concat(Answer("response.rows.empty")).ToArray()));
        var batch = new Batch().Add(Update.Table("t").Key([1]).Set("a", 1)).Expect(1).Add(Query.Table("t").Planned()).Add(Query.Table("t").Key([2]));
        IReadOnlyList<Rows> answers = await db.BatchAsync(batch);
        Assert.Equal([0, 1, 0], answers.Select(a => a.Count));
        Assert.Equal(1UL, Assert.IsType<Request.Batch>(opened.Single().Requests.Single()).Items[0].Expect);
        fail = true;
        await Check.CodeAsync(ErrorCode.Unmet, () => db.BatchAsync(batch));
        // The connection read the whole answer and is as good as before.
        fail = false;
        Assert.Equal(3, (await db.BatchAsync(batch)).Count);
        Assert.Single(opened);

        var none = new List<Scripted>();
        DbClient unopened = Over(none, _ => throw new InvalidOperationException("nothing is to be sent"));
        Assert.Empty(await unopened.BatchAsync(new Batch()));
        Assert.Empty(none);
    }

    // A transaction begins with its first statement, as one request that
    // says how; a work that sends nothing begins nothing.
    [Fact]
    public async Task ATransactionBeginsWithItsFirstStatement()
    {
        var opened = new List<Scripted>();
        DbClient db = Over(opened, request => Answering(request is Request.Commit or Request.Rollback ? "response.ok" : "response.rows.one"), config => config with { LockWait = TimeSpan.FromSeconds(2) });
        Query q = Query.Table("t").Planned();
        await db.TransactionAsync(async tx => { await tx.QueryAsync(q); await tx.QueryAsync(q); });
        await db.ExclusiveAsync(tx => tx.QueryAsync(q));
        await db.ReadAsync(tx => tx.QueryAsync(q));
        Request[] sent = opened.Single().Requests;
        Assert.Equal(["BeginWith", "Query", "Commit", "BeginWith", "Commit", "BeginWith", "Rollback"], sent.Select(r => r.GetType().Name));
        var begins = sent.OfType<Request.BeginWith>().ToArray();
        Assert.Equal([TxnKind.Optimistic, TxnKind.Exclusive, TxnKind.Read], begins.Select(b => b.Txn));
        Assert.All(begins, b => Assert.Equal(2000UL, b.LockWaitMs));
        Assert.All(begins, b => Assert.IsType<Request.Query>(b.Statement));

        // Nothing sent, nothing begun, nothing to end.
        await db.TransactionAsync(_ => Task.CompletedTask);
        await db.ExclusiveAsync(_ => Task.CompletedTask);
        Assert.True(await db.ReadAsync(_ => Task.FromResult(true)));
        await Assert.ThrowsAsync<InvalidOperationException>(() => db.ExclusiveAsync(_ => throw new InvalidOperationException()));
        Assert.Equal(7, opened.Single().Requests.Length);
        Assert.Single(db.Pool.Idle());
    }

    // A first statement the client refused before sending it began
    // nothing: the next one begins the transaction. One the server
    // answered began it, whatever the answer.
    [Fact]
    public async Task OnlyAFirstStatementThatWasSentBeginsTheTransaction()
    {
        var opened = new List<Scripted>();
        int calls = 0;
        DbClient db = Over(opened, request => request switch
        {
            Request.Commit or Request.Rollback => Answering("response.ok"),
            _ => Interlocked.Increment(ref calls) == 2 ? Answering("response.error.UniqueViolation") : Answering("response.rows.one"),
        });
        Expr deep = Expr.Col("a").Eq(1);
        for (int n = 0; n <= Protocol.MaxDepth; n++)
        {
            deep = deep.Not();
        }
        await db.ExclusiveAsync(async tx =>
        {
            await Check.CodeAsync(ErrorCode.InvalidRequest, () => tx.QueryAsync(Query.Table("t").Planned().Filter(deep)));
            await tx.QueryAsync(Query.Table("t").Planned());
        });
        Assert.Equal(["BeginWith", "Commit"], opened.Single().Asked);

        await db.ExclusiveAsync(async tx =>
        {
            await Check.CodeAsync(ErrorCode.UniqueViolation, () => tx.InsertAsync(Insert.Into("t").Set("a", 1)));
            await tx.QueryAsync(Query.Table("t").Planned());
        });
        Assert.Equal(["BeginWith", "Commit", "BeginWith", "Query", "Commit"], opened.Single().Asked);
    }

    /// <summary>Answers a transaction's statements, and its commits as <paramref name="commit"/> says for each in turn.</summary>
    private static Func<Request, Task<byte[]>> Commits(params string[] commit)
    {
        int n = 0;
        return request => request switch
        {
            Request.Commit => Answering(commit[Math.Min(Interlocked.Increment(ref n) - 1, commit.Length - 1)]),
            Request.Rollback => Answering("response.ok"),
            _ => Answering("response.rows.one"),
        };
    }

    private static TxnKind[] Kinds(Scripted conn) => conn.Requests.OfType<Request.BeginWith>().Select(b => b.Txn).ToArray();

    /// <summary>The same of a sharded database, for a work that spans its shards: begun as the only writer, it is refused.</summary>
    private static Func<Request, Task<byte[]>> AcrossShards(params string[] commit)
    {
        Func<Request, Task<byte[]>> beside = Commits(commit);
        return request => request switch
        {
            Request.BeginWith { Txn: TxnKind.Exclusive } => Answering("response.error.SeveralShards"),
            _ => beside(request),
        };
    }

    // Each way a run of TransactionAsync can end: committed, conflicted
    // (at its commit or in a statement), failed otherwise.
    [Fact]
    public async Task ATransactionRunsAgainAfterAConflictAndOnlyThen()
    {
        Query q = Query.Table("t").Planned();
        const string Conflict = "response.error.Conflict", Ok = "response.ok";

        // A conflict at the commit: run again, beside the others.
        var opened = new List<Scripted>();
        DbClient db = Over(opened, Commits(Conflict, Ok));
        int calls = 0;
        Assert.Equal(2, await db.TransactionAsync(async tx => { await tx.QueryAsync(q); return ++calls; }));
        Assert.Equal([TxnKind.Optimistic, TxnKind.Optimistic], Kinds(opened.Single()));

        // Twice: then as the only writer.
        opened.Clear();
        db = Over(opened, Commits(Conflict, Conflict, Ok));
        calls = 0;
        Assert.Equal(3, await db.TransactionAsync(async tx => { await tx.QueryAsync(q); return ++calls; }));
        Assert.Equal([TxnKind.Optimistic, TxnKind.Optimistic, TxnKind.Exclusive], Kinds(opened.Single()));

        // A conflict a statement reported, which the work let through.
        opened.Clear();
        int statements = 0;
        db = Over(opened, request => request switch
        {
            Request.Commit or Request.Rollback => Answering(Ok),
            _ => Answering(Interlocked.Increment(ref statements) == 1 ? Conflict : "response.rows.one"),
        });
        calls = 0;
        Assert.Equal(2, await db.TransactionAsync(async tx => { ++calls; await tx.QueryAsync(q); return calls; }));
        Assert.Equal(["BeginWith", "Rollback", "BeginWith", "Commit"], opened.Single().Asked);

        // Any other error, from the work or the commit, ends it: once.
        foreach (bool atCommit in new[] { false, true })
        {
            opened.Clear();
            db = Over(opened, Commits("response.error.TransactionAborted"));
            calls = 0;
            await Assert.ThrowsAnyAsync<Exception>(() => db.TransactionAsync(async tx =>
            {
                calls++;
                await tx.QueryAsync(q);
                if (!atCommit)
                {
                    throw new InvalidOperationException("the work's own");
                }
            }));
            Assert.Equal(1, calls);
            Assert.Equal(atCommit ? ["BeginWith", "Commit"] : ["BeginWith", "Rollback"], opened.Single().Asked);
        }
    }

    // A work that spans the shards of a sharded database cannot be the only
    // writer. Refused as one, it is run beside the others again after each
    // conflict, and after 24 runs in all the conflict is the caller's.
    [Fact]
    public async Task ARunAsTheOnlyWriterRefusedForSeveralShardsGoesBackToRunsBesideTheOthers()
    {
        Query q = Query.Table("t").Planned();
        const string Conflict = "response.error.Conflict", Ok = "response.ok";

        // Sent straight to the lock and refused there: beside the others
        // from then on, until a run commits.
        var opened = new List<Scripted>();
        DbClient db = Over(opened, AcrossShards(Conflict, Ok), config => config with { OptimisticRuns = 0 });
        int calls = 0;
        Assert.Equal(3, await db.TransactionAsync(async tx => { ++calls; await tx.QueryAsync(q); return calls; }));
        Assert.Equal([TxnKind.Exclusive, TxnKind.Optimistic, TxnKind.Optimistic], Kinds(opened.Single()));
        Assert.Equal(["BeginWith", "Rollback", "BeginWith", "Commit", "BeginWith", "Commit"], opened.Single().Asked);

        // Conflicting every time: 24 runs, the two before the lock and the
        // one at it among them, and then the conflict is thrown.
        opened.Clear();
        db = Over(opened, AcrossShards(Conflict));
        calls = 0;
        await Check.CodeAsync(ErrorCode.Conflict, () => db.TransactionAsync(async tx => { ++calls; await tx.QueryAsync(q); return calls; }));
        Assert.Equal(24, calls);
        TxnKind[] kinds = [TxnKind.Optimistic, TxnKind.Optimistic, TxnKind.Exclusive, .. Enumerable.Repeat(TxnKind.Optimistic, 21)];
        Assert.Equal(kinds, Kinds(opened.Single()));

        // The same where the conflict is a statement's, which the work lets through.
        opened.Clear();
        db = Over(opened, request => request switch
        {
            Request.BeginWith { Txn: TxnKind.Exclusive } => Answering("response.error.SeveralShards"),
            Request.BeginWith => Answering(Conflict),
            _ => Answering(Ok),
        });
        calls = 0;
        await Check.CodeAsync(ErrorCode.Conflict, () => db.TransactionAsync(async tx => { ++calls; await tx.QueryAsync(q); return calls; }));
        Assert.Equal(24, calls);
        Assert.Equal(kinds, Kinds(opened.Single()));

        // The same where the work answers the refusal with an exception of
        // its own: it is the transaction that was refused, whatever the
        // work makes of it.
        opened.Clear();
        db = Over(opened, AcrossShards(Conflict, Ok), config => config with { OptimisticRuns = 0 });
        calls = 0;
        Assert.Equal(3, await db.TransactionAsync(async tx =>
        {
            ++calls;
            try
            {
                await tx.QueryAsync(q);
            }
            catch (DbException e)
            {
                throw new InvalidOperationException("the work could not read", e);
            }
            return calls;
        }));
        Assert.Equal([TxnKind.Exclusive, TxnKind.Optimistic, TxnKind.Optimistic], Kinds(opened.Single()));

        // Refused for anything else, the run as the only writer ends it, as before.
        opened.Clear();
        db = Over(opened, request => Answering(request is Request.BeginWith ? "response.error.InvalidRequest" : Ok), config => config with { OptimisticRuns = 0 });
        calls = 0;
        await Check.CodeAsync(ErrorCode.InvalidRequest, () => db.TransactionAsync(async tx => { ++calls; await tx.QueryAsync(q); return calls; }));
        Assert.Equal(1, calls);
        Assert.Equal([TxnKind.Exclusive], Kinds(opened.Single()));
    }

    // optimistic_runs: how many runs a transaction gets beside the others.
    [Fact]
    public async Task HowManyRunsBesideTheOthersIsTheClientsToSay()
    {
        Query q = Query.Table("t").Planned();
        foreach ((int runs, TxnKind[] kinds) in new[]
        {
            (0, new[] { TxnKind.Exclusive }),
            (1, new[] { TxnKind.Optimistic, TxnKind.Exclusive }),
            (3, new[] { TxnKind.Optimistic, TxnKind.Optimistic, TxnKind.Optimistic, TxnKind.Exclusive }),
        })
        {
            var opened = new List<Scripted>();
            DbClient db = Over(opened, Commits([.. Enumerable.Repeat("response.error.Conflict", runs), "response.ok"]), config => config with { OptimisticRuns = runs });
            await db.TransactionAsync(tx => tx.QueryAsync(q));
            Assert.Equal(kinds, Kinds(opened.Single()));
        }
    }

    // A conflict a statement reported on a first run counts as one at the
    // commit does: once they are the rule, a transaction is not run beside
    // the others a second time, and most go straight to the lock.
    [Fact]
    public async Task ConflictsStatementsReportOnFirstRunsSendTransactionsToTheLock()
    {
        var opened = new List<Scripted>();
        // Every run beside the others is told of a conflict by its first
        // statement; a run as the only writer is not.
        DbClient db = Over(opened, request => request switch
        {
            Request.BeginWith { Txn: TxnKind.Optimistic } => Answering("response.error.Conflict"),
            Request.Commit or Request.Rollback => Answering("response.ok"),
            _ => Answering("response.rows.one"),
        });
        Query q = Query.Table("t").Planned();
        var expected = new List<TxnKind>();
        // While first runs have mostly committed, two runs beside the others.
        for (int n = 0; n < 3; n++)
        {
            await db.TransactionAsync(tx => tx.QueryAsync(q));
            expected.AddRange([TxnKind.Optimistic, TxnKind.Optimistic, TxnKind.Exclusive]);
        }
        // After several first runs that conflicted, one.
        await db.TransactionAsync(tx => tx.QueryAsync(q));
        expected.AddRange([TxnKind.Optimistic, TxnKind.Exclusive]);
        // Then one transaction in eight runs beside the others first, and the
        // others take the lock from the start.
        for (int n = 0; n < Pool.ProbeEvery; n++)
        {
            await db.TransactionAsync(tx => tx.QueryAsync(q));
            expected.AddRange(n == 0 ? [TxnKind.Optimistic, TxnKind.Exclusive] : [TxnKind.Exclusive]);
        }
        Assert.Equal(expected, Kinds(opened.Single()));
    }

    // A table of a sharded database is asked for with the number of
    // columns of its shard key, 0 for a reference table, and the database
    // itself with its number of shards. A shard key that is not the first
    // columns of the primary key is refused here, and nothing is sent.
    [Fact]
    public async Task TheTablesOfAShardedDatabaseAreAskedForWithTheirShardKey()
    {
        TableDef orders = new TableDef("orders").Column(new ColumnDef("customer", ColumnType.Int)).Column(new ColumnDef("n", ColumnType.Int)).PrimaryKey(["customer", "n"]);
        TableDef items = new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]);
        var opened = new List<Scripted>();
        DbClient db = Over(opened, Ok);
        await db.CreateShardedTableAsync(orders, ["customer"]);
        await db.CreateShardedTableAsync(orders, ["customer", "n"]);
        await db.CreateReferenceTableAsync(items);
        await db.Admin.CreateShardedDatabaseAsync("shop", "pw", 64);
        await db.Admin.CreateShardedDatabaseIfNotExistsAsync("shop", "pw", 64);
        await db.Admin.ShardDatabaseAsync("shop", 4, [("accounts", ["id"]), ("items", [])]);
        await db.Admin.ShardDatabaseAsync("shop", 8, []);
        Request[] expected =
        [
            new Request.Shard(new ShardRequest.CreateTable(orders.Spec, 1, false)),
            new Request.Shard(new ShardRequest.CreateTable(orders.Spec, 2, false)),
            new Request.Shard(new ShardRequest.CreateTable(items.Spec, 0, false)),
            new Request.Admin(new AdminRequest.CreateSharded("shop", "pw", 64, false)),
            new Request.Admin(new AdminRequest.CreateSharded("shop", "pw", 64, true)),
            new Request.Admin(new AdminRequest.Shard("shop", 4, [("accounts", ["id"]), ("items", [])])),
            new Request.Admin(new AdminRequest.Shard("shop", 8, [])),
        ];
        Assert.Equal(expected.Select(r => Describe.Hex(Codec.EncodeRequest(r))), opened.Single().Requests.Select(r => Describe.Hex(Codec.EncodeRequest(r))));

        var none = new List<Scripted>();
        DbClient unopened = Over(none, _ => throw new InvalidOperationException("nothing is to be sent"));
        DbException refused = await Check.CodeAsync(ErrorCode.InvalidRequest, () => unopened.CreateShardedTableAsync(orders, ["n"]));
        Assert.Equal("the shard key of table \"orders\" is the first columns of its primary key [\"customer\", \"n\"]: not [\"n\"]", refused.Message);
        await Check.CodeAsync(ErrorCode.InvalidRequest, () => unopened.CreateShardedTableAsync(orders, ["customer", "n", "item"]));
        await Check.CodeAsync(ErrorCode.InvalidRequest, () => unopened.CreateShardedTableAsync(orders, []));
        await Assert.ThrowsAsync<ArgumentOutOfRangeException>(() => unopened.Admin.CreateShardedDatabaseAsync("shop", "pw", -1));
        await Assert.ThrowsAsync<ArgumentOutOfRangeException>(() => unopened.Admin.ShardDatabaseAsync("shop", -1, []));
        Assert.Empty(none);
    }
}
