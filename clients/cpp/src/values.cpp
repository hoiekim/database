// Dates, UUIDs, decimals, JSON text and how values print.

#include "hoie/database/values.hpp"

#include <algorithm>
#include <charconv>
#include <cmath>
#include <cstdio>
#include <ios>
#include <ostream>
#include <sstream>
#include <system_error>

#include "int128.hpp"

namespace hoie::database {

// ------------------------------------------------------------------ dates

// The day counts below follow the civil-calendar algorithms of Howard
// Hinnant's "chrono-Compatible Low-Level Date Algorithms": years are
// counted from March, so the leap day falls at the end of one, and
// 400-year eras repeat exactly.

Date Date::from_ymd(std::int64_t year, unsigned month, unsigned day) {
    if (month < 1 || month > 12) {
        throw std::out_of_range("month " + std::to_string(month) + " is not one of the twelve");
    }
    const bool leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    static constexpr unsigned lengths[] = {31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31};
    const unsigned length = lengths[month - 1] + (month == 2 && leap ? 1 : 0);
    if (day < 1 || day > length) {
        throw std::out_of_range("day " + std::to_string(day) + " is not a day of month " + std::to_string(month));
    }
    // 32 bits of days reach about 5.9 million years either side; a year
    // past ten million is refused before the arithmetic below could
    // overflow.
    if (year < -10'000'000 || year > 10'000'000) {
        throw std::out_of_range("year " + std::to_string(year) + " is beyond what a date can hold");
    }
    const std::int64_t y = month <= 2 ? year - 1 : year;
    const std::int64_t era = (y >= 0 ? y : y - 399) / 400;
    const std::int64_t year_of_era = y - era * 400;
    const std::int64_t day_of_year = (153 * (month > 2 ? month - 3 : month + 9) + 2) / 5 + day - 1;
    const std::int64_t day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    const std::int64_t days = era * 146097 + day_of_era - 719468;
    if (days < std::numeric_limits<std::int32_t>::min() || days > std::numeric_limits<std::int32_t>::max()) {
        throw std::out_of_range("year " + std::to_string(year) + " is beyond what a date can hold");
    }
    return Date{static_cast<std::int32_t>(days)};
}

Date::Ymd Date::ymd() const noexcept {
    const std::int64_t z = static_cast<std::int64_t>(days) + 719468;
    const std::int64_t era = (z >= 0 ? z : z - 146096) / 146097;
    const std::int64_t day_of_era = z - era * 146097;
    const std::int64_t year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    const std::int64_t day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    const std::int64_t mp = (5 * day_of_year + 2) / 153;
    const unsigned day = static_cast<unsigned>(day_of_year - (153 * mp + 2) / 5 + 1);
    const unsigned month = static_cast<unsigned>(mp < 10 ? mp + 3 : mp - 9);
    const std::int64_t year = year_of_era + era * 400 + (month <= 2 ? 1 : 0);
    return Ymd{year, month, day};
}

// ------------------------------------------------------------------ uuids

namespace {

int hex_digit(char c) noexcept {
    if (c >= '0' && c <= '9') {
        return c - '0';
    }
    if (c >= 'a' && c <= 'f') {
        return c - 'a' + 10;
    }
    if (c >= 'A' && c <= 'F') {
        return c - 'A' + 10;
    }
    return -1;
}

constexpr char HEX[] = "0123456789abcdef";

}  // namespace

Uuid Uuid::parse(std::string_view text) {
    std::string digits;
    if (text.size() == 36) {
        for (std::size_t i = 0; i < text.size(); ++i) {
            const bool hyphen_here = i == 8 || i == 13 || i == 18 || i == 23;
            if (hyphen_here != (text[i] == '-')) {
                throw std::invalid_argument("not a UUID: " + std::string(text));
            }
            if (!hyphen_here) {
                digits.push_back(text[i]);
            }
        }
    } else if (text.size() == 32) {
        digits = std::string(text);
    } else {
        throw std::invalid_argument("not a UUID: " + std::string(text));
    }
    Uuid uuid;
    for (std::size_t i = 0; i < 16; ++i) {
        const int high = hex_digit(digits[2 * i]);
        const int low = hex_digit(digits[2 * i + 1]);
        if (high < 0 || low < 0) {
            throw std::invalid_argument("not a UUID: " + std::string(text));
        }
        uuid.bytes[i] = static_cast<std::uint8_t>(high * 16 + low);
    }
    return uuid;
}

std::string Uuid::to_string() const {
    std::string out;
    out.reserve(36);
    for (std::size_t i = 0; i < 16; ++i) {
        if (i == 4 || i == 6 || i == 8 || i == 10) {
            out.push_back('-');
        }
        out.push_back(HEX[bytes[i] >> 4]);
        out.push_back(HEX[bytes[i] & 0xF]);
    }
    return out;
}

// --------------------------------------------------------------- decimals

namespace {

using detail::i128;
using detail::I128_MAX;
using detail::I128_MIN;
using detail::u128;

i128 mantissa_of(const std::array<std::uint8_t, 16>& bytes) noexcept {
    u128 v = 0;
    for (std::size_t i = 16; i-- > 0;) {
        v = (v << 8) | bytes[i];
    }
    return static_cast<i128>(v);
}

std::array<std::uint8_t, 16> bytes_of(i128 mantissa) noexcept {
    std::array<std::uint8_t, 16> out{};
    u128 v = static_cast<u128>(mantissa);
    for (std::size_t i = 0; i < 16; ++i) {
        out[i] = static_cast<std::uint8_t>(v & 0xFF);
        v >>= 8;
    }
    return out;
}

/// 10 to the power `n`, for `n` up to 38, the largest that fits.
i128 pow10(unsigned n) noexcept {
    i128 p = 1;
    for (unsigned i = 0; i < n; ++i) {
        p *= 10;
    }
    return p;
}

bool checked_mul(i128 a, i128 b, i128& out) noexcept {
    return !__builtin_mul_overflow(a, b, &out);
}

bool checked_add(i128 a, i128 b, i128& out) noexcept {
    return !__builtin_add_overflow(a, b, &out);
}

/// The digits of a magnitude, most significant first.
std::string digits_of(u128 v) {
    if (v == 0) {
        return "0";
    }
    std::string out;
    while (v != 0) {
        out.push_back(static_cast<char>('0' + static_cast<int>(v % 10)));
        v /= 10;
    }
    std::reverse(out.begin(), out.end());
    return out;
}

u128 magnitude(i128 v) noexcept {
    return v < 0 ? static_cast<u128>(0) - static_cast<u128>(v) : static_cast<u128>(v);
}

std::string_view trim_ascii_space(std::string_view s) noexcept {
    const auto space = [](char c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f' || c == '\v'; };
    while (!s.empty() && space(s.front())) {
        s.remove_prefix(1);
    }
    while (!s.empty() && space(s.back())) {
        s.remove_suffix(1);
    }
    return s;
}

}  // namespace

Decimal::Decimal(std::int64_t mantissa, unsigned scale) {
    if (scale > MAX_SCALE) {
        throw std::out_of_range("a decimal keeps at most 30 digits after the point, not " + std::to_string(scale));
    }
    mantissa_ = bytes_of(mantissa);
    scale_ = static_cast<std::uint8_t>(scale);
}

Decimal Decimal::from_bytes(const std::array<std::uint8_t, 16>& mantissa, unsigned scale) {
    if (scale > MAX_SCALE) {
        throw std::out_of_range("a decimal keeps at most 30 digits after the point, not " + std::to_string(scale));
    }
    if (mantissa_of(mantissa) == I128_MIN) {
        throw std::out_of_range("a decimal's mantissa cannot be -2^127");
    }
    Decimal d;
    d.mantissa_ = mantissa;
    d.scale_ = static_cast<std::uint8_t>(scale);
    return d;
}

// The server's own reading of a number from text (protocol/src/decimal.rs),
// step for step, so a number reads the same on both sides.
Decimal Decimal::parse(std::string_view text) {
    static constexpr std::size_t MAX_DIGITS = 37;
    const auto bad = [&]() { return std::invalid_argument("not a decimal number: " + std::string(text)); };
    const auto too_large = [&]() { return std::out_of_range("too large for a decimal: " + std::string(text)); };

    std::string_view s = trim_ascii_space(text);
    std::string_view number = s;
    std::int64_t exponent = 0;
    const std::size_t e = s.find_first_of("eE");
    if (e != std::string_view::npos) {
        number = s.substr(0, e);
        std::string_view digits = s.substr(e + 1);
        // As Rust reads an i32: an optional sign, then at least one digit.
        bool negative = false;
        if (!digits.empty() && (digits.front() == '+' || digits.front() == '-')) {
            negative = digits.front() == '-';
            digits.remove_prefix(1);
        }
        if (digits.empty()) {
            throw bad();
        }
        std::int64_t v = 0;
        for (char c : digits) {
            if (c < '0' || c > '9') {
                throw bad();
            }
            v = v * 10 + (c - '0');
            if (v > static_cast<std::int64_t>(std::numeric_limits<std::int32_t>::max()) + 1) {
                throw bad();
            }
        }
        exponent = negative ? -v : v;
        if (exponent > std::numeric_limits<std::int32_t>::max()) {
            throw bad();
        }
    }
    bool negative = false;
    if (!number.empty() && (number.front() == '-' || number.front() == '+')) {
        negative = number.front() == '-';
        number.remove_prefix(1);
    }
    std::string_view whole = number;
    std::string_view fraction;
    const std::size_t point = number.find('.');
    if (point != std::string_view::npos) {
        whole = number.substr(0, point);
        fraction = number.substr(point + 1);
    }
    if (whole.empty() && fraction.empty()) {
        throw bad();
    }
    const auto all_digits = [](std::string_view part) { return std::all_of(part.begin(), part.end(), [](char c) { return c >= '0' && c <= '9'; }); };
    if (!all_digits(whole) || !all_digits(fraction)) {
        throw bad();
    }
    // More digits after the point than can be kept are rounded away,
    // halves away from zero, rather than refused: only a whole part too
    // large is out of range.
    const std::size_t leading_zeros = std::min(whole.find_first_not_of('0'), whole.size());
    const std::size_t significant = whole.size() - leading_zeros;
    const std::size_t room = std::min(significant >= MAX_DIGITS ? 0 : MAX_DIGITS - significant, static_cast<std::size_t>(MAX_SCALE));
    bool round_up = false;
    if (fraction.size() > room) {
        round_up = fraction[room] >= '5';
        fraction = fraction.substr(0, room);
    }
    i128 mantissa = 0;
    for (std::string_view part : {whole, fraction}) {
        for (char c : part) {
            if (!checked_mul(mantissa, 10, mantissa) || !checked_add(mantissa, c - '0', mantissa)) {
                throw too_large();
            }
        }
    }
    if (round_up && !checked_add(mantissa, 1, mantissa)) {
        throw too_large();
    }
    std::int64_t scale = static_cast<std::int64_t>(fraction.size()) - exponent;
    if (scale < 0) {
        // 10^38 is the largest power of ten 128 bits hold.
        if (-scale > 38 || !checked_mul(mantissa, pow10(static_cast<unsigned>(-scale)), mantissa)) {
            throw too_large();
        }
        scale = 0;
    }
    if (scale > 255) {
        // The server reads a number whose scale does not fit its byte as
        // no number at all, however small the digits that would be lost.
        throw std::out_of_range("too many digits after the point for a decimal: " + std::string(text));
    }
    if (negative) {
        mantissa = -mantissa;
    }
    if (scale > static_cast<std::int64_t>(MAX_SCALE)) {
        // Rounds to 30 digits after the point, halves away from zero.
        const unsigned drop = static_cast<unsigned>(scale) - MAX_SCALE;
        if (drop > 38) {
            mantissa = 0;
        } else {
            const i128 divisor = pow10(drop);
            const i128 q = mantissa / divisor;
            const i128 r = mantissa % divisor;
            const i128 sign = mantissa < 0 ? -1 : (mantissa > 0 ? 1 : 0);
            mantissa = magnitude(r) * 2 >= static_cast<u128>(divisor) ? q + sign : q;
        }
        scale = MAX_SCALE;
    }
    Decimal d;
    d.mantissa_ = bytes_of(mantissa);
    d.scale_ = static_cast<std::uint8_t>(scale);
    return d;
}

std::string Decimal::mantissa_string() const {
    const i128 m = mantissa_of(mantissa_);
    return (m < 0 ? "-" : "") + digits_of(magnitude(m));
}

std::string Decimal::to_string() const {
    const i128 m = mantissa_of(mantissa_);
    std::string digits = digits_of(magnitude(m));
    const std::string sign = m < 0 ? "-" : "";
    if (scale_ == 0) {
        return sign + digits;
    }
    if (digits.size() < static_cast<std::size_t>(scale_) + 1) {
        digits.insert(0, static_cast<std::size_t>(scale_) + 1 - digits.size(), '0');
    }
    const std::size_t split = digits.size() - scale_;
    return sign + digits.substr(0, split) + "." + digits.substr(split);
}

int Decimal::compare(const Decimal& a, const Decimal& b) noexcept {
    // Each number is its whole part and its fraction, the fraction written
    // to 30 digits; both fit 128 bits, so the comparison is exact however
    // far apart the two scales are. The fraction carries the number's
    // sign, so the pairs order as the numbers do.
    const auto parts = [](const Decimal& d) {
        const i128 m = mantissa_of(d.mantissa_);
        const i128 p = pow10(d.scale_);
        return std::pair<i128, i128>{m / p, (m % p) * pow10(MAX_SCALE - d.scale_)};
    };
    const auto x = parts(a);
    const auto y = parts(b);
    if (x != y) {
        return x < y ? -1 : 1;
    }
    return 0;
}

// ------------------------------------------------------------------- utf-8

bool is_utf8(std::string_view text) noexcept {
    const auto* p = reinterpret_cast<const unsigned char*>(text.data());
    const std::size_t n = text.size();
    std::size_t i = 0;
    while (i < n) {
        const unsigned char c = p[i];
        if (c < 0x80) {
            ++i;
            continue;
        }
        std::size_t len;
        std::uint32_t cp;
        std::uint32_t least;
        if ((c & 0xE0) == 0xC0) {
            len = 2;
            cp = c & 0x1F;
            least = 0x80;
        } else if ((c & 0xF0) == 0xE0) {
            len = 3;
            cp = c & 0x0F;
            least = 0x800;
        } else if ((c & 0xF8) == 0xF0) {
            len = 4;
            cp = c & 0x07;
            least = 0x10000;
        } else {
            return false;
        }
        if (n - i < len) {
            return false;
        }
        for (std::size_t k = 1; k < len; ++k) {
            if ((p[i + k] & 0xC0) != 0x80) {
                return false;
            }
            cp = (cp << 6) | (p[i + k] & 0x3F);
        }
        if (cp < least || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF)) {
            return false;
        }
        i += len;
    }
    return true;
}

// -------------------------------------------------------------------- json

namespace {

/// Checks JSON text the way the server's parser (serde_json) reads it,
/// refusing in addition what the server would keep other than as written.
class JsonCheck {
public:
    explicit JsonCheck(std::string_view text) : s_(text) {}

    /// Throws `std::invalid_argument`, saying why, unless the text is
    /// good.
    void run() {
        space();
        value(0);
        space();
        if (pos_ != s_.size()) {
            fail("more after the value");
        }
    }

private:
    [[noreturn]] void fail(const std::string& why) const {
        throw std::invalid_argument("not JSON the database keeps as written: " + why + " at byte " + std::to_string(pos_));
    }

    char peek() const noexcept { return pos_ < s_.size() ? s_[pos_] : '\0'; }
    bool at_end() const noexcept { return pos_ >= s_.size(); }

    void space() noexcept {
        while (!at_end() && (s_[pos_] == ' ' || s_[pos_] == '\t' || s_[pos_] == '\n' || s_[pos_] == '\r')) {
            ++pos_;
        }
    }

    void word(std::string_view w) {
        if (s_.substr(pos_, w.size()) != w) {
            fail("not JSON");
        }
        pos_ += w.size();
    }

    void value(std::size_t depth) {
        if (at_end()) {
            fail("the text ends where a value should be");
        }
        switch (peek()) {
            case 'n':
                return word("null");
            case 't':
                return word("true");
            case 'f':
                return word("false");
            case '"':
                return string();
            case '[':
            case '{':
                return container(depth + 1);
            default:
                return number();
        }
    }

    void container(std::size_t depth) {
        if (depth > Json::MAX_DEPTH) {
            fail("nested more than 100 levels deep");
        }
        const bool object = peek() == '{';
        const char close = object ? '}' : ']';
        ++pos_;
        space();
        if (peek() == close) {
            ++pos_;
            return;
        }
        for (;;) {
            if (object) {
                if (peek() != '"') {
                    fail("an object's key is not a string");
                }
                string();
                space();
                if (peek() != ':') {
                    fail("no colon after an object's key");
                }
                ++pos_;
                space();
            }
            value(depth);
            space();
            if (peek() == ',') {
                ++pos_;
                space();
                continue;
            }
            if (peek() == close) {
                ++pos_;
                return;
            }
            fail("neither a comma nor the end of the list");
        }
    }

    unsigned hex4() {
        if (s_.size() - pos_ < 4) {
            fail("a short \\u escape");
        }
        unsigned v = 0;
        for (int i = 0; i < 4; ++i) {
            const int d = hex_digit(s_[pos_++]);
            if (d < 0) {
                fail("a \\u escape that is not hex");
            }
            v = v * 16 + static_cast<unsigned>(d);
        }
        return v;
    }

    void string() {
        ++pos_;
        const std::size_t start = pos_;
        for (;;) {
            if (at_end()) {
                fail("a string without its closing quote");
            }
            const auto c = static_cast<unsigned char>(s_[pos_]);
            if (c == '"') {
                if (!is_utf8(s_.substr(start, pos_ - start))) {
                    fail("a string that is not UTF-8");
                }
                ++pos_;
                return;
            }
            if (c < 0x20) {
                fail("a control character in a string");
            }
            if (c != '\\') {
                ++pos_;
                continue;
            }
            ++pos_;
            const char escape = peek();
            ++pos_;
            switch (escape) {
                case '"':
                case '\\':
                case '/':
                case 'b':
                case 'f':
                case 'n':
                case 'r':
                case 't':
                    break;
                case 'u': {
                    const unsigned unit = hex4();
                    if (unit >= 0xDC00 && unit <= 0xDFFF) {
                        fail("a lone trailing surrogate");
                    }
                    if (unit >= 0xD800 && unit <= 0xDBFF) {
                        if (s_.substr(pos_, 2) != "\\u") {
                            fail("a lone leading surrogate");
                        }
                        pos_ += 2;
                        const unsigned next = hex4();
                        if (next < 0xDC00 || next > 0xDFFF) {
                            fail("a lone leading surrogate");
                        }
                    }
                    break;
                }
                default:
                    fail("an unknown escape");
            }
        }
    }

    void digits() {
        if (!(peek() >= '0' && peek() <= '9')) {
            fail("a number without digits");
        }
        while (peek() >= '0' && peek() <= '9') {
            ++pos_;
        }
    }

    void number() {
        const std::size_t start = pos_;
        const bool negative = peek() == '-';
        if (negative) {
            ++pos_;
        }
        const std::size_t first = pos_;
        if (peek() == '0') {
            ++pos_;
            if (peek() >= '0' && peek() <= '9') {
                fail("a number with a leading zero");
            }
        } else {
            digits();
        }
        const std::size_t whole_end = pos_;
        bool integer = true;
        std::size_t fraction_start = pos_;
        std::size_t fraction_end = pos_;
        if (peek() == '.') {
            integer = false;
            ++pos_;
            fraction_start = pos_;
            digits();
            fraction_end = pos_;
        }
        std::int64_t exponent = 0;
        if (peek() == 'e' || peek() == 'E') {
            integer = false;
            ++pos_;
            bool down = false;
            if (peek() == '+' || peek() == '-') {
                down = peek() == '-';
                ++pos_;
            }
            const std::size_t exponent_start = pos_;
            digits();
            for (std::size_t i = exponent_start; i < pos_; ++i) {
                exponent = std::min<std::int64_t>(exponent * 10 + (s_[i] - '0'), 1'000'000'000);
            }
            if (down) {
                exponent = -exponent;
            }
        }
        const std::string_view whole = s_.substr(first, whole_end - first);
        if (integer) {
            // serde_json keeps an integer exactly when it fits 64 bits,
            // signed if negative, and reads any other as a float.
            std::uint64_t v = 0;
            const auto [end, ec] = std::from_chars(whole.data(), whole.data() + whole.size(), v);
            static_cast<void>(end);
            const std::uint64_t most = negative ? static_cast<std::uint64_t>(1) << 63 : std::numeric_limits<std::uint64_t>::max();
            if (ec != std::errc() || v > most) {
                fail("an integer beyond 64 bits, which the database would keep as a float (write it with a fraction or an exponent for the float)");
            }
            return;
        }
        // A float too large for 64 bits is refused by serde_json; one too
        // small is read as zero. The magnitude is the place of the first
        // digit that is not zero, moved by the exponent.
        const std::string_view fraction = s_.substr(fraction_start, fraction_end - fraction_start);
        std::int64_t place;
        const std::size_t lead = whole.find_first_not_of('0');
        if (lead != std::string_view::npos) {
            place = static_cast<std::int64_t>(whole.size() - lead);
        } else {
            const std::size_t f = fraction.find_first_not_of('0');
            if (f == std::string_view::npos) {
                return;
            }
            place = -static_cast<std::int64_t>(f);
        }
        if (place + exponent > 309) {
            fail("a number too large for a float");
        }
        if (place + exponent >= 308) {
            double v = 0;
            const auto [end, ec] = std::from_chars(s_.data() + start, s_.data() + pos_, v);
            static_cast<void>(end);
            if (ec == std::errc::result_out_of_range || std::isinf(v)) {
                fail("a number too large for a float");
            }
        }
    }

    std::string_view s_;
    std::size_t pos_ = 0;
};

void escape_json_string(std::string& out, std::string_view text) {
    out.push_back('"');
    for (char ch : text) {
        const auto c = static_cast<unsigned char>(ch);
        switch (c) {
            case '"':
                out += "\\\"";
                break;
            case '\\':
                out += "\\\\";
                break;
            case '\n':
                out += "\\n";
                break;
            case '\r':
                out += "\\r";
                break;
            case '\t':
                out += "\\t";
                break;
            case '\b':
                out += "\\b";
                break;
            case '\f':
                out += "\\f";
                break;
            default:
                if (c < 0x20) {
                    out += "\\u00";
                    out.push_back(HEX[c >> 4]);
                    out.push_back(HEX[c & 0xF]);
                } else {
                    out.push_back(ch);
                }
        }
    }
    out.push_back('"');
}

}  // namespace

Json::Json(std::string text) : text_(std::move(text)) {
    JsonCheck(text_).run();
}

Json Json::string(std::string_view text) {
    if (!is_utf8(text)) {
        throw std::invalid_argument("text that is not UTF-8 cannot be a JSON string");
    }
    std::string out;
    escape_json_string(out, text);
    return Json(std::move(out));
}

// ---------------------------------------------------------------- printing

std::string_view kind_name(Value::Kind kind) noexcept {
    switch (kind) {
        case Value::Kind::Null:
            return "null";
        case Value::Kind::Bool:
            return "bool";
        case Value::Kind::Int:
            return "int";
        case Value::Kind::Float:
            return "float";
        case Value::Kind::Decimal:
            return "decimal";
        case Value::Kind::Text:
            return "text";
        case Value::Kind::Bytes:
            return "bytes";
        case Value::Kind::Uuid:
            return "uuid";
        case Value::Kind::Timestamp:
            return "timestamp";
        case Value::Kind::Date:
            return "date";
        case Value::Kind::Json:
            return "json";
        case Value::Kind::List:
            return "list";
    }
    return "unknown";
}

namespace {

void print_ymd(std::string& out, Date::Ymd ymd) {
    std::string year = std::to_string(ymd.year < 0 ? -ymd.year : ymd.year);
    if (year.size() < 4) {
        year.insert(0, 4 - year.size(), '0');
    }
    if (ymd.year < 0) {
        out.push_back('-');
    }
    out += year;
    const auto two = [&](unsigned n) {
        out.push_back(static_cast<char>('0' + n / 10));
        out.push_back(static_cast<char>('0' + n % 10));
    };
    out.push_back('-');
    two(ymd.month);
    out.push_back('-');
    two(ymd.day);
}

void print(std::string& out, const Value& value) {
    struct Visitor {
        std::string& out;
        void operator()(std::nullptr_t) const { out += "null"; }
        void operator()(bool b) const { out += b ? "true" : "false"; }
        void operator()(std::int64_t n) const { out += std::to_string(n); }
        void operator()(double x) const {
            if (std::isnan(x)) {
                out += "NaN";
            } else if (std::isinf(x)) {
                out += x < 0 ? "-inf" : "inf";
            } else {
                char buf[32];
                const auto [end, ec] = std::to_chars(buf, buf + sizeof buf, x);
                static_cast<void>(ec);
                out.append(buf, end);
            }
        }
        void operator()(const Decimal& d) const { out += d.to_string(); }
        void operator()(const std::string& s) const { escape_json_string(out, s); }
        void operator()(const Bytes& b) const {
            out += "0x";
            for (std::uint8_t byte : b) {
                out.push_back(HEX[byte >> 4]);
                out.push_back(HEX[byte & 0xF]);
            }
        }
        void operator()(const Uuid& u) const { out += u.to_string(); }
        void operator()(Timestamp t) const {
            const std::int64_t micros = micros_of(t);
            // Floor division, so a moment before 1970 has its day and its
            // time of day the right way round.
            std::int64_t days = micros / 86'400'000'000;
            std::int64_t rest = micros % 86'400'000'000;
            if (rest < 0) {
                rest += 86'400'000'000;
                days -= 1;
            }
            print_ymd(out, Date{static_cast<std::int32_t>(days)}.ymd());
            char buf[32];
            std::snprintf(buf, sizeof buf, "T%02d:%02d:%02d.%06dZ", static_cast<int>(rest / 3'600'000'000), static_cast<int>(rest / 60'000'000 % 60),
                          static_cast<int>(rest / 1'000'000 % 60), static_cast<int>(rest % 1'000'000));
            out += buf;
        }
        void operator()(Date d) const { print_ymd(out, d.ymd()); }
        void operator()(const Json& j) const { out += j.text(); }
        void operator()(const Value::List& items) const {
            out.push_back('[');
            for (std::size_t i = 0; i < items.size(); ++i) {
                if (i != 0) {
                    out += ", ";
                }
                print(out, items[i]);
            }
            out.push_back(']');
        }
    };
    std::visit(Visitor{out}, value.variant());
}

}  // namespace

std::string to_string(const Value& value) {
    std::string out;
    print(out, value);
    return out;
}

std::ostream& operator<<(std::ostream& out, const Value& value) {
    return out << to_string(value);
}

}  // namespace hoie::database
