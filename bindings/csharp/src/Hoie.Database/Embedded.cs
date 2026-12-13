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
    public static async Task<Embedded> OpenAsync(string path, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(path);
        if (path.Contains('\0', StringComparison.Ordinal))
        {
            throw new ArgumentException("a path with a zero byte in it", nameof(path));
        }
        DirectoryHandle directory = await Task.Run(
            () =>
            {
                DirectoryHandle opened = Native.Open(path, out IntPtr error);
                if (opened.IsInvalid)
                {
                    opened.Dispose();
                    throw new IOException(Native.Message(error, $"{path} could not be opened"));
                }
                return opened;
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
        DatabaseHandle database = await Task.Run(() => Made(Native.Database(_directory, name, out IntPtr error), error), cancellationToken).ConfigureAwait(false);
        return await ClientAsync(database, name, settings ?? new Settings(), cancellationToken).ConfigureAwait(false);
    }

    /// <summary>A client on no database: for creating, dropping and listing them, and restoring.</summary>
    public async Task<DbClient> AdminAsync(CancellationToken cancellationToken = default)
    {
        DatabaseHandle database = await Task.Run(() => Made(Native.Admin(_directory, out IntPtr error), error), cancellationToken).ConfigureAwait(false);
        return await ClientAsync(database, "", new Settings(), cancellationToken).ConfigureAwait(false);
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

    private async Task<DbClient> ClientAsync(DatabaseHandle database, string name, Settings settings, CancellationToken cancellationToken)
    {
        var defaults = new Config("", 0, name, "");
        var config = defaults with
        {
            PoolSize = settings.PoolSize ?? defaults.PoolSize,
            StatementTimeout = settings.StatementTimeout ?? defaults.StatementTimeout,
            LockWait = settings.LockWait ?? defaults.LockWait,
        };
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
    private sealed class Transport : ITransport
    {
        private readonly ConnectionHandle _connection;
        private int _closed;

        public Transport(ConnectionHandle connection) => _connection = connection;

        public Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame) => Task.Run(() => Call(frame));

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
