// A real server for the integration tests: the `database` binary on an
// empty data directory and a free port, stopped and removed afterwards.
//
// The binary is $DATABASE_BIN if that is set, and otherwise
// target/debug/database of this repository (`cargo build -p hoie-database
// --features tls,cluster`, since the tests ask TLS of it, and holds and
// moves, which only a server built for a cluster has). With neither there, the
// tests that need a server are skipped; with DATABASE_BIN set to something
// that is not there, they fail, so that CI cannot pass by testing nothing.
//
// With DATABASE_TEST_EMBEDDED set there is no server: the same tests run
// against a directory held in this process by the package Hoie.Database
// (bindings/csharp), whose native library is built in bindings/
// (`cargo build -r -p hoie-database-c`), and the tests about what only a
// server has are skipped.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Threading.Tasks;
using Hoie.Database;
using Xunit;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

internal enum TlsMode
{
    None,
    Required,
    Optional,
}

internal sealed class Server
{
    public const string AdminPassword = "admin-password";
    public const string Password = "test-password";

    private const int FirstPort = 20_000;
    private const int Ports = 10_000;
    private static int s_given;

    public static readonly bool Embedded = !string.IsNullOrEmpty(Environment.GetEnvironmentVariable("DATABASE_TEST_EMBEDDED"));

    private readonly string _path;
    private readonly string _dir;
    private readonly TlsMode _tls;
    private readonly IReadOnlyDictionary<string, string> _environment;
    private Process? _child;
    // With DATABASE_TEST_EMBEDDED, the directory that stands in for the server.
    private Hoie.Database.Embedded? _here;

    private Server(string path, string dir, int port, TlsMode tls, IReadOnlyDictionary<string, string>? environment = null)
    {
        _path = path;
        _dir = dir;
        Port = port;
        _tls = tls;
        _environment = environment ?? new Dictionary<string, string>();
    }

    public int Port { get; }

    /// <summary>The server's own directory, which holds its data and is removed when it stops: a place for its socket or its archive.</summary>
    public string Dir => _dir;

    /// <summary>The server binary, or null if there is none to test against.</summary>
    public static string? Binary()
    {
        string? named = Environment.GetEnvironmentVariable("DATABASE_BIN");
        if (!string.IsNullOrEmpty(named))
        {
            return File.Exists(named) ? named : throw new FileNotFoundException($"DATABASE_BIN names {named}, which is not there");
        }
        string built = Path.Combine(Describe.Repository, "target", "debug", OperatingSystem.IsWindows() ? "database.exe" : "database");
        return File.Exists(built) ? built : null;
    }

    /// <summary>A file of protocol/fixtures/tls: the test authority ca.pem, the server's server.pem and server.key signed by it, and a stranger's.</summary>
    public static string Fixture(string name) => Path.Combine(Describe.Repository, "protocol", "fixtures", "tls", name);

    /// <summary>
    /// A port for a server, which is told its port before it starts. Not one
    /// the system gives when asked for any (port 0): those it also gives to
    /// every connection a client makes, so one asked for and given up could
    /// be taken again before the server bound it. These are below the range
    /// the system gives from (32768 up on Linux, 49152 up on macOS), each is
    /// given once in a process, and a process begins where its number puts it.
    /// </summary>
    private static int FreePort()
    {
        for (int tried = 0; tried < Ports; tried++)
        {
            int port = FirstPort + (int)(((long)Environment.ProcessId * 7919 + System.Threading.Interlocked.Increment(ref s_given) - 1) % Ports);
            // Something else on this machine may hold it.
            try
            {
                var probe = new TcpListener(IPAddress.Loopback, port);
                probe.Start();
                probe.Stop();
                return port;
            }
            catch (SocketException)
            {
            }
        }
        throw new InvalidOperationException($"no port between {FirstPort} and {FirstPort + Ports} is free");
    }

    private static string TempDir() => Directory.CreateTempSubdirectory("database-csharp-test-").FullName;

    /// <summary>
    /// With <paramref name="tls"/>, the server serves TLS with the fixtures'
    /// certificate, and connections in the clear only where TLS is optional.
    /// </summary>
    public static async Task<Server> StartAsync(string path, TlsMode tls = TlsMode.None) => await StartAsync(path, _ => new Dictionary<string, string>(), tls);

    /// <summary>
    /// The same with more of the server's settings: <paramref name="environment"/>
    /// is given the server's directory and port, and says what to add to its
    /// environment (DATABASE_SOCKET, DATABASE_ARCHIVE and the like).
    /// </summary>
    public static async Task<Server> StartAsync(string path, Func<(string Dir, int Port), IReadOnlyDictionary<string, string>> environment, TlsMode tls = TlsMode.None)
    {
        string dir = TempDir();
        int port = FreePort();
        var server = new Server(path, dir, port, tls, environment((dir, port)));
        await server.RunAsync();
        return server;
    }

    /// <summary>No server: the directory of one, held in this process by the package Hoie.Database.</summary>
    public static async Task<Server> HoldAsync()
    {
        var server = new Server("", TempDir(), 0, TlsMode.None);
        server._here = await Hoie.Database.Embedded.OpenAsync(Path.Combine(server._dir, "data"));
        return server;
    }

    private void Environ(ProcessStartInfo start)
    {
        start.Environment["DATABASE_ADMIN_PASSWORD"] = AdminPassword;
        start.Environment["DATABASE_DATA"] = Path.Combine(_dir, "data");
        start.Environment["DATABASE_LISTEN"] = $"127.0.0.1:{Port}";
        if (_tls != TlsMode.None)
        {
            start.Environment["DATABASE_TLS_CERT"] = Fixture("server.pem");
            start.Environment["DATABASE_TLS_KEY"] = Fixture("server.key");
            start.Environment["DATABASE_TLS"] = _tls == TlsMode.Required ? "required" : "optional";
        }
        foreach ((string key, string value) in _environment)
        {
            start.Environment[key] = value;
        }
    }

    private async Task RunAsync()
    {
        string log = Path.Combine(_dir, "server.log");
        var start = new ProcessStartInfo("/bin/sh")
        {
            UseShellExecute = false,
        };
        // The server's output goes to a file, where the shell puts it, so
        // that nothing here has to keep reading it.
        start.ArgumentList.Add("-c");
        start.ArgumentList.Add("exec \"$0\" serve >>\"$1\" 2>&1");
        start.ArgumentList.Add(_path);
        start.ArgumentList.Add(log);
        Environ(start);
        _child = Process.Start(start)!;
        var deadline = Stopwatch.StartNew();
        while (true)
        {
            try
            {
                (await AdminAsync()).Close();
                return;
            }
            catch (DbException e)
            {
                if (_child.HasExited || deadline.Elapsed > TimeSpan.FromSeconds(60))
                {
                    await StopProcessAsync();
                    string output = File.Exists(log) ? await File.ReadAllTextAsync(log) : "";
                    throw new InvalidOperationException($"the server did not start: {e.Message}; its log:\n{output}");
                }
                await Task.Delay(50);
            }
        }
    }

    /// <summary>
    /// Over TLS, verified against the fixtures' authority, if the server
    /// serves it (or as exactly the certificate it was given instead of
    /// server.pem); <paramref name="tls"/> says otherwise, and
    /// <see cref="NoTls"/> is in the clear.
    /// </summary>
    public Config Config(string database = "", string password = Password, Tls? tls = null) =>
        new Config("127.0.0.1", Port, database, database == "" ? AdminPassword : password)
        {
            Tls = ReferenceEquals(tls, NoTls) ? null : tls ?? (_tls == TlsMode.None ? null : _environment.TryGetValue("DATABASE_TLS_CERT", out string? certificate) ? new Tls(Cert: certificate) : new Tls(Fixture("ca.pem"))),
        };

    /// <summary>Given to <see cref="Config"/> for a connection in the clear to a server that serves TLS.</summary>
    public static readonly Tls NoTls = new();

    /// <summary>A client with the administrator's password, on no database.</summary>
    public Task<DbClient> AdminAsync() => _here is not null ? _here.AdminAsync() : DbClient.ConnectAsync(Config());

    /// <summary>
    /// A client on the named database, which is created if it is not there
    /// yet. <paramref name="settings"/> changes its configuration; held in
    /// this process, only the pool's size and the two times are taken from it.
    /// </summary>
    public async Task<DbClient> ClientAsync(string database, Func<Config, Config>? settings = null)
    {
        settings ??= config => config;
        if (_here is not null)
        {
            Config wanted = settings(new Config(""));
            return await _here.DatabaseAsync(database, new Settings { PoolSize = wanted.PoolSize, StatementTimeout = wanted.StatementTimeout, LockWait = wanted.LockWait });
        }
        await using (DbClient admin = await AdminAsync())
        {
            await admin.Admin.CreateDatabaseIfNotExistsAsync(database, Password);
        }
        return await DbClient.ConnectAsync(settings(Config(database)));
    }

    private async Task StopProcessAsync()
    {
        Process? child = _child;
        if (child is null || child.HasExited)
        {
            return;
        }
        // The shell has become the server: this is the server's own process.
        using (var term = Process.Start("kill", ["-TERM", child.Id.ToString(System.Globalization.CultureInfo.InvariantCulture)]))
        {
            await term.WaitForExitAsync();
        }
        Task exited = child.WaitForExitAsync();
        if (await Task.WhenAny(exited, Task.Delay(TimeSpan.FromSeconds(30))) != exited)
        {
            child.Kill();
            await exited;
        }
    }

    /// <summary>Stops the server and starts it again on the same files and port: every connection made before is closed.</summary>
    public async Task RestartAsync()
    {
        await StopProcessAsync();
        await RunAsync();
    }

    public async Task StopAsync()
    {
        if (_here is not null)
        {
            await _here.CloseAsync();
        }
        else
        {
            await StopProcessAsync();
        }
        try
        {
            Directory.Delete(_dir, recursive: true);
        }
        catch (IOException)
        {
        }
    }
}

/// <summary>
/// The server the tests of a class share, and the clients they open. Its
/// tests are skipped where there is nothing to test against, and fail where
/// DATABASE_BIN names nothing.
/// </summary>
public sealed class ServerFixture : IAsyncLifetime
{
    private const string NoBinary = "no server binary: run `cargo build -p hoie-database --features tls,cluster`, or set DATABASE_BIN";
    private const string NoServer = "only a server has this, and with DATABASE_TEST_EMBEDDED there is none";

    private readonly List<DbClient> _opened = [];
    private Server? _server;

    internal string? Path { get; private set; }

    internal Server Server => _server ?? throw new InvalidOperationException("no server");

    public async ValueTask InitializeAsync()
    {
        Path = Server.Binary();
        if (Server.Embedded)
        {
            _server = await Server.HoldAsync();
        }
        else if (Path is not null)
        {
            _server = await Server.StartAsync(Path);
        }
    }

    public async ValueTask DisposeAsync()
    {
        foreach (DbClient client in _opened)
        {
            client.Close();
        }
        if (_server is not null)
        {
            await _server.StopAsync();
        }
    }

    /// <summary>Skips the test where there is no server and no directory to test against.</summary>
    internal static void NeedAny()
    {
        if (!Server.Embedded && Server.Binary() is null)
        {
            Assert.Skip(NoBinary);
        }
    }

    /// <summary>Skips the test where there is no server: what only a server has (passwords and roles, TLS, a dump, a restart, the frames on its socket).</summary>
    internal static string NeedServer()
    {
        if (Server.Embedded)
        {
            Assert.Skip(NoServer);
        }
        return Server.Binary() ?? throw SkipException(NoBinary);
    }

    private static Exception SkipException(string reason)
    {
        Assert.Skip(reason);
        return new InvalidOperationException(reason);
    }

    internal DbClient Keep(DbClient client)
    {
        lock (_opened)
        {
            _opened.Add(client);
        }
        return client;
    }
}
