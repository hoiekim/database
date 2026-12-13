// JSON as the database keeps it: parsed into `JSON` when read, written
// compactly when sent. The parser keeps an object's members in the order
// the text gives them, which `JSONSerialization` does not promise.

import Foundation

/// One member of a JSON object.
public struct JSONMember: Equatable {
    public var key: String
    public var value: JSON

    public init(_ key: String, _ value: JSON) {
        self.key = key
        self.value = value
    }
}

/// A JSON value. A whole number is `.int`, or `.uint` above
/// `Int64.max`; any other number is `.double`. The server keeps integers
/// in that range exactly and reads one beyond it as a float.
public enum JSON: Equatable {
    case null
    case bool(Bool)
    case int(Int64)
    case uint(UInt64)
    case double(Double)
    case string(String)
    case array([JSON])
    case object([JSONMember])

    /// Parses JSON text. Members of an object keep their order; a key
    /// given twice is kept twice.
    public static func parse(_ text: String) throws -> JSON {
        var parser = JSONParser(bytes: Array(text.utf8))
        return try parser.document()
    }

    /// The compact text this client sends: no spaces, and only `"`, `\`
    /// and control characters escaped. A NaN or infinite number has no
    /// JSON text and is refused.
    public func serialized() throws -> String {
        var out = ""
        try JSON.write(self, into: &out)
        return out
    }

    /// The value of the member named `key`, the last one if the key is
    /// given twice; nil when this is not an object or has no such member.
    public subscript(key: String) -> JSON? {
        guard case .object(let members) = self else {
            return nil
        }
        var found: JSON? = nil
        for member in members where member.key == key {
            found = member.value
        }
        return found
    }

    /// The item at `index`; nil when this is not an array or is shorter.
    public subscript(index: Int) -> JSON? {
        guard case .array(let items) = self, index >= 0, index < items.count else {
            return nil
        }
        return items[index]
    }

    public var stringValue: String? {
        if case .string(let v) = self {
            return v
        }
        return nil
    }

    public var boolValue: Bool? {
        if case .bool(let v) = self {
            return v
        }
        return nil
    }

    /// A whole number that fits `Int64`.
    public var intValue: Int64? {
        switch self {
        case .int(let v):
            return v
        case .uint(let v):
            return Int64(exactly: v)
        default:
            return nil
        }
    }

    /// Any number, as the nearest `Double`.
    public var doubleValue: Double? {
        switch self {
        case .int(let v):
            return Double(v)
        case .uint(let v):
            return Double(v)
        case .double(let v):
            return v
        default:
            return nil
        }
    }

    public var arrayValue: [JSON]? {
        if case .array(let v) = self {
            return v
        }
        return nil
    }

    public var objectValue: [JSONMember]? {
        if case .object(let v) = self {
            return v
        }
        return nil
    }

    private static func write(_ value: JSON, into out: inout String) throws {
        switch value {
        case .null:
            out += "null"
        case .bool(let v):
            out += v ? "true" : "false"
        case .int(let v):
            out += String(v)
        case .uint(let v):
            out += String(v)
        case .double(let v):
            guard v.isFinite else {
                throw ValueError("\(v) has no JSON text")
            }
            out += "\(v)"
        case .string(let v):
            writeString(v, into: &out)
        case .array(let items):
            out += "["
            var first = true
            for item in items {
                if !first {
                    out += ","
                }
                first = false
                try write(item, into: &out)
            }
            out += "]"
        case .object(let members):
            out += "{"
            var first = true
            for member in members {
                if !first {
                    out += ","
                }
                first = false
                writeString(member.key, into: &out)
                out += ":"
                try write(member.value, into: &out)
            }
            out += "}"
        }
    }

    private static func writeString(_ text: String, into out: inout String) {
        out += "\""
        for scalar in text.unicodeScalars {
            switch scalar {
            case "\"":
                out += "\\\""
            case "\\":
                out += "\\\\"
            case "\n":
                out += "\\n"
            case "\r":
                out += "\\r"
            case "\t":
                out += "\\t"
            case "\u{08}":
                out += "\\b"
            case "\u{0C}":
                out += "\\f"
            default:
                if scalar.value < 0x20 {
                    let hex = String(scalar.value, radix: 16)
                    out += "\\u" + String(repeating: "0", count: 4 - hex.count) + hex
                } else {
                    out.unicodeScalars.append(scalar)
                }
            }
        }
        out += "\""
    }
}

extension JSON: ExpressibleByBooleanLiteral {
    public init(booleanLiteral value: Bool) {
        self = .bool(value)
    }
}

extension JSON: ExpressibleByIntegerLiteral {
    public init(integerLiteral value: Int64) {
        self = .int(value)
    }
}

extension JSON: ExpressibleByFloatLiteral {
    public init(floatLiteral value: Double) {
        self = .double(value)
    }
}

extension JSON: ExpressibleByStringLiteral {
    public init(stringLiteral value: String) {
        self = .string(value)
    }
}

extension JSON: ExpressibleByArrayLiteral {
    public init(arrayLiteral elements: JSON...) {
        self = .array(elements)
    }
}

extension JSON: ExpressibleByDictionaryLiteral {
    public init(dictionaryLiteral elements: (String, JSON)...) {
        self = .object(elements.map { JSONMember($0.0, $0.1) })
    }
}

extension JSON: CustomStringConvertible {
    public var description: String {
        return (try? serialized()) ?? "<JSON with a number that has no text>"
    }
}

extension JSON: ValueConvertible {
    public var databaseValue: HoieDatabaseClient.Value {
        return .json(self)
    }
}

/// A recursive-descent parser over UTF-8 bytes.
private struct JSONParser {
    let bytes: [UInt8]
    var at: Int = 0
    var depth: Int = 0

    /// Deeper than this is refused rather than risk the stack; the server
    /// keeps JSON no deeper than 100.
    static let maxDepth = 512

    init(bytes: [UInt8]) {
        self.bytes = bytes
    }

    mutating func document() throws -> JSON {
        skipSpace()
        let value = try parseValue()
        skipSpace()
        guard at == bytes.count else {
            throw fail("text after the value")
        }
        return value
    }

    func fail(_ what: String) -> ValueError {
        return ValueError("not JSON: \(what) at byte \(at)")
    }

    mutating func skipSpace() {
        while at < bytes.count {
            let b = bytes[at]
            if b == 0x20 || b == 0x09 || b == 0x0A || b == 0x0D {
                at += 1
            } else {
                return
            }
        }
    }

    mutating func literal(_ word: String) throws {
        let expected = Array(word.utf8)
        guard at + expected.count <= bytes.count && Array(bytes[at..<(at + expected.count)]) == expected else {
            throw fail("an unknown word")
        }
        at += expected.count
    }

    mutating func parseValue() throws -> JSON {
        guard at < bytes.count else {
            throw fail("the end of the text")
        }
        switch bytes[at] {
        case 0x6E:
            try literal("null")
            return .null
        case 0x74:
            try literal("true")
            return .bool(true)
        case 0x66:
            try literal("false")
            return .bool(false)
        case 0x22:
            return .string(try parseString())
        case 0x5B:
            return try parseArray()
        case 0x7B:
            return try parseObject()
        default:
            return try parseNumber()
        }
    }

    mutating func enter() throws {
        depth += 1
        if depth > JSONParser.maxDepth {
            throw fail("nesting too deep")
        }
    }

    mutating func parseArray() throws -> JSON {
        try enter()
        at += 1
        var items: [JSON] = []
        skipSpace()
        if at < bytes.count && bytes[at] == 0x5D {
            at += 1
            depth -= 1
            return .array(items)
        }
        while true {
            skipSpace()
            items.append(try parseValue())
            skipSpace()
            guard at < bytes.count else {
                throw fail("an unfinished array")
            }
            if bytes[at] == 0x2C {
                at += 1
            } else if bytes[at] == 0x5D {
                at += 1
                depth -= 1
                return .array(items)
            } else {
                throw fail("a missing comma")
            }
        }
    }

    mutating func parseObject() throws -> JSON {
        try enter()
        at += 1
        var members: [JSONMember] = []
        skipSpace()
        if at < bytes.count && bytes[at] == 0x7D {
            at += 1
            depth -= 1
            return .object(members)
        }
        while true {
            skipSpace()
            guard at < bytes.count && bytes[at] == 0x22 else {
                throw fail("a key that is not a string")
            }
            let key = try parseString()
            skipSpace()
            guard at < bytes.count && bytes[at] == 0x3A else {
                throw fail("a missing colon")
            }
            at += 1
            skipSpace()
            let value = try parseValue()
            members.append(JSONMember(key, value))
            skipSpace()
            guard at < bytes.count else {
                throw fail("an unfinished object")
            }
            if bytes[at] == 0x2C {
                at += 1
            } else if bytes[at] == 0x7D {
                at += 1
                depth -= 1
                return .object(members)
            } else {
                throw fail("a missing comma")
            }
        }
    }

    mutating func hex4() throws -> UInt32 {
        guard at + 4 <= bytes.count else {
            throw fail("a short \\u escape")
        }
        var value: UInt32 = 0
        for _ in 0..<4 {
            let b = bytes[at]
            var digit: UInt32
            if b >= 0x30 && b <= 0x39 {
                digit = UInt32(b - 0x30)
            } else if b >= 0x61 && b <= 0x66 {
                digit = UInt32(b - 0x61 + 10)
            } else if b >= 0x41 && b <= 0x46 {
                digit = UInt32(b - 0x41 + 10)
            } else {
                throw fail("a bad \\u escape")
            }
            value = value * 16 + digit
            at += 1
        }
        return value
    }

    mutating func parseString() throws -> String {
        at += 1
        var out: [UInt8] = []
        while true {
            guard at < bytes.count else {
                throw fail("an unfinished string")
            }
            let b = bytes[at]
            if b == 0x22 {
                at += 1
                break
            }
            if b < 0x20 {
                throw fail("a control character in a string")
            }
            if b != 0x5C {
                out.append(b)
                at += 1
                continue
            }
            at += 1
            guard at < bytes.count else {
                throw fail("an unfinished escape")
            }
            let e = bytes[at]
            at += 1
            switch e {
            case 0x22: out.append(0x22)
            case 0x5C: out.append(0x5C)
            case 0x2F: out.append(0x2F)
            case 0x62: out.append(0x08)
            case 0x66: out.append(0x0C)
            case 0x6E: out.append(0x0A)
            case 0x72: out.append(0x0D)
            case 0x74: out.append(0x09)
            case 0x75:
                var code = try hex4()
                if code >= 0xD800 && code < 0xDC00 {
                    guard at + 2 <= bytes.count && bytes[at] == 0x5C && bytes[at + 1] == 0x75 else {
                        throw fail("a lone surrogate")
                    }
                    at += 2
                    let low = try hex4()
                    guard low >= 0xDC00 && low < 0xE000 else {
                        throw fail("a lone surrogate")
                    }
                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00)
                } else if code >= 0xDC00 && code < 0xE000 {
                    throw fail("a lone surrogate")
                }
                guard let scalar = Unicode.Scalar(code) else {
                    throw fail("a bad \\u escape")
                }
                out.append(contentsOf: Array(String(Character(scalar)).utf8))
            default:
                throw fail("an unknown escape")
            }
        }
        let text = String(decoding: out, as: UTF8.self)
        // Decoding replaces bad UTF-8; text that changed was not UTF-8.
        guard Array(text.utf8) == out else {
            throw fail("text that is not UTF-8")
        }
        return text
    }

    mutating func parseNumber() throws -> JSON {
        let start = at
        var whole = true
        if at < bytes.count && bytes[at] == 0x2D {
            at += 1
        }
        let digitsStart = at
        while at < bytes.count && bytes[at] >= 0x30 && bytes[at] <= 0x39 {
            at += 1
        }
        let digitCount = at - digitsStart
        guard digitCount > 0 else {
            throw fail("an unexpected character")
        }
        if digitCount > 1 && bytes[digitsStart] == 0x30 {
            throw fail("a number with a leading zero")
        }
        if at < bytes.count && bytes[at] == 0x2E {
            whole = false
            at += 1
            let fractionStart = at
            while at < bytes.count && bytes[at] >= 0x30 && bytes[at] <= 0x39 {
                at += 1
            }
            guard at > fractionStart else {
                throw fail("a number without digits after the point")
            }
        }
        if at < bytes.count && (bytes[at] == 0x65 || bytes[at] == 0x45) {
            whole = false
            at += 1
            if at < bytes.count && (bytes[at] == 0x2B || bytes[at] == 0x2D) {
                at += 1
            }
            let exponentStart = at
            while at < bytes.count && bytes[at] >= 0x30 && bytes[at] <= 0x39 {
                at += 1
            }
            guard at > exponentStart else {
                throw fail("a number without an exponent")
            }
        }
        let text = String(decoding: bytes[start..<at], as: UTF8.self)
        if whole {
            if let v = Int64(text) {
                return .int(v)
            }
            if let v = UInt64(text) {
                return .uint(v)
            }
        }
        // A number too large for a double is read as infinity, which JSON
        // cannot write back: it is refused as out of range.
        guard let v = Double(text), v.isFinite else {
            throw fail("a number out of range")
        }
        return .double(v)
    }
}
