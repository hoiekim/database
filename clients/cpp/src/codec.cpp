// The wire format, both ways. The order of fields in each function is the
// order of docs/PROTOCOL.md, and must stay so.

#include "hoie/database/codec.hpp"

#include <cstring>
#include <limits>
#include <stdexcept>
#include <type_traits>

namespace hoie::database::codec {

// ------------------------------------------------------------------ writer

namespace {

std::uint64_t fits(std::uint64_t v, std::uint64_t most) {
    if (v > most) {
        throw std::out_of_range(std::to_string(v) + " is not a whole number from 0 to " + std::to_string(most));
    }
    return v;
}

}  // namespace

void Writer::u8(std::uint64_t v) {
    buf.push_back(static_cast<std::uint8_t>(fits(v, 0xFF)));
}

void Writer::flag(bool v) {
    buf.push_back(v ? 1 : 0);
}

void Writer::u16(std::uint64_t v) {
    fits(v, 0xFFFF);
    buf.push_back(static_cast<std::uint8_t>(v & 0xFF));
    buf.push_back(static_cast<std::uint8_t>(v >> 8));
}

void Writer::u32(std::uint64_t v) {
    fits(v, 0xFFFF'FFFF);
    for (int i = 0; i < 4; ++i) {
        buf.push_back(static_cast<std::uint8_t>((v >> (8 * i)) & 0xFF));
    }
}

void Writer::varint(std::uint64_t v) {
    while (v >= 0x80) {
        buf.push_back(static_cast<std::uint8_t>((v & 0x7F) | 0x80));
        v >>= 7;
    }
    buf.push_back(static_cast<std::uint8_t>(v));
}

void Writer::count(std::int64_t v) {
    if (v < 0) {
        throw std::out_of_range(std::to_string(v) + " is not a whole number from 0 to " + std::to_string(std::numeric_limits<std::int64_t>::max()));
    }
    varint(static_cast<std::uint64_t>(v));
}

void Writer::zigzag(std::int64_t v) {
    // Shifting a negative number left is undefined before C++20: the
    // shift is done on the unsigned bits instead.
    const auto bits = static_cast<std::uint64_t>(v);
    const std::uint64_t sign = v < 0 ? ~static_cast<std::uint64_t>(0) : 0;
    varint((bits << 1) ^ sign);
}

void Writer::f64(double v) {
    std::uint64_t bits;
    static_assert(sizeof bits == sizeof v);
    std::memcpy(&bits, &v, sizeof bits);
    for (int i = 0; i < 8; ++i) {
        buf.push_back(static_cast<std::uint8_t>((bits >> (8 * i)) & 0xFF));
    }
}

void Writer::raw(const std::uint8_t* data, std::size_t len) {
    buf.insert(buf.end(), data, data + len);
}

void Writer::blob(const Bytes& v) {
    varint(v.size());
    raw(v.data(), v.size());
}

void Writer::text(std::string_view v) {
    if (!is_utf8(v)) {
        throw std::invalid_argument("text that is not UTF-8 cannot be sent");
    }
    varint(v.size());
    raw(reinterpret_cast<const std::uint8_t*>(v.data()), v.size());
}

void Writer::opt_text(const std::optional<std::string>& v) {
    flag(v.has_value());
    if (v) {
        text(*v);
    }
}

void Writer::texts(const std::vector<std::string>& v) {
    varint(v.size());
    for (const std::string& s : v) {
        text(s);
    }
}

void Writer::enter() {
    if (++depth_ > MAX_DEPTH) {
        throw std::out_of_range("nested more than " + std::to_string(MAX_DEPTH) + " levels deep, which the server refuses");
    }
}

// ------------------------------------------------------------------ reader

const std::uint8_t* Reader::take(std::size_t n) {
    if (remaining() < n) {
        throw ProtocolError("ends early");
    }
    const std::uint8_t* out = data_ + pos_;
    pos_ += n;
    return out;
}

std::uint8_t Reader::u8() {
    return *take(1);
}

bool Reader::flag() {
    const std::uint8_t v = u8();
    if (v > 1) {
        throw ProtocolError("flag is neither 0 nor 1");
    }
    return v == 1;
}

std::uint16_t Reader::u16() {
    const std::uint8_t* p = take(2);
    return static_cast<std::uint16_t>(p[0] | (p[1] << 8));
}

std::uint32_t Reader::u32() {
    const std::uint8_t* p = take(4);
    std::uint32_t v = 0;
    for (int i = 3; i >= 0; --i) {
        v = (v << 8) | p[i];
    }
    return v;
}

std::uint64_t Reader::varint() {
    std::uint64_t v = 0;
    unsigned shift = 0;
    for (;;) {
        const std::uint8_t byte = u8();
        if (shift == 63 && byte > 1) {
            throw ProtocolError("number too large");
        }
        v |= static_cast<std::uint64_t>(byte & 0x7F) << shift;
        if ((byte & 0x80) == 0) {
            return v;
        }
        shift += 7;
        if (shift > 63) {
            throw ProtocolError("number too long");
        }
    }
}

std::int64_t Reader::count64() {
    const std::uint64_t v = varint();
    if (v > static_cast<std::uint64_t>(std::numeric_limits<std::int64_t>::max())) {
        throw ProtocolError("number too large");
    }
    return static_cast<std::int64_t>(v);
}

std::int64_t Reader::zigzag() {
    const std::uint64_t v = varint();
    // The two halves of the decoding are unsigned; the result is the same
    // bits read as signed.
    return static_cast<std::int64_t>((v >> 1) ^ (~(v & 1) + 1));
}

double Reader::f64() {
    const std::uint8_t* p = take(8);
    std::uint64_t bits = 0;
    for (int i = 7; i >= 0; --i) {
        bits = (bits << 8) | p[i];
    }
    double v;
    std::memcpy(&v, &bits, sizeof v);
    return v;
}

std::size_t Reader::count() {
    const std::uint64_t n = varint();
    if (n > remaining()) {
        throw ProtocolError("count exceeds the message");
    }
    return static_cast<std::size_t>(n);
}

Bytes Reader::blob() {
    const std::size_t n = count();
    const std::uint8_t* p = take(n);
    return Bytes(p, p + n);
}

std::string Reader::text() {
    const std::size_t n = count();
    const std::uint8_t* p = take(n);
    std::string out(reinterpret_cast<const char*>(p), n);
    if (!is_utf8(out)) {
        throw ProtocolError("text is not UTF-8");
    }
    return out;
}

std::optional<std::string> Reader::opt_text() {
    if (flag()) {
        return text();
    }
    return std::nullopt;
}

std::vector<std::string> Reader::texts() {
    const std::size_t n = count();
    std::vector<std::string> out;
    for (std::size_t i = 0; i < n; ++i) {
        out.push_back(text());
    }
    return out;
}

void Reader::enter() {
    if (++depth_ > MAX_DEPTH) {
        throw ProtocolError("nested too deeply");
    }
}

void Reader::finish() const {
    if (remaining() != 0) {
        throw ProtocolError("bytes left over");
    }
}

// ------------------------------------------------------------------ values

namespace {

enum ValueTag : std::uint8_t {
    TAG_NULL = 0,
    TAG_FALSE = 1,
    TAG_TRUE = 2,
    TAG_INT = 3,
    TAG_FLOAT = 4,
    TAG_DECIMAL = 5,
    TAG_TEXT = 6,
    TAG_BYTES = 7,
    TAG_UUID = 8,
    TAG_TIMESTAMP = 9,
    TAG_DATE = 10,
    TAG_JSON = 11,
    TAG_LIST = 12,
};

/// Reads `count` items with `get`. Nothing is reserved ahead from the
/// count, which the bytes that follow have not yet borne out.
template <class Get>
auto get_list(Reader& r, Get get) {
    using Item = std::decay_t<decltype(get(r))>;
    const std::size_t n = r.count();
    std::vector<Item> out;
    for (std::size_t i = 0; i < n; ++i) {
        out.push_back(get(r));
    }
    return out;
}

template <class T, class Put>
void put_list(Writer& w, const std::vector<T>& items, Put put) {
    w.varint(items.size());
    for (const T& item : items) {
        put(w, item);
    }
}

/// An enumeration's member from its number, which must be one of `count`
/// from 0.
template <class E>
E get_enum(std::uint64_t number, std::uint64_t count, const char* what) {
    if (number >= count) {
        throw ProtocolError(std::string("unknown ") + what);
    }
    return static_cast<E>(number);
}

}  // namespace

void put_value(Writer& w, const Value& v) {
    struct Visitor {
        Writer& w;
        void operator()(std::nullptr_t) const { w.u8(TAG_NULL); }
        void operator()(bool b) const { w.u8(b ? TAG_TRUE : TAG_FALSE); }
        void operator()(std::int64_t n) const {
            w.u8(TAG_INT);
            w.zigzag(n);
        }
        void operator()(double x) const {
            w.u8(TAG_FLOAT);
            w.f64(x);
        }
        void operator()(const Decimal& d) const {
            w.u8(TAG_DECIMAL);
            w.u8(d.scale());
            w.raw(d.mantissa_bytes().data(), 16);
        }
        void operator()(const std::string& s) const {
            w.u8(TAG_TEXT);
            w.text(s);
        }
        void operator()(const Bytes& b) const {
            w.u8(TAG_BYTES);
            w.blob(b);
        }
        void operator()(const Uuid& u) const {
            w.u8(TAG_UUID);
            w.raw(u.bytes.data(), 16);
        }
        void operator()(Timestamp t) const {
            w.u8(TAG_TIMESTAMP);
            w.zigzag(micros_of(t));
        }
        void operator()(Date d) const {
            w.u8(TAG_DATE);
            w.zigzag(d.days);
        }
        void operator()(const Json& j) const {
            w.u8(TAG_JSON);
            w.text(j.text());
        }
        void operator()(const Value::List& items) const {
            w.enter();
            w.u8(TAG_LIST);
            w.varint(items.size());
            for (const Value& item : items) {
                put_value(w, item);
            }
            w.leave();
        }
    };
    std::visit(Visitor{w}, v.variant());
}

Value get_value(Reader& r) {
    switch (r.u8()) {
        case TAG_NULL:
            return Value();
        case TAG_FALSE:
            return Value(false);
        case TAG_TRUE:
            return Value(true);
        case TAG_INT:
            return Value(r.zigzag());
        case TAG_FLOAT:
            return Value(r.f64());
        case TAG_DECIMAL: {
            const std::uint8_t scale = r.u8();
            std::array<std::uint8_t, 16> mantissa{};
            std::memcpy(mantissa.data(), r.take(16), 16);
            try {
                return Value(Decimal::from_bytes(mantissa, scale));
            } catch (const std::out_of_range&) {
                throw ProtocolError("decimal out of range");
            }
        }
        case TAG_TEXT:
            return Value(r.text());
        case TAG_BYTES:
            return Value(r.blob());
        case TAG_UUID: {
            Uuid u;
            std::memcpy(u.bytes.data(), r.take(16), 16);
            return Value(u);
        }
        case TAG_TIMESTAMP:
            return Value(timestamp_from_micros(r.zigzag()));
        case TAG_DATE: {
            const std::int64_t days = r.zigzag();
            if (days < std::numeric_limits<std::int32_t>::min() || days > std::numeric_limits<std::int32_t>::max()) {
                throw ProtocolError("date out of range");
            }
            return Value(Date{static_cast<std::int32_t>(days)});
        }
        case TAG_JSON: {
            std::string text = r.text();
            try {
                return Value(Json(std::move(text)));
            } catch (const std::invalid_argument&) {
                throw ProtocolError("invalid JSON");
            }
        }
        case TAG_LIST: {
            r.enter();
            Value::List items = get_list(r, get_value);
            r.leave();
            return Value(std::move(items));
        }
        default:
            throw ProtocolError("unknown value tag");
    }
}

void put_type(Writer& w, const Type& t) {
    w.u8(t.tag);
    if (t.tag == 11) {
        if (!t.of) {
            throw std::invalid_argument("a list type without the type of its items");
        }
        w.enter();
        put_type(w, *t.of);
        w.leave();
    } else if (t.tag == 12) {
        w.u8(t.precision);
        w.u8(t.scale);
    } else if (t.tag < 1 || t.tag > 10) {
        throw std::invalid_argument("no type has the tag " + std::to_string(t.tag));
    }
}

Type get_type(Reader& r) {
    const std::uint8_t tag = r.u8();
    if (tag >= 1 && tag <= 10) {
        Type t;
        t.tag = tag;
        return t;
    }
    if (tag == 11) {
        r.enter();
        Type of = get_type(r);
        r.leave();
        return Type::list(of);
    }
    if (tag == 12) {
        const std::uint8_t precision = r.u8();
        const std::uint8_t scale = r.u8();
        if (scale > precision || scale > Decimal::MAX_SCALE) {
            throw ProtocolError("decimal precision and scale do not fit");
        }
        return Type::decimal(precision, scale);
    }
    throw ProtocolError("unknown type tag");
}

// ------------------------------------------------------------- expressions

namespace {

void put_exprs(Writer& w, const std::vector<ast::ExprPtr>& exprs) {
    w.varint(exprs.size());
    for (const ast::ExprPtr& e : exprs) {
        put_expr(w, *e);
    }
}

std::vector<ast::ExprPtr> get_exprs(Reader& r) {
    return get_list(r, get_expr);
}

void put_opt_expr(Writer& w, const ast::ExprPtr& e) {
    w.flag(e != nullptr);
    if (e) {
        put_expr(w, *e);
    }
}

ast::ExprPtr get_opt_expr(Reader& r) {
    return r.flag() ? get_expr(r) : nullptr;
}

ast::ExprPtr make(ast::Expr e) {
    return std::make_shared<const ast::Expr>(std::move(e));
}

ast::QueryPtr make_query(ast::QuerySpec q) {
    return std::make_shared<const ast::QuerySpec>(std::move(q));
}

bool known_func(std::uint16_t number) {
    for (const auto& [func, name] : FUNCTIONS) {
        if (static_cast<std::uint16_t>(func) == number) {
            return true;
        }
    }
    return false;
}

}  // namespace

void put_expr(Writer& w, const ast::Expr& e) {
    struct Visitor {
        Writer& w;
        void operator()(const ast::Lit& n) const {
            w.u8(1);
            put_value(w, n.value);
        }
        void operator()(const ast::Column& n) const {
            w.u8(2);
            w.opt_text(n.table);
            w.text(n.name);
        }
        void operator()(const ast::Excluded& n) const {
            w.u8(3);
            w.text(n.name);
        }
        void operator()(const ast::Old& n) const {
            w.u8(4);
            w.text(n.name);
        }
        void operator()(const ast::Depth&) const { w.u8(5); }
        void operator()(const ast::Rank&) const { w.u8(6); }
        void operator()(const ast::Not& n) const {
            w.u8(7);
            put_expr(w, *n.expr);
        }
        void operator()(const ast::And& n) const {
            w.u8(8);
            put_exprs(w, n.parts);
        }
        void operator()(const ast::Or& n) const {
            w.u8(9);
            put_exprs(w, n.parts);
        }
        void operator()(const ast::Cmp& n) const {
            w.u8(10);
            w.u8(static_cast<std::uint8_t>(n.op));
            put_expr(w, *n.left);
            put_expr(w, *n.right);
        }
        void operator()(const ast::IsNull& n) const {
            w.u8(11);
            w.flag(n.negated);
            put_expr(w, *n.expr);
        }
        void operator()(const ast::In& n) const {
            w.u8(12);
            w.flag(n.negated);
            put_expr(w, *n.expr);
            put_expr(w, *n.list);
        }
        void operator()(const ast::Like& n) const {
            w.u8(13);
            w.flag(n.case_insensitive);
            w.flag(n.negated);
            put_expr(w, *n.expr);
            put_expr(w, *n.pattern);
        }
        void operator()(const ast::Arith& n) const {
            w.u8(14);
            w.u8(static_cast<std::uint8_t>(n.op));
            put_expr(w, *n.left);
            put_expr(w, *n.right);
        }
        void operator()(const ast::Neg& n) const {
            w.u8(15);
            put_expr(w, *n.expr);
        }
        void operator()(const ast::Call& n) const {
            w.u8(16);
            w.u16(static_cast<std::uint16_t>(n.func));
            put_exprs(w, n.args);
        }
        void operator()(const ast::Case& n) const {
            w.u8(17);
            w.varint(n.branches.size());
            for (const auto& [condition, value] : n.branches) {
                put_expr(w, *condition);
                put_expr(w, *value);
            }
            put_opt_expr(w, n.otherwise);
        }
        void operator()(const ast::Cast& n) const {
            w.u8(18);
            w.flag(n.lenient);
            put_type(w, n.to);
            put_expr(w, *n.expr);
        }
        void operator()(const ast::ListOf& n) const {
            w.u8(19);
            put_exprs(w, n.items);
        }
        void operator()(const ast::Agg& n) const {
            w.u8(20);
            w.u8(static_cast<std::uint8_t>(n.func));
            w.flag(n.distinct);
            put_opt_expr(w, n.arg);
            put_opt_expr(w, n.filter);
        }
        void operator()(const ast::Subquery& n) const {
            w.u8(21);
            w.u8(static_cast<std::uint8_t>(n.kind));
            put_query(w, *n.query);
        }
        void operator()(const ast::Param& n) const {
            w.u8(22);
            w.varint(n.n);
        }
    };
    w.enter();
    std::visit(Visitor{w}, e.node);
    w.leave();
}

ast::ExprPtr get_expr(Reader& r) {
    r.enter();
    ast::ExprPtr e;
    switch (r.u8()) {
        case 1:
            e = make({ast::Lit{get_value(r)}});
            break;
        case 2: {
            std::optional<std::string> table = r.opt_text();
            e = make({ast::Column{std::move(table), r.text()}});
            break;
        }
        case 3:
            e = make({ast::Excluded{r.text()}});
            break;
        case 4:
            e = make({ast::Old{r.text()}});
            break;
        case 5:
            e = make({ast::Depth{}});
            break;
        case 6:
            e = make({ast::Rank{}});
            break;
        case 7:
            e = make({ast::Not{get_expr(r)}});
            break;
        case 8:
            e = make({ast::And{get_exprs(r)}});
            break;
        case 9:
            e = make({ast::Or{get_exprs(r)}});
            break;
        case 10: {
            const auto op = get_enum<CmpOp>(r.u8(), 8, "comparison");
            ast::ExprPtr left = get_expr(r);
            e = make({ast::Cmp{op, std::move(left), get_expr(r)}});
            break;
        }
        case 11: {
            const bool negated = r.flag();
            e = make({ast::IsNull{get_expr(r), negated}});
            break;
        }
        case 12: {
            const bool negated = r.flag();
            ast::ExprPtr expr = get_expr(r);
            e = make({ast::In{std::move(expr), get_expr(r), negated}});
            break;
        }
        case 13: {
            const bool case_insensitive = r.flag();
            const bool negated = r.flag();
            ast::ExprPtr expr = get_expr(r);
            e = make({ast::Like{std::move(expr), get_expr(r), case_insensitive, negated}});
            break;
        }
        case 14: {
            const auto op = get_enum<ArithOp>(r.u8(), 5, "operator");
            ast::ExprPtr left = get_expr(r);
            e = make({ast::Arith{op, std::move(left), get_expr(r)}});
            break;
        }
        case 15:
            e = make({ast::Neg{get_expr(r)}});
            break;
        case 16: {
            const std::uint16_t number = r.u16();
            if (!known_func(number)) {
                throw ProtocolError("unknown function");
            }
            e = make({ast::Call{static_cast<Func>(number), get_exprs(r)}});
            break;
        }
        case 17: {
            const std::size_t n = r.count();
            std::vector<std::pair<ast::ExprPtr, ast::ExprPtr>> branches;
            for (std::size_t i = 0; i < n; ++i) {
                ast::ExprPtr condition = get_expr(r);
                branches.emplace_back(std::move(condition), get_expr(r));
            }
            e = make({ast::Case{std::move(branches), get_opt_expr(r)}});
            break;
        }
        case 18: {
            const bool lenient = r.flag();
            Type to = get_type(r);
            e = make({ast::Cast{get_expr(r), std::move(to), lenient}});
            break;
        }
        case 19:
            e = make({ast::ListOf{get_exprs(r)}});
            break;
        case 20: {
            const auto func = get_enum<AggFunc>(r.u8(), 8, "aggregate");
            const bool distinct = r.flag();
            ast::ExprPtr arg = get_opt_expr(r);
            e = make({ast::Agg{func, std::move(arg), get_opt_expr(r), distinct}});
            break;
        }
        case 21: {
            const auto kind = get_enum<SubqueryKind>(r.u8(), 3, "subquery kind");
            e = make({ast::Subquery{make_query(get_query(r)), kind}});
            break;
        }
        case 22: {
            const std::uint64_t n = r.varint();
            if (n > 0xFFFFFFFFu) throw ProtocolError("a parameter's number does not fit 32 bits");
            e = make({ast::Param{static_cast<std::uint32_t>(n)}});
            break;
        }
        default:
            throw ProtocolError("unknown expression tag");
    }
    r.leave();
    return e;
}

// ----------------------------------------------------------------- queries

namespace {

void put_select(Writer& w, const ast::Select& s) {
    w.text(s.name);
    put_expr(w, *s.expr);
}

ast::Select get_select(Reader& r) {
    std::string name = r.text();
    return ast::Select{std::move(name), get_expr(r)};
}

void put_selects(Writer& w, const std::vector<ast::Select>& items) {
    put_list(w, items, put_select);
}

std::vector<ast::Select> get_selects(Reader& r) {
    return get_list(r, get_select);
}

void put_bound(Writer& w, const ast::BoundSpec& b) {
    w.u8(static_cast<std::uint8_t>(b.kind));
    if (b.kind != ast::BoundSpec::Kind::Unbounded) {
        put_exprs(w, b.values);
    }
}

ast::BoundSpec get_bound(Reader& r) {
    const std::uint8_t kind = r.u8();
    if (kind == 0) {
        return ast::BoundSpec{};
    }
    if (kind == 1 || kind == 2) {
        return ast::BoundSpec{static_cast<ast::BoundSpec::Kind>(kind), get_exprs(r)};
    }
    throw ProtocolError("unknown bound");
}

void put_range(Writer& w, const ast::KeyRangeSpec& k) {
    put_bound(w, k.lower);
    put_bound(w, k.upper);
    w.flag(k.nulls);
}

ast::KeyRangeSpec get_range(Reader& r) {
    ast::BoundSpec lower = get_bound(r);
    ast::BoundSpec upper = get_bound(r);
    return ast::KeyRangeSpec{std::move(lower), std::move(upper), r.flag()};
}

void put_access(Writer& w, const ast::Access& a) {
    if (const auto* p = std::get_if<ast::Primary>(&a)) {
        w.u8(1);
        w.flag(p->reverse);
        put_list(w, p->ranges, put_range);
    } else if (const auto* i = std::get_if<ast::Index>(&a)) {
        w.u8(2);
        w.text(i->index);
        w.flag(i->reverse);
        put_list(w, i->ranges, put_range);
    } else if (const auto* walk = std::get_if<ast::Walk>(&a)) {
        w.u8(3);
        put_list(w, walk->start, put_exprs);
        w.text(walk->parent);
        w.u8(static_cast<std::uint8_t>(walk->direction));
        w.opt_text(walk->index);
        put_opt_expr(w, walk->prune);
        put_opt_expr(w, walk->stop);
        if (walk->max_depth < 0) {
            throw std::out_of_range(std::to_string(walk->max_depth) + " is not a whole number from 0 to 4294967295");
        }
        w.u32(static_cast<std::uint64_t>(walk->max_depth));
    } else if (std::holds_alternative<ast::Whole>(a)) {
        w.u8(5);
    } else {
        const auto& s = std::get<ast::Search>(a);
        w.u8(4);
        w.text(s.index);
        put_exprs(w, s.prefix);
        put_expr(w, *s.query);
        w.flag(s.match_prefix);
    }
}

ast::Access get_access(Reader& r) {
    switch (r.u8()) {
        case 1: {
            const bool reverse = r.flag();
            return ast::Primary{get_list(r, get_range), reverse};
        }
        case 2: {
            std::string index = r.text();
            const bool reverse = r.flag();
            return ast::Index{std::move(index), get_list(r, get_range), reverse};
        }
        case 3: {
            ast::Walk walk;
            walk.start = get_list(r, get_exprs);
            walk.parent = r.text();
            walk.direction = get_enum<Direction>(r.u8(), 2, "direction");
            walk.index = r.opt_text();
            walk.prune = get_opt_expr(r);
            walk.stop = get_opt_expr(r);
            walk.max_depth = r.u32();
            return walk;
        }
        case 4: {
            ast::Search search;
            search.index = r.text();
            search.prefix = get_exprs(r);
            search.query = get_expr(r);
            search.match_prefix = r.flag();
            return search;
        }
        case 5:
            return ast::Whole{};
        default:
            throw ProtocolError("unknown access");
    }
}

void put_order(Writer& w, const ast::OrderSpec& o) {
    put_expr(w, *o.expr);
    w.flag(o.desc);
    w.u8(!o.nulls_last ? 0 : (*o.nulls_last ? 2 : 1));
}

ast::OrderSpec get_order(Reader& r) {
    ast::OrderSpec o;
    o.expr = get_expr(r);
    o.desc = r.flag();
    switch (r.u8()) {
        case 0:
            break;
        case 1:
            o.nulls_last = false;
            break;
        case 2:
            o.nulls_last = true;
            break;
        default:
            throw ProtocolError("unknown null order");
    }
    return o;
}

void put_assign(Writer& w, const ast::Assign& a) {
    w.text(a.column);
    put_expr(w, *a.value);
}

ast::Assign get_assign(Reader& r) {
    std::string column = r.text();
    return ast::Assign{std::move(column), get_expr(r)};
}

}  // namespace

void put_query(Writer& w, const ast::QuerySpec& q) {
    w.enter();
    w.text(q.table);
    w.opt_text(q.alias);
    put_access(w, q.access);
    put_list(w, q.joins, [](Writer& w, const ast::JoinSpec& j) {
        w.u8(static_cast<std::uint8_t>(j.kind));
        put_query(w, *j.query);
    });
    w.flag(q.unnest.has_value());
    if (q.unnest) {
        put_select(w, *q.unnest);
    }
    put_opt_expr(w, q.filter);
    put_exprs(w, q.group_by);
    put_opt_expr(w, q.having);
    put_list(w, q.order_by, put_order);
    w.count(q.offset);
    w.flag(q.limit.has_value());
    if (q.limit) {
        w.count(*q.limit);
    }
    put_selects(w, q.select);
    w.flag(q.distinct);
    w.flag(q.with_total);
    w.leave();
}

ast::QuerySpec get_query(Reader& r) {
    r.enter();
    ast::QuerySpec q;
    q.table = r.text();
    q.alias = r.opt_text();
    q.access = get_access(r);
    q.joins = get_list(r, [](Reader& r) {
        const auto kind = get_enum<JoinKind>(r.u8(), 2, "join kind");
        return ast::JoinSpec{kind, make_query(get_query(r))};
    });
    if (r.flag()) {
        q.unnest = get_select(r);
    }
    q.filter = get_opt_expr(r);
    q.group_by = get_exprs(r);
    q.having = get_opt_expr(r);
    q.order_by = get_list(r, get_order);
    q.offset = r.count64();
    if (r.flag()) {
        q.limit = r.count64();
    }
    q.select = get_selects(r);
    q.distinct = r.flag();
    q.with_total = r.flag();
    r.leave();
    return q;
}

void put_insert(Writer& w, const ast::InsertSpec& i) {
    w.text(i.table);
    w.texts(i.columns);
    if (i.query) {
        w.u8(1);
        put_query(w, *i.query);
    } else {
        w.u8(0);
        put_list(w, i.rows, put_exprs);
    }
    const ast::OnConflictSpec& c = i.on_conflict;
    switch (c.kind) {
        case ast::OnConflictSpec::Kind::Fail:
            w.u8(0);
            break;
        case ast::OnConflictSpec::Kind::DoNothing:
            w.u8(1);
            w.opt_text(c.target);
            break;
        case ast::OnConflictSpec::Kind::DoUpdate:
            if (!c.target) {
                throw std::invalid_argument("an upsert must name the unique index it updates on");
            }
            w.u8(2);
            w.text(*c.target);
            put_list(w, c.set, put_assign);
            put_opt_expr(w, c.filter);
            break;
        default:
            throw std::invalid_argument("no conflict action has the tag " + std::to_string(static_cast<int>(c.kind)));
    }
    put_selects(w, i.returning);
}

ast::InsertSpec get_insert(Reader& r) {
    ast::InsertSpec i;
    i.table = r.text();
    i.columns = r.texts();
    switch (r.u8()) {
        case 0:
            i.rows = get_list(r, get_exprs);
            break;
        case 1:
            i.query = make_query(get_query(r));
            break;
        default:
            throw ProtocolError("unknown insert source");
    }
    switch (r.u8()) {
        case 0:
            break;
        case 1:
            i.on_conflict.kind = ast::OnConflictSpec::Kind::DoNothing;
            i.on_conflict.target = r.opt_text();
            break;
        case 2:
            i.on_conflict.kind = ast::OnConflictSpec::Kind::DoUpdate;
            i.on_conflict.target = r.text();
            i.on_conflict.set = get_list(r, get_assign);
            i.on_conflict.filter = get_opt_expr(r);
            break;
        default:
            throw ProtocolError("unknown conflict action");
    }
    i.returning = get_selects(r);
    return i;
}

void put_update(Writer& w, const ast::UpdateSpec& u) {
    put_query(w, u.rows);
    put_list(w, u.set, put_assign);
    put_selects(w, u.returning);
}

ast::UpdateSpec get_update(Reader& r) {
    ast::UpdateSpec u;
    u.rows = get_query(r);
    u.set = get_list(r, get_assign);
    u.returning = get_selects(r);
    return u;
}

void put_delete(Writer& w, const ast::DeleteSpec& d) {
    put_query(w, d.rows);
    put_selects(w, d.returning);
}

ast::DeleteSpec get_delete(Reader& r) {
    ast::DeleteSpec d;
    d.rows = get_query(r);
    d.returning = get_selects(r);
    return d;
}

// ------------------------------------------------------------------ schema

// A column ends in a byte of flags (from version 5): bit 0 is
// `auto_increment`, bit 1 a `keep_start` that follows as a varint. A
// column without `keep_start` is the byte it was in version 2, 0 or 1.
constexpr std::uint8_t COLUMN_AUTO_INCREMENT = 1;
constexpr std::uint8_t COLUMN_KEEP_START = 2;

void put_column(Writer& w, const ast::ColumnSpec& c) {
    w.text(c.name);
    put_type(w, c.type);
    w.flag(c.nullable);
    put_opt_expr(w, c.default_value);
    w.u8((c.auto_increment ? COLUMN_AUTO_INCREMENT : 0) | (c.keep_start > 0 ? COLUMN_KEEP_START : 0));
    if (c.keep_start > 0) {
        w.varint(c.keep_start);
    }
}

ast::ColumnSpec get_column(Reader& r) {
    ast::ColumnSpec c;
    c.name = r.text();
    c.type = get_type(r);
    c.nullable = r.flag();
    c.default_value = get_opt_expr(r);
    std::uint8_t flags = r.u8();
    if ((flags & ~(COLUMN_AUTO_INCREMENT | COLUMN_KEEP_START)) != 0) {
        throw ProtocolError("a column has a setting this version does not know");
    }
    c.auto_increment = (flags & COLUMN_AUTO_INCREMENT) != 0;
    if ((flags & COLUMN_KEEP_START) != 0) {
        std::uint64_t bytes = r.varint();
        if (bytes == 0 || bytes > std::numeric_limits<std::uint32_t>::max()) {
            throw ProtocolError("a column keeps a start of no length, or of too great a one");
        }
        c.keep_start = static_cast<std::uint32_t>(bytes);
    }
    return c;
}

void put_index(Writer& w, const ast::IndexSpec& i) {
    w.text(i.name);
    put_list(w, i.keys, [](Writer& w, const ast::IndexKey& k) {
        put_expr(w, *k.expr);
        w.flag(k.desc);
        w.flag(k.each);
    });
    w.flag(i.unique);
    put_opt_expr(w, i.filter);
    if (i.summary) {
        if (i.text_config) {
            throw std::invalid_argument("an index is either a summary or a full-text index, not both");
        }
        w.u8(2);
        w.texts(i.summary->names);
        put_list(w, i.summary->totals, [](Writer& w, const ast::Total& t) {
            w.text(t.name);
            put_expr(w, *t.expr);
        });
    } else if (!i.text_config) {
        w.u8(0);
    } else {
        w.u8(1);
        w.u8(static_cast<std::uint8_t>(*i.text_config));
        put_list(w, i.text_fields, [](Writer& w, const ast::TextField& f) {
            put_expr(w, *f.expr);
            w.f64(f.weight);
        });
    }
}

ast::IndexSpec get_index(Reader& r) {
    ast::IndexSpec i;
    i.name = r.text();
    i.keys = get_list(r, [](Reader& r) {
        ast::IndexKey k;
        k.expr = get_expr(r);
        k.desc = r.flag();
        k.each = r.flag();
        return k;
    });
    i.unique = r.flag();
    i.filter = get_opt_expr(r);
    switch (r.u8()) {
        case 0:
            break;
        case 1:
            i.text_config = get_enum<TextConfig>(r.u8(), 2, "text config");
            i.text_fields = get_list(r, [](Reader& r) {
                ast::TextField f;
                f.expr = get_expr(r);
                f.weight = r.f64();
                return f;
            });
            break;
        case 2: {
            ast::Summary summary;
            summary.names = r.texts();
            summary.totals = get_list(r, [](Reader& r) {
                ast::Total t;
                t.name = r.text();
                t.expr = get_expr(r);
                return t;
            });
            i.summary = std::move(summary);
            break;
        }
        default:
            throw ProtocolError("unknown index kind");
    }
    return i;
}

void put_table(Writer& w, const ast::TableSpec& t) {
    w.text(t.name);
    put_list(w, t.columns, put_column);
    w.texts(t.primary_key);
    put_list(w, t.indexes, put_index);
    put_list(w, t.foreign_keys, [](Writer& w, const ast::ForeignKey& fk) {
        w.text(fk.name);
        w.texts(fk.columns);
        w.text(fk.ref_table);
        w.texts(fk.ref_columns);
        w.u8(static_cast<std::uint8_t>(fk.on_delete));
    });
    put_list(w, t.checks, [](Writer& w, const ast::Check& c) {
        w.text(c.name);
        put_expr(w, *c.expr);
    });
    w.flag(t.is_volatile);
}

ast::TableSpec get_table(Reader& r) {
    ast::TableSpec t;
    t.name = r.text();
    t.columns = get_list(r, get_column);
    t.primary_key = r.texts();
    t.indexes = get_list(r, get_index);
    t.foreign_keys = get_list(r, [](Reader& r) {
        ast::ForeignKey fk;
        fk.name = r.text();
        fk.columns = r.texts();
        fk.ref_table = r.text();
        fk.ref_columns = r.texts();
        fk.on_delete = get_enum<OnDelete>(r.u8(), 3, "delete action");
        return fk;
    });
    t.checks = get_list(r, [](Reader& r) {
        ast::Check c;
        c.name = r.text();
        c.expr = get_expr(r);
        return c;
    });
    t.is_volatile = r.flag();
    return t;
}

// ---------------------------------------------------------------- messages

DbError get_error(Reader& r) {
    const ErrorCode code = error_code_from_wire(r.u8());
    std::string message = r.text();
    std::optional<std::string> constraint = r.opt_text();
    std::optional<std::string> table = r.opt_text();
    return DbError(code, std::move(message), std::move(constraint), std::move(table));
}

namespace {

void put_ddl(Writer& w, const request::Ddl& ddl) {
    w.u8(ddl.change.index() + 1);
    struct Visitor {
        Writer& w;
        void operator()(const request::CreateTable& c) const {
            put_table(w, c.table);
            w.flag(c.if_not_exists);
        }
        void operator()(const request::DropTable& c) const {
            w.text(c.name);
            w.flag(c.if_exists);
        }
        void operator()(const request::AddColumn& c) const {
            w.text(c.table);
            put_column(w, c.column);
            w.flag(c.if_not_exists);
        }
        void operator()(const request::DropColumn& c) const {
            w.text(c.table);
            w.text(c.column);
            w.flag(c.if_exists);
        }
        void operator()(const request::CreateIndex& c) const {
            w.text(c.table);
            put_index(w, c.index);
            w.flag(c.if_not_exists);
        }
        void operator()(const request::DropIndex& c) const {
            w.text(c.table);
            w.text(c.index);
            w.flag(c.if_exists);
        }
    };
    std::visit(Visitor{w}, ddl.change);
}

void put_admin(Writer& w, const request::Admin& admin) {
    w.u8(admin.action.index() + 1);
    struct Visitor {
        Writer& w;
        void operator()(const request::CreateDatabase& a) const {
            w.text(a.name);
            w.text(a.password);
            w.flag(a.if_not_exists);
        }
        void operator()(const request::DropDatabase& a) const {
            w.text(a.name);
            w.flag(a.if_exists);
        }
        void operator()(const request::SetPassword& a) const {
            w.text(a.name);
            w.text(a.password);
        }
        void operator()(const request::ListDatabases&) const {}
        void operator()(const request::Checkpoint&) const {}
        void operator()(const request::Check&) const {}
        void operator()(const request::Stats&) const {}
        void operator()(const request::Dump& a) const { w.texts(a.databases); }
        void operator()(const request::RestoreBegin& a) const { w.flag(a.replace); }
        void operator()(const request::RestoreChunk& a) const { w.blob(a.chunk); }
        void operator()(const request::RestoreEnd&) const {}
        void operator()(const request::CreateRole& a) const {
            w.text(a.name);
            w.text(a.password);
            w.flag(a.if_not_exists);
        }
        void operator()(const request::DropRole& a) const {
            w.text(a.name);
            w.flag(a.if_exists);
        }
        void operator()(const request::SetRolePassword& a) const {
            w.text(a.name);
            w.text(a.password);
        }
        void operator()(const request::Grant& a) const {
            w.text(a.role);
            w.opt_text(a.table);
            w.u8(a.rights.bits);
        }
        void operator()(const request::Revoke& a) const {
            w.text(a.role);
            w.opt_text(a.table);
            w.u8(a.rights.bits);
        }
        void operator()(const request::ListRoles&) const {}
        void operator()(const request::Base& a) const { w.texts(a.databases); }
        void operator()(const request::Archive& a) const {
            w.text(a.history);
            w.flag(a.commits);
        }
        void operator()(const request::Recover& a) const {
            w.text(a.from);
            w.u8(static_cast<std::uint8_t>(a.to.kind));
            switch (a.to.kind) {
                case Moment::Kind::End:
                    break;
                case Moment::Kind::Time:
                    w.zigzag(a.to.micros);
                    break;
                case Moment::Kind::Position:
                    w.varint(a.to.generation);
                    w.varint(a.to.offset);
                    break;
            }
            w.text(a.target);
            w.flag(a.replace);
            w.text(a.password);
        }
        void operator()(const request::Hold& a) const { w.text(a.name); }
        void operator()(const request::Attach& a) const {
            w.text(a.name);
            w.flag(a.force);
        }
        void operator()(const request::Detach& a) const { w.text(a.name); }
        void operator()(const request::CreateSharded& a) const {
            w.text(a.name);
            w.text(a.password);
            w.varint(a.shards);
            w.flag(a.if_not_exists);
        }
        void operator()(const request::ShardDatabase& a) const {
            w.text(a.name);
            w.varint(a.shards);
            w.varint(a.tables.size());
            for (const auto& [table, columns] : a.tables) {
                w.text(table);
                w.texts(columns);
            }
        }
    };
    std::visit(Visitor{w}, admin.action);
}

// Which of a sharded database's requests `Shard` carries, after its tag.
constexpr std::uint8_t SHARD_MAP = 1;
constexpr std::uint8_t SHARD_CREATE_TABLE = 2;
constexpr std::uint8_t SHARD_BEGIN = 6;
constexpr std::uint8_t SHARD_SEAL = 7;
constexpr std::uint8_t SHARD_COMMIT = 8;
constexpr std::uint8_t SHARD_BEGIN_WITH = 13;

void put_request(Writer& w, const Request& request);

/// A request inside another: one the request holds, which must be there.
/// It adds no level to the expressions' depth: the server counts requests
/// held in requests apart from expressions, as the Rust codec does, so an
/// expression as deep as may be sent alone may be sent inside a request too.
void put_inner(Writer& w, const RequestPtr& inner) {
    if (!inner) {
        throw std::invalid_argument("a request that holds another was made without it");
    }
    put_request(w, inner->request);
}

void put_request(Writer& w, const Request& request) {
    w.u8(request.index() + 1);
    struct Visitor {
        Writer& w;
        void operator()(const request::Hello& r) const {
            w.u32(r.version);
            w.text(r.database);
            w.text(r.password);
            w.text(r.client);
        }
        void operator()(const request::Ping&) const {}
        void operator()(const request::Begin& r) const {
            w.u8(static_cast<std::uint8_t>(r.txn));
            w.count(r.lock_wait_ms);
        }
        void operator()(const request::Commit&) const {}
        void operator()(const request::Rollback&) const {}
        void operator()(const request::Savepoint& r) const { w.text(r.name); }
        void operator()(const request::RollbackTo& r) const { w.text(r.name); }
        void operator()(const request::Release& r) const { w.text(r.name); }
        void operator()(const request::Query& r) const { put_query(w, r.query); }
        void operator()(const request::Insert& r) const { put_insert(w, r.insert); }
        void operator()(const request::Update& r) const { put_update(w, r.update); }
        void operator()(const request::Delete& r) const { put_delete(w, r.del); }
        void operator()(const request::Ddl& r) const { put_ddl(w, r); }
        void operator()(const request::Describe&) const {}
        void operator()(const request::Lock& r) const {
            w.text(r.name);
            w.count(r.wait_ms);
        }
        void operator()(const request::Unlock& r) const { w.text(r.name); }
        void operator()(const request::Now&) const {}
        void operator()(const request::Admin& r) const { put_admin(w, r); }
        void operator()(const request::Prepared& r) const {
            w.varint(r.id);
            w.flag(r.statement != nullptr);
            if (r.statement) put_inner(w, r.statement);
            w.varint(r.params.size());
            for (const Value& v : r.params) put_value(w, v);
        }
        void operator()(const request::BeginWith& r) const {
            w.u8(static_cast<std::uint8_t>(r.kind));
            w.count(r.lock_wait_ms);
            put_inner(w, r.statement);
        }
        void operator()(const request::Batch& r) const {
            w.varint(r.items.size());
            for (const request::BatchItem& item : r.items) {
                put_inner(w, item.statement);
                w.flag(item.expect.has_value());
                if (item.expect) w.varint(*item.expect);
            }
        }
        void operator()(const request::Explain& r) const { put_inner(w, r.statement); }
        void operator()(const request::Shard& r) const {
            if (std::holds_alternative<request::Shard::Map>(r.asked)) {
                w.u8(SHARD_MAP);
                return;
            }
            if (const auto* begin = std::get_if<request::Shard::Begin>(&r.asked)) {
                w.u8(SHARD_BEGIN);
                w.flag(begin->at.has_value());
                if (begin->at) w.zigzag(*begin->at);
                return;
            }
            if (const auto* begin = std::get_if<request::Shard::BeginWith>(&r.asked)) {
                w.u8(SHARD_BEGIN_WITH);
                w.flag(begin->at.has_value());
                if (begin->at) w.zigzag(*begin->at);
                w.flag(begin->statement != nullptr);
                if (begin->statement) put_inner(w, begin->statement);
                return;
            }
            if (std::holds_alternative<request::Shard::Seal>(r.asked)) {
                w.u8(SHARD_SEAL);
                return;
            }
            if (const auto* commit = std::get_if<request::Shard::Commit>(&r.asked)) {
                w.u8(SHARD_COMMIT);
                w.varint(commit->parts.size());
                for (const auto& [shard, ticket] : commit->parts) {
                    w.varint(shard);
                    w.blob(ticket);
                }
                return;
            }
            const request::Shard::CreateTable& create = std::get<request::Shard::CreateTable>(r.asked);
            w.u8(SHARD_CREATE_TABLE);
            put_table(w, create.table);
            w.varint(create.key);
            w.flag(create.if_not_exists);
        }
    };
    std::visit(Visitor{w}, request);
}

}  // namespace

RequestPtr boxed(Request request) {
    return std::make_shared<const Boxed>(Boxed{std::move(request)});
}

Bytes encode_request(const Request& request, std::uint64_t timeout_ms) {
    Writer w;
    w.varint(timeout_ms);
    put_request(w, request);
    return std::move(w.buf);
}

Response decode_response(const std::uint8_t* frame, std::size_t len) {
    Reader r(frame, len);
    Response out;
    switch (r.u8()) {
        case 1:
            out = response::Ok{};
            break;
        case 2: {
            response::Hello hello;
            hello.version = r.u32();
            hello.server = r.text();
            out = std::move(hello);
            break;
        }
        case 3: {
            response::Rows rows;
            rows.more = r.flag();
            rows.rows.columns = r.texts();
            rows.rows.affected = r.varint();
            if (r.flag()) {
                rows.rows.total = r.varint();
            }
            const std::uint64_t n = r.varint();
            const std::size_t width = rows.rows.columns.size();
            for (std::uint64_t i = 0; i < n; ++i) {
                // A row of no columns takes no bytes, so its count cannot
                // be checked against the frame.
                if (width == 0 && i >= 1'000'000) {
                    throw ProtocolError("too many empty rows");
                }
                std::vector<Value> row;
                for (std::size_t c = 0; c < width; ++c) {
                    row.push_back(get_value(r));
                }
                rows.rows.rows.push_back(std::move(row));
            }
            out = std::move(rows);
            break;
        }
        case 4:
            out = response::Tables{get_list(r, get_table)};
            break;
        case 5:
            out = response::Flag{r.flag()};
            break;
        case 6:
            out = response::Time{r.zigzag()};
            break;
        case 7:
            out = response::Names{r.texts()};
            break;
        case 8:
            out = response::Text{r.text()};
            break;
        case 9:
            out = response::Chunk{r.blob()};
            break;
        case 10:
            out = response::Error{get_error(r)};
            break;
        default:
            throw ProtocolError("unknown response");
    }
    r.finish();
    return out;
}

}  // namespace hoie::database::codec
