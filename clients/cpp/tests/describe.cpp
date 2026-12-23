#include "describe.hpp"

#include <cstring>
#include <memory>
#include <stdexcept>
#include <utility>
#include <vector>

namespace describe {

using tjson::Node;
namespace ast = db::ast;

const Node& fixtures() {
    static const Node loaded = tjson::load(std::string(HOIE_DATABASE_FIXTURES) + "/vectors.json");
    return loaded;
}

namespace {

Node num(long long n) {
    return Node::number(std::to_string(n));
}

double float_from(const std::string& bits) {
    std::vector<std::uint8_t> b = tjson::unhex(bits);
    if (b.size() != 8) throw std::runtime_error("a float's bits are 8 bytes: " + bits);
    std::uint64_t n = 0;
    for (std::uint8_t byte : b) n = (n << 8) | byte;
    double x;
    std::memcpy(&x, &n, sizeof x);
    return x;
}

std::string float_to(double x) {
    std::uint64_t n;
    std::memcpy(&n, &x, sizeof n);
    std::uint8_t b[8];
    for (int i = 7; i >= 0; --i) {
        b[i] = static_cast<std::uint8_t>(n & 0xFF);
        n >>= 8;
    }
    return tjson::hex(b, 8);
}

/// The 16 bytes, two's complement and least significant first, of a
/// mantissa written in decimal digits.
std::array<std::uint8_t, 16> mantissa_from(const std::string& digits) {
    std::array<std::uint8_t, 16> out{};
    bool negative = !digits.empty() && digits[0] == '-';
    for (std::size_t i = negative ? 1 : 0; i < digits.size(); ++i) {
        unsigned carry = static_cast<unsigned>(digits[i] - '0');
        for (std::uint8_t& byte : out) {
            unsigned v = byte * 10u + carry;
            byte = static_cast<std::uint8_t>(v & 0xFF);
            carry = v >> 8;
        }
    }
    if (negative) {
        unsigned carry = 1;
        for (std::uint8_t& byte : out) {
            unsigned v = static_cast<std::uint8_t>(~byte) + carry;
            byte = static_cast<std::uint8_t>(v & 0xFF);
            carry = v >> 8;
        }
    }
    return out;
}

template <class E>
E named(const std::vector<std::pair<E, std::string_view>>& table, const std::string& name) {
    for (const auto& [member, member_name] : table) {
        if (member_name == name) return member;
    }
    throw std::runtime_error("no member named " + name);
}

template <class E>
std::string name_of(const std::vector<std::pair<E, std::string_view>>& table, E member) {
    for (const auto& [m, member_name] : table) {
        if (m == member) return std::string(member_name);
    }
    throw std::runtime_error("a member with no name");
}

const std::vector<std::pair<db::Direction, std::string_view>> DIRECTIONS = {{db::Direction::Up, "up"}, {db::Direction::Down, "down"}};
const std::vector<std::pair<db::JoinKind, std::string_view>> JOINS = {{db::JoinKind::Inner, "inner"}, {db::JoinKind::Left, "left"}};
const std::vector<std::pair<db::OnDelete, std::string_view>> ON_DELETE = {
    {db::OnDelete::Restrict, "restrict"}, {db::OnDelete::Cascade, "cascade"}, {db::OnDelete::SetNull, "set_null"}};
const std::vector<std::pair<db::TextConfig, std::string_view>> TEXT_CONFIGS = {{db::TextConfig::Simple, "simple"}, {db::TextConfig::English, "english"}};
const std::vector<std::pair<db::TxnKind, std::string_view>> TXNS = {
    {db::TxnKind::Read, "read"}, {db::TxnKind::Exclusive, "exclusive"}, {db::TxnKind::Optimistic, "optimistic"}};
const std::vector<std::pair<ast::BoundSpec::Kind, std::string_view>> BOUNDS = {
    {ast::BoundSpec::Kind::Unbounded, "unbounded"}, {ast::BoundSpec::Kind::Included, "included"}, {ast::BoundSpec::Kind::Excluded, "excluded"}};
const std::vector<std::pair<ast::OnConflictSpec::Kind, std::string_view>> CONFLICTS = {
    {ast::OnConflictSpec::Kind::Fail, "error"}, {ast::OnConflictSpec::Kind::DoNothing, "do_nothing"}, {ast::OnConflictSpec::Kind::DoUpdate, "do_update"}};

ast::ExprPtr make(ast::Expr e) {
    return std::make_shared<const ast::Expr>(std::move(e));
}

ast::ExprPtr opt_expr_from(const Node& d) {
    return d.is_null() ? nullptr : expr_from(d);
}

Node opt_expr_to(const ast::ExprPtr& e) {
    return e ? expr_to(*e) : Node();
}

std::vector<ast::ExprPtr> exprs_from(const Node& items) {
    std::vector<ast::ExprPtr> out;
    for (const Node& item : items.items()) out.push_back(expr_from(item));
    return out;
}

Node exprs_to(const std::vector<ast::ExprPtr>& items) {
    Node out = Node::array();
    for (const ast::ExprPtr& item : items) out.push(expr_to(*item));
    return out;
}

std::vector<std::string> strings_from(const Node& items) {
    std::vector<std::string> out;
    for (const Node& item : items.items()) out.push_back(item.text());
    return out;
}

Node strings_to(const std::vector<std::string>& items) {
    Node out = Node::array();
    for (const std::string& item : items) out.push(Node(item));
    return out;
}

Node opt_string(const std::optional<std::string>& s) {
    return s ? Node(*s) : Node();
}

std::optional<std::string> opt_string_from(const Node& d) {
    if (d.is_null()) return std::nullopt;
    return d.text();
}

Node object(std::initializer_list<std::pair<const std::string, Node>> members) {
    return Node::object(std::map<std::string, Node>(members));
}

ast::Select select_from(const Node& d) {
    return ast::Select{d["name"].text(), expr_from(d["expr"])};
}

Node select_to(const ast::Select& s) {
    return object({{"name", Node(s.name)}, {"expr", expr_to(*s.expr)}});
}

std::vector<ast::Select> selects_from(const Node& items) {
    std::vector<ast::Select> out;
    for (const Node& item : items.items()) out.push_back(select_from(item));
    return out;
}

ast::BoundSpec bound_from(const Node& d) {
    ast::BoundSpec b;
    b.kind = named(BOUNDS, d["kind"].text());
    if (d.has("values")) b.values = exprs_from(d["values"]);
    return b;
}

Node bound_to(const ast::BoundSpec& b) {
    if (b.kind == ast::BoundSpec::Kind::Unbounded) return object({{"kind", Node("unbounded")}});
    return object({{"kind", Node(name_of(BOUNDS, b.kind))}, {"values", exprs_to(b.values)}});
}

std::vector<ast::KeyRangeSpec> ranges_from(const Node& items) {
    std::vector<ast::KeyRangeSpec> out;
    for (const Node& r : items.items()) out.push_back(ast::KeyRangeSpec{bound_from(r["lower"]), bound_from(r["upper"]), r["nulls"].boolean()});
    return out;
}

Node ranges_to(const std::vector<ast::KeyRangeSpec>& items) {
    Node out = Node::array();
    for (const ast::KeyRangeSpec& r : items) out.push(object({{"lower", bound_to(r.lower)}, {"upper", bound_to(r.upper)}, {"nulls", Node(r.nulls)}}));
    return out;
}

ast::Access access_from(const Node& d) {
    const std::string& kind = d["kind"].text();
    if (kind == "primary") return ast::Primary{ranges_from(d["ranges"]), d["reverse"].boolean()};
    if (kind == "index") return ast::Index{d["index"].text(), ranges_from(d["ranges"]), d["reverse"].boolean()};
    if (kind == "walk") {
        ast::Walk w;
        for (const Node& key : d["start"].items()) w.start.push_back(exprs_from(key));
        w.parent = d["parent"].text();
        w.direction = named(DIRECTIONS, d["direction"].text());
        w.index = opt_string_from(d["index"]);
        w.prune = opt_expr_from(d["prune"]);
        w.stop = opt_expr_from(d["stop"]);
        w.max_depth = d["max_depth"].integer();
        return w;
    }
    if (kind == "search") return ast::Search{d["index"].text(), exprs_from(d["prefix"]), expr_from(d["query"]), d["match_prefix"].boolean()};
    if (kind == "whole") return ast::Whole{};
    throw std::runtime_error("access of kind " + kind);
}

Node access_to(const ast::Access& a) {
    if (const auto* p = std::get_if<ast::Primary>(&a)) {
        return object({{"kind", Node("primary")}, {"ranges", ranges_to(p->ranges)}, {"reverse", Node(p->reverse)}});
    }
    if (const auto* i = std::get_if<ast::Index>(&a)) {
        return object({{"kind", Node("index")}, {"index", Node(i->index)}, {"ranges", ranges_to(i->ranges)}, {"reverse", Node(i->reverse)}});
    }
    if (const auto* w = std::get_if<ast::Walk>(&a)) {
        Node start = Node::array();
        for (const auto& key : w->start) start.push(exprs_to(key));
        return object({{"kind", Node("walk")},
                       {"start", start},
                       {"parent", Node(w->parent)},
                       {"direction", Node(name_of(DIRECTIONS, w->direction))},
                       {"index", opt_string(w->index)},
                       {"prune", opt_expr_to(w->prune)},
                       {"stop", opt_expr_to(w->stop)},
                       {"max_depth", num(w->max_depth)}});
    }
    if (std::holds_alternative<ast::Whole>(a)) return object({{"kind", Node("whole")}});
    const auto& s = std::get<ast::Search>(a);
    return object({{"kind", Node("search")},
                   {"index", Node(s.index)},
                   {"prefix", exprs_to(s.prefix)},
                   {"query", expr_to(*s.query)},
                   {"match_prefix", Node(s.match_prefix)}});
}

std::vector<ast::Assign> assigns_from(const Node& items) {
    std::vector<ast::Assign> out;
    for (const Node& a : items.items()) out.push_back(ast::Assign{a["column"].text(), expr_from(a["value"])});
    return out;
}

Node error_to(const db::DbError& e, const std::map<long long, std::string>& names) {
    long long code = static_cast<long long>(e.code());
    return object({{"kind", Node("error")},
                   {"code", num(code)},
                   {"code_name", Node(names.at(code))},
                   {"message", Node(e.message())},
                   {"constraint", opt_string(e.constraint())},
                   {"table", opt_string(e.table())}});
}

}  // namespace

// ------------------------------------------------------------------ values

db::Value value_from(const Node& d) {
    const std::string& kind = d["kind"].text();
    if (kind == "null") return db::Value();
    if (kind == "bool") return db::Value(d["value"].boolean());
    if (kind == "int") return db::Value(static_cast<std::int64_t>(d["value"].integer()));
    if (kind == "float") return db::Value(float_from(d["bits"].text()));
    if (kind == "decimal") {
        return db::Value(db::Decimal::from_bytes(mantissa_from(d["mantissa"].text()), static_cast<unsigned>(d["scale"].integer())));
    }
    if (kind == "text") return db::Value(d["value"].text());
    if (kind == "bytes") return db::Value(tjson::unhex(d["hex"].text()));
    if (kind == "uuid") return db::Value(db::Uuid::parse(d["hex"].text()));
    if (kind == "timestamp") return db::Value(db::timestamp_from_micros(d["micros"].integer()));
    if (kind == "date") return db::Value(db::Date{static_cast<std::int32_t>(d["days"].integer())});
    if (kind == "json") return db::Value(db::Json(d["text"].text()));
    if (kind == "list") {
        db::Value::List items;
        for (const Node& item : d["items"].items()) items.push_back(value_from(item));
        return db::Value(std::move(items));
    }
    throw std::runtime_error("a value of kind " + kind);
}

Node value_to(const db::Value& v) {
    using K = db::Value::Kind;
    switch (v.kind()) {
        case K::Null: return object({{"kind", Node("null")}});
        case K::Bool: return object({{"kind", Node("bool")}, {"value", Node(v.get<bool>())}});
        case K::Int: return object({{"kind", Node("int")}, {"value", Node(std::to_string(v.get<std::int64_t>()))}});
        case K::Float: return object({{"kind", Node("float")}, {"bits", Node(float_to(v.get<double>()))}});
        case K::Decimal: {
            const db::Decimal& d = v.get<db::Decimal>();
            return object({{"kind", Node("decimal")}, {"mantissa", Node(d.mantissa_string())}, {"scale", num(d.scale())}});
        }
        case K::Text: return object({{"kind", Node("text")}, {"value", Node(v.get<std::string>())}});
        case K::Bytes: return object({{"kind", Node("bytes")}, {"hex", Node(tjson::hex(v.get<db::Bytes>()))}});
        case K::Uuid: {
            const auto& b = v.get<db::Uuid>().bytes;
            return object({{"kind", Node("uuid")}, {"hex", Node(tjson::hex(b.data(), b.size()))}});
        }
        case K::Timestamp: return object({{"kind", Node("timestamp")}, {"micros", Node(std::to_string(db::micros_of(v.get<db::Timestamp>())))}});
        case K::Date: return object({{"kind", Node("date")}, {"days", num(v.get<db::Date>().days)}});
        case K::Json: return object({{"kind", Node("json")}, {"text", Node(v.get<db::Json>().text())}});
        case K::List: {
            Node items = Node::array();
            for (const db::Value& item : v.get<db::Value::List>()) items.push(value_to(item));
            return object({{"kind", Node("list")}, {"items", items}});
        }
    }
    throw std::runtime_error("a value of no kind");
}

namespace {
const std::vector<std::pair<std::string, const db::Type*>> PLAIN_TYPES = {
    {"bool", &db::Type::Bool}, {"int", &db::Type::Int},   {"float", &db::Type::Float},         {"text", &db::Type::Text}, {"bytes", &db::Type::Bytes},
    {"uuid", &db::Type::Uuid}, {"timestamp", &db::Type::Timestamp}, {"date", &db::Type::Date}, {"json", &db::Type::Json}};
}

db::Type type_from(const Node& d) {
    const std::string& kind = d["kind"].text();
    if (kind == "list") return db::Type::list(type_from(d["of"]));
    if (kind == "decimal") {
        if (d["precision"].is_null()) return db::Type::Decimal;
        return db::Type::decimal(static_cast<unsigned>(d["precision"].integer()), static_cast<unsigned>(d["scale"].integer()));
    }
    for (const auto& [name, type] : PLAIN_TYPES) {
        if (name == kind) return *type;
    }
    throw std::runtime_error("a type of kind " + kind);
}

Node type_to(const db::Type& t) {
    if (t.tag == 11) return object({{"kind", Node("list")}, {"of", type_to(*t.of)}});
    if (t.tag == 4) return object({{"kind", Node("decimal")}, {"precision", Node()}, {"scale", Node()}});
    if (t.tag == 12) return object({{"kind", Node("decimal")}, {"precision", num(t.precision)}, {"scale", num(t.scale)}});
    for (const auto& [name, type] : PLAIN_TYPES) {
        if (type->tag == t.tag) return object({{"kind", Node(name)}});
    }
    throw std::runtime_error("a type with tag " + std::to_string(t.tag));
}

// ------------------------------------------------------------- expressions

ast::ExprPtr expr_from(const Node& d) {
    const std::string& kind = d["kind"].text();
    if (kind == "value") return make({ast::Lit{value_from(d["value"])}});
    if (kind == "column") return make({ast::Column{opt_string_from(d["table"]), d["name"].text()}});
    if (kind == "excluded") return make({ast::Excluded{d["name"].text()}});
    if (kind == "old") return make({ast::Old{d["name"].text()}});
    if (kind == "depth") return make({ast::Depth{}});
    if (kind == "rank") return make({ast::Rank{}});
    if (kind == "not") return make({ast::Not{expr_from(d["expr"])}});
    if (kind == "and") return make({ast::And{exprs_from(d["parts"])}});
    if (kind == "or") return make({ast::Or{exprs_from(d["parts"])}});
    if (kind == "cmp") return make({ast::Cmp{named(db::COMPARISONS, d["op"].text()), expr_from(d["left"]), expr_from(d["right"])}});
    if (kind == "is_null") return make({ast::IsNull{expr_from(d["expr"]), d["negated"].boolean()}});
    if (kind == "in") return make({ast::In{expr_from(d["expr"]), expr_from(d["list"]), d["negated"].boolean()}});
    if (kind == "like") {
        return make({ast::Like{expr_from(d["expr"]), expr_from(d["pattern"]), d["case_insensitive"].boolean(), d["negated"].boolean()}});
    }
    if (kind == "arith") return make({ast::Arith{named(db::ARITHMETIC, d["op"].text()), expr_from(d["left"]), expr_from(d["right"])}});
    if (kind == "neg") return make({ast::Neg{expr_from(d["expr"])}});
    if (kind == "call") return make({ast::Call{named(db::FUNCTIONS, d["func"].text()), exprs_from(d["args"])}});
    if (kind == "case") {
        ast::Case c;
        for (const Node& b : d["branches"].items()) c.branches.emplace_back(expr_from(b["when"]), expr_from(b["then"]));
        c.otherwise = opt_expr_from(d["otherwise"]);
        return make({std::move(c)});
    }
    if (kind == "cast") return make({ast::Cast{expr_from(d["expr"]), type_from(d["to"]), d["lenient"].boolean()}});
    if (kind == "list") return make({ast::ListOf{exprs_from(d["items"])}});
    if (kind == "agg") {
        return make({ast::Agg{named(db::AGGREGATES, d["func"].text()), opt_expr_from(d["arg"]), opt_expr_from(d["filter"]), d["distinct"].boolean()}});
    }
    if (kind == "subquery") {
        return make({ast::Subquery{std::make_shared<const ast::QuerySpec>(query_from(d["query"])), named(db::SUBQUERIES, d["subquery"].text())}});
    }
    if (kind == "param") return make({ast::Param{static_cast<std::uint32_t>(d["n"].integer())}});
    throw std::runtime_error("an expression of kind " + kind);
}

Node expr_to(const ast::Expr& e) {
    return std::visit(
        [](const auto& n) -> Node {
            using T = std::decay_t<decltype(n)>;
            if constexpr (std::is_same_v<T, ast::Lit>) {
                return object({{"kind", Node("value")}, {"value", value_to(n.value)}});
            } else if constexpr (std::is_same_v<T, ast::Column>) {
                return object({{"kind", Node("column")}, {"table", opt_string(n.table)}, {"name", Node(n.name)}});
            } else if constexpr (std::is_same_v<T, ast::Excluded>) {
                return object({{"kind", Node("excluded")}, {"name", Node(n.name)}});
            } else if constexpr (std::is_same_v<T, ast::Old>) {
                return object({{"kind", Node("old")}, {"name", Node(n.name)}});
            } else if constexpr (std::is_same_v<T, ast::Depth>) {
                return object({{"kind", Node("depth")}});
            } else if constexpr (std::is_same_v<T, ast::Rank>) {
                return object({{"kind", Node("rank")}});
            } else if constexpr (std::is_same_v<T, ast::Not>) {
                return object({{"kind", Node("not")}, {"expr", expr_to(*n.expr)}});
            } else if constexpr (std::is_same_v<T, ast::And>) {
                return object({{"kind", Node("and")}, {"parts", exprs_to(n.parts)}});
            } else if constexpr (std::is_same_v<T, ast::Or>) {
                return object({{"kind", Node("or")}, {"parts", exprs_to(n.parts)}});
            } else if constexpr (std::is_same_v<T, ast::Cmp>) {
                return object({{"kind", Node("cmp")}, {"op", Node(name_of(db::COMPARISONS, n.op))}, {"left", expr_to(*n.left)}, {"right", expr_to(*n.right)}});
            } else if constexpr (std::is_same_v<T, ast::IsNull>) {
                return object({{"kind", Node("is_null")}, {"expr", expr_to(*n.expr)}, {"negated", Node(n.negated)}});
            } else if constexpr (std::is_same_v<T, ast::In>) {
                return object({{"kind", Node("in")}, {"expr", expr_to(*n.expr)}, {"list", expr_to(*n.list)}, {"negated", Node(n.negated)}});
            } else if constexpr (std::is_same_v<T, ast::Like>) {
                return object({{"kind", Node("like")},
                               {"expr", expr_to(*n.expr)},
                               {"pattern", expr_to(*n.pattern)},
                               {"case_insensitive", Node(n.case_insensitive)},
                               {"negated", Node(n.negated)}});
            } else if constexpr (std::is_same_v<T, ast::Arith>) {
                return object({{"kind", Node("arith")}, {"op", Node(name_of(db::ARITHMETIC, n.op))}, {"left", expr_to(*n.left)}, {"right", expr_to(*n.right)}});
            } else if constexpr (std::is_same_v<T, ast::Neg>) {
                return object({{"kind", Node("neg")}, {"expr", expr_to(*n.expr)}});
            } else if constexpr (std::is_same_v<T, ast::Call>) {
                return object({{"kind", Node("call")}, {"func", Node(name_of(db::FUNCTIONS, n.func))}, {"args", exprs_to(n.args)}});
            } else if constexpr (std::is_same_v<T, ast::Case>) {
                Node branches = Node::array();
                for (const auto& [when, then] : n.branches) branches.push(object({{"when", expr_to(*when)}, {"then", expr_to(*then)}}));
                return object({{"kind", Node("case")}, {"branches", branches}, {"otherwise", opt_expr_to(n.otherwise)}});
            } else if constexpr (std::is_same_v<T, ast::Cast>) {
                return object({{"kind", Node("cast")}, {"expr", expr_to(*n.expr)}, {"to", type_to(n.to)}, {"lenient", Node(n.lenient)}});
            } else if constexpr (std::is_same_v<T, ast::ListOf>) {
                return object({{"kind", Node("list")}, {"items", exprs_to(n.items)}});
            } else if constexpr (std::is_same_v<T, ast::Agg>) {
                return object({{"kind", Node("agg")},
                               {"func", Node(name_of(db::AGGREGATES, n.func))},
                               {"arg", opt_expr_to(n.arg)},
                               {"filter", opt_expr_to(n.filter)},
                               {"distinct", Node(n.distinct)}});
            } else if constexpr (std::is_same_v<T, ast::Param>) {
                return object({{"kind", Node("param")}, {"n", num(n.n)}});
            } else {
                static_assert(std::is_same_v<T, ast::Subquery>);
                return object({{"kind", Node("subquery")}, {"subquery", Node(name_of(db::SUBQUERIES, n.kind))}, {"query", query_to(*n.query)}});
            }
        },
        e.node);
}

// ----------------------------------------------------------------- queries

ast::QuerySpec query_from(const Node& d) {
    ast::QuerySpec q;
    q.table = d["table"].text();
    q.alias = opt_string_from(d["alias"]);
    q.access = access_from(d["access"]);
    for (const Node& j : d["joins"].items()) {
        q.joins.push_back(ast::JoinSpec{named(JOINS, j["kind"].text()), std::make_shared<const ast::QuerySpec>(query_from(j["query"]))});
    }
    if (!d["unnest"].is_null()) q.unnest = select_from(d["unnest"]);
    q.filter = opt_expr_from(d["filter"]);
    q.group_by = exprs_from(d["group_by"]);
    q.having = opt_expr_from(d["having"]);
    for (const Node& o : d["order_by"].items()) {
        ast::OrderSpec order{expr_from(o["expr"]), o["desc"].boolean(), std::nullopt};
        if (!o["nulls_last"].is_null()) order.nulls_last = o["nulls_last"].boolean();
        q.order_by.push_back(std::move(order));
    }
    q.offset = d["offset"].integer();
    if (!d["limit"].is_null()) q.limit = d["limit"].integer();
    q.select = selects_from(d["select"]);
    q.distinct = d["distinct"].boolean();
    q.with_total = d["with_total"].boolean();
    return q;
}

Node query_to(const ast::QuerySpec& q) {
    Node joins = Node::array();
    for (const ast::JoinSpec& j : q.joins) joins.push(object({{"kind", Node(name_of(JOINS, j.kind))}, {"query", query_to(*j.query)}}));
    Node order = Node::array();
    for (const ast::OrderSpec& o : q.order_by) {
        order.push(object({{"expr", expr_to(*o.expr)}, {"desc", Node(o.desc)}, {"nulls_last", o.nulls_last ? Node(*o.nulls_last) : Node()}}));
    }
    Node select = Node::array();
    for (const ast::Select& s : q.select) select.push(select_to(s));
    return object({{"table", Node(q.table)},
                   {"alias", opt_string(q.alias)},
                   {"access", access_to(q.access)},
                   {"joins", joins},
                   {"unnest", q.unnest ? select_to(*q.unnest) : Node()},
                   {"filter", opt_expr_to(q.filter)},
                   {"group_by", exprs_to(q.group_by)},
                   {"having", opt_expr_to(q.having)},
                   {"order_by", order},
                   {"offset", Node(std::to_string(q.offset))},
                   {"limit", q.limit ? Node(std::to_string(*q.limit)) : Node()},
                   {"select", select},
                   {"distinct", Node(q.distinct)},
                   {"with_total", Node(q.with_total)}});
}

ast::InsertSpec insert_from(const Node& d) {
    ast::InsertSpec i;
    i.table = d["table"].text();
    i.columns = strings_from(d["columns"]);
    const Node& source = d["source"];
    if (source["kind"].text() == "values") {
        for (const Node& row : source["rows"].items()) i.rows.push_back(exprs_from(row));
    } else {
        i.query = std::make_shared<const ast::QuerySpec>(query_from(source["query"]));
    }
    const Node& conflict = d["on_conflict"];
    i.on_conflict.kind = named(CONFLICTS, conflict["kind"].text());
    if (conflict.has("target")) i.on_conflict.target = opt_string_from(conflict["target"]);
    if (conflict.has("set")) i.on_conflict.set = assigns_from(conflict["set"]);
    if (conflict.has("filter")) i.on_conflict.filter = opt_expr_from(conflict["filter"]);
    i.returning = selects_from(d["returning"]);
    return i;
}

ast::UpdateSpec update_from(const Node& d) {
    return ast::UpdateSpec{query_from(d["rows"]), assigns_from(d["set"]), selects_from(d["returning"])};
}

ast::DeleteSpec delete_from(const Node& d) {
    return ast::DeleteSpec{query_from(d["rows"]), selects_from(d["returning"])};
}

// ------------------------------------------------------------------ schema

ast::ColumnSpec column_from(const Node& d) {
    return ast::ColumnSpec{d["name"].text(),
                           type_from(d["type"]),
                           d["nullable"].boolean(),
                           opt_expr_from(d["default"]),
                           d["auto_increment"].boolean(),
                           static_cast<std::uint32_t>(d["keep_start"].unsigned_integer())};
}

namespace {
Node column_to(const ast::ColumnSpec& c) {
    return object({{"name", Node(c.name)},
                   {"type", type_to(c.type)},
                   {"nullable", Node(c.nullable)},
                   {"default", opt_expr_to(c.default_value)},
                   {"auto_increment", Node(c.auto_increment)},
                   {"keep_start", num(c.keep_start)}});
}

Node index_to(const ast::IndexSpec& i) {
    Node kind = object({{"kind", Node("ordered")}});
    if (i.text_config) {
        Node fields = Node::array();
        for (const ast::TextField& f : i.text_fields) fields.push(object({{"expr", expr_to(*f.expr)}, {"weight_bits", Node(float_to(f.weight))}}));
        kind = object({{"kind", Node("full_text")}, {"config", Node(name_of(TEXT_CONFIGS, *i.text_config))}, {"fields", fields}});
    }
    if (i.summary) {
        Node totals = Node::array();
        for (const ast::Total& t : i.summary->totals) totals.push(object({{"name", Node(t.name)}, {"expr", expr_to(*t.expr)}}));
        kind = object({{"kind", Node("summary")}, {"names", strings_to(i.summary->names)}, {"totals", totals}});
    }
    Node keys = Node::array();
    for (const ast::IndexKey& k : i.keys) keys.push(object({{"expr", expr_to(*k.expr)}, {"desc", Node(k.desc)}, {"each", Node(k.each)}}));
    return object({{"name", Node(i.name)}, {"keys", keys}, {"unique", Node(i.unique)}, {"filter", opt_expr_to(i.filter)}, {"index", kind}});
}
}  // namespace

ast::IndexSpec index_from(const Node& d) {
    ast::IndexSpec i;
    i.name = d["name"].text();
    for (const Node& k : d["keys"].items()) i.keys.push_back(ast::IndexKey{expr_from(k["expr"]), k["desc"].boolean(), k["each"].boolean()});
    i.unique = d["unique"].boolean();
    i.filter = opt_expr_from(d["filter"]);
    const Node& kind = d["index"];
    if (kind["kind"].text() == "full_text") {
        i.text_config = named(TEXT_CONFIGS, kind["config"].text());
        for (const Node& f : kind["fields"].items()) i.text_fields.push_back(ast::TextField{expr_from(f["expr"]), float_from(f["weight_bits"].text())});
    } else if (kind["kind"].text() == "summary") {
        ast::Summary summary{strings_from(kind["names"]), {}};
        for (const Node& t : kind["totals"].items()) summary.totals.push_back(ast::Total{t["name"].text(), expr_from(t["expr"])});
        i.summary = std::move(summary);
    } else if (kind["kind"].text() != "ordered") {
        throw std::runtime_error("unknown index kind " + kind["kind"].text());
    }
    return i;
}

ast::TableSpec table_from(const Node& d) {
    ast::TableSpec t;
    t.name = d["name"].text();
    for (const Node& c : d["columns"].items()) t.columns.push_back(column_from(c));
    t.primary_key = strings_from(d["primary_key"]);
    for (const Node& i : d["indexes"].items()) t.indexes.push_back(index_from(i));
    for (const Node& fk : d["foreign_keys"].items()) {
        t.foreign_keys.push_back(ast::ForeignKey{fk["name"].text(), strings_from(fk["columns"]), fk["ref_table"].text(), strings_from(fk["ref_columns"]),
                                                 named(ON_DELETE, fk["on_delete"].text())});
    }
    for (const Node& c : d["checks"].items()) t.checks.push_back(ast::Check{c["name"].text(), expr_from(c["expr"])});
    t.is_volatile = d["volatile"].boolean();
    return t;
}

Node table_to(const ast::TableSpec& t) {
    Node columns = Node::array();
    for (const ast::ColumnSpec& c : t.columns) columns.push(column_to(c));
    Node indexes = Node::array();
    for (const ast::IndexSpec& i : t.indexes) indexes.push(index_to(i));
    Node fks = Node::array();
    for (const ast::ForeignKey& fk : t.foreign_keys) {
        fks.push(object({{"name", Node(fk.name)},
                         {"columns", strings_to(fk.columns)},
                         {"ref_table", Node(fk.ref_table)},
                         {"ref_columns", strings_to(fk.ref_columns)},
                         {"on_delete", Node(name_of(ON_DELETE, fk.on_delete))}}));
    }
    Node checks = Node::array();
    for (const ast::Check& c : t.checks) checks.push(object({{"name", Node(c.name)}, {"expr", expr_to(*c.expr)}}));
    return object({{"name", Node(t.name)},
                   {"columns", columns},
                   {"primary_key", strings_to(t.primary_key)},
                   {"indexes", indexes},
                   {"foreign_keys", fks},
                   {"checks", checks},
                   {"volatile", Node(t.is_volatile)}});
}

// ---------------------------------------------------------------- messages

namespace {

db::codec::request::Ddl ddl_from(const Node& d) {
    namespace rq = db::codec::request;
    const std::string& kind = d["kind"].text();
    if (kind == "create_table") return rq::Ddl{rq::CreateTable{table_from(d["def"]), d["if_not_exists"].boolean()}};
    if (kind == "drop_table") return rq::Ddl{rq::DropTable{d["name"].text(), d["if_exists"].boolean()}};
    if (kind == "add_column") return rq::Ddl{rq::AddColumn{d["table"].text(), column_from(d["column"]), d["if_not_exists"].boolean()}};
    if (kind == "drop_column") return rq::Ddl{rq::DropColumn{d["table"].text(), d["column"].text(), d["if_exists"].boolean()}};
    if (kind == "create_index") return rq::Ddl{rq::CreateIndex{d["table"].text(), index_from(d["index"]), d["if_not_exists"].boolean()}};
    if (kind == "drop_index") return rq::Ddl{rq::DropIndex{d["table"].text(), d["index"].text(), d["if_exists"].boolean()}};
    throw std::runtime_error("a schema change of kind " + kind);
}

db::codec::request::Admin admin_from(const Node& d) {
    namespace rq = db::codec::request;
    const std::string& kind = d["kind"].text();
    if (kind == "create_database") return rq::Admin{rq::CreateDatabase{d["name"].text(), d["password"].text(), d["if_not_exists"].boolean()}};
    if (kind == "drop_database") return rq::Admin{rq::DropDatabase{d["name"].text(), d["if_exists"].boolean()}};
    if (kind == "set_password") return rq::Admin{rq::SetPassword{d["name"].text(), d["password"].text()}};
    if (kind == "dump") return rq::Admin{rq::Dump{strings_from(d["databases"])}};
    if (kind == "restore_begin") return rq::Admin{rq::RestoreBegin{d["replace"].boolean()}};
    if (kind == "restore_chunk") return rq::Admin{rq::RestoreChunk{tjson::unhex(d["hex"].text())}};
    if (kind == "list_databases") return rq::Admin{rq::ListDatabases{}};
    if (kind == "checkpoint") return rq::Admin{rq::Checkpoint{}};
    if (kind == "check") return rq::Admin{rq::Check{}};
    if (kind == "stats") return rq::Admin{rq::Stats{}};
    if (kind == "restore_end") return rq::Admin{rq::RestoreEnd{}};
    throw std::runtime_error("an administrative request of kind " + kind);
}

}  // namespace

db::codec::Request request_from(const Node& d) {
    namespace rq = db::codec::request;
    const std::string& kind = d["kind"].text();
    if (kind == "hello") {
        return rq::Hello{static_cast<std::uint32_t>(d["version"].integer()), d["database"].text(), d["password"].text(), d["client"].text()};
    }
    if (kind == "ping") return rq::Ping{};
    if (kind == "begin") return rq::Begin{named(TXNS, d["txn"].text()), d["lock_wait_ms"].integer()};
    if (kind == "commit") return rq::Commit{};
    if (kind == "rollback") return rq::Rollback{};
    if (kind == "savepoint") return rq::Savepoint{d["name"].text()};
    if (kind == "rollback_to") return rq::RollbackTo{d["name"].text()};
    if (kind == "release") return rq::Release{d["name"].text()};
    if (kind == "query") return rq::Query{query_from(d["query"])};
    if (kind == "insert") return rq::Insert{insert_from(d["insert"])};
    if (kind == "update") return rq::Update{update_from(d["update"])};
    if (kind == "delete") return rq::Delete{delete_from(d["delete"])};
    if (kind == "describe") return rq::Describe{};
    if (kind == "lock") return rq::Lock{d["name"].text(), d["wait_ms"].integer()};
    if (kind == "unlock") return rq::Unlock{d["name"].text()};
    if (kind == "now") return rq::Now{};
    if (kind == "ddl") return ddl_from(d["ddl"]);
    if (kind == "admin") return admin_from(d["admin"]);
    if (kind == "batch") {
        rq::Batch batch;
        for (const Node& item : d["items"].items()) {
            std::optional<std::uint64_t> expect;
            if (!item["expect"].is_null()) expect = item["expect"].unsigned_integer();
            batch.items.push_back({db::codec::boxed(request_from(item["statement"])), expect});
        }
        return batch;
    }
    if (kind == "moment") return rq::Shard{rq::Shard::Moment{db::codec::boxed(request_from(d["request"]))}};
    throw std::runtime_error("a request of kind " + kind);
}

Node response_to(const db::codec::Response& r, const std::map<long long, std::string>& error_names) {
    namespace rs = db::codec::response;
    return std::visit(
        [&](const auto& v) -> Node {
            using T = std::decay_t<decltype(v)>;
            if constexpr (std::is_same_v<T, rs::Ok>) {
                return object({{"kind", Node("ok")}});
            } else if constexpr (std::is_same_v<T, rs::Hello>) {
                return object({{"kind", Node("hello")}, {"version", num(v.version)}, {"server", Node(v.server)}});
            } else if constexpr (std::is_same_v<T, rs::Rows>) {
                Node rows = Node::array();
                for (const auto& row : v.rows.rows) {
                    Node values = Node::array();
                    for (const db::Value& value : row) values.push(value_to(value));
                    rows.push(values);
                }
                return object({{"kind", Node("rows")},
                               {"more", Node(v.more)},
                               {"columns", strings_to(v.rows.columns)},
                               {"affected", Node(std::to_string(v.rows.affected))},
                               {"total", v.rows.total ? Node(std::to_string(*v.rows.total)) : Node()},
                               {"rows", rows}});
            } else if constexpr (std::is_same_v<T, rs::Tables>) {
                Node tables = Node::array();
                for (const ast::TableSpec& t : v.tables) tables.push(table_to(t));
                return object({{"kind", Node("tables")}, {"tables", tables}});
            } else if constexpr (std::is_same_v<T, rs::Flag>) {
                return object({{"kind", Node("flag")}, {"value", Node(v.value)}});
            } else if constexpr (std::is_same_v<T, rs::Time>) {
                return object({{"kind", Node("time")}, {"micros", Node(std::to_string(v.micros))}});
            } else if constexpr (std::is_same_v<T, rs::Names>) {
                return object({{"kind", Node("names")}, {"names", strings_to(v.names)}});
            } else if constexpr (std::is_same_v<T, rs::Text>) {
                return object({{"kind", Node("text")}, {"text", Node(v.text)}});
            } else if constexpr (std::is_same_v<T, rs::Chunk>) {
                return object({{"kind", Node("chunk")}, {"hex", Node(tjson::hex(v.chunk))}});
            } else {
                static_assert(std::is_same_v<T, rs::Error>);
                return error_to(v.error, error_names);
            }
        },
        r);
}

}  // namespace describe
