using System.Collections.Generic;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client;

/// <summary>
/// A transaction of a sharded database: begun on each shard a statement of
/// it comes to, with the one clock, and ended on all of them at once.
/// </summary>
/// <remarks>
/// A statement inside it names its shard, or reads tables every shard holds
/// whole. A transaction that stays on one shard is that shard's, and commits
/// there as on any database. One that came to several commits through the
/// database's order: each shard seals its part (ends it without committing,
/// keeping its requests), and a server that answers for the database has
/// every shard run its part again at one place in the order, where each
/// request must answer as it did.
/// </remarks>
internal sealed class Across
{
    /// <summary>The connections to the database itself.</summary>
    private readonly Pool _whole;
    private readonly Shards _shards;
    private readonly TxnKind _kind;
    private readonly ulong _lockWaitMs;

    /// <summary>What <c>now()</c> reads in it, once it has begun somewhere.</summary>
    private long? _time;

    /// <summary>The shards it has begun on, each with the connection it holds, in the order it came to them.</summary>
    private readonly List<(uint Shard, Lease Lease)> _open = [];

    /// <summary>The savepoints that stand, the oldest first: a shard it comes to later is given them before anything else.</summary>
    private readonly List<string> _savepoints = [];

    /// <summary>It was refused a second shard, as its first shard's only writer: it can only be ended, and nothing of it takes effect.</summary>
    private bool _refused;

    /// <summary>A statement of it failed: only a rollback is left.</summary>
    private bool _failed;

    public Across(Pool whole, Shards shards, TxnKind kind, ulong lockWaitMs)
    {
        _whole = whole;
        _shards = shards;
        _kind = kind;
        _lockWaitMs = lockWaitMs;
    }

    /// <summary>Whether it has begun on more than one shard.</summary>
    public bool Spans => _open.Count > 1;

    private static DbException FailedBefore() =>
        new(ErrorCode.TransactionAborted, "an earlier statement failed: the transaction can only be rolled back");

    private static DbException Unexpected(string what) => new(ErrorCode.Internal, $"a shard gave an unexpected answer to {what}");

    /// <summary>The shard a request of the transaction is for.</summary>
    private uint ShardFor(Request request)
    {
        if (request is Request.Schema)
        {
            throw new DbException(ErrorCode.InvalidRequest, "the tables of a sharded database are changed outside a transaction");
        }
        Route route = _shards.Map.RouteOf(request, []);
        if (ReferenceEquals(route, Route.Any))
        {
            // What any shard answers alike, a shard it is on already does.
            return _open.Count > 0 ? _open[0].Shard : _shards.ShardFor(request) ?? 0;
        }
        return route.One ?? throw new DbException(
            ErrorCode.InvalidRequest,
            "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: "
            + "this one is for several shards, or for all of them. Send it on its own, or in a batch");
    }

    /// <summary>The transaction's connection to a shard, begun there if it has not been.</summary>
    private async Task<Conn> OnAsync(uint shard, CancellationToken cancellationToken)
    {
        foreach ((uint open, Lease held) in _open)
        {
            if (open == shard)
            {
                return held.Conn;
            }
        }
        if (_kind == TxnKind.Exclusive && _open.Count > 0)
        {
            _refused = true;
            throw new DbException(
                ErrorCode.SeveralShards,
                "a transaction that is its shard's only writer is on one shard: this one has come to a second. "
                + "Run it with `TransactionAsync`, which runs beside other writers and may span shards");
        }
        Pool pool = _shards.PoolOf(_whole, shard);
        Lease lease = await pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            try
            {
                await BeginAsync(lease, cancellationToken).ConfigureAwait(false);
            }
            catch (DbException e) when (e.Code == ErrorCode.Connection)
            {
                // The shard's server closed the connection: the shard was let
                // go there, as a move does, and the connections kept to it
                // are no good. Nothing of the transaction was on it; it is
                // begun again on a new connection, which finds the shard
                // where it is now.
                lease.Release();
                pool.Clear();
                lease = await pool.AcquireAsync(cancellationToken).ConfigureAwait(false);
                await BeginAsync(lease, cancellationToken).ConfigureAwait(false);
            }
            foreach (string name in _savepoints)
            {
                Db.Ok(await lease.Conn.CallAsync(new Request.Savepoint(name), cancellationToken).ConfigureAwait(false));
            }
        }
        catch
        {
            // Still held, the connection is closed, and the shard ends what it began.
            lease.Release();
            throw;
        }
        _open.Add((shard, lease));
        return lease.Conn;
    }

    /// <summary>Begins the transaction on a shard's connection.</summary>
    private async Task BeginAsync(Lease lease, CancellationToken cancellationToken)
    {
        if (_kind == TxnKind.Optimistic)
        {
            _time = await lease.Conn.CallAsync(new Request.Shard(new ShardRequest.Begin(_time)), cancellationToken).ConfigureAwait(false) is Response.Time time
                ? time.Micros
                : throw Unexpected("the beginning of a transaction");
        }
        else if (await lease.Conn.CallAsync(new Request.Begin(_kind, _lockWaitMs), cancellationToken).ConfigureAwait(false) is not Response.Ok)
        {
            throw Unexpected("the beginning of a transaction");
        }
        lease.Held = true;
    }

    /// <summary>A savepoint made, gone back to or let go of: on every shard the transaction has begun on.</summary>
    private async Task<Response> SavepointAsync(Request request, string name, CancellationToken cancellationToken)
    {
        if (request is Request.Savepoint)
        {
            _savepoints.Add(name);
        }
        else
        {
            int at = _savepoints.LastIndexOf(name);
            if (at < 0)
            {
                throw new DbException(ErrorCode.NotFound, $"no savepoint {TlsContext.Debugged(name)}");
            }
            int from = request is Request.RollbackTo ? at + 1 : at;
            _savepoints.RemoveRange(from, _savepoints.Count - from);
        }
        foreach ((_, Lease lease) in _open)
        {
            Db.Ok(await lease.Conn.CallAsync(request, cancellationToken).ConfigureAwait(false));
        }
        return new Response.Ok();
    }

    public async Task<Response> CallAsync(Request request, CancellationToken cancellationToken)
    {
        // After a statement that failed, only a rollback is left, to the
        // transaction's beginning or to a savepoint: as on one database,
        // where the server holds to it. Here a statement can fail before any
        // shard is sent it, and no shard knows.
        if (_failed && request is not Request.RollbackTo)
        {
            throw FailedBefore();
        }
        string? savepoint = request switch
        {
            Request.Savepoint s => s.Name,
            Request.RollbackTo r => r.Name,
            Request.Release r => r.Name,
            _ => null,
        };
        if (savepoint is not null)
        {
            Response answer = await SavepointAsync(request, savepoint, cancellationToken).ConfigureAwait(false);
            // Every savepoint that stands was made before anything failed:
            // back at one, nothing has.
            if (request is Request.RollbackTo)
            {
                _failed = false;
            }
            return answer;
        }
        try
        {
            return await StatementAsync(request, cancellationToken).ConfigureAwait(false);
        }
        catch
        {
            // One that only reads has nothing to commit, and goes on.
            _failed |= _kind != TxnKind.Read;
            throw;
        }
    }

    private async Task<Response> StatementAsync(Request request, CancellationToken cancellationToken)
    {
        Conn conn = await OnAsync(ShardFor(request), cancellationToken).ConfigureAwait(false);
        try
        {
            return await conn.CallAsync(request, cancellationToken).ConfigureAwait(false);
        }
        catch (DbException e) when (e.Code == ErrorCode.WrongShard)
        {
            // The shards changed under it: nothing was run, and the
            // transaction can be run again by the map as it is now.
            await _shards.ReadAgainAsync(_whole, cancellationToken).ConfigureAwait(false);
            throw new DbException(ErrorCode.Conflict, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again");
        }
    }

    /// <summary>Ends a shard's part with a commit or a rollback, and gives its connection back.</summary>
    private static async Task EndAsync(Lease lease, Request request, CancellationToken cancellationToken)
    {
        try
        {
            Db.Ok(await lease.Conn.CallAsync(request, cancellationToken).ConfigureAwait(false));
        }
        finally
        {
            // Whatever the answer, the shard has ended it.
            lease.Held = false;
            lease.Release();
        }
    }

    /// <summary>Commits the transaction, or rolls it back, on every shard it has begun on.</summary>
    public async Task FinishAsync(bool commit, CancellationToken cancellationToken)
    {
        bool failedBefore = commit && _failed && !_refused;
        bool refused = commit && _refused;
        // Refused a second shard, what it did on the first is undone: also
        // for whoever goes on to commit regardless.
        commit = commit && !_refused && !_failed;
        List<(uint Shard, Lease Lease)> open = [.. _open];
        _open.Clear();
        if (!commit || open.Count < 2 || _kind != TxnKind.Optimistic)
        {
            DbException? outcome = null;
            foreach ((_, Lease lease) in open)
            {
                try
                {
                    await EndAsync(lease, commit ? new Request.Commit() : new Request.Rollback(), cancellationToken).ConfigureAwait(false);
                }
                catch (DbException e)
                {
                    outcome ??= e;
                }
            }
            if (refused)
            {
                throw new DbException(ErrorCode.TransactionAborted, "the transaction was refused a second shard: nothing of it took effect");
            }
            if (failedBefore)
            {
                throw FailedBefore();
            }
            if (outcome is not null)
            {
                throw outcome;
            }
            return;
        }
        // On several shards: each seals its part, and the database commits
        // them at one place in its order, or none of them.
        List<(uint Shard, byte[] Ticket)> parts = [];
        DbException? sealing = null;
        foreach ((uint shard, Lease lease) in open)
        {
            if (sealing is null)
            {
                try
                {
                    byte[] ticket = await lease.Conn.CallAsync(new Request.Shard(new ShardRequest.Seal()), cancellationToken).ConfigureAwait(false) is Response.Chunk chunk
                        ? chunk.Bytes
                        : throw Unexpected("the sealing of a transaction");
                    lease.Held = false;
                    lease.Release();
                    parts.Add((shard, ticket));
                    continue;
                }
                catch (DbException e)
                {
                    sealing = e;
                }
            }
            try
            {
                await EndAsync(lease, new Request.Rollback(), cancellationToken).ConfigureAwait(false);
            }
            catch (DbException)
            {
                // The connection is closed, which ends it there too.
            }
        }
        if (sealing is not null)
        {
            throw sealing;
        }
        Db.Ok(await _whole.WithAsync(conn => conn.CallAsync(new Request.Shard(new ShardRequest.Commit(parts)), cancellationToken), cancellationToken).ConfigureAwait(false));
    }
}
