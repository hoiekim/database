// The database held in the application's process: the client of
// Hoie.Database.Client, the one an application connects to a server with,
// on a data directory it holds itself.
//
//     await using var here = await Embedded.OpenAsync("./data");
//     var db = await here.DatabaseAsync("shop");   // a Client; the database is created if it is not there
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the library answers them as a server would, in this process.

using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database;

/// <summary>
/// What a client of <see cref="Embedded.DatabaseAsync"/> may be given, as
/// in a <see cref="Config"/>. What is left null is the default of a
/// <see cref="Config"/>.
/// </summary>
public sealed record Settings
{
    public int? PoolSize { get; init; }

    public TimeSpan? StatementTimeout { get; init; }

    public TimeSpan? LockWait { get; init; }

    /// <summary>
    /// How many times a transaction runs beside the other writers before it
    /// runs as the only one (<see cref="Config.OptimisticRuns"/>): 0 holds
    /// the write lock from a transaction's first statement. A negative
    /// number is refused.
    /// </summary>
    public int? OptimisticRuns { get; init; }

    /// <summary>The client's configuration for the database <paramref name="name"/>: what is set here, the rest a <see cref="Config"/>'s defaults.</summary>
    internal Config ClientConfig(string name)
    {
        var defaults = new Config("", 0, name, "");
        return defaults with
        {
            PoolSize = PoolSize ?? defaults.PoolSize,
            StatementTimeout = StatementTimeout ?? defaults.StatementTimeout,
            LockWait = LockWait ?? defaults.LockWait,
            OptimisticRuns = OptimisticRuns ?? defaults.OptimisticRuns,
        };
    }
}

/// <summary>
/// How <see cref="Embedded.OpenAsync(string, DirectorySettings, CancellationToken)"/>
/// opens a directory: a server's settings (docs/OPERATIONS.md in the
/// repository). What is left null is a server's default.
/// </summary>
public sealed record DirectorySettings
{
    /// <summary>The longest an archive keeps commits for, short of for ever.</summary>
    public static readonly TimeSpan LongestArchiveKeep = TimeSpan.FromDays(36_500);

    /// <summary>Memory for cached pages, shared by every database, in MB (DATABASE_CACHE_MB): 32.</summary>
    public ulong? CacheMb { get; init; }

    /// <summary>
    /// Whether a commit waits for the disk: true. False is for tests: a
    /// crash can then lose the last moments of commits, never corrupt them.
    /// </summary>
    public bool? Sync { get; init; }

    /// <summary>
    /// How long a write that is not in a transaction waits for the
    /// database's write lock: 30 seconds. A client's own
    /// <see cref="Settings.LockWait"/> is how long its transactions wait.
    /// </summary>
    public TimeSpan? LockWait { get; init; }

    /// <summary>
    /// A statement that takes this long or longer is written to the
    /// process's standard error, with what it read (DATABASE_SLOW_MS).
    /// Null writes none.
    /// </summary>
    public TimeSpan? SlowStatement { get; init; }

    /// <summary>
    /// Whether a query that names no way in has one chosen for it
    /// (DATABASE_PLAN): true. False: it reads its whole table.
    /// </summary>
    public bool? Plan { get; init; }

    /// <summary>
    /// A directory to keep the log in beyond its checkpoints, so that a
    /// database can be restored as it stood at a moment (DATABASE_ARCHIVE).
    /// Null keeps none.
    /// </summary>
    public string? Archive { get; init; }

    /// <summary>
    /// With an archive: the longest a commit waits before its log file is
    /// copied there (DATABASE_ARCHIVE_SECONDS): 60 seconds; zero leaves it
    /// to the ordinary checkpoints.
    /// </summary>
    public TimeSpan? ArchiveEvery { get; init; }

    /// <summary>
    /// With an archive: how far back it restores to (DATABASE_ARCHIVE_DAYS):
    /// 7 days; zero keeps everything, for ever. At most
    /// <see cref="LongestArchiveKeep"/>.
    /// </summary>
    public TimeSpan? ArchiveKeep { get; init; }

    private static ulong Millis(TimeSpan time, string name)
    {
        if (time < TimeSpan.Zero)
        {
            throw new ArgumentOutOfRangeException(name, time, $"invalid setting of the directory: {name} is a negative time");
        }
        return (ulong)(time.Ticks / TimeSpan.TicksPerMillisecond);
    }

    /// <summary>These settings as the library takes them, but for the archive's path, which the caller gives it.</summary>
    internal OpenSettings Native()
    {
        OpenSettings native = new() { Size = (nuint)Marshal.SizeOf<OpenSettings>() };
        if (global::Hoie.Database.Native.SettingsDefault(ref native) != global::Hoie.Database.Native.Ok)
        {
            throw new DbException(ErrorCode.Internal, "the library did not fill the settings of the directory");
        }
        if (CacheMb is ulong cacheMb)
        {
            if (cacheMb > (ulong)nuint.MaxValue >> 20)
            {
                throw new ArgumentOutOfRangeException(nameof(CacheMb), cacheMb, $"invalid setting of the directory: a page cache of {cacheMb} MB is more than this machine can address");
            }
            native.CacheMb = cacheMb;
        }
        if (Sync is bool sync)
        {
            native.Sync = sync ? 1 : 0;
        }
        if (LockWait is TimeSpan lockWait)
        {
            native.LockWaitMs = Millis(lockWait, nameof(LockWait));
        }
        if (SlowStatement is TimeSpan slow)
        {
            native.SlowMs = (long)Math.Min(Millis(slow, nameof(SlowStatement)), long.MaxValue);
        }
        if (Plan is bool plan)
        {
            native.Plan = plan ? 1 : 0;
        }
        if (Archive is { } archive && (archive.Length == 0 || archive.Contains('\0', StringComparison.Ordinal)))
        {
            throw new ArgumentException("invalid setting of the directory: the archive is not the path of a directory", nameof(Archive));
        }
        if (ArchiveEvery is TimeSpan every)
        {
            native.ArchiveEveryMs = Millis(every, nameof(ArchiveEvery));
        }
        if (ArchiveKeep is TimeSpan keep)
        {
            if (keep > LongestArchiveKeep)
            {
                throw new ArgumentOutOfRangeException(nameof(ArchiveKeep), keep, "invalid setting of the directory: an archive keeps commits for at most 36500 days, or for ever (zero)");
            }
            native.ArchiveKeepMs = Millis(keep, nameof(ArchiveKeep));
        }
        return native;
    }
}

/// <summary>The databases of one data directory, open in this process.</summary>
public sealed class Embedded : IAsyncDisposable
{
    private readonly DirectoryHandle _directory;
    private readonly object _gate = new();
    // The clients made here, to be closed with the directory.
    private List<(WeakReference<DbClient> Client, WeakReference<DatabaseHandle> Database)> _made = [];
    // Set by CloseAsync: a client made after it drained the list is ended at once.
    private bool _closed;

    private Embedded(DirectoryHandle directory) => _directory = directory;

    /// <summary>
    /// Opens the databases of the directory at <paramref name="path"/>,
    /// creating it if it is not there and recovering each database, as a
    /// server does when it starts. One process has a directory at a time:
    /// while this one holds it, another process, or a server, cannot open
    /// it, and this throws an <see cref="IOException"/> that says it is in use.
    /// A path with a zero byte in it is an <see cref="ArgumentException"/>:
    /// the library would read only what comes before it.
    /// </summary>
    public static Task<Embedded> OpenAsync(string path, CancellationToken cancellationToken = default) =>
        OpenAsync(path, new DirectorySettings(), cancellationToken);

    /// <summary>
    /// The same, with <paramref name="settings"/>: the page cache, sync, the
    /// lock wait, the slow-statement log, the planner and the archive, as a
    /// server takes them from its environment. Settings that cannot be,
    /// such as a negative time, are an <see cref="ArgumentException"/>, and
    /// nothing is opened.
    /// </summary>
    public static async Task<Embedded> OpenAsync(string path, DirectorySettings settings, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(path);
        ArgumentNullException.ThrowIfNull(settings);
        if (path.Contains('\0', StringComparison.Ordinal))
        {
            throw new ArgumentException("a path with a zero byte in it", nameof(path));
        }
        OpenSettings native = settings.Native();
        DirectoryHandle directory = await Task.Run(
            () =>
            {
                IntPtr archive = settings.Archive is null ? IntPtr.Zero : Marshal.StringToCoTaskMemUTF8(settings.Archive);
                try
                {
                    native.Archive = archive;
                    DirectoryHandle opened = Native.OpenWith(path, native, out IntPtr error);
                    if (opened.IsInvalid)
                    {
                        opened.Dispose();
                        throw new IOException(Native.Message(error, $"{path} could not be opened"));
                    }
                    return opened;
                }
                finally
                {
                    Marshal.FreeCoTaskMem(archive);
                }
            },
            cancellationToken).ConfigureAwait(false);
        return new Embedded(directory);
    }

    /// <summary>
    /// A client of the database <paramref name="name"/>, as its owner: the
    /// database is created if there is none of that name. It is a client
    /// of the database as it is now: if the database is dropped, or
    /// restored over, the client is told so with
    /// <see cref="ErrorCode.Unavailable"/>; ask again.
    /// </summary>
    public async Task<DbClient> DatabaseAsync(string name, Settings? settings = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(name);
        // The library would read only what comes before it, and open another database.
        if (name.Contains('\0', StringComparison.Ordinal))
        {
            throw new DbException(ErrorCode.InvalidRequest, "a database name with a zero byte in it");
        }
        // Settings that cannot be are refused before anything is had.
        Config config = (settings ?? new Settings()).ClientConfig(name);
        DatabaseHandle database = await Task.Run(() => Made(Native.Database(_directory, name, out IntPtr error), error), cancellationToken).ConfigureAwait(false);
        return await ClientAsync(database, config, cancellationToken).ConfigureAwait(false);
    }

    /// <summary>A client on no database: for creating, dropping and listing them, and restoring.</summary>
    public async Task<DbClient> AdminAsync(CancellationToken cancellationToken = default)
    {
        DatabaseHandle database = await Task.Run(() => Made(Native.Admin(_directory, out IntPtr error), error), cancellationToken).ConfigureAwait(false);
        return await ClientAsync(database, new Settings().ClientConfig(""), cancellationToken).ConfigureAwait(false);
    }

    /// <summary>
    /// Writes a checkpoint of every database, so that the next opening has
    /// nothing to replay, and closes the clients made here. A transaction
    /// or a lock still held keeps the files open until it ends. Not
    /// calling this loses nothing: what was committed is in the log, and
    /// the next opening replays it. Closing again does nothing more.
    /// </summary>
    public async Task CloseAsync(CancellationToken cancellationToken = default)
    {
        List<(WeakReference<DbClient> Client, WeakReference<DatabaseHandle> Database)> made;
        lock (_gate)
        {
            _closed = true;
            made = _made;
            _made = [];
        }
        foreach (var (client, database) in made)
        {
            // The database first: a connection the client opens after its
            // idle ones are closed is then refused, not left open.
            if (database.TryGetTarget(out DatabaseHandle? held) && !held.IsClosed)
            {
                Native.DatabaseRelease(held);
            }
            if (client.TryGetTarget(out DbClient? open))
            {
                open.Close();
            }
        }
        (int status, byte code, string message) = await Task.Run(
            () =>
            {
                int status = Native.Close(_directory, out byte code, out IntPtr error);
                return (status, code, Native.Message(error, "the directory could not be closed"));
            },
            cancellationToken).ConfigureAwait(false);
        switch (status)
        {
            case Native.Ok:
                return;
            case Native.Refused:
                throw new DbException(DbException.CodeFromWire(code), message);
            default:
                throw new IOException(message);
        }
    }

    /// <summary>The same as <see cref="CloseAsync"/>.</summary>
    public async ValueTask DisposeAsync() => await CloseAsync().ConfigureAwait(false);

    private static DatabaseHandle Made(DatabaseHandle database, IntPtr error)
    {
        if (database.IsInvalid)
        {
            database.Dispose();
            throw new IOException(Native.Message(error, "the database could not be had"));
        }
        Native.Message(error, "");
        return database;
    }

    private async Task<DbClient> ClientAsync(DatabaseHandle database, Config config, CancellationToken cancellationToken)
    {
        Task<ITransport> Connect(CancellationToken _) => Task.FromResult<ITransport>(new Transport(Native.Connect(database)));
        DbClient client;
        try
        {
            client = await DbClient.ConnectAsync(config, Connect, cancellationToken).ConfigureAwait(false);
        }
        catch
        {
            database.Dispose();
            throw;
        }
        bool closed;
        lock (_gate)
        {
            closed = _closed;
            if (!closed)
            {
                _made.RemoveAll(entry => !entry.Client.TryGetTarget(out _));
                _made.Add((new WeakReference<DbClient>(client), new WeakReference<DatabaseHandle>(database)));
            }
        }
        if (closed)
        {
            // The directory was closed while this was made, too late for
            // CloseAsync to end it: it is ended here, as that ends the others.
            Native.DatabaseRelease(database);
            client.Close();
            database.Dispose();
            throw new DbException(ErrorCode.Unavailable, "the directory was closed: open it again");
        }
        return client;
    }

    /// <summary>One connection of the directory, in place of a socket.</summary>
    internal sealed class Transport : ITransport
    {
        private readonly ConnectionHandle _connection;
        private int _closed;

        public Transport(ConnectionHandle connection) => _connection = connection;

        public Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame) => Task.Run(() => Call(frame));

        public Task<byte[]>? BeginSerialAsync(TimeSpan lockWait) => Task.Run(() => BeginSerial(lockWait));

        private unsafe byte[] Call(ReadOnlyMemory<byte> frame)
        {
            int status;
            IntPtr answer;
            nuint length;
            IntPtr error;
            try
            {
                fixed (byte* bytes = frame.Span)
                {
                    status = Native.Call(_connection, bytes, (nuint)frame.Length, 0, out answer, out length, out error);
                }
            }
            catch (ObjectDisposedException)
            {
                throw new IOException("the connection was closed");
            }
            return Answer(status, answer, length, error);
        }

        private byte[] BeginSerial(TimeSpan lockWait)
        {
            int status;
            IntPtr answer;
            nuint length;
            IntPtr error;
            ulong lockWaitMs = lockWait <= TimeSpan.Zero ? 0 : (ulong)(lockWait.Ticks / TimeSpan.TicksPerMillisecond);
            try
            {
                status = Native.BeginSerial(_connection, lockWaitMs, 0, out answer, out length, out error);
            }
            catch (ObjectDisposedException)
            {
                throw new IOException("the connection was closed");
            }
            return Answer(status, answer, length, error);
        }

        /// <summary>What a call of the library gave: its answer, freed, or the connection's end.</summary>
        private static unsafe byte[] Answer(int status, IntPtr answer, nuint length, IntPtr error)
        {
            if (status != Native.Ok)
            {
                throw new IOException(Native.Message(error, "the connection ended"));
            }
            Native.Message(error, "");
            try
            {
                if (length > int.MaxValue)
                {
                    throw new IOException("an answer too large to hold");
                }
                return new ReadOnlySpan<byte>((void*)answer, (int)length).ToArray();
            }
            finally
            {
                Native.BytesFree(answer, length);
            }
        }

        public void Close()
        {
            if (Interlocked.Exchange(ref _closed, 1) == 0)
            {
                Native.ConnectionClose(_connection);
                _connection.Dispose();
            }
        }
    }
}
