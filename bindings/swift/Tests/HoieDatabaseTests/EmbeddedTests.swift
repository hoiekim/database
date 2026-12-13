// What a directory held in this process does that a server does not: it
// is opened and closed by the application, one process at a time, and a
// client of it is the client of `HoieDatabaseClient`. That the client
// works on it, request by request, is the client's own suite, run with
// `DATABASE_TEST_EMBEDDED`.

import Foundation
import XCTest
import HoieDatabase

private func accounts() -> TableDef {
    return TableDef("accounts").column(ColumnDef("id", .int)).column(ColumnDef("balance", .int)).primaryKey(["id"])
}

private func balances(_ db: Client) throws -> [Value] {
    return try db.query(Query.table("accounts")).column("balance")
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
        return printed.trimmingCharacters(in: .whitespacesAndNewlines)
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
        code(.unavailable) { try db.query(Query.table("accounts")) }
        // Asked for again, it is a new one.
        XCTAssertEqual(try here.database("shop").describe(), [])
    }
}
