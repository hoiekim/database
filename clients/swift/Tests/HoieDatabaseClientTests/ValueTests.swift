// How Swift values stand for the database's, and the client's own parts
// that need no server: URLs, rows and the pool.

import Foundation
import XCTest
@testable import HoieDatabaseClient

private func encode(_ value: Value) throws -> [UInt8] {
    let w = Writer()
    try putValue(w, value)
    return w.buf
}

private func decode(_ data: [UInt8]) throws -> Value {
    let r = Reader(data)
    let value = try getValue(r)
    try r.finish()
    return value
}

private func back(_ value: Value) throws -> Value {
    return try decode(encode(value))
}

final class ValueMappingTests: XCTestCase {
    func testEachSwiftTypeHasOneKind() throws {
        let one = uuidFrom([UInt8](repeating: 0, count: 15) + [7])
        let tags: [(UInt8, any ValueConvertible)] = [
            (tagNull, Value.null),
            (tagTrue, true),
            (tagFalse, false),
            (tagInt, 7),
            (tagInt, Int32(7)),
            (tagFloat, 7.0),
            (tagDecimal, DecimalValue(7)),
            (tagText, "7"),
            (tagBytes, Data([0x37])),
            (tagUuid, one),
            (tagTimestamp, Timestamp(micros: 7)),
            (tagDate, CalendarDate(days: 7)),
            (tagJson, ["seven": 7] as JSON),
            (tagList, [7]),
            (tagNull, Optional<Int>.none),
            (tagInt, Optional<Int>.some(7)),
        ]
        for (tag, value) in tags {
            XCTAssertEqual(try encode(value.databaseValue).first, tag, "\(value)")
        }
        XCTAssertEqual(try encode(Data([0x37]).databaseValue), try encode(.bytes([0x37])))
        XCTAssertEqual(try encode(Timestamp(Date(timeIntervalSince1970: 7)).databaseValue), try encode(.timestamp(Timestamp(micros: 7_000_000))))
    }

    func testIntegersAre64Bit() throws {
        let numbers: [Int64] = [0, 1, -1, 63, 64, -64, -65, 1 << 53, Int64.max, Int64.min]
        for n in numbers {
            XCTAssertEqual(try back(.int(n)), .int(n))
        }
        XCTAssertEqual(try encode(.int(0)), [0x03, 0x00])
        XCTAssertEqual(try encode(.int(-1)), [0x03, 0x01])
        XCTAssertEqual(try encode(.int(1)), [0x03, 0x02])
    }

    func testFloatsKeepTheirBits() throws {
        for x in [0.0, -0.0, 1.5, Double.infinity, -Double.infinity, Double.leastNonzeroMagnitude] {
            XCTAssertEqual(try back(.float(x)).doubleValue?.bitPattern, x.bitPattern)
        }
        XCTAssertEqual(try back(.float(Double.nan)).doubleValue?.isNaN, true)
    }

    func testDecimalsAreExact() throws {
        let texts = [
            "0",
            "-12345.67",
            "0.000001",
            "5.00",
            "123456789012345678.90",
            "170141183460469231731687303715884105727",
            "-0.000000000000000000000000000001",
        ]
        for text in texts {
            let read = try back(.decimal(DecimalValue(text)))
            XCTAssertEqual(read.decimalValue?.description, text)
        }
        XCTAssertEqual(try DecimalValue("1E+3").description, "1000")
        XCTAssertEqual(try DecimalValue("-0").description, "0")
        XCTAssertEqual(try DecimalValue("1.5e2").description, "150")
        XCTAssertEqual(try DecimalValue("15E-1").description, "1.5")
        XCTAssertEqual(try DecimalValue("1E+38"), try DecimalValue("100000000000000000000000000000000000000"))
        XCTAssertEqual(try DecimalValue("0E+100000000"), DecimalValue(0))
        XCTAssertEqual(try DecimalValue(mantissa: -1234567, scale: 2).description, "-12345.67")
        XCTAssertEqual(try DecimalValue("5.00"), try DecimalValue("5"))
        let bad = [
            "NaN",
            "Infinity",
            "",
            "-",
            "1.2.3",
            "1e",
            "1e-31",
            "170141183460469231731687303715884105728",
            "1E+39",
            "1234567890123456789012345678901234567890",
        ]
        for text in bad {
            XCTAssertThrowsError(try DecimalValue(text), text) { error in
                XCTAssertTrue(error is ValueError, "\(error)")
            }
        }
        XCTAssertThrowsError(try DecimalValue(mantissa: 1, scale: 31))
        // A large exponent is refused before its power of ten is worked
        // out.
        let started = Date()
        for text in ["1E+10000000", "1E+999999999999999999"] {
            XCTAssertThrowsError(try DecimalValue(text), text)
        }
        XCTAssertLessThan(Date().timeIntervalSince(started), 1.0)
    }

    func testAWireDecimalPastItsLimitsIsRefused() {
        // Scale 31, and a mantissa of i128::MIN: neither is a decimal.
        let scale31: [UInt8] = [tagDecimal, 31] + [UInt8](repeating: 0, count: 16)
        let lowest: [UInt8] = [tagDecimal, 0] + [UInt8](repeating: 0, count: 15) + [0x80]
        for frame in [scale31, lowest] {
            XCTAssertThrowsError(try decode(frame)) { error in
                XCTAssertEqual((error as? DbError)?.code, .connection)
            }
        }
    }

    func testTimestampsAreMicrosecondsInUtc() throws {
        let moment = Timestamp(micros: 1_772_706_030_123_456)
        XCTAssertEqual(moment.description, "2026-03-05T10:20:30.123456Z")
        XCTAssertEqual(try back(.timestamp(moment)), .timestamp(moment))
        XCTAssertEqual(try Timestamp(Date(timeIntervalSince1970: 1)).micros, 1_000_000)
        XCTAssertEqual(Timestamp(micros: -1).description, "1969-12-31T23:59:59.999999Z")
        XCTAssertEqual(try back(.timestamp(Timestamp(micros: Int64.max))), .timestamp(Timestamp(micros: Int64.max)))
        XCTAssertEqual(try back(.timestamp(Timestamp(micros: Int64.min))), .timestamp(Timestamp(micros: Int64.min)))
        XCTAssertEqual(Timestamp(micros: 0).date, Date(timeIntervalSince1970: 0))
        XCTAssertThrowsError(try Timestamp(Date(timeIntervalSince1970: 1e16)))
    }

    func testDatesAreDays() throws {
        XCTAssertEqual(try CalendarDate(year: 2026, month: 3, day: 5).days, 20_517)
        XCTAssertEqual(CalendarDate(days: 20_517).description, "2026-03-05")
        XCTAssertEqual(CalendarDate(days: -1).description, "1969-12-31")
        let leap = try CalendarDate(year: 2024, month: 2, day: 29)
        XCTAssertEqual(leap.ymd.year, 2024)
        XCTAssertEqual(leap.ymd.month, 2)
        XCTAssertEqual(leap.ymd.day, 29)
        XCTAssertThrowsError(try CalendarDate(year: 2026, month: 2, day: 29))
        XCTAssertThrowsError(try CalendarDate(year: 2026, month: 13, day: 1))
        XCTAssertEqual(try back(.date(CalendarDate(days: Int32.max))), .date(CalendarDate(days: Int32.max)))
        XCTAssertEqual(try back(.date(CalendarDate(days: Int32.min))), .date(CalendarDate(days: Int32.min)))
        // A day past 32 bits on the wire is refused.
        let w = Writer()
        w.u8(tagDate)
        w.zigzag(Int64(Int32.max) + 1)
        XCTAssertThrowsError(try decode(w.buf))
    }

    func testJsonIsWrittenCompactlyAndReadParsed() throws {
        let doc: JSON = ["a": [1, 2.5, .null, ["b": "c"]], "é": "ü\n\"\\"]
        let written = try encode(.json(doc))
        XCTAssertEqual(written.first, tagJson)
        XCTAssertEqual(String(decoding: written[2...], as: UTF8.self), "{\"a\":[1,2.5,null,{\"b\":\"c\"}],\"é\":\"ü\\n\\\"\\\\\"}")
        XCTAssertEqual(try back(.json(doc)), .json(doc))
        XCTAssertEqual(try back(.json([1, "two"])), .json([1, "two"]))
        XCTAssertEqual(try back(.json(.null)), .json(.null))
        XCTAssertEqual(try back(.json("text")), .json("text"))
        XCTAssertThrowsError(try encode(.json(["x": .double(Double.nan)])))
        // The server keeps JSON integers within 64 bits, signed or not.
        let wide: JSON = ["a": [.uint(UInt64.max), .int(Int64.min)], "b": true]
        XCTAssertEqual(try back(.json(wide)), .json(wide))
        XCTAssertEqual(try JSON.parse("18446744073709551615"), .uint(UInt64.max))
        XCTAssertEqual(try JSON.parse("-9223372036854775808"), .int(Int64.min))
        XCTAssertEqual(try JSON.parse("[1e2, 0.5]"), [.double(100), .double(0.5)])
        // Members keep their order, and a key given twice is the last.
        let repeated = try JSON.parse("{\"b\":1,\"a\":2,\"b\":3}")
        XCTAssertEqual(try repeated.serialized(), "{\"b\":1,\"a\":2,\"b\":3}")
        XCTAssertEqual(repeated["b"], .int(3))
        XCTAssertEqual(try JSON.parse("\"\\ud83d\\ude80 \\u00e9\"").stringValue, "\u{1F680} é")
        XCTAssertEqual(try (["c": "\u{1}"] as JSON).serialized(), "{\"c\":\"\\u0001\"}")
        for bad in ["", "[1,]", "{\"a\"}", "01", "1.", "\"\\ud800\"", "nul", "[1] 2", "\"\u{1}\"", "1e400", "-1e400"] {
            XCTAssertThrowsError(try JSON.parse(bad), bad) { error in
                XCTAssertTrue(error is ValueError, "\(error)")
            }
        }
        // Nesting past what the server reads is refused, not a crash.
        let deep = String(repeating: "[", count: 10_000) + String(repeating: "]", count: 10_000)
        XCTAssertThrowsError(try JSON.parse(deep))
        // A JSON value on the wire that is not JSON is a malformed message.
        let w = Writer()
        w.u8(tagJson)
        w.text("{")
        XCTAssertThrowsError(try decode(w.buf)) { error in
            XCTAssertEqual((error as? DbError)?.code, .connection)
        }
    }
}

/// Answers a greeting, and every other request with OK.
private final class FakeTransport: Transport {
    var closed = false

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        let r = Reader(Array(frame[4...]))
        _ = try r.varint()
        let kind = try r.u8()
        let w = Writer()
        if kind == kHello {
            w.u8(rHello)
            w.u32(protocolVersion)
            w.text("fake")
        } else {
            w.u8(rOk)
        }
        let length = UInt32(w.buf.count)
        return [UInt8(length & 0xFF), UInt8(length >> 8 & 0xFF), UInt8(length >> 16 & 0xFF), UInt8(length >> 24)] + w.buf
    }

    func close() {
        closed = true
    }
}

final class PoolWithoutServerTests: XCTestCase {
    /// A transaction dropped without `commit` or `rollback` closes its
    /// connection, which ends it on the server, and frees its slot.
    func testAForgottenTransactionClosesItsConnection() throws {
        var made: [FakeTransport] = []
        var config = Config(host: "", port: 0, database: "shop")
        config.poolSize = 1
        let client = try Client.connect(config, connector: {
            let transport = FakeTransport()
            made.append(transport)
            return transport
        })
        XCTAssertEqual(made.count, 1)
        func forget() throws {
            let tx = try client.begin()
            XCTAssertFalse(tx.ended)
        }
        try forget()
        XCTAssertTrue(made[0].closed)
        // The pool's one slot is free again: a lease that never came back
        // would leave this waiting for ever, so it waits on another thread.
        let done = DispatchSemaphore(value: 0)
        let failures = Collected<Error>()
        DispatchQueue.global().async {
            do {
                try client.ping()
            } catch {
                failures.add(error)
            }
            done.signal()
        }
        XCTAssertEqual(done.wait(timeout: .now() + 5), .success, "the slot was not freed")
        XCTAssertTrue(failures.all.isEmpty, "\(failures.all)")
        XCTAssertEqual(made.count, 2)
        XCTAssertFalse(made[1].closed)
    }

    /// A file TLS needs that cannot be used is told as that, before any
    /// connection is made: port 1 has no server.
    func testATlsFileThatCannotBeUsedIsToldBeforeConnecting() throws {
        let files: [(Tls, String)] = [
            (Tls.authority("/nowhere/ca.pem"), "/nowhere/ca.pem"),
            (Tls.authority(tlsFixture("server.key")), "holds no certificate"),
            (Tls.certificate("/nowhere/server.pem"), "/nowhere/server.pem"),
            (Tls.certificate(tlsFixture("server.key")), "holds no certificate"),
        ]
        for (tls, said) in files {
            var config = Config(host: "127.0.0.1", port: 1, database: "shop", password: "pw")
            config.tls = tls
            let client = try Client.lazy(config)
            XCTAssertThrowsError(try client.ping()) { error in
                XCTAssertEqual((error as? DbError)?.code, .connection, "\(error)")
                XCTAssertTrue((error as? DbError)?.message.contains(said) ?? false, "\(error)")
                XCTAssertFalse((error as? DbError)?.message.contains("cannot reach") ?? true, "\(error)")
            }
        }
    }

    /// An empty name is no name a certificate can be for, whether it is
    /// given as the name or is the host's, in every way of TLS, and it is
    /// refused before the client dials: port 1 has no server.
    func testAnEmptyNameIsRefusedBeforeTheClientDials() throws {
        let empty = "TLS cannot be set up: \"\" is not a name a certificate can be for"
        let ways = [Tls(), Tls.authority(tlsFixture("ca.pem")), Tls.certificate(tlsFixture("server.pem"))]
        var configs: [Config] = []
        for way in ways {
            var named = Config(host: "localhost", port: 1, database: "shop", password: "pw")
            named.tls = way
            named.tls?.name = ""
            configs.append(named)
            for host in ["", "[]"] {
                var config = Config(host: host, port: 1, database: "shop", password: "pw")
                config.tls = way
                configs.append(config)
            }
        }
        for settings in ["tls=on", "tls_ca=\(percent(tlsFixture("ca.pem")))", "tls_cert=\(percent(tlsFixture("server.pem")))"] {
            configs.append(try Config(url: "database://shop:pw@[]:1?\(settings)"))
        }
        for config in configs {
            XCTAssertThrowsError(try Client.lazy(config).ping(), "\(config.host) \(String(describing: config.tls))") { error in
                XCTAssertEqual((error as? DbError)?.code, .connection, "\(error)")
                XCTAssertEqual((error as? DbError)?.message, empty, "\(error)")
            }
        }
    }

    /// A Unix domain socket is not encrypted, so a configuration that
    /// asks for both is refused before anything is opened.
    func testASocketAndTlsTogetherAreRefused() throws {
        var config = Config(host: "127.0.0.1", database: "shop", password: "pw")
        config.socket = "/run/database/database.sock"
        config.tls = Tls()
        XCTAssertThrowsError(try Client.lazy(config).ping()) { error in
            XCTAssertEqual((error as? DbError)?.code, .invalidRequest, "\(error)")
        }
    }

    func testASocketThatIsNotThereIsAConnectionError() throws {
        var config = Config(host: "127.0.0.1", database: "shop", password: "pw")
        config.socket = "/nowhere/database.sock"
        XCTAssertThrowsError(try Client.lazy(config).ping()) { error in
            XCTAssertEqual((error as? DbError)?.code, .connection, "\(error)")
            XCTAssertTrue((error as? DbError)?.message.contains("/nowhere/database.sock") ?? false, "\(error)")
        }
        config.socket = "/tmp/" + String(repeating: "s", count: 200)
        XCTAssertThrowsError(try Client.lazy(config).ping()) { error in
            XCTAssertEqual((error as? DbError)?.code, .connection, "\(error)")
        }
    }

    func testATimeTheWireCannotCarryIsRefused() {
        let times: [WritableKeyPath<Config, Double>] = [\.connectTimeout, \.statementTimeout, \.lockWait]
        for time in times {
            for bad in [-1.0, Double.nan, 1e300] {
                var config = Config(host: "h", database: "d")
                config[keyPath: time] = bad
                XCTAssertThrowsError(try Client.lazy(config)) { error in
                    XCTAssertTrue(error is ValueError, "\(error)")
                }
            }
        }
    }
}

final class UrlTests: XCTestCase {
    func testReadsAUrl() throws {
        var c = try Config(url: "database://shop:s3cr%40t@db:6000?pool=3&statement_timeout=1.5&name=shop-1")
        XCTAssertEqual(c.host, "db")
        XCTAssertEqual(c.port, 6000)
        XCTAssertEqual(c.database, "shop")
        XCTAssertEqual(c.password, "s3cr@t")
        XCTAssertEqual(c.poolSize, 3)
        XCTAssertEqual(c.statementTimeout, 1.5)
        XCTAssertEqual(c.name, "shop-1")
        c = try Config(url: "database://anything:pw@localhost/blog")
        XCTAssertEqual(c.port, 5454)
        XCTAssertEqual(c.database, "blog")
        let admin = try Config(url: "database://adminpw@localhost")
        XCTAssertEqual(admin.database, "")
        XCTAssertEqual(admin.password, "adminpw")
        c = try Config(url: "database://d:a%3Ab%40c@h?connect_timeout=2&lock_wait=0.25")
        XCTAssertEqual(c.password, "a:b@c")
        XCTAssertEqual(c.connectTimeout, 2.0)
        XCTAssertEqual(c.lockWait, 0.25)
        XCTAssertNil(c.tls)
        XCTAssertNil(try Config(url: "database://shop:pw@db?tls=off").tls)
        XCTAssertEqual(try Config(url: "database://shop:pw@db?tls=on").tls, Tls())
        let authority = try Config(url: "database://shop:pw@10.0.0.5?tls_ca=%2Fetc%2Fdatabase%2Fca.pem&tls_name=db.example.com")
        XCTAssertEqual(authority.tls, Tls(ca: "/etc/database/ca.pem", name: "db.example.com"))
        XCTAssertEqual(try Config(url: "database://shop:pw@db?tls_name=db.example.com&tls=on").tls, Tls(name: "db.example.com"))
        XCTAssertEqual(try Config(url: "database://shop:pw@db?tls_cert=%2Fetc%2Fdatabase%2Fserver.pem").tls, Tls.certificate("/etc/database/server.pem"))
        XCTAssertEqual(try Config(url: "database://shop:pw@db?tls=on&tls_cert=server.pem&tls_name=elsewhere").tls, Tls(trust: .certificate("server.pem"), name: "elsewhere"))
        XCTAssertEqual(try Config(url: "database://shop:pw@db?tls_ca=ca.pem").tls, Tls.authority("ca.pem"))
        XCTAssertNil(c.socket)
        let local = try Config(url: "database://shop:pw@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock")
        XCTAssertEqual(local.socket, "/run/database/database.sock")
        XCTAssertEqual(local.address, "/run/database/database.sock")
        XCTAssertNil(local.tls)
        XCTAssertEqual(c.optimisticRuns, 2)
        XCTAssertEqual(try Config(url: "database://shop:pw@db?optimistic_runs=0").optimisticRuns, 0)
        XCTAssertEqual(try Config(url: "database://shop:pw@db?optimistic_runs=5").optimisticRuns, 5)
        XCTAssertNil(c.role)
        // A role is a setting, and the password before the host is then
        // the role's.
        let role = try Config(url: "database://shop:rolepw@db?role=reader")
        XCTAssertEqual(role.database, "shop")
        XCTAssertEqual(role.role, "reader")
        XCTAssertEqual(role.password, "rolepw")
        XCTAssertEqual(try Config(url: "database://rolepw@db/shop?role=night%20reader").role, "night reader")
        let bad = [
            "database://a:b@h/d?statement_timeout=-1",
            "database://a:b@h/d?lock_wait=NaN",
            "database://a:b@h/d?connect_timeout=1e400",
            "postgres://a:b@h/d",
            "database://nohost",
            "database://a:b@:1/d",
            "database://a:b@h:x/d",
            "database://a:b@h/d?pool=0",
            "database://a:b@h/d?what=1",
            "database://a:%zz@h/d",
            "database://a:b@h/d?name",
            "database://a:b@h/d?tls=yes",
            "database://a:b@h/d?tls=",
            "database://a:b@h/d?tls=off&tls_ca=ca.pem",
            "database://a:b@h/d?tls_name=db&tls=off",
            "database://a:b@h/d?tls_ca=",
            "database://a:b@h/d?tls_name=",
            "database://a:b@h/d?tls_cert=",
            "database://a:b@h/d?tls_ca=a.pem&tls_cert=b.pem",
            "database://a:b@h/d?tls_ca=a.pem&tls_ca=b.pem",
            "database://a:b@h/d?tls=off&tls_cert=b.pem",
            "database://a:b@h/d?tls=on&socket=%2Frun%2Fdb.sock",
            "database://a:b@h/d?socket=%2Frun%2Fdb.sock&tls_ca=ca.pem",
            "database://a:b@h/d?socket=",
            "database://a:b@h/d?optimistic_runs=two",
            "database://a:b@h/d?optimistic_runs=-1",
            "database://a:b@h/d?optimistic_runs=",
            "database://a:b@h/d?role=",
            "database://a:b@h/d?role",
            // A role is a role of a database, and this URL names none.
            "database://adminpw@h?role=reader",
        ]
        for url in bad {
            XCTAssertThrowsError(try Config(url: url), url) { error in
                XCTAssertEqual((error as? DbError)?.code, .invalidRequest, url)
            }
        }
    }
}

final class ResultTests: XCTestCase {
    func testRowsAndTheirColumns() throws {
        let rows = Rows(RowSet(columns: ["id", "name"], rows: [[.int(1), .text("ann")], [.int(2), .text("bob")]], affected: 2, total: 10))
        XCTAssertEqual(rows.count, 2)
        XCTAssertEqual(rows.affected, 2)
        XCTAssertEqual(rows.total, 10)
        XCTAssertEqual(rows.columns, ["id", "name"])
        let first = rows[0]
        XCTAssertEqual(first["id"], .int(1))
        XCTAssertEqual(first[1], .text("ann"))
        XCTAssertEqual(first.get("name"), .text("ann"))
        XCTAssertNil(first.get("nothing"))
        XCTAssertEqual(first.dictionary, ["id": .int(1), "name": .text("ann")])
        XCTAssertEqual(first.values, [.int(1), .text("ann")])
        XCTAssertEqual(rows.column(at: 0), [.int(1), .int(2)])
        XCTAssertEqual(rows.column("name"), [.text("ann"), .text("bob")])
        XCTAssertEqual(rows.dictionaries()[1], ["id": .int(2), "name": .text("bob")])
        XCTAssertEqual(rows.first, first)
        XCTAssertEqual(rows.opt(), first)
        XCTAssertThrowsError(try rows.one()) { error in
            XCTAssertEqual((error as? DbError)?.code, .invalidRequest)
        }
        let empty = Rows(RowSet(columns: [], rows: [], affected: 0, total: nil))
        XCTAssertNil(empty.opt())
        XCTAssertThrowsError(try empty.one()) { error in
            XCTAssertEqual((error as? DbError)?.code, .notFound)
        }
    }

    func testAnErrorCodeThisVersionDoesNotKnowIsInternal() {
        XCTAssertEqual(ErrorCode.fromWire(200), .internal)
        XCTAssertEqual(ErrorCode.fromWire(0), .internal)
        XCTAssertEqual(ErrorCode.fromWire(22), .conflict)
        XCTAssertEqual(ErrorCode.fromWire(25), .wrongShard)
        XCTAssertEqual(ErrorCode.fromWire(26), .severalShards)
        XCTAssertEqual(ErrorCode.fromWire(27), .internal)
    }

    func testAnErrorNamesItsConstraint() {
        let error = DbError(.uniqueViolation, "duplicate key", constraint: "users_email", table: "users")
        XCTAssertTrue(error.isUniqueViolation)
        XCTAssertTrue(error.violates("users_email"))
        XCTAssertFalse(error.violates("users_name"))
        XCTAssertEqual(error.description, "duplicate key (users_email)")
    }
}

/// Begins serial transactions, answers a greeting as a server does, a
/// rollback with an error of `rollback`'s code (none: with OK), and every
/// other request with OK. The kinds of the requests it is sent, and -1 for
/// each serial transaction begun, go to `asked`.
private final class SerialTransport: Transport {
    let rollback: ErrorCode?
    let asked: Collected<Int>

    init(rollback: ErrorCode?, asked: Collected<Int>) {
        self.rollback = rollback
        self.asked = asked
    }

    private func framed(_ w: Writer) -> [UInt8] {
        let length = UInt32(w.buf.count)
        return [UInt8(length & 0xFF), UInt8(length >> 8 & 0xFF), UInt8(length >> 16 & 0xFF), UInt8(length >> 24)] + w.buf
    }

    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8] {
        let r = Reader(Array(frame[4...]))
        _ = try r.varint()
        let kind = try r.u8()
        asked.add(Int(kind))
        let w = Writer()
        if kind == kHello {
            w.u8(rHello)
            w.u32(protocolVersion)
            w.text("fake")
        } else if kind == kRollback, let code = rollback {
            w.u8(rError)
            w.u8(UInt8(code.rawValue))
            w.text("the disk failed")
            w.optText(nil)
            w.optText(nil)
        } else {
            w.u8(rOk)
        }
        return framed(w)
    }

    func beginSerial(lockWait: Double, timeout: Double?) throws -> [UInt8]? {
        asked.add(-1)
        let w = Writer()
        w.u8(rOk)
        return framed(w)
    }

    func close() {}
}

private struct InsufficientFunds: Error {}

final class SerialWithoutServerTests: XCTestCase {
    private func client(rollback: ErrorCode?, asked: Collected<Int>) throws -> Client {
        var config = Config(host: "", port: 0, database: "shop")
        config.poolSize = 1
        return try Client.connect(config, connector: { SerialTransport(rollback: rollback, asked: asked) })
    }

    /// The rollback after work that throws waits for what the work read to
    /// reach the disk: if that fails, the caller is told so, and not what
    /// the work made of commits that may never have been.
    func testTheRollbacksErrorIsThrownNotWorksWhenTheRollbackAfterWorkFails() throws {
        let asked = Collected<Int>()
        let db = try client(rollback: .io, asked: asked)
        XCTAssertThrowsError(try db.serial { _ -> Int in throw InsufficientFunds() }) { error in
            XCTAssertEqual((error as? DbError)?.code, .io, "\(error)")
        }
        XCTAssertEqual(Array(asked.all.suffix(2)), [-1, Int(kRollback)])
    }

    func testWorksErrorIsThrownWhenTheRollbackAfterItIsAnswered() throws {
        let asked = Collected<Int>()
        let db = try client(rollback: nil, asked: asked)
        XCTAssertThrowsError(try db.serial { _ -> Int in throw InsufficientFunds() }) { error in
            XCTAssertTrue(error is InsufficientFunds, "\(error)")
        }
        XCTAssertEqual(Array(asked.all.suffix(2)), [-1, Int(kRollback)])
    }
}
