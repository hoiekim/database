// A real server for the integration tests: the `database` binary on an
// empty data directory and a free port, stopped and removed afterwards.
//
// The binary is `$DATABASE_BIN` if that is set, and otherwise
// `target/debug/database` of this repository, built with TLS, which the
// tests ask of it (`cargo build --features tls,cluster -p hoie-database`;
// without `cluster` the tests of what only a cluster's server does are
// skipped). With
// neither there, the tests that need a server are skipped; with
// `DATABASE_BIN` set to something that is not there, they fail, so that
// CI cannot pass by testing nothing.
//
// With `DATABASE_TEST_EMBEDDED` set there is no server: the same tests run
// against a directory held in this process by `HoieDatabase`, and the
// tests about what only a server has are skipped. The manifest adds
// `HoieDatabase` to this target only when that variable is set as the
// package is built, so it must be set for the build as well as the run.

import Foundation
import XCTest
@testable import HoieDatabaseClient
#if canImport(Glibc)
import Glibc
#elseif canImport(Darwin)
import Darwin
#endif
#if HOIE_DATABASE_EMBEDDED
import HoieDatabase
#endif

let embeddedRun: Bool = !(ProcessInfo.processInfo.environment["DATABASE_TEST_EMBEDDED"] ?? "").isEmpty

/// Why a test about what only a server has does not run.
let serverAlone = "only a server has this, and with DATABASE_TEST_EMBEDDED there is none"

let adminPassword = "admin-password"
let testPassword = "test-password"

/// The setting a test changes on a client: what the Python tests pass as
/// keyword arguments.
struct Settings {
    var poolSize: Int? = nil
    var statementTimeout: Double? = nil
}

/// Where the integration tests run: a server, or a directory held here.
protocol Backend: AnyObject {
    /// A client with the administrator's password, on no database.
    func admin() throws -> Client
    /// A client on the named database, which is created if it is not
    /// there yet.
    func client(_ database: String, _ settings: Settings) throws -> Client
    func stop()
}

/// A test that cannot run here, with the reason: thrown as `XCTSkip`
/// from each test that needs it.
struct Unavailable: Error {
    let reason: String
}

/// The server binary, nil when there is none to test with.
func serverBinary() throws -> URL? {
    if let named = ProcessInfo.processInfo.environment["DATABASE_BIN"], !named.isEmpty {
        guard FileManager.default.fileExists(atPath: named) else {
            throw Unavailable(reason: "DATABASE_BIN names \(named), which is not there")
        }
        return URL(fileURLWithPath: named)
    }
    let built = repository.appendingPathComponent("target/debug/database")
    return FileManager.default.fileExists(atPath: built.path) ? built : nil
}

/// A file of `protocol/fixtures/tls`.
func tlsFixture(_ name: String) -> String {
    return repository.appendingPathComponent("protocol/fixtures/tls/\(name)").path
}

private func newDirectory() throws -> URL {
    let url = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("database-swift-test-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

private let firstPort = 20_000
private let ports = 10_000
private var portsGiven = 0
private let portLock = NSLock()

private func portIsFree(_ port: Int) -> Bool {
    #if canImport(Glibc)
    let fd = socket(AF_INET, Int32(SOCK_STREAM.rawValue), 0)
    #else
    let fd = socket(AF_INET, SOCK_STREAM, 0)
    #endif
    if fd < 0 {
        return false
    }
    defer {
        close(fd)
    }
    var address = sockaddr_in()
    #if canImport(Darwin)
    address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    #endif
    address.sin_family = sa_family_t(AF_INET)
    address.sin_port = UInt16(port).bigEndian
    address.sin_addr.s_addr = inet_addr("127.0.0.1")
    let bound: Int32 = withUnsafePointer(to: &address) { pointer -> Int32 in
        return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
            return bind(fd, raw, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    return bound == 0
}

/// A port for a server, which is told its port before it starts. Not one
/// the system gives when asked for any (port 0): those it also gives to
/// every connection a client makes, so one asked for and given up could
/// be taken again before the server bound it. These are below the range
/// the system gives from, each is given once in a process, and a process
/// begins where its number puts it.
func freePort() throws -> Int {
    portLock.lock()
    defer { portLock.unlock() }
    let pid = Int(ProcessInfo.processInfo.processIdentifier)
    for _ in 0..<ports {
        let port = firstPort + (pid * 7919 + portsGiven) % ports
        portsGiven += 1
        if portIsFree(port) {
            return port
        }
    }
    throw Unavailable(reason: "no port between \(firstPort) and \(firstPort + ports) is free")
}

/// What a server of a test's own is started with, beside its data
/// directory and port.
struct ServerOptions {
    /// "required" or "optional": the server serves TLS with the fixtures'
    /// certificate, and connections in the clear only where TLS is
    /// optional.
    var tls: String? = nil
    /// The certificate the server serves TLS with: `<name>.pem` and its
    /// key `<name>.key`, of the fixtures, or where `name` is a path, there.
    var certificate = "server"
    /// The server listens on a Unix domain socket too (`socketPath`).
    var socket = false
    /// The server keeps an archive (`DATABASE_ARCHIVE`), in its directory.
    var archive = false
    /// The server is the one server of a cluster, whose catalog and
    /// archive are in its directory. Only a server built with `cluster`
    /// starts so.
    var cluster = false

    /// The file of the certificate's, or of its key with `key`.
    func certificateFile(key: Bool = false) -> String {
        let file = "\(certificate).\(key ? "key" : "pem")"
        return certificate.hasPrefix("/") ? file : tlsFixture(file)
    }
}

final class Server: Backend {
    let options: ServerOptions
    let binary: URL
    let directory: URL
    let port: Int
    private var process: Process? = nil

    var tls: String? {
        return options.tls
    }

    /// The Unix domain socket the server listens on, with
    /// `ServerOptions.socket`: short, as a socket's path must be.
    var socketPath: String {
        return "/tmp/database-swift-\(ProcessInfo.processInfo.processIdentifier)-\(port).sock"
    }

    convenience init(tls: String? = nil) throws {
        try self.init(ServerOptions(tls: tls))
    }

    init(_ options: ServerOptions) throws {
        guard let binary = try serverBinary() else {
            throw Unavailable(reason: "no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN")
        }
        self.options = options
        self.binary = binary
        self.directory = try newDirectory()
        self.port = try freePort()
        try start()
    }

    private func environment() -> [String: String] {
        var environment = ProcessInfo.processInfo.environment
        environment["DATABASE_ADMIN_PASSWORD"] = adminPassword
        environment["DATABASE_DATA"] = directory.appendingPathComponent("data").path
        environment["DATABASE_LISTEN"] = "127.0.0.1:\(port)"
        if let tls = tls {
            environment["DATABASE_TLS_CERT"] = options.certificateFile()
            environment["DATABASE_TLS_KEY"] = options.certificateFile(key: true)
            environment["DATABASE_TLS"] = tls
        }
        if options.socket {
            environment["DATABASE_SOCKET"] = socketPath
        }
        if options.archive || options.cluster {
            environment["DATABASE_ARCHIVE"] = directory.appendingPathComponent("archive").path
        }
        if options.cluster {
            environment["DATABASE_CLUSTER"] = directory.appendingPathComponent("cluster").path
            environment["DATABASE_NODE"] = "127.0.0.1:\(port)"
        }
        return environment
    }

    private var logPath: String {
        return directory.appendingPathComponent("server.log").path
    }

    private func start() throws {
        if !FileManager.default.fileExists(atPath: logPath) {
            FileManager.default.createFile(atPath: logPath, contents: nil)
        }
        guard let log = FileHandle(forWritingAtPath: logPath) else {
            throw Unavailable(reason: "cannot write \(logPath)")
        }
        log.seekToEndOfFile()
        let process = Process()
        process.executableURL = binary
        process.arguments = ["serve"]
        process.environment = environment()
        process.standardOutput = log
        process.standardError = log
        try process.run()
        self.process = process
        let deadline = Date().addingTimeInterval(60)
        while true {
            do {
                try admin().close()
                return
            } catch is DbError {
                if !process.isRunning || Date() > deadline {
                    // Read before `stop`, which deletes the directory the
                    // log is in.
                    let said = readLog()
                    stop()
                    throw Unavailable(reason: "the server did not start; its log:\n\(said)")
                }
                usleep(50_000)
            }
        }
    }

    func readLog() -> String {
        guard let data = FileManager.default.contents(atPath: logPath) else {
            return ""
        }
        return String(decoding: data, as: UTF8.self)
    }

    /// The configuration of a client in the clear: of the administrator
    /// without a database.
    func config(_ database: String = "", password: String = testPassword) -> Config {
        return Config(host: "127.0.0.1", port: port, database: database, password: database.isEmpty ? adminPassword : password)
    }

    /// The same under TLS, the server verified against the fixtures'
    /// authority; or, for another certificate than `server`'s, trusted
    /// for being exactly the one it serves.
    func tlsConfig(_ database: String = "", password: String = testPassword) -> Config {
        var config = self.config(database, password: password)
        config.tls = options.certificate == "server" ? Tls.authority(tlsFixture("ca.pem")) : Tls.certificate(options.certificateFile())
        return config
    }

    /// The configuration the tests use: under TLS where the server
    /// requires it, else in the clear.
    func usual(_ database: String = "", password: String = testPassword) -> Config {
        return tls == "required" ? tlsConfig(database, password: password) : config(database, password: password)
    }

    func admin() throws -> Client {
        return try Client.connect(usual())
    }

    func client(_ database: String, _ settings: Settings) throws -> Client {
        let admin = try self.admin()
        try admin.admin.createDatabaseIfNotExists(database, password: testPassword)
        admin.close()
        var config = self.usual(database)
        if let poolSize = settings.poolSize {
            config.poolSize = poolSize
        }
        if let statementTimeout = settings.statementTimeout {
            config.statementTimeout = statementTimeout
        }
        return try Client.connect(config)
    }

    /// Runs `database role <arguments>` against this server: this client
    /// does not send the requests that make a role or grant it anything.
    /// `password` is the new role's, for `create`.
    func role(_ arguments: [String], password: String = "") throws {
        var environment = self.environment()
        environment["DATABASE_PASSWORD"] = password
        let process = Process()
        process.executableURL = binary
        process.arguments = ["role"] + arguments
        process.environment = environment
        let errors = Pipe()
        process.standardError = errors
        process.standardOutput = FileHandle.nullDevice
        try process.run()
        let said = errors.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        if process.terminationStatus != 0 {
            let message = String(decoding: said, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            throw Unavailable(reason: "database role \(arguments.joined(separator: " ")) failed: \(message)")
        }
    }

    private func stopProcess() {
        guard let process = process, process.isRunning else {
            return
        }
        process.terminate()
        let deadline = Date().addingTimeInterval(30)
        while process.isRunning && Date() < deadline {
            usleep(20_000)
        }
        if process.isRunning {
            kill(process.processIdentifier, SIGKILL)
        }
        process.waitUntilExit()
    }

    /// Stops the server and starts it again on the same files and port:
    /// every connection made before is closed.
    func restart() throws {
        stopProcess()
        try start()
    }

    func stop() {
        stopProcess()
        try? FileManager.default.removeItem(at: directory)
        if options.socket {
            try? FileManager.default.removeItem(atPath: socketPath)
        }
    }
}

#if HOIE_DATABASE_EMBEDDED
/// No server: the directory of one, held in this process by
/// `HoieDatabase`.
final class InProcess: Backend {
    let directory: URL
    let here: Embedded

    init() throws {
        directory = try newDirectory()
        here = try Embedded.open(directory.appendingPathComponent("data").path)
    }

    func admin() throws -> Client {
        return try here.admin()
    }

    func client(_ database: String, _ settings: Settings) throws -> Client {
        return try here.database(database, poolSize: settings.poolSize, statementTimeout: settings.statementTimeout)
    }

    func stop() {
        try? here.close()
        try? FileManager.default.removeItem(at: directory)
    }
}
#endif

private func openShared() -> Result<Backend, Error> {
    do {
        if embeddedRun {
            #if HOIE_DATABASE_EMBEDDED
            return .success(try InProcess())
            #else
            return .failure(NSError(domain: "HoieDatabaseClientTests", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "DATABASE_TEST_EMBEDDED is set, but these tests were built without it: build them with it set",
            ]))
            #endif
        }
        return .success(try Server())
    } catch {
        return .failure(error)
    }
}

/// The server, or the held directory, that every test shares: started by
/// the first test that asks for it, and stopped as the process ends.
private let shared: Result<Backend, Error> = {
    let opened = openShared()
    if case .success = opened {
        atexit {
            stopShared()
        }
    }
    return opened
}()

private func stopShared() {
    if case .success(let backend) = shared {
        backend.stop()
    }
}

/// The shared backend; a test that cannot have one is skipped, or fails
/// where the reason is a mistake rather than a missing binary.
func sharedBackend() throws -> Backend {
    switch shared {
    case .success(let backend):
        return backend
    case .failure(let error):
        if let unavailable = error as? Unavailable, unavailable.reason.hasPrefix("no server binary") {
            throw XCTSkip(unavailable.reason)
        }
        throw error
    }
}

/// A server of a test's own, skipped where there is no binary.
func ownServer(tls: String? = nil) throws -> Server {
    return try ownServer(ServerOptions(tls: tls))
}

func ownServer(_ options: ServerOptions) throws -> Server {
    do {
        return try Server(options)
    } catch let unavailable as Unavailable where unavailable.reason.hasPrefix("no server binary") {
        throw XCTSkip(unavailable.reason)
    }
}

/// Why a test of what only a server built with `cluster` does is skipped.
let notCluster = "the server was built without `cluster`"

/// Whether an error is the answer of a server built without `cluster`
/// to a request only such a server serves.
func builtWithoutCluster(_ error: Error) -> Bool {
    return (error as? DbError)?.message.contains("built without `cluster`") ?? false
}

/// What the threads of a test hand back, under a lock.
final class Collected<T> {
    private let lock = NSLock()
    private var items: [T] = []

    func add(_ item: T) {
        lock.lock()
        items.append(item)
        lock.unlock()
    }

    var all: [T] {
        lock.lock()
        defer {
            lock.unlock()
        }
        return items
    }
}

/// Each test gets a database of its own on the shared backend.
class IntegrationCase: XCTestCase {
    var backend: Backend!
    var dbName: String = ""
    var db: Client!

    override func setUpWithError() throws {
        try super.setUpWithError()
        backend = try sharedBackend()
        dbName = "t_" + String(UUID().uuidString.lowercased().replacingOccurrences(of: "-", with: "").prefix(12))
        db = try backend.client(dbName, Settings())
        let made: Client = db
        addTeardownBlock {
            made.close()
        }
    }

    /// The shared server, for a test about what only a server has.
    func server() throws -> Server {
        guard let server = backend as? Server else {
            throw XCTSkip(serverAlone)
        }
        return server
    }

    /// A second client on this test's database, closed when it ends.
    func another(_ settings: Settings = Settings()) throws -> Client {
        let client = try backend.client(dbName, settings)
        addTeardownBlock {
            client.close()
        }
        return client
    }

    /// The error `call` throws, which must have the expected code.
    @discardableResult
    func code<T>(_ expected: ErrorCode, file: StaticString = #filePath, line: UInt = #line, _ call: () throws -> T) -> DbError? {
        do {
            let value = try call()
            XCTFail("expected \(expected), got \(value)", file: file, line: line)
            return nil
        } catch let error as DbError {
            XCTAssertEqual(error.code, expected, "\(error)", file: file, line: line)
            return error
        } catch {
            XCTFail("expected \(expected), got \(error)", file: file, line: line)
            return nil
        }
    }
}
