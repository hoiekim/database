// A transaction of a sharded database, on its shards, against a transport
// that stands in for the database and its shards.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Linq;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;
using Xunit;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

public sealed class AcrossTests
{
    /// <summary>The time a shard begins a transaction at when it is given none.</summary>
    private const long BegunAt = 1_700_000_000_000_000;

    private static readonly string At = $"at {BegunAt}";

    private const string Map = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n";

    private static TableDef Orders() =>
        new TableDef("orders").Column(new ColumnDef("customer", ColumnType.Int)).Column(new ColumnDef("n", ColumnType.Int))
            .Column(new ColumnDef("item", ColumnType.Int)).PrimaryKey(["customer", "n"]);

    private static TableDef Items() => new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("price", ColumnType.Int)).PrimaryKey(["id"]);

    /// <summary>
    /// The servers of the sharded database <c>shop</c>: each request after
    /// the greeting is noted as "<c>database request</c>", with what a
    /// transaction's requests carry: "shard begin at time", "shard commit
    /// shard:first byte of the ticket,...", the kind of a begin and a
    /// savepoint's name. A request named in <see cref="Errors"/> as
    /// "<c>database request</c>" is answered with that error.
    /// </summary>
    private sealed class Played
    {
        private readonly List<string> _log = [];

        public Dictionary<string, ErrorCode> Errors { get; } = [];

        /// <summary>The requests whose connection is lost in place of an answer, as a server that lets the database go closes it: once each.</summary>
        public HashSet<string> Closing { get; } = [];

        public string[] Noted()
        {
            lock (_log)
            {
                string[] noted = [.. _log];
                _log.Clear();
                return noted;
            }
        }

        public void Fail(string request, ErrorCode code)
        {
            lock (_log)
            {
                Errors[request] = code;
            }
        }

        public void Clear()
        {
            lock (_log)
            {
                Errors.Clear();
            }
        }

        public DbClient Client(int optimisticRuns = 2) =>
            DbClient.Lazy(new Config("", 0, "shop", "pw") { OptimisticRuns = optimisticRuns }, _ => Task.FromResult<ITransport>(new Transport(this)));

        private byte[] Answer(string database, Request request, bool noted = true)
        {
            // Begun with a statement: the statement, as it would be alone.
            Request? within = request switch
            {
                Request.BeginWith b => b.Statement,
                Request.Shard { Asked: ShardRequest.BeginWith b } => b.Statement,
                _ => null,
            };
            string? statement = within switch
            {
                null => null,
                Request.Query => "query",
                Request.Insert => "insert",
                Request.Update => "update",
                Request.Delete => "delete",
                _ => within.GetType().Name,
            };
            string asked = request switch
            {
                Request.Begin b => $"begin {b.Txn.ToString().ToLowerInvariant()}",
                Request.BeginWith b => $"begin_with {b.Txn.ToString().ToLowerInvariant()} {statement}",
                Request.Shard { Asked: ShardRequest.BeginWith b } => (b.At is long at ? $"shard begin_with at {at}" : "shard begin_with") + (statement is null ? "" : $" {statement}"),
                Request.Commit => "commit",
                Request.Rollback => "rollback",
                Request.Savepoint s => $"savepoint {s.Name}",
                Request.RollbackTo r => $"rollback_to {r.Name}",
                Request.Release r => $"release {r.Name}",
                Request.Query => "query",
                Request.Insert => "insert",
                Request.Update => "update",
                Request.Describe => "describe",
                Request.Shard { Asked: ShardRequest.Map } => "shard map",
                Request.Shard { Asked: ShardRequest.Begin b } => b.At is long at ? $"shard begin at {at}" : "shard begin",
                Request.Shard { Asked: ShardRequest.Seal } => "shard seal",
                Request.Shard { Asked: ShardRequest.Commit c } => "shard commit " + string.Join(",", c.Parts.Select(p => $"{p.Shard}:{p.Ticket[0]}")),
                _ => request.GetType().Name,
            };
            string named = request switch
            {
                Request.Begin => "begin",
                Request.BeginWith => "begin_with",
                Request.Shard { Asked: ShardRequest.BeginWith } => "shard begin_with",
                Request.Savepoint => "savepoint",
                Request.RollbackTo => "rollback_to",
                Request.Release => "release",
                Request.Shard { Asked: ShardRequest.Begin } => "shard begin",
                Request.Shard { Asked: ShardRequest.Commit } => "shard commit",
                _ => asked,
            };
            ErrorCode? error;
            lock (_log)
            {
                if (noted)
                {
                    _log.Add($"{database} {asked}");
                }
                if (Closing.Remove($"{database} {named}"))
                {
                    throw new System.IO.IOException("the connection closed");
                }
                error = Errors.TryGetValue($"{database} {named}", out ErrorCode code) ? code
                    : statement is not null && Errors.TryGetValue($"{database} {statement}", out ErrorCode failed) ? failed
                    : null;
            }
            if (error is ErrorCode refused)
            {
                return Framed(w =>
                {
                    w.U8(10);
                    w.U8((byte)refused);
                    w.Text($"refused by {database}");
                    w.U8(0);
                    w.U8(0);
                });
            }
            return request switch
            {
                Request.Shard { Asked: ShardRequest.Map } => Framed(w =>
                {
                    w.U8(8);
                    w.Text(Map);
                }),
                Request.Describe => Framed(w =>
                {
                    w.U8(4);
                    w.List(new[] { Orders().Spec, Items().Spec }, Codec.PutTable);
                }),
                Request.Shard { Asked: ShardRequest.Begin } => Framed(w =>
                {
                    w.U8(6);
                    w.Zigzag(BegunAt);
                }),
                Request.Shard { Asked: ShardRequest.BeginWith } => [.. Framed(w =>
                {
                    w.U8(6);
                    w.Zigzag(BegunAt);
                }),
                    .. Framed(w =>
                    {
                        w.U8(9);
                        w.Blob(Enumerable.Repeat((byte)(database[^1] - '0'), 16).ToArray());
                    }),
                    .. (within is null ? [] : Answer(database, within, noted: false))],
                Request.BeginWith => Answer(database, within!, noted: false),
                Request.Shard { Asked: ShardRequest.Seal } => Framed(w =>
                {
                    w.U8(9);
                    w.Blob(Enumerable.Repeat((byte)(database[^1] - '0'), 16).ToArray());
                }),
                Request.Query or Request.Insert or Request.Update or Request.Delete => Framed(w =>
                {
                    w.U8(3);
                    w.Flag(false);
                    w.Texts(["item"]);
                    w.Varint(1);
                    w.Flag(false);
                    w.Varint(1);
                    Codec.PutValue(w, 1L);
                }),
                _ => Framed(w => w.U8(1)),
            };
        }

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

        private sealed class Transport(Played played) : ITransport
        {
            private string _database = "";

            public Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame)
            {
                Request request = Describe.DecodeRequest(frame[4..].ToArray(), out _);
                if (request is Request.Hello hello)
                {
                    _database = hello.Database;
                    return Task.FromResult(Framed(w =>
                    {
                        w.U8(2);
                        w.U32(Protocol.Version);
                        w.Text(hello.Database.Contains("--", StringComparison.Ordinal) ? "database 0.2" : "database 0.2 (sharded)");
                    }));
                }
                if (request is Request.Ping)
                {
                    return Task.FromResult(Framed(w => w.U8(1)));
                }
                return Task.FromResult(played.Answer(_database, request));
            }

            public void Close()
            {
            }
        }
    }

    /// <summary>Customer 1's orders are in shard 2 of the four, and customer 2's in shard 1.</summary>
    private static Query Of(long customer) => Query.Table("orders").Key([customer, 1]);

    private static async Task Refused(ErrorCode code, Func<Task> work, string says = "")
    {
        DbException e = await Check.CodeAsync(code, work);
        Assert.Contains(says, e.Message, StringComparison.Ordinal);
    }

    [Fact]
    public async Task ATransactionBeginsOnEachShardItComesToAndCommitsOnOneThereAndOnSeveralThroughTheDatabase()
    {
        var s = new Played();
        await using DbClient db = s.Client();
        await db.PingAsync();
        // Begun, it has been sent nowhere.
        Transaction tx = await db.BeginOptimisticAsync();
        Assert.Equal(["shop shard map", "shop describe"], s.Noted());
        // Its first statement begins it on its shard, in the same round trip,
        // with no time: the one that shard answers is the transaction's
        // clock. Each further shard is begun at that time, and given the
        // savepoints that stand, oldest first, before anything else: then it
        // is begun on its own.
        await tx.QueryAsync(Of(1));
        await tx.SavepointAsync("a");
        await tx.SavepointAsync("b");
        await tx.ReleaseAsync("b");
        await tx.SavepointAsync("c");
        await tx.UpdateAsync(Update.Table("orders").Key([2, 1]).Set("item", 4));
        // What any shard answers goes to one it is on already.
        await tx.QueryAsync(Query.Table("items").Key([3]));
        await tx.RollbackToAsync("a");
        await tx.InsertAsync(Insert.Into("orders").Set("customer", 1).Set("n", 2).Set("item", 5));
        Assert.True(tx.Spans);
        // Each seals its part, and the database commits the parts by their tickets.
        await tx.CommitAsync();
        Assert.Equal(
        [
            "shop--2 shard begin_with query",
            "shop--2 savepoint a",
            "shop--2 savepoint b",
            "shop--2 release b",
            "shop--2 savepoint c",
            $"shop--1 shard begin_with {At}",
            "shop--1 savepoint a",
            "shop--1 savepoint c",
            "shop--1 update",
            "shop--2 query",
            "shop--2 rollback_to a",
            "shop--1 rollback_to a",
            "shop--2 insert",
            "shop--2 shard seal",
            "shop--1 shard seal",
            "shop shard commit 2:2,1:1",
        ], s.Noted());
        // On one shard it is that shard's transaction, and commits there.
        await db.TransactionAsync(t => t.QueryAsync(Of(1)));
        Assert.Equal(["shop--2 shard begin_with query", "shop--2 commit"], s.Noted());
        // A transaction that sent nothing has nothing to end.
        await (await db.BeginOptimisticAsync()).CommitAsync();
        Assert.Empty(s.Noted());
        // Rolled back, on each shard; a later shard is begun with its first
        // statement at the first shard's time.
        Transaction rolled = await db.BeginOptimisticAsync();
        await rolled.QueryAsync(Of(1));
        await rolled.QueryAsync(Of(2));
        await rolled.RollbackAsync();
        Assert.Equal(["shop--2 shard begin_with query", $"shop--1 shard begin_with {At} query", "shop--2 rollback", "shop--1 rollback"], s.Noted());
        await Refused(ErrorCode.TransactionAborted, () => rolled.QueryAsync(Of(1)));
        // A reading transaction is begun with Begin on each shard, and committed on each.
        tx = await db.BeginReadAsync();
        await tx.QueryAsync(Of(1));
        await tx.QueryAsync(Of(2));
        await tx.CommitAsync();
        Assert.Equal(["shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 commit", "shop--1 commit"], s.Noted());

        // The database's answer to the commit is the transaction's.
        s.Fail("shop shard commit", ErrorCode.Conflict);
        Transaction conflicting = await db.BeginOptimisticAsync();
        await conflicting.QueryAsync(Of(1));
        await conflicting.QueryAsync(Of(2));
        await Refused(ErrorCode.Conflict, () => conflicting.CommitAsync());
        Assert.True(conflicting.Conflicted);
        s.Clear();
        Assert.Equal(["shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"], s.Noted()[2..]);
        // A shard that cannot seal its part: the seals and the commit go at
        // once, the one that could not seal is rolled back, and the seal's
        // error is the transaction's, whatever the database answered.
        ShardMap map = ShardMap.Parse(Map, [Orders().Spec, Items().Spec]);
        long third = 3;
        while (map.ShardOf([third]) is 1 or 2)
        {
            third++;
        }
        s.Fail("shop--1 shard seal", ErrorCode.TransactionAborted);
        Transaction sealing = await db.BeginOptimisticAsync();
        await sealing.QueryAsync(Of(1));
        await sealing.QueryAsync(Of(2));
        await sealing.QueryAsync(Of(third));
        await Refused(ErrorCode.TransactionAborted, () => sealing.CommitAsync());
        s.Clear();
        uint? last = map.ShardOf([third]);
        // The rollback may come before another shard's seal: in any order.
        string[] asked = ["shop--2 shard seal", "shop--1 shard seal", $"shop--{last} shard seal", $"shop shard commit 2:2,1:1,{last}:{last}", "shop--1 rollback"];
        Assert.Equal(asked.Order(StringComparer.Ordinal), s.Noted()[3..].Order(StringComparer.Ordinal));
    }

    [Fact]
    public async Task ATransactionRefusesWhatItCannotRunOnItsShardsAndAfterAFailedStatementOnlyEnds()
    {
        var s = new Played();
        await using DbClient db = s.Client();
        await db.PingAsync();
        // The only writer of one shard is not the only writer of two: the
        // second is refused before it is sent anything, and the transaction
        // can then only end, with nothing of it taking effect.
        Transaction alone = await db.BeginAsync();
        await alone.QueryAsync(Of(1));
        await Refused(ErrorCode.SeveralShards, () => alone.QueryAsync(Of(2)), "one shard");
        await Refused(ErrorCode.TransactionAborted, () => alone.QueryAsync(Of(1)));
        await Refused(ErrorCode.TransactionAborted, () => alone.CommitAsync());
        Assert.Equal(["shop shard map", "shop describe", "shop--2 begin_with exclusive query", "shop--2 rollback"], s.Noted());

        // A statement that names no one shard is refused before any shard
        // hears of it, and the transaction can then only be rolled back, or
        // back to a savepoint made before.
        Transaction tx = await db.BeginOptimisticAsync();
        await tx.QueryAsync(Of(1));
        await tx.SavepointAsync("s");
        await Refused(ErrorCode.InvalidRequest, () => tx.QueryAsync(Query.Table("orders").Planned()), "names the shard key");
        await Refused(ErrorCode.TransactionAborted, () => tx.QueryAsync(Of(1)));
        await Refused(ErrorCode.TransactionAborted, () => tx.SavepointAsync("t"));
        await tx.RollbackToAsync("s");
        await tx.QueryAsync(Of(2));
        await Refused(ErrorCode.InvalidRequest, () => tx.CreateTableAsync(new TableDef("t").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"])), "outside a transaction");
        await Refused(ErrorCode.TransactionAborted, () => tx.CommitAsync());
        Assert.Equal(
        [
            "shop--2 shard begin_with query",
            "shop--2 savepoint s",
            "shop--2 rollback_to s",
            $"shop--1 shard begin_with {At}",
            "shop--1 savepoint s",
            "shop--1 query",
            "shop--2 rollback",
            "shop--1 rollback",
        ], s.Noted());
        // A statement a shard refuses does the same; in a transaction that
        // only reads, it leaves it reading.
        s.Fail("shop--2 update", ErrorCode.UniqueViolation);
        Transaction writing = await db.BeginOptimisticAsync();
        await Refused(ErrorCode.UniqueViolation, () => writing.UpdateAsync(Update.Table("orders").Key([1, 1]).Set("item", 1)));
        await Refused(ErrorCode.TransactionAborted, () => writing.CommitAsync());
        Transaction reading = await db.BeginReadAsync();
        await Refused(ErrorCode.UniqueViolation, () => reading.UpdateAsync(Update.Table("orders").Key([1, 1]).Set("item", 1)));
        await reading.QueryAsync(Of(1));
        await reading.CommitAsync();
        s.Clear();
        Assert.Equal(["shop--2 shard begin_with update", "shop--2 rollback", "shop--2 begin read", "shop--2 update", "shop--2 query", "shop--2 commit"], s.Noted());

        // A shard whose connection kept in the pool was closed by its server
        // (it was let go there, as a move does): the transaction is begun
        // there again on a new connection, and goes on.
        Transaction before = await db.BeginOptimisticAsync();
        await before.QueryAsync(Of(2));
        await before.RollbackAsync();
        s.Noted();
        lock (s)
        {
            s.Closing.Add("shop--1 shard begin_with");
        }
        Transaction again = await db.BeginOptimisticAsync();
        await again.QueryAsync(Of(2));
        await again.CommitAsync();
        Assert.Equal(["shop--1 shard begin_with query", "shop--1 shard begin_with query", "shop--1 commit"], s.Noted());
        // So does one begun on its own, where a savepoint stands.
        lock (s)
        {
            s.Closing.Add("shop--1 shard begin_with");
        }
        Transaction saved = await db.BeginOptimisticAsync();
        await saved.SavepointAsync("s");
        await saved.QueryAsync(Of(2));
        await saved.CommitAsync();
        Assert.Equal(["shop--1 shard begin_with", "shop--1 shard begin_with", "shop--1 savepoint s", "shop--1 query", "shop--1 commit"], s.Noted());

        // A shard that says the map is old: the map is read again, and the
        // transaction conflicts, to be run again by the map as it is now.
        s.Fail("shop--1 query", ErrorCode.WrongShard);
        Transaction moved = await db.BeginOptimisticAsync();
        await moved.QueryAsync(Of(1));
        await Refused(ErrorCode.Conflict, () => moved.QueryAsync(Of(2)));
        Assert.True(moved.Conflicted);
        await moved.RollbackAsync();
        s.Clear();
        Assert.Equal(["shop--2 shard begin_with query", $"shop--1 shard begin_with {At} query", "shop shard map", "shop describe", "shop--2 rollback", "shop--1 rollback"], s.Noted());
    }

    [Fact]
    public async Task TransactionRunsOneAcrossShardsAgainWhileItConflictsUpTo24RunsAndOneRefusedASecondShardBesideTheOthers()
    {
        var s = new Played();
        s.Fail("shop shard commit", ErrorCode.Conflict);
        int runs = 0;
        async Task<int> Across(Transaction tx)
        {
            runs++;
            await tx.QueryAsync(Of(1));
            await tx.QueryAsync(Of(2));
            return runs;
        }
        static bool Exclusive(string line) => line.Contains(" exclusive", StringComparison.Ordinal);
        await using (DbClient db = s.Client())
        {
            // Every run conflicts at its commit. One that came to two shards
            // is never run as the only writer: 24 runs, each beside the others.
            await Refused(ErrorCode.Conflict, () => db.TransactionAsync(Across));
            string[] log = s.Noted();
            Assert.Equal((24, 0, 24), (runs, log.Count(Exclusive), log.Count(line => line == "shop shard commit 2:2,1:1")));
            // One that conflicts and stays on one shard goes on to the write lock.
            s.Fail("shop--2 commit", ErrorCode.Conflict);
            runs = 0;
            await db.TransactionAsync(async tx =>
            {
                if (++runs == 3)
                {
                    s.Clear();
                }
                return await tx.QueryAsync(Of(1));
            });
            Assert.Equal((3, 1), (runs, s.Noted().Count(Exclusive)));
        }
        // Begun as the only writer, it is refused the second shard and run
        // beside the others: then committed once the commits stop conflicting.
        s.Fail("shop shard commit", ErrorCode.Conflict);
        await using DbClient writer = s.Client(0);
        runs = 0;
        await writer.TransactionAsync(tx =>
        {
            if (runs == 2)
            {
                s.Clear();
            }
            return Across(tx);
        });
        Assert.Equal(3, runs);
        Assert.Equal(
        [
            "shop--2 begin_with exclusive query",
            "shop--2 rollback",
            "shop--2 shard begin_with query",
            $"shop--1 shard begin_with {At} query",
            "shop--2 shard seal",
            "shop--1 shard seal",
            "shop shard commit 2:2,1:1",
            "shop--2 shard begin_with query",
            $"shop--1 shard begin_with {At} query",
            "shop--2 shard seal",
            "shop--1 shard seal",
            "shop shard commit 2:2,1:1",
        ], s.Noted().Where(line => Regex.IsMatch(line, "begin|commit|rollback|seal")).ToArray());
    }

    /// <summary>The requests of a transaction across shards are docs/PROTOCOL.md's bytes ("Requests of version 11, byte by byte").</summary>
    [Fact]
    public void TheRequestsOfATransactionAcrossShardsAreTheDocumentsBytes()
    {
        static string Bytes(ShardRequest asked) => Describe.Hex(Codec.EncodeRequest(new Request.Shard(asked), 1000));
        Assert.Equal("e8071706" + "00", Bytes(new ShardRequest.Begin(null)));
        Assert.Equal("e8071706" + "01" + "8080f28183898506", Bytes(new ShardRequest.Begin(BegunAt)));
        Assert.Equal("e8071707", Bytes(new ShardRequest.Seal()));
        byte[] first = Enumerable.Range(1, 16).Select(b => (byte)b).ToArray();
        byte[] second = Enumerable.Range(17, 16).Select(b => (byte)b).ToArray();
        Assert.Equal(
            "e807170802" + "0010" + "0102030405060708090a0b0c0d0e0f10" + "0310" + "1112131415161718191a1b1c1d1e1f20",
            Bytes(new ShardRequest.Commit([(0, first), (3, second)])));
        // "Requests of version 12, byte by byte": a shard begun with its
        // first statement, prepared as 7 and sent by its number alone.
        var statement = new Request.Prepared(7, null, [1L]);
        Assert.Equal("e807170d00" + "01" + "13070001" + "0302", Bytes(new ShardRequest.BeginWith(null, statement)));
        Assert.Equal("e807170d01" + "8080f28183898506" + "01" + "13070001" + "0302", Bytes(new ShardRequest.BeginWith(BegunAt, statement)));
        Assert.Equal("e807170d0000", Bytes(new ShardRequest.BeginWith(null, null)));
    }
}
