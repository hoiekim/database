// Reading a `database://` URL.

#include <charconv>
#include <cmath>

#include "hoie/database/connection.hpp"
#include "hoie/database/errors.hpp"

namespace hoie::database {

namespace {

DbError bad(const std::string& why) {
    return DbError(ErrorCode::InvalidRequest, "invalid database URL: " + why);
}

bool all_digits(std::string_view s) {
    if (s.empty()) {
        return false;
    }
    for (char c : s) {
        if (c < '0' || c > '9') {
            return false;
        }
    }
    return true;
}

int hex_value(char c) {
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

/// Percent-decoding, refusing a `%` that is not followed by two hex
/// digits (as the server's own client does) and bytes that are not UTF-8.
std::string decode(std::string_view text) {
    std::string out;
    for (std::size_t i = 0; i < text.size(); ++i) {
        if (text[i] != '%') {
            out.push_back(text[i]);
            continue;
        }
        if (text.size() - i < 3 || hex_value(text[i + 1]) < 0 || hex_value(text[i + 2]) < 0) {
            throw bad("a bad % escape");
        }
        out.push_back(static_cast<char>(hex_value(text[i + 1]) * 16 + hex_value(text[i + 2])));
        i += 2;
    }
    if (!is_utf8(out)) {
        throw bad("percent-encoding that is not UTF-8");
    }
    return out;
}

/// A time in seconds, kept to the millisecond below. Not NaN, not
/// negative, and no more milliseconds than 63 bits hold (about 292
/// million years).
std::chrono::milliseconds seconds(std::string_view value) {
    std::string_view digits = value;
    if (!digits.empty() && digits.front() == '+') {
        digits.remove_prefix(1);
    }
    double s = std::nan("");
    const auto [end, ec] = std::from_chars(digits.data(), digits.data() + digits.size(), s);
    if (ec != std::errc() || end != digits.data() + digits.size()) {
        s = std::nan("");
    }
    const double ms = std::floor(s * 1000.0);
    if (!(s >= 0 && ms < 9223372036854775808.0)) {
        throw bad("a time that is not a number of seconds");
    }
    return std::chrono::milliseconds(static_cast<std::int64_t>(ms));
}

}  // namespace

Config Config::from_url(std::string_view url) {
    constexpr std::string_view prefix = "database://";
    if (url.substr(0, prefix.size()) != prefix) {
        throw bad("it must start with database://");
    }
    std::string_view rest = url.substr(prefix.size());
    std::string_view query;
    if (const std::size_t q = rest.find('?'); q != std::string_view::npos) {
        query = rest.substr(q + 1);
        rest = rest.substr(0, q);
    }
    // The password may hold an `@`: the host follows the last one.
    const std::size_t at = rest.rfind('@');
    if (at == std::string_view::npos) {
        throw bad("no password before the host");
    }
    const std::string_view userinfo = rest.substr(0, at);
    const std::string_view address = rest.substr(at + 1);
    std::string_view user;
    std::string_view password = userinfo;
    if (const std::size_t colon = userinfo.find(':'); colon != std::string_view::npos) {
        user = userinfo.substr(0, colon);
        password = userinfo.substr(colon + 1);
    }
    std::string_view hostport = address;
    std::string_view path;
    if (const std::size_t slash = address.find('/'); slash != std::string_view::npos) {
        hostport = address.substr(0, slash);
        path = address.substr(slash + 1);
    }
    std::string_view host = hostport;
    std::uint16_t port = DEFAULT_PORT;
    if (const std::size_t colon = hostport.rfind(':'); colon != std::string_view::npos) {
        host = hostport.substr(0, colon);
        const std::string_view port_text = hostport.substr(colon + 1);
        unsigned value = 0;
        const auto [end, ec] = std::from_chars(port_text.data(), port_text.data() + port_text.size(), value);
        if (!all_digits(port_text) || ec != std::errc() || end != port_text.data() + port_text.size() || value > 65535) {
            throw bad("the port is not a number");
        }
        port = static_cast<std::uint16_t>(value);
    }
    if (host.empty()) {
        throw bad("no host");
    }
    Config config(std::string(host), port, decode(path.empty() ? user : path), decode(password));

    std::optional<bool> on;
    Tls how;
    while (!query.empty()) {
        std::string_view pair = query;
        if (const std::size_t amp = query.find('&'); amp != std::string_view::npos) {
            pair = query.substr(0, amp);
            query = query.substr(amp + 1);
        } else {
            query = {};
        }
        if (pair.empty()) {
            continue;
        }
        const std::size_t eq = pair.find('=');
        if (eq == std::string_view::npos) {
            throw bad("a setting without a value");
        }
        const std::string_view key = pair.substr(0, eq);
        const std::string value = decode(pair.substr(eq + 1));
        if (key == "pool") {
            std::size_t n = 0;
            const auto [end, ec] = std::from_chars(value.data(), value.data() + value.size(), n);
            if (!all_digits(value) || ec != std::errc() || end != value.data() + value.size() || n == 0) {
                throw bad("pool must be a positive number");
            }
            config.pool_size = n;
        } else if (key == "connect_timeout") {
            config.connect_timeout = seconds(value);
        } else if (key == "statement_timeout") {
            config.statement_timeout = seconds(value);
        } else if (key == "lock_wait") {
            config.lock_wait = seconds(value);
        } else if (key == "optimistic_runs") {
            // Read as Rust reads a number: digits, after an optional `+`.
            const std::string_view digits = !value.empty() && value.front() == '+' ? std::string_view(value).substr(1) : std::string_view(value);
            std::size_t n = 0;
            const auto [end, ec] = std::from_chars(digits.data(), digits.data() + digits.size(), n);
            if (digits.empty() || !all_digits(digits) || ec != std::errc() || end != digits.data() + digits.size()) {
                throw bad("optimistic_runs must be a number");
            }
            config.optimistic_runs = n;
        } else if (key == "socket") {
            if (value.empty()) {
                throw bad("socket must be a path");
            }
            config.socket = value;
        } else if (key == "name") {
            config.name = value;
        } else if (key == "tls") {
            if (value != "on" && value != "off") {
                throw bad("tls must be on or off");
            }
            on = value == "on";
        } else if (key == "tls_ca" || key == "tls_cert") {
            if (value.empty() || how.ca || how.cert) {
                throw bad("one of tls_ca and tls_cert, which must be a path");
            }
            (key == "tls_ca" ? how.ca : how.cert) = value;
        } else if (key == "tls_name") {
            if (value.empty()) {
                throw bad("tls_name must be a name");
            }
            how.name = value;
        } else if (key == "role") {
            if (value.empty() || config.database.empty()) {
                throw bad("role must be the name of a role, of a database the URL names");
            }
            config.role = value;
        } else {
            throw bad("an unknown setting");
        }
    }
    // A setting that says how to verify the server is not one to drop
    // quietly: with `tls=off` beside it, the URL contradicts itself.
    const bool verifies = how.ca.has_value() || how.cert.has_value() || how.name.has_value();
    if (on == false && verifies) {
        throw bad("tls=off beside a setting that only TLS uses");
    }
    if (on.value_or(false) || verifies) {
        config.tls = how;
    }
    if (config.tls && config.socket) {
        throw bad("a Unix domain socket is not encrypted: give socket or TLS, not both");
    }
    return config;
}

}  // namespace hoie::database
