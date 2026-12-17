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
    /// <summary>One connection: the greeting is answered as a server answers it, and every other request as the test says.</summary>
    private sealed class Scripted : ITransport
    {
        private readonly Func<Request, Task<byte[]>> _answer;
        private readonly List<string> _asked = [];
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
            }
            return _answer(request);
        }

        public void Close() => Volatile.Write(ref _closed, 1);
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
            var transport = new Scripted(answer, serial);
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
            // The work returns, and the token is cancelled before the
            // commit has its turn on the connection.
            Task<int> Work(Transaction tx)
            {
                cancel.Cancel();
                return Task.FromResult(1);
            }
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => exclusive ? db.ExclusiveAsync(Work, cancel.Token) : db.TransactionAsync(Work, cancel.Token));
            Assert.Equal(["Begin", "Rollback"], opened.Single().Asked);
            // The one connection is back in the pool, and takes the next request.
            await db.PingAsync().WaitAsync(TimeSpan.FromSeconds(10));
            Assert.Equal(["Begin", "Rollback", "Ping"], opened.Single().Asked);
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
}
