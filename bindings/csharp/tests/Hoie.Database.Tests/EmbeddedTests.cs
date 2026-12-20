// What a directory held in this process does that a server does not: it
// is opened and closed by the application, one process at a time, and a
// client of it is the client of Hoie.Database.Client. That the client works
// on it, request by request, is the client's own suite, run in
// clients/csharp with DATABASE_TEST_EMBEDDED.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using Hoie.Database.Client;
using DbClient = Hoie.Database.Client.Client;
using Xunit;

namespace Hoie.Database.Tests;

public sealed class EmbeddedTests : IDisposable
{
    private readonly string _dir = Directory.CreateTempSubdirectory("hoie-database-test-").FullName;

    private string Data => Path.Combine(_dir, "data");

    public void Dispose() => Directory.Delete(_dir, recursive: true);

    private static TableDef Accounts() =>
        new TableDef("accounts").Column(new ColumnDef("id", ColumnType.Int)).Column(new ColumnDef("balance", ColumnType.Int)).PrimaryKey(["id"]);

    private static async Task<object?[]> BalancesAsync(DbClient db) => (await db.QueryAsync(Query.Table("accounts").Planned())).Column("balance");

    private static async Task<DbException> CodeAsync(ErrorCode expected, Func<Task> attempt)
    {
        var e = await Assert.ThrowsAsync<DbException>(attempt);
        Assert.True(e.Code == expected, $"{e.Code}: {e.Message}");
        return e;
    }

    /// <summary>
    /// Runs Hoie.Database.Elsewhere, a process of its own, on the directory:
    /// what it printed. An <see cref="IOException"/> with what it said if
    /// it failed; the test fails if it does not end of itself within a minute.
    /// </summary>
    private async Task<string> ElsewhereAsync(string command) => (await ElsewhereAsync(command, Data)).Output;

    /// <summary>The same, on <paramref name="directory"/>: what it printed, and what it wrote to its standard error.</summary>
    private static async Task<(string Output, string Errors)> ElsewhereAsync(string command, string directory)
    {
        string program = Path.Combine(AppContext.BaseDirectory, "Hoie.Database.Elsewhere.dll");
        var start = new ProcessStartInfo(Environment.GetEnvironmentVariable("DOTNET_HOST_PATH") ?? "dotnet")
        {
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };
        foreach (string arg in new[] { "exec", program, directory, command })
        {
            start.ArgumentList.Add(arg);
        }
        using Process process = Process.Start(start)!;
        Task<string> output = process.StandardOutput.ReadToEndAsync();
        Task<string> error = process.StandardError.ReadToEndAsync();
        Task exited = process.WaitForExitAsync();
        if (await Task.WhenAny(exited, Task.Delay(TimeSpan.FromMinutes(1))) != exited)
        {
            process.Kill(entireProcessTree: true);
            Assert.Fail($"Hoie.Database.Elsewhere {command} did not end within a minute");
        }
        if (process.ExitCode != 0)
        {
            throw new IOException(await error);
        }
        return ((await output).Trim(), await error);
    }

    /// <summary>The whole number in <paramref name="report"/> just before <paramref name="after"/>, on its line that starts <paramref name="line"/>.</summary>
    private static long NumberBefore(string report, string line, string after)
    {
        string found = report.Split('\n').First(each => each.TrimStart().StartsWith(line, StringComparison.Ordinal));
        string before = found[..found.IndexOf(" " + after, StringComparison.Ordinal)];
        return long.Parse(before[(before.LastIndexOf(' ') + 1)..], System.Globalization.CultureInfo.InvariantCulture);
    }

    [Fact]
    public async Task AClientOfTheDirectoryIsTheClientOfHoieDatabaseClientAndItsOwner()
    {
        await using Embedded here = await Embedded.OpenAsync(Data);
        DbClient db = await here.DatabaseAsync("shop");
        await db.CreateTableAsync(Accounts());
        await db.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 10));
        await db.TransactionAsync(tx => tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 11)));
        Assert.Equal([11L], await BalancesAsync(db));

        // Whoever holds the directory is its administrator, with no password.
        DbClient admin = await here.AdminAsync();
        await CodeAsync(ErrorCode.InvalidRequest, () => admin.Admin.CreateDatabaseAsync("other", ""));
        await admin.Admin.CreateDatabaseAsync("other", "other-password");
        Assert.Equal(["other", "shop"], (await admin.Admin.ListDatabasesAsync()).Order());
        await admin.Admin.DropDatabaseAsync("other");
        Assert.Equal(["shop"], await admin.Admin.ListDatabasesAsync());
        // A dump is a server's, streamed to a connection.
        var dump = await CodeAsync(ErrorCode.InvalidRequest, () => admin.Admin.DumpAsync(new MemoryStream()));
        Assert.Contains("database dump", dump.Message, StringComparison.Ordinal);
        // A name that cannot be a database's is refused as a server refuses it.
        await CodeAsync(ErrorCode.InvalidRequest, () => here.DatabaseAsync("no/such name"));
        // The settings a client of a server is given hold here too.
        DbClient small = await here.DatabaseAsync("shop", new Settings { PoolSize = 1, StatementTimeout = TimeSpan.FromSeconds(5) });
        Assert.Equal((1, TimeSpan.FromSeconds(5), TimeSpan.FromSeconds(30)), (small.Config.PoolSize, small.Config.StatementTimeout, small.Config.LockWait));
        Assert.Equal([11L], await BalancesAsync(small));
    }

    // optimistic_runs reaches the client: with none, a transaction holds the
    // write lock from its first statement, and another writer that waits
    // for it no longer than a moment gives up.
    [Fact]
    public async Task HowOftenATransactionRunsBesideTheOthersIsTheApplicationsToSay()
    {
        await using Embedded here = await Embedded.OpenAsync(Data);
        DbClient db = await here.DatabaseAsync("shop");
        await db.CreateTableAsync(Accounts());
        await db.CreateTableAsync(new TableDef("events").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]));
        await db.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 10));
        DbClient impatient = await here.DatabaseAsync("shop", new Settings { LockWait = TimeSpan.FromMilliseconds(100) });

        DbClient locking = await here.DatabaseAsync("shop", new Settings { OptimisticRuns = 0 });
        Assert.Equal(0, locking.Config.OptimisticRuns);
        await locking.TransactionAsync(async tx =>
        {
            await tx.QueryAsync(Query.Table("accounts").Planned());
            await CodeAsync(ErrorCode.LockTimeout, () => impatient.ExclusiveAsync(other => other.InsertAsync(Insert.Into("events").Set("id", 1))));
        });

        // Left as it is, a transaction's first run holds nobody up.
        Assert.Equal(2, db.Config.OptimisticRuns);
        int runs = 0;
        await db.TransactionAsync(async tx =>
        {
            runs++;
            await tx.QueryAsync(Query.Table("accounts").Planned());
            if (runs == 1)
            {
                await impatient.ExclusiveAsync(other => other.InsertAsync(Insert.Into("events").Set("id", 2)));
            }
        });
        Assert.Equal(1, runs);
        Assert.Equal([2L], (await db.QueryAsync(Query.Table("events").Planned())).Column("id"));

        // A number of runs that cannot be is refused before anything is had.
        await Assert.ThrowsAsync<ArgumentOutOfRangeException>(() => here.DatabaseAsync("other", new Settings { OptimisticRuns = -1 }));
        Assert.Equal(["shop"], await (await here.AdminAsync()).Admin.ListDatabasesAsync());
    }

    // A connection of the directory keeps no prepared statements: each
    // request that names one brings it whole, and is answered at once, with
    // no request refused for want of it and sent again.
    [Fact]
    public async Task APreparedStatementIsOneRequestEachTimeItRuns()
    {
        await using Embedded here = await Embedded.OpenAsync(Data);
        DbClient db = await here.DatabaseAsync("shop", new Settings { PoolSize = 1 });
        await db.CreateTableAsync(Accounts());
        await db.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 10));
        DbClient admin = await here.AdminAsync();
        static long Requests(string report) => long.Parse(report.Split('\n').First(line => line.StartsWith("requests: ", StringComparison.Ordinal))["requests: ".Length..], System.Globalization.CultureInfo.InvariantCulture);

        var byId = new Prepared(Query.Table("accounts").Key([Expr.Param(0)]));
        long before = Requests(await admin.Admin.StatsAsync());
        for (int n = 0; n < 5; n++)
        {
            Assert.Equal([10L], (await db.ExecuteAsync(byId, [1])).Column("balance"));
        }
        // The five, and the report that counts them.
        Assert.Equal(before + 6, Requests(await admin.Admin.StatsAsync()));
    }

    [Fact]
    public async Task WhatWasCommittedIsThereWhenTheDirectoryIsOpenedAgain()
    {
        Embedded here = await Embedded.OpenAsync(Data);
        DbClient db = await here.DatabaseAsync("shop");
        await db.CreateTableAsync(Accounts());
        await db.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 10));
        await here.CloseAsync();

        // Opened again after a clean close, in this process. Then written to
        // by another that ends without closing, as a process that is killed
        // ends, and with its client idle: an idle client keeps no process
        // alive. The next opening replays the log.
        await using (Embedded again = await Embedded.OpenAsync(Data))
        {
            Assert.Equal([10L], await BalancesAsync(await again.DatabaseAsync("shop")));
        }
        await ElsewhereAsync("insert");
        await using (Embedded again = await Embedded.OpenAsync(Data))
        {
            Assert.Equal([10L, 20L], await BalancesAsync(await again.DatabaseAsync("shop")));
        }
    }

    [Fact]
    public async Task OneProcessHasTheDirectoryAtATime()
    {
        Embedded here = await Embedded.OpenAsync(Data);
        (await here.DatabaseAsync("shop")).Close();
        var same = await Assert.ThrowsAsync<IOException>(() => Embedded.OpenAsync(Data));
        Assert.Contains("in use", same.Message, StringComparison.Ordinal);
        var other = await Assert.ThrowsAsync<IOException>(() => ElsewhereAsync("open"));
        Assert.Contains("in use", other.Message, StringComparison.Ordinal);
        await here.CloseAsync();
        Assert.Equal("shop", await ElsewhereAsync("list"));
    }

    [Fact]
    public async Task ClosingTheDirectoryEndsTheClientsMadeFromIt()
    {
        Embedded here = await Embedded.OpenAsync(Data);
        DbClient db = await here.DatabaseAsync("shop");
        await db.PingAsync();
        await here.CloseAsync();
        await CodeAsync(ErrorCode.Unavailable, () => db.PingAsync());
        var gone = await CodeAsync(ErrorCode.Unavailable, () => here.DatabaseAsync("shop"));
        Assert.Contains("open it again", gone.Message, StringComparison.Ordinal);
        await here.CloseAsync();
    }

    [Fact]
    public async Task AClientMadeWhileTheDirectoryClosesIsEndedWithIt()
    {
        // Clients asked for beside the close: each is refused, or made in
        // time to be ended by it. None goes on answering once it returns.
        for (int round = 0; round < 20; round++)
        {
            Embedded here = await Embedded.OpenAsync(Data);
            (await here.DatabaseAsync("shop")).Close();
            Task<DbClient>[] asked = Enumerable.Range(0, 8).Select(_ => Task.Run(() => here.DatabaseAsync("shop"))).ToArray();
            await here.CloseAsync();
            foreach (Task<DbClient> one in asked)
            {
                try
                {
                    DbClient db = await one;
                    await CodeAsync(ErrorCode.Unavailable, () => db.PingAsync());
                }
                catch (DbException e) when (e.Code == ErrorCode.Unavailable)
                {
                    // Refused: the directory was closed first.
                }
            }
        }
    }

    [Fact]
    public async Task AZeroByteInANameOrAPathIsRefused()
    {
        await using Embedded here = await Embedded.OpenAsync(Data);
        // The library would read "shop" and open that.
        var refused = await CodeAsync(ErrorCode.InvalidRequest, () => here.DatabaseAsync("shop\0other"));
        Assert.Contains("zero byte", refused.Message, StringComparison.Ordinal);
        Assert.Empty(await (await here.AdminAsync()).Admin.ListDatabasesAsync());
        string beside = Path.Combine(_dir, "beside");
        await Assert.ThrowsAsync<ArgumentException>(() => Embedded.OpenAsync(beside + "\0more"));
        Assert.False(Directory.Exists(beside));
    }

    [Fact]
    public async Task ADatabaseThatWasDroppedIsGoneForThoseWhoHeldIt()
    {
        await using Embedded here = await Embedded.OpenAsync(Data);
        DbClient db = await here.DatabaseAsync("shop");
        await db.CreateTableAsync(Accounts());
        await (await here.AdminAsync()).Admin.DropDatabaseAsync("shop");
        await CodeAsync(ErrorCode.Unavailable, () => db.QueryAsync(Query.Table("accounts").Planned()));
        // Asked for again, it is a new one.
        Assert.Equal(new List<Hoie.Database.Client.Ast.TableSpec>(), await (await here.DatabaseAsync("shop")).DescribeAsync());
    }

    [Fact]
    public async Task TheLibraryNamedByTheEnvironmentIsTheOneLoaded()
    {
        // HOIE_DATABASE_LIBRARY is read when the library is first loaded,
        // which in this process has happened: a process of its own is given
        // a file that is not there, and fails saying so.
        string missing = Path.Combine(_dir, "nothing.so");
        var start = new ProcessStartInfo(Environment.GetEnvironmentVariable("DOTNET_HOST_PATH") ?? "dotnet")
        {
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };
        foreach (string arg in new[] { "exec", Path.Combine(AppContext.BaseDirectory, "Hoie.Database.Elsewhere.dll"), Data, "open" })
        {
            start.ArgumentList.Add(arg);
        }
        start.Environment[Native.LibraryVariable] = missing;
        using Process process = Process.Start(start)!;
        string error = await process.StandardError.ReadToEndAsync();
        await process.WaitForExitAsync();
        Assert.NotEqual(0, process.ExitCode);
        Assert.Contains($"{Native.LibraryVariable} names {missing}, which is not there", error, StringComparison.Ordinal);

        // Given the library that is there, it opens the directory with it.
        string library = new[] { "libhoie_database_embedded.so", "libhoie_database_embedded.dylib", "hoie_database_embedded.dll" }
            .Select(name => Path.Combine(AppContext.BaseDirectory, name))
            .First(File.Exists);
        start.Environment[Native.LibraryVariable] = library;
        using Process named = Process.Start(start)!;
        await named.WaitForExitAsync();
        Assert.Equal(0, named.ExitCode);
        Assert.True(Directory.Exists(Data));
    }

    [Fact]
    public async Task ADirectoryIsOpenedAsItsSettingsSay()
    {
        foreach (bool sync in new[] { false, true })
        {
            ulong cacheMb = sync ? 5UL : 3UL;
            string archive = Path.Combine(_dir, $"archive-{sync}");
            var settings = new DirectorySettings { CacheMb = cacheMb, Sync = sync, LockWait = TimeSpan.FromMilliseconds(200), Archive = archive };
            await using (Embedded here = await Embedded.OpenAsync(Path.Combine(_dir, $"data-{sync}"), settings))
            {
                DbClient db = await here.DatabaseAsync("shop");
                await db.CreateTableAsync(Accounts());
                long before = NumberBefore(await db.Admin.StatsAsync(), "database shop:", "syncs of the log");
                for (int id = 1; id <= 5; id++)
                {
                    await db.InsertAsync(Insert.Into("accounts").Set("id", id).Set("balance", 0));
                }
                string report = await db.Admin.StatsAsync();
                Assert.Equal((long)cacheMb * (1 << 20) / 8192, NumberBefore(report, "cache:", "pages"));
                // Each of the five commits is synced, or none is.
                long synced = NumberBefore(report, "database shop:", "syncs of the log") - before;
                Assert.True(sync ? synced >= 5 : synced == 0, $"{synced} syncs of the log for five commits, with sync {sync}");
                Assert.Contains(report.Split('\n'), line => line.StartsWith("archive of shop:", StringComparison.Ordinal));
                // A write waits for the write lock as long as the directory says.
                await using (Transaction tx = await db.BeginAsync())
                {
                    await tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 1));
                    var waited = await CodeAsync(ErrorCode.LockTimeout, async () => await (await here.DatabaseAsync("shop")).InsertAsync(Insert.Into("accounts").Set("id", 9).Set("balance", 0)));
                    Assert.Contains("waited 200ms for the write lock", waited.Message, StringComparison.Ordinal);
                }
            }
            Assert.NotEmpty(Directory.EnumerateFileSystemEntries(archive));
        }
        // Unless changed, each setting is a server's.
        await using Embedded defaults = await Embedded.OpenAsync(Data, new DirectorySettings());
        Assert.Equal(32L * (1 << 20) / 8192, NumberBefore(await (await defaults.AdminAsync()).Admin.StatsAsync(), "cache:", "pages"));
    }

    [Fact]
    public async Task ADirectoryLogsItsSlowStatementsAndPlansItsQueriesAsItsSettingsSay()
    {
        // Planned, the query reads the one row its key names; not, the whole table.
        Assert.Contains("read 0 index entries and 1 rows; chose ", await SlowQueryAsync("planned"), StringComparison.Ordinal);
        Assert.EndsWith("read 0 index entries and 10 rows", await SlowQueryAsync("unplanned"), StringComparison.Ordinal);
        var (_, quiet) = await ElsewhereAsync("quiet", Path.Combine(_dir, "quiet"));
        Assert.DoesNotContain("database: slow:", quiet, StringComparison.Ordinal);
    }

    /// <summary>The line Hoie.Database.Elsewhere's <paramref name="command"/> logged for its query.</summary>
    private async Task<string> SlowQueryAsync(string command)
    {
        var (_, log) = await ElsewhereAsync(command, Path.Combine(_dir, command));
        string? line = log.Split('\n').Select(each => each.TrimEnd('\r')).FirstOrDefault(each => each.StartsWith("database: slow:", StringComparison.Ordinal) && each.Contains("query", StringComparison.Ordinal));
        Assert.True(line is not null, $"no slow query in {log}");
        return line!;
    }

    [Fact]
    public async Task SettingsThatCannotBeAreRefusedBeforeAnythingIsOpened()
    {
        foreach (DirectorySettings settings in new[]
        {
            new DirectorySettings { CacheMb = ulong.MaxValue },
            new DirectorySettings { LockWait = TimeSpan.FromMilliseconds(-1) },
            new DirectorySettings { SlowStatement = TimeSpan.FromMilliseconds(-1) },
            new DirectorySettings { ArchiveEvery = TimeSpan.FromSeconds(-1) },
            new DirectorySettings { Archive = "" },
            new DirectorySettings { ArchiveKeep = DirectorySettings.LongestArchiveKeep + TimeSpan.FromSeconds(1) },
        })
        {
            var refused = await Assert.ThrowsAnyAsync<ArgumentException>(() => Embedded.OpenAsync(Data, settings));
            Assert.StartsWith("invalid setting of the directory: ", refused.Message, StringComparison.Ordinal);
        }
        Assert.False(Directory.Exists(Data), "a directory was made for settings that were refused");
        // The longest an archive keeps is allowed.
        await using Embedded here = await Embedded.OpenAsync(Data, new DirectorySettings { Archive = Path.Combine(_dir, "archive"), ArchiveKeep = DirectorySettings.LongestArchiveKeep });
    }

    [Fact]
    public async Task SerialBeginsASerialTransactionOnTheDirectorysConnection()
    {
        await using Embedded here = await Embedded.OpenAsync(Data);
        var directory = (DirectoryHandle)typeof(Embedded).GetField("_directory", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Instance)!.GetValue(here)!;
        using DatabaseHandle shop = Native.Database(directory, "shop", out IntPtr error);
        Native.Message(error, "");
        // A client of the directory as Embedded makes one, on connections
        // that count the serial transactions they begin.
        var begun = new List<TimeSpan>();
        Task<ITransport> Connect(System.Threading.CancellationToken _) =>
            Task.FromResult<ITransport>(new Counting(new Embedded.Transport(Native.Connect(shop)), begun));
        DbClient db = await DbClient.ConnectAsync(new Config("", 0, "shop", "") { LockWait = TimeSpan.FromSeconds(7) }, Connect);
        await db.CreateTableAsync(Accounts());
        await db.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 100));
        long seen = await db.SerialAsync(async tx =>
        {
            long before = (await tx.GetAsync("accounts", [1]))!.Get<long>("balance");
            await tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", before - 30));
            return before;
        });
        Assert.Equal(100L, seen);
        Assert.Equal([TimeSpan.FromSeconds(7)], begun);
        Assert.Equal([70L], await BalancesAsync(db));
        await Assert.ThrowsAsync<InvalidOperationException>(() => db.SerialAsync(async tx =>
        {
            await tx.UpdateAsync(Update.Table("accounts").Key([1]).Set("balance", 0));
            throw new InvalidOperationException("insufficient funds");
        }));
        Assert.Equal([70L], await BalancesAsync(db));
        Assert.Equal(2, begun.Count);
        db.Close();
        // A client of Embedded does the same.
        DbClient held = await here.DatabaseAsync("other");
        await held.CreateTableAsync(Accounts());
        await held.SerialAsync(tx => tx.InsertAsync(Insert.Into("accounts").Set("id", 1).Set("balance", 5)));
        Assert.Equal([5L], await BalancesAsync(held));
    }

    /// <summary>A connection of the directory that counts the serial transactions it begins.</summary>
    private sealed class Counting(Embedded.Transport inner, List<TimeSpan> begun) : ITransport
    {
        public Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame) => inner.CallAsync(frame);

        public Task<byte[]>? BeginSerialAsync(TimeSpan lockWait)
        {
            // Null: the connection has none, and the client falls back to an exclusive one.
            Task<byte[]>? pending = inner.BeginSerialAsync(lockWait);
            if (pending is not null)
            {
                begun.Add(lockWait);
            }
            return pending;
        }

        public void Close() => inner.Close();
    }
}
