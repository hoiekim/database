// How C++ values stand for the database's values.
//
//   Database    C++
//   NULL        nullptr
//   bool        bool
//   int         std::int64_t (any integer type; one that does not fit
//               64 signed bits is refused)
//   float       double
//   decimal     Decimal (exact: at most 30 digits after the point, and a
//               mantissa that fits 127 bits)
//   text        std::string, which must hold UTF-8
//   bytes       Bytes (std::vector<std::uint8_t>)
//   uuid        Uuid
//   timestamp   Timestamp: microseconds since 1970-01-01T00:00:00Z, a
//               std::chrono time point of the system clock
//   date        Date: days since 1970-01-01
//   json        Json: the JSON text, checked when it is made
//   list        Value::List (std::vector<Value>)

#ifndef HOIE_DATABASE_VALUES_HPP
#define HOIE_DATABASE_VALUES_HPP

#include <array>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <iosfwd>
#include <limits>
#include <stdexcept>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <variant>
#include <vector>

namespace hoie::database {

/// The bytes of a `bytes` value.
using Bytes = std::vector<std::uint8_t>;

/// A point in time as the database holds it: microseconds since
/// 1970-01-01T00:00:00Z, which 64 bits hold for about 292,000 years
/// either side. A time point of the system clock with a finer duration
/// (`std::chrono::system_clock::now()`) is made one with
/// `std::chrono::floor<std::chrono::microseconds>(t)`.
using Timestamp = std::chrono::time_point<std::chrono::system_clock, std::chrono::microseconds>;

/// A timestamp from microseconds since 1970-01-01T00:00:00Z.
constexpr Timestamp timestamp_from_micros(std::int64_t micros) noexcept {
    return Timestamp(std::chrono::microseconds(micros));
}

/// A timestamp's microseconds since 1970-01-01T00:00:00Z.
constexpr std::int64_t micros_of(Timestamp moment) noexcept {
    return moment.time_since_epoch().count();
}

/// A calendar day as the database holds it: days since 1970-01-01.
struct Date {
    std::int32_t days = 0;

    /// The day of the proleptic Gregorian calendar with this year, month
    /// (1 to 12) and day of the month. Refuses with `std::out_of_range` a
    /// month or day that is not one, and a day beyond what 32 bits of
    /// days hold.
    static Date from_ymd(std::int64_t year, unsigned month, unsigned day);

    struct Ymd {
        std::int64_t year;
        unsigned month;
        unsigned day;
    };
    /// The year, month and day this is.
    Ymd ymd() const noexcept;

    friend bool operator==(Date a, Date b) noexcept { return a.days == b.days; }
    friend bool operator!=(Date a, Date b) noexcept { return a.days != b.days; }
    friend bool operator<(Date a, Date b) noexcept { return a.days < b.days; }
};

/// A UUID: its 16 bytes in the order they are printed.
struct Uuid {
    std::array<std::uint8_t, 16> bytes{};

    /// Reads the 36-character form with hyphens
    /// (`6f9619ff-8b86-d011-b42d-00c04fc964ff`) or the 32 hex digits
    /// without them; `std::invalid_argument` for anything else.
    static Uuid parse(std::string_view text);
    /// The 36-character form, in lower case.
    std::string to_string() const;

    friend bool operator==(const Uuid& a, const Uuid& b) noexcept { return a.bytes == b.bytes; }
    friend bool operator!=(const Uuid& a, const Uuid& b) noexcept { return a.bytes != b.bytes; }
};

/// An exact decimal number: an integer of up to 127 bits and a sign (the
/// mantissa) and how many of its digits follow the point (the scale, at
/// most 30). `5.00` is mantissa 500 with scale 2, and compares equal to
/// `5`, though the two print differently and are different bytes on the
/// wire, as on the server.
class Decimal {
public:
    /// The most digits a decimal keeps after the point.
    static constexpr unsigned MAX_SCALE = 30;

    /// Zero.
    Decimal() noexcept = default;
    /// `mantissa / 10^scale`. `std::out_of_range` for a scale over 30.
    Decimal(std::int64_t mantissa, unsigned scale = 0);

    /// Reads a number as the server reads one from text: `-12.34`, `.5`,
    /// `1e3`, `2.5E-4`, `+7`, with spaces around it. Digits after the
    /// point beyond what can be kept (30, and 37 in all) are rounded
    /// away, halves away from zero. `std::invalid_argument` for text that
    /// is not a number, `std::out_of_range` for one too large or with more
    /// than 255 digits after the point once its exponent is applied.
    static Decimal parse(std::string_view text);

    /// From the wire's form: the mantissa's 16 bytes, two's complement,
    /// least significant first. `std::out_of_range` for a scale over 30
    /// or the one mantissa that cannot be negated, -2^127.
    static Decimal from_bytes(const std::array<std::uint8_t, 16>& mantissa, unsigned scale);
    /// The mantissa as the wire carries it.
    const std::array<std::uint8_t, 16>& mantissa_bytes() const noexcept { return mantissa_; }

    unsigned scale() const noexcept { return scale_; }
    /// The mantissa's digits, with a minus sign if it is negative.
    std::string mantissa_string() const;
    /// The number with exactly `scale()` digits after the point:
    /// `-12.30`, `5`, `0.000001`.
    std::string to_string() const;

    /// Numeric comparison: `5.00 == 5`.
    friend bool operator==(const Decimal& a, const Decimal& b) noexcept { return compare(a, b) == 0; }
    friend bool operator!=(const Decimal& a, const Decimal& b) noexcept { return compare(a, b) != 0; }
    friend bool operator<(const Decimal& a, const Decimal& b) noexcept { return compare(a, b) < 0; }

private:
    static int compare(const Decimal& a, const Decimal& b) noexcept;

    std::array<std::uint8_t, 16> mantissa_{};
    std::uint8_t scale_ = 0;
};

/// A JSON value, held as its text. The text is checked when a `Json` is
/// made, as the server will read it: it must be one JSON value (RFC
/// 8259) in UTF-8, nest no deeper than 100 arrays and objects, and hold
/// no integer beyond -2^63 to 2^64-1, which the server would keep as a
/// float instead (write `1e20` or `1.0e20` for the float). Read from the
/// server, the text is the stored form: no spaces, and object keys by
/// length, then by bytes.
class Json {
public:
    /// The JSON `null`.
    Json() : text_("null") {}
    /// Checks `text`; `std::invalid_argument` if it is not JSON the
    /// server keeps as written.
    explicit Json(std::string text);

    /// A JSON string holding `text`, which must be UTF-8.
    static Json string(std::string_view text);

    /// The most arrays and objects a JSON value may nest.
    static constexpr std::size_t MAX_DEPTH = 100;

    const std::string& text() const noexcept { return text_; }

    /// The same text. Two JSON values that differ only in spaces or in the
    /// order of their keys are not equal here; read back from the server
    /// both are in its one stored form.
    friend bool operator==(const Json& a, const Json& b) noexcept { return a.text_ == b.text_; }
    friend bool operator!=(const Json& a, const Json& b) noexcept { return a.text_ != b.text_; }

private:
    std::string text_;
};

/// Whether `text` is UTF-8 (without the surrogate halves, which UTF-8
/// does not encode).
bool is_utf8(std::string_view text) noexcept;

/// A value of the database: what a column holds, what a constant in an
/// expression is, what a row read back carries.
class Value {
public:
    using List = std::vector<Value>;
    using Variant = std::variant<std::nullptr_t, bool, std::int64_t, double, Decimal, std::string, Bytes, Uuid, Timestamp, Date, Json, List>;

    /// What kind of value it is, in the order of the variant.
    enum class Kind { Null, Bool, Int, Float, Decimal, Text, Bytes, Uuid, Timestamp, Date, Json, List };

    Value() noexcept : v_(nullptr) {}
    Value(std::nullptr_t) noexcept : v_(nullptr) {}
    Value(bool b) noexcept : v_(b) {}
    /// Any integer type but `bool` and the character types. One that does
    /// not fit 64 signed bits (an unsigned one past 2^63-1) is refused
    /// with `std::out_of_range`.
    template <class I, std::enable_if_t<std::is_integral_v<I> && !std::is_same_v<I, bool> && !std::is_same_v<I, char> && !std::is_same_v<I, wchar_t> &&
                                            !std::is_same_v<I, char16_t> && !std::is_same_v<I, char32_t>,
                                        int> = 0>
    Value(I n) : v_(checked_int(n)) {}
    Value(double x) noexcept : v_(x) {}
    Value(float x) noexcept : v_(static_cast<double>(x)) {}
    Value(Decimal d) noexcept : v_(std::move(d)) {}
    Value(const char* text) : v_(std::string(text)) {}
    Value(std::string text) noexcept : v_(std::move(text)) {}
    Value(std::string_view text) : v_(std::string(text)) {}
    Value(Bytes bytes) noexcept : v_(std::move(bytes)) {}
    Value(Uuid uuid) noexcept : v_(uuid) {}
    Value(Timestamp moment) noexcept : v_(moment) {}
    Value(Date day) noexcept : v_(day) {}
    Value(Json json) noexcept : v_(std::move(json)) {}
    Value(List items) noexcept : v_(std::move(items)) {}
    /// A pointer other than to text is not a value; without this it would
    /// be taken for a `bool`. A `char*`, or a `char` array, is text, as a
    /// `const char*` is.
    template <class T, std::enable_if_t<!std::is_same_v<std::remove_cv_t<T>, char>, int> = 0>
    Value(T*) = delete;

    Kind kind() const noexcept { return static_cast<Kind>(v_.index()); }
    bool is_null() const noexcept { return kind() == Kind::Null; }
    template <class T>
    bool is() const noexcept {
        return std::holds_alternative<T>(v_);
    }
    /// The value as `T`; `std::bad_variant_access` if it is of another kind.
    template <class T>
    const T& get() const {
        return std::get<T>(v_);
    }
    template <class T>
    const T* get_if() const noexcept {
        return std::get_if<T>(&v_);
    }
    const Variant& variant() const noexcept { return v_; }

    /// Same kind and same value. Floats compare as `==` does (NaN is not
    /// equal to itself), decimals numerically, JSON by its text.
    friend bool operator==(const Value& a, const Value& b) noexcept { return a.v_ == b.v_; }
    friend bool operator!=(const Value& a, const Value& b) noexcept { return !(a == b); }

private:
    template <class I>
    static std::int64_t checked_int(I n) {
        if constexpr (std::is_unsigned_v<I> && sizeof(I) >= sizeof(std::int64_t)) {
            if (n > static_cast<std::make_unsigned_t<std::int64_t>>(std::numeric_limits<std::int64_t>::max())) {
                throw std::out_of_range(std::to_string(n) + " does not fit the database's 64-bit integers");
            }
        }
        return static_cast<std::int64_t>(n);
    }

    Variant v_;
};

/// The name of a kind: `int`, `text`, `json`.
std::string_view kind_name(Value::Kind kind) noexcept;

/// A value as a person reads it, for messages and tests: `42`, `"text"`,
/// `2026-03-05T10:20:30.123456Z`, `[1, null]`.
std::ostream& operator<<(std::ostream& out, const Value& value);
std::string to_string(const Value& value);

}  // namespace hoie::database

#endif
