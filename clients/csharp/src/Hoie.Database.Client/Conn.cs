// Where the server is, one connection to it, and the pool that shares a few.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Net.Security;
using System.Net.Sockets;
using System.Security.Authentication;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client;

/// <summary>
/// How a client that connects over TLS knows the server. A client that
/// asks for TLS always verifies whom it reached: there is no setting that
/// encrypts without verifying, and none that falls back to an open
/// connection, since either would let whoever sits between the two hosts
/// read the password.
/// </summary>
/// <param name="Ca">
/// A file of PEM certificates: the authorities whose word is taken for the
/// server's certificate, and no other. Without it, the authorities the
/// system trusts.
/// </param>
/// <param name="Name">
/// The name the certificate must be for. Without it, the host the client
/// connects to; set when that is not a name the certificate carries (an
/// address, or a name that only resolves inside a container network).
/// </param>
public sealed record Tls(string? Ca = null, string? Name = null);

/// <summary>Where the server is and how to talk to it.</summary>
public sealed record Config
{
    public const int DefaultPort = 5454;

    public Config(string host, int port = DefaultPort, string database = "", string password = "")
    {
        Host = host ?? throw new ArgumentNullException(nameof(host));
        Port = port;
        Database = database ?? throw new ArgumentNullException(nameof(database));
        Password = password ?? throw new ArgumentNullException(nameof(password));
    }

    public string Host { get; init; }

    public int Port { get; init; }

    /// <summary>
    /// Whether connections are encrypted, and how the server is then known
    /// to be the server. Without it everything is sent in the clear, the
    /// password included, which is right only on a network nobody else can
    /// listen on. A server may refuse such a connection (its DATABASE_TLS).
    /// </summary>
    public Tls? Tls { get; init; }

    /// <summary>Empty for a connection that only administers the server.</summary>
    public string Database { get; init; }

    /// <summary>
    /// The role of the database to connect as, if any: <see cref="Password"/>
    /// is then the role's, and the client may do what the role was granted
    /// and nothing else. Without it the client connects with the database's
    /// own password, which may do anything in it.
    /// </summary>
    public string? Role { get; init; }

    public string Password { get; init; }

    /// <summary>Connections kept at most. A transaction or a held lock occupies one until it ends.</summary>
    public int PoolSize { get; init; } = 8;

    public TimeSpan ConnectTimeout { get; init; } = TimeSpan.FromSeconds(10);

    /// <summary>How long the server may spend on one statement. Zero for no limit beyond the server's own.</summary>
    public TimeSpan StatementTimeout { get; init; } = TimeSpan.FromSeconds(60);

    /// <summary>How long a write waits for the database's write lock before it fails with <see cref="ErrorCode.LockTimeout"/>.</summary>
    public TimeSpan LockWait { get; init; } = TimeSpan.FromSeconds(30);

    /// <summary>Sent to the server in the greeting.</summary>
    public string Name { get; init; } = "";

    /// <summary>What stands between a database's name and a role's in the greeting: <c>shop/reader</c>.</summary>
    private const string RoleSeparator = "/";

    /// <summary>What the greeting names: the database, and the role after it if the connection is a role's.</summary>
    internal string GreetingDatabase => Role is null ? Database : Database + RoleSeparator + Role;

    private static DbException Bad(string why) => new(ErrorCode.InvalidRequest, $"invalid database URL: {why}");

    private static readonly Regex BadEscape = new("%(?![0-9a-fA-F]{2})", RegexOptions.CultureInvariant);
    private static readonly Regex PortText = new(@"^[0-9]{1,5}$", RegexOptions.CultureInvariant);
    private static readonly Regex PoolText = new(@"^[0-9]+$", RegexOptions.CultureInvariant);
    private static readonly Regex SecondsText = new(@"^[+]?([0-9]+\.?[0-9]*|\.[0-9]+)([eE][+-]?[0-9]+)?$", RegexOptions.CultureInvariant);

    private static string Decode(string text)
    {
        if (BadEscape.IsMatch(text))
        {
            throw Bad("a bad % escape");
        }
        var bytes = new List<byte>(text.Length);
        try
        {
            int run = 0;
            for (int i = 0; i <= text.Length; i++)
            {
                if (i < text.Length && text[i] != '%')
                {
                    continue;
                }
                bytes.AddRange(Values.Utf8.GetBytes(text[run..i]));
                if (i < text.Length)
                {
                    bytes.Add(byte.Parse(text.AsSpan(i + 1, 2), NumberStyles.HexNumber, CultureInfo.InvariantCulture));
                    i += 2;
                }
                run = i + 1;
            }
            return Values.Utf8.GetString(bytes.ToArray());
        }
        catch (Exception e) when (e is System.Text.EncoderFallbackException or System.Text.DecoderFallbackException)
        {
            throw Bad("not UTF-8");
        }
    }

    /// <summary>
    /// Reads <c>database://&lt;database&gt;:&lt;password&gt;@&lt;host&gt;[:&lt;port&gt;][/&lt;database&gt;]</c>
    /// with optional <c>?pool=8&amp;connect_timeout=10&amp;statement_timeout=60&amp;lock_wait=30&amp;name=app</c>
    /// (times in seconds), and <c>&amp;role=reader</c> to connect as a role of the
    /// database, with the role's password in the password's place.
    /// <c>&amp;tls=on</c> encrypts the connection and verifies the server
    /// against the authorities the system trusts; <c>&amp;tls_ca=&lt;file&gt;</c>
    /// against the authorities in that file instead; <c>&amp;tls_name=&lt;name&gt;</c>
    /// names what the certificate must be for, where that is not the host.
    /// Each of the last two turns TLS on by itself, and <c>&amp;tls=off</c> is
    /// the default: see <see cref="Tls"/>. The database may be named before
    /// the password or as the path; an administrator's URL names none
    /// (<c>database://&lt;password&gt;@&lt;host&gt;</c>), and so can name no role.
    /// Percent-encoding is decoded in the database, the password and the
    /// settings. A malformed URL is a <see cref="DbException"/> with
    /// <see cref="ErrorCode.InvalidRequest"/>.
    /// </summary>
    public static Config FromUrl(string url)
    {
        ArgumentNullException.ThrowIfNull(url);
        const string prefix = "database://";
        if (!url.StartsWith(prefix, StringComparison.Ordinal))
        {
            throw Bad("it must start with database://");
        }
        string whole = url[prefix.Length..];
        int mark = whole.IndexOf('?', StringComparison.Ordinal);
        string rest = mark < 0 ? whole : whole[..mark];
        string query = mark < 0 ? "" : whole[(mark + 1)..];
        int at = rest.LastIndexOf('@');
        if (at < 0)
        {
            throw Bad("no password before the host");
        }
        string userinfo = rest[..at];
        string address = rest[(at + 1)..];
        int colon = userinfo.IndexOf(':', StringComparison.Ordinal);
        string user = colon < 0 ? "" : userinfo[..colon];
        string password = colon < 0 ? userinfo : userinfo[(colon + 1)..];
        int slash = address.IndexOf('/', StringComparison.Ordinal);
        string hostport = slash < 0 ? address : address[..slash];
        string path = slash < 0 ? "" : address[(slash + 1)..];
        int portAt = hostport.LastIndexOf(':');
        string host = hostport;
        int port = DefaultPort;
        if (portAt >= 0)
        {
            host = hostport[..portAt];
            string text = hostport[(portAt + 1)..];
            if (!PortText.IsMatch(text) || int.Parse(text, CultureInfo.InvariantCulture) > 65535)
            {
                throw Bad("the port is not a number");
            }
            port = int.Parse(text, CultureInfo.InvariantCulture);
        }
        if (host.Length == 0)
        {
            throw Bad("no host");
        }
        var config = new Config(host, port, Decode(path.Length == 0 ? user : path), Decode(password));
        bool? on = null;
        string? ca = null;
        string? name = null;
        foreach (string pair in query.Split('&'))
        {
            if (pair.Length == 0)
            {
                continue;
            }
            int eq = pair.IndexOf('=', StringComparison.Ordinal);
            if (eq < 0)
            {
                throw Bad("a setting without a value");
            }
            string key = pair[..eq];
            string value = Decode(pair[(eq + 1)..]);
            TimeSpan Seconds()
            {
                string trimmed = value.Trim();
                double s = SecondsText.IsMatch(trimmed) ? double.Parse(trimmed, NumberStyles.Float, CultureInfo.InvariantCulture) : double.NaN;
                if (!(s >= 0 && s < 18_446_744_073_709_551_616.0))
                {
                    throw Bad("a time that is not a number of seconds");
                }
                return Durations.FromSeconds(s);
            }
            switch (key)
            {
                case "pool":
                    if (!PoolText.IsMatch(value) || !int.TryParse(value, NumberStyles.None, CultureInfo.InvariantCulture, out int pool) || pool == 0)
                    {
                        throw Bad("pool must be a positive number");
                    }
                    config = config with { PoolSize = pool };
                    break;
                case "connect_timeout":
                    config = config with { ConnectTimeout = Seconds() };
                    break;
                case "statement_timeout":
                    config = config with { StatementTimeout = Seconds() };
                    break;
                case "lock_wait":
                    config = config with { LockWait = Seconds() };
                    break;
                case "name":
                    config = config with { Name = value };
                    break;
                case "tls":
                    if (value is not ("on" or "off"))
                    {
                        throw Bad("tls must be on or off");
                    }
                    on = value == "on";
                    break;
                case "tls_ca":
                    if (value.Length == 0)
                    {
                        throw Bad("tls_ca must be a path");
                    }
                    ca = value;
                    break;
                case "tls_name":
                    if (value.Length == 0)
                    {
                        throw Bad("tls_name must be a name");
                    }
                    name = value;
                    break;
                case "role":
                    if (value.Length == 0 || config.Database.Length == 0)
                    {
                        throw Bad("role must be the name of a role, of a database the URL names");
                    }
                    config = config with { Role = value };
                    break;
                default:
                    throw Bad("an unknown setting");
            }
        }
        // A setting that says how to verify the server is not one to drop
        // quietly: with tls=off beside it, the URL contradicts itself.
        bool verifies = ca is not null || name is not null;
        if (on == false && verifies)
        {
            throw Bad("tls=off beside a setting that only TLS uses");
        }
        if (on == true || verifies)
        {
            config = config with { Tls = new Tls(ca, name) };
        }
        return config;
    }
}

/// <summary>Spans of time as this client counts them: saturating rather than overflowing.</summary>
internal static class Durations
{
    public static TimeSpan FromSeconds(double seconds)
    {
        double ticks = seconds * TimeSpan.TicksPerSecond;
        return ticks >= TimeSpan.MaxValue.Ticks ? TimeSpan.MaxValue : TimeSpan.FromTicks((long)ticks);
    }

    public static TimeSpan Add(TimeSpan a, TimeSpan b) => a.Ticks > TimeSpan.MaxValue.Ticks - b.Ticks ? TimeSpan.MaxValue : a + b;

    /// <summary>Whole milliseconds, rounded down.</summary>
    public static ulong Millis(TimeSpan span) => (ulong)(span.Ticks / TimeSpan.TicksPerMillisecond);
}

/// <summary>A moment by the monotonic clock, after which a wait gives up.</summary>
internal readonly struct Deadline
{
    private readonly long _at;

    private Deadline(long at) => _at = at;

    public static Deadline After(TimeSpan span)
    {
        long now = Environment.TickCount64;
        long millis = (long)Math.Min(span.TotalMilliseconds, long.MaxValue / 2);
        return new Deadline(now + Math.Max(0, millis));
    }

    public long LeftMillis => _at - Environment.TickCount64;

    /// <summary>
    /// Cancels <paramref name="source"/> when the deadline passes. A timer
    /// waits at most about 49 days at once, so a longer wait is taken in
    /// pieces, each one set again when the last ends.
    /// </summary>
    public IDisposable Arm(CancellationTokenSource source)
    {
        var watch = new Watch(this, source);
        watch.Set();
        return watch;
    }

    private sealed class Watch : IDisposable
    {
        private const long LongestTimer = 0xFFFF_FFFE;
        private readonly Deadline _deadline;
        private readonly CancellationTokenSource _source;
        private readonly Timer _timer;

        public Watch(Deadline deadline, CancellationTokenSource source)
        {
            _deadline = deadline;
            _source = source;
            _timer = new Timer(_ => Set());
        }

        public void Set()
        {
            long left = _deadline.LeftMillis;
            if (left <= 0)
            {
                try
                {
                    _source.Cancel();
                }
                catch (ObjectDisposedException)
                {
                    // The wait ended first.
                }
                return;
            }
            try
            {
                _timer.Change(Math.Min(left, LongestTimer), Timeout.Infinite);
            }
            catch (ObjectDisposedException)
            {
                // The wait ended first.
            }
        }

        public void Dispose() => _timer.Dispose();
    }
}

/// <summary>
/// A connection to the database that is not a socket to a server: the
/// database held in this process, as the package Hoie.Database gives it.
/// A request goes in as the bytes a client writes to a socket, its length
/// (four bytes, little-endian) then the frame, and the answer comes back
/// as the bytes a server writes back: one frame or several, each after
/// its length.
/// </summary>
public interface ITransport
{
    /// <summary>
    /// Answers one request, in and out as above; the transport may keep
    /// <paramref name="frame"/>. An <see cref="IOException"/> is the
    /// connection's end, as a socket's error is.
    /// </summary>
    Task<byte[]> CallAsync(ReadOnlyMemory<byte> frame);

    /// <summary>
    /// Begins a serial transaction on the connection (see
    /// the client's <c>SerialAsync</c>), waiting up to
    /// <paramref name="lockWait"/> for the write lock, and answers as
    /// <see cref="CallAsync"/> does: the frame of an ok, or of the error
    /// that stopped it. Null if the database behind the connection has no
    /// serial transactions, as by default.
    /// </summary>
    Task<byte[]>? BeginSerialAsync(TimeSpan lockWait) => null;

    /// <summary>
    /// Ends the connection: its transaction is rolled back and its named
    /// locks are let go of, as a server does when a socket closes.
    /// </summary>
    void Close();
}

/// <summary>Opens an <see cref="ITransport"/> for each connection a client makes, in place of a socket to a server.</summary>
public delegate Task<ITransport> Connector(CancellationToken cancellationToken);

/// <summary>An <see cref="ITransport"/> as the stream a connection writes and reads: each frame written is answered before the next is taken.</summary>
internal sealed class Answered : Stream
{
    private readonly ITransport _transport;
    private Task<byte[]>? _pending;
    private byte[] _answer = [];
    private int _read;
    private int _closed;

    public Answered(ITransport transport) => _transport = transport;

    public override bool CanRead => true;

    public override bool CanSeek => false;

    public override bool CanWrite => true;

    public override long Length => throw new NotSupportedException();

    public override long Position
    {
        get => throw new NotSupportedException();
        set => throw new NotSupportedException();
    }

    public override ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken cancellationToken = default)
    {
        ObjectDisposedException.ThrowIf(_closed != 0, this);
        _pending = _transport.CallAsync(buffer.ToArray());
        return ValueTask.CompletedTask;
    }

    /// <summary>
    /// Begins a serial transaction, whose answer is then read as a
    /// request's: false, having asked nothing, if the transport has none.
    /// </summary>
    public bool BeginSerial(TimeSpan lockWait)
    {
        ObjectDisposedException.ThrowIf(_closed != 0, this);
        Task<byte[]>? pending = _transport.BeginSerialAsync(lockWait);
        if (pending is null)
        {
            return false;
        }
        _pending = pending;
        return true;
    }

    public override async ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default)
    {
        while (_read == _answer.Length)
        {
            ObjectDisposedException.ThrowIf(_closed != 0, this);
            Task<byte[]> pending = _pending ?? throw new IOException("nothing was asked");
            _answer = await pending.WaitAsync(cancellationToken).ConfigureAwait(false);
            _pending = null;
            _read = 0;
            if (_answer.Length == 0)
            {
                return 0;
            }
        }
        int n = Math.Min(buffer.Length, _answer.Length - _read);
        _answer.AsMemory(_read, n).CopyTo(buffer);
        _read += n;
        return n;
    }

    protected override void Dispose(bool disposing)
    {
        if (Interlocked.Exchange(ref _closed, 1) == 0)
        {
            _transport.Close();
        }
        base.Dispose(disposing);
    }

    public override int Read(byte[] buffer, int offset, int count) => throw new NotSupportedException();

    public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();

    public override void Flush()
    {
    }

    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();

    public override void SetLength(long value) => throw new NotSupportedException();
}

/// <summary>
/// What a client's connections are verified against when it asks for
/// TLS: made once for the client, so the authorities are read once. The
/// server speaks TLS 1.3 and nothing older.
/// </summary>
internal sealed class TlsContext
{
    private readonly X509ChainPolicy? _policy;

    public TlsContext(Tls how)
    {
        How = how;
        if (how.Ca is null)
        {
            return;
        }
        var authorities = new X509Certificate2Collection();
        try
        {
            authorities.ImportFromPemFile(how.Ca);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or CryptographicException)
        {
            throw Invalid(e.Message);
        }
        // A file without a certificate would trust no authority at all, and
        // every handshake would then fail without a word about the file.
        if (authorities.Count == 0)
        {
            throw Invalid($"{how.Ca} holds no certificate");
        }
        // Authorities given here replace the ones the system trusts.
        _policy = new X509ChainPolicy
        {
            TrustMode = X509ChainTrustMode.CustomRootTrust,
            RevocationMode = X509RevocationMode.NoCheck,
        };
        _policy.CustomTrustStore.AddRange(authorities);
    }

    public Tls How { get; }

    private static DbException Invalid(string what) => new(ErrorCode.Connection, $"TLS cannot be set up: {what}");

    public SslClientAuthenticationOptions Options(string name) => new()
    {
        TargetHost = name,
        EnabledSslProtocols = SslProtocols.Tls13,
        CertificateChainPolicy = _policy?.Clone(),
        CertificateRevocationCheckMode = _policy is null ? X509RevocationMode.Online : X509RevocationMode.NoCheck,
    };
}

/// <summary>One connection: a socket, or an <see cref="ITransport"/>, that carries one request at a time.</summary>
internal sealed class Conn
{
    /// <summary>A server gone silent is given up on after this, when statements have no limit.</summary>
    private static readonly TimeSpan NoLimitPatience = TimeSpan.FromDays(1);

    private readonly Stream _stream;
    private readonly ulong _statementTimeoutMs;
    /// <summary>The server enforces the statement's deadline; this outer limit only catches a server gone silent.</summary>
    private readonly TimeSpan _patience;
    private DbException? _failure;

    private Conn(Stream stream, Config config)
    {
        _stream = stream;
        _statementTimeoutMs = Durations.Millis(config.StatementTimeout);
        _patience = config.StatementTimeout == TimeSpan.Zero
            ? NoLimitPatience
            : Durations.Add(Durations.Add(config.StatementTimeout, config.LockWait), TimeSpan.FromSeconds(10));
    }

    /// <summary>
    /// Set while the stream cannot be trusted to be between two requests:
    /// after an I/O error, a timeout, or a caller that went away before the
    /// answer was read.
    /// </summary>
    public bool Broken { get; private set; }

    /// <summary>
    /// Set when the server answered Unavailable: the database this
    /// connection was opened on was dropped, replaced or moved to another
    /// server, or takes no requests for now. The connection is not kept for
    /// another request: the next one opens its own, which finds the
    /// database where it now is.
    /// </summary>
    public bool Gone { get; set; }

    public long LastUsed { get; set; } = Environment.TickCount64;

    private static string Unbracketed(string host) => host.StartsWith('[') && host.EndsWith(']') ? host[1..^1] : host;

    /// <summary><paramref name="context"/> is what TLS was set up with, for a caller that opens more than one connection.</summary>
    public static async Task<Conn> OpenAsync(Config config, TlsContext? context, CancellationToken cancellationToken)
    {
        string where = $"{config.Host}:{config.Port}";
        if (config.Tls is not null)
        {
            context ??= new TlsContext(config.Tls);
        }
        Deadline deadline = Deadline.After(config.ConnectTimeout);
        var socket = new Socket(SocketType.Stream, ProtocolType.Tcp);
        Stream? stream = null;
        try
        {
            using (var timed = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken))
            using (deadline.Arm(timed))
            {
                try
                {
                    await socket.ConnectAsync(Unbracketed(config.Host), config.Port, timed.Token).ConfigureAwait(false);
                }
                catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
                {
                    throw new DbException(ErrorCode.Connection, $"timed out connecting to the database at {where}");
                }
                catch (SocketException e)
                {
                    throw new DbException(ErrorCode.Connection, $"cannot reach the database at {where}: {e.Message}", inner: e);
                }
            }
            // Requests are small and each waits for its answer: never delay
            // one to batch it with the next.
            socket.NoDelay = true;
            stream = new NetworkStream(socket, ownsSocket: true);
            // Nothing is sent before the server is known to be the server: the
            // greeting carries the password.
            if (context is not null)
            {
                stream = await SecureAsync(stream, config, context, deadline, cancellationToken).ConfigureAwait(false);
            }
        }
        catch
        {
            if (stream is not null)
            {
                await stream.DisposeAsync().ConfigureAwait(false);
            }
            socket.Dispose();
            throw;
        }
        return await GreetAsync(stream, config, cancellationToken).ConfigureAwait(false);
    }

    /// <summary>The handshake, over a connection just opened. Returns once the server's certificate and its name are verified.</summary>
    private static async Task<Stream> SecureAsync(Stream plain, Config config, TlsContext context, Deadline deadline, CancellationToken cancellationToken)
    {
        string where = $"{config.Host}:{config.Port}";
        string name = context.How.Name ?? Unbracketed(config.Host);
        DbException Failed(string why, Exception? inner = null) =>
            new(ErrorCode.Connection, $"the TLS handshake with the database at {where} failed: {why}", inner: inner);
        // A server that does not serve TLS takes the handshake for a frame
        // too large to be a greeting, and closes.
        const string hint = "the server closed the connection, as one that does not serve TLS does";
        var secured = new SslStream(plain, leaveInnerStreamOpen: false);
        using var timed = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        using (deadline.Arm(timed))
        {
            try
            {
                await secured.AuthenticateAsClientAsync(context.Options(name), timed.Token).ConfigureAwait(false);
                return secured;
            }
            catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
            {
                await secured.DisposeAsync().ConfigureAwait(false);
                throw Failed("no answer in time");
            }
            catch (AuthenticationException e)
            {
                await secured.DisposeAsync().ConfigureAwait(false);
                throw Failed(e.InnerException is IOException io ? $"{io.Message}: {hint}" : e.Message, e);
            }
            catch (IOException e)
            {
                await secured.DisposeAsync().ConfigureAwait(false);
                throw Failed($"{e.Message}: {hint}", e);
            }
            catch
            {
                await secured.DisposeAsync().ConfigureAwait(false);
                throw;
            }
        }
    }

    /// <summary>A connection over <paramref name="transport"/> in place of a socket. The address in <paramref name="config"/> is not used.</summary>
    public static Task<Conn> OverAsync(ITransport transport, Config config, CancellationToken cancellationToken) =>
        GreetAsync(new Answered(transport), config, cancellationToken);

    private static async Task<Conn> GreetAsync(Stream stream, Config config, CancellationToken cancellationToken)
    {
        var conn = new Conn(stream, config);
        try
        {
            var hello = new Request.Hello(Protocol.Version, config.GreetingDatabase, config.Password, config.Name);
            Response answer = await conn.ExchangeAsync(hello, Deadline.After(config.ConnectTimeout), cancellationToken).ConfigureAwait(false);
            if (answer is not Response.Hello)
            {
                throw DbException.Lost("unexpected answer to the greeting");
            }
            return conn;
        }
        catch
        {
            conn.Close();
            throw;
        }
    }

    public void Close()
    {
        Broken = true;
        _stream.Dispose();
    }

    private DbException Fail(DbException error)
    {
        _failure ??= error;
        Broken = true;
        return _failure;
    }

    private async Task ReadExactlyAsync(Memory<byte> buffer, Deadline deadline, CancellationToken cancellationToken)
    {
        if (_failure is not null)
        {
            throw _failure;
        }
        using var timed = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        using (deadline.Arm(timed))
        {
            try
            {
                await _stream.ReadExactlyAsync(buffer, timed.Token).ConfigureAwait(false);
            }
            catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
            {
                throw Fail(DbException.Lost("no answer in time"));
            }
            catch (EndOfStreamException)
            {
                throw Fail(DbException.Lost("the server closed the connection"));
            }
            catch (Exception e) when (e is IOException or ObjectDisposedException or SocketException)
            {
                throw Fail(DbException.Lost(e.Message));
            }
        }
    }

    public async Task SendAsync(Request request, CancellationToken cancellationToken)
    {
        byte[] payload = Codec.EncodeRequest(request, _statementTimeoutMs);
        if (payload.Length > Protocol.MaxFrame)
        {
            throw new DbException(ErrorCode.InvalidRequest, $"a request of {payload.Length} bytes is larger than the {Protocol.MaxFrame} allowed");
        }
        // An earlier call that was abandoned midway left its answer unread:
        // the next answer read would be that one.
        if (Broken)
        {
            throw _failure ?? DbException.Lost("an earlier request on this connection was abandoned before its answer was read");
        }
        Broken = true;
        byte[] frame = new byte[4 + payload.Length];
        BinaryPrimitives.WriteUInt32LittleEndian(frame, (uint)payload.Length);
        payload.CopyTo(frame, 4);
        try
        {
            await _stream.WriteAsync(frame, cancellationToken).ConfigureAwait(false);
            await _stream.FlushAsync(cancellationToken).ConfigureAwait(false);
        }
        catch (Exception e) when (e is IOException or ObjectDisposedException or SocketException)
        {
            throw Fail(DbException.Lost(e.Message));
        }
    }

    /// <summary>
    /// Reads one frame. The connection stays marked broken until the caller
    /// has read the last frame of the answer and calls <see cref="Settle"/>.
    /// </summary>
    public async Task<Response> ReceiveAsync(Deadline? deadline, CancellationToken cancellationToken)
    {
        Deadline until = deadline ?? Deadline.After(_patience);
        byte[] head = new byte[4];
        await ReadExactlyAsync(head, until, cancellationToken).ConfigureAwait(false);
        uint length = BinaryPrimitives.ReadUInt32LittleEndian(head);
        if (length > Protocol.MaxFrame)
        {
            throw Fail(DbException.Lost("the server sent a frame larger than allowed"));
        }
        byte[] frame = new byte[length];
        await ReadExactlyAsync(frame, until, cancellationToken).ConfigureAwait(false);
        try
        {
            return Codec.DecodeResponse(frame);
        }
        catch (ProtocolException e)
        {
            // The rest of the stream cannot be trusted either: the
            // connection is lost, and the error says why.
            throw Fail(e);
        }
    }

    public void Settle()
    {
        Broken = false;
        LastUsed = Environment.TickCount64;
    }

    private async Task<Response> ExchangeAsync(Request request, Deadline deadline, CancellationToken cancellationToken)
    {
        await SendAsync(request, cancellationToken).ConfigureAwait(false);
        Response.Rows? first = null;
        List<object?[]>? rows = null;
        while (true)
        {
            Response response = await ReceiveAsync(deadline, cancellationToken).ConfigureAwait(false);
            if (response is Response.Rows part)
            {
                // A result in several frames: the first frame's head, every frame's rows.
                if (first is null)
                {
                    first = part;
                    rows = [.. part.Set.Values];
                }
                else
                {
                    rows!.AddRange(part.Set.Values);
                }
                if (part.More)
                {
                    continue;
                }
                Settle();
                return new Response.Rows(false, first.Set with { Values = rows! });
            }
            Settle();
            if (response is Response.Error error)
            {
                if (error.Exception.Code == ErrorCode.Unavailable)
                {
                    Gone = true;
                }
                throw error.Exception;
            }
            return response;
        }
    }

    /// <summary>
    /// Begins a serial transaction on the connection, as
    /// <see cref="ITransport.BeginSerialAsync"/> does: false, having done
    /// nothing, if the connection is a socket or its transport has none. An
    /// error from the database is thrown and leaves the connection usable.
    /// </summary>
    public async Task<bool> BeginSerialAsync(TimeSpan lockWait, CancellationToken cancellationToken)
    {
        if (_stream is not Answered answered)
        {
            return false;
        }
        if (Broken)
        {
            throw _failure ?? DbException.Lost("an earlier request on this connection was abandoned before its answer was read");
        }
        Broken = true;
        try
        {
            if (!answered.BeginSerial(lockWait))
            {
                Broken = false;
                return false;
            }
        }
        catch (Exception e) when (e is IOException or ObjectDisposedException)
        {
            throw Fail(DbException.Lost(e.Message));
        }
        Response response = await ReceiveAsync(null, cancellationToken).ConfigureAwait(false);
        switch (response)
        {
            case Response.Ok:
                Settle();
                return true;
            case Response.Error error:
                Settle();
                if (error.Exception.Code == ErrorCode.Unavailable)
                {
                    Gone = true;
                }
                throw error.Exception;
            default:
                throw Fail(DbException.Lost("the database answered with something other than the answer to the request"));
        }
    }

    /// <summary>
    /// Sends a request and reads its whole answer. An error from the server
    /// is thrown and leaves the connection usable.
    /// </summary>
    public Task<Response> CallAsync(Request request, CancellationToken cancellationToken) =>
        ExchangeAsync(request, Deadline.After(_patience), cancellationToken);
}

/// <summary>
/// A connection out of the pool. Released, it goes back, unless it is
/// broken or still holds a transaction or a lock, in which case it is
/// closed and the server undoes what it held.
/// </summary>
internal sealed class Lease
{
    private readonly Pool _pool;
    private readonly int _generation;
    private int _released;

    public Lease(Pool pool, Conn conn, int generation)
    {
        _pool = pool;
        Conn = conn;
        _generation = generation;
    }

    public Conn Conn { get; }

    /// <summary>The server holds state for this connection: an open transaction or a named lock.</summary>
    public bool Held { get; set; }

    public void Release()
    {
        if (Interlocked.Exchange(ref _released, 1) == 0)
        {
            _pool.GiveBack(Conn, !Conn.Broken && !Conn.Gone && !Held, _generation);
        }
    }
}

internal sealed class Pool
{
    /// <summary>A pooled connection that sat idle this long is pinged before it is trusted with a request.</summary>
    private const long IdleCheckMillis = 20_000;

    private readonly Connector? _connector;
    private readonly SemaphoreSlim _slots;
    private readonly object _gate = new();
    private readonly Stack<Conn> _idle = new();
    /// <summary>Counts the calls of Clear: a connection leased before one is closed when it comes back.</summary>
    private int _generation;
    private TlsContext? _context;

    /// <summary>With a connector, the connections are the ones it opens and the address in the config is not used.</summary>
    public Pool(Config config, Connector? connector)
    {
        Config = config;
        _connector = connector;
        _slots = new SemaphoreSlim(Math.Max(1, config.PoolSize));
    }

    public Config Config { get; }

    /// <summary>The connections waiting for a request.</summary>
    public Conn[] Idle()
    {
        lock (_gate)
        {
            return _idle.ToArray();
        }
    }

    private async Task<Conn> OpenAsync(CancellationToken cancellationToken)
    {
        if (_connector is not null)
        {
            ITransport transport = await _connector(cancellationToken).ConfigureAwait(false);
            return await Conn.OverAsync(transport, Config, cancellationToken).ConfigureAwait(false);
        }
        if (Config.Tls is not null)
        {
            _context ??= new TlsContext(Config.Tls);
        }
        return await Conn.OpenAsync(Config, _context, cancellationToken).ConfigureAwait(false);
    }

    public async Task<Lease> AcquireAsync(CancellationToken cancellationToken)
    {
        await _slots.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            while (true)
            {
                Conn? conn;
                int generation;
                lock (_gate)
                {
                    _idle.TryPop(out conn);
                    generation = _generation;
                }
                if (conn is null)
                {
                    return new Lease(this, await OpenAsync(cancellationToken).ConfigureAwait(false), generation);
                }
                // The server closed it while it waited (a restart, say).
                if (conn.Broken)
                {
                    conn.Close();
                    continue;
                }
                if (Environment.TickCount64 - conn.LastUsed > IdleCheckMillis)
                {
                    try
                    {
                        await conn.CallAsync(new Request.Ping(), cancellationToken).ConfigureAwait(false);
                    }
                    catch (DbException)
                    {
                        conn.Close();
                        continue;
                    }
                    catch
                    {
                        // Cancelled midway, it holds an answer nobody will read.
                        conn.Close();
                        throw;
                    }
                }
                return new Lease(this, conn, generation);
            }
        }
        catch
        {
            _slots.Release();
            throw;
        }
    }

    public void GiveBack(Conn conn, bool keep, int generation)
    {
        bool kept = false;
        lock (_gate)
        {
            if (keep && generation == _generation)
            {
                _idle.Push(conn);
                kept = true;
            }
        }
        if (!kept)
        {
            conn.Close();
        }
        _slots.Release();
    }

    /// <summary>Runs <paramref name="work"/> with a connection that goes back to the pool afterwards.</summary>
    public async Task<T> WithAsync<T>(Func<Conn, Task<T>> work, CancellationToken cancellationToken)
    {
        Lease lease = await AcquireAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            return await work(lease.Conn).ConfigureAwait(false);
        }
        finally
        {
            lease.Release();
        }
    }

    /// <summary>Closes the idle connections. Ones in use close when released.</summary>
    public void Clear()
    {
        Conn[] idle;
        lock (_gate)
        {
            _generation++;
            idle = _idle.ToArray();
            _idle.Clear();
        }
        foreach (Conn conn in idle)
        {
            conn.Close();
        }
    }
}
