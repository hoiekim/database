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

    private static async Task<object?[]> BalancesAsync(DbClient db) => (await db.QueryAsync(Query.Table("accounts"))).Column("balance");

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
    private async Task<string> ElsewhereAsync(string command)
    {
        string program = Path.Combine(AppContext.BaseDirectory, "Hoie.Database.Elsewhere.dll");
        var start = new ProcessStartInfo(Environment.GetEnvironmentVariable("DOTNET_HOST_PATH") ?? "dotnet")
        {
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };
        foreach (string arg in new[] { "exec", program, Data, command })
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
        return (await output).Trim();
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
        await CodeAsync(ErrorCode.Unavailable, () => db.QueryAsync(Query.Table("accounts")));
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
}
