// Error codes and their names.

#include "hoie/database/errors.hpp"

#include <utility>

namespace hoie::database {

ErrorCode error_code_from_wire(std::uint8_t number) noexcept {
    if (number >= 1 && number <= 26) {
        return static_cast<ErrorCode>(number);
    }
    return ErrorCode::Internal;
}

std::string_view name(ErrorCode code) noexcept {
    switch (code) {
        case ErrorCode::UniqueViolation:
            return "UniqueViolation";
        case ErrorCode::ForeignKeyViolation:
            return "ForeignKeyViolation";
        case ErrorCode::NotNullViolation:
            return "NotNullViolation";
        case ErrorCode::CheckViolation:
            return "CheckViolation";
        case ErrorCode::TypeMismatch:
            return "TypeMismatch";
        case ErrorCode::NotFound:
            return "NotFound";
        case ErrorCode::AlreadyExists:
            return "AlreadyExists";
        case ErrorCode::InvalidRequest:
            return "InvalidRequest";
        case ErrorCode::KeyTooLong:
            return "KeyTooLong";
        case ErrorCode::LockTimeout:
            return "LockTimeout";
        case ErrorCode::Timeout:
            return "Timeout";
        case ErrorCode::TransactionAborted:
            return "TransactionAborted";
        case ErrorCode::AccessDenied:
            return "AccessDenied";
        case ErrorCode::ProtocolMismatch:
            return "ProtocolMismatch";
        case ErrorCode::Connection:
            return "Connection";
        case ErrorCode::Io:
            return "Io";
        case ErrorCode::Corrupt:
            return "Corrupt";
        case ErrorCode::Unavailable:
            return "Unavailable";
        case ErrorCode::Internal:
            return "Internal";
        case ErrorCode::Arithmetic:
            return "Arithmetic";
        case ErrorCode::OutOfRange:
            return "OutOfRange";
        case ErrorCode::Conflict:
            return "Conflict";
        case ErrorCode::NotPrepared:
            return "NotPrepared";
        case ErrorCode::Unmet:
            return "Unmet";
        case ErrorCode::WrongShard:
            return "WrongShard";
        case ErrorCode::SeveralShards:
            return "SeveralShards";
    }
    return "Internal";
}

namespace {

std::string what_of(const std::string& message, const std::optional<std::string>& constraint) {
    return constraint ? message + " (" + *constraint + ")" : message;
}

}  // namespace

DbError::DbError(ErrorCode code, std::string message, std::optional<std::string> constraint, std::optional<std::string> table)
    : std::runtime_error(what_of(message, constraint)), code_(code), message_(std::move(message)), constraint_(std::move(constraint)), table_(std::move(table)) {}

std::string detail::quoted(std::string_view text) {
    static const char digits[] = "0123456789abcdef";
    std::string out = "\"";
    for (const char ch : text) {
        const auto byte = static_cast<unsigned char>(ch);
        switch (ch) {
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
            case '\0':
                out += "\\0";
                break;
            default:
                if (byte < 0x20 || byte == 0x7f) {
                    out += "\\u{";
                    if (byte >= 16) out += digits[byte >> 4];
                    out += digits[byte & 15];
                    out += '}';
                } else {
                    out += ch;
                }
        }
    }
    out += '"';
    return out;
}

ProtocolError::ProtocolError(std::string_view what) : DbError(ErrorCode::Connection, "malformed message: " + std::string(what)) {}

}  // namespace hoie::database
