// The builders say what the Rust client's builders say.
//
// Each request here is written with this client's builders the way
// protocol/tests/vectors.rs writes it with the Rust ones, and must come
// out as the same bytes: so `Query::table(..).planned().filter(..).filter(..)`,
// `KeyRange::within`, `returning` and the rest mean the same in both.

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

#include "check.hpp"
#include "describe.hpp"
#include "hoie/database/builders.hpp"
#include "hoie/database/client.hpp"
#include "hoie/database/codec.hpp"
#include "summary.hpp"

using namespace hoie::database;
namespace rq = hoie::database::codec::request;
using tjson::Node;

namespace {

const Node& vector_named(const std::string& name) {
    static const std::map<std::string, const Node*> by_name = [] {
        std::map<std::string, const Node*> m;
        for (const Node& v : describe::fixtures()["vectors"].items()) m[v["name"].text()] = &v;
        return m;
    }();
    auto at = by_name.find(name);
    if (at == by_name.end()) check::fail("no vector named " + name);
    return *at->second;
}

void same(const std::string& name, const codec::Request& request) {
    const std::string full = "request." + name;
    const Node& v = vector_named(full);
    CHECK_EQ(tjson::hex(codec::encode_request(request, v["timeout_ms"].unsigned_integer())), v["hex"].text());
}

void query(const std::string& name, const Query& q) {
    check::part(name, [&] { same("query." + name, rq::Query{q.spec()}); });
}

std::string bytes_of(const Expr& e) {
    codec::Writer w;
    codec::put_expr(w, *e.node());
    return tjson::hex(w.buf);
}

Uuid ones() {
    Uuid u;
    u.bytes.fill(1);
    return u;
}

Query sample_query() {
    return Query::table("mails")
        .alias("m")
        .index("mails_user_date", KeyRange::within({ones()}, Bound::unbounded(), Bound::excluded({5})))
        .reverse()
        .join(Query::table("map").alias("x").key({col("m.user_id"), "INBOX", col("m.mail_id")}))
        .left_join(Query::table("users").alias("u").key({col("m.user_id")}).limit(1))
        .each("address", col("to").json_pluck("address"))
        .filter(col("expunged").eq(false).and_(col("subject").ilike("%hi%")).and_(col("cc").is_null().not_()))
        .filter(any({col("a").in_list(Value::List{1, 2}), exists(Query::table("t").key({col("m.id")}))}))
        .group_by({col("user_id")})
        .having(count().gt(1))
        .order_by(col("date").desc().nulls_last())
        .order_by(max(col("date")).filter(col("read").eq(false)))
        .offset(3)
        .limit(10)
        .select("n", count().distinct())
        .select("score", when(col("x").gt(1), col("x") * 2 + 1, null()).cast(Type::Float))
        .select("j", col("doc").json_text({"a", 0}))
        .select("s", scalar(Query::table("t").planned().select("m", max(col("v")))))
        .distinct()
        .with_total();
}

TableDef sample_table() {
    return TableDef("users")
        .column(ColumnDef("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef("email", Type::Text).nullable())
        .column(ColumnDef("n", Type::Int).auto_increment())
        .column(ColumnDef("amount", Type::decimal(15, 2)).default_(0))
        .column(ColumnDef("ratio", Type::Decimal).nullable())
        .column(ColumnDef("tags", Type::list(Type::Text)).default_(Value::List{}))
        .column(ColumnDef("grid", Type::list(Type::list(Type::Int))).nullable())
        .column(ColumnDef("at", Type::Timestamp).default_now())
        .column(ColumnDef("day", Type::Date).nullable())
        .column(ColumnDef("flag", Type::Bool).default_(false))
        .column(ColumnDef("score", Type::Float).default_(1.5))
        .column(ColumnDef("blob", Type::Bytes).nullable())
        .column(ColumnDef("doc", Type::Json).nullable())
        .column(ColumnDef("account", Type::Uuid).nullable())
        .column(ColumnDef("body", Type::Text).nullable().keep_start(256))
        .column(ColumnDef("note", Type::Bytes).keep_start(1024).default_(Bytes{}))
        .primary_key({"id"})
        .unique("users_n", {"n"})
        .index(IndexDef("users_email").on_expr(col("email").lower()).unique().filter(col("email").is_not_null()))
        .index(IndexDef("users_tags").on({"id"}).on_each(col("tags")).on_desc("at"))
        .index(IndexDef("users_text").on({"id"}).full_text(TextConfig::English, {{col("email"), 1.0}, {col("doc").json_text({"bio"}), 0.4}}))
        .index(IndexDef("users_words").full_text(TextConfig::Simple, {{col("email"), 1.0}}))
        .index(IndexDef("users_totals").summary({}, {{"count", count()}}))
        .index(IndexDef("users_by_tag")
                   .on({"account"})
                   .on_each(col("tags"))
                   .filter(col("flag").eq(false))
                   .summary({"account", "tag"},
                            {{"count", count().filter(col("email").is_not_null())},
                             {"amount", sum(col("amount"))},
                             {"first", min(col("n"))},
                             {"last", max(col("at"))}}))
        .foreign_key({"id"}, "accounts", OnDelete::Cascade)
        .foreign_key({"account"}, "accounts", OnDelete::SetNull)
        .foreign_key_to({"email"}, "addresses", {"address"}, OnDelete::Restrict)
        .check("positive", col("n").ge(0))
        .volatile_();
}

// What Python's tests check at run time, C++ checks when it compiles: a
// JSON path is a list, never a string spread into its letters; a key is
// a list of values; an expression is not a truth value to branch on; a
// pointer is not a value.
template <class T, class = void>
struct JsonTakesText : std::false_type {};
template <class T>
struct JsonTakesText<T, std::void_t<decltype(std::declval<const Expr&>().json(std::declval<T>()))>> : std::true_type {};
template <class T, class = void>
struct KeyTakes : std::false_type {};
template <class T>
struct KeyTakes<T, std::void_t<decltype(std::declval<const Query&>().key(std::declval<T>()))>> : std::true_type {};
static_assert(!JsonTakesText<const char*>::value && !JsonTakesText<std::string>::value && !JsonTakesText<int>::value);
static_assert(JsonTakesText<std::vector<Expr>>::value);
static_assert(!KeyTakes<int>::value && !KeyTakes<const char*>::value && KeyTakes<std::vector<Expr>>::value);
static_assert(!std::is_constructible_v<bool, Expr>);
static_assert(!std::is_constructible_v<Value, int*>);

}  // namespace

TEST(queries) {
    query("table", Query::table("mails").planned());
    query("key", Query::table("mails").key({7}));
    query("keys", Query::table("mails").keys({{1, "a"}, {2, "b"}}));
    query("range", Query::table("mails").range(KeyRange::new_(Bound::excluded({10}), Bound::unbounded())).limit(50));
    query("index", Query::table("mails").index("mails_user_date", KeyRange::eq({ones()})).limit(50));
    query("index_ranges",
          Query::table("mails").index_ranges("mails_user_date", {KeyRange::eq({1}), KeyRange::is({null()}), KeyRange::all(),
                                                                 KeyRange::new_(Bound::included({1, 2}), Bound::excluded({3})).nulls()}));
    query("sample", sample_query());
    query("row", Query::row().select("taken", exists(Query::table("t").key({1}))).select("at", now()));
    query("columns", Query::table("mails").alias("m").planned().columns({"m.subject", "date"}));
    query("ancestors", Query::table("pages").ancestors({{9}}, "parent_id"));
    query("descendants", Query::table("pages")
                             .descendants({{1}, {2}}, "parent_id", "pages_parent")
                             .prune(col("deleted_at").is_null())
                             .stop_at(col("id").eq(9))
                             .max_depth(5)
                             .select("d", depth()));
    query("search", Query::table("mails").search("mails_search", {1}, "hello world").match_prefix().order_by(rank().desc()));
    query("order", Query::table("t").planned().order_by(col("a")).order_by(col("b").desc()).order_by(col("c").asc().nulls_first()).order_by(col("d").desc().nulls_last()));
}

TEST(every_expression) {
    query("every_expression", Query::table("t").planned()
                                  .select("value", val("x"))
                                  .select("column", col("a"))
                                  .select("qualified", col("t.a"))
                                  .select("excluded", excluded("a"))
                                  .select("old", old("a"))
                                  .select("depth", depth())
                                  .select("rank", rank())
                                  .select("not", col("a").not_())
                                  .select("and", all({}))
                                  .select("or", any({col("a"), col("b"), col("c")}))
                                  .select("is_null", col("a").is_null())
                                  .select("is_not_null", col("a").is_not_null())
                                  .select("in", col("a").in_list(Value::List{"x", "y"}))
                                  .select("not_in", col("a").not_in_list(list_of(Query::table("u").planned().columns({"a"}))))
                                  .select("like", col("a").like("a\\%%"))
                                  .select("not_like", col("a").not_like("_"))
                                  .select("ilike", col("a").ilike("%A%"))
                                  .select("neg", -col("a"))
                                  .select("case", case_({{col("a").gt(1), "many"}, {col("a").eq(1), "one"}}))
                                  .select("when", when(col("a").is_null(), 0, col("a")))
                                  .select("cast", col("a").cast(Type::decimal(15, 2)))
                                  .select("try_cast", col("a").try_cast(Type::list(Type::Uuid)))
                                  .select("list", list({col("a"), 1}).lt(list({2, 3})))
                                  .select("count", count())
                                  .select("count_distinct", count().distinct().filter(col("a").gt(0)))
                                  .select("scalar", scalar(Query::table("u").key({col("t.a")}).columns({"b"})))
                                  .select("exists", exists(Query::table("u").key({col("t.a")})))
                                  .select("between", col("a").between(1, 9))
                                  .select("span", now() - minutes(5)));
}

TEST(every_function_and_operator) {
    std::vector<std::pair<long long, std::string>> functions;
    for (const auto& [name, number] : describe::fixtures()["tables"]["functions"].members()) functions.emplace_back(number.integer(), name);
    std::sort(functions.begin(), functions.end());
    Query every = Query::row();
    for (const auto& [number, name] : functions) every = every.select(name, call(static_cast<Func>(number), {col("a")}));
    query("every_function", every);

    every = Query::table("t").planned();
    for (const auto& [op, name] : COMPARISONS) every = every.select(name, Expr(ast::Expr{ast::Cmp{op, col("a").node(), val(1).node()}}));
    for (const auto& [op, name] : ARITHMETIC) every = every.select(name, Expr(ast::Expr{ast::Arith{op, col("a").node(), val(2).node()}}));
    for (const auto& [func, name] : AGGREGATES) every = every.select(name, Expr(ast::Expr{ast::Agg{func, col("a").node(), nullptr, false}}));
    query("every_operator", every);
}

TEST(operators_are_the_methods) {
    Expr a = col("a");
    CHECK_EQ(bytes_of(a + 1), bytes_of(a.add(1)));
    CHECK_EQ(bytes_of(a - 1), bytes_of(a.sub(1)));
    CHECK_EQ(bytes_of(a * 2), bytes_of(a.mul(2)));
    CHECK_EQ(bytes_of(a / 2), bytes_of(a.div(2)));
    CHECK_EQ(bytes_of(a % 2), bytes_of(a.mod(2)));
    CHECK_EQ(bytes_of(!a), bytes_of(a.not_()));
    CHECK_EQ(bytes_of(-a), bytes_of(a.neg()));
    CHECK_EQ(bytes_of(1 - a), bytes_of(val(1).sub(a)));
    CHECK_EQ(bytes_of(seconds(1.5)), bytes_of(val(1'500'000)));
    CHECK_EQ(bytes_of(seconds(-0.0000005)), bytes_of(val(-1)));
    CHECK_EQ(bytes_of(days(1)), bytes_of(val(86'400'000'000)));
    CHECK_EQ(like_escape("50%_\\"), std::string("50\\%\\_\\\\"));
    CHECK_EQ(bytes_of(col("d").json({"device"})), bytes_of(call(Func::JsonGet, {col("d"), "device"})));
}

TEST(a_number_past_its_fields_width_is_refused) {
    auto encode = [](const Query& q) { return codec::encode_request(rq::Query{q.spec()}, 0); };
    Query walk = Query::table("t").ancestors({{1}}, "parent");
    CHECK_THROWS(std::out_of_range, encode(walk.max_depth(-1)));
    CHECK_THROWS(std::out_of_range, encode(walk.max_depth(std::int64_t{1} << 32)));
    encode(walk.max_depth((std::int64_t{1} << 32) - 1));
    CHECK_THROWS(std::out_of_range, encode(Query::table("t").planned().select("x", col("a").cast(Type::decimal(300, 2)))));
    CHECK_THROWS(std::out_of_range, encode(Query::table("t").planned().select("x", col("a") + seconds(1e13))));
    CHECK_THROWS(std::out_of_range, encode(Query::table("t").planned().select("x", col("a") + days(110'000'000))));
    CHECK_THROWS(std::out_of_range, encode(Query::table("t").planned().offset(-1)));
    CHECK_THROWS(std::out_of_range, encode(Query::table("t").planned().limit(-1)));
}

TEST(writes) {
    check::part("upsert", [] {
        same("insert.upsert", rq::Insert{Insert::into("t")
                                             .columns({"a", "b"})
                                             .values({1, now() + seconds(5)})
                                             .values({2, nullptr})
                                             .on_conflict_update(PRIMARY)
                                             .update("b", excluded("b"))
                                             .update_excluded({"a"})
                                             .update_where(col("b").lt(excluded("b")))
                                             .returning({"a"})
                                             .returning_expr("old_b", old("b"))
                                             .spec()});
    });
    check::part("set", [] { same("insert.set", rq::Insert{Insert::into("users").set("username", "ann").set("age", 30).returning({"id", "created"}).spec()}); });
    check::part("from_query", [] {
        same("insert.from_query", rq::Insert{Insert::into("t").columns({"a"}).from_query(Query::table("s").planned().columns({"a"})).on_conflict_do_nothing().spec()});
    });
    check::part("do_nothing_on",
                [] { same("insert.do_nothing_on", rq::Insert{Insert::into("t").set("a", 1).on_conflict_do_nothing_on("t_a").returning_all().spec()}); });
    check::part("empty", [] { same("insert.empty", rq::Insert{Insert::into("t").spec()}); });
    check::part("update rows", [] {
        same("update.rows", rq::Update{Update::rows(sample_query()).set("hits", col("hits") + 1).returning({"hits"}).returning_expr("was", old("hits")).spec()});
    });
    check::part("update key", [] {
        same("update.key", rq::Update{Update::table("auth_codes")
                                          .key({Bytes{1, 2, 3}})
                                          .filter(col("used_at").is_null())
                                          .set("used_at", now())
                                          .returning({"m.client_id"})
                                          .spec()});
    });
    check::part("delete index", [] {
        same("delete.index", rq::Delete{Delete::from("t").index("t_a", KeyRange::eq({1})).filter(col("b").lt(now())).returning({"a"}).spec()});
    });
    check::part("delete key", [] { same("delete.key", rq::Delete{Delete::from("access").key({"u", "svc"}).returning_all().spec()}); });
}

TEST(a_builder_is_not_changed_by_what_is_built_from_it) {
    Query base = Query::table("t").planned().filter(col("a").eq(1));
    Query narrowed = base.filter(col("b").eq(2)).limit(1);
    CHECK(!base.spec().limit.has_value());
    CHECK(std::holds_alternative<ast::Cmp>(base.spec().filter->node));
    CHECK(std::holds_alternative<ast::And>(narrowed.spec().filter->node));
    Insert insert = Insert::into("t").set("a", 1);
    (void)insert.set("b", 2);
    CHECK_EQ(insert.spec().columns, std::vector<std::string>{"a"});
}

TEST(schema) {
    check::part("create_table", [] { same("ddl.create_table", rq::Ddl{rq::CreateTable{sample_table().spec(), true}}); });
    check::part("create_table small", [] {
        same("ddl.create_table.small", rq::Ddl{rq::CreateTable{TableDef("t").column(ColumnDef("a", Type::Int)).primary_key({"a"}).spec(), false}});
    });
    check::part("add_column", [] { same("ddl.add_column", rq::Ddl{rq::AddColumn{"t", ColumnDef("c", Type::Json).nullable().spec(), true}}); });
    check::part("create_index", [] { same("ddl.create_index", rq::Ddl{rq::CreateIndex{"t", IndexDef("i").on({"a"}).spec(), false}}); });
    check::part("create_index summary", [] { same("ddl.create_index.summary", rq::Ddl{rq::CreateIndex{"orders", summary::orders_by_tag().spec(), true}}); });
    check::part("add_column keep_start",
                [] { same("ddl.add_column.keep_start", rq::Ddl{rq::AddColumn{"t", ColumnDef("body", Type::Text).nullable().keep_start(200).spec(), false}}); });
}

// The requests of versions 3 to 7, as docs/PROTOCOL.md writes them out
// byte by byte: there are no vectors of them in protocol/fixtures.
namespace {

std::string spaced(std::string text) {
    text.erase(std::remove(text.begin(), text.end(), ' '), text.end());
    return text;
}

std::string encoded(const codec::Request& request) {
    return tjson::hex(codec::encode_request(request, 1000));
}

// `Query::table("t").key([param(0)])`, 27 bytes.
const char* const KEYED_BY_PARAM = "09 01 74 00 01 00 01 01 01 16 00 01 01 16 00 00 00 00 00 00 00 00 00 00 00 00 00";

codec::Request keyed_by_param() {
    return rq::Query{Query::table("t").key({param(0)}).spec()};
}

}  // namespace

TEST(prepared_statements_come_out_as_the_protocol_writes_them) {
    check::part("the statement", [] { CHECK_EQ(encoded(keyed_by_param()).substr(4), spaced(KEYED_BY_PARAM)); });
    check::part("with its statement", [] {
        CHECK_EQ(encoded(rq::Prepared{7, codec::boxed(keyed_by_param()), {Value(5)}}), spaced(std::string("e8 07 13 07 01 ") + KEYED_BY_PARAM + " 01 03 0a"));
    });
    check::part("by its number", [] { CHECK_EQ(encoded(rq::Prepared{7, nullptr, {Value(5)}}), spaced("e8 07 13 07 00 01 03 0a")); });
    check::part("as a transaction's first", [] {
        rq::BeginWith begin{TxnKind::Optimistic, 5000, codec::boxed(rq::Prepared{7, nullptr, {Value(5)}})};
        CHECK_EQ(encoded(begin), spaced("e8 07 14 02 88 27 13 07 00 01 03 0a"));
    });
    check::part("explained", [] { CHECK_EQ(encoded(rq::Explain{codec::boxed(rq::Prepared{7, nullptr, {Value(5)}})}), spaced("e8 07 16 13 07 00 01 03 0a")); });
    check::part("what Prepared::run gives", [] {
        Prepared prepared(Query::table("t").key({param(0)}));
        rq::Prepared run = prepared.run({5});
        CHECK_EQ(run.id, prepared.id());
        CHECK(run.statement != nullptr);
        CHECK_EQ(encoded(run.statement->request), encoded(keyed_by_param()));
        CHECK_EQ(run.params.size(), std::size_t{1});
        CHECK(Prepared(Query::table("t").planned()).id() != prepared.id());
    });
    check::part("a prepared statement with nothing in it", [] {
        CHECK_THROWS(std::invalid_argument, codec::encode_request(rq::Explain{nullptr}, 0));
        CHECK_THROWS(std::invalid_argument, codec::encode_request(rq::BeginWith{TxnKind::Read, 0, nullptr}, 0));
    });
}

TEST(a_parameter_is_its_number) {
    CHECK_EQ(bytes_of(param(0)), "1600");
    CHECK_EQ(bytes_of(param(300)), "16ac02");
    CHECK_EQ(bytes_of(param(4294967295)), "16ffffffff0f");
    CHECK_THROWS(std::out_of_range, param(-1));
    CHECK_THROWS(std::out_of_range, param(std::int64_t{1} << 32));
}

TEST(a_batch_comes_out_as_the_protocol_writes_it) {
    Prepared prepared(Query::table("t").key({param(0)}));
    CHECK(prepared.id() < 128);
    char id[3];
    std::snprintf(id, sizeof id, "%02x", static_cast<unsigned>(prepared.id()));
    Batch batch = Batch().add(Update::rows(Query::table("t").key({1})).set("a", col("a") - 1)).expect(1).add_prepared(prepared, {5});
    CHECK_EQ(batch.size(), std::size_t{2});
    // The prepared statement goes with its statement here: what a
    // connection has sent before it leaves out when it sends the batch.
    rq::Batch sent = rq::Batch{batch.items()};
    sent.items[1].statement = codec::boxed(rq::Prepared{prepared.id(), nullptr, {Value(5)}});
    CHECK_EQ(encoded(sent), spaced(std::string("e8 07 15 02 0b 01 74 00 01 00 01 01 01 01 03 02 01 01 01 03 02 00 00 00 00 00 00 00 00 00 00 00 00"
                                               " 01 01 61 0e 01 02 00 01 61 01 03 02 00 01 01 13 ") +
                                   id + " 00 01 03 0a 00"));
    check::part("expect", [&] {
        CHECK(!batch.items()[1].expect.has_value());
        CHECK_EQ(*batch.items()[0].expect, std::uint64_t{1});
        CHECK_EQ(*batch.expect(0).items()[1].expect, std::uint64_t{0});
        CHECK(!batch.items()[1].expect.has_value());
        CHECK_THROWS(std::out_of_range, batch.expect(-1));
        CHECK(Batch().expect(3).empty());
    });
}

TEST(explaining_the_whole_table_comes_out_as_the_protocol_writes_it) {
    CHECK_EQ(encoded(rq::Explain{codec::boxed(rq::Query{Query::table("t").whole().spec()})}),
             spaced("e8 07 16 09 01 74 00 05 00 00 00 00 00 00 00 00 00 00 00"));
    CHECK(std::holds_alternative<ast::Whole>(Query::table("t").whole().reverse().spec().access));
}

TEST(a_grant_comes_out_as_the_protocol_writes_it) {
    CHECK_EQ(encoded(rq::Admin{rq::Grant{"reader", std::string("orders"), Rights::READ | Rights::INSERT}}),
             spaced("e8 07 12 0f 06 72 65 61 64 65 72 01 06 6f 72 64 65 72 73 03"));
}

// The requests of version 11, as docs/PROTOCOL.md writes them out under
// "Requests of version 11, byte by byte", and what the client's methods
// for a sharded database send of them.
namespace {

TableDef orders_by_customer() {
    return TableDef("orders").column(ColumnDef("customer", Type::Int)).column(ColumnDef("n", Type::Int)).primary_key({"customer", "n"});
}

// `orders_by_customer()` as a table's definition, 43 bytes.
const char* const ORDERS_BY_CUSTOMER =
    "06 6f 72 64 65 72 73 02 08 63 75 73 74 6f 6d 65 72 02 00 00 00 01 6e 02 00 00 00 02 08 63 75 73 74 6f 6d 65 72 01 6e 00 00 00 00";

TableDef items() {
    return TableDef("items").column(ColumnDef("id", Type::Int)).primary_key({"id"});
}

// `items()` as a table's definition, 22 bytes.
const char* const ITEMS = "05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00";

/// A connection that answers its greeting, and `Ok` to every request
/// after it, each of which it notes as hex.
class Noted : public Transport {
public:
    explicit Noted(std::shared_ptr<std::vector<std::string>> sent) : sent_(std::move(sent)) {}

    Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds>) override {
        // The request is after the four bytes of its frame's length.
        const std::string request = tjson::hex(written.data() + 4, written.size() - 4);
        codec::Writer answer;
        if (greeted_) {
            sent_->push_back(request);
            answer.u8(1);
        } else {
            greeted_ = true;
            answer.u8(2);
            answer.u32(codec::PROTOCOL_VERSION);
            answer.text("noted");
        }
        Bytes frame;
        for (int i = 0; i < 4; ++i) frame.push_back(static_cast<std::uint8_t>((answer.buf.size() >> (8 * i)) & 0xFF));
        frame.insert(frame.end(), answer.buf.begin(), answer.buf.end());
        return frame;
    }

    void close() noexcept override {}

private:
    std::shared_ptr<std::vector<std::string>> sent_;
    bool greeted_ = false;
};

/// A client whose connections are `Noted`, counted in `opened`. A
/// statement of it has a second, as those of the protocol's examples do.
Client noted(const std::shared_ptr<std::vector<std::string>>& sent, const std::shared_ptr<int>& opened) {
    Config config("", 0, "shop");
    config.statement_timeout = std::chrono::milliseconds(1000);
    return Client::lazy(config, [sent, opened] {
        ++*opened;
        return std::make_unique<Noted>(sent);
    });
}

}  // namespace

TEST(a_sharded_database_and_its_tables_come_out_as_the_protocol_writes_them) {
    check::part("the database",
                [] { CHECK_EQ(encoded(rq::Admin{rq::CreateSharded{"shop", "pw", 64, true}}), spaced("e8 07 12 18 04 73 68 6f 70 02 70 77 40 01")); });
    check::part("a database made sharded where it is", [] {
        CHECK_EQ(encoded(rq::Admin{rq::ShardDatabase{"shop", 4, {{"accounts", {"id"}}, {"items", {}}}}}),
                 spaced("e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"));
    });
    check::part("a sharded database split further",
                [] { CHECK_EQ(encoded(rq::Admin{rq::ShardDatabase{"shop", 8, {}}}), spaced("e8 07 12 19 04 73 68 6f 70 08 00")); });
    check::part("a table split by a key", [] {
        CHECK_EQ(encoded(rq::Shard{rq::Shard::CreateTable{orders_by_customer().spec(), 1, false}}), spaced(std::string("e8 07 17 02 ") + ORDERS_BY_CUSTOMER + " 01 00"));
    });
    check::part("a reference table", [] { CHECK_EQ(encoded(rq::Shard{rq::Shard::CreateTable{items().spec(), 0, true}}), spaced(std::string("e8 07 17 02 ") + ITEMS + " 00 01")); });
    check::part("the shard map", [] { CHECK_EQ(encoded(rq::Shard{rq::Shard::Map{}}), spaced("e8 07 17 01")); });
    // "Requests of version 11, byte by byte": the others a client sends,
    // for a transaction across shards.
    check::part("a transaction begun on its first shard", [] { CHECK_EQ(encoded(rq::Shard{rq::Shard::Begin{}}), spaced("e8 07 17 06 00")); });
    check::part("and on another, at its time", [] {
        CHECK_EQ(encoded(rq::Shard{rq::Shard::Begin{1'700'000'000'000'000}}), spaced("e8 07 17 06 01 80 80 f2 81 83 89 85 06"));
    });
    check::part("its part sealed", [] { CHECK_EQ(encoded(rq::Shard{rq::Shard::Seal{}}), spaced("e8 07 17 07")); });
    check::part("and committed by its tickets", [] {
        Bytes first, second;
        for (std::uint8_t b = 1; b <= 16; ++b) {
            first.push_back(b);
            second.push_back(static_cast<std::uint8_t>(b + 16));
        }
        CHECK_EQ(encoded(rq::Shard{rq::Shard::Commit{{{0, first}, {3, second}}}}),
                 spaced("e8 07 17 08 02 00 10 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 03 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f 20"));
    });
    // "Requests of version 12, byte by byte": a shard begun with its first
    // statement, prepared as 7 and sent by its number alone.
    check::part("a shard begun with its first statement", [] {
        const codec::RequestPtr statement = codec::boxed(rq::Prepared{7, nullptr, {Value(1)}});
        CHECK_EQ(encoded(rq::Shard{rq::Shard::BeginWith{std::nullopt, statement}}), spaced("e8 07 17 0d 00 01 13 07 00 01 03 02"));
        CHECK_EQ(encoded(rq::Shard{rq::Shard::BeginWith{1'700'000'000'000'000, statement}}), spaced("e8 07 17 0d 01 80 80 f2 81 83 89 85 06 01 13 07 00 01 03 02"));
        CHECK_EQ(encoded(rq::Shard{rq::Shard::BeginWith{std::nullopt, nullptr}}), spaced("e8 07 17 0d 00 00"));
    });
}

TEST(the_methods_for_a_sharded_database_send_what_the_protocol_writes) {
    auto sent = std::make_shared<std::vector<std::string>>();
    auto opened = std::make_shared<int>(0);
    Client db = noted(sent, opened);
    db.admin().create_sharded_database("shop", "pw", 64);
    db.admin().create_sharded_database_if_not_exists("shop", "pw", 1024);
    db.admin().shard_database("shop", 4, {{"accounts", {"id"}}, {"items", {}}});
    db.admin().shard_database("shop", 8, {});
    // The shard key is sent as how many of the primary key's first
    // columns it is.
    db.create_sharded_table(orders_by_customer(), {"customer"});
    db.create_sharded_table(orders_by_customer(), {"customer", "n"});
    db.create_reference_table(items());
    CHECK_EQ(sent->size(), std::size_t{7});
    CHECK_EQ(sent->at(0), spaced("e8 07 12 18 04 73 68 6f 70 02 70 77 40 00"));
    CHECK_EQ(sent->at(1), spaced("e8 07 12 18 04 73 68 6f 70 02 70 77 80 08 01"));
    CHECK_EQ(sent->at(2), spaced("e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"));
    CHECK_EQ(sent->at(3), spaced("e8 07 12 19 04 73 68 6f 70 08 00"));
    CHECK_EQ(sent->at(4), spaced(std::string("e8 07 17 02 ") + ORDERS_BY_CUSTOMER + " 01 00"));
    CHECK_EQ(sent->at(5), spaced(std::string("e8 07 17 02 ") + ORDERS_BY_CUSTOMER + " 02 00"));
    CHECK_EQ(sent->at(6), spaced(std::string("e8 07 17 02 ") + ITEMS + " 00 00"));
}

TEST(a_shard_key_that_is_not_the_first_columns_of_the_primary_key_is_refused_before_it_is_sent) {
    auto sent = std::make_shared<std::vector<std::string>>();
    auto opened = std::make_shared<int>(0);
    Client db = noted(sent, opened);
    const auto refused = [&](const std::vector<std::string>& key, const std::string& listed) {
        check::part(listed, [&] {
            DbError e = CHECK_THROWS(DbError, db.create_sharded_table(orders_by_customer(), key));
            CHECK_EQ(e.code(), ErrorCode::InvalidRequest);
            CHECK_EQ(e.message(), "the shard key of table \"orders\" is the first columns of its primary key [\"customer\", \"n\"]: not " + listed);
        });
    };
    refused({}, "[]");
    refused({"n"}, "[\"n\"]");
    refused({"n", "customer"}, "[\"n\", \"customer\"]");
    refused({"customer", "n", "item"}, "[\"customer\", \"n\", \"item\"]");
    // A table of no primary key has no shard key to name.
    DbError none = CHECK_THROWS(DbError, db.create_sharded_table(TableDef("log").column(ColumnDef("at", Type::Timestamp)), {"at"}));
    CHECK_EQ(none.message(), std::string("the shard key of table \"log\" is the first columns of its primary key []: not [\"at\"]"));
    // Nothing of them left: no connection was so much as opened.
    CHECK_EQ(*opened, 0);
    CHECK(sent->empty());
}

CHECK_MAIN
