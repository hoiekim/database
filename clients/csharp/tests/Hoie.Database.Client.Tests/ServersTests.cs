// What an administrator does with servers of their own, against servers
// started for each test: the archive (base, archive, recover), a database
// held and moved to another server, a cluster's attach and detach, and a
// sharded database.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Sockets;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;
using Xunit;
using static Hoie.Database.Client.Expr;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

[Collection("server")]
public sealed class ServersTests
{
    private static Task<DbException> CodeAsync(ErrorCode expected, Func<Task> attempt) => Check.CodeAsync(expected, attempt);

    private static TableDef Events() =>
        new TableDef("events").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("body", ColumnType.Text).Default("")).PrimaryKey(["id"]);

    private static async Task<long[]> IdsAsync(Db db) => (await db.QueryAsync(Query.Table("events").Planned())).Column("id").Cast<long>().ToArray();

    /// <summary>Starts the servers, runs <paramref name="test"/> on them, and stops them whatever happens.</summary>
    private static async Task WithServersAsync(IEnumerable<Func<string, Task<Server>>> starts, Func<Server[], Task> test)
    {
        string path = ServerFixture.NeedServer();
        var started = new List<Server>();
        try
        {
            foreach (Func<string, Task<Server>> start in starts)
            {
                started.Add(await start(path));
            }
            await test([.. started]);
        }
        finally
        {
            foreach (Server server in started)
            {
                await server.StopAsync();
            }
        }
    }

    private static Func<string, Task<Server>> Plain => path => Server.StartAsync(path);

    /// <summary>
    /// Starts <paramref name="count"/> servers of one cluster, runs
    /// <paramref name="test"/> on them, and stops them whatever happens. What
    /// they share, the archive and the record of which server has which
    /// database, is a directory that is removed afterwards.
    /// </summary>
    private static async Task WithClusterAsync(int count, Func<Server[], Task> test)
    {
        string shared = Directory.CreateTempSubdirectory("database-csharp-cluster-").FullName;
        try
        {
            Directory.CreateDirectory(Path.Combine(shared, "archive"));
            Func<string, Task<Server>> node = path => Server.StartAsync(path, at => new Dictionary<string, string>
            {
                ["DATABASE_ARCHIVE"] = Path.Combine(shared, "archive"),
                ["DATABASE_CLUSTER"] = Path.Combine(shared, "cluster"),
                ["DATABASE_NODE"] = $"127.0.0.1:{at.Port}",
                ["DATABASE_IDLE_SECONDS"] = "0",
            });
            await WithServersAsync(Enumerable.Repeat(node, count), test);
        }
        finally
        {
            Directory.Delete(shared, recursive: true);
        }
    }

    // R-O8, R-O9: what the archive holds of a database is listed commit by
    // commit, and the database is restored from it to any of them.
    [Fact]
    public async Task ADatabaseIsRestoredFromTheArchiveToAMomentOfItsHistory()
    {
        Func<string, Task<Server>> archived = path => Server.StartAsync(path, at =>
        {
            string archive = Path.Combine(at.Dir, "archive");
            Directory.CreateDirectory(archive);
            return new Dictionary<string, string> { ["DATABASE_ARCHIVE"] = archive };
        });
        await WithServersAsync([archived, Plain], async servers =>
        {
            Server server = servers[0];
            await using DbClient admin = await server.AdminAsync();
            DbClient db = await server.ClientAsync("shop");
            await db.CreateTableAsync(new TableDef("orders").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("item", ColumnType.Text)).PrimaryKey(["id"]));
            for (int id = 0; id < 10; id++)
            {
                await db.InsertAsync(Insert.Into("orders").Set("id", id).Set("item", "tea"));
            }
            await admin.Admin.CheckpointAsync();
            Timestamp beforeDelete = await db.NowAsync();
            await db.DeleteAsync(Delete.From("orders").Planned().Filter(Col("id").Ge(5)));
            await admin.Admin.CheckpointAsync();
            string based = await admin.Admin.BaseAsync(["shop"]);
            Assert.Contains("shop", based, StringComparison.Ordinal);
            Assert.False(string.IsNullOrWhiteSpace(await admin.Admin.BaseAsync()));

            // Each commit is listed with its position: the moment before the
            // rows are deleted is the commit before the delete.
            string listed = await admin.Admin.ArchiveAsync("shop", commits: true);
            string[] positions = listed.Split('\n').Where(line => line.Contains(" bytes", StringComparison.Ordinal) && !line.Contains("base", StringComparison.Ordinal)).Select(line => line.Split(' ', StringSplitOptions.RemoveEmptyEntries)[0]).ToArray();
            Assert.True(positions.Length >= 12, listed);
            string[] at = positions[^2].Split(':');
            Moment before = new Moment.Position(ulong.Parse(at[0], System.Globalization.CultureInfo.InvariantCulture), ulong.Parse(at[1], System.Globalization.CultureInfo.InvariantCulture));
            // Without the commits, the report is shorter.
            Assert.True((await admin.Admin.ArchiveAsync("shop")).Length < listed.Length);
            Assert.False(string.IsNullOrEmpty(await admin.Admin.ArchiveAsync()));

            // Only the administrator restores; not over a database unasked;
            // not to a name without a password; not from a history that is
            // not there.
            await CodeAsync(ErrorCode.AccessDenied, () => db.Admin.RecoverAsync("shop", before, "shop", true, ""));
            await CodeAsync(ErrorCode.AlreadyExists, () => admin.Admin.RecoverAsync("shop", before, "shop", false, ""));
            Assert.Contains("no password yet", (await Assert.ThrowsAsync<DbException>(() => admin.Admin.RecoverAsync("shop", before, "copy", false, ""))).Message, StringComparison.Ordinal);
            await CodeAsync(ErrorCode.NotFound, () => admin.Admin.RecoverAsync("none", before, "copy", false, Server.Password));
            Assert.Equal(["shop"], await admin.Admin.ListDatabasesAsync());

            // To each kind of moment, as a new database.
            Assert.Contains("restored from", await admin.Admin.RecoverAsync("shop", Moment.Latest, "latest", false, Server.Password), StringComparison.Ordinal);
            await admin.Admin.RecoverAsync("shop", Moment.At(beforeDelete), "then", false, Server.Password);
            await admin.Admin.RecoverAsync("shop", before, "position", false, Server.Password);
            foreach ((string name, int rows) in new[] { ("latest", 5), ("then", 10), ("position", 10) })
            {
                await using DbClient copy = await DbClient.ConnectAsync(server.Config(name));
                Assert.Equal(rows, (await copy.QueryAsync(Query.Table("orders").Planned())).Count);
            }

            // Restored over itself: connections to the old one are told, and
            // a new one, with the password the database had, finds the ten rows.
            await admin.Admin.RecoverAsync("shop", before, "shop", true, "");
            await CodeAsync(ErrorCode.Unavailable, () => db.QueryAsync(Query.Table("orders").Planned()));
            await using DbClient again = await DbClient.ConnectAsync(server.Config("shop"));
            Assert.Equal(10, (await again.QueryAsync(Query.Table("orders").Planned())).Count);
            db.Close();

            // A server without an archive says so.
            await using DbClient plain = await servers[1].AdminAsync();
            Assert.Contains("DATABASE_ARCHIVE", (await Assert.ThrowsAsync<DbException>(() => plain.Admin.BaseAsync())).Message, StringComparison.Ordinal);
        });
    }

    // R-O15: a held database takes no write until it is let go of, and goes
    // on answering reads.
    [Fact]
    public async Task AHeldDatabaseTakesNoWriteUntilItIsLetGo()
    {
        await WithServersAsync([Plain], async servers =>
        {
            Server server = servers[0];
            DbClient db = await server.ClientAsync("shop");
            await db.CreateTableAsync(Events());
            await db.InsertAsync(Insert.Into("events").Set("id", 1));
            await using DbClient admin = await server.AdminAsync();
            Held held = await admin.Admin.HoldAsync("shop");
            Assert.Equal("shop", held.Name);

            var refused = await CodeAsync(ErrorCode.Unavailable, () => db.InsertAsync(Insert.Into("events").Set("id", 3)));
            Assert.Contains("being moved", refused.Message, StringComparison.Ordinal);
            await CodeAsync(ErrorCode.Unavailable, () => db.BatchAsync(new Batch().Add(Insert.Into("events").Set("id", 4))));
            await CodeAsync(ErrorCode.Unavailable, () => db.Roles.CreateAsync("reader", "role-password"));
            Assert.Equal(new long[] { 1L }, await IdsAsync(db));

            // One holder at a time, and only the administrator.
            await using DbClient other = await server.AdminAsync();
            await CodeAsync(ErrorCode.Unavailable, () => other.Admin.HoldAsync("shop"));
            await CodeAsync(ErrorCode.AccessDenied, () => db.Admin.HoldAsync("shop"));
            await CodeAsync(ErrorCode.NotFound, () => admin.Admin.HoldAsync("nothing"));

            // Let go of, by closing its connection: the server takes writes
            // again once it has seen the connection close.
            await held.DisposeAsync();
            Assert.Throws<DbException>(() => held.DropDatabaseAsync().GetAwaiter().GetResult());
            bool taken = false;
            for (int tries = 0; tries < 500 && !taken; tries++)
            {
                try
                {
                    await db.InsertAsync(Insert.Into("events").Set("id", 3));
                    taken = true;
                }
                catch (DbException e) when (e.Code == ErrorCode.Unavailable)
                {
                    await Task.Delay(10);
                }
            }
            Assert.True(taken, "a database let go of takes writes again");
            Assert.Equal(new long[] { 1L, 3L }, await IdsAsync(db));
            // And can be held again.
            (await other.Admin.HoldAsync("shop")).Release();
            db.Close();
        });
    }

    // R-O15: a database moves to another server with everything it holds,
    // in pieces passed on one at a time; a move that cannot be made moves
    // nothing.
    [Fact]
    public async Task ADatabaseMovesWithEverythingItHolds()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            await using DbClient source = await from.AdminAsync(), destination = await to.AdminAsync();
            DbClient stays = await from.ClientAsync("stays");
            await stays.CreateTableAsync(Events());
            await stays.InsertAsync(Insert.Into("events").Set("id", 7));

            DbClient shop = await from.ClientAsync("shop");
            await shop.CreateTableAsync(new TableDef("orders").Column(new ColumnDef("id", ColumnType.Int).AutoIncrement()).Column(new ColumnDef("item", ColumnType.Text)).PrimaryKey(["id"]).Index(new IndexDef("orders_item").On(["item"])));
            foreach (string item in new[] { "tea", "milk", "bread" })
            {
                await shop.InsertAsync(Insert.Into("orders").Set("item", item));
            }
            await shop.DeleteAsync(Delete.From("orders").Key([3]));
            await shop.Roles.CreateAsync("reporting", "role-password");
            await shop.Roles.GrantAsync("reporting", Rights.Read, "orders");
            // Several megabytes, which the dump gives in many pieces.
            await shop.CreateTableAsync(Events());
            string body = new('x', 4000);
            for (int chunk = 0; chunk < 10; chunk++)
            {
                Insert insert = Insert.Into("events").Columns(["id", "body"]);
                for (int n = 0; n < 100; n++)
                {
                    insert = insert.Values([(chunk * 100) + n, body]);
                }
                await shop.InsertAsync(insert);
            }

            long bytes = await Admin.MoveDatabaseAsync(source, destination, "shop");
            Assert.True(bytes > 4_000_000, $"{bytes}");
            Assert.Equal(["stays"], await source.Admin.ListDatabasesAsync());
            Assert.Equal(["shop"], await destination.Admin.ListDatabasesAsync());
            await destination.Admin.CheckAsync();

            // The client that was connected is told so, once.
            await CodeAsync(ErrorCode.Unavailable, () => shop.QueryAsync(Query.Table("orders").Planned()));
            await CodeAsync(ErrorCode.AccessDenied, () => shop.QueryAsync(Query.Table("orders").Planned()));
            shop.Close();
            await using DbClient moved = await DbClient.ConnectAsync(to.Config("shop"));
            Assert.Equal(["tea", "milk"], (await moved.QueryAsync(Query.Table("orders").Planned())).Column("item"));
            Assert.Equal(["milk"], (await moved.QueryAsync(Query.Table("orders").Index("orders_item", KeyRange.Eq(["milk"])))).Column("item"));
            Assert.Equal(1000, (await moved.QueryAsync(Query.Table("events").Planned())).Count);
            // The counter goes on from where it was, past the row that was deleted.
            Assert.Equal(4L, (await moved.InsertAsync(Insert.Into("orders").Set("item", "jam").Returning(["id"]))).One()["id"]);
            // The role came too, with its password and its rights.
            await using DbClient reporting = await DbClient.ConnectAsync(to.Config("shop", "role-password") with { Role = "reporting" });
            Assert.Equal(3, (await reporting.QueryAsync(Query.Table("orders").Planned())).Count);
            await CodeAsync(ErrorCode.AccessDenied, () => reporting.InsertAsync(Insert.Into("orders").Set("item", "x")));
            // What was not moved is where it was, untouched.
            Assert.Equal(new long[] { 7L }, await IdsAsync(stays));

            // The destination has a database of that name: it is not replaced.
            var refused = await CodeAsync(ErrorCode.AlreadyExists, () => Admin.MoveDatabaseAsync(destination, destination, "shop"));
            Assert.Contains("nothing was moved", refused.Message, StringComparison.Ordinal);
            DbClient again = await from.ClientAsync("shop");
            await again.CreateTableAsync(Events());
            await CodeAsync(ErrorCode.AlreadyExists, () => Admin.MoveDatabaseAsync(source, destination, "shop"));
            // A database the source does not have.
            await CodeAsync(ErrorCode.NotFound, () => Admin.MoveDatabaseAsync(source, destination, "nothing"));
            // A database's own password moves nothing.
            await CodeAsync(ErrorCode.AccessDenied, () => Admin.MoveDatabaseAsync(stays, destination, "stays"));
            // Both are as they were, and the source takes writes.
            await again.InsertAsync(Insert.Into("events").Set("id", 2));
            Assert.Equal(new long[] { 2L }, await IdsAsync(again));
            Assert.Equal(1000, (await moved.QueryAsync(Query.Table("events").Planned())).Count);
            Assert.Equal(["shop", "stays"], (await source.Admin.ListDatabasesAsync()).Order());
            again.Close();
            stays.Close();
        });
    }

    // R-O15: a move the caller cancels once the destination holds all of
    // it still ends as a move does, not in a copy at the destination and the
    // source taking writes again. The source's drop is held on the way to it
    // until the caller has cancelled.
    [Fact]
    public async Task AMoveCancelledOnceTheCopyIsWholeStillEnds()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            DbClient shop = await from.ClientAsync("shop");
            await shop.CreateTableAsync(Events());
            await shop.InsertAsync(Insert.Into("events").Set("id", 1));
            shop.Close();

            Config direct = from.Config();
            byte[] drop = Codec.EncodeRequest(new Request.Admin(new AdminRequest.DropDatabase("shop", false)), Durations.Millis(direct.StatementTimeout));
            await using var gate = Gate.Holding(direct.Port, drop);
            await using DbClient source = await DbClient.ConnectAsync(direct with { Port = gate.Port }), destination = await to.AdminAsync();
            using var cancel = new CancellationTokenSource();
            Task<long> moving = Admin.MoveDatabaseAsync(source, destination, "shop", cancel.Token);
            if (await Task.WhenAny(gate.Seen, moving) == moving)
            {
                await moving;
                Assert.Fail("the move ended before it asked the source to drop the database");
            }
            // The copy is whole, and the source is being asked to drop it.
            Assert.Equal(["shop"], await destination.Admin.ListDatabasesAsync());
            cancel.Cancel();
            gate.Release();

            Assert.True(await moving > 0);
            Assert.Empty(await source.Admin.ListDatabasesAsync());
            await using DbClient moved = await DbClient.ConnectAsync(to.Config("shop"));
            Assert.Equal(new long[] { 1L }, await IdsAsync(moved));
        });
    }

    /// <summary>A database "shop" of several megabytes, which a dump gives in many pieces.</summary>
    private static async Task BigShopAsync(Server server)
    {
        DbClient shop = await server.ClientAsync("shop");
        await shop.CreateTableAsync(Events());
        string body = new('x', 4000);
        for (int chunk = 0; chunk < 10; chunk++)
        {
            Insert insert = Insert.Into("events").Columns(["id", "body"]);
            for (int n = 0; n < 100; n++)
            {
                insert = insert.Values([(chunk * 100) + n, body]);
            }
            await shop.InsertAsync(insert);
        }
        shop.Close();
    }

    /// <summary>Waits until <paramref name="done"/>, failing if <paramref name="moving"/> ends first.</summary>
    private static async Task UntilAsync(Func<bool> done, Task moving, string what)
    {
        while (!done())
        {
            if (moving.IsCompleted)
            {
                await moving;
                Assert.Fail($"the move ended before {what}");
            }
            await Task.Delay(10);
        }
    }

    private static bool Restoring(Server server) =>
        Directory.EnumerateFileSystemEntries(server.Dir, "*--restoring*", SearchOption.AllDirectories).Any();

    /// <summary>
    /// The dump in pieces of 64 KiB, each given in the same memory, which is
    /// written over for the next; <paramref name="ended"/> is called before
    /// the pieces end.
    /// </summary>
    private static async IAsyncEnumerable<ReadOnlyMemory<byte>> SharedPiecesAsync(byte[] dump, Func<Task> ended)
    {
        byte[] shared = new byte[64 * 1024];
        for (int at = 0; at < dump.Length; at += shared.Length)
        {
            int n = Math.Min(shared.Length, dump.Length - at);
            dump.AsSpan(at, n).CopyTo(shared);
            yield return shared.AsMemory(0, n);
            await Task.Yield();
        }
        await ended();
    }

    // R-O1: a restore cancelled once every piece of the dump has been given,
    // before its last bytes and its end are sent, loads nothing, on a server
    // that puts a whole dump in place when its connection closes (up to
    // 0.1.8) as on one that waits for the end; and pieces given in the same
    // memory, one after the other, are restored as they were given.
    [Fact]
    public async Task ARestoreCancelledBeforeItsEndLoadsNothing()
    {
        await WithServersAsync([Plain], async servers =>
        {
            Server server = servers[0];
            await BigShopAsync(server);
            await using DbClient admin = await server.AdminAsync();
            var buffer = new MemoryStream();
            await admin.Admin.DumpAsync(buffer, ["shop"]);
            byte[] dump = buffer.ToArray();
            await admin.Admin.DropDatabaseAsync("shop");

            using var cancel = new CancellationTokenSource();
            Task restoring = admin.Admin.RestoreAsync(SharedPiecesAsync(dump, async () =>
            {
                // Every piece but the last has reached the server, which loads them.
                while (!Restoring(server))
                {
                    await Task.Delay(10);
                }
                cancel.Cancel();
            }), cancellationToken: cancel.Token);
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => restoring);
            // The server's loader ends once the connection has closed.
            while (Restoring(server))
            {
                await Task.Delay(10);
            }
            Assert.Empty(await admin.Admin.ListDatabasesAsync());

            await admin.Admin.RestoreAsync(SharedPiecesAsync(dump, () => Task.CompletedTask));
            await using DbClient shop = await DbClient.ConnectAsync(server.Config("shop"));
            Assert.Equal(Enumerable.Range(0, 1000).Select(id => (long)id), await IdsAsync(shop));
        });
    }

    // R-O15: a move the caller cancels once the destination has been asked
    // to end the restore still ends as a move does: the destination may
    // have the database from then on, so the end is not taken back and the
    // source is dropped too. The end of the restore is held on its way to
    // the destination until the caller has cancelled.
    [Fact]
    public async Task AMoveCancelledAsTheDestinationEndsTheCopyStillEnds()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            await BigShopAsync(from);

            Config there = to.Config();
            byte[] end = Codec.EncodeRequest(new Request.Admin(new AdminRequest.RestoreEnd()), Durations.Millis(there.StatementTimeout));
            await using var gate = Gate.Holding(there.Port, end);
            await using DbClient source = await from.AdminAsync(), destination = await DbClient.ConnectAsync(there with { Port = gate.Port });
            using var cancel = new CancellationTokenSource();
            Task<long> moving = Admin.MoveDatabaseAsync(source, destination, "shop", cancel.Token);
            if (await Task.WhenAny(gate.Seen, moving) == moving)
            {
                await moving;
                Assert.Fail("the move ended before it asked the destination to end the restore");
            }
            cancel.Cancel();
            gate.Release();

            Assert.True(await moving > 4_000_000);
            Assert.Empty(await source.Admin.ListDatabasesAsync());
            Assert.Equal(["shop"], await destination.Admin.ListDatabasesAsync());
            await using DbClient moved = await DbClient.ConnectAsync(to.Config("shop"));
            Assert.Equal(1000, (await moved.QueryAsync(Query.Table("events").Planned())).Count);
        });
    }

    // R-O15: a move the caller cancels while the destination has all but the
    // last piece of the dump leaves nothing there: the last piece and the
    // end are passed on only after the token is looked at, once the source
    // has given all of it, so neither a server that waits for the end nor
    // one that put a whole dump in place when its connection closed (up to
    // 0.1.8) keeps it. The source's last answer to the dump is held on its
    // way back until the caller has cancelled.
    [Fact]
    public async Task AMoveCancelledBeforeTheDestinationHasTheEndLeavesNothingThere()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            await BigShopAsync(from);

            Config here = from.Config(), there = to.Config();
            // The bytes of the dump: those the source gave, each in a Chunk
            // (9) of its answers, until the Ok (1) that ends them; and those
            // passed on to the destination, each in a request to load them.
            bool dumping = false;
            await using var sourceGate = new Gate(
                here.Port,
                answer: frame => (dumping |= frame[0] == 9) && frame is [1],
                counted: (request, frame) => !request && frame[0] == 9 ? ((Response.Chunk)Codec.DecodeResponse(frame)).Bytes.Length : 0);
            byte[] empty = Codec.EncodeRequest(new Request.Admin(new AdminRequest.RestoreChunk(ReadOnlyMemory<byte>.Empty)), Durations.Millis(there.StatementTimeout));
            // All of it but the length of the bytes, which is the last byte here.
            byte[] head = empty[..^1];
            long Loaded(bool request, byte[] frame)
            {
                if (!request || !frame.AsSpan().StartsWith(head))
                {
                    return 0;
                }
                int at = head.Length;
                while ((frame[at++] & 0x80) != 0)
                {
                }
                return frame.Length - at;
            }
            await using var destinationGate = new Gate(there.Port, counted: Loaded);
            await using DbClient source = await DbClient.ConnectAsync(here with { Port = sourceGate.Port }), destination = await DbClient.ConnectAsync(there with { Port = destinationGate.Port });
            using var cancel = new CancellationTokenSource();
            Task<long> moving = Admin.MoveDatabaseAsync(source, destination, "shop", cancel.Token);
            await UntilAsync(() => sourceGate.Seen.IsCompleted, moving, "the source gave all of the dump");
            // All of it has left the source; the destination is given all but
            // its last piece, and loads it.
            (long total, long last) = (sourceGate.Count, sourceGate.Last);
            Assert.True(total > 4_000_000 && last < total, $"{total} {last}");
            await UntilAsync(() => destinationGate.Count >= total - last, moving, "the destination had all but the last piece");
            // The end waits for the source's Ok, which is held: it does not
            // come, however long this looks. (The second is only how long a
            // move that passed it on early has to show it.)
            DateTime until = DateTime.UtcNow.AddSeconds(1);
            while (destinationGate.Count < total && DateTime.UtcNow < until)
            {
                await Task.Delay(10);
            }
            Assert.True(destinationGate.Count < total, $"{destinationGate.Count} of {total}");
            await UntilAsync(() => Restoring(to), moving, "the destination began loading it");
            cancel.Cancel();
            sourceGate.Release();

            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => moving);
            // The destination's loader ends once its connection has closed.
            await destinationGate.Closed;
            while (Restoring(to))
            {
                await Task.Delay(10);
            }
            await using DbClient direct = await to.AdminAsync();
            Assert.Empty(await direct.Admin.ListDatabasesAsync());
            // The source has it whole, and takes writes again.
            await using DbClient shop = await DbClient.ConnectAsync(from.Config("shop"));
            await shop.InsertAsync(Insert.Into("events").Set("id", 5000));
            Assert.Equal(1001, (await shop.QueryAsync(Query.Table("events").Planned())).Count);
        });
    }

    // R-O15: a move whose dump fails once all of its bytes have left the
    // source leaves nothing at the destination: the restore stops before
    // the last of them and its end. The connection to the source is cut as
    // the Ok that ends the dump is on its way.
    [Fact]
    public async Task AMoveWhoseDumpFailsAtItsEndLeavesNothingThere()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            await BigShopAsync(from);

            Config here = from.Config();
            bool dumping = false;
            await using var gate = new Gate(here.Port, answer: frame => (dumping |= frame[0] == 9) && frame is [1]);
            await using DbClient source = await DbClient.ConnectAsync(here with { Port = gate.Port }), destination = await to.AdminAsync();
            Task<long> moving = Admin.MoveDatabaseAsync(source, destination, "shop");
            await UntilAsync(() => gate.Seen.IsCompleted, moving, "the source gave all of the dump");
            await UntilAsync(() => Restoring(to), moving, "the destination began loading it");
            gate.Cut();

            var failed = await CodeAsync(ErrorCode.Connection, () => moving);
            Assert.Contains("the source did not give it whole", failed.Message, StringComparison.Ordinal);
            // The destination's loader ends once its connection has closed.
            while (Restoring(to))
            {
                await Task.Delay(10);
            }
            Assert.Empty(await destination.Admin.ListDatabasesAsync());
            await using DbClient shop = await DbClient.ConnectAsync(from.Config("shop"));
            await shop.InsertAsync(Insert.Into("events").Set("id", 5000));
            Assert.Equal(1001, (await shop.QueryAsync(Query.Table("events").Planned())).Count);
        });
    }

    // R-O15: the connection to the destination lost once it was asked to
    // end the restore: the destination may have put the database in place,
    // the source takes writes again, and the error says what to look at.
    // The end reaches the destination, which puts the database in place and
    // answers; its answer is held on the way back, and the connection cut.
    [Fact]
    public async Task AMoveThatLosesTheDestinationAtTheEndSaysWhatToLookAt()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            await BigShopAsync(from);

            Config there = to.Config();
            byte[] end = Codec.EncodeRequest(new Request.Admin(new AdminRequest.RestoreEnd()), Durations.Millis(there.StatementTimeout));
            // Set as the end is passed on, before the destination can answer it.
            bool ended = false;
            await using var gate = new Gate(
                there.Port,
                request: frame =>
                {
                    ended |= frame.AsSpan().SequenceEqual(end);
                    return false;
                },
                answer: frame => ended && frame is [1]);
            await using DbClient source = await from.AdminAsync(), destination = await DbClient.ConnectAsync(there with { Port = gate.Port });
            Task<long> moving = Admin.MoveDatabaseAsync(source, destination, "shop");
            await UntilAsync(() => gate.Seen.IsCompleted, moving, "the destination answered the end of the restore");
            gate.Cut();

            var lost = await CodeAsync(ErrorCode.Connection, () => moving);
            Assert.StartsWith("database \"shop\" was not moved: the connection to the destination was lost (", lost.Message, StringComparison.Ordinal);
            Assert.EndsWith("); it takes writes again here; if the destination now has \"shop\" (`database list` there), drop it there", lost.Message, StringComparison.Ordinal);
            // The source takes writes again.
            await using DbClient shop = await DbClient.ConnectAsync(from.Config("shop"));
            await shop.InsertAsync(Insert.Into("events").Set("id", 5000));
            // And the destination has its copy, as the error warns.
            await using DbClient direct = await to.AdminAsync();
            Assert.Equal(["shop"], await direct.Admin.ListDatabasesAsync());
            await using DbClient copy = await DbClient.ConnectAsync(to.Config("shop"));
            Assert.Equal(1000, (await copy.QueryAsync(Query.Table("events").Planned())).Count);
        });
    }

    // R-O15: a connection to the destination lost during the restore. The
    // move cannot tell from here whether the restore's end reached the
    // destination, which then put the database in place, so it says what to
    // look at; this one is cut before the end, and the destination has none.
    [Fact]
    public async Task AMoveWhoseConnectionToTheDestinationIsLostSaysWhatToLookAt()
    {
        await WithServersAsync([Plain, Plain], async servers =>
        {
            (Server from, Server to) = (servers[0], servers[1]);
            DbClient shop = await from.ClientAsync("shop");
            await shop.CreateTableAsync(Events());
            string body = new('x', 4000);
            Insert insert = Insert.Into("events").Columns(["id", "body"]);
            for (int id = 0; id < 100; id++)
            {
                insert = insert.Values([id, body]);
            }
            await shop.InsertAsync(insert);

            // The destination reached through a forwarder that cuts a
            // connection once it has carried 64 KiB to the server: part way
            // through the dump of 400 KB, and long after the greeting.
            Config there = to.Config();
            await using var forwarder = new Forwarder(there.Port, 64 << 10);
            await using DbClient source = await from.AdminAsync(), destination = await DbClient.ConnectAsync(there with { Port = forwarder.Port });

            var lost = await CodeAsync(ErrorCode.Connection, () => Admin.MoveDatabaseAsync(source, destination, "shop"));
            Assert.StartsWith("database \"shop\" was not moved: the connection to the destination was lost (", lost.Message, StringComparison.Ordinal);
            Assert.EndsWith("); it takes writes again here; if the destination now has \"shop\" (`database list` there), drop it there", lost.Message, StringComparison.Ordinal);
            // It is here, taking writes once the source has seen the holding
            // connection close; and cut before its end, the restore kept
            // nothing there.
            DateTime deadline = DateTime.UtcNow + TimeSpan.FromSeconds(30);
            while (true)
            {
                try
                {
                    await shop.InsertAsync(Insert.Into("events").Set("id", 100));
                    break;
                }
                catch (DbException e) when (e.Code == ErrorCode.Unavailable && DateTime.UtcNow < deadline)
                {
                    await Task.Delay(5);
                }
            }
            Assert.Equal(101, (await IdsAsync(shop)).Length);
            await using DbClient direct = await to.AdminAsync();
            Assert.Empty(await direct.Admin.ListDatabasesAsync());
            shop.Close();
        });
    }

    /// <summary>
    /// A forwarder in front of a server that carries each connection's
    /// bytes both ways until it has carried <c>limit</c> bytes to the
    /// server, and then closes both directions, as a network cut leaves them.
    /// </summary>
    private sealed class Forwarder : IAsyncDisposable
    {
        private readonly TcpListener _listener = new(IPAddress.Loopback, 0);
        private readonly int _target;
        private readonly int _limit;
        private readonly List<TcpClient> _open = [];
        private readonly Task _accepting;

        public Forwarder(int target, int limit)
        {
            _target = target;
            _limit = limit;
            _listener.Start();
            _accepting = AcceptAsync();
        }

        public int Port => ((IPEndPoint)_listener.LocalEndpoint).Port;

        private async Task AcceptAsync()
        {
            try
            {
                while (true)
                {
                    TcpClient client = await _listener.AcceptTcpClientAsync();
                    var server = new TcpClient();
                    await server.ConnectAsync(IPAddress.Loopback, _target);
                    lock (_open)
                    {
                        _open.Add(client);
                        _open.Add(server);
                    }
                    _ = CarryAsync(client, server);
                }
            }
            catch (Exception e) when (e is SocketException or ObjectDisposedException or InvalidOperationException)
            {
                // Stopped.
            }
        }

        private async Task CarryAsync(TcpClient client, TcpClient server)
        {
            NetworkStream fromClient = client.GetStream(), toServer = server.GetStream();
            Task back = server.GetStream().CopyToAsync(client.GetStream());
            try
            {
                byte[] buffer = new byte[8192];
                int carried = 0;
                while (carried < _limit)
                {
                    int n = await fromClient.ReadAsync(buffer);
                    if (n == 0)
                    {
                        break;
                    }
                    await toServer.WriteAsync(buffer.AsMemory(0, n));
                    carried += n;
                }
            }
            catch (Exception e) when (e is IOException or ObjectDisposedException or SocketException)
            {
                // One side closed.
            }
            finally
            {
                // Both ways closed.
                client.Dispose();
                server.Dispose();
                try
                {
                    await back;
                }
                catch (Exception e) when (e is IOException or ObjectDisposedException or SocketException)
                {
                    // Closed under it.
                }
            }
        }

        public async ValueTask DisposeAsync()
        {
            _listener.Stop();
            await _accepting;
            lock (_open)
            {
                foreach (TcpClient open in _open)
                {
                    open.Dispose();
                }
            }
        }
    }

    /// <summary>
    /// A proxy in front of a server that passes everything on, except that
    /// it holds the first request for which <c>request</c> is true, or the
    /// first answer for which <c>answer</c> is true (each a frame's
    /// payload), until <see cref="Release"/>. It adds up what <c>counted</c>
    /// (told whether the frame is a request) makes of each frame it passed,
    /// and keeps the last that was not 0.
    /// </summary>
    private sealed class Gate : IAsyncDisposable
    {
        private readonly TcpListener _listener = new(IPAddress.Loopback, 0);
        private readonly int _target;
        private readonly Func<byte[], bool>? _request;
        private readonly Func<byte[], bool>? _answer;
        private readonly Func<bool, byte[], long>? _counted;
        private readonly TaskCompletionSource _seen = new(TaskCreationOptions.RunContinuationsAsynchronously);
        private readonly TaskCompletionSource _release = new(TaskCreationOptions.RunContinuationsAsynchronously);
        private readonly TaskCompletionSource _closed = new(TaskCreationOptions.RunContinuationsAsynchronously);
        private readonly List<TcpClient> _open = [];
        private readonly Task _accepting;
        private int _caught;
        private long _count;
        private long _last;

        public Gate(int target, Func<byte[], bool>? request = null, Func<byte[], bool>? answer = null, Func<bool, byte[], long>? counted = null)
        {
            _target = target;
            _request = request;
            _answer = answer;
            _counted = counted;
            _listener.Start();
            _accepting = AcceptAsync();
        }

        /// <summary>A gate that holds the first request equal to <paramref name="held"/>.</summary>
        public static Gate Holding(int target, byte[] held) => new(target, request: frame => frame.AsSpan().SequenceEqual(held));

        public int Port => ((IPEndPoint)_listener.LocalEndpoint).Port;

        /// <summary>Done once the frame has arrived, and not passed on.</summary>
        public Task Seen => _seen.Task;

        /// <summary>Done once a connection through the gate has been closed by either side.</summary>
        public Task Closed => _closed.Task;

        /// <summary>What the frames passed on counted for, together.</summary>
        public long Count => Interlocked.Read(ref _count);

        /// <summary>What the last frame passed on that counted for something counted for.</summary>
        public long Last => Interlocked.Read(ref _last);

        public void Release() => _release.TrySetResult();

        /// <summary>Closes every connection through the gate, as a network that fails would.</summary>
        public void Cut()
        {
            lock (_open)
            {
                foreach (TcpClient open in _open)
                {
                    open.Dispose();
                }
            }
            Release();
        }

        private async Task AcceptAsync()
        {
            try
            {
                while (true)
                {
                    TcpClient client = await _listener.AcceptTcpClientAsync();
                    var server = new TcpClient();
                    await server.ConnectAsync(IPAddress.Loopback, _target);
                    lock (_open)
                    {
                        _open.Add(client);
                        _open.Add(server);
                    }
                    _ = PumpAsync(client.GetStream(), server.GetStream(), _request, true);
                    _ = PumpAsync(server.GetStream(), client.GetStream(), _answer, false);
                }
            }
            catch (Exception e) when (e is SocketException or ObjectDisposedException or InvalidOperationException)
            {
                // Stopped.
            }
        }

        private async Task PumpAsync(NetworkStream from, NetworkStream to, Func<byte[], bool>? held, bool requests)
        {
            try
            {
                byte[] length = new byte[4];
                while (true)
                {
                    await from.ReadExactlyAsync(length);
                    byte[] payload = new byte[BinaryPrimitives.ReadUInt32LittleEndian(length)];
                    await from.ReadExactlyAsync(payload);
                    if (held is not null && held(payload) && Interlocked.Exchange(ref _caught, 1) == 0)
                    {
                        _seen.TrySetResult();
                        await _release.Task;
                    }
                    await to.WriteAsync(length);
                    await to.WriteAsync(payload);
                    long counts = _counted?.Invoke(requests, payload) ?? 0;
                    if (counts != 0)
                    {
                        Interlocked.Exchange(ref _last, counts);
                        Interlocked.Add(ref _count, counts);
                    }
                }
            }
            catch (Exception e) when (e is IOException or EndOfStreamException or ObjectDisposedException or SocketException)
            {
                // One side closed: so does the other.
            }
            finally
            {
                from.Close();
                to.Close();
                _closed.TrySetResult();
            }
        }

        public async ValueTask DisposeAsync()
        {
            Release();
            _listener.Stop();
            await _accepting;
            lock (_open)
            {
                foreach (TcpClient open in _open)
                {
                    open.Dispose();
                }
            }
        }
    }

    // R-O17, R-O19: a server of a cluster lets a database go and asks for
    // one; another server that has it keeps it unless forced.
    [Fact]
    public async Task AServerOfAClusterAttachesAndDetachesADatabase()
    {
        await WithClusterAsync(2, async servers =>
        {
            await using DbClient a = await servers[0].AdminAsync(), b = await servers[1].AdminAsync();
            await a.Admin.CreateDatabaseAsync("shop", Server.Password);
            DbClient onA = await DbClient.ConnectAsync(servers[0].Config("shop"));
            await onA.CreateTableAsync(Events());
            await onA.InsertAsync(Insert.Into("events").Set("id", 1));

            // Let go by hand, and asked for by hand on the other server.
            await CodeAsync(ErrorCode.NotFound, () => b.Admin.DetachAsync("shop"));
            await a.Admin.DetachAsync("shop");
            await CodeAsync(ErrorCode.Connection, () => onA.QueryAsync(Query.Table("events").Planned()));
            onA.Close();
            await b.Admin.AttachAsync("shop");
            await b.Admin.AttachAsync("shop");
            await using (DbClient onB = await DbClient.ConnectAsync(servers[1].Config("shop")))
            {
                Assert.Equal(new long[] { 1L }, await IdsAsync(onB));
                await onB.InsertAsync(Insert.Into("events").Set("id", 2));
            }
            // The server that does not have it takes it only by force.
            await CodeAsync(ErrorCode.Unavailable, () => a.Admin.AttachAsync("shop"));
            await b.Admin.CheckpointAsync();
            await a.Admin.AttachAsync("shop", force: true);
            await using DbClient forced = await DbClient.ConnectAsync(servers[0].Config("shop"));
            Assert.Contains(1L, await IdsAsync(forced));
        });
    }

    private static TableDef Orders() =>
        new TableDef("orders").Column(new ColumnDef("customer", ColumnType.Int)).Column(new ColumnDef("n", ColumnType.Int)).Column(new ColumnDef("item", ColumnType.Int)).PrimaryKey(["customer", "n"]);

    private static TableDef Items() =>
        new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("price", ColumnType.Int)).PrimaryKey(["id"]);

    /// <summary>The first order of a customer, by its primary key: a statement for the one shard that has the customer.</summary>
    private static Query OrderOf(long customer) => Query.Table("orders").Key([customer, 1]);

    private static Update SetItem(long customer, long item) => Update.Table("orders").Key([customer, 1]).Set("item", item);

    private static async Task<long> ItemAsync(Db db, long customer) => (await db.QueryOneAsync(OrderOf(customer))).Get<long>("item");

    // R-O21, R-O22: a sharded database is one database to its client. Its
    // tables say how they are split, a query that names no shard key is
    // answered by every shard, and a transaction that writes on two shards
    // takes effect on both or on neither, and is never the only writer.
    [Fact]
    public async Task AShardedDatabaseIsOneDatabaseToItsClient()
    {
        await WithClusterAsync(1, async servers =>
        {
            await using DbClient admin = await servers[0].AdminAsync();
            await admin.Admin.CreateShardedDatabaseAsync("shop", Server.Password, 2);
            await admin.Admin.CreateShardedDatabaseIfNotExistsAsync("shop", Server.Password, 2);
            await CodeAsync(ErrorCode.AlreadyExists, () => admin.Admin.CreateShardedDatabaseAsync("shop", Server.Password, 2));
            Assert.Equal(["shop"], await admin.Admin.ListDatabasesAsync());

            // A table is made by saying how it is split, and in no other way.
            await using DbClient shop = await DbClient.ConnectAsync(servers[0].Config("shop"));
            await shop.CreateShardedTableAsync(Orders(), ["customer"]);
            await shop.CreateReferenceTableAsync(Items());
            await CodeAsync(ErrorCode.InvalidRequest, () => shop.CreateTableAsync(Events()));
            await CodeAsync(ErrorCode.InvalidRequest, () => shop.CreateShardedTableAsync(Events(), ["body"]));

            await shop.InsertAsync(Insert.Into("items").Set("id", 1).Set("price", 10));
            await shop.InsertAsync(Insert.Into("items").Set("id", 2).Set("price", 20));
            for (int customer = 1; customer <= 20; customer++)
            {
                await shop.InsertAsync(Insert.Into("orders").Set("customer", customer).Set("n", 1).Set("item", 1));
            }

            // A query that names no shard key is answered by both shards, and
            // its order and its limit hold over the rows of both.
            long[] customers = (await shop.QueryAsync(Query.Table("orders").Planned())).Column("customer").Cast<long>().Order().ToArray();
            Assert.Equal(Enumerable.Range(1, 20).Select(n => (long)n).ToArray(), customers);
            long[] last = (await shop.QueryAsync(Query.Table("orders").Planned().OrderBy(Col("customer").Desc()).Limit(3))).Column("customer").Cast<long>().ToArray();
            Assert.Equal(new long[] { 20L, 19L, 18L }, last);
            // The reference table is in every shard, and is read as one table.
            Assert.Equal(new long[] { 10L, 20L }, (await shop.QueryAsync(Query.Table("items").Planned())).Column("price").Cast<long>().Order().ToArray());

            // Customers 1 and 2 are in different shards. A transaction that
            // writes the orders of both commits on both shards.
            await shop.TransactionAsync(async tx =>
            {
                await tx.UpdateAsync(SetItem(1, 2));
                await tx.UpdateAsync(SetItem(2, 2));
                Assert.Equal(2, await ItemAsync(tx, 1));
            });
            Assert.Equal((2L, 2L), (await ItemAsync(shop, 1), await ItemAsync(shop, 2)));

            // One that ends in an error changes neither.
            await Assert.ThrowsAsync<InvalidOperationException>(() => shop.TransactionAsync(async tx =>
            {
                await tx.UpdateAsync(SetItem(1, 1));
                await tx.UpdateAsync(SetItem(2, 1));
                throw new InvalidOperationException("no");
            }));
            Assert.Equal((2L, 2L), (await ItemAsync(shop, 1), await ItemAsync(shop, 2)));

            // The only writer is one shard's: a statement of such a
            // transaction for a second shard is refused, and it changes neither.
            await CodeAsync(ErrorCode.SeveralShards, () => shop.ExclusiveAsync(async tx =>
            {
                await tx.UpdateAsync(SetItem(1, 3));
                await tx.UpdateAsync(SetItem(2, 3));
            }));
            Assert.Equal((2L, 2L), (await ItemAsync(shop, 1), await ItemAsync(shop, 2)));

            // A client that sends its transactions straight to the lock has
            // this one refused there, and runs it beside the other writers
            // instead, where it commits on both shards.
            await using DbClient atOnce = await DbClient.ConnectAsync(servers[0].Config("shop") with { OptimisticRuns = 0 });
            int runs = 0;
            await atOnce.TransactionAsync(async tx =>
            {
                runs++;
                await tx.UpdateAsync(SetItem(1, 3));
                await tx.UpdateAsync(SetItem(2, 3));
            });
            Assert.Equal((2, 3L, 3L), (runs, await ItemAsync(shop, 1), await ItemAsync(shop, 2)));

            await admin.Admin.DropDatabaseAsync("shop");
            Assert.Empty(await admin.Admin.ListDatabasesAsync());
        });
    }

    // A statement of a sharded database that names its shard key goes
    // straight to its shard, on a connection to the shard's own database,
    // and is answered there as the database itself would answer it.
    [Fact]
    public async Task AStatementForOneShardGoesStraightToIt()
    {
        await WithClusterAsync(1, async servers =>
        {
            await using DbClient admin = await servers[0].AdminAsync();
            await admin.Admin.CreateShardedDatabaseAsync("shop", Server.Password, 4);
            await using DbClient shop = await DbClient.ConnectAsync(servers[0].Config("shop"));
            await shop.CreateShardedTableAsync(Orders(), ["customer"]);
            await shop.CreateReferenceTableAsync(Items());
            await shop.InsertAsync(Insert.Into("items").Set("id", 1).Set("price", 10));

            // Customers 1 to 16 are in all four shards.
            long[] customers = Enumerable.Range(1, 16).Select(n => (long)n).ToArray();
            foreach (long customer in customers)
            {
                await shop.InsertAsync(Insert.Into("orders").Set("customer", customer).Set("n", 1).Set("item", customer));
            }
            var second = new Prepared(Insert.Into("orders").Set("customer", Param(0)).Set("n", 2).Set("item", Param(1)));
            foreach (long customer in customers)
            {
                Assert.Equal(customer, await ItemAsync(shop, customer));
                Assert.Equal(1, (await shop.UpdateAsync(SetItem(customer, customer * 10))).Affected);
                await shop.ExecuteAsync(second, [customer, 1]);
            }
            IReadOnlyList<Rows> both = await shop.BatchAsync(new Batch().Add(SetItem(7, 70)).Add(Query.Table("orders").Range(KeyRange.Eq([7]))));
            Assert.Equal(new long[] { 70, 1 }, both[1].Column("item").Cast<long>().ToArray());
            Assert.Equal(1, (await shop.DeleteAsync(Delete.From("orders").Key([7, 2]))).Affected);
            Assert.Equal(10L, (await shop.QueryOneAsync(Query.Table("items").Key([1]))).Get<long>("price"));

            // Each shard was reached on a connection of its own, which waits
            // in that shard's pool.
            Shards shards = (await shop.Pool.ShardsAsync(default))!;
            Assert.Equal(new byte[] { 2, 2, 2, 2 }, shards.Map.Bits);
            foreach (uint n in customers.Select(customer => shards.Map.ShardOf([customer])!.Value).Distinct())
            {
                Assert.NotEmpty(shards.PoolOf(shop.Pool, n).Idle());
            }
            Assert.Equal(4, customers.Select(customer => shards.Map.ShardOf([customer])).Distinct().Count());

            // A query that names no way in, whose filter gives the shard key
            // one value, goes to that key's shard: a client that has asked
            // nothing else has a connection to that shard alone.
            await using DbClient fresh = await DbClient.ConnectAsync(servers[0].Config("shop"));
            long[] fives = (await fresh.QueryAsync(Query.Table("orders").Planned().Filter(Col("customer").Eq(5)).OrderBy(Col("n").Asc()))).Column("item").Cast<long>().ToArray();
            Assert.Equal(new long[] { 50, 1 }, fives);
            Shards seen = (await fresh.Pool.ShardsAsync(default))!;
            uint five = seen.Map.ShardOf([5L])!.Value;
            for (uint n = 0; n < 4; n++)
            {
                Assert.Equal(n == five, seen.PoolOf(fresh.Pool, n).Idle().Length > 0);
            }

            // The database itself answers for all of it.
            long[] items = (await shop.QueryAsync(Query.Table("orders").Planned().Filter(Col("n").Eq(1)).OrderBy(Col("customer").Asc()))).Column("item").Cast<long>().ToArray();
            Assert.Equal(customers.Select(customer => customer * 10).ToArray(), items);
            Assert.Equal(31, (await shop.QueryAsync(Query.Table("orders").Planned())).Count);
        });
    }

    /// <summary>A forwarder to a server, which counts the requests each database is sent after the greeting.</summary>
    private sealed class Counting : IDisposable
    {
        private readonly TcpListener _listener = new(IPAddress.Loopback, 0);
        private readonly Dictionary<string, int> _asked = [];

        public Counting(int port)
        {
            _listener.Start();
            _ = AcceptAsync(port);
        }

        public int Port => ((IPEndPoint)_listener.LocalEndpoint).Port;

        private async Task AcceptAsync(int port)
        {
            while (true)
            {
                TcpClient client;
                try
                {
                    client = await _listener.AcceptTcpClientAsync();
                }
                catch (Exception e) when (e is ObjectDisposedException or SocketException)
                {
                    return;
                }
                var upstream = new TcpClient();
                await upstream.ConnectAsync(IPAddress.Loopback, port);
                _ = Task.Run(async () =>
                {
                    try
                    {
                        await upstream.GetStream().CopyToAsync(client.GetStream());
                    }
                    catch (Exception e) when (e is IOException or ObjectDisposedException)
                    {
                    }
                    client.Dispose();
                });
                _ = Task.Run(async () =>
                {
                    try
                    {
                        Stream from = client.GetStream();
                        Stream to = upstream.GetStream();
                        string? database = null;
                        byte[] length = new byte[4];
                        while (true)
                        {
                            await from.ReadExactlyAsync(length);
                            byte[] payload = new byte[BinaryPrimitives.ReadUInt32LittleEndian(length)];
                            await from.ReadExactlyAsync(payload);
                            if (database is null)
                            {
                                database = ((Request.Hello)Describe.DecodeRequest(payload, out _)).Database;
                            }
                            else
                            {
                                lock (_asked)
                                {
                                    _asked[database] = _asked.GetValueOrDefault(database) + 1;
                                }
                            }
                            // In one piece, which a small write after another
                            // would not be until the first was answered.
                            await to.WriteAsync(length.Concat(payload).ToArray());
                        }
                    }
                    catch (Exception e) when (e is IOException or EndOfStreamException or ObjectDisposedException)
                    {
                    }
                    upstream.Dispose();
                });
            }
        }

        public int[] Of(params string[] databases)
        {
            lock (_asked)
            {
                return databases.Select(d => _asked.GetValueOrDefault(d)).ToArray();
            }
        }

        public void Dispose() => _listener.Stop();
    }

    // R-O22: a transaction of a sharded database is begun on each shard it
    // comes to, and its statements go straight to their shards; it commits
    // on all of them or on none.
    [Fact]
    public async Task ATransactionsStatementsGoStraightToTheirShardsAndItCommitsOnAllOfThemOrOnNone()
    {
        await WithClusterAsync(1, async servers =>
        {
            await using DbClient admin = await servers[0].AdminAsync();
            await admin.Admin.CreateShardedDatabaseAsync("bank", Server.Password, 4);
            using var forwarder = new Counting(servers[0].Config("bank").Port);
            await using DbClient bank = await DbClient.ConnectAsync(servers[0].Config("bank") with { Port = forwarder.Port });
            await bank.CreateShardedTableAsync(new TableDef("accounts").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("balance", ColumnType.Int)).PrimaryKey(["id"]), ["id"]);
            await bank.CreateReferenceTableAsync(Items());
            await bank.InsertAsync(Insert.Into("items").Set("id", 1).Set("price", 5));
            // Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
            const long here = 1, there = 2, elsewhere = 9;
            foreach (long id in new[] { here, there, elsewhere })
            {
                await bank.InsertAsync(Insert.Into("accounts").Set("id", id).Set("balance", 100));
            }
            static async Task<long> Balance(Db db, long id) => (await db.QueryOneAsync(Query.Table("accounts").Key([id]))).Get<long>("balance");
            async Task<(long, long)> Balances() => (await Balance(bank, here), await Balance(bank, there));
            static Update To(long id, object value) => Update.Table("accounts").Key([id]).Set("balance", value);
            string[] databases = ["bank", "bank--0", "bank--1", "bank--2"];
            int[] Since(int[] before) => forwarder.Of(databases).Zip(before, (now, then) => now - then).ToArray();

            // Read on two shards, written on two, committed on both. Each
            // shard is sent its statements alone, the first with the
            // transaction's beginning, and its seal; the database, the
            // commit of the two.
            int[] before = forwarder.Of(databases);
            long moved = await bank.TransactionAsync(async tx =>
            {
                long from = await Balance(tx, here), into = await Balance(tx, there);
                long price = (await tx.QueryOneAsync(Query.Table("items").Key([1]))).Get<long>("price");
                await tx.UpdateAsync(To(here, from - price));
                await tx.UpdateAsync(To(there, into + price));
                // It reads its own writes on each shard, and one clock on both.
                Assert.Equal((95L, 105L), (await Balance(tx, here), await Balance(tx, there)));
                async Task<object?> Clock(long id) => (await tx.QueryOneAsync(Query.Table("accounts").Key([id]).Select("at", Now()))).Get<object?>("at");
                Assert.Equal(await Clock(here), await Clock(there));
                return price;
            });
            // Shard 2: begin with a read, the item, an update, a read, the
            // clock, the seal. Shard 1: begin with a read, an update, a read,
            // the clock, the seal. The database: the commit.
            Assert.Equal([1, 0, 5, 6], Since(before));
            Assert.Equal((5L, (95L, 105L)), (moved, await Balances()));

            // What it read on one shard is changed by another's commit before
            // it commits: it conflicts as a whole, and its write on the other
            // shard is not made.
            Transaction tx = await bank.BeginOptimisticAsync();
            long seen = await Balance(tx, there);
            await tx.UpdateAsync(To(here, seen + 1000));
            await bank.UpdateAsync(To(there, 0L));
            await CodeAsync(ErrorCode.Conflict, () => tx.CommitAsync());
            Assert.Equal((95L, 0L), await Balances());
            // Rolled back, it leaves nothing on any shard, and the database
            // itself is asked nothing.
            before = forwarder.Of(databases);
            tx = await bank.BeginOptimisticAsync();
            await tx.UpdateAsync(To(here, 1L));
            await tx.UpdateAsync(To(there, 1L));
            await tx.RollbackAsync();
            Assert.Equal([0, 0, 2, 2], Since(before));
            Assert.Equal((95L, 0L), await Balances());
            // A savepoint stands on every shard it comes to, before and after.
            tx = await bank.BeginOptimisticAsync();
            await tx.UpdateAsync(To(here, 96L));
            await tx.SavepointAsync("s");
            await tx.UpdateAsync(To(here, 1L));
            await tx.UpdateAsync(To(there, 1L));
            await tx.RollbackToAsync("s");
            await tx.UpdateAsync(To(there, 2L));
            await tx.CommitAsync();
            Assert.Equal((96L, 2L), await Balances());

            // On one shard it is that shard's transaction, of any kind, and
            // the database itself hears nothing of it.
            before = forwarder.Of(databases);
            await bank.TransactionAsync(t => t.UpdateAsync(To(elsewhere, Col("balance").Add(1))));
            await bank.ExclusiveAsync(t => t.UpdateAsync(To(elsewhere, Col("balance").Add(1))));
            Assert.Equal([0, 4, 0, 0], Since(before));
            Assert.Equal(102L, await Balance(bank, elsewhere));
            // The only writer of one shard is not the only writer of two.
            Transaction alone = await bank.BeginAsync();
            await alone.UpdateAsync(To(here, 7L));
            Assert.Contains("one shard", (await CodeAsync(ErrorCode.SeveralShards, () => alone.UpdateAsync(To(there, 7L)))).Message, StringComparison.Ordinal);
            // Committed regardless, nothing of it takes effect.
            await CodeAsync(ErrorCode.TransactionAborted, () => alone.CommitAsync());
            Assert.Equal(96L, await Balance(bank, here));
            // A statement inside a transaction says which shard it is for.
            Transaction keyless = await bank.BeginOptimisticAsync();
            Assert.Contains("names the shard key", (await CodeAsync(ErrorCode.InvalidRequest, () => keyless.UpdateAsync(Update.Table("accounts").Planned().Filter(Col("balance").Gt(0)).Set("balance", 0)))).Message, StringComparison.Ordinal);
            await keyless.RollbackAsync();
            // After a statement that failed, only a rollback is left, and a
            // commit commits nothing.
            Transaction failing = await bank.BeginOptimisticAsync();
            await failing.UpdateAsync(To(here, 1L));
            await failing.UpdateAsync(To(there, 1L));
            await CodeAsync(ErrorCode.UniqueViolation, () => failing.InsertAsync(Insert.Into("accounts").Set("id", there).Set("balance", 1)));
            await CodeAsync(ErrorCode.TransactionAborted, () => failing.UpdateAsync(To(here, 2L)));
            await CodeAsync(ErrorCode.TransactionAborted, () => failing.CommitAsync());
            Assert.Equal((96L, 2L, 102L), (await Balance(bank, here), await Balance(bank, there), await Balance(bank, elsewhere)));
            // One that only reads reads each shard as it was when it came to
            // it, and a statement of it that is refused leaves it reading.
            Transaction reading = await bank.BeginReadAsync();
            Assert.Equal(96L, await Balance(reading, here));
            await bank.UpdateAsync(To(here, 97L));
            Assert.Equal(96L, await Balance(reading, here));
            await Assert.ThrowsAsync<DbException>(() => reading.UpdateAsync(To(here, 1L)));
            Assert.Equal(2L, await Balance(reading, there));
            await reading.CommitAsync();
            // No shard was left holding the rows: the next transaction on
            // them commits at once.
            await bank.TransactionAsync(async t =>
            {
                await t.UpdateAsync(To(here, 90L));
                await t.UpdateAsync(To(there, 10L));
            });
            Assert.Equal((90L, 10L), await Balances());
        });
    }
}
