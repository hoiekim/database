// The client: statements, transactions, named locks, administration.

using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading;
using System.Threading.Channels;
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
/// What a query made the server read: the answer of <see cref="Db.ExplainAsync"/>.
/// A query reads the range it names, in order, and filters what that
/// gives; one that names none reads a range the server chose from its
/// filter, or the whole table. What can be wrong with either is that far
/// more is read than the query returns, and these figures say so, with
/// the way in that was taken.
/// </summary>
/// <param name="IndexEntries">Entries read from indexes: those of an ordered index's range, the children a tree walk found, a search's hits.</param>
/// <param name="RowsRead">Rows read from tables: in key order, through an index, and by joins and subqueries.</param>
/// <param name="RowsReturned">Rows the query returned.</param>
/// <param name="Took">How long the server took over it.</param>
/// <param name="Way">
/// The way into each table: the query's own if it named one, then each the
/// server chose, for the query or for a join or subquery of it, marked
/// <c>chosen</c>. For example <c>"mails" by index "mails_user_date", chosen</c>.
/// </param>
public sealed record Explained(long IndexEntries, long RowsRead, long RowsReturned, TimeSpan Took, string Way)
{
    private static readonly string[] Columns = ["index_entries", "rows_read", "rows_returned", "micros"];

    internal static Explained Of(Response response)
    {
        Row row = Db.RowsOf(response).One();
        long Figure(int n) => Math.Max(0, row.Get<long>(Columns[n]));
        long micros = Figure(3);
        TimeSpan took = micros >= TimeSpan.MaxValue.Ticks / TimeSpan.TicksPerMicrosecond ? TimeSpan.MaxValue : TimeSpan.FromTicks(micros * TimeSpan.TicksPerMicrosecond);
        return new Explained(Figure(0), Figure(1), Figure(2), took, row.Get<string>("way"));
    }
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

    /// <summary>
    /// Runs a prepared statement with a value for each of its params, in
    /// order: see <see cref="Prepared"/>. The result is what the statement
    /// gives when run as it is: a query's rows, or what a write returns.
    /// </summary>
    public async Task<Rows> ExecuteAsync(Prepared prepared, IEnumerable<object?> parameters, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(prepared);
        Request request = prepared.Run(parameters);
        return RowsOf(await CallAsync(request, cancellationToken).ConfigureAwait(false));
    }

    /// <summary>
    /// Runs a query and says what it made the server read, instead of
    /// giving its rows: see <see cref="Explained"/>. For finding out why a
    /// query is slow, or whether one will be when the table has grown.
    /// </summary>
    public async Task<Explained> ExplainAsync(Query query, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(query);
        return Explained.Of(await CallAsync(new Request.Explain(new Request.Query(query.Spec)), cancellationToken).ConfigureAwait(false));
    }

    /// <summary>The same for a prepared query run with these values.</summary>
    public async Task<Explained> ExplainPreparedAsync(Prepared prepared, IEnumerable<object?> parameters, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(prepared);
        Request request = new Request.Explain(prepared.Run(parameters));
        return Explained.Of(await CallAsync(request, cancellationToken).ConfigureAwait(false));
    }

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
    /// <summary>In a sharded database: the transaction as it is on each shard it has come to, in place of the lease. Null once ended.</summary>
    private Across? _across;
    private volatile bool _spans;
    private volatile bool _conflicted;
    private volatile bool _cameToSeveralShards;
    /// <summary>How to begin it, while it has not begun on the server: its first statement takes the begin along.</summary>
    private (TxnKind Kind, ulong LockWaitMs)? _pending;

    /// <summary>A transaction already begun on the server as the database's only writer.</summary>
    internal Transaction(Lease lease)
        : this(lease, TxnKind.Exclusive)
    {
    }

    internal Transaction(Lease lease, TxnKind kind, (TxnKind Kind, ulong LockWaitMs)? pending = null)
    {
        _lease = lease;
        Kind = kind;
        _pending = pending;
    }

    /// <summary>A transaction of a sharded database, which has begun nowhere: it begins on each shard its statements come to.</summary>
    internal Transaction(Across across, TxnKind kind)
    {
        _across = across;
        Kind = kind;
    }

    /// <summary>How the transaction stands, or will stand, to the database's writers.</summary>
    internal TxnKind Kind { get; }

    /// <summary>Whether it has yet to begin on the server: no statement has been sent.</summary>
    internal bool Pending => _pending is not null;

    /// <summary>
    /// Whether the server has ended the transaction because a commit made
    /// beside it changed something it had read: it can be run again. Only
    /// an optimistic transaction ever is.
    /// </summary>
    public bool Conflicted => _conflicted;

    /// <summary>
    /// Whether the server has refused the transaction a second shard of a
    /// sharded database, as the only writer of the first: nothing of it
    /// took effect, and it can be run beside the other writers.
    /// </summary>
    internal bool CameToSeveralShards => _cameToSeveralShards;

    /// <summary>Whether, in a sharded database, it has come to more than one shard: no run of its work can then be the only writer.</summary>
    internal bool Spans => _spans;

    public bool Ended => Volatile.Read(ref _lease) is null && Volatile.Read(ref _across) is null;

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
        catch (DbException e) when (e.Code == ErrorCode.SeveralShards)
        {
            _cameToSeveralShards = true;
            throw;
        }
        finally
        {
            _turn.Release();
        }
    }

    public override Task<Response> CallAsync(Request request, CancellationToken cancellationToken = default) =>
        InTurnAsync(async () =>
        {
            if (_across is Across across)
            {
                try
                {
                    return await across.CallAsync(request, cancellationToken).ConfigureAwait(false);
                }
                finally
                {
                    _spans |= across.Spans;
                }
            }
            Lease lease = _lease ?? throw EndedAlready();
            (TxnKind Kind, ulong LockWaitMs)? begin = _pending;
            _pending = null;
            Request sent = request;
            if (begin is (TxnKind kind, ulong lockWaitMs))
            {
                // Its first statement: the server begins the transaction and
                // runs the statement in it. Whatever it answers, the
                // connection then carries a transaction that has to be ended.
                lease.Held = true;
                sent = new Request.BeginWith(kind, lockWaitMs, request);
            }
            try
            {
                return await lease.Conn.CallAsync(sent, cancellationToken).ConfigureAwait(false);
            }
            catch when (begin is not null && lease.Conn.NeverLeft)
            {
                // Refused here, before it was sent (it was too large to send,
                // say): the server has begun nothing. The transaction is still
                // to begin, with whatever statement comes next; were it taken
                // for begun, that statement would go out alone.
                _pending = begin;
                lease.Held = false;
                throw;
            }
        }, cancellationToken);

    private Task FinishAsync(Request request, CancellationToken cancellationToken) =>
        InTurnAsync(async () =>
        {
            if (_across is Across across)
            {
                _across = null;
                await across.FinishAsync(request is Request.Commit, cancellationToken).ConfigureAwait(false);
                return true;
            }
            Lease lease = _lease ?? throw EndedAlready();
            _lease = null;
            if (_pending is not null)
            {
                // It ran no statement, so it never began: there is nothing on
                // the server to end.
                _pending = null;
                lease.Release();
                return true;
            }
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
    /// <summary>How long one request to take a named lock waits, so that a statement timeout cannot cut a longer wait.</summary>
    private const ulong LockSliceMillis = 5_000;

    /// <summary>
    /// How many runs in all <see cref="TransactionAsync{T}"/> gives a work
    /// that spans the shards of a sharded database, which can be run only
    /// beside the other writers, and so may conflict every time.
    /// </summary>
    private const int RunsAcrossShards = 24;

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
        SendAsync(request, conn => conn.CallAsync(request, cancellationToken), cancellationToken);

    /// <summary>
    /// Sends a request with <paramref name="call"/> on a connection of the
    /// pool. Of a sharded database, a statement or a batch goes straight to
    /// the shard that holds every row it names, if there is one.
    /// </summary>
    private Task<T> SendAsync<T>(Request request, Func<Conn, Task<T>> call, CancellationToken cancellationToken) =>
        _pool.Sharded && request is Request.Query or Request.Insert or Request.Update or Request.Delete or Request.Prepared or Request.Batch
            ? OnItsShardAsync(request, call, cancellationToken)
            : _pool.WithAsync(call, cancellationToken);

    /// <summary>
    /// Sends a statement or a batch of a sharded database to the shard that
    /// holds every row it names, or where there is no such shard to the
    /// database itself.
    /// </summary>
    private async Task<T> OnItsShardAsync<T>(Request request, Func<Conn, Task<T>> call, CancellationToken cancellationToken)
    {
        Shards? shards = await _pool.ShardsAsync(cancellationToken).ConfigureAwait(false);
        if (shards?.ShardFor(request) is uint shard)
        {
            try
            {
                return await shards.PoolOf(_pool, shard).WithAsync(call, cancellationToken).ConfigureAwait(false);
            }
            catch (DbException e) when (e.Code == ErrorCode.WrongShard)
            {
                // The map this client keeps is old: it is read again, and the
                // statement, which the shard did not run, goes the long way
                // this once.
                await shards.ReadAgainAsync(_pool, cancellationToken).ConfigureAwait(false);
            }
        }
        return await _pool.WithAsync(call, cancellationToken).ConfigureAwait(false);
    }

    /// <summary>Whether the server answers.</summary>
    public async Task PingAsync(CancellationToken cancellationToken = default) =>
        Ok(await CallAsync(new Request.Ping(), cancellationToken).ConfigureAwait(false));

    /// <summary>
    /// In a sharded database: creates a table whose rows are split between
    /// the shards by <paramref name="keyColumns"/>, the first columns of its
    /// primary key. Rows that agree on them are in one shard, and a
    /// statement that names them runs on that shard alone. Columns that are
    /// not the first of the primary key, or none, are refused with
    /// <see cref="ErrorCode.InvalidRequest"/> before anything is sent.
    /// </summary>
    public async Task CreateShardedTableAsync(TableDef def, IEnumerable<string> keyColumns, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(def);
        ArgumentNullException.ThrowIfNull(keyColumns);
        TableSpec spec = def.Spec;
        string[] key = keyColumns.ToArray();
        if (key.Length == 0 || !spec.PrimaryKey.Take(key.Length).SequenceEqual(key))
        {
            throw new DbException(
                ErrorCode.InvalidRequest,
                $"the shard key of table {TlsContext.Debugged(spec.Name)} is the first columns of its primary key {Listed(spec.PrimaryKey)}: not {Listed(key)}");
        }
        Ok(await CallAsync(new Request.Shard(new ShardRequest.CreateTable(spec, (uint)key.Length, false)), cancellationToken).ConfigureAwait(false));
    }

    /// <summary>Names as a message lists them: <c>["customer", "n"]</c>.</summary>
    private static string Listed(IEnumerable<string> names) => "[" + string.Join(", ", names.Select(TlsContext.Debugged)) + "]";

    /// <summary>
    /// In a sharded database: creates a reference table, copied whole into
    /// every shard. For small tables read beside the others and seldom
    /// written: every statement finds it on its own shard, and a write to it
    /// is made on all of them at once.
    /// </summary>
    public async Task CreateReferenceTableAsync(TableDef def, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(def);
        Ok(await CallAsync(new Request.Shard(new ShardRequest.CreateTable(def.Spec, 0, false)), cancellationToken).ConfigureAwait(false));
    }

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
        if (_pool.Sharded)
        {
            lease.Release();
            return await AcrossAsync(kind, cancellationToken).ConfigureAwait(false);
        }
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
        return new Transaction(lease, kind);
    }

    /// <summary>
    /// A transaction that begins on the server with its first statement:
    /// the two travel as one request. Until then nothing has been sent, and
    /// it reads and holds nothing.
    /// </summary>
    private async Task<Transaction> BeginLaterAsync(TxnKind kind, CancellationToken cancellationToken)
    {
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        if (_pool.Sharded)
        {
            lease.Release();
            return await AcrossAsync(kind, cancellationToken).ConfigureAwait(false);
        }
        return new Transaction(lease, kind, (kind, Durations.Millis(Config.LockWait)));
    }

    /// <summary>A transaction of a sharded database, which has begun nowhere: it begins on each shard its statements come to, and on none before.</summary>
    private async Task<Transaction> AcrossAsync(TxnKind kind, CancellationToken cancellationToken)
    {
        Shards shards = await _pool.ShardsAsync(cancellationToken).ConfigureAwait(false) ?? throw new DbException(ErrorCode.Internal, "the database is no longer sharded");
        return new Transaction(new Across(_pool, shards, kind, Durations.Millis(Config.LockWait)), kind);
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
    /// <para>
    /// <paramref name="work"/> may be called more than once. It runs first
    /// beside other writers (see <see cref="BeginOptimisticAsync"/>), so that
    /// it holds nobody up while it waits for its statements' answers. If
    /// another writer's commit then proves to have changed something it
    /// read, that run is undone whole and the work is called again: once
    /// more the same way, and after that as the database's only writer,
    /// which cannot fail so. The work should therefore do nothing but talk
    /// to the database through the transaction it is given; use
    /// <see cref="ExclusiveAsync{T}"/> for work that must run exactly once.
    /// </para>
    /// <para>
    /// How many runs it gets beside the others is
    /// <see cref="Config.OptimisticRuns"/>, 2 unless set. While more than a
    /// third of this client's transactions conflict on their first run, a
    /// second such run would mostly conflict again, and a transaction that
    /// conflicts goes straight to the write lock instead; and only one
    /// transaction in eight is then run beside the others at all, which is
    /// enough to notice when the conflicts are over.
    /// </para>
    /// <para>
    /// The transaction begins on the server with its first statement, not
    /// when the work is called: the two are sent as one request. What it
    /// sees of the database is as of that statement. (For statements that
    /// need no answers from each other, <see cref="BatchAsync"/> sends the
    /// whole transaction as one.)
    /// </para>
    /// <para>
    /// On a sharded database the only writer is one shard's. A work whose run
    /// came to several shards, or that is refused when run as the only
    /// writer because it came to a second (<see cref="ErrorCode.SeveralShards"/>),
    /// is run beside the other writers again, after each conflict, until it
    /// has had 24 runs in all: the conflict of the last is thrown.
    /// </para>
    /// </remarks>
    public async Task<T> TransactionAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(work);
        // Where conflicts are the rule, a run beside the others mostly
        // conflicts: a second such run is not made, and of the first runs
        // only enough to notice when that is over.
        int? first = _pool.FirstRun();
        // Whether the work spans the shards of a sharded database: its run
        // as the only writer was refused for it. Every run after that is
        // beside the others, whatever conflicts there have been.
        bool spans = false;
        for (int run = 0; ; run++)
        {
            if (spans && run > 1)
            {
                // After the second run each waits a moment first, more each
                // time up to 10 ms, for the commits it conflicts with to be over.
                await Task.Delay(Math.Min(run, 10), cancellationToken).ConfigureAwait(false);
            }
            if (!spans && (run >= Config.OptimisticRuns || (run == 0 ? first is null : _pool.Contended)))
            {
                Transaction only = await BeginLaterAsync(TxnKind.Exclusive, cancellationToken).ConfigureAwait(false);
                try
                {
                    T made = await work(only).ConfigureAwait(false);
                    await only.CommitAsync(cancellationToken).ConfigureAwait(false);
                    return made;
                }
                // By what the transaction was told, not by what the work
                // throws, which may be an exception of its own making.
                catch when (only.CameToSeveralShards)
                {
                    spans = true;
                    continue;
                }
                finally
                {
                    await only.AbandonAsync().ConfigureAwait(false);
                }
            }
            // The last run such a work is given: its conflict is the caller's.
            bool last = spans && run >= RunsAcrossShards - 1;
            Transaction tx = await BeginLaterAsync(TxnKind.Optimistic, cancellationToken).ConfigureAwait(false);
            T value;
            try
            {
                value = await work(tx).ConfigureAwait(false);
            }
            catch
            {
                bool conflicted = tx.Conflicted;
                await tx.AbandonAsync().ConfigureAwait(false);
                if (!conflicted || last)
                {
                    throw;
                }
                if (run == 0)
                {
                    _pool.NoteFirstRun(true, 1);
                }
                // One that came to several shards cannot be their only writer.
                spans |= tx.Spans;
                continue;
            }
            try
            {
                await tx.CommitAsync(cancellationToken).ConfigureAwait(false);
                if (run == 0)
                {
                    _pool.NoteFirstRun(false, first ?? 1);
                }
                return value;
            }
            catch (DbException e) when (e.Code == ErrorCode.Conflict && !last)
            {
                if (run == 0)
                {
                    _pool.NoteFirstRun(true, 1);
                }
                spans |= tx.Spans;
            }
            finally
            {
                // A commit that was cancelled before it was sent left the
                // transaction open, and its connection out of the pool.
                await tx.AbandonAsync().ConfigureAwait(false);
            }
        }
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
    /// It becomes the writer with its first statement, which is when it
    /// begins on the server.
    /// </summary>
    public async Task<T> ExclusiveAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(work);
        Transaction tx = await BeginLaterAsync(TxnKind.Exclusive, cancellationToken).ConfigureAwait(false);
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
        // Begun already, on the server, as the database's only writer.
        Transaction tx = new(lease, TxnKind.Exclusive);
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

    /// <summary>The same for a transaction that only reads: <paramref name="work"/> sees one moment of the database, that of its first statement.</summary>
    public async Task<T> ReadAsync<T>(Func<Transaction, Task<T>> work, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(work);
        Transaction tx = await BeginLaterAsync(TxnKind.Read, cancellationToken).ConfigureAwait(false);
        try
        {
            return await work(tx).ConfigureAwait(false);
        }
        finally
        {
            await tx.AbandonAsync().ConfigureAwait(false);
        }
    }

    /// <summary>
    /// Runs the statements of <paramref name="batch"/> as one transaction, in
    /// one request: all of them take effect or none does, nothing else is
    /// written between them, and they are on disk when this returns. Gives
    /// one result for each statement, in order.
    /// </summary>
    /// <remarks>
    /// This is for a transaction whose statements need nothing from each
    /// other's answers. Where <see cref="TransactionAsync{T}"/> talks to the
    /// server once per statement and may be run again after a conflict, a
    /// batch is one round trip and runs once, as the database's only writer
    /// for the moment it takes. A statement can still be made a condition of
    /// the rest: see <see cref="Batch.Expect"/>. A batch of queries alone
    /// reads one moment of the database and holds nobody up. An empty batch
    /// sends nothing.
    /// </remarks>
    public async Task<IReadOnlyList<Rows>> BatchAsync(Batch batch, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(batch);
        int statements = batch.Count;
        if (statements == 0)
        {
            return [];
        }
        var request = new Request.Batch(batch.Items);
        Response[] answers = await SendAsync(request, conn => conn.CallBatchAsync(request, statements, cancellationToken), cancellationToken).ConfigureAwait(false);
        return answers.Select(RowsOf).ToArray();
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
    public Admin Admin => new(this);

    /// <summary>
    /// The roles of this client's database: who else may connect to it, and
    /// what they may do. For a client that connected with the database's
    /// own password or the administrator's, not as a role.
    /// </summary>
    public Roles Roles => new(this);
}

/// <summary>What a role of the database may do: one entry of <see cref="Roles.ListAsync"/>.</summary>
/// <param name="Role">The role's name.</param>
/// <param name="Table">The table the rights are on; null for the rights the role holds on every table, which every role is listed with, held or not.</param>
/// <param name="Rights">What it may do there.</param>
public sealed record RoleRights(string Role, string? Table, Rights Rights);

/// <summary>
/// The roles of a database. See <see cref="Client.Roles"/>. A role is a name
/// with a password of its own and rights on tables. A client connects as
/// one by naming it (<see cref="Config.Role"/>, <c>?role=</c> in the URL)
/// with the role's password, and each of its statements is then refused
/// unless the role holds the right for everything the statement would read
/// or change.
/// </summary>
public sealed class Roles
{
    private readonly Client _client;

    internal Roles(Client client) => _client = client;

    private async Task CallAsync(AdminRequest command, CancellationToken cancellationToken) =>
        Db.Ok(await _client.CallAsync(new Request.Admin(command), cancellationToken).ConfigureAwait(false));

    private static string Named(string name, string what) =>
        name ?? throw new ArgumentNullException(what);

    /// <summary>Makes a role, which may do nothing until it is granted rights.</summary>
    public Task CreateAsync(string name, string password, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.CreateRole(Named(name, nameof(name)), Named(password, nameof(password)), false), cancellationToken);

    /// <summary>Makes a role unless there is one of that name, which is left as it is, password and rights.</summary>
    public Task CreateIfNotExistsAsync(string name, string password, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.CreateRole(Named(name, nameof(name)), Named(password, nameof(password)), true), cancellationToken);

    /// <summary>Removes a role and its rights. Its connections are refused from their next statement on.</summary>
    public Task DropAsync(string name, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.DropRole(Named(name, nameof(name)), false), cancellationToken);

    public Task DropIfExistsAsync(string name, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.DropRole(Named(name, nameof(name)), true), cancellationToken);

    /// <summary>Changes a role's password. Connections already open stay open.</summary>
    public Task SetPasswordAsync(string name, string password, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.SetRolePassword(Named(name, nameof(name)), Named(password, nameof(password))), cancellationToken);

    /// <summary>Gives a role rights on one table.</summary>
    public Task GrantAsync(string role, Rights rights, string table, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.Grant(Named(role, nameof(role)), Named(table, nameof(table)), rights), cancellationToken);

    /// <summary>
    /// Gives a role rights on every table of the database, those made later
    /// included. <see cref="Rights.Schema"/> so given is also the right to
    /// create tables.
    /// </summary>
    public Task GrantEverywhereAsync(string role, Rights rights, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.Grant(Named(role, nameof(role)), null, rights), cancellationToken);

    /// <summary>
    /// Takes rights on one table from a role. Fails, having changed nothing,
    /// if the role holds one of them on every table: such a right is taken
    /// with <see cref="RevokeEverywhereAsync"/>.
    /// </summary>
    public Task RevokeAsync(string role, Rights rights, string table, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.Revoke(Named(role, nameof(role)), Named(table, nameof(table)), rights), cancellationToken);

    /// <summary>
    /// Takes rights from a role on every table, however they were granted.
    /// When this returns, no statement that begins runs by them.
    /// </summary>
    public Task RevokeEverywhereAsync(string role, Rights rights, CancellationToken cancellationToken = default) =>
        CallAsync(new AdminRequest.Revoke(Named(role, nameof(role)), null, rights), cancellationToken);

    /// <summary>Every role and what it may do, by role and then by table.</summary>
    public async Task<IReadOnlyList<RoleRights>> ListAsync(CancellationToken cancellationToken = default)
    {
        Response response = await _client.CallAsync(new Request.Admin(new AdminRequest.ListRoles()), cancellationToken).ConfigureAwait(false);
        if (response is not Response.Rows rows)
        {
            throw DbException.Unexpected("list roles");
        }
        var listed = new List<RoleRights>(rows.Set.Values.Count);
        foreach (object?[] row in rows.Set.Values)
        {
            if (row is not [string role, var table, object?[] names] || table is not (null or string))
            {
                throw DbException.Unexpected("list roles");
            }
            Rights rights = Rights.None;
            foreach (object? name in names)
            {
                rights |= name is string text ? Rights.Parse(text) : throw DbException.Unexpected("list roles");
            }
            listed.Add(new RoleRights(role, (string?)table, rights));
        }
        return listed;
    }
}

/// <summary>Server-wide operations. See <see cref="Client.Admin"/>.</summary>
public sealed class Admin
{
    /// <summary>The most bytes of a dump sent in one request of a restore.</summary>
    private const int RestoreChunk = 1 << 20;

    private readonly Client _client;
    private readonly Pool _pool;

    internal Admin(Client client)
    {
        _client = client;
        _pool = client.Pool;
    }

    private Task<Response> CallAsync(AdminRequest command, CancellationToken cancellationToken) =>
        _client.CallAsync(new Request.Admin(command), cancellationToken);

    private async Task<string> TextAsync(AdminRequest command, string what, CancellationToken cancellationToken) =>
        await CallAsync(command, cancellationToken).ConfigureAwait(false) is Response.Text text
            ? text.Value
            : throw DbException.Unexpected(what);

    public async Task CreateDatabaseAsync(string name, string password, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.CreateDatabase(name, password, false), cancellationToken).ConfigureAwait(false));

    public async Task CreateDatabaseIfNotExistsAsync(string name, string password, CancellationToken cancellationToken = default) =>
        Db.Ok(await CallAsync(new AdminRequest.CreateDatabase(name, password, true), cancellationToken).ConfigureAwait(false));

    /// <summary>
    /// Asks a server of a cluster to make a database split into
    /// <paramref name="shards"/> shards, a power of two from 1 to 1024: each
    /// a database of its own with this password, given to a server of the
    /// cluster when it is first asked for. A client connects to it by its
    /// name as to any database, and makes its tables with
    /// <see cref="Client.CreateShardedTableAsync"/> and
    /// <see cref="Client.CreateReferenceTableAsync"/>.
    /// </summary>
    public Task CreateShardedDatabaseAsync(string name, string password, int shards, CancellationToken cancellationToken = default) =>
        CreateShardedAsync(name, password, shards, false, cancellationToken);

    /// <summary>The same unless a database of that name exists, which is left as it is.</summary>
    public Task CreateShardedDatabaseIfNotExistsAsync(string name, string password, int shards, CancellationToken cancellationToken = default) =>
        CreateShardedAsync(name, password, shards, true, cancellationToken);

    private async Task CreateShardedAsync(string name, string password, int shards, bool ifNotExists, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(name);
        ArgumentNullException.ThrowIfNull(password);
        if (shards < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(shards), $"{shards} is not a number of shards");
        }
        Db.Ok(await CallAsync(new AdminRequest.CreateSharded(name, password, (uint)shards, ifNotExists), cancellationToken).ConfigureAwait(false));
    }

    /// <summary>
    /// Asks a server of a cluster to make database <paramref name="name"/>
    /// sharded where it is, of at least <paramref name="shards"/> shards,
    /// with nothing copied and writes refused only for moments. A database
    /// that is not sharded names each of its tables in
    /// <paramref name="tables"/> with the columns it is split by, the first
    /// of its primary key, or none for a reference table; a table that may
    /// not be what that makes it is refused by name, and nothing is changed.
    /// Of a sharded database, <paramref name="tables"/> is empty, and shards
    /// are split until there are <paramref name="shards"/>.
    /// </summary>
    public async Task ShardDatabaseAsync(string name, int shards, IEnumerable<(string Table, IEnumerable<string> Columns)> tables, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(name);
        ArgumentNullException.ThrowIfNull(tables);
        if (shards < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(shards), $"{shards} is not a number of shards");
        }
        (string, IReadOnlyList<string>)[] keys = tables.Select(t => (t.Table, (IReadOnlyList<string>)t.Columns.ToArray())).ToArray();
        Db.Ok(await CallAsync(new AdminRequest.Shard(name, (uint)shards, keys), cancellationToken).ConfigureAwait(false));
    }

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
    /// Writes a base of the named databases, or of all of them when none is
    /// named, to the server's archive: the data file as of a checkpoint,
    /// which the archived log after it brings to any later moment. The
    /// server writes one by itself where the archive has none; a newer one
    /// makes a restore shorter, and lets what is older be removed from the
    /// archive. Returns a line for each base.
    /// </summary>
    public Task<string> BaseAsync(IEnumerable<string>? databases = null, CancellationToken cancellationToken = default) =>
        TextAsync(new AdminRequest.Base(databases?.Select(d => d ?? throw new ArgumentNullException(nameof(databases))).ToArray() ?? []), "base", cancellationToken);

    /// <summary>
    /// Reads the server's archive and reports what it holds of the
    /// histories <paramref name="history"/> names: a database's name, one
    /// history's name, or "" for all of them. An error if one is not whole:
    /// a base or a log file is damaged or missing. With
    /// <paramref name="commits"/>, the report has a line for every commit:
    /// its position in the log, as <see cref="Moment.Position"/> takes it,
    /// and its time.
    /// </summary>
    public Task<string> ArchiveAsync(string history = "", bool commits = false, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(history);
        return TextAsync(new AdminRequest.Archive(history, commits), "archive", cancellationToken);
    }

    /// <summary>
    /// Makes the database <paramref name="target"/> what
    /// <paramref name="from"/> held at the moment <paramref name="to"/>, from
    /// the server's archive. <paramref name="from"/> is a database's name, or
    /// the name of one history in the archive. <paramref name="target"/> must
    /// not exist unless <paramref name="replace"/> is given; replaced, it
    /// keeps its password, and new, it takes <paramref name="password"/>. The
    /// server is as it was if this fails.
    /// </summary>
    public Task<string> RecoverAsync(string from, Moment to, string target, bool replace, string password, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(from);
        ArgumentNullException.ThrowIfNull(to);
        ArgumentNullException.ThrowIfNull(target);
        ArgumentNullException.ThrowIfNull(password);
        return TextAsync(new AdminRequest.Recover(from, to, target, replace, password), "recover", cancellationToken);
    }

    /// <summary>
    /// Holds the named database for a move to another server: once this
    /// returns it takes no write, and a dump taken from then on holds every
    /// commit it ever acknowledged. Reads go on. The hold lasts as long as
    /// the guard: released or disposed, or lost with its connection or with
    /// the server, the database takes writes again. See <see cref="MoveDatabaseAsync"/>.
    /// Needs a server built with the <c>cluster</c> feature.
    /// </summary>
    public async Task<Held> HoldAsync(string name, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(name);
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        // Closed when the guard goes, never used again by another.
        lease.Held = true;
        try
        {
            Db.Ok(await lease.Conn.CallAsync(new Request.Admin(new AdminRequest.Hold(name)), cancellationToken).ConfigureAwait(false));
        }
        catch
        {
            lease.Release();
            throw;
        }
        return new Held(lease, name);
    }

    /// <summary>
    /// Asks a server of a cluster to have the named database, restoring it
    /// from the cluster's archive if no server has it. With
    /// <paramref name="force"/>, also when another server has it: for a
    /// server that is gone for good, at the price of what it committed since
    /// its last log file reached the archive.
    /// </summary>
    public async Task AttachAsync(string name, bool force = false, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(name);
        Db.Ok(await CallAsync(new AdminRequest.Attach(name, force), cancellationToken).ConfigureAwait(false));
    }

    /// <summary>
    /// Asks a server of a cluster to let the named database go: all of it is
    /// then in the cluster's archive, and the next connection to it has it
    /// restored on whichever server is given it.
    /// </summary>
    public async Task DetachAsync(string name, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(name);
        Db.Ok(await CallAsync(new AdminRequest.Detach(name), cancellationToken).ConfigureAwait(false));
    }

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
    /// <remarks>
    /// The last bytes of the dump, and the request that ends the restore,
    /// are sent only once all of it has been read and
    /// <paramref name="cancellationToken"/> has not been cancelled: a
    /// restore cancelled or cut off before then loads nothing. (A server
    /// puts the dump in place only when asked to end the restore; one up to
    /// 0.1.8 also put a whole dump in place when its connection closed,
    /// which holding back the last bytes keeps from happening.) From then
    /// on it ends as the server answers, whatever the token says.
    /// </remarks>
    public Task RestoreAsync(ReadOnlyMemory<byte> dump, bool replace = false, CancellationToken cancellationToken = default) =>
        RestoreAsync(One(dump), replace, kept: true, cancellationToken);

    /// <summary>The same, read from <paramref name="source"/> as it comes.</summary>
    public Task RestoreAsync(Stream source, bool replace = false, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(source);
        return RestoreAsync(Pieces(source, cancellationToken), replace, kept: true, cancellationToken);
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
    public Task RestoreAsync(IAsyncEnumerable<ReadOnlyMemory<byte>> pieces, bool replace = false, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(pieces);
        return RestoreAsync(pieces, replace, kept: false, cancellationToken);
    }

    /// <summary>
    /// The restore. <paramref name="kept"/>: the memory of a piece is not
    /// used again by whoever gave it, so a piece held back need not be
    /// copied.
    /// </summary>
    private async Task RestoreAsync(IAsyncEnumerable<ReadOnlyMemory<byte>> pieces, bool replace, bool kept, CancellationToken cancellationToken)
    {
        Lease lease = await _pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            // Until the restore ends, the connection holds a half-loaded
            // dump: closed, never given to another.
            lease.Held = true;
            Conn conn = lease.Conn;
            Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreBegin(replace)), cancellationToken).ConfigureAwait(false));
            // Each chunk is sent once the next is known, so the last waits
            // for the pieces to end: until it is sent, a connection that
            // closes leaves nothing at the server.
            ReadOnlyMemory<byte>? held = null;
            await foreach (ReadOnlyMemory<byte> piece in pieces.WithCancellation(cancellationToken).ConfigureAwait(false))
            {
                for (int at = 0; at < piece.Length; at += RestoreChunk)
                {
                    if (held is { } chunk)
                    {
                        Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreChunk(chunk)), cancellationToken).ConfigureAwait(false));
                    }
                    held = piece.Slice(at, Math.Min(RestoreChunk, piece.Length - at));
                }
                if (!kept && held is { } last && piece.Length > 0)
                {
                    // The next piece may be given in the same memory.
                    held = last.ToArray();
                }
            }
            cancellationToken.ThrowIfCancellationRequested();
            try
            {
                if (held is { } end)
                {
                    Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreChunk(end)), CancellationToken.None).ConfigureAwait(false));
                }
                Db.Ok(await conn.CallAsync(new Request.Admin(new AdminRequest.RestoreEnd()), CancellationToken.None).ConfigureAwait(false));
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

    /// <summary>The pieces of a dump stopped because the dump failed: its own error is the one to give.</summary>
    private sealed class DumpStopped : Exception
    {
    }

    private static string Quoted(string name) => "\"" + name.Replace("\\", "\\\\", StringComparison.Ordinal).Replace("\"", "\\\"", StringComparison.Ordinal) + "\"";

    /// <summary>
    /// Moves a database from one server to another, with everything it
    /// holds: tables, rows, counters, roles and its password.
    /// <paramref name="source"/> and <paramref name="destination"/> are
    /// clients with each server's administrator's password. Returns the
    /// bytes copied. The source needs a server built with the <c>cluster</c> feature.
    /// </summary>
    /// <remarks>
    /// <para>
    /// The database takes no write from the moment the move begins: a write
    /// is answered <see cref="ErrorCode.Unavailable"/>, and reads go on. It is
    /// then copied as it stands, piece by piece, with no more than a few
    /// pieces held here at a time, and dropped from the source only once
    /// the destination holds all of it. So every commit acknowledged
    /// before the move is at the destination after it, and none was
    /// acknowledged during it. A move that fails, or is cut off, before the
    /// destination has been sent the end of the restore leaves the database
    /// on the source, taking writes again, and nothing at the destination.
    /// </para>
    /// <para>
    /// The outcomes that are not one of those two come after that. The
    /// connection to the source lost while it is asked to drop the
    /// database: whether it did is then not known here. The connection to
    /// the destination lost once it has been sent the end of the restore:
    /// whether the destination put the database in place is not known
    /// here. Either is a <see cref="ErrorCode.Connection"/> error that says
    /// so and what to look at, and nothing is removed. (A connection to the
    /// destination lost before then is told the same way, since from here
    /// it is not known how far the restore got.) And a move cut off once
    /// the destination has been sent that end (its process or the source
    /// killed) may leave the database on both; the source's then takes
    /// writes again and is the one to keep.
    /// </para>
    /// <para>
    /// <paramref name="cancellationToken"/> stops the move, as a failure
    /// does, until the last bytes of the dump and the end of the restore
    /// are sent to the destination. They are sent only once the source has
    /// given all of it, and only if the token has not been cancelled by
    /// then: a destination cut off before the end keeps nothing. From then
    /// on the move ends as if it had not been cancelled, since the
    /// destination may have the database: the source is asked to drop it,
    /// whatever the token says.
    /// </para>
    /// </remarks>
    public static async Task<long> MoveDatabaseAsync(Client source, Client destination, string name, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(source);
        ArgumentNullException.ThrowIfNull(destination);
        ArgumentNullException.ThrowIfNull(name);
        if ((await destination.Admin.ListDatabasesAsync(cancellationToken).ConfigureAwait(false)).Contains(name))
        {
            throw new DbException(ErrorCode.AlreadyExists, $"the destination already has a database {Quoted(name)}: nothing was moved");
        }
        Held held = await source.Admin.HoldAsync(name, cancellationToken).ConfigureAwait(false);
        long bytes;
        try
        {
            // A piece at a time between the two: the dump reads the next only
            // once the restore has taken the last, which it sends as it takes
            // the one after.
            Channel<ReadOnlyMemory<byte>> pipe = Channel.CreateBounded<ReadOnlyMemory<byte>>(new BoundedChannelOptions(1) { SingleReader = true, SingleWriter = true });
            async Task<long> Dump()
            {
                bool whole = false;
                try
                {
                    long dumped = await source.Admin.DumpAsync(
                        async (piece, token) =>
                        {
                            try
                            {
                                await pipe.Writer.WriteAsync(piece, token).ConfigureAwait(false);
                            }
                            catch (ChannelClosedException)
                            {
                                throw new DbException(ErrorCode.Io, "writing the dump: the destination stopped reading it");
                            }
                        },
                        [name],
                        cancellationToken).ConfigureAwait(false);
                    whole = true;
                    return dumped;
                }
                finally
                {
                    // The end of the stream, which the restore waits for to
                    // send its last bytes: a dump that did not end whole
                    // stops it before them instead, and the destination
                    // keeps nothing.
                    pipe.Writer.TryComplete(whole ? null : new DumpStopped());
                }
            }
            async Task Restore()
            {
                try
                {
                    // The token stops the restore up to its last bytes and
                    // its end, and no further: from them on, the destination
                    // may have put the database in place.
                    await destination.Admin.RestoreAsync(pipe.Reader.ReadAllAsync(cancellationToken), false, kept: true, cancellationToken).ConfigureAwait(false);
                }
                finally
                {
                    // When this ends early, the dump stops at its next piece
                    // instead of waiting for a reader.
                    pipe.Writer.TryComplete();
                }
            }
            Task<long> dumping = Dump();
            Task restoring = Restore();
            try
            {
                await Task.WhenAll(dumping, restoring).ConfigureAwait(false);
            }
            catch
            {
                // Each is looked at below.
            }
            // A restore that failed stopped the dump too: its reason is the
            // one, unless it stopped because the dump did.
            if (restoring.IsCanceled || (restoring.IsFaulted && restoring.Exception?.InnerException is not (DumpStopped or ChannelClosedException { InnerException: DumpStopped })))
            {
                Exception failed = restoring.Exception?.InnerException ?? new OperationCanceledException(cancellationToken);
                if (failed is not DbException e)
                {
                    throw failed;
                }
                if (e.Code == ErrorCode.Connection)
                {
                    // Lost on the way, the restore's end may have reached
                    // the destination, which then put the database in place.
                    throw new DbException(
                        e.Code,
                        $"database {Quoted(name)} was not moved: the connection to the destination was lost ({e.Message}); it takes writes again here; if the destination now has {Quoted(name)} (`database list` there), drop it there",
                        inner: e);
                }
                throw new DbException(e.Code, $"database {Quoted(name)} was not moved: the destination did not take it: {e.Message}", e.Constraint, e.Table, e);
            }
            if (dumping.IsFaulted || dumping.IsCanceled)
            {
                // The restore stopped before the last bytes of the dump, so
                // the destination keeps nothing.
                Exception failed = dumping.Exception?.InnerException ?? new OperationCanceledException(cancellationToken);
                if (failed is not DbException e)
                {
                    throw failed;
                }
                throw new DbException(e.Code, $"database {Quoted(name)} was not moved: the source did not give it whole: {e.Message}", e.Constraint, e.Table, e);
            }
            bytes = dumping.Result;
        }
        catch
        {
            held.Release();
            throw;
        }
        try
        {
            // The copy is whole. Cancelled here, the move would leave a copy
            // at the destination and the source taking writes again, or drop
            // the source and say it did not: it is not cancelled from here on.
            await held.DropDatabaseAsync(CancellationToken.None).ConfigureAwait(false);
            return bytes;
        }
        catch (DbException e) when (e.Code == ErrorCode.Connection)
        {
            throw new DbException(
                ErrorCode.Connection,
                $"database {Quoted(name)} was copied to the destination, and the connection to the source was lost as it was asked to drop it: {e.Message}. Look at the source (`database list`). If it no longer has {Quoted(name)}, the move is done. If it has, it takes writes again and is the one to keep: drop the copy at the destination",
                inner: e);
        }
        catch (DbException e)
        {
            // The source refused, and keeps the database: the copy goes.
            string copy;
            try
            {
                await destination.Admin.DropDatabaseAsync(name, CancellationToken.None).ConfigureAwait(false);
                copy = "the copy at the destination was removed";
            }
            catch (DbException cleaning)
            {
                copy = $"the copy at the destination could not be removed ({cleaning.Message}): drop it there";
            }
            throw new DbException(e.Code, $"database {Quoted(name)} was not moved: the source would not drop it ({e.Message}); it takes writes again, and {copy}", e.Constraint, e.Table, e);
        }
    }
}

/// <summary>
/// A database held for a move: see <see cref="Admin.HoldAsync"/>. Released
/// or disposed, its connection is closed, and the database takes writes again.
/// </summary>
public sealed class Held : IAsyncDisposable, IDisposable
{
    private Lease? _lease;

    internal Held(Lease lease, string name)
    {
        _lease = lease;
        Name = name;
    }

    public string Name { get; }

    /// <summary>
    /// Drops the held database, on the connection that holds it. If the hold
    /// was lost meanwhile (the server restarted, the connection broke), so
    /// was the connection, and nothing is dropped: a database that took
    /// writes since it was copied is never removed by this. The hold ends
    /// either way.
    /// </summary>
    public async Task DropDatabaseAsync(CancellationToken cancellationToken = default)
    {
        Lease lease = Interlocked.Exchange(ref _lease, null) ?? throw new DbException(ErrorCode.InvalidRequest, $"the hold on \"{Name}\" has already ended");
        try
        {
            Db.Ok(await lease.Conn.CallAsync(new Request.Admin(new AdminRequest.DropDatabase(Name, false)), cancellationToken).ConfigureAwait(false));
        }
        finally
        {
            lease.Release();
        }
    }

    /// <summary>Lets go of the database, which takes writes again: its connection is closed.</summary>
    public void Release() => Interlocked.Exchange(ref _lease, null)?.Release();

    /// <summary>The same as <see cref="Release"/>.</summary>
    public void Dispose() => Release();

    /// <summary>The same as <see cref="Release"/>.</summary>
    public ValueTask DisposeAsync()
    {
        Release();
        return ValueTask.CompletedTask;
    }
}
