// Prepared statements, transactions begun with their first statement,
// batches, explain, roles, the archive, moving and holding a database, a
// cluster's attach and detach, a sharded database, the Unix domain socket
// and TLS: against a real server, or the directory held here where it has
// them too.

import Foundation
import XCTest
@testable import HoieDatabaseClient
#if canImport(Glibc)
import Glibc
#elseif canImport(Darwin)
import Darwin
#endif

/// The error `call` throws, which must have the expected code.
@discardableResult
func failure<T>(_ expected: ErrorCode, file: StaticString = #filePath, line: UInt = #line, _ call: () throws -> T) -> DbError? {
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

/// A path as it goes in a URL's settings.
func percent(_ text: String) -> String {
    return text.addingPercentEncoding(withAllowedCharacters: .alphanumerics) ?? text
}

private func numbers() -> TableDef {
    return TableDef("t").column(ColumnDef("id", .int)).primaryKey(["id"])
}

private func ids(_ db: Db, _ table: String = "t") throws -> [Value] {
    return try db.query(Query.table(table).planned().orderBy(col("id"))).column("id")
}

private func events() -> TableDef {
    return TableDef("events").column(ColumnDef("id", .int)).column(ColumnDef("body", .text).defaultValue("")).primaryKey(["id"])
}

#if os(Linux)
private let forwardedStream = Int32(SOCK_STREAM.rawValue)
#else
private let forwardedStream = SOCK_STREAM
#endif

/// Why a forwarder could not be set up.
private struct ForwarderError: Error {
    let message: String
}

/// A socket that fails a write to a closed peer with EPIPE instead of a
/// signal: on Linux each send says so (`MSG_NOSIGNAL`).
private func noSignal(_ fd: Int32) {
    #if canImport(Darwin)
    var one: Int32 = 1
    _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
    #endif
}

/// 127.0.0.1 at `port`.
private func loopback(_ port: Int) -> sockaddr_in {
    var address = sockaddr_in()
    #if canImport(Darwin)
    address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    #endif
    address.sin_family = sa_family_t(AF_INET)
    address.sin_port = UInt16(port).bigEndian
    address.sin_addr.s_addr = inet_addr("127.0.0.1")
    return address
}

/// Copies what `source` sends to `target` until `limit` bytes have gone,
/// either end closes, or a call fails.
private func carry(from source: Int32, to target: Int32, limit: Int) {
    var buffer = [UInt8](repeating: 0, count: 8192)
    var carried = 0
    while carried < limit {
        let n: Int = buffer.withUnsafeMutableBytes { raw -> Int in
            return recv(source, raw.baseAddress, raw.count, 0)
        }
        if n < 0 && errno == EINTR {
            continue
        }
        if n <= 0 {
            return
        }
        var sent = 0
        while sent < n {
            let m: Int = buffer.withUnsafeBytes { raw -> Int in
                let start = raw.baseAddress!.advanced(by: sent)
                #if os(Linux)
                return send(target, start, n - sent, Int32(MSG_NOSIGNAL))
                #else
                return send(target, start, n - sent, 0)
                #endif
            }
            if m < 0 && errno == EINTR {
                continue
            }
            if m <= 0 {
                return
            }
            sent += m
        }
        carried += n
    }
}

/// Forwards one connection to the server at `onward`: what the server
/// sends goes back as it comes, and what the client sends goes on until
/// `limit` bytes of it have, when both ways are closed, as a network cut
/// leaves them.
private func forward(_ client: Int32, to onward: Int, cuttingAfter limit: Int) {
    let server = socket(AF_INET, forwardedStream, 0)
    if server < 0 {
        close(client)
        return
    }
    var address = loopback(onward)
    let connected: Int32 = withUnsafePointer(to: &address) { pointer -> Int32 in
        return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
            return connect(server, raw, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    if connected != 0 {
        close(server)
        close(client)
        return
    }
    noSignal(client)
    noSignal(server)
    let back = DispatchSemaphore(value: 0)
    DispatchQueue.global().async {
        carry(from: server, to: client, limit: Int.max)
        back.signal()
    }
    carry(from: client, to: server, limit: limit)
    // Both ways closed, which also ends the copy back.
    _ = shutdown(client, Int32(SHUT_RDWR))
    _ = shutdown(server, Int32(SHUT_RDWR))
    back.wait()
    close(client)
    close(server)
}

/// A TCP forwarder on 127.0.0.1 to a server's port, which cuts each
/// connection once it has carried `limit` bytes to the server.
private final class CuttingForwarder {
    let port: Int
    private let lock = NSLock()
    private var stopped = false

    init(to onward: Int, cuttingAfter limit: Int) throws {
        let listener = socket(AF_INET, forwardedStream, 0)
        if listener < 0 {
            throw ForwarderError(message: String(cString: strerror(errno)))
        }
        var address = loopback(0)
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let bound: Int32 = withUnsafeMutablePointer(to: &address) { pointer -> Int32 in
            return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
                if bind(listener, raw, length) != 0 {
                    return -1
                }
                return getsockname(listener, raw, &length)
            }
        }
        if bound != 0 || listen(listener, 16) != 0 {
            let why = String(cString: strerror(errno))
            close(listener)
            throw ForwarderError(message: why)
        }
        port = Int(UInt16(bigEndian: address.sin_port))
        DispatchQueue.global().async {
            while !self.isStopped {
                var entry = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
                if poll(&entry, 1, 50) <= 0 {
                    continue
                }
                let client = accept(listener, nil, nil)
                if client < 0 {
                    continue
                }
                DispatchQueue.global().async {
                    forward(client, to: onward, cuttingAfter: limit)
                }
            }
            close(listener)
        }
    }

    private var isStopped: Bool {
        lock.lock()
        defer {
            lock.unlock()
        }
        return stopped
    }

    /// Takes no more connections.
    func stop() {
        lock.lock()
        stopped = true
        lock.unlock()
    }
}

/// Reads exactly `count` bytes from `fd`; nil if it closes first.
private func receive(_ fd: Int32, _ count: Int) -> [UInt8]? {
    var out = [UInt8](repeating: 0, count: count)
    var got = 0
    while got < count {
        let n: Int = out.withUnsafeMutableBytes { raw -> Int in
            return recv(fd, raw.baseAddress!.advanced(by: got), count - got, 0)
        }
        if n < 0 && errno == EINTR {
            continue
        }
        if n <= 0 {
            return nil
        }
        got += n
    }
    return out
}

/// Sends all of `bytes` to `fd`; false if a call fails.
private func sendAll(_ fd: Int32, _ bytes: [UInt8]) -> Bool {
    var sent = 0
    while sent < bytes.count {
        let m: Int = bytes.withUnsafeBytes { raw -> Int in
            let start = raw.baseAddress!.advanced(by: sent)
            #if os(Linux)
            return send(fd, start, bytes.count - sent, Int32(MSG_NOSIGNAL))
            #else
            return send(fd, start, bytes.count - sent, 0)
            #endif
        }
        if m < 0 && errno == EINTR {
            continue
        }
        if m <= 0 {
            return false
        }
        sent += m
    }
    return true
}

/// A TCP forwarder on 127.0.0.1 to a server's port, which counts the
/// requests each database is sent after the greeting.
private final class CountingForwarder {
    let port: Int
    private let lock = NSLock()
    private var stopped = false
    private var asked: [String: Int] = [:]

    init(to onward: Int) throws {
        let listener = socket(AF_INET, forwardedStream, 0)
        if listener < 0 {
            throw ForwarderError(message: String(cString: strerror(errno)))
        }
        var address = loopback(0)
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let bound: Int32 = withUnsafeMutablePointer(to: &address) { pointer -> Int32 in
            return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
                if bind(listener, raw, length) != 0 {
                    return -1
                }
                return getsockname(listener, raw, &length)
            }
        }
        if bound != 0 || listen(listener, 16) != 0 {
            let why = String(cString: strerror(errno))
            close(listener)
            throw ForwarderError(message: why)
        }
        port = Int(UInt16(bigEndian: address.sin_port))
        DispatchQueue.global().async {
            while !self.isStopped {
                var entry = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
                if poll(&entry, 1, 50) <= 0 {
                    continue
                }
                let client = accept(listener, nil, nil)
                if client < 0 {
                    continue
                }
                DispatchQueue.global().async {
                    self.forward(client, to: onward)
                }
            }
            close(listener)
        }
    }

    private var isStopped: Bool {
        lock.lock()
        defer {
            lock.unlock()
        }
        return stopped
    }

    /// Takes no more connections.
    func stop() {
        lock.lock()
        stopped = true
        lock.unlock()
    }

    /// How many requests each of `databases` was sent.
    func of(_ databases: [String]) -> [Int] {
        lock.lock()
        defer {
            lock.unlock()
        }
        return databases.map { asked[$0] ?? 0 }
    }

    private func forward(_ client: Int32, to onward: Int) {
        let server = socket(AF_INET, forwardedStream, 0)
        if server < 0 {
            close(client)
            return
        }
        var address = loopback(onward)
        let connected: Int32 = withUnsafePointer(to: &address) { pointer -> Int32 in
            return pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { raw -> Int32 in
                return connect(server, raw, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        if connected != 0 {
            close(server)
            close(client)
            return
        }
        noSignal(client)
        noSignal(server)
        let back = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            carry(from: server, to: client, limit: Int.max)
            back.signal()
        }
        var database: String? = nil
        while let length = receive(client, 4) {
            let size = Int(length[0]) | Int(length[1]) << 8 | Int(length[2]) << 16 | Int(length[3]) << 24
            guard size > 0, let payload = receive(client, size) else {
                break
            }
            if database == nil {
                // The greeting: its timeout_ms, its tag, the version, then
                // the database.
                let r = Reader(payload)
                _ = try? r.varint()
                _ = try? r.u8()
                _ = try? r.u32()
                database = (try? r.text()) ?? ""
            } else if let database = database {
                lock.lock()
                asked[database, default: 0] += 1
                lock.unlock()
            }
            // In one piece, which a small write after another would not be
            // until the first was answered.
            if !sendAll(server, length + payload) {
                break
            }
        }
        _ = shutdown(client, Int32(SHUT_RDWR))
        _ = shutdown(server, Int32(SHUT_RDWR))
        back.wait()
        close(client)
        close(server)
    }
}

/// Tests that start servers of their own.
class OwnServerCase: XCTestCase {
    func own(_ options: ServerOptions = ServerOptions()) throws -> Server {
        if embeddedRun {
            throw XCTSkip(serverAlone)
        }
        let server: Server
        do {
            server = try ownServer(options)
        } catch let unavailable as Unavailable where unavailable.reason.contains("built without `cluster`") {
            throw XCTSkip(notCluster)
        }
        addTeardownBlock {
            server.stop()
        }
        return server
    }

    /// A client of `server`'s administrator, closed when the test ends.
    func admin(_ server: Server) throws -> Client {
        let admin = try server.admin()
        addTeardownBlock {
            admin.close()
        }
        return admin
    }
}

final class PreparedTests: IntegrationCase {
    func testAPreparedStatementRunsWithTheValuesItIsGiven() throws {
        try db.createTable(users())
        let add = Prepared(Insert.into("users").set("name", param(0)).set("age", param(1)).returning(["name"]))
        for (name, age) in [("ann", 30), ("bob", 40), ("cy", 50)] {
            XCTAssertEqual(try db.execute(add, [name, age]).column(at: 0), [.text(name)])
        }
        let byName = Prepared(Query.table("users").planned().filter(col("name").eq(param(0))).columns(["age"]))
        XCTAssertEqual(try db.execute(byName, ["bob"]).column(at: 0), [.int(40)])
        XCTAssertEqual(try db.execute(byName, ["cy"]).column(at: 0), [.int(50)])
        XCTAssertEqual(try db.execute(byName, ["nobody"]).count, 0)
        // Too few values is the statement's error, and the connection
        // goes on.
        code(.invalidRequest) { try self.db.execute(byName, []) }
        XCTAssertEqual(try db.execute(byName, ["ann"]).column(at: 0), [.int(30)])

        // In a transaction, as its first statement or later, and in a
        // batch.
        try db.exclusive { tx in
            XCTAssertEqual(try tx.execute(byName, ["ann"]).column(at: 0), [.int(30)])
            _ = try tx.execute(add, ["dee", 60])
        }
        let found = try db.read { tx in
            try tx.execute(byName, ["dee"]).column(at: 0)
        }
        XCTAssertEqual(found, [.int(60)])
        let results = try db.batch(Batch().addPrepared(add, ["eve", 70]).addPrepared(byName, ["eve"]))
        XCTAssertEqual(results.count, 2)
        XCTAssertEqual(results[1].column(at: 0), [.int(70)])
        let update = Prepared(Update.table("users").planned().filter(col("name").eq(param(0))).set("age", col("age").add(param(1))))
        XCTAssertEqual(try db.execute(update, ["ann", 1]).affected, 1)
        let delete = Prepared(Delete.from("users").planned().filter(col("age").ge(param(0))))
        XCTAssertEqual(try db.execute(delete, [60]).affected, 2)
        XCTAssertEqual(try db.query(Query.table("users").planned().orderBy(col("name")).columns(["age"])).column(at: 0), [.int(31), .int(40), .int(50)])
    }

    /// A connection keeps 256 statements: the one used longest ago makes
    /// way, and is sent again when next used, which the caller does not
    /// see.
    func testAStatementTheServerLetGoOfIsSentAgain() throws {
        try db.createTable(numbers())
        _ = try db.insert(Insert.into("t").set("id", 1))
        let single = try another(Settings(poolSize: 1))
        let first = Prepared(Query.table("t").key([param(0)]))
        XCTAssertEqual(try ids(single), [.int(1)])
        XCTAssertEqual(try single.execute(first, [1]).column("id"), [.int(1)])
        for n in 0..<300 {
            _ = try single.execute(Prepared(Query.table("t").key([param(0)])), [n])
        }
        XCTAssertEqual(try single.execute(first, [1]).column("id"), [.int(1)])
        try single.exclusive { tx in
            XCTAssertEqual(try tx.execute(first, [1]).count, 1)
        }
    }
}

final class BeginWithTests: IntegrationCase {
    /// A transaction begins on the server with its first statement: one
    /// beside the others holds nobody up, one alone (no runs beside the
    /// others) holds the write lock from that statement, and neither
    /// holds anything before it.
    func testATransactionHoldsTheWriteLockFromItsFirstStatementOnlyWhenAlone() throws {
        let server = try self.server()
        try db.createTable(numbers())
        try db.createTable(TableDef("u").column(ColumnDef("id", .int)).primaryKey(["id"]))
        var aloneConfig = server.config(dbName)
        aloneConfig.optimisticRuns = 0
        let alone = try Client.connect(aloneConfig)
        var hastyConfig = server.config(dbName)
        hastyConfig.lockWait = 0.2
        let hasty = try Client.connect(hastyConfig)
        defer {
            alone.close()
            hasty.close()
        }
        // A writer that waits a fifth of a second for the write lock.
        func write(_ id: Int) throws {
            try hasty.exclusive { tx in
                _ = try tx.insert(Insert.into("u").set("id", id))
            }
        }
        try db.transaction { tx in
            _ = try tx.query(Query.table("t").planned())
            try write(1)
        }
        try alone.transaction { tx in
            _ = try tx.query(Query.table("t").planned())
            XCTAssertThrowsError(try write(2)) { error in
                XCTAssertEqual((error as? DbError)?.code, .lockTimeout, "\(error)")
            }
        }
        try alone.transaction { tx in
            try write(3)
            _ = try tx.insert(Insert.into("t").set("id", 1))
        }
        try alone.exclusive { _ in
            try write(4)
        }
        XCTAssertEqual(try ids(db, "u"), [.int(1), .int(3), .int(4)])
        XCTAssertEqual(try ids(db), [.int(1)])
    }

    /// A first statement that fails still began the transaction, which
    /// then ends as any does.
    func testAFirstStatementThatFailsLeavesATransactionToEnd() throws {
        try db.createTable(numbers())
        XCTAssertThrowsError(try db.exclusive { tx in
            _ = try tx.query(Query.table("nowhere").planned())
        })
        XCTAssertThrowsError(try db.read { tx in
            _ = try tx.query(Query.table("nowhere").planned())
        })
        try db.exclusive { tx in
            _ = try tx.insert(Insert.into("t").set("id", 1))
        }
        XCTAssertEqual(try ids(db), [.int(1)])
    }
}

final class BatchTests: IntegrationCase {
    private func transfer(_ amount: Int) -> Batch {
        return Batch()
            .add(Update.table("accounts").key([1]).filter(col("balance").ge(amount)).set("balance", col("balance").sub(amount)))
            .expect(1)
            .add(Update.table("accounts").key([2]).set("balance", col("balance").add(amount)))
            .expect(1)
            .add(Query.table("accounts").planned().orderBy(col("id")).columns(["balance"]))
    }

    private func balances() throws -> [Value] {
        return try db.query(Query.table("accounts").planned().orderBy(col("id")).columns(["balance"])).column(at: 0)
    }

    func testABatchTakesEffectWholeOrNotAtAll() throws {
        try db.createTable(TableDef("accounts").column(ColumnDef("id", .int)).column(ColumnDef("balance", .int)).primaryKey(["id"]))
        _ = try db.insert(Insert.into("accounts").columns(["id", "balance"]).values([1, 100]).values([2, 0]))
        let results = try db.batch(transfer(30))
        XCTAssertEqual(results.map { $0.affected }, [1, 1, 2])
        XCTAssertEqual(results[2].column(at: 0), [.int(70), .int(30)])
        // What a statement must affect, unmet: nothing of the batch stays.
        code(.unmet) { try self.db.batch(self.transfer(100)) }
        XCTAssertEqual(try balances(), [.int(70), .int(30)])
        // A statement that fails ends it the same way.
        let failing = Batch()
            .add(Update.table("accounts").key([2]).set("balance", 1000))
            .add(Insert.into("accounts").set("id", 1).set("balance", 0))
        code(.uniqueViolation) { try self.db.batch(failing) }
        XCTAssertEqual(try balances(), [.int(70), .int(30)])
        XCTAssertEqual(try db.batch(Batch()), [])
        // Queries alone read one moment.
        let read = try db.batch(Batch().add(Query.table("accounts").planned()).add(Query.table("accounts").key([1])))
        XCTAssertEqual(read.map { $0.count }, [2, 1])
    }
}

final class ExplainTests: IntegrationCase {
    func testExplainSaysWhatAQueryRead() throws {
        try db.createTable(users())
        var insert = Insert.into("users").columns(["name"])
        for n in 0..<10 {
            insert = insert.values(["n\(n)"])
        }
        _ = try db.insert(insert)
        let whole = try db.explain(Query.table("users").whole())
        XCTAssertEqual(whole.indexEntries, 0)
        XCTAssertEqual(whole.rowsRead, 10)
        XCTAssertEqual(whole.rowsReturned, 10)
        XCTAssertTrue(whole.way.contains("by the whole table"), whole.way)
        XCTAssertGreaterThanOrEqual(whole.took, 0)
        let filtered = try db.explain(Query.table("users").whole().filter(col("name").eq("n3")))
        XCTAssertEqual(filtered.rowsRead, 10)
        XCTAssertEqual(filtered.rowsReturned, 1)
        let keyed = try db.explain(Query.table("users").key([1]))
        XCTAssertEqual(keyed.rowsRead, 1)
        XCTAssertEqual(keyed.rowsReturned, 1)
        let byKey = Prepared(Query.table("users").key([param(0)]))
        XCTAssertEqual(try db.explainPrepared(byKey, [2]).rowsReturned, 1)
        XCTAssertEqual(try db.explainPrepared(byKey, [99]).rowsReturned, 0)
        // Explaining returns no rows, and runs in a transaction too.
        try db.read { tx in
            XCTAssertEqual(try tx.explain(Query.table("users").planned()).rowsReturned, 10)
        }
        // The whole table, in key order, whatever the filter.
        XCTAssertEqual(try db.query(Query.table("users").whole().filter(col("name").ge("n7")).columns(["name"])).column(at: 0), [.text("n7"), .text("n8"), .text("n9")])
    }
}

final class RolesByTheClientTests: IntegrationCase {
    func testRolesAreMadeGrantedListedAndDropped() throws {
        let server = try self.server()
        try db.createTable(users())
        try db.createTable(orders())
        _ = try db.insert(Insert.into("users").set("name", "ann"))
        let roles = db.roles
        try roles.create("reader", password: "reader-password")
        XCTAssertThrowsError(try roles.create("reader", password: "other"))
        try roles.createIfNotExists("reader", password: "other")
        try roles.grant("reader", .read, on: "users")
        try roles.grantEverywhere("reader", [.insert])
        var listed = try roles.list()
        XCTAssertTrue(listed.contains(RoleRights(role: "reader", table: nil, rights: .insert)), "\(listed)")
        XCTAssertTrue(listed.contains(RoleRights(role: "reader", table: "users", rights: .read)), "\(listed)")

        var config = server.config(dbName, password: "reader-password")
        config.role = "reader"
        let reader = try Client.connect(config)
        defer {
            reader.close()
        }
        XCTAssertEqual(try reader.query(Query.table("users").planned().columns(["name"])).column(at: 0), [.text("ann")])
        let refused = code(.accessDenied) { try reader.query(Query.table("orders").planned()) }
        XCTAssertTrue(refused?.message.contains("role \"reader\"") ?? false, "\(String(describing: refused))")
        // A role administers nothing.
        XCTAssertThrowsError(try reader.roles.list())

        // A revoke binds the next statement.
        try roles.revoke("reader", .read, on: "users")
        code(.accessDenied) { try reader.query(Query.table("users").planned()) }
        try roles.revokeEverywhere("reader", .insert)
        listed = try roles.list()
        XCTAssertTrue(listed.contains(RoleRights(role: "reader", table: nil, rights: .none)), "\(listed)")
        XCTAssertFalse(listed.contains { $0.role == "reader" && !$0.rights.isEmpty }, "\(listed)")
        try roles.grant("reader", Rights.read | Rights.update, on: "users")
        _ = try reader.update(Update.table("users").planned().filter(col("name").eq("ann")).set("age", 7))

        // Its password is its own, and changed.
        try roles.setPassword("reader", password: "new-password")
        code(.accessDenied) { try Client.connect(config) }
        config.password = "new-password"
        try Client.connect(config).close()

        try roles.drop("reader")
        XCTAssertThrowsError(try roles.drop("reader"))
        try roles.dropIfExists("reader")
        XCTAssertFalse(try roles.list().contains { $0.role == "reader" })
        code(.accessDenied) { try Client.connect(config) }
    }
}

final class ArchiveTests: OwnServerCase {
    func testABaseTheArchiveAndARecovery() throws {
        let server = try own(ServerOptions(archive: true))
        let admin = try self.admin(server)
        let shop = try server.client("shop", Settings())
        defer {
            shop.close()
        }
        try shop.createTable(numbers())
        _ = try shop.insert(Insert.into("t").set("id", 1))
        let between = try shop.now()
        _ = try shop.insert(Insert.into("t").set("id", 2))
        // The archive is brought up to now, and a base written beside the
        // one written when the database was made.
        try shop.admin.checkpoint()
        XCTAssertFalse(try admin.admin.base(["shop"]).isEmpty)
        XCTAssertFalse(try admin.admin.base().isEmpty)
        let report = try admin.admin.archive("shop", commits: true)
        XCTAssertTrue(report.contains("whole"), report)
        XCTAssertFalse(try admin.admin.archive().isEmpty)

        XCTAssertFalse(try admin.admin.recover(from: "shop", target: "shop_now", password: testPassword).isEmpty)
        _ = try admin.admin.recover(from: "shop", to: .time(between), target: "shop_then", password: testPassword)
        func idsOf(_ name: String) throws -> [Value] {
            let client = try Client.connect(server.config(name))
            defer {
                client.close()
            }
            return try ids(client)
        }
        XCTAssertEqual(try idsOf("shop_now"), [.int(1), .int(2)])
        XCTAssertEqual(try idsOf("shop_then"), [.int(1)])
        // A database that exists is replaced only when that is asked.
        XCTAssertThrowsError(try admin.admin.recover(from: "shop", target: "shop_then", password: testPassword)) { error in
            XCTAssertEqual((error as? DbError)?.code, .alreadyExists, "\(error)")
        }
        _ = try admin.admin.recover(from: "shop", to: .end, target: "shop_then", replace: true)
        XCTAssertEqual(try idsOf("shop_then"), [.int(1), .int(2)])
    }

    func testAServerWithoutAnArchiveSaysSo() throws {
        let server = try own()
        let admin = try self.admin(server)
        failure(.invalidRequest) { try admin.admin.base() }
        failure(.invalidRequest) { try admin.admin.archive() }
        failure(.invalidRequest) { try admin.admin.recover(from: "shop", target: "shop_then") }
    }
}

final class HoldAndMoveTests: OwnServerCase {
    func testAHeldDatabaseTakesNoWritesUntilItIsLetGo() throws {
        let server = try own()
        let admin = try self.admin(server)
        let shop = try server.client("shop", Settings())
        defer {
            shop.close()
        }
        try shop.createTable(numbers())
        _ = try shop.insert(Insert.into("t").set("id", 1))
        let held: Held
        do {
            held = try admin.admin.hold("shop")
        } catch let error where builtWithoutCluster(error) {
            throw XCTSkip(notCluster)
        }
        XCTAssertEqual(held.name, "shop")
        failure(.unavailable) { try shop.insert(Insert.into("t").set("id", 2)) }
        // Reads go on.
        XCTAssertEqual(try ids(shop), [.int(1)])
        // Let go, it takes writes again once the server has seen the hold
        // end with its connection.
        held.release()
        let deadline = Date().addingTimeInterval(10)
        while true {
            do {
                _ = try shop.insert(Insert.into("t").set("id", 2))
                break
            } catch let refused as DbError where refused.code == .unavailable && Date() < deadline {
                usleep(20_000)
            }
        }
        XCTAssertEqual(try ids(shop), [.int(1), .int(2)])
        // Dropped through its hold, it is gone; a hold let go of drops
        // nothing.
        let again = try admin.admin.hold("shop")
        try again.dropDatabase()
        XCTAssertFalse(try admin.admin.listDatabases().contains("shop"))
        failure(.invalidRequest) { try again.dropDatabase() }
    }

    func testADatabaseMovesWithEverythingItHolds() throws {
        let source = try own()
        let destination = try own()
        let from = try admin(source)
        let to = try admin(destination)
        let shop = try source.client("shop", Settings())
        defer {
            shop.close()
        }
        try shop.createTable(numbers())
        _ = try shop.insert(Insert.into("t").columns(["id"]).values([1]).values([2]).values([3]))
        try shop.roles.create("reader", password: "reader-password")
        try shop.roles.grantEverywhere("reader", .read)
        let moved: UInt64
        do {
            moved = try moveDatabase("shop", from: from, to: to)
        } catch let error where builtWithoutCluster(error) {
            throw XCTSkip(notCluster)
        }
        XCTAssertGreaterThan(moved, 0)
        XCTAssertFalse(try from.admin.listDatabases().contains("shop"))
        XCTAssertTrue(try to.admin.listDatabases().contains("shop"))
        let there = try Client.connect(destination.config("shop"))
        defer {
            there.close()
        }
        XCTAssertEqual(try ids(there), [.int(1), .int(2), .int(3)])
        var asReader = destination.config("shop", password: "reader-password")
        asReader.role = "reader"
        let reader = try Client.connect(asReader)
        defer {
            reader.close()
        }
        XCTAssertEqual(try ids(reader), [.int(1), .int(2), .int(3)])
        // A destination that has one of the name is not written over.
        try from.admin.createDatabase("shop", password: testPassword)
        failure(.alreadyExists) { try moveDatabase("shop", from: from, to: to) }
        XCTAssertTrue(try from.admin.listDatabases().contains("shop"))
        // Nor is a database that is not there moved.
        XCTAssertThrowsError(try moveDatabase("nowhere", from: from, to: to))
        XCTAssertFalse(try to.admin.listDatabases().contains("nowhere"))
    }

    // R-O15: a connection to the destination lost during the restore.
    // Whether the restore's end reached the destination, which then put
    // the database in place, cannot be told from here, so the error says
    // what to look at; this one is cut before the end, and the
    // destination has none.
    func testAMoveWhoseConnectionToTheDestinationIsLostSaysWhatToLookAt() throws {
        let source = try own()
        let destination = try own()
        let from = try admin(source)
        let to = try admin(destination)
        let shop = try source.client("shop", Settings())
        defer {
            shop.close()
        }
        try shop.createTable(events())
        let body = String(repeating: "x", count: 4000)
        var insert = Insert.into("events").columns(["id", "body"])
        for id in 0..<100 {
            insert = insert.values([id, body])
        }
        _ = try shop.insert(insert)
        // The destination reached through a forwarder that cuts a
        // connection once it has carried 64 KiB to the server: part way
        // through the dump of 400 KB, and long after the greeting.
        let forwarder = try CuttingForwarder(to: destination.port, cuttingAfter: 64 << 10)
        addTeardownBlock {
            forwarder.stop()
        }
        var cut = destination.config()
        cut.port = forwarder.port
        let through = try Client.connect(cut)
        defer {
            through.close()
        }
        let lost: DbError
        do {
            _ = try moveDatabase("shop", from: from, to: through)
            XCTFail("a move whose connection to the destination was cut went through")
            return
        } catch let error where builtWithoutCluster(error) {
            throw XCTSkip(notCluster)
        } catch let error as DbError {
            lost = error
        }
        XCTAssertEqual(lost.code, .connection, lost.message)
        XCTAssertTrue(lost.message.hasPrefix("database \"shop\" was not moved: the connection to the destination was lost ("), lost.message)
        XCTAssertTrue(lost.message.hasSuffix("); it takes writes again here; if the destination now has \"shop\" (`database list` there), drop it there"), lost.message)
        // It is here, taking writes once the source has seen the holding
        // connection close; and cut before its end, the restore kept
        // nothing there.
        let deadline = Date().addingTimeInterval(30)
        while true {
            do {
                _ = try shop.insert(Insert.into("events").set("id", 100))
                break
            } catch let refused as DbError where refused.code == .unavailable && Date() < deadline {
                usleep(5_000)
            }
        }
        XCTAssertEqual(try ids(shop, "events").count, 101)
        XCTAssertEqual(try to.admin.listDatabases(), [])
    }
}

final class ClusterTests: OwnServerCase {
    func testAServerOnItsOwnHasNothingToAttachOrDetach() throws {
        let server = try own()
        let admin = try self.admin(server)
        for request in [{ try admin.admin.attach("shop") }, { try admin.admin.detach("shop") }, { try admin.admin.attach("shop", force: true) }] {
            do {
                try request()
                XCTFail("a server on its own attached or detached")
            } catch let error where builtWithoutCluster(error) {
                throw XCTSkip(notCluster)
            } catch let refused as DbError {
                XCTAssertEqual(refused.code, .invalidRequest, "\(refused)")
                XCTAssertTrue(refused.message.contains("not one of a cluster"), refused.message)
            }
        }
    }

    func testADatabaseLetGoIsHadBackWithAllItHeld() throws {
        let server = try own(ServerOptions(cluster: true))
        let admin = try self.admin(server)
        let shop = try server.client("shop", Settings())
        try shop.createTable(numbers())
        _ = try shop.insert(Insert.into("t").columns(["id"]).values([1]).values([2]))
        shop.close()
        try admin.admin.detach("shop")
        try admin.admin.attach("shop")
        let back = try Client.connect(server.config("shop"))
        defer {
            back.close()
        }
        XCTAssertEqual(try ids(back), [.int(1), .int(2)])
        _ = try back.insert(Insert.into("t").set("id", 3))
        try admin.admin.detach("shop")
        try admin.admin.attach("shop", force: true)
        let again = try Client.connect(server.config("shop"))
        defer {
            again.close()
        }
        XCTAssertEqual(try ids(again), [.int(1), .int(2), .int(3)])
    }

    // R-O21, R-O22: a sharded database through this client. Its tables
    // say how they are split, a query that names no shard key is answered
    // by every shard, and a transaction over two shards takes effect on
    // both or on neither.
    func testAShardedDatabaseIsOneDatabaseToItsClient() throws {
        let server = try own(ServerOptions(cluster: true))
        let admin = try self.admin(server)
        try admin.admin.createShardedDatabase("shop", password: testPassword, shards: 2)
        try admin.admin.createShardedDatabaseIfNotExists("shop", password: testPassword, shards: 2)
        XCTAssertEqual(try admin.admin.listDatabases(), ["shop"])
        let shop = try Client.connect(server.config("shop"))
        defer {
            shop.close()
        }

        // A table says how it is split, or it is not made.
        let customerOrders = TableDef("orders")
            .column(ColumnDef("customer", .int))
            .column(ColumnDef("n", .int))
            .column(ColumnDef("item", .int))
            .primaryKey(["customer", "n"])
        let items = TableDef("items").column(ColumnDef("id", .int)).column(ColumnDef("price", .int)).primaryKey(["id"])
        failure(.invalidRequest) { try shop.createTable(customerOrders) }
        try shop.createShardedTable(customerOrders, key: ["customer"])
        try shop.createReferenceTable(items)

        _ = try shop.insert(Insert.into("items").columns(["id", "price"]).values([1, 5]).values([2, 7]))
        for customer in 1...20 {
            XCTAssertEqual(try shop.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", 1)).affected, 1)
        }
        // A query that names no customer is answered by both shards, and
        // its order and its limit hold over the rows of both.
        let everyCustomer: [Int64] = Array(1...20)
        XCTAssertEqual(try shop.query(Query.table("orders").planned()).column("customer").compactMap { $0.intValue }.sorted(), everyCustomer)
        let last = try shop.query(Query.table("orders").planned().orderBy(col("customer").desc()).limit(3).columns(["customer"]))
        XCTAssertEqual(last.column("customer"), [.int(20), .int(19), .int(18)])

        func item(_ customer: Int) throws -> Value {
            let row = try XCTUnwrap(try shop.get("orders", [customer, 1]))
            return row["item"]
        }
        // Customer 1's order is in one shard and customer 2's in the
        // other: a transaction that writes both commits on both.
        try shop.transaction { tx -> Void in
            _ = try tx.update(Update.table("orders").key([1, 1]).set("item", 2))
            _ = try tx.update(Update.table("orders").key([2, 1]).set("item", 2))
        }
        XCTAssertEqual(try item(1), .int(2))
        XCTAssertEqual(try item(2), .int(2))
        // And one that does not end well leaves neither changed.
        XCTAssertThrowsError(try shop.transaction { tx -> Void in
            _ = try tx.update(Update.table("orders").key([1, 1]).set("item", 1))
            _ = try tx.update(Update.table("orders").key([2, 1]).set("item", 1))
            throw ChangedMyMind()
        }) { error in
            XCTAssertTrue(error is ChangedMyMind, "\(error)")
        }
        XCTAssertEqual(try item(1), .int(2))
        XCTAssertEqual(try item(2), .int(2))

        // The only writer of one shard is not the only writer of two: a
        // transaction asked for as that is refused at the second shard,
        // and nothing of it stays.
        failure(.severalShards) {
            try shop.exclusive { tx -> Void in
                _ = try tx.update(Update.table("orders").key([1, 1]).set("item", 3))
                _ = try tx.update(Update.table("orders").key([2, 1]).set("item", 3))
            }
        }
        XCTAssertEqual(try item(1), .int(2))
        XCTAssertEqual(try item(2), .int(2))
        // `transaction` sent to the write lock at once is refused the
        // same, and then runs beside the other writers, where it commits
        // on both.
        var atOnce = server.config("shop")
        atOnce.optimisticRuns = 0
        let alone = try Client.connect(atOnce)
        defer {
            alone.close()
        }
        try alone.transaction { tx -> Void in
            _ = try tx.update(Update.table("orders").key([1, 1]).set("item", 3))
            _ = try tx.update(Update.table("orders").key([2, 1]).set("item", 3))
        }
        XCTAssertEqual(try item(1), .int(3))
        XCTAssertEqual(try item(2), .int(3))

        alone.close()
        shop.close()
        try admin.admin.dropDatabase("shop")
        XCTAssertEqual(try admin.admin.listDatabases(), [])
    }

    // A statement of a sharded database that names its shard key goes
    // straight to its shard, on a connection to the shard's own database,
    // and is answered there as the database itself would answer it.
    func testAStatementForOneShardGoesStraightToIt() throws {
        let server = try own(ServerOptions(cluster: true))
        let admin = try self.admin(server)
        try admin.admin.createShardedDatabase("shop", password: testPassword, shards: 4)
        let shop = try Client.connect(server.config("shop"))
        defer {
            shop.close()
        }
        let customerOrders = TableDef("orders")
            .column(ColumnDef("customer", .int))
            .column(ColumnDef("n", .int))
            .column(ColumnDef("item", .int))
            .primaryKey(["customer", "n"])
        try shop.createShardedTable(customerOrders, key: ["customer"])
        try shop.createReferenceTable(TableDef("items").column(ColumnDef("id", .int)).column(ColumnDef("price", .int)).primaryKey(["id"]))
        _ = try shop.insert(Insert.into("items").set("id", 1).set("price", 10))

        // Customers 1 to 16 are in all four shards.
        let customers = Array(1...16)
        for customer in customers {
            XCTAssertEqual(try shop.insert(Insert.into("orders").set("customer", customer).set("n", 1).set("item", customer)).affected, 1)
        }
        let second = Prepared(Insert.into("orders").set("customer", param(0)).set("n", 2).set("item", param(1)))
        for customer in customers {
            let row = try XCTUnwrap(try shop.get("orders", [customer, 1]))
            XCTAssertEqual(row["item"], .int(Int64(customer)))
            XCTAssertEqual(try shop.update(Update.table("orders").key([customer, 1]).set("item", customer * 10)).affected, 1)
            _ = try shop.execute(second, [customer, 1])
        }
        let both = try shop.batch(Batch().add(Update.table("orders").key([7, 1]).set("item", 70)).add(Query.table("orders").range(KeyRange.eq([7]))))
        XCTAssertEqual(both[1].column("item"), [.int(70), .int(1)])
        XCTAssertEqual(try shop.delete(Delete.from("orders").key([7, 2])).affected, 1)
        XCTAssertEqual(try shop.queryOne(Query.table("items").key([1]))["price"], .int(10))

        // Each shard was reached on a connection of its own, which waits in
        // that shard's pool.
        let shards = try XCTUnwrap(try shop.pool.shards())
        XCTAssertEqual(shards.map.bits, [2, 2, 2, 2])
        let reached = Set(customers.map { shards.map.shardOf([.int(Int64($0))])! })
        XCTAssertEqual(reached.count, 4)
        for shard in reached {
            XCTAssertFalse(shards.pool(shop.pool, shard).idle.isEmpty, "shard \(shard)")
        }

        // A query that names no way in, whose filter gives the shard key
        // one value, goes to that key's shard: a client that has asked
        // nothing else has a connection to that shard alone.
        let fresh = try Client.connect(server.config("shop"))
        defer {
            fresh.close()
        }
        let fives = try fresh.query(Query.table("orders").planned().filter(col("customer").eq(5)).orderBy(col("n").asc())).column("item")
        XCTAssertEqual(fives, [.int(50), .int(1)])
        let seen = try XCTUnwrap(try fresh.pool.shards())
        let five = try XCTUnwrap(seen.map.shardOf([.int(5)]))
        for shard in UInt32(0)..<4 {
            XCTAssertEqual(!seen.pool(fresh.pool, shard).idle.isEmpty, shard == five, "shard \(shard)")
        }

        // The database itself answers for all of it.
        let items = try shop.query(Query.table("orders").planned().filter(col("n").eq(1)).orderBy(col("customer").asc())).column("item")
        XCTAssertEqual(items, customers.map { Value.int(Int64($0 * 10)) })
        XCTAssertEqual(try shop.query(Query.table("orders").planned()).count, 31)
        shop.close()
        try admin.admin.dropDatabase("shop")
    }

    // R-O22: a transaction of a sharded database is begun on each shard it
    // comes to, and its statements go straight to their shards; it commits
    // on all of them or on none.
    func testATransactionsStatementsGoStraightToTheirShardsAndItCommitsOnAllOfThemOrOnNone() throws {
        let server = try own(ServerOptions(cluster: true))
        let admin = try self.admin(server)
        try admin.admin.createShardedDatabase("bank", password: testPassword, shards: 4)
        var config = server.config("bank")
        let forwarder = try CountingForwarder(to: config.port)
        defer {
            forwarder.stop()
        }
        config.port = forwarder.port
        let bank = try Client.connect(config)
        defer {
            bank.close()
        }
        try bank.createShardedTable(TableDef("accounts").column(ColumnDef("id", .int)).column(ColumnDef("balance", .int)).primaryKey(["id"]), key: ["id"])
        try bank.createReferenceTable(TableDef("items").column(ColumnDef("id", .int)).column(ColumnDef("price", .int)).primaryKey(["id"]))
        _ = try bank.insert(Insert.into("items").set("id", 1).set("price", 5))
        // Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
        let here: Int64 = 1, there: Int64 = 2, elsewhere: Int64 = 9
        for id in [here, there, elsewhere] {
            _ = try bank.insert(Insert.into("accounts").set("id", id).set("balance", 100))
        }
        func balance(_ db: Db, _ id: Int64) throws -> Int64 {
            return try XCTUnwrap(try db.queryOne(Query.table("accounts").key([id]))["balance"].intValue)
        }
        func balances() throws -> [Int64] {
            return [try balance(bank, here), try balance(bank, there)]
        }
        func to(_ id: Int64, _ value: any Expressible) -> Update {
            return Update.table("accounts").key([id]).set("balance", value)
        }
        let databases = ["bank", "bank--0", "bank--1", "bank--2"]
        func since(_ before: [Int]) -> [Int] {
            return zip(forwarder.of(databases), before).map { $0 - $1 }
        }

        // Read on two shards, written on two, committed on both. Each shard
        // is sent its statements alone, the first with the transaction's
        // beginning, and its seal; the database, the commit of the two.
        var before = forwarder.of(databases)
        let moved = try bank.transaction { tx -> Int64 in
            let from = try balance(tx, here)
            let into = try balance(tx, there)
            let price = try XCTUnwrap(try tx.queryOne(Query.table("items").key([1]))["price"].intValue)
            _ = try tx.update(to(here, from - price))
            _ = try tx.update(to(there, into + price))
            // It reads its own writes on each shard, and one clock on both.
            XCTAssertEqual([try balance(tx, here), try balance(tx, there)], [95, 105])
            let clockHere = try tx.queryOne(Query.table("accounts").key([here]).select("at", now()))["at"]
            let clockThere = try tx.queryOne(Query.table("accounts").key([there]).select("at", now()))["at"]
            XCTAssertEqual(clockHere, clockThere)
            return price
        }
        // Shard 2: begin with a read, the item, an update, a read, the
        // clock, the seal. Shard 1: begin with a read, an update, a read,
        // the clock, the seal. The database: the commit.
        XCTAssertEqual(since(before), [1, 0, 5, 6])
        XCTAssertEqual(moved, 5)
        XCTAssertEqual(try balances(), [95, 105])

        // What it read on one shard is changed by another's commit before
        // it commits: it conflicts as a whole, and its write on the other
        // shard is not made.
        let tx = try bank.beginOptimistic()
        let seen = try balance(tx, there)
        _ = try tx.update(to(here, seen + 1000))
        _ = try bank.update(to(there, 0))
        failure(.conflict) { try tx.commit() }
        XCTAssertEqual(try balances(), [95, 0])
        // Rolled back, it leaves nothing on any shard, and the database
        // itself is asked nothing.
        before = forwarder.of(databases)
        let rolled = try bank.beginOptimistic()
        _ = try rolled.update(to(here, 1))
        _ = try rolled.update(to(there, 1))
        try rolled.rollback()
        XCTAssertEqual(since(before), [0, 0, 2, 2])
        XCTAssertEqual(try balances(), [95, 0])
        // A savepoint stands on every shard it comes to, before and after.
        let saved = try bank.beginOptimistic()
        _ = try saved.update(to(here, 96))
        try saved.savepoint("s")
        _ = try saved.update(to(here, 1))
        _ = try saved.update(to(there, 1))
        try saved.rollbackTo("s")
        _ = try saved.update(to(there, 2))
        try saved.commit()
        XCTAssertEqual(try balances(), [96, 2])

        // On one shard it is that shard's transaction, of any kind, and the
        // database itself hears nothing of it.
        before = forwarder.of(databases)
        try bank.transaction { t -> Void in
            _ = try t.update(to(elsewhere, col("balance").add(1)))
        }
        try bank.exclusive { t -> Void in
            _ = try t.update(to(elsewhere, col("balance").add(1)))
        }
        XCTAssertEqual(since(before), [0, 4, 0, 0])
        XCTAssertEqual(try balance(bank, elsewhere), 102)
        // The only writer of one shard is not the only writer of two.
        let alone = try bank.begin()
        _ = try alone.update(to(here, 7))
        XCTAssertThrowsError(try alone.update(to(there, 7))) { error in
            XCTAssertEqual((error as? DbError)?.code, .severalShards, "\(error)")
            XCTAssertTrue((error as? DbError)?.message.contains("one shard") ?? false, "\(error)")
        }
        // Committed regardless, nothing of it takes effect.
        failure(.transactionAborted) { try alone.commit() }
        XCTAssertEqual(try balance(bank, here), 96)
        // A statement inside a transaction says which shard it is for.
        let keyless = try bank.beginOptimistic()
        XCTAssertThrowsError(try keyless.update(Update.table("accounts").planned().filter(col("balance").gt(0)).set("balance", 0))) { error in
            XCTAssertEqual((error as? DbError)?.code, .invalidRequest, "\(error)")
            XCTAssertTrue((error as? DbError)?.message.contains("names the shard key") ?? false, "\(error)")
        }
        try keyless.rollback()
        // After a statement that failed, only a rollback is left, and a
        // commit commits nothing.
        let failing = try bank.beginOptimistic()
        _ = try failing.update(to(here, 1))
        _ = try failing.update(to(there, 1))
        failure(.uniqueViolation) { _ = try failing.insert(Insert.into("accounts").set("id", there).set("balance", 1)) }
        failure(.transactionAborted) { _ = try failing.update(to(here, 2)) }
        failure(.transactionAborted) { try failing.commit() }
        XCTAssertEqual([try balance(bank, here), try balance(bank, there), try balance(bank, elsewhere)], [96, 2, 102])
        // One that only reads reads each shard as it was when it came to
        // it, and a statement of it that is refused leaves it reading.
        let reading = try bank.beginRead()
        XCTAssertEqual(try balance(reading, here), 96)
        _ = try bank.update(to(here, 97))
        XCTAssertEqual(try balance(reading, here), 96)
        XCTAssertThrowsError(try reading.update(to(here, 1)))
        XCTAssertEqual(try balance(reading, there), 2)
        try reading.commit()
        // No shard was left holding the rows: the next transaction on them
        // commits at once.
        try bank.transaction { t -> Void in
            _ = try t.update(to(here, 90))
            _ = try t.update(to(there, 10))
        }
        XCTAssertEqual(try balances(), [90, 10])
        bank.close()
        try admin.admin.dropDatabase("bank")
    }
}

final class UnixSocketTests: OwnServerCase {
    func testAClientConnectsThroughTheServersSocket() throws {
        let server = try own(ServerOptions(socket: true))
        try server.client("test", Settings()).close()
        var config = server.config("test")
        // The host and port are not used.
        config.host = "nowhere.invalid"
        config.port = 1
        config.socket = server.socketPath
        let local = try Client.connect(config)
        defer {
            local.close()
        }
        try local.createTable(numbers())
        _ = try local.insert(Insert.into("t").set("id", 1))
        try local.transaction { tx in
            _ = try tx.insert(Insert.into("t").set("id", 2))
        }
        let byUrl = try Client.connect("database://test:\(testPassword)@nowhere.invalid?socket=\(percent(server.socketPath))")
        defer {
            byUrl.close()
        }
        XCTAssertEqual(try ids(byUrl), [.int(1), .int(2)])
        config.password = "not-the-password"
        failure(.accessDenied) { try Client.connect(config) }
    }
}

final class TlsTests: OwnServerCase {
    /// The first certificate of `intermediate.pem`, the server's own
    /// without the intermediate it is sent with, as PEM.
    private func intermediateServersOwn() throws -> String {
        let text = try String(contentsOfFile: tlsFixture("intermediate.pem"), encoding: .utf8)
        let first = try XCTUnwrap(text.range(of: "-----END CERTIFICATE-----"))
        return String(text[..<first.upperBound]) + "\n"
    }

    /// A file holding `text`, removed when the test ends.
    private func temporaryFile(_ text: String) throws -> String {
        let url = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("database-swift-tls-\(UUID().uuidString).pem")
        try text.write(to: url, atomically: true, encoding: .utf8)
        addTeardownBlock {
            try? FileManager.default.removeItem(at: url)
        }
        return url.path
    }

    private func refused(_ config: Config, _ said: String, file: StaticString = #filePath, line: UInt = #line) {
        let error = failure(.connection, file: file, line: line) { try Client.connect(config) }
        XCTAssertTrue(error?.message.contains(said) ?? false, "\(String(describing: error))", file: file, line: line)
    }

    func testTheServerIsVerifiedBeforeThePasswordIsSent() throws {
        let server = try own(ServerOptions(tls: "required"))
        let made = try server.client("test", Settings())
        try made.createTable(numbers())
        _ = try made.insert(Insert.into("t").set("id", 1))
        made.close()

        // The authority, for the address, for the host's name, and for a
        // name given; or exactly the certificate, whatever it is for.
        var configs: [Config] = [server.tlsConfig("test")]
        var byName = server.tlsConfig("test")
        byName.host = "localhost"
        configs.append(byName)
        var named = server.tlsConfig("test")
        named.tls = Tls.authority(tlsFixture("ca.pem"), name: "database.test")
        configs.append(named)
        var exact = server.config("test")
        exact.tls = Tls.certificate(tlsFixture("server.pem"), name: "not-in-the-certificate.test")
        configs.append(exact)
        configs.append(try Config(url: "database://test:\(testPassword)@127.0.0.1:\(server.port)?tls_ca=\(percent(tlsFixture("ca.pem")))"))
        configs.append(try Config(url: "database://test:\(testPassword)@127.0.0.1:\(server.port)?tls_cert=\(percent(tlsFixture("server.pem")))"))
        for config in configs {
            let client = try Client.connect(config)
            XCTAssertEqual(try ids(client), [.int(1)], "\(String(describing: config.tls))")
            client.close()
        }
        // Verified, the server still asks for the password.
        failure(.accessDenied) { try Client.connect(server.tlsConfig("test", password: "not-the-password")) }

        let handshake = "the TLS handshake with the database at "
        func with(_ tls: Tls) -> Config {
            var config = server.config("test")
            config.tls = tls
            return config
        }
        // Another authority, the system's (which do not know the fixtures'),
        // a name the certificate is not for.
        refused(with(Tls.authority(tlsFixture("stranger-ca.pem"))), handshake)
        refused(with(Tls()), handshake)
        refused(with(Tls.authority(tlsFixture("ca.pem"), name: "elsewhere.test")), handshake)
        // Another certificate: one for the same names with another key,
        // another authority's, the authority's own.
        for other in ["renewed.pem", "stranger.pem", "ca.pem"] {
            refused(with(Tls.certificate(tlsFixture(other))), handshake)
        }
        // The server's own certificate is no authority.
        refused(with(Tls.authority(tlsFixture("server.pem"))), handshake)
        refused(with(Tls.authority("/nowhere/ca.pem")), "TLS cannot be set up: /nowhere/ca.pem")
        refused(with(Tls.authority(tlsFixture("server.key"))), "holds no certificate")
        #if !canImport(Network)
        // The system's file is read before anything is sent too: one that
        // cannot be read, or holds no certificate, is told as that, even
        // where no server listens.
        var nowhere = try Config(url: "database://test:\(testPassword)@127.0.0.1:1?tls=on")
        nowhere.connectTimeout = 5
        let before = ProcessInfo.processInfo.environment["SSL_CERT_FILE"]
        defer {
            if let before = before {
                setenv("SSL_CERT_FILE", before, 1)
            } else {
                unsetenv("SSL_CERT_FILE")
            }
        }
        setenv("SSL_CERT_FILE", "/nowhere/system.pem", 1)
        refused(nowhere, "TLS cannot be set up: /nowhere/system.pem")
        setenv("SSL_CERT_FILE", tlsFixture("server.key"), 1)
        refused(nowhere, "TLS cannot be set up: \(tlsFixture("server.key")) holds no certificate")
        #endif
    }

    /// The authorities of `tls_ca` and the names a certificate is for are
    /// read as the Rust client reads them, on Linux as on macOS. The
    /// certificates are issued by `intermediate-ca.pem`, itself issued by
    /// `chain-ca.pem`, and each server sends its own and the
    /// intermediate's.
    func testAuthoritiesAndNamesAreReadAsTheOtherClientsReadThem() throws {
        func served(_ certificate: String) throws -> Server {
            var options = ServerOptions(tls: "required")
            options.certificate = certificate
            return try own(options)
        }
        func with(_ server: Server, _ tls: Tls) -> Config {
            var config = server.config()
            config.tls = tls
            return config
        }
        let handshake = "the TLS handshake with the database at "

        // An intermediate authority is one to trust by itself, without
        // the root above it; the root is one too.
        let chained = try served("intermediate")
        for authority in ["intermediate-ca.pem", "chain-ca.pem"] {
            for name in ["database.test", "127.0.0.1"] {
                let client = try Client.connect(with(chained, Tls.authority(tlsFixture(authority), name: name)))
                client.close()
            }
        }
        refused(with(chained, Tls.authority(tlsFixture("ca.pem"))), handshake)
        // The server's own certificate is none, the intermediate it sends
        // above it being in no file.
        let alone = try temporaryFile(intermediateServersOwn())
        XCTAssertEqual(try pemCertificates(file: alone), [try pemCertificates(file: tlsFixture("intermediate.pem"))[0]])
        refused(with(chained, Tls.authority(alone, name: "database.test")), handshake)

        // A certificate whose subject's common name is the name, with no
        // names of its own, is for nothing.
        let commonName = try served("common-name")
        refused(with(commonName, Tls.authority(tlsFixture("chain-ca.pem"), name: "database.test")), handshake)
        // Exactly that certificate is still the server's.
        try Client.connect(with(commonName, Tls.certificate(tlsFixture("common-name.pem"), name: "database.test"))).close()

        // A wildcard is the whole leftmost label or nothing:
        // `d*.example.test` is for no name.
        let partial = try served("partial-wildcard")
        for name in ["database.example.test", "d.example.test"] {
            refused(with(partial, Tls.authority(tlsFixture("chain-ca.pem"), name: name)), handshake)
        }
    }

    /// The server's own certificate in a file of `tls_ca`, beside an
    /// authority above it, is in the way of nothing: the chain is the one
    /// the Rust client takes, to that authority, on macOS as on Linux.
    func testTheServersOwnCertificateBesideItsAuthorityInTheFileIsNoHindrance() throws {
        var options = ServerOptions(tls: "required")
        options.certificate = "intermediate"
        let chained = try own(options)
        func with(_ tls: Tls) -> Config {
            var config = chained.config()
            config.tls = tls
            return config
        }
        let serversOwn = try intermediateServersOwn()
        // Beside the root above the intermediate it sends, and beside that
        // intermediate.
        for authority in ["chain-ca.pem", "intermediate-ca.pem"] {
            let above = try String(contentsOfFile: tlsFixture(authority), encoding: .utf8)
            let both = try temporaryFile(serversOwn + above)
            XCTAssertEqual(try pemCertificates(file: both).count, 2)
            for name in ["database.test", "127.0.0.1"] {
                try Client.connect(with(Tls.authority(both, name: name))).close()
            }
        }
        // Alone it is still none.
        let alone = try temporaryFile(serversOwn)
        refused(with(Tls.authority(alone, name: "database.test")), "the TLS handshake with the database at ")
    }

    /// The `openssl` command, found on the PATH; the test is skipped
    /// without one.
    private func openssl() throws -> String {
        for directory in (ProcessInfo.processInfo.environment["PATH"] ?? "/usr/bin:/bin").split(separator: ":") {
            let candidate = "\(directory)/openssl"
            if FileManager.default.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        throw XCTSkip("no openssl to make the certificates with")
    }

    /// What `openssl` printed when it failed.
    private struct OpenSSLFailed: Error, CustomStringConvertible {
        let arguments: [String]
        let said: String

        var description: String {
            return "openssl \(arguments.joined(separator: " ")) failed: \(said)"
        }
    }

    /// Runs `openssl` with `arguments` in `directory`, and gives what it
    /// printed.
    @discardableResult
    private func runOpenSSL(_ openssl: String, _ arguments: [String], in directory: String) throws -> String {
        let printed = "\(directory)/printed.txt"
        FileManager.default.createFile(atPath: printed, contents: nil)
        guard let output = FileHandle(forWritingAtPath: printed) else {
            throw OpenSSLFailed(arguments: arguments, said: "\(printed) cannot be written")
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: openssl)
        process.arguments = arguments
        process.currentDirectoryURL = URL(fileURLWithPath: directory)
        process.standardOutput = output
        process.standardError = output
        try process.run()
        process.waitUntilExit()
        output.closeFile()
        let said = String(decoding: FileManager.default.contents(atPath: printed) ?? Data(), as: UTF8.self)
        guard process.terminationStatus == 0 else {
            throw OpenSSLFailed(arguments: arguments, said: said)
        }
        return said
    }

    /// Certificates made for this test, in a directory removed when it
    /// ends: each `<name>.pem` beside its key, `<name>.key`, a server's
    /// with the authority it was issued by after it where that is no root.
    ///
    /// - `root`, an authority, and under it `inter-server`, `inter-any`,
    ///   `inter-client` and `inter-none`, authorities for serving TLS, for
    ///   any use alone, for clients alone, and for no use (an empty list);
    ///   `leaf-server` to `leaf-none` each issued by the authority of its
    ///   name, and `leaf-no-use`, for no use, by the root.
    /// - `constrained`, an authority for names under `.example.test`
    ///   alone, and `leaf-constrained` under it; `permitting`, one for
    ///   `localhost` and `127.0.0.1`, and `leaf-permitted` under it.
    /// - `self-signed`, signed by its own key; `named-key-ids` and
    ///   `named-no-key-ids`, with the same name and key but signed by
    ///   another, with key identifiers that differ and with none; and
    ///   `self-constrained`, self-signed for names under `.example.test`.
    /// - Under `root` too: `leaf-mssgc` and `leaf-nssgc`, for Server Gated
    ///   Cryptography (Microsoft's, Netscape's) in place of serving TLS,
    ///   and `leaf-imssgc`, issued by `inter-mssgc`, an authority for
    ///   Microsoft's; `leaf-sha1` and `leaf-sha512`, signed with ECDSA and
    ///   SHA-1 or SHA-512; `leaf-ca`, an authority's; `leaf-inoca`, issued
    ///   by `inter-no-ca`, which does not say it is an authority's;
    ///   `leaf-ipathlen`, issued by `inter-below` under `inter-pathlen`,
    ///   which allows no authority below it; and `leaf-ipolicy`, issued by
    ///   `inter-policy`, critical in its certificate policies.
    /// - `rsa1024`, `rsa2048`, `rsa8200` and `p521`, roots with keys of
    ///   those kinds, and `leaf-rsa1024` to `leaf-p521` under them.
    /// - Under `root` too: `leaf-icompressed`, issued by `inter-compressed`,
    ///   whose key's point is compressed; `leaf-ie3`, `leaf-ie8589934591`
    ///   and `leaf-ie8589934593`, issued by authorities with RSA keys of
    ///   those exponents (3, 2^33 - 1, 2^33 + 1); and `leaf-deep6` and
    ///   `leaf-deep7`, below six and seven authorities (`inter-d1` to
    ///   `inter-d7`, each issued by the one before).
    /// - `root-sha1`, a root self-signed with SHA-1, and `root-v1`, one of
    ///   version 1, and `leaf-rootsha1` and `leaf-rootv1` under them.
    /// - `self-sha1`, self-signed with SHA-1, and `self-ca`, self-signed
    ///   and an authority's.
    ///
    /// Every server's certificate is for `localhost` and `127.0.0.1`, and
    /// signed with SHA-256 where nothing else is said (LibreSSL's `x509`
    /// signs with SHA-1 unless told).
    private func madeCertificates() throws -> String {
        let openssl = try self.openssl()
        let directory = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("database-swift-certificates-\(UUID().uuidString)").path
        try FileManager.default.createDirectory(atPath: directory, withIntermediateDirectories: true)
        addTeardownBlock {
            try? FileManager.default.removeItem(atPath: directory)
        }
        // OpenSSL 3 adds key identifiers unless told "none", which earlier
        // OpenSSL and LibreSSL do not know, and those add none unasked.
        let version = try runOpenSSL(openssl, ["version"], in: directory)
        let threeOrLater = version.hasPrefix("OpenSSL ") && !version.hasPrefix("OpenSSL 1.") && !version.hasPrefix("OpenSSL 0.")
        let noKeyIds = threeOrLater ? "subjectKeyIdentifier = none\nauthorityKeyIdentifier = none\n" : ""
        let authority = "basicConstraints = critical,CA:TRUE\nkeyUsage = critical,keyCertSign,cRLSign\nsubjectKeyIdentifier = hash\n"
        let server = "basicConstraints = CA:FALSE\nsubjectAltName = DNS:localhost,IP:127.0.0.1\n"
        let sections = [
            "[req]\ndistinguished_name = dn\n[dn]\n",
            "[root]\n\(authority)",
            "[inter_server]\n\(authority)extendedKeyUsage = serverAuth\n",
            // anyExtendedKeyUsage, by its number.
            "[inter_any]\n\(authority)extendedKeyUsage = 2.5.29.37.0\n",
            "[inter_client]\n\(authority)extendedKeyUsage = clientAuth\n",
            // An empty SEQUENCE.
            "[inter_none]\n\(authority)extendedKeyUsage = DER:30:00\n",
            // msSGC, by its number.
            "[inter_mssgc]\n\(authority)extendedKeyUsage = 1.3.6.1.4.1.311.10.3.3\n",
            "[inter_no_ca]\nkeyUsage = critical,keyCertSign,cRLSign\n",
            "[inter_pathlen]\nbasicConstraints = critical,CA:TRUE,pathlen:0\nkeyUsage = critical,keyCertSign,cRLSign\n",
            "[inter_policy]\n\(authority)certificatePolicies = critical,1.2.3.4\n",
            "[constrained]\n\(authority)nameConstraints = critical,permitted;DNS:.example.test\n",
            "[permitting]\n\(authority)nameConstraints = critical,permitted;DNS:localhost,permitted;IP:127.0.0.1/255.255.255.255\n",
            "[leaf]\n\(server)extendedKeyUsage = serverAuth\n",
            "[leaf_no_use]\n\(server)extendedKeyUsage = DER:30:00\n",
            // msSGC and nsSGC, by their numbers.
            "[leaf_mssgc]\n\(server)extendedKeyUsage = 1.3.6.1.4.1.311.10.3.3\n",
            "[leaf_nssgc]\n\(server)extendedKeyUsage = 2.16.840.1.113730.4.1\n",
            "[leaf_ca]\nbasicConstraints = critical,CA:TRUE\nsubjectAltName = DNS:localhost,IP:127.0.0.1\n",
            "[self_constrained]\n\(server)nameConstraints = permitted;DNS:.example.test\n",
            "[named_key_ids]\n\(server)subjectKeyIdentifier = hash\nauthorityKeyIdentifier = keyid:always\n",
            "[named_no_key_ids]\n\(server)\(noKeyIds)",
        ]
        try sections.joined().write(toFile: "\(directory)/made.cnf", atomically: true, encoding: .utf8)

        // A key on P-256, or of the kind named: `p521`; `compressed`, on
        // P-256 with its point compressed; `e=` and the exponent of an RSA
        // key of 2048 bits; or `rsa` and its size in bits.
        func key(_ name: String, _ kind: String = "p256") throws {
            switch kind {
            case "p256", "p521":
                let curve = kind == "p256" ? "prime256v1" : "secp521r1"
                try runOpenSSL(openssl, ["ecparam", "-name", curve, "-genkey", "-noout", "-out", "\(name).key"], in: directory)
            case "compressed":
                try runOpenSSL(openssl, ["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", "\(name).p.key"], in: directory)
                try runOpenSSL(openssl, ["ec", "-in", "\(name).p.key", "-conv_form", "compressed", "-out", "\(name).key"], in: directory)
            case _ where kind.hasPrefix("e="):
                try runOpenSSL(openssl, ["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048",
                                         "-pkeyopt", "rsa_keygen_pubexp:\(kind.dropFirst(2))", "-out", "\(name).key"], in: directory)
            default:
                try runOpenSSL(openssl, ["genrsa", "-out", "\(name).key", String(kind.dropFirst(3))], in: directory)
            }
        }
        func selfSigned(_ name: String, _ section: String, subject: String? = nil, kind: String = "p256", digest: String = "-sha256") throws {
            try key(name, kind)
            try runOpenSSL(openssl, ["req", "-x509", "-new", "-key", "\(name).key", "-subj", "/CN=\(subject ?? name)", "-days", "3650", digest,
                              "-config", "made.cnf", "-extensions", section, "-out", "\(name).pem"], in: directory)
        }
        var serial = 1
        // `name`, issued by `issuer` with the extensions of `section`, its
        // key the one of `keyOf` where that is given and else a new one of
        // `kind`, and followed in its file by its issuer (and what follows
        // that in its file) where that is no root; signed with `digest`.
        func issue(_ name: String, by issuer: String, _ section: String, keyOf: String? = nil, kind: String = "p256", subject: String? = nil,
                   withIssuer: Bool = false, digest: String = "-sha256") throws {
            if let keyOf = keyOf {
                try FileManager.default.copyItem(atPath: "\(directory)/\(keyOf).key", toPath: "\(directory)/\(name).key")
            } else {
                try key(name, kind)
            }
            try runOpenSSL(openssl, ["req", "-new", "-key", "\(name).key", "-subj", "/CN=\(subject ?? name)", "-config", "made.cnf", "-out", "\(name).csr"], in: directory)
            serial += 1
            try runOpenSSL(openssl, ["x509", "-req", "-in", "\(name).csr", "-CA", "\(issuer).pem", "-CAkey", "\(issuer).key", "-set_serial", "\(serial)",
                              "-days", "3650", digest, "-extfile", "made.cnf", "-extensions", section, "-out", "\(name).pem"], in: directory)
            if withIssuer {
                let both = try String(contentsOfFile: "\(directory)/\(name).pem", encoding: .utf8) + String(contentsOfFile: "\(directory)/\(issuer).pem", encoding: .utf8)
                try both.write(toFile: "\(directory)/\(name).pem", atomically: true, encoding: .utf8)
            }
        }

        try selfSigned("root", "root")
        for use in ["server", "any", "client", "none"] {
            try issue("inter-\(use)", by: "root", "inter_\(use)")
            try issue("leaf-\(use)", by: "inter-\(use)", "leaf", withIssuer: true)
        }
        try issue("leaf-no-use", by: "root", "leaf_no_use")
        try selfSigned("constrained", "constrained")
        try issue("leaf-constrained", by: "constrained", "leaf", subject: "localhost")
        try selfSigned("permitting", "permitting")
        try issue("leaf-permitted", by: "permitting", "leaf", subject: "localhost")
        try selfSigned("self-signed", "leaf", subject: "self-named.test")
        try selfSigned("other", "root", subject: "self-named.test")
        try issue("named-key-ids", by: "other", "named_key_ids", keyOf: "self-signed", subject: "self-named.test")
        try issue("named-no-key-ids", by: "other", "named_no_key_ids", keyOf: "self-signed", subject: "self-named.test")
        try selfSigned("self-constrained", "self_constrained", subject: "self-constrained.test")
        try issue("leaf-mssgc", by: "root", "leaf_mssgc")
        try issue("leaf-nssgc", by: "root", "leaf_nssgc")
        try issue("inter-mssgc", by: "root", "inter_mssgc")
        try issue("leaf-imssgc", by: "inter-mssgc", "leaf", withIssuer: true)
        try issue("leaf-sha1", by: "root", "leaf", digest: "-sha1")
        try issue("leaf-sha512", by: "root", "leaf", digest: "-sha512")
        try issue("leaf-ca", by: "root", "leaf_ca")
        try issue("inter-no-ca", by: "root", "inter_no_ca")
        try issue("leaf-inoca", by: "inter-no-ca", "leaf", withIssuer: true)
        try issue("inter-pathlen", by: "root", "inter_pathlen")
        try issue("inter-below", by: "inter-pathlen", "root", withIssuer: true)
        try issue("leaf-ipathlen", by: "inter-below", "leaf", withIssuer: true)
        try issue("inter-policy", by: "root", "inter_policy")
        try issue("leaf-ipolicy", by: "inter-policy", "leaf", withIssuer: true)
        for kind in ["rsa1024", "rsa2048", "rsa8200", "p521"] {
            // P-521 signs with SHA-384, an algorithm the Rust client takes.
            try selfSigned(kind, "root", kind: kind, digest: kind == "p521" ? "-sha384" : "-sha256")
            try issue("leaf-\(kind)", by: kind, "leaf", digest: kind == "p521" ? "-sha384" : "-sha256")
        }
        try selfSigned("self-sha1", "leaf", subject: "self-sha1.test", digest: "-sha1")
        try selfSigned("self-ca", "leaf_ca", subject: "self-ca.test")
        try issue("inter-compressed", by: "root", "root", kind: "compressed")
        try issue("leaf-icompressed", by: "inter-compressed", "leaf", withIssuer: true)
        for exponent in ["3", "8589934591", "8589934593"] {
            try issue("inter-e\(exponent)", by: "root", "root", kind: "e=\(exponent)")
            try issue("leaf-ie\(exponent)", by: "inter-e\(exponent)", "leaf", withIssuer: true)
        }
        try issue("inter-d1", by: "root", "root")
        for depth in 2...7 {
            try issue("inter-d\(depth)", by: "inter-d\(depth - 1)", "root", withIssuer: true)
        }
        try issue("leaf-deep6", by: "inter-d6", "leaf", withIssuer: true)
        try issue("leaf-deep7", by: "inter-d7", "leaf", withIssuer: true)
        try selfSigned("root-sha1", "root", digest: "-sha1")
        try issue("leaf-rootsha1", by: "root-sha1", "leaf")
        // Signed by its own key with no extensions, as version 1.
        try key("root-v1")
        try runOpenSSL(openssl, ["req", "-new", "-key", "root-v1.key", "-subj", "/CN=root-v1", "-config", "made.cnf", "-out", "root-v1.csr"], in: directory)
        try runOpenSSL(openssl, ["x509", "-req", "-in", "root-v1.csr", "-signkey", "root-v1.key", "-days", "3650", "-sha256", "-out", "root-v1.pem"],
                       in: directory)
        func ofVersion1() throws -> Bool {
            try runOpenSSL(openssl, ["x509", "-in", "root-v1.pem", "-noout", "-text"], in: directory).contains("Version: 1 (0x0)")
        }
        if try !ofVersion1() {
            // OpenSSL 3.2 and later make every certificate of `x509` one of
            // version 3, with key identifiers; `req -x509v1`, which they
            // add, makes one of version 1.
            try runOpenSSL(openssl, ["req", "-x509", "-x509v1", "-config", "made.cnf", "-in", "root-v1.csr", "-key", "root-v1.key",
                                     "-days", "3650", "-sha256", "-out", "root-v1.pem"], in: directory)
            guard try ofVersion1() else {
                throw OpenSSLFailed(arguments: ["root-v1.pem"], said: "not of version 1")
            }
        }
        try issue("leaf-rootv1", by: "root-v1", "leaf")
        return directory
    }

    /// The rules of the Rust client's verifier (webpki) with `tls_ca`, in
    /// real handshakes with certificates made for the test, for a host's
    /// name and for an address: a certificate of the file that names
    /// itself as its issuer is its own authority only where its own key
    /// signed it (R4); every authority between the server's certificate
    /// and the file's, and the server's own, is for serving TLS where it
    /// says what it is for, a list of any use alone or of none not being
    /// that (R5); and the constraints on names of the file's authority
    /// hold (R6), as do those of the server's own certificate where it is
    /// its own authority (refused where it has any). Serving TLS is not
    /// Server Gated Cryptography (R7); certificates are signed, and keys
    /// are, as the Rust client takes them (R8); the server's certificate
    /// is no authority's and those between are (R9); and none of these is
    /// critical in an extension that client does not read (R10). The
    /// server refuses to serve a certificate of its own that is, so only
    /// an authority's is tried. Keys are read as ring reads them, EC
    /// points uncompressed and RSA exponents odd from 3 to 2^33 - 1 (R11),
    /// and no more than six authorities stand between the server's
    /// certificate and the file's (R12); the authority of the file is
    /// asked none of these but its key, so one signed with SHA-1 or of
    /// version 1 is taken. On Linux, the same with `tls=on`, the
    /// system's authorities being `root`, `root-sha1` and `root-v1`
    /// (`SSL_CERT_FILE`).
    func testMadeCertificatesAreTakenOrRefusedAsTheRustClientTakesThem() throws {
        if embeddedRun {
            throw XCTSkip(serverAlone)
        }
        let made = try madeCertificates()
        // The certificate a server serves, the file of `tls_ca`, and
        // whether the Rust client takes it.
        let cases: [(served: String, authority: String, taken: Bool)] = [
            ("self-signed", "self-signed", true),
            ("named-key-ids", "named-key-ids", false),
            ("named-no-key-ids", "named-no-key-ids", false),
            ("self-constrained", "self-constrained", false),
            ("leaf-server", "root", true),
            ("leaf-server", "inter-server", true),
            ("leaf-any", "root", false),
            ("leaf-client", "root", false),
            ("leaf-none", "root", false),
            ("leaf-no-use", "root", false),
            ("leaf-constrained", "constrained", false),
            ("leaf-permitted", "permitting", true),
            ("leaf-mssgc", "root", false),
            ("leaf-nssgc", "root", false),
            ("leaf-imssgc", "root", false),
            ("leaf-sha1", "root", false),
            ("leaf-sha512", "root", false),
            ("self-sha1", "self-sha1", false),
            ("leaf-rsa1024", "rsa1024", false),
            ("leaf-rsa2048", "rsa2048", true),
            ("leaf-p521", "p521", false),
            ("leaf-ca", "root", false),
            ("self-ca", "self-ca", false),
            ("leaf-inoca", "root", false),
            ("leaf-ipathlen", "root", false),
            ("leaf-ipolicy", "root", false),
            ("leaf-icompressed", "root", false),
            ("leaf-ie3", "root", true),
            ("leaf-ie8589934591", "root", true),
            ("leaf-ie8589934593", "root", false),
            ("leaf-rsa8200", "rsa8200", false),
            ("leaf-deep6", "root", true),
            ("leaf-deep7", "root", false),
            ("leaf-rootsha1", "root-sha1", true),
            ("leaf-rootv1", "root-v1", true),
        ]
        var servers: [String: Server] = [:]
        for (served, authority, taken) in cases {
            let server: Server
            if let running = servers[served] {
                server = running
            } else {
                var options = ServerOptions(tls: "required")
                options.certificate = "\(made)/\(served)"
                server = try own(options)
                servers[served] = server
            }
            for name in ["localhost", "127.0.0.1"] {
                var config = server.config()
                config.tls = Tls.authority("\(made)/\(authority).pem", name: name)
                if taken {
                    XCTAssertNoThrow(try Client.connect(config).close(), "\(served) with tls_ca \(authority), for \(name)")
                } else {
                    let error = failure(.connection) { try Client.connect(config) }
                    XCTAssertTrue(error?.message.contains("the TLS handshake with the database at ") ?? false,
                                  "\(served) with tls_ca \(authority), for \(name): \(String(describing: error))")
                }
            }
        }
        #if !canImport(Network)
        let before = ProcessInfo.processInfo.environment["SSL_CERT_FILE"]
        let roots = try ["root", "root-sha1", "root-v1"].map { try String(contentsOfFile: "\(made)/\($0).pem", encoding: .utf8) }.joined()
        try roots.write(toFile: "\(made)/system.pem", atomically: true, encoding: .utf8)
        setenv("SSL_CERT_FILE", "\(made)/system.pem", 1)
        defer {
            if let before = before {
                setenv("SSL_CERT_FILE", before, 1)
            } else {
                unsetenv("SSL_CERT_FILE")
            }
        }
        for (served, taken) in [("leaf-server", true), ("leaf-mssgc", false), ("leaf-imssgc", false), ("leaf-sha512", false),
                                ("leaf-ca", false), ("leaf-ipolicy", false), ("leaf-icompressed", false), ("leaf-ie8589934593", false),
                                ("leaf-deep6", true), ("leaf-deep7", false), ("leaf-rootsha1", true), ("leaf-rootv1", true)] {
            for name in ["localhost", "127.0.0.1"] {
                var config = try XCTUnwrap(servers[served]).config()
                config.tls = Tls(name: name)
                if taken {
                    XCTAssertNoThrow(try Client.connect(config).close(), "\(served) with tls=on, for \(name)")
                } else {
                    let error = failure(.connection) { try Client.connect(config) }
                    XCTAssertTrue(error?.message.contains("the TLS handshake with the database at ") ?? false,
                                  "\(served) with tls=on, for \(name): \(String(describing: error))")
                }
            }
        }
        #endif
        // Exactly the certificate, a name being signed by another key is
        // in the way of nothing: the server holds the key.
        for served in ["named-key-ids", "named-no-key-ids"] {
            var config = try XCTUnwrap(servers[served]).config()
            config.tls = Tls.certificate("\(made)/\(served).pem")
            XCTAssertNoThrow(try Client.connect(config).close(), served)
        }
    }

    /// A client asked for TLS never talks in the clear instead.
    func testAClientAskedForTlsDoesNotTalkToAServerThatServesNone() throws {
        let server = try own()
        refused(server.tlsConfig(), "does not serve TLS")
        try server.admin().close()
    }

    func testAResultLargerThanAFrameArrivesWholeUnderTls() throws {
        let server = try own(ServerOptions(tls: "required"))
        let db = try server.client("test", Settings())
        defer {
            db.close()
        }
        try db.createTable(TableDef("big").column(ColumnDef("id", .int)).column(ColumnDef("body", .text)).primaryKey(["id"]))
        let body = String(repeating: "0123456789abcdef", count: 8192)  // 128 KiB
        for start in stride(from: 0, to: 48, by: 8) {
            var insert = Insert.into("big").columns(["id", "body"])
            for n in start..<(start + 8) {
                insert = insert.values([n, "\(n):\(body)"])
            }
            _ = try db.insert(insert)
        }
        let rows = try db.query(Query.table("big").planned())
        XCTAssertEqual(rows.count, 48)
        for row in rows {
            XCTAssertEqual(row["body"].stringValue, "\(row["id"].intValue ?? -1):\(body)")
        }
    }

    /// Where TLS is optional, one port serves a client in the clear and
    /// one under TLS.
    func testAServerWhereTlsIsOptionalServesBoth() throws {
        let server = try own(ServerOptions(tls: "optional"))
        let clear = try server.client("test", Settings())
        defer {
            clear.close()
        }
        try clear.createTable(numbers())
        _ = try clear.insert(Insert.into("t").set("id", 1))
        let secure = try Client.connect(server.tlsConfig("test"))
        defer {
            secure.close()
        }
        XCTAssertEqual(try ids(secure), [.int(1)])
    }
}
