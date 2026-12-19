// What a directory held in this process does that a server does not: it
// is opened and closed by the application, one process at a time, and a
// client of it is the client of `HoieDatabaseClient`. That the client
// works on it, request by request, is the client's own suite, run with
// `DATABASE_TEST_EMBEDDED`.

import Foundation
import XCTest
@testable import HoieDatabase
@testable import HoieDatabaseClient

private func accounts() -> TableDef {
    return TableDef("accounts").column(ColumnDef("id", .int)).column(ColumnDef("balance", .int)).primaryKey(["id"])
}

private func balances(_ db: Client) throws -> [Value] {
    return try db.query(Query.table("accounts").planned()).column("balance")
}

/// The program the tests run as another process: built beside the tests,
/// in the same directory.
private func elsewhereProgram() -> URL {
    #if os(macOS)
    let directory = Bundle(for: EmbeddedTests.self).bundleURL.deletingLastPathComponent()
    #else
    let directory = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
    #endif
    return directory.appendingPathComponent("HoieDatabaseElsewhere")
}

final class EmbeddedTests: XCTestCase {
    private var path: String = ""

    override func setUpWithError() throws {
        try super.setUpWithError()
        let directory = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("hoie-database-test-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        addTeardownBlock {
            try? FileManager.default.removeItem(at: directory)
        }
        path = directory.appendingPathComponent("data").path
    }

    /// Runs `HoieDatabaseElsewhere <path> <command>` as a process of its
    /// own: what it printed. It throws if the process fails, or does not
    /// end of itself within a minute.
    private func elsewhere(_ command: String) throws -> String {
        return try elsewhere(command, at: path).printed
    }

    /// The same on the data directory `at`: what it printed, and what it
    /// wrote to its standard error.
    private func elsewhere(_ command: String, at path: String) throws -> (printed: String, said: String) {
        let program = elsewhereProgram()
        guard FileManager.default.fileExists(atPath: program.path) else {
            throw DbError(.io, "\(program.path) is not there: it is built with the tests, with DATABASE_TEST_EMBEDDED set")
        }
        let process = Process()
        process.executableURL = program
        process.arguments = [path, command]
        let output = Pipe()
        let errors = Pipe()
        process.standardOutput = output
        process.standardError = errors
        try process.run()
        let deadline = Date().addingTimeInterval(60)
        while process.isRunning && Date() < deadline {
            usleep(20_000)
        }
        if process.isRunning {
            process.terminate()
            process.waitUntilExit()
            throw DbError(.timeout, "HoieDatabaseElsewhere \(command) did not end within a minute")
        }
        let printed = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        let said = String(decoding: errors.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        if process.terminationStatus != 0 {
            throw DbError(.io, said.trimmingCharacters(in: .whitespacesAndNewlines))
        }
        return (printed.trimmingCharacters(in: .whitespacesAndNewlines), said)
    }

    @discardableResult
    private func code<T>(_ expected: ErrorCode, file: StaticString = #filePath, line: UInt = #line, _ call: () throws -> T) -> DbError? {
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

    func testAClientOfTheDirectoryIsTheClientOfHoieDatabaseClientAndItsOwner() throws {
        let here = try Embedded.open(path)
        defer {
            try? here.close()
        }
        let db: Client = try here.database("shop")
        try db.createTable(accounts())
        _ = try db.insert(Insert.into("accounts").set("id", 1).set("balance", 10))
        _ = try db.transaction { tx in try tx.update(Update.table("accounts").key([1]).set("balance", 11)) }
        XCTAssertEqual(try balances(db), [.int(11)])

        // Whoever holds the directory is its administrator, with no
        // password.
        let admin = try here.admin()
        code(.invalidRequest) { try admin.admin.createDatabase("other", password: "") }
        try admin.admin.createDatabase("other", password: "other-password")
        XCTAssertEqual(try admin.admin.listDatabases().sorted(), ["other", "shop"])
        try admin.admin.dropDatabase("other")
        XCTAssertEqual(try admin.admin.listDatabases(), ["shop"])
        // A dump is a server's, streamed to a connection.
        let dump = code(.invalidRequest) { try admin.admin.dump { _ in } }
        XCTAssertTrue(dump?.message.contains("database dump") ?? false, "\(String(describing: dump))")
        // A name that cannot be a database's is refused as a server
        // refuses it.
        code(.invalidRequest) { try here.database("no/such name") }
    }

    func testWhatWasCommittedIsThereWhenTheDirectoryIsOpenedAgain() throws {
        // Each opening is done with, every handle of it let go of, before
        // the next: the files are held until then.
        func firstOpening() throws {
            let here = try Embedded.open(path)
            let db = try here.database("shop")
            try db.createTable(accounts())
            _ = try db.insert(Insert.into("accounts").set("id", 1).set("balance", 10))
            try here.close()
        }
        func balancesNow() throws -> [Value] {
            let here = try Embedded.open(path)
            defer {
                try? here.close()
            }
            return try balances(here.database("shop"))
        }
        try firstOpening()

        // Opened again after a clean close, in this process. Then written
        // to by another that ends without closing, as a process that is
        // killed ends, and with its client idle: an idle client keeps no
        // process alive. The next opening replays the log.
        XCTAssertEqual(try balancesNow(), [.int(10)])
        _ = try elsewhere("insert")
        XCTAssertEqual(try balancesNow(), [.int(10), .int(20)])
    }

    func testOneProcessHasTheDirectoryAtATime() throws {
        func hold() throws {
            let here = try Embedded.open(path)
            try here.database("shop").close()
            XCTAssertThrowsError(try Embedded.open(path)) { error in
                XCTAssertEqual((error as? DbError)?.code, .io, "\(error)")
                XCTAssertTrue((error as? DbError)?.message.contains("in use") ?? false, "\(error)")
            }
            XCTAssertThrowsError(try elsewhere("open")) { error in
                XCTAssertTrue((error as? DbError)?.message.contains("in use") ?? false, "\(error)")
            }
            try here.close()
        }
        try hold()
        XCTAssertEqual(try elsewhere("list"), "shop")
    }

    func testClosingTheDirectoryEndsTheClientsMadeFromIt() throws {
        let here = try Embedded.open(path)
        let db = try here.database("shop")
        try db.ping()
        try here.close()
        code(.unavailable) { try db.ping() }
        code(.unavailable) { try here.database("shop") }
        try here.close()
    }

    func testADatabaseThatWasDroppedIsGoneForThoseWhoHeldIt() throws {
        let here = try Embedded.open(path)
        defer {
            try? here.close()
        }
        let db = try here.database("shop")
        try db.createTable(accounts())
        try here.admin().admin.dropDatabase("shop")
        code(.unavailable) { try db.query(Query.table("accounts").planned()) }
        // Asked for again, it is a new one.
        XCTAssertEqual(try here.database("shop").describe(), [])
    }

    /// The whole number in `report` just before ` <after>`, on its line
    /// that starts `line`.
    private func number(in report: String, on line: String, before after: String) throws -> Int {
        let found = try XCTUnwrap(report.split(separator: "\n").first { $0.trimmingCharacters(in: .whitespaces).hasPrefix(line) }, report)
        let end = try XCTUnwrap(found.range(of: " " + after), report)
        let before = found[found.startIndex..<end.lowerBound]
        return try XCTUnwrap(Int(before.split(separator: " ").last ?? ""), report)
    }

    func testADirectoryIsOpenedAsItsSettingsSay() throws {
        let top = URL(fileURLWithPath: path).deletingLastPathComponent()
        for sync in [false, true] {
            let cacheMB: UInt64 = sync ? 5 : 3
            let archive = top.appendingPathComponent("archive-\(sync)").path
            let here = try Embedded.open(top.appendingPathComponent("data-\(sync)").path, cacheMB: cacheMB, sync: sync, lockWait: 0.2, archive: archive)
            let db = try here.database("shop")
            try db.createTable(accounts())
            let before = try number(in: db.admin.stats(), on: "database shop:", before: "syncs of the log")
            for id in 1...5 {
                _ = try db.insert(Insert.into("accounts").set("id", id).set("balance", 0))
            }
            let report = try db.admin.stats()
            XCTAssertEqual(try number(in: report, on: "cache:", before: "pages"), Int(cacheMB) * (1 << 20) / 8192)
            // Each of the five commits is synced, or none is.
            let synced = try number(in: report, on: "database shop:", before: "syncs of the log") - before
            XCTAssertTrue(sync ? synced >= 5 : synced == 0, "\(synced) syncs of the log for five commits, with sync \(sync)")
            XCTAssertTrue(report.split(separator: "\n").contains { $0.hasPrefix("archive of shop:") }, report)
            // A write waits for the write lock as long as the directory says.
            let tx = try db.begin()
            _ = try tx.update(Update.table("accounts").key([1]).set("balance", 1))
            let waited = code(.lockTimeout) { try here.database("shop").insert(Insert.into("accounts").set("id", 9).set("balance", 0)) }
            XCTAssertTrue(waited?.message.contains("waited 200ms for the write lock") ?? false, "\(String(describing: waited))")
            try tx.rollback()
            try here.close()
            XCTAssertFalse(try FileManager.default.contentsOfDirectory(atPath: archive).isEmpty)
        }
        // Unless changed, each setting is a server's.
        let here = try Embedded.open(path)
        defer {
            try? here.close()
        }
        XCTAssertEqual(try number(in: here.admin().admin.stats(), on: "cache:", before: "pages"), 32 * (1 << 20) / 8192)
    }

    func testADirectoryLogsItsSlowStatementsAndPlansItsQueriesAsItsSettingsSay() throws {
        let top = URL(fileURLWithPath: path).deletingLastPathComponent()
        // The line the other process logged for its query.
        func slowQuery(_ command: String) throws -> String {
            let said = try elsewhere(command, at: top.appendingPathComponent(command).path).said
            let line = said.split(separator: "\n").first { $0.hasPrefix("database: slow:") && $0.contains("query") }
            return String(try XCTUnwrap(line, "no slow query in \(said)"))
        }
        // Planned, the query reads the one row its key names; not, the whole table.
        XCTAssertTrue(try slowQuery("planned").contains("read 0 index entries and 1 rows; chose "))
        XCTAssertTrue(try slowQuery("unplanned").hasSuffix("read 0 index entries and 10 rows"))
        let quiet = try elsewhere("quiet", at: top.appendingPathComponent("quiet").path).said
        XCTAssertFalse(quiet.contains("database: slow:"), quiet)
    }

    func testSettingsThatCannotBeAreRefusedBeforeAnythingIsOpened() throws {
        let refused: [() throws -> Embedded] = [
            { try Embedded.open(self.path, cacheMB: UInt64.max) },
            { try Embedded.open(self.path, lockWait: -1) },
            { try Embedded.open(self.path, slowStatement: -0.001) },
            { try Embedded.open(self.path, archiveEvery: Double.nan) },
            { try Embedded.open(self.path, lockWait: .infinity) },
            { try Embedded.open(self.path, slowStatement: .infinity) },
            { try Embedded.open(self.path, archiveEvery: 18_446_744_073_709_551_616.0) },
            { try Embedded.open(self.path, archive: "") },
            { try Embedded.open(self.path, archiveKeep: Embedded.longestArchiveKeep + 1) },
        ]
        for attempt in refused {
            let why = code(.invalidRequest) { try attempt() }
            XCTAssertTrue(why?.message.hasPrefix("invalid setting of the directory: ") ?? false, "\(String(describing: why))")
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: path))
        // The longest an archive keeps is allowed.
        let archive = URL(fileURLWithPath: path).deletingLastPathComponent().appendingPathComponent("archive").path
        try Embedded.open(path, archive: archive, archiveKeep: Embedded.longestArchiveKeep).close()
    }

    func testSerialBeginsASerialTransactionOnTheDirectorysConnection() throws {
        let here = try Embedded.open(path)
        defer {
            try? here.close()
        }
        // A client of the directory as Embedded makes one, on connections
        // that count the serial transactions they begin.
        let shop = try here.handle("shop")
        let begun = Seen()
        var config = Config(host: "", port: 0, database: "shop")
        config.lockWait = 7
        let db = try Client.connect(config, connector: { Counting(shop.connect(), begun) })
        try db.createTable(accounts())
        _ = try db.insert(Insert.into("accounts").set("id", 1).set("balance", 100))
        let seen = try db.serial { tx -> Int64 in
            let before = try XCTUnwrap(try tx.get("accounts", [1])?["balance"].intValue)
            _ = try tx.update(Update.table("accounts").key([1]).set("balance", before - 30))
            return before
        }
        XCTAssertEqual(seen, 100)
        XCTAssertEqual(begun.lockWaits, [7])
        XCTAssertEqual(try balances(db), [.int(70)])
        XCTAssertThrowsError(try db.serial { tx -> Void in
            _ = try tx.update(Update.table("accounts").key([1]).set("balance", 0))
            throw DbError(.invalidRequest, "insufficient funds")
        })
        XCTAssertEqual(try balances(db), [.int(70)])
        XCTAssertEqual(begun.lockWaits.count, 2)
        db.close()
        shop.release()
        // A client of Embedded does the same.
        let held = try here.database("other")
        try held.createTable(accounts())
        try held.serial { tx -> Void in
            _ = try tx.insert(Insert.into("accounts").set("id", 1).set("balance", 5))
        }
        XCTAssertEqual(try balances(held), [.int(5)])
    }

    /// A connection of the directory keeps no prepared statement, as a
    /// server's does: each run sends its statement, in one call.
    func testAPreparedStatementIsSentWholeEachTime() throws {
        let here = try Embedded.open(path)
        defer {
            try? here.close()
        }
        let shop = try here.handle("shop")
        let seen = Seen()
        var config = Config(host: "", port: 0, database: "shop")
        config.poolSize = 1
        let db = try Client.connect(config, connector: { Counting(shop.connect(), seen) })
        try db.createTable(accounts())
        _ = try db.insert(Insert.into("accounts").set("id", 1).set("balance", 100))
        let byId = Prepared(Query.table("accounts").key([param(0)]))
        let before = seen.frames.count
        for _ in 0..<5 {
            XCTAssertEqual(try db.execute(byId, [1]).column("balance"), [.int(100)])
        }
        let runs = try seen.frames[before...].map { try carriesItsStatement($0) }
        XCTAssertEqual(runs, [Bool?](repeating: true, count: 5))
        db.close()
        shop.release()
    }

    /// A database asked for with settings takes each into its client's
    /// `Config`, the runs a transaction makes beside other writers too.
    func testADatabaseAskedForWithSettingsTakesThemAll() throws {
        let here = try Embedded.open(path, lockWait: 0.2)
        defer {
            try? here.close()
        }
        let db = try here.database("shop", optimisticRuns: 0)
        try db.createTable(accounts())
        _ = try db.insert(Insert.into("accounts").set("id", 1).set("balance", 100))
        let other = try here.database("shop")
        // With no runs beside the others, a transaction holds the write
        // lock from its first statement: another writer waits for it as
        // long as the directory says, and gives up.
        try db.transaction { tx -> Void in
            _ = try tx.get("accounts", [1])
            let waited = code(.lockTimeout) { try other.insert(Insert.into("accounts").set("id", 2).set("balance", 0)) }
            XCTAssertTrue(waited?.message.contains("waited 200ms for the write lock") ?? false, "\(String(describing: waited))")
        }
        XCTAssertEqual(try balances(db), [.int(100)])
        XCTAssertThrowsError(try here.database("shop", optimisticRuns: -1))
    }
}

/// What `Counting` connections were asked: the frames of their calls,
/// and the lock waits of the serial transactions they began.
private final class Seen {
    var frames: [[UInt8]] = []
    var lockWaits: [Double] = []
}

/// Whether `frame`, as the client hands it to a connection, runs a
/// prepared statement with the statement itself; nil if it runs none.
private func carriesItsStatement(_ frame: [UInt8]) throws -> Bool? {
    let r = Reader(Array(frame[4...]))
    _ = try r.varint()
    guard try r.u8() == kPrepared else {
        return nil
    }
    _ = try r.varint()
    return try r.u8() == 1
}

/// A connection of the directory that counts its calls and the serial
/// transactions it begins.
private final class Counting: Transport {
    private let inner: any Transport
    private let seen: Seen

    init(_ inner: any Transport, _ seen: Seen) {
        self.inner = inner
        self.seen = seen
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        seen.frames.append(frame)
        return try inner.call(frame, timeout: timeout)
    }

    func beginSerial(lockWait: Double, timeout: Double?) throws -> [UInt8]? {
        // Nil: the connection has none, and the client falls back to an exclusive one.
        let answer = try inner.beginSerial(lockWait: lockWait, timeout: timeout)
        if answer != nil {
            seen.lockWaits.append(lockWait)
        }
        return answer
    }

    func close() {
        inner.close()
    }
}
