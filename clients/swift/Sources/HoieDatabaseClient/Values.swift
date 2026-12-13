// How Swift values stand for the database's values.
//
// | Database  | Swift                                                        |
// |-----------|--------------------------------------------------------------|
// | NULL      | `Value.null`, or `nil` of an optional                        |
// | bool      | `Bool`                                                       |
// | int       | `Int64` (`Int` and `Int32` are accepted)                     |
// | float     | `Double`                                                     |
// | decimal   | `DecimalValue`: exact, at most 30 digits after the point     |
// | text      | `String`                                                     |
// | bytes     | `[UInt8]` in `Value.bytes`, or a `Data`                      |
// | uuid      | `UUID`                                                       |
// | timestamp | `Timestamp`: microseconds since 1970-01-01T00:00:00Z         |
// | date      | `CalendarDate`: days since 1970-01-01                        |
// | json      | `JSON`                                                       |
// | list      | `[Value]`, or an array of any of the above                   |
//
// A value read from the server is a `Value`, whose case says its kind.
// Timestamps and dates are read as `Timestamp` and `CalendarDate`, which
// hold every instant and day the database holds; `Timestamp.date` and
// `CalendarDate.ymd` convert them.

import Foundation

/// The most digits a decimal keeps after the point.
public let maxDecimalScale: UInt8 = 30

/// A value refused before anything is sent: one the database has no
/// kind for, or that does not fit the field the wire gives it.
public struct ValueError: Error, Equatable, CustomStringConvertible {
    public let message: String

    public init(_ message: String) {
        self.message = message
    }

    public var description: String {
        return message
    }
}

extension ValueError: LocalizedError {
    public var errorDescription: String? {
        return message
    }
}

// MARK: - Values

/// A value as the database holds it, its case being its kind.
public enum Value {
    case null
    case bool(Bool)
    case int(Int64)
    case float(Double)
    case decimal(DecimalValue)
    case text(String)
    case bytes([UInt8])
    case uuid(UUID)
    case timestamp(Timestamp)
    case date(CalendarDate)
    case json(JSON)
    case list([Value])

    public var isNull: Bool {
        if case .null = self {
            return true
        }
        return false
    }

    public var boolValue: Bool? {
        if case .bool(let v) = self {
            return v
        }
        return nil
    }

    public var intValue: Int64? {
        if case .int(let v) = self {
            return v
        }
        return nil
    }

    public var doubleValue: Double? {
        if case .float(let v) = self {
            return v
        }
        return nil
    }

    public var decimalValue: DecimalValue? {
        if case .decimal(let v) = self {
            return v
        }
        return nil
    }

    public var stringValue: String? {
        if case .text(let v) = self {
            return v
        }
        return nil
    }

    public var bytesValue: [UInt8]? {
        if case .bytes(let v) = self {
            return v
        }
        return nil
    }

    public var uuidValue: UUID? {
        if case .uuid(let v) = self {
            return v
        }
        return nil
    }

    public var timestampValue: Timestamp? {
        if case .timestamp(let v) = self {
            return v
        }
        return nil
    }

    public var dateValue: CalendarDate? {
        if case .date(let v) = self {
            return v
        }
        return nil
    }

    public var jsonValue: JSON? {
        if case .json(let v) = self {
            return v
        }
        return nil
    }

    public var listValue: [Value]? {
        if case .list(let v) = self {
            return v
        }
        return nil
    }
}

/// Two values are equal when they are of one kind and hold the same:
/// floats when their bits are the same, so that NaN equals itself and
/// -0.0 differs from 0.0, as they differ on the wire.
extension Value: Equatable {
    public static func == (lhs: Value, rhs: Value) -> Bool {
        switch (lhs, rhs) {
        case (.null, .null):
            return true
        case (.bool(let a), .bool(let b)):
            return a == b
        case (.int(let a), .int(let b)):
            return a == b
        case (.float(let a), .float(let b)):
            return a.bitPattern == b.bitPattern
        case (.decimal(let a), .decimal(let b)):
            return a == b
        case (.text(let a), .text(let b)):
            return a == b
        case (.bytes(let a), .bytes(let b)):
            return a == b
        case (.uuid(let a), .uuid(let b)):
            return a == b
        case (.timestamp(let a), .timestamp(let b)):
            return a == b
        case (.date(let a), .date(let b)):
            return a == b
        case (.json(let a), .json(let b)):
            return a == b
        case (.list(let a), .list(let b)):
            return a == b
        default:
            return false
        }
    }
}

extension Value: ExpressibleByBooleanLiteral {
    public init(booleanLiteral value: Bool) {
        self = .bool(value)
    }
}

extension Value: ExpressibleByIntegerLiteral {
    public init(integerLiteral value: Int64) {
        self = .int(value)
    }
}

extension Value: ExpressibleByFloatLiteral {
    public init(floatLiteral value: Double) {
        self = .float(value)
    }
}

extension Value: ExpressibleByStringLiteral {
    public init(stringLiteral value: String) {
        self = .text(value)
    }
}

extension Value: ExpressibleByArrayLiteral {
    public init(arrayLiteral elements: Value...) {
        self = .list(elements)
    }
}

// MARK: - What may stand for a value or an expression

/// Anything that may be given where an expression is expected: an
/// `Expr`, or a value, which stands for itself.
public protocol Expressible {
    var exprNode: ExprNode { get }
}

/// Anything that stands for a value of the database.
public protocol ValueConvertible: Expressible {
    var databaseValue: Value { get }
}

extension ValueConvertible {
    public var exprNode: ExprNode {
        return .lit(databaseValue)
    }
}

extension Value: ValueConvertible {
    public var databaseValue: Value {
        return self
    }
}

extension Bool: ValueConvertible {
    public var databaseValue: Value {
        return .bool(self)
    }
}

extension Int: ValueConvertible {
    public var databaseValue: Value {
        return .int(Int64(self))
    }
}

extension Int64: ValueConvertible {
    public var databaseValue: Value {
        return .int(self)
    }
}

extension Int32: ValueConvertible {
    public var databaseValue: Value {
        return .int(Int64(self))
    }
}

extension Double: ValueConvertible {
    public var databaseValue: Value {
        return .float(self)
    }
}

extension String: ValueConvertible {
    public var databaseValue: Value {
        return .text(self)
    }
}

extension Data: ValueConvertible {
    public var databaseValue: Value {
        return .bytes([UInt8](self))
    }
}

extension UUID: ValueConvertible {
    public var databaseValue: Value {
        return .uuid(self)
    }
}

extension Optional: Expressible where Wrapped: ValueConvertible {
    public var exprNode: ExprNode {
        return .lit(databaseValue)
    }
}

extension Optional: ValueConvertible where Wrapped: ValueConvertible {
    public var databaseValue: Value {
        switch self {
        case .none:
            return .null
        case .some(let wrapped):
            return wrapped.databaseValue
        }
    }
}

extension Array: Expressible where Element: ValueConvertible {
    public var exprNode: ExprNode {
        return .lit(databaseValue)
    }
}

extension Array: ValueConvertible where Element: ValueConvertible {
    public var databaseValue: Value {
        return .list(map { $0.databaseValue })
    }
}

// MARK: - Timestamps

/// A point in time as the database holds it: microseconds since
/// 1970-01-01T00:00:00Z.
public struct Timestamp: Hashable, Comparable, CustomStringConvertible, ValueConvertible {
    public let micros: Int64

    public init(micros: Int64) {
        self.micros = micros
    }

    /// The microsecond nearest to `date`. A `Date` too far from 1970 for
    /// 64 bits of microseconds is refused.
    public init(_ date: Date) throws {
        let micros = (date.timeIntervalSince1970 * 1_000_000).rounded()
        // 2^63 is exactly a Double; every Double below it fits Int64.
        guard micros >= -9_223_372_036_854_775_808.0 && micros < 9_223_372_036_854_775_808.0 else {
            throw ValueError("\(date) is beyond what a timestamp holds")
        }
        self.micros = Int64(micros)
    }

    /// The instant as a `Date`, to the precision a `Double` of seconds
    /// keeps.
    public var date: Date {
        return Date(timeIntervalSince1970: Double(micros) / 1_000_000)
    }

    public static func < (lhs: Timestamp, rhs: Timestamp) -> Bool {
        return lhs.micros < rhs.micros
    }

    /// RFC 3339 in UTC with six digits of fraction, as the server prints
    /// it: `2026-03-05T10:20:30.123456Z`.
    public var description: String {
        var days = micros / dayMicros
        var rest = micros % dayMicros
        if rest < 0 {
            rest += dayMicros
            days -= 1
        }
        let seconds = rest / 1_000_000
        let fraction = rest % 1_000_000
        let day = formatDay(days)
        return "\(day)T\(pad(seconds / 3600, 2)):\(pad(seconds / 60 % 60, 2)):\(pad(seconds % 60, 2)).\(pad(fraction, 6))Z"
    }

    public var databaseValue: Value {
        return .timestamp(self)
    }
}

private let dayMicros: Int64 = 86_400_000_000

private func pad(_ number: Int64, _ width: Int) -> String {
    let digits = String(number)
    if digits.count >= width {
        return digits
    }
    return String(repeating: "0", count: width - digits.count) + digits
}

// MARK: - Dates

/// The proleptic Gregorian day of a count of days since 1970-01-01:
/// Howard Hinnant's `civil_from_days`, as `protocol/src/time.rs` has it.
func civilFromDays(_ days: Int64) -> (year: Int64, month: Int64, day: Int64) {
    let z = days + 719_468
    let era = (z >= 0 ? z : z - 146_096) / 146_097
    let doe = z - era * 146_097
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100)
    let mp = (5 * doy + 2) / 153
    let day = doy - (153 * mp + 2) / 5 + 1
    let month = mp < 10 ? mp + 3 : mp - 9
    let year = yoe + era * 400 + (month <= 2 ? 1 : 0)
    return (year, month, day)
}

/// The count of days since 1970-01-01 of a proleptic Gregorian day:
/// Howard Hinnant's `days_from_civil`.
func daysFromCivil(year: Int64, month: Int64, day: Int64) -> Int64 {
    let y = month <= 2 ? year - 1 : year
    let era = (y >= 0 ? y : y - 399) / 400
    let yoe = y - era * 400
    let doy = (153 * (month > 2 ? month - 3 : month + 9) + 2) / 5 + day - 1
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy
    return era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` as the server writes it: `-007` for a year before 1,
/// `10000` after 9999.
private func formatDay(_ days: Int64) -> String {
    let civil = civilFromDays(days)
    let year = civil.year < 0 ? "-" + pad(-civil.year, 3) : pad(civil.year, 4)
    return "\(year)-\(pad(civil.month, 2))-\(pad(civil.day, 2))"
}

/// A calendar day as the database holds it: days since 1970-01-01.
public struct CalendarDate: Hashable, Comparable, CustomStringConvertible, ValueConvertible {
    public let days: Int32

    public init(days: Int32) {
        self.days = days
    }

    /// A day of the proleptic Gregorian calendar. Refused for one that
    /// does not exist (30 February), or one beyond what a date holds.
    public init(year: Int, month: Int, day: Int) throws {
        guard month >= 1 && month <= 12 && day >= 1 && day <= 31 && year > -6_000_000 && year < 6_000_000 else {
            throw ValueError("there is no day \(year)-\(month)-\(day)")
        }
        let count = daysFromCivil(year: Int64(year), month: Int64(month), day: Int64(day))
        let back = civilFromDays(count)
        guard back.year == Int64(year) && back.month == Int64(month) && back.day == Int64(day) else {
            throw ValueError("there is no day \(year)-\(month)-\(day)")
        }
        guard let days = Int32(exactly: count) else {
            throw ValueError("\(year)-\(month)-\(day) is beyond what a date holds")
        }
        self.days = days
    }

    /// The day `date` falls on in UTC.
    public init(_ date: Date) throws {
        let days = (date.timeIntervalSince1970 / 86_400).rounded(.down)
        guard days >= -2_147_483_648.0 && days < 2_147_483_648.0 else {
            throw ValueError("\(date) is beyond what a date holds")
        }
        self.days = Int32(days)
    }

    public var ymd: (year: Int, month: Int, day: Int) {
        let civil = civilFromDays(Int64(days))
        return (Int(civil.year), Int(civil.month), Int(civil.day))
    }

    /// Midnight UTC of the day.
    public var date: Date {
        return Date(timeIntervalSince1970: Double(days) * 86_400)
    }

    public static func < (lhs: CalendarDate, rhs: CalendarDate) -> Bool {
        return lhs.days < rhs.days
    }

    /// `YYYY-MM-DD`, as the server prints it.
    public var description: String {
        return formatDay(Int64(days))
    }

    public var databaseValue: Value {
        return .date(self)
    }
}

// MARK: - Decimals

/// The digits of a decimal: an unsigned number below 2^127.
struct Magnitude128: Equatable, Hashable {
    var high: UInt64
    var low: UInt64

    static let zero = Magnitude128(high: 0, low: 0)

    var isZero: Bool {
        return high == 0 && low == 0
    }

    /// `self * 10 + digit`, or nil if that reaches 2^127.
    func timesTenPlus(_ digit: UInt64) -> Magnitude128? {
        let lowProduct = low.multipliedFullWidth(by: 10)
        let highProduct = high.multipliedReportingOverflow(by: 10)
        if highProduct.overflow {
            return nil
        }
        let carried = highProduct.partialValue.addingReportingOverflow(lowProduct.high)
        if carried.overflow {
            return nil
        }
        let newLow = lowProduct.low.addingReportingOverflow(digit)
        let newHigh = carried.partialValue.addingReportingOverflow(newLow.overflow ? 1 : 0)
        if newHigh.overflow || newHigh.partialValue > UInt64(Int64.max) {
            return nil
        }
        return Magnitude128(high: newHigh.partialValue, low: newLow.partialValue)
    }

    /// `self / 10` and `self % 10`.
    func dividedByTen() -> (quotient: Magnitude128, remainder: UInt64) {
        let highQuotient = high / 10
        let highRemainder = high % 10
        // The remainder is below ten, so the quotient fits 64 bits.
        let lowDivision = UInt64(10).dividingFullWidth((high: highRemainder, low: low))
        return (Magnitude128(high: highQuotient, low: lowDivision.quotient), lowDivision.remainder)
    }

    /// The decimal digits, without leading zeros: "0" for zero.
    var digits: String {
        if isZero {
            return "0"
        }
        var out: [UInt8] = []
        var rest = self
        while !rest.isZero {
            let step = rest.dividedByTen()
            out.append(UInt8(step.remainder) + 0x30)
            rest = step.quotient
        }
        return String(decoding: out.reversed(), as: UTF8.self)
    }
}

/// An exact decimal number: `mantissa / 10^scale`, the mantissa below
/// 2^127 in size and the scale at most 30. Sums of money come out to the
/// cent, which a `Double` does not promise.
public struct DecimalValue: Hashable, CustomStringConvertible, ValueConvertible {
    let negative: Bool
    let magnitude: Magnitude128
    /// Digits after the point.
    public let scale: UInt8

    init(negative: Bool, magnitude: Magnitude128, scale: UInt8) {
        self.negative = negative && !magnitude.isZero
        self.magnitude = magnitude
        self.scale = scale
    }

    /// A whole number.
    public init(_ value: Int) {
        let size = value.magnitude
        self.init(negative: value < 0, magnitude: Magnitude128(high: 0, low: UInt64(size)), scale: 0)
    }

    /// `mantissa / 10^scale`. A scale past 30 is refused.
    public init(mantissa: Int64, scale: UInt8) throws {
        guard scale <= maxDecimalScale else {
            throw ValueError("a decimal keeps at most \(maxDecimalScale) digits after the point; \(scale) were asked for")
        }
        self.init(negative: mantissa < 0, magnitude: Magnitude128(high: 0, low: mantissa.magnitude), scale: scale)
    }

    /// Reads `-12.34`, `0.000001`, `5.00`, `1E+3`. The number is kept
    /// exactly, with as many digits after the point as the text has: one
    /// with more than 30 there, or with more digits than 127 bits hold,
    /// is refused, never rounded.
    public init(_ text: String) throws {
        let bytes = Array(text.utf8)
        var at = 0
        var negative = false
        if at < bytes.count && (bytes[at] == 0x2B || bytes[at] == 0x2D) {
            negative = bytes[at] == 0x2D
            at += 1
        }
        var whole: [UInt8] = []
        while at < bytes.count && bytes[at] >= 0x30 && bytes[at] <= 0x39 {
            whole.append(bytes[at])
            at += 1
        }
        var fraction: [UInt8] = []
        if at < bytes.count && bytes[at] == 0x2E {
            at += 1
            while at < bytes.count && bytes[at] >= 0x30 && bytes[at] <= 0x39 {
                fraction.append(bytes[at])
                at += 1
            }
        }
        guard !whole.isEmpty || !fraction.isEmpty else {
            throw ValueError("not a decimal number: \(text)")
        }
        var exponent = 0
        if at < bytes.count && (bytes[at] == 0x45 || bytes[at] == 0x65) {
            at += 1
            var exponentNegative = false
            if at < bytes.count && (bytes[at] == 0x2B || bytes[at] == 0x2D) {
                exponentNegative = bytes[at] == 0x2D
                at += 1
            }
            let start = at
            while at < bytes.count && bytes[at] >= 0x30 && bytes[at] <= 0x39 {
                // Beyond a billion the answer is the same: too large, too
                // small, or zero.
                if exponent < 1_000_000_000 {
                    exponent = exponent * 10 + Int(bytes[at] - 0x30)
                }
                at += 1
            }
            guard at > start else {
                throw ValueError("not a decimal number: \(text)")
            }
            if exponentNegative {
                exponent = -exponent
            }
        }
        guard at == bytes.count else {
            throw ValueError("not a decimal number: \(text)")
        }
        var significant = whole + fraction
        while let first = significant.first, first == 0x30 {
            significant.removeFirst()
        }
        var scale = fraction.count - exponent
        guard scale <= Int(maxDecimalScale) else {
            throw ValueError("a decimal keeps at most \(maxDecimalScale) digits after the point; \(text) has \(scale)")
        }
        if significant.isEmpty {
            self.init(negative: false, magnitude: .zero, scale: UInt8(max(0, scale)))
            return
        }
        if scale < 0 {
            // 2^127 has 39 digits: counted before the zeros are made.
            guard significant.count - scale <= 39 else {
                throw ValueError("\(text) has more digits than a decimal can hold")
            }
            significant += [UInt8](repeating: 0x30, count: -scale)
            scale = 0
        }
        var magnitude = Magnitude128.zero
        for digit in significant {
            guard let next = magnitude.timesTenPlus(UInt64(digit - 0x30)) else {
                throw ValueError("\(text) has more digits than a decimal can hold")
            }
            magnitude = next
        }
        self.init(negative: negative, magnitude: magnitude, scale: UInt8(scale))
    }

    /// The mantissa's digits with its sign: `-1234567` for -12345.67.
    public var mantissa: String {
        return (negative ? "-" : "") + magnitude.digits
    }

    /// Every digit, with exactly `scale` of them after the point:
    /// `5.00` in a column of scale 2.
    public var description: String {
        var digits = magnitude.digits
        let scale = Int(self.scale)
        if digits.count <= scale {
            digits = String(repeating: "0", count: scale + 1 - digits.count) + digits
        }
        let sign = negative ? "-" : ""
        if scale == 0 {
            return sign + digits
        }
        let point = digits.index(digits.endIndex, offsetBy: -scale)
        return sign + String(digits[..<point]) + "." + String(digits[point...])
    }

    /// The same number without trailing zeros after the point.
    private var normalized: DecimalValue {
        var magnitude = self.magnitude
        var scale = self.scale
        while scale > 0 {
            let step = magnitude.dividedByTen()
            if step.remainder != 0 {
                break
            }
            magnitude = step.quotient
            scale -= 1
        }
        return DecimalValue(negative: negative, magnitude: magnitude, scale: scale)
    }

    /// Equal when the numbers are: 5 equals 5.00.
    public static func == (lhs: DecimalValue, rhs: DecimalValue) -> Bool {
        let a = lhs.normalized
        let b = rhs.normalized
        return a.negative == b.negative && a.magnitude == b.magnitude && a.scale == b.scale
    }

    public func hash(into hasher: inout Hasher) {
        let n = normalized
        hasher.combine(n.negative)
        hasher.combine(n.magnitude)
        hasher.combine(n.scale)
    }

    public var databaseValue: Value {
        return .decimal(self)
    }
}
