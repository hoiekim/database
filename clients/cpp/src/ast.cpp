// Types and the names of the protocol's enumerations.

#include "hoie/database/ast.hpp"

#include <array>

#include "hoie/database/errors.hpp"

namespace hoie::database {

const std::vector<std::pair<Func, std::string_view>> FUNCTIONS = {
    {Func::Lower, "lower"},
    {Func::Upper, "upper"},
    {Func::Length, "length"},
    {Func::OctetLength, "octet_length"},
    {Func::Trim, "trim"},
    {Func::Left, "left"},
    {Func::Substr, "substr"},
    {Func::SubstrBytes, "substr_bytes"},
    {Func::Strpos, "strpos"},
    {Func::Concat, "concat"},
    {Func::Replace, "replace"},
    {Func::Hex, "hex"},
    {Func::Similarity, "similarity"},
    {Func::Abs, "abs"},
    {Func::Ceil, "ceil"},
    {Func::Floor, "floor"},
    {Func::Round, "round"},
    {Func::Power, "power"},
    {Func::Least, "least"},
    {Func::Greatest, "greatest"},
    {Func::Sign, "sign"},
    {Func::Coalesce, "coalesce"},
    {Func::Nullif, "nullif"},
    {Func::Now, "now"},
    {Func::ParseTimestamp, "parse_timestamp"},
    {Func::RandomUuid, "random_uuid"},
    {Func::DatePart, "date_part"},
    {Func::JsonGet, "json_get"},
    {Func::JsonGetText, "json_get_text"},
    {Func::JsonTypeof, "json_typeof"},
    {Func::JsonLen, "json_len"},
    {Func::JsonContains, "json_contains"},
    {Func::JsonHasKey, "json_has_key"},
    {Func::JsonHasAny, "json_has_any"},
    {Func::JsonHasAll, "json_has_all"},
    {Func::JsonMerge, "json_merge"},
    {Func::JsonStripNulls, "json_strip_nulls"},
    {Func::JsonRemove, "json_remove"},
    {Func::JsonElems, "json_elems"},
    {Func::JsonPluck, "json_pluck"},
    {Func::JsonArray, "json_array"},
    {Func::JsonObject, "json_object"},
    {Func::ToJson, "to_json"},
    {Func::JsonTexts, "json_texts"},
    {Func::ListLen, "list_len"},
    {Func::ListOverlaps, "list_overlaps"},
    {Func::ListConcat, "list_concat"},
    {Func::ListDistinct, "list_distinct"},
    {Func::ListPosition, "list_position"},
    {Func::Matches, "matches"},
    {Func::MatchRank, "match_rank"},
    {Func::Headline, "headline"},
};

const std::vector<std::pair<CmpOp, std::string_view>> COMPARISONS = {
    {CmpOp::Eq, "eq"},
    {CmpOp::Ne, "ne"},
    {CmpOp::Lt, "lt"},
    {CmpOp::Le, "le"},
    {CmpOp::Gt, "gt"},
    {CmpOp::Ge, "ge"},
    {CmpOp::IsDistinctFrom, "is_distinct_from"},
    {CmpOp::IsNotDistinctFrom, "is_not_distinct_from"},
};

const std::vector<std::pair<ArithOp, std::string_view>> ARITHMETIC = {
    {ArithOp::Add, "add"}, {ArithOp::Sub, "sub"}, {ArithOp::Mul, "mul"}, {ArithOp::Div, "div"}, {ArithOp::Mod, "mod"},
};

const std::vector<std::pair<AggFunc, std::string_view>> AGGREGATES = {
    {AggFunc::Count, "count"}, {AggFunc::Sum, "sum"},         {AggFunc::Min, "min"},          {AggFunc::Max, "max"},
    {AggFunc::Avg, "avg"},     {AggFunc::Collect, "collect"}, {AggFunc::BoolOr, "bool_or"}, {AggFunc::BoolAnd, "bool_and"},
};

const std::vector<std::pair<SubqueryKind, std::string_view>> SUBQUERIES = {
    {SubqueryKind::Scalar, "scalar"},
    {SubqueryKind::Exists, "exists"},
    {SubqueryKind::List, "list"},
};

const Rights Rights::NONE{0};
const Rights Rights::READ{1};
const Rights Rights::INSERT{2};
const Rights Rights::UPDATE{4};
const Rights Rights::DELETE{8};
const Rights Rights::SCHEMA{16};
const Rights Rights::WRITE{2 | 4 | 8};
const Rights Rights::ALL{31};

namespace {

/// Each right with its name, in the order of their bits.
const std::array<std::pair<std::uint8_t, std::string_view>, 5> NAMED_RIGHTS = {{
    {1, "read"},
    {2, "insert"},
    {4, "update"},
    {8, "delete"},
    {16, "schema"},
}};

std::string_view trimmed(std::string_view text) {
    const auto space = [](char ch) { return ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' || ch == '\f' || ch == '\v'; };
    while (!text.empty() && space(text.front())) text.remove_prefix(1);
    while (!text.empty() && space(text.back())) text.remove_suffix(1);
    return text;
}

}  // namespace

Rights Rights::from_bits(std::uint8_t bits) {
    if ((bits & ~ALL.bits) != 0) {
        throw DbError(ErrorCode::InvalidRequest, std::to_string(bits) + " names a right that does not exist");
    }
    return Rights{bits};
}

Rights Rights::parse(std::string_view text) {
    Rights rights;
    while (true) {
        const std::size_t comma = text.find(',');
        const std::string_view word = trimmed(text.substr(0, comma));
        if (word == "write") {
            rights = rights | WRITE;
        } else if (word == "all") {
            rights = rights | ALL;
        } else {
            bool known = false;
            for (const auto& [bit, name] : NAMED_RIGHTS) {
                if (word == name) {
                    rights = rights | Rights{bit};
                    known = true;
                }
            }
            if (!known) {
                throw DbError(ErrorCode::InvalidRequest, detail::quoted(word) +
                                                             " is not a right: the rights are read, insert, update, delete and schema, with write "
                                                             "for the middle three and all for every one");
            }
        }
        if (comma == std::string_view::npos) break;
        text.remove_prefix(comma + 1);
    }
    return rights;
}

std::vector<std::string> Rights::names() const {
    std::vector<std::string> out;
    for (const auto& [bit, name] : NAMED_RIGHTS) {
        if ((bits & bit) != 0) out.emplace_back(name);
    }
    return out;
}

std::string Rights::to_string() const {
    std::string out;
    for (const std::string& name : names()) {
        if (!out.empty()) out += ", ";
        out += name;
    }
    return out;
}

namespace {

Type plain(std::uint8_t tag) {
    Type t;
    t.tag = tag;
    return t;
}

}  // namespace

const Type Type::Bool = plain(1);
const Type Type::Int = plain(2);
const Type Type::Float = plain(3);
const Type Type::Decimal = plain(4);
const Type Type::Text = plain(5);
const Type Type::Bytes = plain(6);
const Type Type::Uuid = plain(7);
const Type Type::Timestamp = plain(8);
const Type Type::Date = plain(9);
const Type Type::Json = plain(10);

Type Type::list(const Type& of) {
    Type t = plain(11);
    t.of = std::make_shared<const Type>(of);
    return t;
}

Type Type::decimal(unsigned precision, unsigned scale) {
    Type t = plain(12);
    t.precision = precision;
    t.scale = scale;
    return t;
}

std::string Type::name() const {
    static constexpr std::string_view names[] = {"bool", "int", "float", "decimal", "text", "bytes", "uuid", "timestamp", "date", "json"};
    if (tag == 11 && of) {
        return "list of " + of->name();
    }
    if (tag == 12) {
        return "decimal(" + std::to_string(precision) + ", " + std::to_string(scale) + ")";
    }
    if (tag >= 1 && tag <= 10) {
        return std::string(names[tag - 1]);
    }
    return "type " + std::to_string(tag);
}

bool operator==(const Type& a, const Type& b) noexcept {
    if (a.tag != b.tag) {
        return false;
    }
    if (a.tag == 11) {
        return a.of && b.of ? *a.of == *b.of : a.of == b.of;
    }
    if (a.tag == 12) {
        return a.precision == b.precision && a.scale == b.scale;
    }
    return true;
}

namespace ast {

const ColumnSpec* TableSpec::column(std::string_view name) const noexcept {
    for (const ColumnSpec& c : columns) {
        if (c.name == name) {
            return &c;
        }
    }
    return nullptr;
}

const IndexSpec* TableSpec::index(std::string_view name) const noexcept {
    for (const IndexSpec& i : indexes) {
        if (i.name == name) {
            return &i;
        }
    }
    return nullptr;
}

}  // namespace ast
}  // namespace hoie::database
