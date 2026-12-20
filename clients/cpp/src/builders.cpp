// The builders: each method copies the plain data it holds, changes the
// copy and wraps it again.

#include "hoie/database/builders.hpp"

#include <cmath>
#include <limits>
#include <stdexcept>

namespace hoie::database {

namespace {

ast::ExprPtr make(ast::Expr node) {
    return std::make_shared<const ast::Expr>(std::move(node));
}

std::vector<ast::ExprPtr> nodes(const std::vector<Expr>& values) {
    std::vector<ast::ExprPtr> out;
    out.reserve(values.size());
    for (const Expr& v : values) {
        out.push_back(v.node());
    }
    return out;
}

Expr cmp(CmpOp op, const Expr& a, const Expr& b) {
    return Expr(ast::Expr{ast::Cmp{op, a.node(), b.node()}});
}

Expr arith(ArithOp op, const Expr& a, const Expr& b) {
    return Expr(ast::Expr{ast::Arith{op, a.node(), b.node()}});
}

Expr method_call(Func func, const Expr& self, std::vector<Expr> others = {}) {
    std::vector<ast::ExprPtr> args{self.node()};
    for (const Expr& o : others) {
        args.push_back(o.node());
    }
    return Expr(ast::Expr{ast::Call{func, std::move(args)}});
}

Expr agg(AggFunc func, const Expr& arg) {
    return Expr(ast::Expr{ast::Agg{func, arg.node(), nullptr, false}});
}

Expr subquery(const Query& query, SubqueryKind kind) {
    return Expr(ast::Expr{ast::Subquery{std::make_shared<const ast::QuerySpec>(query.spec()), kind}});
}

/// Selects of plain columns. In a query's and an update's `returning`, a
/// column named `m.name` is returned as `name`.
std::vector<ast::Select> select_columns(const std::vector<std::string>& names, bool shorten) {
    std::vector<ast::Select> out;
    for (const std::string& name : names) {
        std::string shown = name;
        const std::size_t dot = name.rfind('.');
        if (shorten && dot != std::string::npos) {
            shown = name.substr(dot + 1);
        }
        out.push_back(ast::Select{std::move(shown), col(name).node()});
    }
    return out;
}

std::vector<ast::Select> all_columns() {
    return {ast::Select{std::string(ALL), make(ast::Expr{ast::Column{std::nullopt, std::string(ALL)}})}};
}

template <class T>
std::vector<T> plus(std::vector<T> items, T item) {
    items.push_back(std::move(item));
    return items;
}

template <class T>
std::vector<T> plus_all(std::vector<T> items, const std::vector<T>& more) {
    items.insert(items.end(), more.begin(), more.end());
    return items;
}

}  // namespace

// ---------------------------------------------------------- expressions

Expr::Expr(ast::Expr node) : node_(make(std::move(node))) {}

Expr Expr::eq(const Expr& other) const {
    return cmp(CmpOp::Eq, *this, other);
}
Expr Expr::ne(const Expr& other) const {
    return cmp(CmpOp::Ne, *this, other);
}
Expr Expr::lt(const Expr& other) const {
    return cmp(CmpOp::Lt, *this, other);
}
Expr Expr::le(const Expr& other) const {
    return cmp(CmpOp::Le, *this, other);
}
Expr Expr::gt(const Expr& other) const {
    return cmp(CmpOp::Gt, *this, other);
}
Expr Expr::ge(const Expr& other) const {
    return cmp(CmpOp::Ge, *this, other);
}
Expr Expr::is_distinct_from(const Expr& other) const {
    return cmp(CmpOp::IsDistinctFrom, *this, other);
}
Expr Expr::is_not_distinct_from(const Expr& other) const {
    return cmp(CmpOp::IsNotDistinctFrom, *this, other);
}
Expr Expr::is_null() const {
    return Expr(ast::Expr{ast::IsNull{node_, false}});
}
Expr Expr::is_not_null() const {
    return Expr(ast::Expr{ast::IsNull{node_, true}});
}
Expr Expr::is_not_true() const {
    return is_distinct_from(true);
}

Expr Expr::and_(const Expr& other) const {
    // A chain of `and_` stays one flat AND, as the Rust client builds it.
    if (const auto* existing = std::get_if<ast::And>(&node_->node)) {
        return Expr(ast::Expr{ast::And{plus(existing->parts, other.node())}});
    }
    return Expr(ast::Expr{ast::And{{node_, other.node()}}});
}

Expr Expr::or_(const Expr& other) const {
    if (const auto* existing = std::get_if<ast::Or>(&node_->node)) {
        return Expr(ast::Expr{ast::Or{plus(existing->parts, other.node())}});
    }
    return Expr(ast::Expr{ast::Or{{node_, other.node()}}});
}

Expr Expr::not_() const {
    return Expr(ast::Expr{ast::Not{node_}});
}
Expr Expr::between(const Expr& low, const Expr& high) const {
    return Expr(ast::Expr{ast::And{{ge(low).node(), le(high).node()}}});
}
Expr Expr::in_list(const Expr& items) const {
    return Expr(ast::Expr{ast::In{node_, items.node(), false}});
}
Expr Expr::not_in_list(const Expr& items) const {
    return Expr(ast::Expr{ast::In{node_, items.node(), true}});
}
Expr Expr::like(const Expr& pattern) const {
    return Expr(ast::Expr{ast::Like{node_, pattern.node(), false, false}});
}
Expr Expr::not_like(const Expr& pattern) const {
    return Expr(ast::Expr{ast::Like{node_, pattern.node(), false, true}});
}
Expr Expr::ilike(const Expr& pattern) const {
    return Expr(ast::Expr{ast::Like{node_, pattern.node(), true, false}});
}
Expr Expr::add(const Expr& other) const {
    return arith(ArithOp::Add, *this, other);
}
Expr Expr::sub(const Expr& other) const {
    return arith(ArithOp::Sub, *this, other);
}
Expr Expr::mul(const Expr& other) const {
    return arith(ArithOp::Mul, *this, other);
}
Expr Expr::div(const Expr& other) const {
    return arith(ArithOp::Div, *this, other);
}
Expr Expr::mod(const Expr& other) const {
    return arith(ArithOp::Mod, *this, other);
}
Expr Expr::neg() const {
    return Expr(ast::Expr{ast::Neg{node_}});
}
Expr Expr::cast(const Type& to) const {
    return Expr(ast::Expr{ast::Cast{node_, to, false}});
}
Expr Expr::try_cast(const Type& to) const {
    return Expr(ast::Expr{ast::Cast{node_, to, true}});
}
Expr Expr::lower() const {
    return method_call(Func::Lower, *this);
}
Expr Expr::upper() const {
    return method_call(Func::Upper, *this);
}
Expr Expr::length() const {
    return method_call(Func::Length, *this);
}
Expr Expr::octet_length() const {
    return method_call(Func::OctetLength, *this);
}
Expr Expr::trim() const {
    return method_call(Func::Trim, *this);
}
Expr Expr::left(const Expr& chars) const {
    return method_call(Func::Left, *this, {chars});
}
Expr Expr::substr(const Expr& start, const Expr& length) const {
    return method_call(Func::Substr, *this, {start, length});
}
Expr Expr::substr_bytes(const Expr& start, const Expr& length) const {
    return method_call(Func::SubstrBytes, *this, {start, length});
}
Expr Expr::strpos(const Expr& needle) const {
    return method_call(Func::Strpos, *this, {needle});
}
Expr Expr::or_else(const Expr& fallback) const {
    return method_call(Func::Coalesce, *this, {fallback});
}
Expr Expr::json(std::vector<Expr> path) const {
    return method_call(Func::JsonGet, *this, std::move(path));
}
Expr Expr::json_text(std::vector<Expr> path) const {
    return method_call(Func::JsonGetText, *this, std::move(path));
}
Expr Expr::json_contains(const Expr& other) const {
    return method_call(Func::JsonContains, *this, {other});
}
Expr Expr::json_has_key(const Expr& key) const {
    return method_call(Func::JsonHasKey, *this, {key});
}
Expr Expr::json_has_any(const Expr& keys) const {
    return method_call(Func::JsonHasAny, *this, {keys});
}
Expr Expr::json_has_all(const Expr& keys) const {
    return method_call(Func::JsonHasAll, *this, {keys});
}
Expr Expr::json_merge(const Expr& other) const {
    return method_call(Func::JsonMerge, *this, {other});
}
Expr Expr::json_len() const {
    return method_call(Func::JsonLen, *this);
}
Expr Expr::json_pluck(std::string_view key) const {
    return method_call(Func::JsonPluck, *this, {Expr(key)});
}
Expr Expr::json_texts() const {
    return method_call(Func::JsonTexts, *this);
}
Expr Expr::list_overlaps(const Expr& other) const {
    return method_call(Func::ListOverlaps, *this, {other});
}
Expr Expr::list_concat(const Expr& other) const {
    return method_call(Func::ListConcat, *this, {other});
}

Expr Expr::filter(const Expr& condition) const {
    if (const auto* existing = std::get_if<ast::Agg>(&node_->node)) {
        ast::Agg changed = *existing;
        changed.filter = condition.node();
        return Expr(ast::Expr{std::move(changed)});
    }
    return *this;
}

Expr Expr::distinct() const {
    if (const auto* existing = std::get_if<ast::Agg>(&node_->node)) {
        ast::Agg changed = *existing;
        changed.distinct = true;
        return Expr(ast::Expr{std::move(changed)});
    }
    return *this;
}

Order Expr::desc() const {
    return Order(ast::OrderSpec{node_, true, std::nullopt});
}
Order Expr::asc() const {
    return Order(ast::OrderSpec{node_, false, std::nullopt});
}

Expr operator+(const Expr& a, const Expr& b) {
    return a.add(b);
}
Expr operator-(const Expr& a, const Expr& b) {
    return a.sub(b);
}
Expr operator*(const Expr& a, const Expr& b) {
    return a.mul(b);
}
Expr operator/(const Expr& a, const Expr& b) {
    return a.div(b);
}
Expr operator%(const Expr& a, const Expr& b) {
    return a.mod(b);
}
Expr operator-(const Expr& a) {
    return a.neg();
}
Expr operator!(const Expr& a) {
    return a.not_();
}

Order::Order(const Expr& expr) : spec_(ast::OrderSpec{expr.node(), false, std::nullopt}) {}

Order Order::nulls_last() const {
    ast::OrderSpec spec = spec_;
    spec.nulls_last = true;
    return Order(std::move(spec));
}

Order Order::nulls_first() const {
    ast::OrderSpec spec = spec_;
    spec.nulls_last = false;
    return Order(std::move(spec));
}

Expr col(std::string_view name) {
    const std::size_t dot = name.find('.');
    if (dot == std::string_view::npos) {
        return Expr(ast::Expr{ast::Column{std::nullopt, std::string(name)}});
    }
    return Expr(ast::Expr{ast::Column{std::string(name.substr(0, dot)), std::string(name.substr(dot + 1))}});
}

Expr val(Value value) {
    return Expr(ast::Expr{ast::Lit{std::move(value)}});
}
Expr null() {
    return val(Value());
}
Expr param(std::int64_t n) {
    if (n < 0 || n > 0xFFFFFFFFLL) {
        throw std::out_of_range(std::to_string(n) + " is not a parameter's number: they are 0 to 4294967295");
    }
    return Expr(ast::Expr{ast::Param{static_cast<std::uint32_t>(n)}});
}
Expr now() {
    return call(Func::Now);
}
Expr excluded(std::string_view column) {
    return Expr(ast::Expr{ast::Excluded{std::string(column)}});
}
Expr old(std::string_view column) {
    return Expr(ast::Expr{ast::Old{std::string(column)}});
}
Expr depth() {
    return Expr(ast::Expr{ast::Depth{}});
}
Expr rank() {
    return Expr(ast::Expr{ast::Rank{}});
}
Expr call(Func func, std::vector<Expr> args) {
    return Expr(ast::Expr{ast::Call{func, nodes(args)}});
}
Expr all(std::vector<Expr> parts) {
    return Expr(ast::Expr{ast::And{nodes(parts)}});
}
Expr any(std::vector<Expr> parts) {
    return Expr(ast::Expr{ast::Or{nodes(parts)}});
}
Expr coalesce(std::vector<Expr> args) {
    return call(Func::Coalesce, std::move(args));
}
Expr least(std::vector<Expr> args) {
    return call(Func::Least, std::move(args));
}
Expr greatest(std::vector<Expr> args) {
    return call(Func::Greatest, std::move(args));
}
Expr concat(std::vector<Expr> args) {
    return call(Func::Concat, std::move(args));
}
Expr list(std::vector<Expr> items) {
    return Expr(ast::Expr{ast::ListOf{nodes(items)}});
}

Expr case_(std::vector<std::pair<Expr, Expr>> branches) {
    std::vector<std::pair<ast::ExprPtr, ast::ExprPtr>> pairs;
    for (const auto& [condition, value] : branches) {
        pairs.emplace_back(condition.node(), value.node());
    }
    return Expr(ast::Expr{ast::Case{std::move(pairs), nullptr}});
}

Expr case_(std::vector<std::pair<Expr, Expr>> branches, const Expr& otherwise) {
    Expr out = case_(std::move(branches));
    ast::Case node = std::get<ast::Case>(out.node()->node);
    node.otherwise = otherwise.node();
    return Expr(ast::Expr{std::move(node)});
}

Expr when(const Expr& condition, const Expr& then, const Expr& otherwise) {
    return case_({{condition, then}}, otherwise);
}

Expr count() {
    return Expr(ast::Expr{ast::Agg{AggFunc::Count, nullptr, nullptr, false}});
}
Expr sum(const Expr& arg) {
    return agg(AggFunc::Sum, arg);
}
Expr min(const Expr& arg) {
    return agg(AggFunc::Min, arg);
}
Expr max(const Expr& arg) {
    return agg(AggFunc::Max, arg);
}
Expr avg(const Expr& arg) {
    return agg(AggFunc::Avg, arg);
}
Expr collect(const Expr& arg) {
    return agg(AggFunc::Collect, arg);
}
Expr scalar(const Query& query) {
    return subquery(query, SubqueryKind::Scalar);
}
Expr exists(const Query& query) {
    return subquery(query, SubqueryKind::Exists);
}
Expr list_of(const Query& query) {
    return subquery(query, SubqueryKind::List);
}

namespace {

Expr micros_times(std::int64_t n, std::int64_t unit) {
    std::int64_t micros;
    if (__builtin_mul_overflow(n, unit, &micros)) {
        throw std::out_of_range(std::to_string(n) + " is too long a span of time for 64 bits of microseconds");
    }
    return val(micros);
}

}  // namespace

Expr seconds(std::int64_t n) {
    return micros_times(n, 1'000'000);
}

Expr seconds(double n) {
    const double micros = n * 1'000'000.0;
    const double rounded = std::copysign(std::floor(std::fabs(micros) + 0.5), micros);
    // 2^63 is exactly a double; anything from it up does not fit.
    if (!(rounded >= -9223372036854775808.0 && rounded < 9223372036854775808.0)) {
        throw std::out_of_range("that is too long a span of time for 64 bits of microseconds");
    }
    return val(static_cast<std::int64_t>(rounded));
}

Expr minutes(std::int64_t n) {
    return micros_times(n, 60'000'000);
}
Expr hours(std::int64_t n) {
    return micros_times(n, 3'600'000'000);
}
Expr days(std::int64_t n) {
    return micros_times(n, 86'400'000'000);
}

std::string like_escape(std::string_view text) {
    std::string out;
    for (char c : text) {
        if (c == '%' || c == '_' || c == '\\') {
            out.push_back('\\');
        }
        out.push_back(c);
    }
    return out;
}

// ------------------------------------------------------------ key ranges

ast::BoundSpec Bound::unbounded() {
    return ast::BoundSpec{};
}
ast::BoundSpec Bound::included(std::vector<Expr> values) {
    return ast::BoundSpec{ast::BoundSpec::Kind::Included, nodes(values)};
}
ast::BoundSpec Bound::excluded(std::vector<Expr> values) {
    return ast::BoundSpec{ast::BoundSpec::Kind::Excluded, nodes(values)};
}

KeyRange KeyRange::all() {
    return KeyRange(ast::KeyRangeSpec{});
}

KeyRange KeyRange::eq(std::vector<Expr> prefix) {
    const ast::BoundSpec bound = Bound::included(std::move(prefix));
    return KeyRange(ast::KeyRangeSpec{bound, bound, false});
}

KeyRange KeyRange::is(std::vector<Expr> prefix) {
    return eq(std::move(prefix)).nulls();
}

KeyRange KeyRange::new_(ast::BoundSpec lower, ast::BoundSpec upper) {
    return KeyRange(ast::KeyRangeSpec{std::move(lower), std::move(upper), false});
}

KeyRange KeyRange::within(std::vector<Expr> prefix, ast::BoundSpec lower, ast::BoundSpec upper) {
    const std::vector<ast::ExprPtr> values = nodes(prefix);
    const auto extend = [&](ast::BoundSpec bound) {
        if (bound.kind == ast::BoundSpec::Kind::Unbounded) {
            // An open end of the next part is still bounded by the prefix.
            return values.empty() ? bound : ast::BoundSpec{ast::BoundSpec::Kind::Included, values};
        }
        bound.values.insert(bound.values.begin(), values.begin(), values.end());
        return bound;
    };
    return KeyRange(ast::KeyRangeSpec{extend(std::move(lower)), extend(std::move(upper)), false});
}

KeyRange KeyRange::nulls() const {
    ast::KeyRangeSpec spec = spec_;
    spec.nulls = true;
    return KeyRange(std::move(spec));
}

// --------------------------------------------------------------- queries

TableQuery TableQuery::alias(std::string_view alias) const {
    return TableQuery(table_, std::string(alias));
}

Query TableQuery::planned() const {
    ast::QuerySpec spec;
    spec.table = table_;
    spec.alias = alias_;
    return Query(std::move(spec));
}

Query TableQuery::key(std::vector<Expr> key) const {
    return planned().key(std::move(key));
}

Query TableQuery::keys(std::vector<std::vector<Expr>> keys) const {
    return planned().keys(std::move(keys));
}

Query TableQuery::range(const KeyRange& range) const {
    return planned().range(range);
}

Query TableQuery::index(std::string_view index, const KeyRange& range) const {
    return planned().index(index, range);
}

Query TableQuery::index_ranges(std::string_view index, std::vector<KeyRange> ranges) const {
    return planned().index_ranges(index, std::move(ranges));
}

Query TableQuery::ancestors(std::vector<std::vector<Expr>> start, std::string_view parent) const {
    return planned().ancestors(std::move(start), parent);
}

Query TableQuery::descendants(std::vector<std::vector<Expr>> start, std::string_view parent, std::string_view index) const {
    return planned().descendants(std::move(start), parent, index);
}

Query TableQuery::search(std::string_view index, std::vector<Expr> prefix, const Expr& query) const {
    return planned().search(index, std::move(prefix), query);
}

Query TableQuery::whole() const {
    return planned().whole();
}

TableQuery Query::table(std::string_view name) {
    return TableQuery(std::string(name));
}

Query Query::row() {
    ast::QuerySpec spec;
    spec.table = "";
    return Query(std::move(spec));
}

Query Query::alias(std::string_view alias) const {
    ast::QuerySpec spec = spec_;
    spec.alias = std::string(alias);
    return Query(std::move(spec));
}

Query Query::key(std::vector<Expr> key) const {
    ast::QuerySpec spec = spec_;
    spec.access = ast::Primary{{KeyRange::eq(std::move(key)).spec()}, false};
    return Query(std::move(spec));
}

Query Query::keys(std::vector<std::vector<Expr>> keys) const {
    ast::Primary access;
    for (std::vector<Expr>& key : keys) {
        access.ranges.push_back(KeyRange::eq(std::move(key)).spec());
    }
    ast::QuerySpec spec = spec_;
    spec.access = std::move(access);
    return Query(std::move(spec));
}

Query Query::range(const KeyRange& range) const {
    ast::QuerySpec spec = spec_;
    spec.access = ast::Primary{{range.spec()}, false};
    return Query(std::move(spec));
}

Query Query::index(std::string_view index, const KeyRange& range) const {
    return index_ranges(index, {range});
}

Query Query::index_ranges(std::string_view index, std::vector<KeyRange> ranges) const {
    ast::Index access;
    access.index = std::string(index);
    for (const KeyRange& r : ranges) {
        access.ranges.push_back(r.spec());
    }
    ast::QuerySpec spec = spec_;
    spec.access = std::move(access);
    return Query(std::move(spec));
}

Query Query::whole() const {
    ast::QuerySpec spec = spec_;
    spec.access = ast::Whole{};
    return Query(std::move(spec));
}

Query Query::reverse() const {
    ast::QuerySpec spec = spec_;
    if (auto* primary = std::get_if<ast::Primary>(&spec.access)) {
        primary->reverse = true;
    } else if (auto* index = std::get_if<ast::Index>(&spec.access)) {
        index->reverse = true;
    }
    return Query(std::move(spec));
}

namespace {

std::vector<std::vector<ast::ExprPtr>> start_rows(const std::vector<std::vector<Expr>>& start) {
    std::vector<std::vector<ast::ExprPtr>> out;
    for (const std::vector<Expr>& key : start) {
        out.push_back(nodes(key));
    }
    return out;
}

}  // namespace

Query Query::ancestors(std::vector<std::vector<Expr>> start, std::string_view parent) const {
    ast::Walk walk;
    walk.start = start_rows(start);
    walk.parent = std::string(parent);
    walk.direction = Direction::Up;
    ast::QuerySpec spec = spec_;
    spec.access = std::move(walk);
    return Query(std::move(spec));
}

Query Query::descendants(std::vector<std::vector<Expr>> start, std::string_view parent, std::string_view index) const {
    ast::Walk walk;
    walk.start = start_rows(start);
    walk.parent = std::string(parent);
    walk.direction = Direction::Down;
    walk.index = std::string(index);
    ast::QuerySpec spec = spec_;
    spec.access = std::move(walk);
    return Query(std::move(spec));
}

Query Query::prune(const Expr& keep) const {
    ast::QuerySpec spec = spec_;
    if (auto* walk = std::get_if<ast::Walk>(&spec.access)) {
        walk->prune = keep.node();
    }
    return Query(std::move(spec));
}

Query Query::stop_at(const Expr& condition) const {
    ast::QuerySpec spec = spec_;
    if (auto* walk = std::get_if<ast::Walk>(&spec.access)) {
        walk->stop = condition.node();
    }
    return Query(std::move(spec));
}

Query Query::max_depth(std::int64_t depth) const {
    ast::QuerySpec spec = spec_;
    if (auto* walk = std::get_if<ast::Walk>(&spec.access)) {
        walk->max_depth = depth;
    }
    return Query(std::move(spec));
}

Query Query::search(std::string_view index, std::vector<Expr> prefix, const Expr& query) const {
    ast::QuerySpec spec = spec_;
    spec.access = ast::Search{std::string(index), nodes(prefix), query.node(), false};
    return Query(std::move(spec));
}

Query Query::match_prefix() const {
    ast::QuerySpec spec = spec_;
    if (auto* search = std::get_if<ast::Search>(&spec.access)) {
        search->match_prefix = true;
    }
    return Query(std::move(spec));
}

Query Query::join(const Query& query) const {
    ast::QuerySpec spec = spec_;
    spec.joins.push_back(ast::JoinSpec{JoinKind::Inner, std::make_shared<const ast::QuerySpec>(query.spec())});
    return Query(std::move(spec));
}

Query Query::left_join(const Query& query) const {
    ast::QuerySpec spec = spec_;
    spec.joins.push_back(ast::JoinSpec{JoinKind::Left, std::make_shared<const ast::QuerySpec>(query.spec())});
    return Query(std::move(spec));
}

Query Query::each(std::string_view name, const Expr& items) const {
    ast::QuerySpec spec = spec_;
    spec.unnest = ast::Select{std::string(name), items.node()};
    return Query(std::move(spec));
}

Query Query::filter(const Expr& condition) const {
    ast::QuerySpec spec = spec_;
    spec.filter = spec.filter ? Expr(spec.filter).and_(condition).node() : condition.node();
    return Query(std::move(spec));
}

Query Query::group_by(std::vector<Expr> keys) const {
    ast::QuerySpec spec = spec_;
    spec.group_by = plus_all(std::move(spec.group_by), nodes(keys));
    return Query(std::move(spec));
}

Query Query::having(const Expr& condition) const {
    ast::QuerySpec spec = spec_;
    spec.having = condition.node();
    return Query(std::move(spec));
}

Query Query::order_by(const Order& order) const {
    ast::QuerySpec spec = spec_;
    spec.order_by.push_back(order.spec());
    return Query(std::move(spec));
}

Query Query::offset(std::int64_t n) const {
    ast::QuerySpec spec = spec_;
    spec.offset = n;
    return Query(std::move(spec));
}

Query Query::limit(std::int64_t n) const {
    ast::QuerySpec spec = spec_;
    spec.limit = n;
    return Query(std::move(spec));
}

Query Query::columns(std::vector<std::string> names) const {
    ast::QuerySpec spec = spec_;
    spec.select = plus_all(std::move(spec.select), select_columns(names, true));
    return Query(std::move(spec));
}

Query Query::select(std::string_view name, const Expr& expr) const {
    ast::QuerySpec spec = spec_;
    spec.select.push_back(ast::Select{std::string(name), expr.node()});
    return Query(std::move(spec));
}

Query Query::distinct() const {
    ast::QuerySpec spec = spec_;
    spec.distinct = true;
    return Query(std::move(spec));
}

Query Query::with_total() const {
    ast::QuerySpec spec = spec_;
    spec.with_total = true;
    return Query(std::move(spec));
}

// ---------------------------------------------------------------- writes

Insert Insert::into(std::string_view table) {
    ast::InsertSpec spec;
    spec.table = std::string(table);
    return Insert(std::move(spec));
}

Insert Insert::columns(std::vector<std::string> names) const {
    ast::InsertSpec spec = spec_;
    spec.columns = std::move(names);
    return Insert(std::move(spec));
}

Insert Insert::values(std::vector<Expr> row) const {
    ast::InsertSpec spec = spec_;
    if (spec.query) {
        // Rows given after a query replace it.
        spec.query = nullptr;
        spec.rows.clear();
    }
    spec.rows.push_back(nodes(row));
    return Insert(std::move(spec));
}

Insert Insert::set(std::string_view column, const Expr& value) const {
    ast::InsertSpec spec = spec_;
    spec.columns.emplace_back(column);
    if (spec.query) {
        spec.query = nullptr;
        spec.rows.clear();
    }
    if (spec.rows.empty()) {
        spec.rows.emplace_back();
    }
    spec.rows.front().push_back(value.node());
    return Insert(std::move(spec));
}

Insert Insert::from_query(const Query& query) const {
    ast::InsertSpec spec = spec_;
    spec.query = std::make_shared<const ast::QuerySpec>(query.spec());
    spec.rows.clear();
    return Insert(std::move(spec));
}

Insert Insert::on_conflict_do_nothing() const {
    ast::InsertSpec spec = spec_;
    spec.on_conflict = ast::OnConflictSpec{ast::OnConflictSpec::Kind::DoNothing, std::nullopt, {}, nullptr};
    return Insert(std::move(spec));
}

Insert Insert::on_conflict_do_nothing_on(std::string_view index) const {
    ast::InsertSpec spec = spec_;
    spec.on_conflict = ast::OnConflictSpec{ast::OnConflictSpec::Kind::DoNothing, std::string(index), {}, nullptr};
    return Insert(std::move(spec));
}

Insert Insert::on_conflict_update(std::string_view index) const {
    ast::InsertSpec spec = spec_;
    spec.on_conflict = ast::OnConflictSpec{ast::OnConflictSpec::Kind::DoUpdate, std::string(index), {}, nullptr};
    return Insert(std::move(spec));
}

// The conflict update's parts change nothing unless `on_conflict_update`
// came first, as in the Rust client.

Insert Insert::update(std::string_view column, const Expr& value) const {
    ast::InsertSpec spec = spec_;
    if (spec.on_conflict.kind == ast::OnConflictSpec::Kind::DoUpdate) {
        spec.on_conflict.set.push_back(ast::Assign{std::string(column), value.node()});
    }
    return Insert(std::move(spec));
}

Insert Insert::update_excluded(std::vector<std::string> columns) const {
    ast::InsertSpec spec = spec_;
    if (spec.on_conflict.kind == ast::OnConflictSpec::Kind::DoUpdate) {
        for (const std::string& column : columns) {
            spec.on_conflict.set.push_back(ast::Assign{column, excluded(column).node()});
        }
    }
    return Insert(std::move(spec));
}

Insert Insert::update_where(const Expr& condition) const {
    ast::InsertSpec spec = spec_;
    if (spec.on_conflict.kind == ast::OnConflictSpec::Kind::DoUpdate) {
        spec.on_conflict.filter = condition.node();
    }
    return Insert(std::move(spec));
}

Insert Insert::returning(std::vector<std::string> columns) const {
    ast::InsertSpec spec = spec_;
    spec.returning = plus_all(std::move(spec.returning), select_columns(columns, false));
    return Insert(std::move(spec));
}

Insert Insert::returning_expr(std::string_view name, const Expr& expr) const {
    ast::InsertSpec spec = spec_;
    spec.returning.push_back(ast::Select{std::string(name), expr.node()});
    return Insert(std::move(spec));
}

Insert Insert::returning_all() const {
    ast::InsertSpec spec = spec_;
    spec.returning = all_columns();
    return Insert(std::move(spec));
}

TableUpdate TableUpdate::alias(std::string_view alias) const {
    return TableUpdate(table_, std::string(alias));
}

Update TableUpdate::key(std::vector<Expr> key) const {
    return Update::rows(TableQuery(table_, alias_).key(std::move(key)));
}

Update TableUpdate::keys(std::vector<std::vector<Expr>> keys) const {
    return Update::rows(TableQuery(table_, alias_).keys(std::move(keys)));
}

Update TableUpdate::range(const KeyRange& range) const {
    return Update::rows(TableQuery(table_, alias_).range(range));
}

Update TableUpdate::index(std::string_view index, const KeyRange& range) const {
    return Update::rows(TableQuery(table_, alias_).index(index, range));
}

Update TableUpdate::index_ranges(std::string_view index, std::vector<KeyRange> ranges) const {
    return Update::rows(TableQuery(table_, alias_).index_ranges(index, std::move(ranges)));
}

Update TableUpdate::whole() const {
    return Update::rows(TableQuery(table_, alias_).whole());
}

Update TableUpdate::planned() const {
    return Update::rows(TableQuery(table_, alias_).planned());
}

Update Update::rows(const Query& rows) {
    ast::UpdateSpec spec;
    spec.rows = rows.spec();
    return Update(std::move(spec));
}

TableUpdate Update::table(std::string_view name) {
    return TableUpdate(std::string(name));
}

Update Update::key(std::vector<Expr> key) const {
    return Update(ast::UpdateSpec{Query(spec_.rows).key(std::move(key)).spec(), spec_.set, spec_.returning});
}

Update Update::range(const KeyRange& range) const {
    return Update(ast::UpdateSpec{Query(spec_.rows).range(range).spec(), spec_.set, spec_.returning});
}

Update Update::index(std::string_view index, const KeyRange& range) const {
    return Update(ast::UpdateSpec{Query(spec_.rows).index(index, range).spec(), spec_.set, spec_.returning});
}

Update Update::filter(const Expr& condition) const {
    return Update(ast::UpdateSpec{Query(spec_.rows).filter(condition).spec(), spec_.set, spec_.returning});
}

Update Update::set(std::string_view column, const Expr& value) const {
    ast::UpdateSpec spec = spec_;
    spec.set.push_back(ast::Assign{std::string(column), value.node()});
    return Update(std::move(spec));
}

Update Update::returning(std::vector<std::string> columns) const {
    ast::UpdateSpec spec = spec_;
    spec.returning = plus_all(std::move(spec.returning), select_columns(columns, true));
    return Update(std::move(spec));
}

Update Update::returning_expr(std::string_view name, const Expr& expr) const {
    ast::UpdateSpec spec = spec_;
    spec.returning.push_back(ast::Select{std::string(name), expr.node()});
    return Update(std::move(spec));
}

Update Update::returning_all() const {
    ast::UpdateSpec spec = spec_;
    spec.returning = all_columns();
    return Update(std::move(spec));
}

TableDelete TableDelete::alias(std::string_view alias) const {
    return TableDelete(table_, std::string(alias));
}

Delete TableDelete::key(std::vector<Expr> key) const {
    return Delete::rows(TableQuery(table_, alias_).key(std::move(key)));
}

Delete TableDelete::keys(std::vector<std::vector<Expr>> keys) const {
    return Delete::rows(TableQuery(table_, alias_).keys(std::move(keys)));
}

Delete TableDelete::range(const KeyRange& range) const {
    return Delete::rows(TableQuery(table_, alias_).range(range));
}

Delete TableDelete::index(std::string_view index, const KeyRange& range) const {
    return Delete::rows(TableQuery(table_, alias_).index(index, range));
}

Delete TableDelete::index_ranges(std::string_view index, std::vector<KeyRange> ranges) const {
    return Delete::rows(TableQuery(table_, alias_).index_ranges(index, std::move(ranges)));
}

Delete TableDelete::whole() const {
    return Delete::rows(TableQuery(table_, alias_).whole());
}

Delete TableDelete::planned() const {
    return Delete::rows(TableQuery(table_, alias_).planned());
}

Delete Delete::rows(const Query& rows) {
    ast::DeleteSpec spec;
    spec.rows = rows.spec();
    return Delete(std::move(spec));
}

TableDelete Delete::from(std::string_view table) {
    return TableDelete(std::string(table));
}

Delete Delete::key(std::vector<Expr> key) const {
    return Delete(ast::DeleteSpec{Query(spec_.rows).key(std::move(key)).spec(), spec_.returning});
}

Delete Delete::range(const KeyRange& range) const {
    return Delete(ast::DeleteSpec{Query(spec_.rows).range(range).spec(), spec_.returning});
}

Delete Delete::index(std::string_view index, const KeyRange& range) const {
    return Delete(ast::DeleteSpec{Query(spec_.rows).index(index, range).spec(), spec_.returning});
}

Delete Delete::filter(const Expr& condition) const {
    return Delete(ast::DeleteSpec{Query(spec_.rows).filter(condition).spec(), spec_.returning});
}

Delete Delete::returning(std::vector<std::string> columns) const {
    ast::DeleteSpec spec = spec_;
    spec.returning = plus_all(std::move(spec.returning), select_columns(columns, false));
    return Delete(std::move(spec));
}

Delete Delete::returning_expr(std::string_view name, const Expr& expr) const {
    ast::DeleteSpec spec = spec_;
    spec.returning.push_back(ast::Select{std::string(name), expr.node()});
    return Delete(std::move(spec));
}

Delete Delete::returning_all() const {
    ast::DeleteSpec spec = spec_;
    spec.returning = all_columns();
    return Delete(std::move(spec));
}

// ---------------------------------------------------------------- schema

ColumnDef::ColumnDef(std::string_view name, const Type& type) {
    spec_.name = std::string(name);
    spec_.type = type;
}

ColumnDef ColumnDef::nullable() const {
    ast::ColumnSpec spec = spec_;
    spec.nullable = true;
    return ColumnDef(std::move(spec));
}

ColumnDef ColumnDef::default_(const Expr& value) const {
    ast::ColumnSpec spec = spec_;
    spec.default_value = value.node();
    return ColumnDef(std::move(spec));
}

ColumnDef ColumnDef::default_now() const {
    return default_(now());
}

ColumnDef ColumnDef::default_random_uuid() const {
    return default_(call(Func::RandomUuid));
}

ColumnDef ColumnDef::auto_increment() const {
    ast::ColumnSpec spec = spec_;
    spec.auto_increment = true;
    return ColumnDef(std::move(spec));
}

ColumnDef ColumnDef::keep_start(std::uint32_t bytes) const {
    ast::ColumnSpec spec = spec_;
    spec.keep_start = bytes;
    return ColumnDef(std::move(spec));
}

IndexDef::IndexDef(std::string_view name) {
    spec_.name = std::string(name);
}

IndexDef IndexDef::on(std::vector<std::string> columns) const {
    ast::IndexSpec spec = spec_;
    for (const std::string& column : columns) {
        spec.keys.push_back(ast::IndexKey{col(column).node(), false, false});
    }
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::on_expr(const Expr& expr) const {
    ast::IndexSpec spec = spec_;
    spec.keys.push_back(ast::IndexKey{expr.node(), false, false});
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::on_desc(std::string_view column) const {
    ast::IndexSpec spec = spec_;
    spec.keys.push_back(ast::IndexKey{col(column).node(), true, false});
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::on_each(const Expr& expr) const {
    ast::IndexSpec spec = spec_;
    spec.keys.push_back(ast::IndexKey{expr.node(), false, true});
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::unique() const {
    ast::IndexSpec spec = spec_;
    spec.unique = true;
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::filter(const Expr& condition) const {
    ast::IndexSpec spec = spec_;
    spec.filter = condition.node();
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::full_text(TextConfig config, std::vector<std::pair<Expr, double>> fields) const {
    ast::IndexSpec spec = spec_;
    spec.text_config = config;
    spec.text_fields.clear();
    for (const auto& [expr, weight] : fields) {
        spec.text_fields.push_back(ast::TextField{expr.node(), weight});
    }
    spec.summary.reset();
    return IndexDef(std::move(spec));
}

IndexDef IndexDef::summary(std::vector<std::string> names, std::vector<std::pair<std::string, Expr>> totals) const {
    ast::IndexSpec spec = spec_;
    spec.text_config.reset();
    spec.text_fields.clear();
    ast::Summary summary{std::move(names), {}};
    for (auto& [name, expr] : totals) {
        summary.totals.push_back(ast::Total{std::move(name), expr.node()});
    }
    spec.summary = std::move(summary);
    return IndexDef(std::move(spec));
}

TableDef::TableDef(std::string_view name) {
    spec_.name = std::string(name);
}

TableDef TableDef::column(const ColumnDef& column) const {
    ast::TableSpec spec = spec_;
    spec.columns.push_back(column.spec());
    return TableDef(std::move(spec));
}

TableDef TableDef::primary_key(std::vector<std::string> columns) const {
    ast::TableSpec spec = spec_;
    spec.primary_key = std::move(columns);
    return TableDef(std::move(spec));
}

TableDef TableDef::index(const IndexDef& index) const {
    ast::TableSpec spec = spec_;
    spec.indexes.push_back(index.spec());
    return TableDef(std::move(spec));
}

TableDef TableDef::unique(std::string_view name, std::vector<std::string> columns) const {
    return index(IndexDef(name).on(std::move(columns)).unique());
}

TableDef TableDef::foreign_key(std::vector<std::string> columns, std::string_view ref_table, OnDelete on_delete) const {
    return foreign_key_to(std::move(columns), ref_table, {}, on_delete);
}

TableDef TableDef::foreign_key_to(std::vector<std::string> columns, std::string_view ref_table, std::vector<std::string> ref_columns, OnDelete on_delete) const {
    std::string name = spec_.name;
    for (const std::string& column : columns) {
        name += "_" + column;
    }
    name += "_fkey";
    ast::TableSpec spec = spec_;
    spec.foreign_keys.push_back(ast::ForeignKey{std::move(name), std::move(columns), std::string(ref_table), std::move(ref_columns), on_delete});
    return TableDef(std::move(spec));
}

TableDef TableDef::check(std::string_view name, const Expr& expr) const {
    ast::TableSpec spec = spec_;
    spec.checks.push_back(ast::Check{std::string(name), expr.node()});
    return TableDef(std::move(spec));
}

TableDef TableDef::volatile_() const {
    ast::TableSpec spec = spec_;
    spec.is_volatile = true;
    return TableDef(std::move(spec));
}

}  // namespace hoie::database
