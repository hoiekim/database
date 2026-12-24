// Where the server is, one connection to it, and the pool that shares a few.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Formats.Asn1;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Security;
using System.Net.Sockets;
using System.Numerics;
using System.Security.Authentication;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;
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
/// server's certificate, and no other, each as the issuer of a certificate
/// of the server's chain (an intermediate authority alone will do).
/// Without it, the authorities the system trusts.
/// </param>
/// <param name="Name">
/// The name the certificate must be for, among its subjectAltName names
/// and addresses, never its common name. Without it, the host the client
/// connects to; set when that is not a name the certificate carries (an
/// address, or a name that only resolves inside a container network).
/// </param>
/// <param name="Cert">
/// A file of PEM certificates whose first the server must present, byte
/// for byte, in place of <paramref name="Ca"/>: nobody else's word is
/// taken, and the certificate's name and dates are not looked at. Holding
/// the file is knowing the server; the server still proves it holds the
/// certificate's key. A setting with both is refused.
/// </param>
public sealed record Tls(string? Ca = null, string? Name = null, string? Cert = null);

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
    /// A Unix domain socket the server listens on (its DATABASE_SOCKET):
    /// connections go there instead of to <see cref="Host"/> and
    /// <see cref="Port"/>. Such a connection is never encrypted, so a
    /// configuration with both this and <see cref="Tls"/> is refused.
    /// </summary>
    public string? Socket { get; init; }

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

    private readonly int _optimisticRuns = 2;

    /// <summary>
    /// How many times <see cref="Client.TransactionAsync{T}"/> runs its work
    /// beside other writers before it runs it as the database's only
    /// writer: 2 unless set. 0 runs every transaction as the only writer
    /// from the start. A negative number is refused.
    /// </summary>
    public int OptimisticRuns
    {
        get => _optimisticRuns;
        init => _optimisticRuns = value >= 0 ? value : throw new ArgumentOutOfRangeException(nameof(value), $"{value} is not a number of runs");
    }

    /// <summary>Where connections go, for messages: the socket's path, or the host and port.</summary>
    internal string Address => Socket ?? $"{Host}:{Port}";

    /// <summary>What stands between a database's name and a role's in the greeting: <c>shop/reader</c>.</summary>
    private const string RoleSeparator = "/";

    /// <summary>What the greeting names: the database, and the role after it if the connection is a role's.</summary>
    internal string GreetingDatabase => Role is null ? Database : Database + RoleSeparator + Role;

    private static DbException Bad(string why) => new(ErrorCode.InvalidRequest, $"invalid database URL: {why}");

    private static readonly Regex BadEscape = new("%(?![0-9a-fA-F]{2})", RegexOptions.CultureInvariant);
    private static readonly Regex PortText = new(@"^[0-9]{1,5}$", RegexOptions.CultureInvariant);
    private static readonly Regex PoolText = new(@"^[0-9]+$", RegexOptions.CultureInvariant);
    private static readonly Regex RunsText = new(@"^\+?[0-9]+$", RegexOptions.CultureInvariant);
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
    /// (times in seconds), <c>&amp;socket=/run/database/database.sock</c> to
    /// connect through the server's Unix domain socket instead of the host
    /// and port, <c>&amp;optimistic_runs=1</c> (see <see cref="OptimisticRuns"/>),
    /// and <c>&amp;role=reader</c> to connect as a role of the
    /// database, with the role's password in the password's place.
    /// <c>&amp;tls=on</c> encrypts the connection and verifies the server
    /// against the authorities the system trusts; <c>&amp;tls_ca=&lt;file&gt;</c>
    /// against the authorities in that file instead; <c>&amp;tls_cert=&lt;file&gt;</c>
    /// by its being exactly that certificate; <c>&amp;tls_name=&lt;name&gt;</c>
    /// names what the certificate must be for, where that is not the host.
    /// Each of the last three turns TLS on by itself, and <c>&amp;tls=off</c> is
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
        string? cert = null;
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
                case "optimistic_runs":
                    // As a count is read in Rust: digits, a + before them at most.
                    if (!RunsText.IsMatch(value) || !ulong.TryParse(value, NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture, out ulong runs))
                    {
                        throw Bad("optimistic_runs must be a number");
                    }
                    config = config with { OptimisticRuns = (int)Math.Min(runs, int.MaxValue) };
                    break;
                case "socket":
                    if (value.Length == 0)
                    {
                        throw Bad("socket must be a path");
                    }
                    config = config with { Socket = value };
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
                case "tls_cert":
                    if (value.Length == 0 || ca is not null || cert is not null)
                    {
                        throw Bad("one of tls_ca and tls_cert, which must be a path");
                    }
                    if (key == "tls_ca")
                    {
                        ca = value;
                    }
                    else
                    {
                        cert = value;
                    }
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
        bool verifies = ca is not null || cert is not null || name is not null;
        if (on == false && verifies)
        {
            throw Bad("tls=off beside a setting that only TLS uses");
        }
        if (on == true || verifies)
        {
            config = config with { Tls = new Tls(ca, name, cert) };
        }
        if (config.Tls is not null && config.Socket is not null)
        {
            throw Bad("a Unix domain socket is not encrypted: give socket or TLS, not both");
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
/// its length. Such a connection keeps no prepared statements: each
/// request that names one brings it whole.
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

/// <summary>
/// A transport that keeps prepared statements as a connection to a server
/// does, so that a statement sent once is named by its number alone after:
/// one that stands in for a server, in tests.
/// </summary>
internal interface IKeepsStatements : ITransport
{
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
    /// <summary>With <see cref="Tls.Ca"/>: the file's certificates, as their bytes.</summary>
    private readonly byte[][]? _authorities;
    /// <summary>With <see cref="Tls.Cert"/>: the certificate the server must present, as its bytes.</summary>
    private readonly byte[]? _exactly;

    public TlsContext(Tls how)
    {
        How = how;
        if (how.Ca is not null && how.Cert is not null)
        {
            throw new DbException(ErrorCode.InvalidRequest, "TLS takes a file of authorities or a certificate, not both");
        }
        if (how.Cert is not null)
        {
            // The first certificate of the file, and nobody's word for it.
            _exactly = Certificates(how.Cert)[0].RawData;
            return;
        }
        if (how.Ca is null)
        {
            return;
        }
        X509Certificate2Collection authorities = Certificates(how.Ca);
        _authorities = authorities.Select(authority => authority.RawData).ToArray();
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

    /// <summary>
    /// The certificates of a PEM file, which may hold other blocks too,
    /// such as a key: only its certificates are read. A file without one
    /// would trust nobody, and every handshake would then fail without a
    /// word about the file.
    /// </summary>
    private static X509Certificate2Collection Certificates(string path)
    {
        var certificates = new X509Certificate2Collection();
        try
        {
            certificates.ImportFromPemFile(path);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or CryptographicException)
        {
            throw Invalid($"{path}: {e.Message}");
        }
        if (certificates.Count == 0)
        {
            throw Invalid($"{path} holds no certificate");
        }
        return certificates;
    }

    /// <summary>
    /// The name the server's certificate must be for: the one given, or
    /// else the host. One that is neither an address nor a DNS name (an
    /// empty one among them) no certificate can be for, and is refused
    /// before anything is dialed, in every mode, as the Rust client
    /// refuses it.
    /// </summary>
    public string NameFor(string host)
    {
        string name = How.Name ?? host;
        if (CertificateNames.Address(name) is null && !CertificateNames.Valid(name, wildcard: false))
        {
            throw Invalid($"{Debugged(name)} is not a name a certificate can be for");
        }
        return name;
    }

    /// <summary>
    /// A string quoted and escaped as Rust's <c>{:?}</c> writes one: what
    /// it calls unprintable (controls, formats, private use, unassigned,
    /// separators but the space) and the marks that extend the character
    /// before them, as <c>\u{...}</c>. Characters assigned in a Unicode
    /// newer than this runtime's are escaped as unassigned.
    /// </summary>
    internal static string Debugged(string text)
    {
        var quoted = new StringBuilder("\"");
        foreach (Rune rune in text.EnumerateRunes())
        {
            quoted.Append(rune.Value switch
            {
                '"' => "\\\"",
                '\\' => "\\\\",
                '\n' => "\\n",
                '\r' => "\\r",
                '\t' => "\\t",
                0 => "\\0",
                _ when Escaped(rune) => $"\\u{{{rune.Value:x}}}",
                _ => rune.ToString(),
            });
        }
        return quoted.Append('"').ToString();
    }

    /// <summary>
    /// The marks Unicode says extend the character before them that are
    /// neither nonspacing nor enclosing: Rust escapes them with those.
    /// </summary>
    private static readonly HashSet<int> s_extending = (
        "9BE 9D7 B3E B57 BBE BD7 CC0 CC2 CC7 CC8 CCA CCB CD5 CD6 D3E D57 DCF DDF 1715 1734 1B35 " +
        "1B3B 1B3D 1B43 1B44 1BAA 1BF2 1BF3 302E 302F A953 A9C0 FF9E FF9F 111C0 11235 1133E 1134D " +
        "11357 114B0 114BD 115AF 116B6 11930 1193D 11F41 16FF0 16FF1 1D165 1D166 1D16D 1D16E " +
        "1D16F 1D170 1D171 1D172")
        .Split(' ')
        .Select(hex => int.Parse(hex, NumberStyles.HexNumber, CultureInfo.InvariantCulture))
        .ToHashSet();

    private static bool Escaped(Rune rune) => Rune.GetUnicodeCategory(rune) switch
    {
        UnicodeCategory.Control or UnicodeCategory.Format or UnicodeCategory.Surrogate or UnicodeCategory.PrivateUse
            or UnicodeCategory.OtherNotAssigned or UnicodeCategory.LineSeparator or UnicodeCategory.ParagraphSeparator
            or UnicodeCategory.NonSpacingMark or UnicodeCategory.EnclosingMark => true,
        UnicodeCategory.SpaceSeparator => rune.Value != ' ',
        _ => s_extending.Contains(rune.Value),
    };

    public SslClientAuthenticationOptions Options(string name)
    {
        if (_exactly is byte[] exactly)
        {
            return new SslClientAuthenticationOptions
            {
                TargetHost = name,
                EnabledSslProtocols = SslProtocols.Tls13,
                CertificateRevocationCheckMode = X509RevocationMode.NoCheck,
                // Byte for byte the one given, whatever its name and dates.
                // The handshake has the server prove it holds its key.
                RemoteCertificateValidationCallback = (_, certificate, _, _) =>
                    certificate is not null && certificate.GetRawCertData().AsSpan().SequenceEqual(exactly),
            };
        }
        return new SslClientAuthenticationOptions
        {
            TargetHost = name,
            EnabledSslProtocols = SslProtocols.Tls13,
            CertificateChainPolicy = _policy?.Clone(),
            CertificateRevocationCheckMode = _policy is null ? X509RevocationMode.Online : X509RevocationMode.NoCheck,
            // The name is compared here, as the Rust client compares it, and
            // not as the system would.
            RemoteCertificateValidationCallback = (_, certificate, chain, errors) =>
                certificate is X509Certificate2 server && chain is not null && Trusted(chain, errors) && CertificateNames.Hold(server, name),
        };
    }

    /// <summary>
    /// Whether the chain the handshake built is one to take. With the
    /// system's authorities, as it was verified. With a file of them, each
    /// is trusted as the issuer of a certificate of the chain: an
    /// intermediate authority by itself, without the root above it, and
    /// the server's own certificate only where it issued itself (which the
    /// system verifies as it verifies any root). Either way, each
    /// certificate below the authority keeps <see cref="KeepsWebpkisRules"/>.
    /// </summary>
    internal bool Trusted(X509Chain chain, SslPolicyErrors errors)
    {
        if ((errors & SslPolicyErrors.RemoteCertificateNotAvailable) != 0)
        {
            return false;
        }
        bool verified = (errors & SslPolicyErrors.RemoteCertificateChainErrors) == 0;
        int count = chain.ChainElements.Count;
        if (count == 0)
        {
            return false;
        }
        if (_authorities is null)
        {
            return verified && KeepsWebpkisRules(chain.ChainElements, count - 1);
        }
        bool Given(int at) => _authorities.Any(authority => chain.ChainElements[at].Certificate.RawData.AsSpan().SequenceEqual(authority));
        if (!Given(count - 1))
        {
            return false;
        }
        // The server's certificate by itself is its own authority only if
        // it signed itself: the system takes one that only names itself as
        // its issuer, as webpki does not.
        if (count == 1 && !SignedBySelf(chain.ChainElements[0].Certificate))
        {
            return false;
        }
        // The authority is the first of the file above the server's
        // certificate, as webpki looks for one before going on up.
        int anchor = count == 1 ? 0 : Enumerable.Range(1, count - 1).First(Given);
        if (!KeepsWebpkisRules(chain.ChainElements, anchor))
        {
            return false;
        }
        // A chain that ends at an authority of the file that did not issue
        // itself is one the system calls partial: the only fault taken, and
        // only above the server's own certificate, which is no authority.
        return verified || (count > 1 && chain.ChainStatus.All(status => status.Status is X509ChainStatusFlags.NoError or X509ChainStatusFlags.PartialChain));
    }

    /// <summary>
    /// The signature algorithms the Rust client takes, rustls's with ring
    /// (its <c>SUPPORTED_SIG_ALGS</c>), each as webpki knows it: its
    /// AlgorithmIdentifier, byte for byte, with the hash and, for RSA, the
    /// padding. ECDSA with SHA-256 or SHA-384 (of a P-256 or P-384 key
    /// alike), Ed25519, RSA-PSS with SHA-256, SHA-384 or SHA-512, and
    /// PKCS#1 with them, its parameters NULL or left out. Ed25519 has no
    /// hash: this cannot check its signatures itself, the system can.
    /// </summary>
    private static readonly (byte[] Identifier, HashAlgorithmName? Hash, RSASignaturePadding? Padding)[] s_signatures =
    [
        (Convert.FromHexString("300a06082a8648ce3d040302"), HashAlgorithmName.SHA256, null),
        (Convert.FromHexString("300a06082a8648ce3d040303"), HashAlgorithmName.SHA384, null),
        (Convert.FromHexString("300506032b6570"), null, null),
        (Convert.FromHexString("300d06092a864886f70d01010b0500"), HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1),
        (Convert.FromHexString("300d06092a864886f70d01010c0500"), HashAlgorithmName.SHA384, RSASignaturePadding.Pkcs1),
        (Convert.FromHexString("300d06092a864886f70d01010d0500"), HashAlgorithmName.SHA512, RSASignaturePadding.Pkcs1),
        (Convert.FromHexString("300b06092a864886f70d01010b"), HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1),
        (Convert.FromHexString("300b06092a864886f70d01010c"), HashAlgorithmName.SHA384, RSASignaturePadding.Pkcs1),
        (Convert.FromHexString("300b06092a864886f70d01010d"), HashAlgorithmName.SHA512, RSASignaturePadding.Pkcs1),
        (Convert.FromHexString("304106092a864886f70d01010a3034a00f300d06096086480165030402010500a11c301a06092a864886f70d010108300d06096086480165030402010500a203020120"), HashAlgorithmName.SHA256, RSASignaturePadding.Pss),
        (Convert.FromHexString("304106092a864886f70d01010a3034a00f300d06096086480165030402020500a11c301a06092a864886f70d010108300d06096086480165030402020500a203020130"), HashAlgorithmName.SHA384, RSASignaturePadding.Pss),
        (Convert.FromHexString("304106092a864886f70d01010a3034a00f300d06096086480165030402030500a11c301a06092a864886f70d010108300d06096086480165030402030500a203020140"), HashAlgorithmName.SHA512, RSASignaturePadding.Pss),
    ];

    /// <summary>
    /// The keys the Rust client verifies signatures with, by their
    /// AlgorithmIdentifier: RSA (of 2048 to 8192 bits), EC on P-256 or
    /// P-384, and Ed25519.
    /// </summary>
    private static readonly byte[][] s_keys =
    [
        Convert.FromHexString("300d06092a864886f70d0101010500"),
        Convert.FromHexString("301306072a8648ce3d020106082a8648ce3d030107"),
        Convert.FromHexString("301006072a8648ce3d020106052b81040022"),
        Convert.FromHexString("300506032b6570"),
    ];

    /// <summary>
    /// The extensions webpki knows, which alone may be critical: keyUsage,
    /// subjectAltName, basicConstraints, nameConstraints,
    /// cRLDistributionPoints, extendedKeyUsage, and the list of signed
    /// certificate timestamps.
    /// </summary>
    private static readonly HashSet<string> s_known = ["2.5.29.15", "2.5.29.17", "2.5.29.19", "2.5.29.30", "2.5.29.31", "2.5.29.37", "1.3.6.1.4.1.11129.2.4.2"];

    /// <summary>
    /// The keys webpki distrusts wherever they are in a chain, the
    /// authority included (its <c>DISTRUSTED_SPKIS</c>, eMudhra's G3
    /// intermediates): the SHA-256 of each SubjectPublicKeyInfo, whole.
    /// </summary>
    private static readonly HashSet<string> s_distrusted = new(
        [
            "ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
            "49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
            "e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
            "5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
            "ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
            "92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
            "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
            "63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8",
        ],
        StringComparer.OrdinalIgnoreCase);

    /// <summary>A certificate's parts: what is signed, how, and the signature.</summary>
    private static (ReadOnlyMemory<byte> Signed, ReadOnlyMemory<byte> Algorithm, byte[] Signature) Parts(X509Certificate2 certificate)
    {
        var whole = new AsnReader(certificate.RawData, AsnEncodingRules.DER);
        AsnReader parts = whole.ReadSequence();
        whole.ThrowIfNotEmpty();
        ReadOnlyMemory<byte> signed = parts.ReadEncodedValue();
        ReadOnlyMemory<byte> algorithm = parts.ReadEncodedValue();
        byte[] signature = parts.ReadBitString(out int unused);
        parts.ThrowIfNotEmpty();
        if (unused != 0)
        {
            throw new AsnContentException();
        }
        return (signed, algorithm, signature);
    }

    /// <summary>
    /// Whether a certificate's key is one of <see cref="s_keys"/> as ring
    /// reads it, from the SubjectPublicKeyInfo of the certificate's own
    /// bytes (the system will not export an Ed25519 key): RSA of 2048 to
    /// 8192 bits whose exponent is odd, at least 3 and below 2^33 (each
    /// integer written in as few bytes as it takes, as DER has it); a P-256
    /// or P-384 point written uncompressed; or Ed25519. None of
    /// <see cref="s_distrusted"/>.
    /// </summary>
    private static bool KeyTaken(X509Certificate2 certificate)
    {
        AsnReader fields = new AsnReader(Parts(certificate).Signed, AsnEncodingRules.DER).ReadSequence();
        if (fields.PeekTag().HasSameClassAndValue(new Asn1Tag(TagClass.ContextSpecific, 0)))
        {
            fields.ReadEncodedValue();
        }
        // Its serial number, signature algorithm, issuer, dates and subject.
        for (int field = 0; field < 5; field++)
        {
            fields.ReadEncodedValue();
        }
        ReadOnlyMemory<byte> spki = fields.ReadEncodedValue();
        if (s_distrusted.Contains(Convert.ToHexString(SHA256.HashData(spki.Span))))
        {
            return false;
        }
        AsnReader info = new AsnReader(spki, AsnEncodingRules.DER).ReadSequence();
        ReadOnlyMemory<byte> algorithm = info.ReadEncodedValue();
        byte[] key = info.ReadBitString(out int unused);
        info.ThrowIfNotEmpty();
        if (unused != 0)
        {
            return false;
        }
        switch (Array.FindIndex(s_keys, taken => algorithm.Span.SequenceEqual(taken)))
        {
            case 0:
                var whole = new AsnReader(key, AsnEncodingRules.DER);
                AsnReader rsa = whole.ReadSequence();
                whole.ThrowIfNotEmpty();
                BigInteger modulus = rsa.ReadInteger(), exponent = rsa.ReadInteger();
                rsa.ThrowIfNotEmpty();
                return modulus.Sign > 0 && modulus.GetBitLength() is >= 2048 and <= 8192
                    && !exponent.IsEven && exponent >= 3 && exponent < (1L << 33);
            case 1:
                return key.Length == 65 && key[0] == 4;
            case 2:
                return key.Length == 97 && key[0] == 4;
            case 3:
                return true;
            default:
                return false;
        }
    }

    /// <summary>
    /// Whether a certificate's signature is made by its own key, with an
    /// algorithm of <see cref="s_signatures"/>. One whose signature this
    /// cannot check, Ed25519's, is taken as not: refused, where the Rust
    /// client might take it.
    /// </summary>
    internal static bool SignedBySelf(X509Certificate2 certificate)
    {
        try
        {
            (ReadOnlyMemory<byte> signed, ReadOnlyMemory<byte> algorithm, byte[] signature) = Parts(certificate);
            foreach ((byte[] identifier, HashAlgorithmName? hash, RSASignaturePadding? padding) in s_signatures)
            {
                if (hash is null || !algorithm.Span.SequenceEqual(identifier))
                {
                    continue;
                }
                if (padding is null)
                {
                    using ECDsa? key = certificate.GetECDsaPublicKey();
                    return key is not null && key.VerifyData(signed.Span, signature, hash.Value, DSASignatureFormat.Rfc3279DerSequence);
                }
                using RSA? rsa = certificate.GetRSAPublicKey();
                return rsa is not null && rsa.VerifyData(signed.Span, signature, hash.Value, padding);
            }
            return false;
        }
        catch (Exception e) when (e is AsnContentException or CryptographicException)
        {
            return false;
        }
    }

    /// <summary>
    /// What webpki asks of a chain besides what any verifier does, kept here
    /// whatever the system's verifier keeps. The chain runs from the
    /// server's certificate to <paramref name="anchor"/>, its authority,
    /// which is the server's own where it is alone. Each key of them must be
    /// one of <see cref="s_keys"/> and none of <see cref="s_distrusted"/>,
    /// and each certificate below the authority
    /// (the server's own also where it is alone) be version 3; be signed by
    /// an algorithm of <see cref="s_signatures"/>; mark no extension
    /// critical but those of <see cref="s_known"/>; say it is an authority
    /// if and only if it is one; and, where it says what it is for, say
    /// serverAuth itself (Server Gated Cryptography is not that). Path
    /// lengths every verifier keeps; webpki also takes no more than six
    /// intermediates. A certificate alone
    /// is held to its own nameConstraints, which the system does not keep:
    /// it carries none.
    /// </summary>
    internal static bool KeepsWebpkisRules(X509ChainElementCollection chain, int anchor)
    {
        // At most six intermediates between the server's certificate and
        // its authority, as webpki has it.
        if (anchor > 7)
        {
            return false;
        }
        try
        {
            for (int at = 0; at <= anchor; at++)
            {
                X509Certificate2 certificate = chain[at].Certificate;
                if (!KeyTaken(certificate))
                {
                    return false;
                }
                if (at == anchor && anchor > 0)
                {
                    break;
                }
                ReadOnlyMemory<byte> algorithm = Parts(certificate).Algorithm;
                if (certificate.Version != 3 || !s_signatures.Any(signature => algorithm.Span.SequenceEqual(signature.Identifier)))
                {
                    return false;
                }
                bool authority = false;
                foreach (X509Extension extension in certificate.Extensions)
                {
                    switch (extension.Oid?.Value)
                    {
                        case "2.5.29.19":
                            authority = ((X509BasicConstraintsExtension)extension).CertificateAuthority;
                            break;
                        // The system's verifier here takes Server Gated
                        // Cryptography for serverAuth no more than webpki,
                        // but Apple's SSL policy does.
                        case "2.5.29.37":
                            if (!((X509EnhancedKeyUsageExtension)extension).EnhancedKeyUsages.Cast<Oid>().Any(usage => usage.Value == "1.3.6.1.5.5.7.3.1"))
                            {
                                return false;
                            }
                            break;
                        case "2.5.29.30" when anchor == 0:
                            return false;
                        case string known when s_known.Contains(known):
                            break;
                        default:
                            if (extension.Critical)
                            {
                                return false;
                            }
                            break;
                    }
                }
                if (authority != (at > 0))
                {
                    return false;
                }
            }
            return true;
        }
        catch (Exception e) when (e is AsnContentException or CryptographicException or InvalidCastException)
        {
            return false;
        }
    }
}

/// <summary>
/// The names a certificate is for, read as the Rust client reads them: its
/// subjectAltName alone, never its subject's common name. A name is
/// compared with the DNS names, without regard to case, and a wildcard
/// is the whole leftmost label, standing for exactly one; an address is
/// compared with the addresses alone.
/// </summary>
internal static class CertificateNames
{
    private const string SubjectAltName = "2.5.29.17";

    public static bool Hold(X509Certificate2 certificate, string name)
    {
        IPAddress? address = Address(name);
        if (address is null && !Valid(name, wildcard: false))
        {
            return false;
        }
        foreach (X509Extension extension in certificate.Extensions)
        {
            if (extension.Oid?.Value != SubjectAltName)
            {
                continue;
            }
            var names = extension as X509SubjectAlternativeNameExtension ?? new X509SubjectAlternativeNameExtension(extension.RawData, extension.Critical);
            try
            {
                return address is not null
                    ? names.EnumerateIPAddresses().Any(address.Equals)
                    : names.EnumerateDnsNames().Any(presented => Matches(presented, name));
            }
            catch (CryptographicException)
            {
                return false;
            }
        }
        return false;
    }

    /// <summary>
    /// An address, written as the Rust client reads one: four decimal
    /// numbers without leading zeros, or an IPv6 address, bare (no
    /// brackets, port or zone). Anything else is a name.
    /// </summary>
    internal static IPAddress? Address(string name)
    {
        if (name.AsSpan().IndexOfAny("[]%") >= 0)
        {
            return null;
        }
        if (name.Contains(':', StringComparison.Ordinal))
        {
            return IPAddress.TryParse(name, out IPAddress? v6) && v6.AddressFamily == AddressFamily.InterNetworkV6 && v6.ScopeId == 0 ? v6 : null;
        }
        string[] parts = name.Split('.');
        if (parts.Length != 4 || !parts.All(part => part.Length is >= 1 and <= 3 && part.All(char.IsAsciiDigit) && (part.Length == 1 || part[0] != '0') && int.Parse(part, CultureInfo.InvariantCulture) <= 255))
        {
            return null;
        }
        return IPAddress.Parse(name);
    }

    /// <summary>Whether a presented name is for the name asked for.</summary>
    internal static bool Matches(string presented, string reference)
    {
        if (!Valid(presented, wildcard: true) || !Valid(reference, wildcard: false))
        {
            return false;
        }
        if (reference.EndsWith('.'))
        {
            reference = reference[..^1];
        }
        if (presented.StartsWith('*'))
        {
            // The first label of the name, whatever it is, and only it.
            int dot = reference.IndexOf('.', StringComparison.Ordinal);
            if (dot <= 0)
            {
                return false;
            }
            (presented, reference) = (presented[1..], reference[dot..]);
        }
        return string.Equals(presented, reference, StringComparison.OrdinalIgnoreCase);
    }

    /// <summary>
    /// A DNS name as webpki takes one: labels of letters, digits, hyphens
    /// and underscores, none empty or longer than 63, none starting or
    /// ending with a hyphen, the last not a number (all digits, or 0x and
    /// hexadecimal digits); a wildcard only as a whole first label with two
    /// more after it. A final dot is taken in the name asked for, and a
    /// presented name that has one is for none.
    /// </summary>
    internal static bool Valid(string name, bool wildcard)
    {
        if (name.Length is 0 or > 253)
        {
            return false;
        }
        if (name.EndsWith('.'))
        {
            name = name[..^1];
        }
        string[] labels = name.Split('.');
        bool wild = wildcard && labels[0] == "*";
        if (wild && labels.Length < 3)
        {
            return false;
        }
        for (int at = wild ? 1 : 0; at < labels.Length; at++)
        {
            string label = labels[at];
            if (label.Length is 0 or > 63 || label[0] == '-' || label[^1] == '-' || !label.All(c => char.IsAsciiLetterOrDigit(c) || c is '-' or '_'))
            {
                return false;
            }
        }
        string last = labels[^1];
        return !last.All(char.IsAsciiDigit) && !(last.Length >= 2 && last[0] == '0' && last[1] is 'x' or 'X' && last[2..].All(char.IsAsciiHexDigit));
    }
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

    private Conn(Stream stream, Config config, bool keeps)
    {
        _stream = stream;
        _keeps = keeps;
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

    /// <summary>
    /// How many prepared statements a connection remembers having sent the
    /// server to keep before it forgets them all and sends each again when
    /// next used. The server keeps fewer (256), and says so when asked for
    /// one it let go.
    /// </summary>
    internal const int RememberedStatements = 4 * 256;

    /// <summary>The prepared statements the server keeps for this connection, by number: named again, one is sent without the statement itself.</summary>
    private readonly HashSet<ulong> _kept = [];

    /// <summary>
    /// Whether the other end keeps prepared statements: a server does, and
    /// the database held in this process (<see cref="ITransport"/>) does
    /// not, so each request there brings its statement whole.
    /// </summary>
    private readonly bool _keeps;

    /// <summary>The numbers of the statements the server keeps for this connection, as far as it knows.</summary>
    internal IReadOnlyCollection<ulong> Kept => _kept;

    /// <summary>
    /// Whether the last request never left this side: it was refused here,
    /// before a byte of it was written. The server knows nothing of it, and
    /// the connection is as it was before.
    /// </summary>
    public bool NeverLeft { get; private set; }

    /// <summary>Whether the server's answer to the greeting said the database is a sharded one.</summary>
    public bool Sharded { get; private set; }

    private static string Unbracketed(string host) => host.StartsWith('[') && host.EndsWith(']') ? host[1..^1] : host;

    /// <summary>A configuration that asks for TLS over a Unix domain socket, which is never encrypted, is refused before anything is connected to.</summary>
    public static void CheckSocket(Config config)
    {
        if (config.Socket is not null && config.Tls is not null)
        {
            throw new DbException(ErrorCode.InvalidRequest, "a Unix domain socket is not encrypted: configure a socket or TLS, not both");
        }
    }

    /// <summary><paramref name="context"/> is what TLS was set up with, for a caller that opens more than one connection.</summary>
    public static async Task<Conn> OpenAsync(Config config, TlsContext? context, CancellationToken cancellationToken)
    {
        CheckSocket(config);
        string where = config.Address;
        string? name = null;
        if (config.Tls is not null)
        {
            context ??= new TlsContext(config.Tls);
        }
        if (context is not null)
        {
            // A name no certificate can be for is refused before anything
            // is dialed, as the Rust client refuses it.
            name = context.NameFor(Unbracketed(config.Host));
        }
        Deadline deadline = Deadline.After(config.ConnectTimeout);
        Socket socket = config.Socket is null
            ? new Socket(SocketType.Stream, ProtocolType.Tcp)
            : new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified);
        Stream? stream = null;
        try
        {
            using (var timed = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken))
            using (deadline.Arm(timed))
            {
                try
                {
                    if (config.Socket is string path)
                    {
                        await socket.ConnectAsync(new UnixDomainSocketEndPoint(path), timed.Token).ConfigureAwait(false);
                    }
                    else
                    {
                        await socket.ConnectAsync(Unbracketed(config.Host), config.Port, timed.Token).ConfigureAwait(false);
                    }
                }
                catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
                {
                    throw new DbException(ErrorCode.Connection, $"timed out connecting to the database at {where}");
                }
                catch (SocketException e)
                {
                    throw new DbException(ErrorCode.Connection, $"cannot reach the database at {where}: {e.Message}", inner: e);
                }
                // A socket path the system cannot take (empty, or longer
                // than it allows), or a host it cannot (an empty one), is
                // unreachable like one nobody listens on.
                catch (ArgumentException e)
                {
                    throw new DbException(ErrorCode.Connection, $"cannot reach the database at {where}: {e.Message}", inner: e);
                }
            }
            // Requests are small and each waits for its answer: never delay
            // one to batch it with the next.
            if (config.Socket is null)
            {
                socket.NoDelay = true;
            }
            stream = new NetworkStream(socket, ownsSocket: true);
            // Nothing is sent before the server is known to be the server: the
            // greeting carries the password.
            if (context is not null)
            {
                stream = await SecureAsync(stream, config, context, name!, deadline, cancellationToken).ConfigureAwait(false);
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
        return await GreetAsync(stream, config, keeps: true, cancellationToken).ConfigureAwait(false);
    }

    /// <summary>The handshake, over a connection just opened. Returns once the server's certificate and its name are verified.</summary>
    private static async Task<Stream> SecureAsync(Stream plain, Config config, TlsContext context, string name, Deadline deadline, CancellationToken cancellationToken)
    {
        string where = config.Address;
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
        GreetAsync(new Answered(transport), config, keeps: transport is IKeepsStatements, cancellationToken);

    private static async Task<Conn> GreetAsync(Stream stream, Config config, bool keeps, CancellationToken cancellationToken)
    {
        var conn = new Conn(stream, config, keeps);
        try
        {
            var hello = new Request.Hello(Protocol.Version, config.GreetingDatabase, config.Password, config.Name);
            Response answer = await conn.ExchangeAsync(hello, Deadline.After(config.ConnectTimeout), cancellationToken).ConfigureAwait(false);
            if (answer is not Response.Hello welcome)
            {
                throw DbException.Lost("unexpected answer to the greeting");
            }
            conn.Sharded = welcome.Server.EndsWith(Protocol.Sharded, StringComparison.Ordinal);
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
        NeverLeft = true;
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
        NeverLeft = false;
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

    /// <summary>
    /// Reads one whole answer: a result that came in several frames is put
    /// back together. An error from the server is given as the answer, and
    /// the connection is not settled: the caller does that once it has read
    /// all it will.
    /// </summary>
    private async Task<Response> AnswerAsync(Deadline deadline, CancellationToken cancellationToken)
    {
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
                return new Response.Rows(false, first.Set with { Values = rows! });
            }
            if (response is Response.Error { Exception.Code: ErrorCode.Unavailable })
            {
                Gone = true;
            }
            return response;
        }
    }

    private async Task<Response> ExchangeAsync(Request request, Deadline deadline, CancellationToken cancellationToken)
    {
        await SendAsync(request, cancellationToken).ConfigureAwait(false);
        Response response = await AnswerAsync(deadline, cancellationToken).ConfigureAwait(false);
        Settle();
        return response is Response.Error error ? throw error.Exception : response;
    }

    private async Task<Response[]> ExchangeBatchAsync(Request request, int statements, Deadline deadline, CancellationToken cancellationToken)
    {
        await SendAsync(request, cancellationToken).ConfigureAwait(false);
        var answers = new Response[statements];
        for (int i = 0; i < statements; i++)
        {
            Response answer = await AnswerAsync(deadline, cancellationToken).ConfigureAwait(false);
            // A batch that failed is answered with its error and nothing else.
            if (answer is Response.Error error)
            {
                Settle();
                throw error.Exception;
            }
            answers[i] = answer;
        }
        Settle();
        return answers;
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
        KeepingAsync(request, sent => ExchangeAsync(sent, Deadline.After(_patience), cancellationToken));

    /// <summary>Sends a batch and reads the answer of each of its <paramref name="statements"/>.</summary>
    public Task<Response[]> CallBatchAsync(Request request, int statements, CancellationToken cancellationToken) =>
        KeepingAsync(request, sent => ExchangeBatchAsync(sent, statements, Deadline.After(_patience), cancellationToken));

    /// <summary>
    /// Runs one exchange with the prepared statements the server keeps for
    /// this connection taken out of the request. If the server has let one
    /// go meanwhile, the request is sent again whole.
    /// </summary>
    private async Task<T> KeepingAsync<T>(Request request, Func<Request, Task<T>> exchange)
    {
        var held = new List<ulong>();
        Request sent = HoldBack(request, held);
        DbException? failed = null;
        bool answered = false;
        try
        {
            try
            {
                T result = await exchange(sent).ConfigureAwait(false);
                answered = true;
                return result;
            }
            catch (DbException e) when (held.Count > 0 && e.Code == ErrorCode.NotPrepared)
            {
                // The server keeps fewer statements than this connection thought.
                foreach (ulong id in held)
                {
                    _kept.Remove(id);
                }
                sent = request;
                T result = await exchange(sent).ConfigureAwait(false);
                answered = true;
                return result;
            }
        }
        catch (DbException e)
        {
            failed = e;
            answered = true;
            throw;
        }
        finally
        {
            if (answered)
            {
                NoteKept(sent, failed);
            }
        }
    }

    /// <summary>
    /// The request with <paramref name="f"/> applied to each prepared
    /// statement it holds, once each: itself, a transaction's first
    /// statement, the statements of a batch.
    /// </summary>
    private static Request Prepared(Request request, Func<Request.Prepared, Request.Prepared> f)
    {
        switch (request)
        {
            case Request.Prepared p:
                return f(p);
            case Request.BeginWith b:
                {
                    Request inner = Prepared(b.Statement, f);
                    return ReferenceEquals(inner, b.Statement) ? b : b with { Statement = inner };
                }
            case Request.Explain e:
                {
                    Request inner = Prepared(e.Statement, f);
                    return ReferenceEquals(inner, e.Statement) ? e : e with { Statement = inner };
                }
            case Request.Shard { Asked: ShardRequest.BeginWith { Statement: not null } b } s:
                {
                    Request inner = Prepared(b.Statement!, f);
                    return ReferenceEquals(inner, b.Statement) ? s : s with { Asked = b with { Statement = inner } };
                }
            case Request.Batch b:
                return b with { Items = b.Items.Select(item => item with { Statement = Prepared(item.Statement, f) }).ToArray() };
            default:
                return request;
        }
    }

    /// <summary>The request with the statements the server keeps for this connection left out: their numbers are enough.</summary>
    private Request HoldBack(Request request, List<ulong> held)
    {
        if (_kept.Count == 0)
        {
            return request;
        }
        return Prepared(request, p =>
        {
            if (p.Statement is null || !_kept.Contains(p.Id))
            {
                return p;
            }
            held.Add(p.Id);
            return p with { Statement = null };
        });
    }

    /// <summary>
    /// Remembers which statements the server now keeps: those sent with a
    /// request that it took in. A request refused as it stood, before its
    /// statements were looked at, proves nothing.
    /// </summary>
    private void NoteKept(Request sent, DbException? failed)
    {
        if (!_keeps || failed?.Code is ErrorCode.Connection or ErrorCode.InvalidRequest or ErrorCode.NotPrepared or ErrorCode.Unavailable)
        {
            return;
        }
        Prepared(sent, p =>
        {
            if (p.Statement is not null)
            {
                if (_kept.Count >= RememberedStatements)
                {
                    _kept.Clear();
                }
                _kept.Add(p.Id);
            }
            return p;
        });
    }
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

    /// <summary>The connections to another database, as this pool's are made: the same address, password, role, options and TLS, or the same connector.</summary>
    public Pool Of(string database) => new(Config with { Database = database }, _connector);

    /// <summary>Whether a server has said that the database is a sharded one.</summary>
    private volatile bool _sharded;

    /// <summary>What the client keeps of the sharded database, once read: see <see cref="ShardsAsync"/>.</summary>
    private Shards? _shards;

    /// <summary>One reading of the shard map at a time.</summary>
    private readonly SemaphoreSlim _reading = new(1, 1);

    public bool Sharded => _sharded;

    /// <summary>
    /// What the client keeps of the sharded database this pool is connected
    /// to, read from the server the first time it is asked for: null if no
    /// server has said that the database is one.
    /// </summary>
    public async Task<Shards?> ShardsAsync(CancellationToken cancellationToken)
    {
        if (!_sharded)
        {
            return null;
        }
        if (Volatile.Read(ref _shards) is Shards known)
        {
            return known;
        }
        await _reading.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            if (_shards is not Shards shards)
            {
                shards = await Shards.ReadAsync(this, cancellationToken).ConfigureAwait(false);
                Volatile.Write(ref _shards, shards);
            }
            return shards;
        }
        finally
        {
            _reading.Release();
        }
    }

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
        Conn conn;
        if (_connector is not null)
        {
            ITransport transport = await _connector(cancellationToken).ConfigureAwait(false);
            conn = await Conn.OverAsync(transport, Config, cancellationToken).ConfigureAwait(false);
        }
        else
        {
            // Refused before TLS is set up, and before anything is connected to.
            Conn.CheckSocket(Config);
            if (Config.Tls is not null)
            {
                _context ??= new TlsContext(Config.Tls);
            }
            conn = await Conn.OpenAsync(Config, _context, cancellationToken).ConfigureAwait(false);
        }
        if (conn.Sharded)
        {
            _sharded = true;
        }
        return conn;
    }

    /// <summary>Where <see cref="_conflicts"/> stops rising, and from where it counts as contention.</summary>
    private const int ConflictsMost = 16;
    private const int ConflictsMany = 8;

    /// <summary>While conflicts are the rule, one transaction in this many is still run beside the others first.</summary>
    internal const int ProbeEvery = 8;

    /// <summary>How often transactions have lately conflicted on their first run: see <see cref="Contended"/>.</summary>
    private int _conflicts;

    /// <summary>Counts the transactions begun while conflicts were the rule: see <see cref="FirstRun"/>.</summary>
    private int _begunContended;

    internal int Conflicts => Volatile.Read(ref _conflicts);

    /// <summary>
    /// Notes how a transaction's first run beside other writers ended. A
    /// conflict counts for two commits, so that the count rises while more
    /// than a third of the transactions conflict. A commit counts for the
    /// transactions the run <paramref name="stoodFor"/>: one, or those that
    /// went straight to the lock around it (<see cref="FirstRun"/>).
    /// </summary>
    public void NoteFirstRun(bool conflicted, int stoodFor)
    {
        while (true)
        {
            int n = Volatile.Read(ref _conflicts);
            int next = conflicted ? Math.Min(n + 2, ConflictsMost) : Math.Max(n - stoodFor, 0);
            if (Interlocked.CompareExchange(ref _conflicts, next, n) == n)
            {
                return;
            }
        }
    }

    /// <summary>
    /// Whether conflicts have lately been the rule. A transaction that
    /// conflicts then is not run beside the others a second time, where it
    /// would conflict again: it goes straight to the write lock.
    /// </summary>
    public bool Contended => Volatile.Read(ref _conflicts) >= ConflictsMany;

    /// <summary>
    /// Whether a transaction that begins now is run beside the other
    /// writers first, and how many transactions that run then stands for:
    /// always, and for itself, unless conflicts have lately been the rule.
    /// Then one in <see cref="ProbeEvery"/> still is, so that the client
    /// goes on learning how such runs end and notices when the conflicts
    /// are over, and the others go straight to the write lock (null).
    /// </summary>
    public int? FirstRun()
    {
        if (!Contended)
        {
            return 1;
        }
        uint begun = unchecked((uint)Interlocked.Increment(ref _begunContended) - 1);
        return begun % ProbeEvery == 0 ? ProbeEvery : null;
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
        Volatile.Read(ref _shards)?.Clear();
    }
}
