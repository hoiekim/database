// The golden vectors: this client writes the bytes the server's own code
// writes, and reads what it writes as the same messages.
//
// `protocol/fixtures/vectors.json` is kept by a test of the Rust crate
// (`protocol/tests/vectors.rs`). Every request in it is built here from
// its description and must encode to the same bytes; every response is
// decoded here from its bytes and must come out as described.

import Foundation
import XCTest
@testable import HoieDatabaseClient

/// The fixture's spelling of a name, in this client's: `octet_length`
/// is `octetLength`, `UniqueViolation` is `uniqueViolation`.
private func ours(_ name: String) -> String {
    let joined = camel(name)
    guard let first = joined.first else {
        return joined
    }
    return first.lowercased() + joined.dropFirst()
}

private func numbers<E: CaseIterable & RawRepresentable>(_ type: E.Type) -> [String: Int] where E.RawValue: BinaryInteger {
    var out: [String: Int] = [:]
    for item in E.allCases {
        out[String(describing: item)] = Int(item.rawValue)
    }
    return out
}

private func numbers(_ table: J) -> [String: Int] {
    var out: [String: Int] = [:]
    for key in table.keys {
        out[ours(key)] = table[key].int
    }
    return out
}

final class TableTests: XCTestCase {
    /// The numbers this client gives its names are the server's.
    func testEveryNameHasTheServersNumber() {
        let tables = fixtures["tables"]
        XCTAssertEqual(numbers(Func.self), numbers(tables["functions"]))
        XCTAssertEqual(numbers(CmpOp.self), numbers(tables["comparisons"]))
        XCTAssertEqual(numbers(ArithOp.self), numbers(tables["arithmetic"]))
        XCTAssertEqual(numbers(AggFunc.self), numbers(tables["aggregates"]))
        XCTAssertEqual(numbers(SubqueryKind.self), numbers(tables["subqueries"]))
        XCTAssertEqual(numbers(ErrorCode.self), numbers(tables["error_codes"]))
    }

    func testTheLimitsAreTheServers() {
        XCTAssertEqual(Int(protocolVersion), fixtures["protocol_version"].int)
        XCTAssertEqual(maxFrame, fixtures["max_frame"].int)
        XCTAssertEqual(maxDepth, fixtures["max_nesting"].int)
        XCTAssertEqual(Int(maxDecimalScale), fixtures["max_decimal_scale"].int)
    }
}

final class RequestVectorTests: XCTestCase {
    func testEveryRequestEncodesToTheServersBytes() throws {
        var seen = 0
        for vector in fixtures["vectors"].array where vector["kind"].string == "request" {
            let name = vector["name"].string
            let request = requestFrom(vector["message"])
            let encoded = try encodeRequest(request, timeoutMs: vector["timeout_ms"].uint64)
            XCTAssertEqual(hex(encoded), vector["hex"].string, name)
            seen += 1
        }
        XCTAssertGreaterThan(seen, 50)
    }

    /// The statements inside requests, read back with this client's own
    /// decoders (which the server's answers to `describe` need) and
    /// written again.
    func testWhatIsEncodedDecodesToTheSame() throws {
        var seen = 0
        for vector in fixtures["vectors"].array where vector["kind"].string == "request" {
            let name = vector["name"].string
            let frame = bytes(hex: vector["hex"].string)
            let r = Reader(frame)
            _ = try r.varint()
            let tag = try r.u8()
            let start = r.pos
            let w = Writer()
            switch tag {
            case kQuery:
                let query = try getQuery(r)
                try r.finish()
                try putQuery(w, query)
                XCTAssertEqual(query, queryFrom(vector["message"]["query"]), name)
            case kInsert:
                let insert = try getInsert(r)
                try r.finish()
                try putInsert(w, insert)
                XCTAssertEqual(insert, insertFrom(vector["message"]["insert"]), name)
            case kUpdate:
                let update = try getUpdate(r)
                try r.finish()
                try putUpdate(w, update)
                XCTAssertEqual(update, updateFrom(vector["message"]["update"]), name)
            case kDelete:
                let delete = try getDelete(r)
                try r.finish()
                try putDelete(w, delete)
                XCTAssertEqual(delete, deleteFrom(vector["message"]["delete"]), name)
            default:
                continue
            }
            XCTAssertEqual(w.buf, Array(frame[start...]), name)
            seen += 1
        }
        XCTAssertGreaterThan(seen, 20)
    }
}

final class ResponseVectorTests: XCTestCase {
    func testEveryResponseDecodesToWhatItDescribes() throws {
        var seen = 0
        for vector in fixtures["vectors"].array where vector["kind"].string == "response" {
            let name = vector["name"].string
            let response = try decodeResponse(bytes(hex: vector["hex"].string))
            let expected = responseFrom(vector["message"])
            XCTAssertEqual(response, expected, name)
            // `==` compares decimals as numbers; the wire also keeps the
            // scale, and so must this client.
            if case .rows(let got, _) = response, case .rows(let want, _) = expected {
                for (a, b) in zip(got.rows.joined(), want.rows.joined()) {
                    XCTAssertTrue(sameOnTheWire(a, b), "\(name): \(a) is not \(b)")
                }
            }
            if case .error(let error) = response {
                XCTAssertEqual(String(describing: error.code), ours(vector["message"]["code_name"].string), name)
            }
            seen += 1
        }
        XCTAssertGreaterThan(seen, 30)
    }

    func testAnUnknownErrorCodeReadsAsInternal() throws {
        let response = try decodeResponse(bytes(hex: vectors["response.error.unknown_code"]!["hex"].string))
        guard case .error(let error) = response else {
            return XCTFail("not an error: \(response)")
        }
        XCTAssertEqual(error.code, .internal)
    }

    func testTablesSurviveARoundTrip() throws {
        let vector = vectors["response.tables"]!
        let frame = bytes(hex: vector["hex"].string)
        guard case .tables(let tables) = try decodeResponse(frame) else {
            return XCTFail("not tables")
        }
        let w = Writer()
        w.u8(rTables)
        w.count(tables.count)
        for table in tables {
            try putTable(w, table)
        }
        XCTAssertEqual(w.buf, frame)
        XCTAssertEqual(tables, vector["message"]["tables"].array.map(tableFrom))
    }

    func testADamagedFrameIsAnErrorNeverACrash() {
        let responses = fixtures["vectors"].array.filter { $0["kind"].string == "response" }
        for vector in responses {
            let frame = bytes(hex: vector["hex"].string)
            for cut in 0..<frame.count {
                assertMalformed(Array(frame[0..<cut]), vector["name"].string)
            }
            assertMalformed(frame + [0], vector["name"].string)
        }
        var state: UInt64 = 0x1234_5678_9ABC_DEF0
        let frames = responses.filter { $0["hex"].string.count > 40 }.map { bytes(hex: $0["hex"].string) }
        for i in 0..<5_000 {
            state ^= state << 13
            state ^= state >> 7
            state ^= state << 17
            var bad = frames[i % frames.count]
            let at = Int(state % UInt64(bad.count))
            bad[at] ^= UInt8((state >> 32) & 0xFF) | 1
            do {
                _ = try decodeResponse(bad)
            } catch let error as DbError {
                XCTAssertEqual(error.code, .connection)
            } catch {
                XCTFail("not a database error: \(error)")
            }
        }
    }

    private func assertMalformed(_ frame: [UInt8], _ name: String) {
        do {
            let response = try decodeResponse(frame)
            XCTFail("\(name): \(frame.count) bytes read as \(response)")
        } catch let error as DbError {
            XCTAssertEqual(error.code, .connection, name)
            XCTAssertTrue(error.message.hasPrefix("malformed message: "), error.message)
        } catch {
            XCTFail("\(name): not a database error: \(error)")
        }
    }
}
