// Which shard of a sharded database a statement is for, and the
// connections to the shards: see shards.hpp.

#include "shards.hpp"

#include <algorithm>
#include <charconv>
#include <exception>
#include <functional>
#include <system_error>

#include "pool.hpp"

namespace hoie::database::detail {

namespace rq = codec::request;
namespace rs = codec::response;

namespace {

std::uint32_t low(std::uint8_t bits) noexcept {
    return bits >= 32 ? UINT32_MAX : (std::uint32_t{1} << bits) - 1;
}

DbError bad() {
    return DbError(ErrorCode::InvalidRequest, "the shard map is not one this client can read");
}

/// A whole number written out in decimal, and nothing else.
template <class N>
bool number(std::string_view text, N& out) {
    const char* end = text.data() + text.size();
    const std::from_chars_result read = std::from_chars(text.data(), end, out);
    return read.ec == std::errc() && read.ptr == end;
}

/// A table's name, as the map writes it: its bytes in hexadecimal.
std::string unhex(std::string_view text) {
    if (text.size() % 2 != 0) {
        throw bad();
    }
    std::string out;
    for (std::size_t i = 0; i < text.size(); i += 2) {
        std::uint8_t byte = 0;
        const std::from_chars_result read = std::from_chars(text.data() + i, text.data() + i + 2, byte, 16);
        if (read.ec != std::errc() || read.ptr != text.data() + i + 2) {
            throw bad();
        }
        out.push_back(static_cast<char>(byte));
    }
    if (!is_utf8(out)) {
        throw bad();
    }
    return out;
}

/// The value an expression gives without a row: one written in the
/// statement, or the one given for a parameter.
const Value* known(const ast::ExprPtr& expr, const std::vector<Value>& params) noexcept {
    if (!expr) {
        return nullptr;
    }
    if (const auto* lit = std::get_if<ast::Lit>(&expr->node)) {
        return &lit->value;
    }
    if (const auto* param = std::get_if<ast::Param>(&expr->node)) {
        return param->n < params.size() ? &params[param->n] : nullptr;
    }
    return nullptr;
}

/// The values the first of `exprs` give the columns of a shard key.
std::optional<std::vector<Value>> given(const Split& split, const std::vector<ast::ExprPtr>& exprs, const std::vector<Value>& params) {
    if (exprs.size() < split.key.size()) {
        return std::nullopt;
    }
    std::vector<Value> key;
    for (std::size_t i = 0; i < split.key.size(); ++i) {
        const Value* value = known(exprs[i], params);
        if (value == nullptr || !stored(split.key[i].second, *value)) {
            return std::nullopt;
        }
        key.push_back(*value);
    }
    return key;
}

/// The values of one end of a range: none for an end that is unbounded.
const std::vector<ast::ExprPtr>* ends(const ast::BoundSpec& bound) noexcept {
    return bound.kind == ast::BoundSpec::Kind::Unbounded ? nullptr : &bound.values;
}

/// The ranges a query reads by, if they are of its primary key or of an
/// index that begins with the shard key.
const std::vector<ast::KeyRangeSpec>* ranges_of(const Split& split, const ast::Access& access) noexcept {
    if (const auto* primary = std::get_if<ast::Primary>(&access)) {
        return &primary->ranges;
    }
    if (const auto* index = std::get_if<ast::Index>(&access)) {
        if (std::find(split.leading.begin(), split.leading.end(), index->index) != split.leading.end()) {
            return &index->ranges;
        }
    }
    return nullptr;
}

/// The query that names the rows of a statement, for a query, an update
/// or a delete.
const ast::QuerySpec* own_of(const codec::Request& statement) noexcept {
    if (const auto* q = std::get_if<rq::Query>(&statement)) return &q->query;
    if (const auto* u = std::get_if<rq::Update>(&statement)) return &u->update.rows;
    if (const auto* d = std::get_if<rq::Delete>(&statement)) return &d->del.rows;
    return nullptr;
}

using Visit = std::function<void(const ast::QuerySpec&)>;

void inside(const ast::QuerySpec& q, const Visit& f);
void in_expr(const ast::ExprPtr& expr, const Visit& f);

/// The queries in one node of an expression, and those inside them.
struct InNode {
    const Visit& f;
    void operator()(const ast::Subquery& s) const {
        if (s.query) {
            f(*s.query);
            inside(*s.query, f);
        }
    }
    void operator()(const ast::Not& e) const { in_expr(e.expr, f); }
    void operator()(const ast::IsNull& e) const { in_expr(e.expr, f); }
    void operator()(const ast::Neg& e) const { in_expr(e.expr, f); }
    void operator()(const ast::Cast& e) const { in_expr(e.expr, f); }
    void operator()(const ast::And& e) const { each(e.parts); }
    void operator()(const ast::Or& e) const { each(e.parts); }
    void operator()(const ast::ListOf& e) const { each(e.items); }
    void operator()(const ast::Call& e) const { each(e.args); }
    void operator()(const ast::Cmp& e) const { each({e.left, e.right}); }
    void operator()(const ast::Arith& e) const { each({e.left, e.right}); }
    void operator()(const ast::In& e) const { each({e.expr, e.list}); }
    void operator()(const ast::Like& e) const { each({e.expr, e.pattern}); }
    void operator()(const ast::Case& e) const {
        for (const auto& branch : e.branches) each({branch.first, branch.second});
        in_expr(e.otherwise, f);
    }
    void operator()(const ast::Agg& e) const { each({e.arg, e.filter}); }
    /// A value, a column, a parameter: no query in it.
    template <class Leaf>
    void operator()(const Leaf&) const {}

    void each(const std::vector<ast::ExprPtr>& parts) const {
        for (const ast::ExprPtr& part : parts) in_expr(part, f);
    }
};

/// The queries in an expression, and those inside them.
void in_expr(const ast::ExprPtr& expr, const Visit& f) {
    if (expr) std::visit(InNode{f}, expr->node);
}

void selects(const std::vector<ast::Select>& selected, const Visit& f) {
    for (const ast::Select& select : selected) in_expr(select.expr, f);
}

/// The queries inside a query: see `inner_queries`.
void inside(const ast::QuerySpec& q, const Visit& f) {
    const auto bounds = [&](const std::vector<ast::KeyRangeSpec>& ranges) {
        for (const ast::KeyRangeSpec& range : ranges) {
            for (const ast::BoundSpec* bound : {&range.lower, &range.upper}) {
                if (const std::vector<ast::ExprPtr>* values = ends(*bound)) {
                    for (const ast::ExprPtr& e : *values) in_expr(e, f);
                }
            }
        }
    };
    if (const auto* primary = std::get_if<ast::Primary>(&q.access)) {
        bounds(primary->ranges);
    } else if (const auto* index = std::get_if<ast::Index>(&q.access)) {
        bounds(index->ranges);
    } else if (const auto* walk = std::get_if<ast::Walk>(&q.access)) {
        for (const std::vector<ast::ExprPtr>& start : walk->start) {
            for (const ast::ExprPtr& e : start) in_expr(e, f);
        }
        in_expr(walk->prune, f);
        in_expr(walk->stop, f);
    } else if (const auto* search = std::get_if<ast::Search>(&q.access)) {
        for (const ast::ExprPtr& e : search->prefix) in_expr(e, f);
        in_expr(search->query, f);
    }
    for (const ast::JoinSpec& join : q.joins) {
        if (join.query) {
            f(*join.query);
            inside(*join.query, f);
        }
    }
    if (q.unnest) in_expr(q.unnest->expr, f);
    in_expr(q.filter, f);
    for (const ast::ExprPtr& e : q.group_by) in_expr(e, f);
    in_expr(q.having, f);
    for (const ast::OrderSpec& order : q.order_by) in_expr(order.expr, f);
    selects(q.select, f);
}

/// Calls `f` with every query inside a statement beside the one that
/// names its rows: those it joins, and those in its expressions, at any
/// depth.
void inner_queries(const codec::Request& statement, const Visit& f) {
    if (const auto* q = std::get_if<rq::Query>(&statement)) {
        inside(q->query, f);
    } else if (const auto* u = std::get_if<rq::Update>(&statement)) {
        inside(u->update.rows, f);
        for (const ast::Assign& assign : u->update.set) in_expr(assign.value, f);
        selects(u->update.returning, f);
    } else if (const auto* d = std::get_if<rq::Delete>(&statement)) {
        inside(d->del.rows, f);
        selects(d->del.returning, f);
    } else if (const auto* i = std::get_if<rq::Insert>(&statement)) {
        const ast::InsertSpec& insert = i->insert;
        if (insert.query) {
            f(*insert.query);
            inside(*insert.query, f);
        } else {
            for (const std::vector<ast::ExprPtr>& row : insert.rows) {
                for (const ast::ExprPtr& e : row) in_expr(e, f);
            }
        }
        if (insert.on_conflict.kind == ast::OnConflictSpec::Kind::DoUpdate) {
            for (const ast::Assign& assign : insert.on_conflict.set) in_expr(assign.value, f);
            in_expr(insert.on_conflict.filter, f);
        }
        selects(insert.returning, f);
    }
}

}  // namespace

std::uint32_t shard_hash(const std::vector<Value>& key) {
    codec::Writer w;
    for (const Value& value : key) codec::put_value(w, value);
    std::uint32_t h = 0x811c9dc5u;
    for (const std::uint8_t byte : w.buf) h = (h ^ byte) * 0x01000193u;
    h ^= h >> 16;
    h *= 0x85ebca6bu;
    h ^= h >> 13;
    h *= 0xc2b2ae35u;
    return h ^ (h >> 16);
}

bool holds(std::uint32_t number, std::uint8_t bits, std::uint32_t hash) noexcept {
    return (hash & low(bits)) == (number & low(bits));
}

std::optional<std::uint32_t> shard_of(const std::vector<std::uint8_t>& bits, std::uint32_t hash) noexcept {
    for (std::uint32_t n = 0; n < bits.size(); ++n) {
        if (holds(n, bits[n], hash)) {
            return n;
        }
    }
    return std::nullopt;
}

bool stored(const Type& type, const Value& value) noexcept {
    switch (value.kind()) {
        case Value::Kind::Bool:
            return type == Type::Bool;
        case Value::Kind::Int:
            return type == Type::Int;
        case Value::Kind::Text:
            return type == Type::Text;
        case Value::Kind::Bytes:
            return type == Type::Bytes;
        case Value::Kind::Uuid:
            return type == Type::Uuid;
        case Value::Kind::Timestamp:
            return type == Type::Timestamp;
        case Value::Kind::Date:
            return type == Type::Date;
        default:
            return false;
    }
}

bool unnamed(const ast::Access& access) noexcept {
    const auto* primary = std::get_if<ast::Primary>(&access);
    return primary != nullptr && !primary->reverse && primary->ranges.size() == 1 && primary->ranges[0].lower.kind == ast::BoundSpec::Kind::Unbounded &&
           primary->ranges[0].upper.kind == ast::BoundSpec::Kind::Unbounded;
}

std::optional<std::vector<Value>> keyed_by_filter(const ast::QuerySpec& q, const std::vector<std::pair<std::string, Type>>& key,
                                                  const std::function<const Type*(const std::string&)>& type_of, const std::vector<Value>& params) {
    if (key.empty() || !unnamed(q.access) || !q.joins.empty() || q.unnest || !q.filter) {
        return std::nullopt;
    }
    std::vector<const ast::Expr*> conditions;
    std::vector<const ast::Expr*> all = {q.filter.get()};
    while (!all.empty()) {
        const ast::Expr* expr = all.back();
        all.pop_back();
        if (const auto* both = std::get_if<ast::And>(&expr->node)) {
            for (const ast::ExprPtr& part : both->parts) {
                if (!part) return std::nullopt;
                all.push_back(part.get());
            }
        } else {
            conditions.push_back(expr);
        }
    }
    // Each condition, as the column it compares, how, and with what: a
    // column of this table only, not one of a query it is inside.
    const auto own = [&](const ast::ExprPtr& expr) -> const std::string* {
        const auto* column = expr ? std::get_if<ast::Column>(&expr->node) : nullptr;
        if (column == nullptr || (column->table && *column->table != q.table && column->table != q.alias)) return nullptr;
        return &column->name;
    };
    struct Compared {
        std::optional<CmpOp> op;
        const std::string* column = nullptr;
        Value value;
    };
    std::vector<Compared> compared;
    for (const ast::Expr* condition : conditions) {
        Compared c;
        if (const auto* cmp = std::get_if<ast::Cmp>(&condition->node)) {
            const std::string* left = own(cmp->left);
            const std::string* right = own(cmp->right);
            const Value* value = nullptr;
            if (left != nullptr && right == nullptr) {
                value = known(cmp->right, params);
            } else if (left == nullptr && right != nullptr) {
                value = known(cmp->left, params);
            }
            if (value == nullptr) return std::nullopt;
            c = Compared{cmp->op, left != nullptr ? left : right, *value};
        } else if (const auto* is_null = std::get_if<ast::IsNull>(&condition->node)) {
            const std::string* column = own(is_null->expr);
            if (column == nullptr) return std::nullopt;
            c = Compared{std::nullopt, column, Value()};
        } else {
            return std::nullopt;
        }
        const Type* type = type_of(*c.column);
        if (type == nullptr) return std::nullopt;
        if (!c.value.is_null() && !stored(*type, c.value) && !(*type == Type::Float && c.value.kind() == Value::Kind::Float)) return std::nullopt;
        compared.push_back(std::move(c));
    }
    std::vector<Value> values;
    for (const auto& part : key) {
        const auto found = std::find_if(compared.begin(), compared.end(), [&](const Compared& c) {
            return (c.op == CmpOp::Eq || c.op == CmpOp::IsNotDistinctFrom) && *c.column == part.first;
        });
        if (found == compared.end() || !stored(part.second, found->value)) return std::nullopt;
        values.push_back(found->value);
    }
    return values;
}

// -------------------------------------------------------------------- route

Route Route::with(const Route& other) const {
    if (kind == Kind::Any) return other;
    if (other.kind == Kind::Any) return *this;
    if (kind == Kind::Every || other.kind == Kind::Every) return every();
    std::set<std::uint32_t> both = shards;
    both.insert(other.shards.begin(), other.shards.end());
    return on(std::move(both));
}

std::optional<std::uint32_t> Route::one() const {
    if (kind == Kind::Shards && shards.size() == 1) return *shards.begin();
    return std::nullopt;
}

// ---------------------------------------------------------------------- map

ShardMap ShardMap::parse(std::string_view text, const std::vector<ast::TableSpec>& tables) {
    ShardMap map;
    std::size_t at = 0;
    while (at < text.size()) {
        // A line feed ends each line, and none follows the last.
        std::size_t end = text.find('\n', at);
        if (end == std::string_view::npos) end = text.size();
        std::string_view line = text.substr(at, end - at);
        at = end + 1;
        if (!line.empty() && line.back() == '\r') line.remove_suffix(1);
        const std::size_t space = line.find(' ');
        if (space == std::string_view::npos) {
            throw bad();
        }
        const std::string_view word = line.substr(0, space);
        const std::string_view rest = line.substr(space + 1);
        if (word == "map") {
            if (!number(rest, map.version)) throw bad();
        } else if (word == "shards") {
            map.bits.clear();
            for (std::size_t from = 0;;) {
                const std::size_t comma = rest.find(',', from);
                std::uint8_t bits = 0;
                if (!number(rest.substr(from, comma == std::string_view::npos ? std::string_view::npos : comma - from), bits)) throw bad();
                map.bits.push_back(bits);
                if (comma == std::string_view::npos) break;
                from = comma + 1;
            }
        } else if (word == "table") {
            const std::size_t gap = rest.find(' ');
            std::uint64_t key = 0;
            if (gap == std::string_view::npos || !number(rest.substr(0, gap), key)) throw bad();
            const std::string name = unhex(rest.substr(gap + 1));
            // A table the definitions do not hold was dropped, or made,
            // between the two answers: it is found when the map is read
            // again.
            const auto def = std::find_if(tables.begin(), tables.end(), [&](const ast::TableSpec& table) { return table.name == name; });
            if (def == tables.end()) continue;
            const std::size_t taken = static_cast<std::size_t>(std::min<std::uint64_t>(key, def->primary_key.size()));
            const std::vector<std::string> columns(def->primary_key.begin(), def->primary_key.begin() + static_cast<std::ptrdiff_t>(taken));
            Split split;
            for (const std::string& column : columns) {
                const ast::ColumnSpec* spec = def->column(column);
                if (spec == nullptr) throw bad();
                split.key.emplace_back(column, spec->type);
            }
            for (const ast::IndexSpec& index : def->indexes) {
                if (index.summary || index.text_config || index.keys.size() < key) continue;
                bool begins = true;
                for (std::size_t i = 0; i < std::min(index.keys.size(), columns.size()); ++i) {
                    const ast::IndexKey& k = index.keys[i];
                    const auto* column = k.expr ? std::get_if<ast::Column>(&k.expr->node) : nullptr;
                    begins = begins && !k.each && column != nullptr && !column->table && column->name == columns[i];
                }
                if (begins) split.leading.push_back(index.name);
            }
            for (const ast::ColumnSpec& column : def->columns) split.columns.emplace_back(column.name, column.type);
            map.tables.insert_or_assign(name, std::move(split));
        }
        // Any other word is what a later version says, and this one does
        // not need.
    }
    if (map.bits.empty()) {
        throw bad();
    }
    return map;
}

std::optional<std::uint32_t> ShardMap::shard_of(const std::vector<Value>& key) const {
    std::uint32_t hash = 0;
    try {
        hash = shard_hash(key);
    } catch (const std::exception&) {
        // A value that cannot be written (text that is not UTF-8): the
        // database itself refuses the statement.
        return std::nullopt;
    }
    return detail::shard_of(bits, hash);
}

std::optional<std::uint32_t> ShardMap::fixed(const Split& split, const ast::KeyRangeSpec& range, const std::vector<Value>& params) const {
    const std::vector<ast::ExprPtr>* lower = ends(range.lower);
    const std::vector<ast::ExprPtr>* upper = ends(range.upper);
    if (lower == nullptr || upper == nullptr) return std::nullopt;
    std::optional<std::vector<Value>> key = given(split, *lower, params);
    if (!key || given(split, *upper, params) != key) return std::nullopt;
    return shard_of(*key);
}

Route ShardMap::of_query(const ast::QuerySpec& q, const std::vector<Value>& params) const {
    if (q.table.empty()) return Route::any();
    const auto split = tables.find(q.table);
    if (split == tables.end()) return Route::every();
    if (split->second.key.empty()) return Route::any();
    if (unnamed(q.access)) {
        const std::vector<std::pair<std::string, Type>>& columns = split->second.columns;
        const auto type_of = [&](const std::string& name) -> const Type* {
            const auto column = std::find_if(columns.begin(), columns.end(), [&](const auto& c) { return c.first == name; });
            return column == columns.end() ? nullptr : &column->second;
        };
        std::optional<std::vector<Value>> key = keyed_by_filter(q, split->second.key, type_of, params);
        std::optional<std::uint32_t> shard = key ? shard_of(*key) : std::nullopt;
        return shard ? Route::on({*shard}) : Route::every();
    }
    const std::vector<ast::KeyRangeSpec>* ranges = ranges_of(split->second, q.access);
    if (ranges == nullptr) return Route::every();
    std::set<std::uint32_t> shards;
    for (const ast::KeyRangeSpec& range : *ranges) {
        std::optional<std::uint32_t> shard = fixed(split->second, range, params);
        if (!shard) return Route::every();
        shards.insert(*shard);
    }
    return shards.empty() ? Route::every() : Route::on(std::move(shards));
}

Route ShardMap::route(const codec::Request& statement, const std::vector<Value>& params) const {
    if (const auto* prepared = std::get_if<rq::Prepared>(&statement)) {
        return prepared->statement ? route(prepared->statement->request, prepared->params) : Route::every();
    }
    if (const auto* batch = std::get_if<rq::Batch>(&statement)) {
        Route all = Route::any();
        for (const rq::BatchItem& item : batch->items) all = all.with(item.statement ? route(item.statement->request, {}) : Route::every());
        return all;
    }
    if (const auto* q = std::get_if<rq::Query>(&statement)) return with_inner(of_query(q->query, params), statement, params);
    if (const auto* u = std::get_if<rq::Update>(&statement)) return with_inner(written(u->update.rows, params), statement, params);
    if (const auto* d = std::get_if<rq::Delete>(&statement)) return with_inner(written(d->del.rows, params), statement, params);
    if (const auto* i = std::get_if<rq::Insert>(&statement)) return with_inner(inserted(i->insert, params), statement, params);
    if (std::holds_alternative<rq::Describe>(statement) || std::holds_alternative<rq::Now>(statement) || std::holds_alternative<rq::Ping>(statement)) {
        return Route::any();
    }
    return Route::every();
}

Route ShardMap::written(const ast::QuerySpec& rows, const std::vector<Value>& params) const {
    // A reference table is written on every shard.
    Route route = of_query(rows, params);
    return route.kind == Route::Kind::Any ? Route::every() : route;
}

Route ShardMap::inserted(const ast::InsertSpec& insert, const std::vector<Value>& params) const {
    std::optional<std::vector<std::uint32_t>> shards = rows_of(insert, params);
    if (!shards || shards->empty()) return Route::every();
    return Route::on(std::set<std::uint32_t>(shards->begin(), shards->end()));
}

std::optional<std::vector<std::uint32_t>> ShardMap::rows_of(const ast::InsertSpec& insert, const std::vector<Value>& params) const {
    const auto split = tables.find(insert.table);
    if (split == tables.end() || split->second.key.empty() || insert.query) return std::nullopt;
    const std::vector<std::pair<std::string, Type>>& key = split->second.key;
    std::vector<std::size_t> places;
    for (const auto& column : key) {
        const auto at = std::find(insert.columns.begin(), insert.columns.end(), column.first);
        if (at == insert.columns.end()) return std::nullopt;
        places.push_back(static_cast<std::size_t>(at - insert.columns.begin()));
    }
    std::vector<std::uint32_t> shards;
    for (const std::vector<ast::ExprPtr>& row : insert.rows) {
        std::vector<Value> values;
        for (std::size_t i = 0; i < places.size(); ++i) {
            const Value* value = places[i] < row.size() ? known(row[places[i]], params) : nullptr;
            if (value == nullptr || !stored(key[i].second, *value)) return std::nullopt;
            values.push_back(*value);
        }
        std::optional<std::uint32_t> shard = shard_of(values);
        if (!shard) return std::nullopt;
        shards.push_back(*shard);
    }
    return shards;
}

Route ShardMap::with_inner(Route route, const codec::Request& statement, const std::vector<Value>& params) const {
    const ast::QuerySpec* own = own_of(statement);
    std::vector<const ast::QuerySpec*> inner;
    inner_queries(statement, [&](const ast::QuerySpec& q) { inner.push_back(&q); });
    // Every other table the statement reads: a column of the statement's
    // own table is known for one only if none of these has a column of
    // its name.
    std::vector<std::string> others;
    for (const ast::QuerySpec* q : inner) others.push_back(q->table);
    Route all = std::move(route);
    for (const ast::QuerySpec* q : inner) {
        Route its = of_query(*q, params);
        if (its.kind == Route::Kind::Every && own != nullptr && follows(*q, *own, others)) its = Route::any();
        all = all.with(its);
    }
    return all;
}

bool ShardMap::follows(const ast::QuerySpec& inner, const ast::QuerySpec& own, const std::vector<std::string>& others) const {
    const auto theirs = tables.find(inner.table);
    const auto ours = tables.find(own.table);
    if (theirs == tables.end() || ours == tables.end()) return false;
    const std::vector<std::pair<std::string, Type>>& their_key = theirs->second.key;
    const std::vector<std::pair<std::string, Type>>& our_key = ours->second.key;
    if (their_key.empty() || their_key.size() != our_key.size()) return false;
    for (std::size_t i = 0; i < their_key.size(); ++i) {
        if (their_key[i].second != our_key[i].second) return false;
    }
    const std::vector<ast::KeyRangeSpec>* ranges = ranges_of(theirs->second, inner.access);
    if (ranges == nullptr) return false;
    // A column of the statement's own table, and of no other it reads: the
    // bounds of a query inside it are worked out for each of its rows,
    // before any row of the query's own is read.
    const auto of_own = [&](const ast::ExprPtr& expr, const std::string& column) {
        const auto* named = expr ? std::get_if<ast::Column>(&expr->node) : nullptr;
        if (named == nullptr || named->name != column) return false;
        if (named->table) return *named->table == own.alias.value_or(own.table);
        return std::none_of(others.begin(), others.end(), [&](const std::string& other) {
            if (other == inner.table) return false;
            const auto split = tables.find(other);
            return split == tables.end() ||
                   std::any_of(split->second.columns.begin(), split->second.columns.end(), [&](const auto& column) { return column.first == named->name; });
        });
    };
    const auto begins = [&](const std::vector<ast::ExprPtr>* exprs) {
        if (exprs == nullptr || exprs->size() < our_key.size()) return false;
        for (std::size_t i = 0; i < our_key.size(); ++i) {
            if (!of_own((*exprs)[i], our_key[i].first)) return false;
        }
        return true;
    };
    return !ranges->empty() &&
           std::all_of(ranges->begin(), ranges->end(), [&](const ast::KeyRangeSpec& range) { return begins(ends(range.lower)) && begins(ends(range.upper)); });
}

// ------------------------------------------------------------------- shards

namespace {

ShardMap read_map(Pool& whole) {
    Lease lease = whole.acquire();
    const codec::Response map = lease.conn().call(rq::Shard{rq::Shard::Map{}});
    const auto* text = std::get_if<rs::Text>(&map);
    if (text == nullptr) {
        throw DbError(ErrorCode::Internal, "the server gave no shard map");
    }
    const codec::Response described = lease.conn().call(rq::Describe{});
    const auto* tables = std::get_if<rs::Tables>(&described);
    if (tables == nullptr) {
        throw DbError(ErrorCode::Internal, "the server gave no tables with its shard map");
    }
    return ShardMap::parse(text->text, tables->tables);
}

}  // namespace

std::shared_ptr<Shards> Shards::read(Pool& whole) {
    return std::make_shared<Shards>(read_map(whole));
}

void Shards::read_again(Pool& whole) {
    auto map = std::make_shared<const ShardMap>(read_map(whole));
    std::lock_guard<std::mutex> hold(mutex_);
    map_ = std::move(map);
}

std::shared_ptr<const ShardMap> Shards::map() const {
    std::lock_guard<std::mutex> hold(mutex_);
    return map_;
}

std::optional<std::uint32_t> Shards::shard_for(const codec::Request& request) {
    const std::shared_ptr<const ShardMap> now = map();
    const Route route = now->route(request, {});
    if (route.kind == Route::Kind::Any) {
        return next_.fetch_add(1, std::memory_order_relaxed) % static_cast<std::uint32_t>(now->bits.size());
    }
    return route.one();
}

std::shared_ptr<Pool> Shards::pool(const Pool& whole, std::uint32_t shard) {
    std::lock_guard<std::mutex> hold(mutex_);
    const auto at = pools_.find(shard);
    if (at != pools_.end()) return at->second;
    std::shared_ptr<Pool> made = whole.of(whole.config().database + "--" + std::to_string(shard));
    pools_.emplace(shard, made);
    return made;
}

void Shards::clear() {
    std::vector<std::shared_ptr<Pool>> pools;
    {
        std::lock_guard<std::mutex> hold(mutex_);
        for (const auto& entry : pools_) pools.push_back(entry.second);
    }
    for (const std::shared_ptr<Pool>& pool : pools) pool->clear();
}

// ------------------------------------------------------- transactions

namespace {

DbError failed_before() {
    return DbError(ErrorCode::TransactionAborted, "an earlier statement failed: the transaction can only be rolled back");
}

DbError unexpected_of_shard(const std::string& what) {
    return DbError(ErrorCode::Internal, "a shard gave an unexpected answer to " + what);
}

void answered_ok(const codec::Response& response) {
    if (!std::holds_alternative<codec::response::Ok>(response)) {
        throw unexpected_of_shard("a command");
    }
}

using Opened = std::vector<std::pair<std::uint32_t, std::unique_ptr<Lease>>>;

/// Sends `request` on the connection of each of `open`, every one before
/// any answer is read, then reads each answer: one request to each of
/// several shards takes the time of the slowest, not of all. Gives the
/// error each was answered with, if any, and puts each answer in
/// `answers` where it is given. For requests answered in one frame that
/// carry no prepared statement.
std::vector<std::exception_ptr> each(const std::vector<Conn*>& conns, const std::vector<codec::Request>& requests, std::vector<codec::Response>* answers) {
    std::vector<std::exception_ptr> errors(conns.size());
    for (std::size_t i = 0; i < conns.size(); i++) {
        try {
            conns[i]->send(requests[i]);
        } catch (...) {
            errors[i] = std::current_exception();
        }
    }
    if (answers != nullptr) answers->resize(conns.size());
    for (std::size_t i = 0; i < conns.size(); i++) {
        if (errors[i]) continue;
        Conn& conn = *conns[i];
        try {
            codec::Response answer = conn.receive();
            if (const auto* error = std::get_if<codec::response::Error>(&answer)) {
                conn.settle(error->error);
                throw error->error;
            }
            conn.settle();
            if (answers != nullptr) (*answers)[i] = std::move(answer);
        } catch (...) {
            errors[i] = std::current_exception();
        }
    }
    return errors;
}

/// `request` sent on the connection of each of `open`, as above.
std::vector<std::exception_ptr> each(Opened& open, const codec::Request& request, std::vector<codec::Response>* answers = nullptr) {
    std::vector<Conn*> conns;
    for (auto& [shard, lease] : open) conns.push_back(&lease->conn());
    return each(conns, std::vector<codec::Request>(open.size(), request), answers);
}

/// The first of `errors`, if any.
std::exception_ptr first_of(const std::vector<std::exception_ptr>& errors) {
    for (const std::exception_ptr& error : errors) {
        if (error) return error;
    }
    return nullptr;
}

/// Ends each shard's part with a commit or a rollback, all at once, and
/// gives their connections back. The first error, if any.
std::exception_ptr end(Opened& open, const codec::Request& request) {
    std::vector<codec::Response> answers;
    std::vector<std::exception_ptr> errors = each(open, request, &answers);
    for (std::size_t i = 0; i < open.size(); i++) {
        // Whatever the answer, the shard has ended it.
        open[i].second->held = false;
        if (!errors[i] && !std::holds_alternative<codec::response::Ok>(answers[i])) {
            errors[i] = std::make_exception_ptr(unexpected_of_shard("a command"));
        }
        open[i].second.reset();
    }
    return first_of(errors);
}

}  // namespace

Across::Across(std::shared_ptr<Pool> whole, std::shared_ptr<Shards> shards, TxnKind kind, std::int64_t lock_wait_ms)
    : whole_(std::move(whole)), shards_(std::move(shards)), kind_(kind), lock_wait_ms_(lock_wait_ms) {}

Across::~Across() = default;

std::uint32_t Across::shard_for(const codec::Request& request) {
    if (std::holds_alternative<rq::Ddl>(request)) {
        throw DbError(ErrorCode::InvalidRequest, "the tables of a sharded database are changed outside a transaction");
    }
    const Route route = shards_->map()->route(request, {});
    if (route.kind == Route::Kind::Any) {
        // What any shard answers alike, a shard it is on already does.
        return open_.empty() ? *shards_->shard_for(request) : open_.front().first;
    }
    if (std::optional<std::uint32_t> shard = route.one()) {
        return *shard;
    }
    throw DbError(ErrorCode::InvalidRequest,
                  "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: "
                  "this one is for several shards, or for all of them. Send it on its own, or in a batch");
}

void Across::second() {
    if (kind_ == TxnKind::Exclusive && !open_.empty()) {
        refused_ = true;
        throw DbError(ErrorCode::SeveralShards,
                      "a transaction that is its shard's only writer is on one shard: this one has come to a second. "
                      "Run it with `transaction`, which runs beside other writers and may span shards");
    }
}

bool Across::with_begin(std::uint32_t shard, const codec::Request& request) const {
    // Where it has not begun there yet, is not one that only reads, which
    // goes on past a statement that failed, and has no savepoint the shard
    // must be given first.
    const bool statement = std::holds_alternative<rq::Query>(request) || std::holds_alternative<rq::Insert>(request) ||
                           std::holds_alternative<rq::Update>(request) || std::holds_alternative<rq::Delete>(request) ||
                           std::holds_alternative<rq::Prepared>(request);
    return statement && kind_ != TxnKind::Read && savepoints_.empty() &&
           std::none_of(open_.begin(), open_.end(), [&](const auto& open) { return open.first == shard; });
}

codec::Response Across::begin_with(std::uint32_t shard, const codec::Request& request) {
    second();
    const std::shared_ptr<Pool> pool = shards_->pool(*whole_, shard);
    const codec::RequestPtr statement = codec::boxed(request);
    try {
        return first(shard, std::make_unique<Lease>(pool->acquire()), statement);
    } catch (const DbError& e) {
        if (e.code() != ErrorCode::Connection) throw;
    }
    // As in `on`: the shard was let go where the connection was kept, and
    // what was sent on it was undone with it.
    pool->clear();
    return first(shard, std::make_unique<Lease>(pool->acquire()), statement);
}

codec::Response Across::first(std::uint32_t shard, std::unique_ptr<Lease> lease, const codec::RequestPtr& statement) {
    std::vector<codec::Response> answers;
    try {
        if (kind_ == TxnKind::Optimistic) {
            answers = lease->conn().call_batch(rq::Shard{rq::Shard::BeginWith{time_, statement}}, 3);
        } else {
            answers.push_back(lease->conn().call(rq::BeginWith{kind_, lock_wait_ms_, statement}));
        }
    } catch (const DbError& e) {
        // Lost, the connection took the transaction with it; otherwise the
        // shard holds it, to be ended.
        if (e.code() != ErrorCode::Connection) {
            lease->held = true;
            open_.emplace_back(shard, std::move(lease));
        }
        throw;
    }
    lease->held = true;
    open_.emplace_back(shard, std::move(lease));
    if (kind_ != TxnKind::Optimistic) return std::move(answers[0]);
    begun(shard, answers);
    return std::move(answers[2]);
}

void Across::begun(std::uint32_t shard, const std::vector<codec::Response>& answers) {
    const auto* time = answers.size() >= 2 ? std::get_if<codec::response::Time>(&answers[0]) : nullptr;
    const auto* ticket = answers.size() >= 2 ? std::get_if<codec::response::Chunk>(&answers[1]) : nullptr;
    if (time == nullptr || ticket == nullptr) throw unexpected_of_shard("the beginning of a transaction");
    time_ = time->micros;
    tickets_.emplace_back(shard, ticket->chunk);
}

Lease& Across::on(std::uint32_t shard) {
    for (auto& [open, lease] : open_) {
        if (open == shard) return *lease;
    }
    second();
    // Destroyed while still held, the connection is closed, and the shard
    // ends what it began.
    const std::shared_ptr<Pool> pool = shards_->pool(*whole_, shard);
    auto lease = std::make_unique<Lease>(pool->acquire());
    try {
        begin(shard, *lease);
    } catch (const DbError& e) {
        if (e.code() != ErrorCode::Connection) throw;
        // The shard's server closed the connection: the shard was let go
        // there, as a move does, and the connections kept to it are no
        // good. Nothing of the transaction was on it; it is begun again on
        // a new connection, which finds the shard where it is now.
        lease.reset();
        pool->clear();
        lease = std::make_unique<Lease>(pool->acquire());
        begin(shard, *lease);
    }
    for (const std::string& name : savepoints_) {
        answered_ok(lease->conn().call(rq::Savepoint{name}));
    }
    open_.emplace_back(shard, std::move(lease));
    return *open_.back().second;
}

void Across::begin(std::uint32_t shard, Lease& lease) {
    if (kind_ == TxnKind::Optimistic) {
        begun(shard, lease.conn().call_batch(rq::Shard{rq::Shard::BeginWith{time_, nullptr}}, 2));
    } else {
        answered_ok(lease.conn().call(rq::Begin{kind_, lock_wait_ms_}));
    }
    lease.held = true;
}

codec::Response Across::savepoint(const codec::Request& request, const std::string& name) {
    if (std::holds_alternative<rq::Savepoint>(request)) {
        savepoints_.push_back(name);
    } else {
        const auto at = std::find(savepoints_.rbegin(), savepoints_.rend(), name);
        if (at == savepoints_.rend()) {
            throw DbError(ErrorCode::NotFound, "no savepoint " + quoted(name));
        }
        const std::size_t kept = static_cast<std::size_t>(savepoints_.rend() - at) - (std::holds_alternative<rq::RollbackTo>(request) ? 0 : 1);
        savepoints_.resize(kept);
    }
    std::vector<codec::Response> answers;
    if (std::exception_ptr error = first_of(each(open_, request, &answers))) std::rethrow_exception(error);
    for (const codec::Response& answer : answers) answered_ok(answer);
    return codec::response::Ok{};
}

codec::Response Across::call(const codec::Request& request) {
    // After a statement that failed, only a rollback is left, to the
    // transaction's beginning or to a savepoint: as on one database, where
    // the server holds to it. Here a statement can fail before any shard is
    // sent it, and no shard knows.
    const bool back = std::holds_alternative<rq::RollbackTo>(request);
    if (failed_ && !back) {
        throw failed_before();
    }
    const std::string* name = nullptr;
    if (const auto* s = std::get_if<rq::Savepoint>(&request)) name = &s->name;
    if (const auto* r = std::get_if<rq::RollbackTo>(&request)) name = &r->name;
    if (const auto* r = std::get_if<rq::Release>(&request)) name = &r->name;
    if (name != nullptr) {
        codec::Response answer = savepoint(request, *name);
        // Every savepoint that stands was made before anything failed: back
        // at one, nothing has.
        if (back) failed_ = false;
        return answer;
    }
    try {
        return statement(request);
    } catch (...) {
        // One that only reads has nothing to commit, and goes on.
        if (kind_ != TxnKind::Read) failed_ = true;
        throw;
    }
}

codec::Response Across::statement(const codec::Request& request) {
    const std::uint32_t shard = shard_for(request);
    try {
        if (with_begin(shard, request)) return begin_with(shard, request);
        return on(shard).conn().call(request);
    } catch (const DbError& e) {
        if (e.code() != ErrorCode::WrongShard) throw;
    }
    // The shards changed under it: nothing was run, and the transaction can
    // be run again by the map as it is now.
    shards_->read_again(*whole_);
    throw DbError(ErrorCode::Conflict, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again");
}

void Across::finish(bool commit) {
    const bool failed_earlier = commit && failed_ && !refused_;
    const bool refused = commit && refused_;
    // Refused a second shard, what it did on the first is undone: also for
    // whoever goes on to commit regardless.
    commit = commit && !refused_ && !failed_;
    std::vector<std::pair<std::uint32_t, std::unique_ptr<Lease>>> open = std::move(open_);
    open_.clear();
    if (!commit || open.size() < 2 || kind_ != TxnKind::Optimistic) {
        // Each shard ends its part at once.
        const std::exception_ptr outcome = commit ? end(open, rq::Commit{}) : end(open, rq::Rollback{});
        if (refused) throw DbError(ErrorCode::TransactionAborted, "the transaction was refused a second shard: nothing of it took effect");
        if (failed_earlier) throw failed_before();
        if (outcome) std::rethrow_exception(outcome);
        return;
    }
    // On several shards: each seals its part, under the ticket it gave the
    // transaction when it began there, and the database is asked to commit
    // the parts, at one place in its order or none of them: all at once. A
    // shard brought the commit before the seal waits for it.
    rq::Shard::Commit parts;
    for (const auto& one : open) {
        const std::uint32_t shard = one.first;
        const auto ticket = std::find_if(tickets_.begin(), tickets_.end(), [&](const auto& given) { return given.first == shard; });
        if (ticket == tickets_.end()) throw unexpected_of_shard("the beginning of a transaction");
        parts.parts.emplace_back(shard, ticket->second);
    }
    Lease whole = whole_->acquire();
    std::vector<Conn*> conns;
    for (auto& [shard, lease] : open) conns.push_back(&lease->conn());
    conns.push_back(&whole.conn());
    std::vector<codec::Request> requests(open.size(), rq::Shard{rq::Shard::Seal{}});
    requests.emplace_back(rq::Shard{std::move(parts)});
    std::vector<codec::Response> answers;
    std::vector<std::exception_ptr> errors = each(conns, requests, &answers);
    Opened unsealed;
    for (std::size_t i = 0; i < open.size(); i++) {
        if (!errors[i] && std::holds_alternative<codec::response::Chunk>(answers[i])) {
            open[i].second->held = false;
            open[i].second.reset();
            continue;
        }
        if (!errors[i]) errors[i] = std::make_exception_ptr(unexpected_of_shard("the sealing of a transaction"));
        unsealed.push_back(std::move(open[i]));
    }
    // A part not sealed is not committed: the database's answer says so,
    // and the seal's says why, which comes first. What was not sealed is
    // rolled back.
    if (!unsealed.empty()) end(unsealed, rq::Rollback{});
    if (const std::exception_ptr error = first_of(errors)) std::rethrow_exception(error);
    answered_ok(answers.back());
}

}  // namespace hoie::database::detail
