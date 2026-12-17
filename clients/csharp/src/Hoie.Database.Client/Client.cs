// The client: statements, transactions, named locks, administration.

using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client;

/// <summary>One row of a result: its values in order, also read by column name.</summary>
public sealed class Row
{
    internal Row(IReadOnlyList<string> columns, object?[] values)
    {
        Columns = columns;
        Values = values;
    }

    public IReadOnlyList<string> Columns { get; }

    /// <summary>The values, each of the types <see cref="Hoie.Database.Client.Values.ToWire"/> gives.</summary>
    public IReadOnlyList<object?> Values { get; }

    /// <summary>The value of the named column. A <see cref="DbException"/> with <see cref="ErrorCode.NotFound"/> if the result has no such column.</summary>
    public object? this[string name]
    {
        get
        {
            for (int i = 0; i < Columns.Count; i++)
            {
                if (Columns[i] == name)
                {
                    return Values[i];
                }
            }
            throw new DbException(ErrorCode.NotFound, $"no column \"{name}\" in the result");
        }
    }

    /// <summary>The value at a position, counting from 0.</summary>
    public object? this[int index] =>
        index >= 0 && index < Values.Count ? Values[index] : throw new DbException(ErrorCode.NotFound, $"no column {index} in the result");

    /// <summary>
    /// The named column as a <typeparamref name="T"/>: <c>row.Get&lt;long&gt;("id")</c>,
    /// <c>row.Get&lt;string?&gt;("email")</c>. NULL is read as the type's
    /// default only where <typeparamref name="T"/> can be null; otherwise, and for a value of
    /// another type, a <see cref="DbException"/> with <see cref="ErrorCode.TypeMismatch"/>.
    /// </summary>
    public T Get<T>(string name) => As<T>(this[name], $"column \"{name}\"");

    /// <summary>The value at a position as a <typeparamref name="T"/>.</summary>
    public T Get<T>(int index) => As<T>(this[index], $"column {index}");

    private static T As<T>(object? value, string what)
    {
        if (value is T typed)
        {
            return typed;
        }
        if (value is null && default(T) is null && (!typeof(T).IsValueType || Nullable.GetUnderlyingType(typeof(T)) is not null))
        {
            return default!;
        }
        string found = value is null ? "NULL" : $"a {value.GetType().Name}";
        throw new DbException(ErrorCode.TypeMismatch, $"{what} is {found}, not a {typeof(T).Name}");
    }

    /// <summary>The row as a dictionary from column name to value.</summary>
    public Dictionary<string, object?> ToDictionary()
    {
        var row = new Dictionary<string, object?>(Columns.Count);
        for (int i = 0; i < Columns.Count; i++)
        {
            row[Columns[i]] = Values[i];
        }
        return row;
    }
}

/// <summary>The rows a statement returned, and how many rows it touched.</summary>
public sealed class Rows : IReadOnlyList<Row>
{
    private readonly Row[] _rows;

    internal Rows(RowSet set)
    {
        Columns = set.Columns;
        _rows = set.Values.Select(values => new Row(set.Columns, values)).ToArray();
        Affected = CountOf(set.Affected);
        Total = set.Total is ulong total ? CountOf(total) : null;
    }

    private static long CountOf(ulong n) =>
        n <= long.MaxValue ? (long)n : throw new DbException(ErrorCode.Connection, "a count beyond what a long can hold");

    public IReadOnlyList<string> Columns { get; }

    /// <summary>Rows a write inserted, updated or deleted, whether or not it returned them; rows a read returned.</summary>
    public long Affected { get; }

    /// <summary>For a query built WithTotal: how many rows there are before offset and limit.</summary>
    public long? Total { get; }

    public int Count => _rows.Length;

    public Row this[int index] => _rows[index];

    public IEnumerator<Row> GetEnumerator() => ((IEnumerable<Row>)_rows).GetEnumerator();

    IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();

    /// <summary>The first row, if there is one.</summary>
    public Row? Opt() => _rows.Length > 0 ? _rows[0] : null;

    /// <summary>The only row. An error if there is none (<see cref="ErrorCode.NotFound"/>) or more than one (<see cref="ErrorCode.InvalidRequest"/>).</summary>
    public Row One() => _rows.Length switch
    {
        1 => _rows[0],
        0 => throw new DbException(ErrorCode.NotFound, "expected one row, got none"),
        _ => throw new DbException(ErrorCode.InvalidRequest, "expected one row, got several"),
    };

    /// <summary>The first column of every row.</summary>
    public object?[] Column() => _rows.Select(row => row[0]).ToArray();

    /// <summary>The named column of every row.</summary>
    public object?[] Column(string name) => _rows.Select(row => row[name]).ToArray();

    public Dictionary<string, object?>[] Objects() => _rows.Select(row => row.ToDictionary()).ToArray();
}

/// <summary>
/// What a <see cref="Client"/> and a <see cref="Transaction"/> have in
/// common, so code that reads and writes can be handed either. On a
/// Client each statement is its own transaction: it takes effect whole or
/// not at all, and is durable when the call returns.
/// </summary>
public abstract class Db
{
    private protected Db()
    {
    }

    /// <summary>Sends one request and returns its answer. The other methods are built on this.</summary>
    public abstract Task<Response> CallAsync(Request request, CancellationToken cancellationToken = default);

    internal static Rows RowsOf(Response response) =>
        response is Response.Rows rows ? new Rows(rows.Set) : throw DbException.Unexpected("a statement");

    internal static void Ok(Response response)
    {
        if (response is not Response.Ok)
        {
            throw DbException.Unexpected("a command");
        }
    }

    /// <summary>Runs a query.</summary>
    public async Task<Rows> QueryAsync(Query query, CancellationToken cancellationToken = default) =>
        RowsOf(await CallAsync(new Request.Query(query.Spec), cancellationToken).ConfigureAwait(false));

    /// <summary>Runs a query and gives its first row, if it has one.</summary>
    public async Task<Row?> QueryOptAsync(Query query, CancellationToken cancellationToken = default) =>
        (await QueryAsync(query, cancellationToken).ConfigureAwait(false)).Opt();

    /// <summary>Runs a query that must give exactly one row.</summary>
    public async Task<Row> QueryOneAsync(Query query, CancellationToken cancellationToken = default) =>
        (await QueryAsync(query, cancellationToken).ConfigureAwait(false)).One();

    /// <summary>The row with this primary key.</summary>
    public Task<Row?> GetAsync(string table, IEnumerable<object?> key, CancellationToken cancellationToken = default) =>
        QueryOptAsync(Query.Table(table).Key(key), cancellationToken);

    /// <summary>
    /// Inserts rows. The result holds what Returning asked for and, as
    /// Affected, how many rows were inserted or updated.
    /// </summary>
    public async Task<Rows> InsertAsync(Insert insert, CancellationToken cancellationToken = default) =>
        RowsOf(await CallAsync(new Request.Insert(insert.Spec), cancellationToken).ConfigureAwait(false));

    public async Task<Rows> UpdateAsync(Update update, CancellationToken cancellationToken = default) =>
        RowsOf(await CallAsync(new Request.Update(update.Spec), cancellationToken).ConfigureAwait(false));

    public async Task<Rows> DeleteAsync(Delete delete, CancellationToken cancellationToken = default) =>
        RowsOf(await CallAsync(new Request.Delete(delete.Spec), cancellationToken).ConfigureAwait(false));

    private async Task SchemaAsync(Ddl change, CancellationToken cancellationToken) =>
        Ok(await CallAsync(new Request.Schema(change), cancellationToken).ConfigureAwait(false));

    /// <summary>Creates a table. An error if one of that name exists.</summary>
    public Task CreateTableAsync(TableDef def, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.CreateTable(def.Spec, false), cancellationToken);

    /// <summary>Creates a table unless one of that name exists. Does not compare the definitions.</summary>
    public Task CreateTableIfNotExistsAsync(TableDef def, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.CreateTable(def.Spec, true), cancellationToken);

    public Task DropTableAsync(string name, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.DropTable(name, false), cancellationToken);

    public Task DropTableIfExistsAsync(string name, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.DropTable(name, true), cancellationToken);

    /// <summary>Adds a column. Existing rows read its default, or NULL.</summary>
    public Task AddColumnAsync(string table, ColumnDef column, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.AddColumn(table, column.Spec, false), cancellationToken);

    public Task AddColumnIfNotExistsAsync(string table, ColumnDef column, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.AddColumn(table, column.Spec, true), cancellationToken);

    public Task DropColumnAsync(string table, string column, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.DropColumn(table, column, false), cancellationToken);

    public Task DropColumnIfExistsAsync(string table, string column, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.DropColumn(table, column, true), cancellationToken);

    /// <summary>Adds an index and fills it from the rows already there.</summary>
    public Task CreateIndexAsync(string table, IndexDef index, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.CreateIndex(table, index.Spec, false), cancellationToken);

    public Task CreateIndexIfNotExistsAsync(string table, IndexDef index, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.CreateIndex(table, index.Spec, true), cancellationToken);

    public Task DropIndexAsync(string table, string index, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.DropIndex(table, index, false), cancellationToken);

    public Task DropIndexIfExistsAsync(string table, string index, CancellationToken cancellationToken = default) =>
        SchemaAsync(new Ddl.DropIndex(table, index, true), cancellationToken);

    /// <summary>Every table's definition as the server holds it.</summary>
    public async Task<IReadOnlyList<TableSpec>> DescribeAsync(CancellationToken cancellationToken = default) =>
        await CallAsync(new Request.Describe(), cancellationToken).ConfigureAwait(false) is Response.Tables tables
            ? tables.List
            : throw DbException.Unexpected("describe");

    /// <summary>One table's definition, if the table exists.</summary>
    public async Task<TableSpec?> DescribeTableAsync(string name, CancellationToken cancellationToken = default) =>
        (await DescribeAsync(cancellationToken).ConfigureAwait(false)).FirstOrDefault(t => t.Name == name);

    /// <summary>The server's clock. Inside a transaction, the moment it began.</summary>
    public async Task<Timestamp> NowAsync(CancellationToken cancellationToken = default) =>
        await CallAsync(new Request.Now(), cancellationToken).ConfigureAwait(false) is Response.Time time
            ? new Timestamp(time.Micros)
            : throw DbException.Unexpected("now");
}

/// <summary>
/// An open transaction. Statements run through it see each other's
/// effects; nobody else sees them until <see cref="CommitAsync"/>. It
/// occupies one pooled connection until it is committed or rolled back:
/// end every transaction that is begun (disposing it rolls it back if it
/// is still open), or use <see cref="Client.TransactionAsync{T}"/>, which does.
/// After a statement fails, the transaction can only be rolled back, or
/// rolled back to a savepoint taken before the failure.
/// </summary>
public sealed class Transaction : Db, IAsyncDisposable
{
    private readonly SemaphoreSlim _turn = new(1, 1);
    private Lease? _lease;
    private volatile bool _conflicted;

    internal Transaction(Lease lease) => _lease = lease;

    /// <summary>
    /// Whether the server has ended the transaction because a commit made
    /// beside it changed something it had read: it can be run again. Only
    /// an optimistic transaction ever is.
    /// </summary>
    public bool Conflicted => _conflicted;

    public bool Ended => Volatile.Read(ref _lease) is null;

    private static DbException EndedAlready() => new(ErrorCode.TransactionAborted, "the transaction has already ended");

    /// <summary>One request at a time, in the order they were made.</summary>
    private async Task<T> InTurnAsync<T>(Func<Task<T>> work, CancellationToken cancellationToken)
    {
        await _turn.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            return await work().ConfigureAwait(false);
        }
        catch (DbException e) when (e.Code == ErrorCode.Conflict)
        {
            _conflicted = true;
            throw;
        }
        finally
        {
            _turn.Release();
        }
    }

    public override Task<Response> CallAsync(Request request, CancellationToken cancellationToken = default) =>
        InTurnAsync(() => (_lease ?? throw EndedAlready()).Conn.CallAsync(request, cancellationToken), cancellationToken);

    private Task FinishAsync(Request request, CancellationToken cancellationToken) =>
        InTurnAsync(async () =>
        {
            Lease lease = _lease ?? throw EndedAlready();
            _lease = null;
            try
            {
                // Whatever the answer, the server has ended the transaction: an
                // error on commit means it was rolled back.
                Ok(await lease.Conn.CallAsync(request, cancellationToken).ConfigureAwait(false));
            }
            finally
            {
                lease.Held = false;
                lease.Release();
            }
            return true;
        }, cancellationToken);

    /// <summary>Makes the transaction's changes permanent and visible. When this returns they are on disk.</summary>
    public Task CommitAsync(CancellationToken cancellationToken = default) => FinishAsync(new Request.Commit(), cancellationToken);

    public Task RollbackAsync(CancellationToken cancellationToken = default) => FinishAsync(new Request.Rollback(), cancellationToken);

    /// <summary>Marks a point to return to with <see cref="RollbackToAsync"/>.</summary>
    public async Task SavepointAsync(string name, CancellationToken cancellationToken = default) =>
        Ok(await CallAsync(new Request.Savepoint(name), cancellationToken).ConfigureAwait(false));

    /// <summary>
    /// Undoes everything since the savepoint, which stays in place. Also
    /// clears the failed state a statement error left behind.
    /// </summary>
    public async Task RollbackToAsync(string name, CancellationToken cancellationToken = default) =>
        Ok(await CallAsync(new Request.RollbackTo(name), cancellationToken).ConfigureAwait(false));

    /// <summary>Forgets the savepoint, keeping what was done since.</summary>
    public async Task ReleaseAsync(string name, CancellationToken cancellationToken = default) =>
        Ok(await CallAsync(new Request.Release(name), cancellationToken).ConfigureAwait(false));

    /// <summary>Rolls back if the transaction is still open, and never throws.</summary>
    public async Task AbandonAsync()
    {
        if (Ended)
        {
            return;
        }
        try
        {
            await RollbackAsync().ConfigureAwait(false);
        }
        catch (DbException)
        {
            // A rollback that fails leaves nothing open: its connection is closed.
        }
    }

    /// <summary>The same as <see cref="AbandonAsync"/>.</summary>
    public async ValueTask DisposeAsync() => await AbandonAsync().ConfigureAwait(false);
}

/// <summary>A named lock held on the server. See <see cref="Client.LockAsync"/>. Disposing it gives the lock up.</summary>
public sealed class LockGuard : IAsyncDisposable
{
    private Lease? _lease;

    internal LockGuard(Lease lease, string name)
    {
        _lease = lease;
        Name = name;
    }

    public string Name { get; }

    /// <summary>Gives the lock up.</summary>
    public async Task UnlockAsync(CancellationToken cancellationToken = default)
    {
        Lease? lease = Interlocked.Exchange(ref _lease, null);
        if (lease is null)
        {
            return;
        }
        try
        {
            Db.Ok(await lease.Conn.CallAsync(new Request.Unlock(Name), cancellationToken).ConfigureAwait(false));
            lease.Held = false;
        }
        finally
        {
            // Still held, the connection is closed, which gives the lock up too.
            lease.Release();
        }
    }

    /// <summary>Gives the lock up. If the server cannot be told, the connection is closed, which gives it up too.</summary>
    public async ValueTask DisposeAsync()
    {
        try
        {
            await UnlockAsync().ConfigureAwait(false);
        }
        catch (DbException)
        {
            // The connection was closed instead, which gives the lock up.
        }
    }
}

/// <summary>A handle on the database. It keeps a small pool of connections and opens them as they are needed.</summary>
public sealed class Client : Db, IAsyncDisposable
{
    /// <summary>How many times TransactionAsync runs its work beside other writers before it runs it as the only one.</summary>
    private const int OptimisticRuns = 2;

    /// <summary>How long one request to take a named lock waits, so that a statement timeout cannot cut a longer wait.</summary>
    private const ulong LockSliceMillis = 5_000;

    private readonly Pool _pool;

    private Client(Config config, Connector? connector) => _pool = new Pool(config, connector);

    public Config Config => _pool.Config;

    internal Pool Pool => _pool;

    /// <summary>
    /// Builds a client from a <c>database://</c> URL without opening a
    /// connection. A malformed URL still throws here; connections open on
    /// the first request, so a service can start while the database is
    /// temporarily unreachable.
    /// </summary>
    public static Client Lazy(string url, Connector? connector = null) => new(Config.FromUrl(url), connector);

    /// <summary>The same from a <see cref="Config"/>.</summary>
    public static Client Lazy(Config config, Connector? connector = null) => new(config ?? throw new ArgumentNullException(nameof(config)), connector);

    /// <summary>
    /// Connects to a <c>database://</c> URL, checking the address and the
    /// password with one connection. With a connector, the connections are
    /// the ones it opens, and the address is not used.
    /// </summary>
    public static Task<Client> ConnectAsync(string url, Connector? connector = null, CancellationToken cancellationToken = default) =>
        ConnectAsync(Config.FromUrl(url), connector, cancellationToken);

    /// <summary>The same from a <see cref="Config"/>.</summary>
    public static async Task<Client> ConnectAsync(Config config, Connector? connector = null, CancellationToken cancellationToken = default)
    {
        Client client = Lazy(config, connector);
        await client.PingAsync(cancellationToken).ConfigureAwait(false);
        return client;
    }

    public override Task<Response> CallAsync(Request request, CancellationToken cancellationToken = default) =>
        _pool.WithAsync(conn => conn.CallAsync(request, cancellationToken), cancellationToken);

    /// <summary>Whether the server answers.</summary>
    public async Task PingAsync(CancellationToken cancellationToken = default) =>
        Ok(await CallAsync(new Request.Ping(), cancellationToken).ConfigureAwait(false));

    /// <summary>
    /// Closes the idle connections now, and the ones in use as they are
    /// released. The client can still be used and will reconnect.
    /// </summary>
    public void Close() => _pool.Clear();

    /// <summary>The same as <see cref="Close"/>.</summary>
    public ValueTask DisposeAsync()
    {
        Close();
        return ValueTask.CompletedTask;
    }

    // ---- transactions

    private async Task<Transaction> BeginWithAsync(TxnKind kind, CancellationToken cancellationToken)
    {
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            Ok(await lease.Conn.CallAsync(new Request.Begin(kind, Durations.Millis(Config.LockWait)), cancellationToken).ConfigureAwait(false));
        }
        catch
        {
            lease.Release();
            throw;
        }
        lease.Held = true;
        return new Transaction(lease);
    }

    /// <summary>
    /// Starts a transaction that is the database's only writer until it
    /// ends. It waits for any other writer to finish, and every other
    /// writer then waits for it: keep it short. Its commit cannot conflict.
    /// </summary>
    public Task<Transaction> BeginAsync(CancellationToken cancellationToken = default) => BeginWithAsync(TxnKind.Exclusive, cancellationToken);

    /// <summary>
    /// Starts a transaction that may write and holds nobody up: it runs
    /// beside other writers, on a copy of the database that only it sees.
    /// Its commit checks that no commit made meanwhile has changed anything
    /// it was told; if one has, the commit fails with
    /// <see cref="ErrorCode.Conflict"/>, nothing of the transaction takes
    /// effect, and it can be run again. <see cref="TransactionAsync{T}"/> does all of that.
    /// </summary>
    public Task<Transaction> BeginOptimisticAsync(CancellationToken cancellationToken = default) => BeginWithAsync(TxnKind.Optimistic, cancellationToken);

    /// <summary>
    /// Starts a transaction that only reads. It sees the database as of
    /// this moment whatever is written meanwhile, and blocks nobody.
    /// </summary>
    public Task<Transaction> BeginReadAsync(CancellationToken cancellationToken = default) => BeginWithAsync(TxnKind.Read, cancellationToken);

    /// <summary>
    /// Runs <paramref name="work"/> in a writing transaction: commits if it
    /// returns, rolls back if it throws. The result is as if nothing else
    /// had written while it ran.
    /// </summary>
    /// <remarks>
    /// <paramref name="work"/> may be called more than once. It runs first
    /// beside other writers (see <see cref="BeginOptimisticAsync"/>). If
    /// another writer's commit then proves to have changed something it
    /// read, that run is undone whole and the work is called again: once
    /// more the same way, and after that as the database's only writer,
    /// which cannot fail so. The work should therefore do nothing but talk
    /// to the database through the transaction it is given; use
    /// <see cref="ExclusiveAsync{T}"/> for work that must run exactly once.
    /// </remarks>
    public async Task<T> TransactionAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        for (int run = 0; run < OptimisticRuns; run++)
        {
            Transaction tx = await BeginOptimisticAsync(cancellationToken).ConfigureAwait(false);
            T value;
            try
            {
                value = await work(tx).ConfigureAwait(false);
            }
            catch
            {
                bool conflicted = tx.Conflicted;
                await tx.AbandonAsync().ConfigureAwait(false);
                if (conflicted)
                {
                    continue;
                }
                throw;
            }
            try
            {
                await tx.CommitAsync(cancellationToken).ConfigureAwait(false);
                return value;
            }
            catch (DbException e) when (e.Code == ErrorCode.Conflict)
            {
                // Run again.
            }
            finally
            {
                // A commit that was cancelled before it was sent left the
                // transaction open, and its connection out of the pool.
                await tx.AbandonAsync().ConfigureAwait(false);
            }
        }
        return await ExclusiveAsync(work, cancellationToken).ConfigureAwait(false);
    }

    /// <summary>The same for work that gives nothing back.</summary>
    public Task TransactionAsync(Func<Transaction, Task> work, CancellationToken cancellationToken = default) =>
        TransactionAsync(async tx =>
        {
            await work(tx).ConfigureAwait(false);
            return true;
        }, cancellationToken);

    /// <summary>
    /// Runs <paramref name="work"/>, once, in a transaction that is the
    /// database's only writer while it runs (see <see cref="BeginAsync"/>).
    /// </summary>
    public async Task<T> ExclusiveAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        Transaction tx = await BeginAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            T value = await work(tx).ConfigureAwait(false);
            await tx.CommitAsync(cancellationToken).ConfigureAwait(false);
            return value;
        }
        finally
        {
            // Rolled back if the work threw, or if the commit was cancelled
            // before it was sent; a commit that was sent ended it already.
            await tx.AbandonAsync().ConfigureAwait(false);
        }
    }

    /// <summary>The same for work that gives nothing back.</summary>
    public Task ExclusiveAsync(Func<Transaction, Task> work, CancellationToken cancellationToken = default) =>
        ExclusiveAsync(async tx =>
        {
            await work(tx).ConfigureAwait(false);
            return true;
        }, cancellationToken);

    /// <summary>
    /// Runs <paramref name="work"/>, once, in a transaction that is the
    /// database's only writer while it runs, as
    /// <see cref="ExclusiveAsync{T}"/> does, but without first waiting for
    /// the commits before it to reach the disk: for transactions that queue
    /// for the same rows.
    /// </summary>
    /// <remarks>
    /// <para>
    /// An exclusive transaction shows the work only what is on disk, so
    /// each begins by waiting for the sync of the one before it, and a queue
    /// of them moves at one sync apiece. Here the work reads the newest
    /// commit as it stands, which a crash in the next moment may still take
    /// back, and nothing leaves this call until that cannot happen: the
    /// value the work returns, or what it throws, is given to the caller
    /// only once every commit the transaction read is on disk, and its own
    /// with them. The transactions then follow each other as fast as they
    /// run and share the syncs.
    /// </para>
    /// <para>
    /// If that never comes to pass, because the disk fails first, the call
    /// throws the disk's error whatever the work did: what the work made of
    /// a commit that may never have been is nobody's to act on.
    /// </para>
    /// <para>
    /// The price is a rule for the work: it must do nothing but talk to the
    /// database through the transaction it is given. Whatever else it did
    /// with what it read (a message sent, a line written) could be about a
    /// commit that, after a crash, was never made. What it returns is safe
    /// to act on, as with any other transaction.
    /// </para>
    /// <para>
    /// Only a database held in this process (the package Hoie.Database) has
    /// such transactions. Over a connection to a server this is
    /// <see cref="ExclusiveAsync{T}"/>.
    /// </para>
    /// </remarks>
    public async Task<T> SerialAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        bool serial;
        try
        {
            serial = await lease.Conn.BeginSerialAsync(Config.LockWait, cancellationToken).ConfigureAwait(false);
        }
        catch
        {
            lease.Release();
            throw;
        }
        if (!serial)
        {
            lease.Release();
            return await ExclusiveAsync(work, cancellationToken).ConfigureAwait(false);
        }
        lease.Held = true;
        Transaction tx = new(lease);
        T value;
        try
        {
            value = await work(tx).ConfigureAwait(false);
        }
        catch
        {
            // What the work threw may rest on what it read, so it is the
            // caller's only once that is on disk, which is what the rollback
            // waits for. If the wait fails (the disk did, and the commit the
            // work read may be one that never was), the caller is told that
            // and not what the work made of the commit. A transaction the
            // work ended itself has waited already.
            if (!tx.Ended)
            {
                await tx.RollbackAsync(CancellationToken.None).ConfigureAwait(false);
            }
            throw;
        }
        try
        {
            await tx.CommitAsync(cancellationToken).ConfigureAwait(false);
        }
        finally
        {
            // A commit that was cancelled before it was sent left the
            // transaction open, and its connection out of the pool.
            await tx.AbandonAsync().ConfigureAwait(false);
        }
        return value;
    }

    /// <summary>The same for work that gives nothing back.</summary>
    public Task SerialAsync(Func<Transaction, Task> work, CancellationToken cancellationToken = default) =>
        SerialAsync(async tx =>
        {
            await work(tx).ConfigureAwait(false);
            return true;
        }, cancellationToken);

    /// <summary>The same for a transaction that only reads: <paramref name="work"/> sees one moment of the database.</summary>
    public async Task<T> ReadAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        Transaction tx = await BeginReadAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            return await work(tx).ConfigureAwait(false);
        }
        finally
        {
            await tx.AbandonAsync().ConfigureAwait(false);
        }
    }

    // ---- named locks

    /// <summary>
    /// Takes the named lock, waiting as long as it takes. The lock belongs
    /// to the guard, not to a transaction: it is held until it is unlocked
    /// or the guard disposed. For work that only one process should do at a
    /// time, such as migrations.
    /// </summary>
    public async Task<LockGuard> LockAsync(string name, CancellationToken cancellationToken = default)
    {
        while (true)
        {
            // Wait in slices, so a statement timeout cannot cut the wait.
            LockGuard? guard = await LockForAsync(name, LockSliceMillis, cancellationToken).ConfigureAwait(false);
            if (guard is not null)
            {
                return guard;
            }
        }
    }

    /// <summary>Takes the named lock if nobody holds it.</summary>
    public Task<LockGuard?> TryLockAsync(string name, CancellationToken cancellationToken = default) => LockForAsync(name, 0, cancellationToken);

    private async Task<LockGuard?> LockForAsync(string name, ulong waitMs, CancellationToken cancellationToken)
    {
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            Response response = await lease.Conn.CallAsync(new Request.Lock(name, waitMs), cancellationToken).ConfigureAwait(false);
            if (response is not Response.Flag flag)
            {
                throw DbException.Unexpected("lock");
            }
            if (flag.Value)
            {
                lease.Held = true;
                return new LockGuard(lease, name);
            }
        }
        catch
        {
            lease.Release();
            throw;
        }
        lease.Release();
        return null;
    }

    /// <summary>Server-wide operations. Most need the administrator's password.</summary>
    public Admin Admin => new(_pool);
}

/// <summary>Server-wide operations. See <see cref="Client.Admin"/>.</summary>
public sealed class Admin
{
    /// <summary>The most bytes of a dump sent in one request of a restore.</summary>
    private const int RestoreChunk = 1 << 20;

    private readonly Pool _pool;

    internal Admin(Pool pool) => _pool = pool;

    private Task<Response> CallAsync(AdminRequest command, CancellationToken cancellationToken) =>
        _pool.WithAsync(conn => conn.CallAsync(new Request.Admin(command), cancellationToken), cancellationToken);

    public async Task CreateDatabaseAsync(string name, string password, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.CreateDatabase(name, password, false), cancellationToken).ConfigureAwait(false));

    public async Task CreateDatabaseIfNotExistsAsync(string name, string password, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.CreateDatabase(name, password, true), cancellationToken).ConfigureAwait(false));

    /// <summary>Removes a database and its files.</summary>
    public async Task DropDatabaseAsync(string name, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.DropDatabase(name, false), cancellationToken).ConfigureAwait(false));

    public async Task DropDatabaseIfExistsAsync(string name, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.DropDatabase(name, true), cancellationToken).ConfigureAwait(false));

    public async Task SetPasswordAsync(string name, string password, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.SetPassword(name, password), cancellationToken).ConfigureAwait(false));

    public async Task<IReadOnlyList<string>> ListDatabasesAsync(CancellationToken cancellationToken = default) =>
        await CallAsync(new AdminRequest.ListDatabases(), cancellationToken).ConfigureAwait(false) is Response.Names names
            ? names.List
            : throw DbException.Unexpected("list databases");

    /// <summary>Moves everything the log holds into the data file.</summary>
    public async Task CheckpointAsync(CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.Checkpoint(), cancellationToken).ConfigureAwait(false));

    /// <summary>
    /// Verifies the files of the connection's database, or of every
    /// database on an administering connection. Returns a report; throws if
    /// anything is wrong.
    /// </summary>
    public async Task<string> CheckAsync(CancellationToken cancellationToken = default) =>
        await CallAsync(new AdminRequest.Check(), cancellationToken).ConfigureAwait(false) is Response.Text text
            ? text.Value
            : throw DbException.Unexpected("check");

    public async Task<string> StatsAsync(CancellationToken cancellationToken = default) =>
        await CallAsync(new AdminRequest.Stats(), cancellationToken).ConfigureAwait(false) is Response.Text text
            ? text.Value
            : throw DbException.Unexpected("stats");

    /// <summary>
    /// Hands a dump of the named databases, or of all of them when none is
    /// named, to <paramref name="write"/>, piece by piece. The dump is each
    /// database as of one moment, taken without stopping writers. The next
    /// piece is read from the server only once <paramref name="write"/> has
    /// finished with the last, so a slow writer holds the server back
    /// rather than filling this process's memory. Returns the bytes written.
    /// </summary>
    public Task<long> DumpAsync(Func<ReadOnlyMemory<byte>, CancellationToken, ValueTask> write, IEnumerable<string>? databases = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(write);
        string[] names = databases?.ToArray() ?? [];
        return _pool.WithAsync(async conn =>
        {
            await conn.SendAsync(new Request.Admin(new AdminRequest.Dump(names)), cancellationToken).ConfigureAwait(false);
            long written = 0;
            while (true)
            {
                Response response = await conn.ReceiveAsync(null, cancellationToken).ConfigureAwait(false);
                switch (response)
                {
                    case Response.Chunk chunk:
                        await write(chunk.Bytes, cancellationToken).ConfigureAwait(false);
                        written += chunk.Bytes.Length;
                        break;
                    case Response.Ok:
                        conn.Settle();
                        return written;
                    case Response.Error error:
                        conn.Settle();
                        if (error.Exception.Code == ErrorCode.Unavailable)
                        {
                            conn.Gone = true;
                        }
                        throw error.Exception;
                    default:
                        throw DbException.Unexpected("dump");
                }
            }
        }, cancellationToken);
    }

    /// <summary>The same, written to <paramref name="destination"/>.</summary>
    public Task<long> DumpAsync(Stream destination, IEnumerable<string>? databases = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(destination);
        return DumpAsync((piece, token) => destination.WriteAsync(piece, token), databases, cancellationToken);
    }

    /// <summary>
    /// Loads a dump. Each database in it is created; one that already
    /// exists is an error unless <paramref name="replace"/>, which swaps it
    /// for the dump's. Nothing is changed unless the whole dump is read
    /// and verified.
    /// </summary>
    public Task RestoreAsync(ReadOnlyMemory<byte> dump, bool replace = false, CancellationToken cancellationToken = default) =>
        RestoreAsync(One(dump), replace, cancellationToken);

    /// <summary>The same, read from <paramref name="source"/> as it comes.</summary>
    public Task RestoreAsync(Stream source, bool replace = false, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(source);
        return RestoreAsync(Pieces(source, cancellationToken), replace, cancellationToken);
    }

    private static async IAsyncEnumerable<ReadOnlyMemory<byte>> One(ReadOnlyMemory<byte> dump)
    {
        await Task.CompletedTask.ConfigureAwait(false);
        yield return dump;
    }

    private static async IAsyncEnumerable<ReadOnlyMemory<byte>> Pieces(Stream source, [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken)
    {
        while (true)
        {
            byte[] buffer = new byte[RestoreChunk];
            int n = await source.ReadAtLeastAsync(buffer, RestoreChunk, throwOnEndOfStream: false, cancellationToken).ConfigureAwait(false);
            if (n == 0)
            {
                yield break;
            }
            yield return buffer.AsMemory(0, n);
        }
    }

    /// <summary>The same, from pieces of a dump as they come.</summary>
    public async Task RestoreAsync(IAsyncEnumerable<ReadOnlyMemory<byte>> pieces, bool replace = false, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(pieces);
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            // Until the restore ends, the connection holds a half-loaded dump.
            lease.Held = true;
            Conn conn = lease.Conn;
            Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreBegin(replace)), cancellationToken).ConfigureAwait(false));
            await foreach (ReadOnlyMemory<byte> piece in pieces.WithCancellation(cancellationToken).ConfigureAwait(false))
            {
                for (int at = 0; at < piece.Length; at += RestoreChunk)
                {
                    ReadOnlyMemory<byte> chunk = piece.Slice(at, Math.Min(RestoreChunk, piece.Length - at));
                    Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreChunk(chunk)), cancellationToken).ConfigureAwait(false));
                }
            }
            try
            {
                Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreEnd()), cancellationToken).ConfigureAwait(false));
            }
            finally
            {
                lease.Held = false;
            }
        }
        finally
        {
            lease.Release();
        }
    }
}
