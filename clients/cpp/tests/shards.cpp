// How this client sends the statements of a sharded database: the hash of
// a shard key and the shard map as docs/PROTOCOL.md gives them, which
// shard a statement is for as protocol/src/shard.rs decides it, and, over
// a transport that plays the servers, the database each statement is
// sent to.

#include <algorithm>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include "../src/shards.hpp"
#include "check.hpp"
#include "hoie/database/client.hpp"
#include "hoie/database/codec.hpp"
#include "hoie/database/connection.hpp"

using namespace hoie::database;
namespace rq = hoie::database::codec::request;
using detail::Route;
using detail::ShardMap;

namespace {

std::string hex(std::string_view name) {
    static const char* const digits = "0123456789abcdef";
    std::string out;
    for (const char c : name) {
        const auto byte = static_cast<std::uint8_t>(c);
        out += digits[byte >> 4];
        out += digits[byte & 0xF];
    }
    return out;
}

/// A map line of each table: the number of columns of its shard key, and
/// its name in hexadecimal.
std::string lines(const std::vector<std::pair<std::string, int>>& tables) {
    std::string out;
    for (const auto& [table, key] : tables) out += "table " + std::to_string(key) + " " + hex(table) + "\n";
    return out;
}

TableDef orders() {
    return TableDef("orders")
        .column(ColumnDef("customer", Type::Int))
        .column(ColumnDef("n", Type::Int))
        .column(ColumnDef("item", Type::Int))
        .primary_key({"customer", "n"})
        .index(IndexDef("orders_by_item").on({"customer", "item"}))
        .index(IndexDef("orders_item").on({"item"}));
}

TableDef items() {
    return TableDef("items").column(ColumnDef("id", Type::Int)).column(ColumnDef("price", Type::Int)).primary_key({"id"});
}

// Split as the orders are, split by a key of another type, and a
// reference table with a column `customer`.
TableDef returns() {
    return TableDef("returns").column(ColumnDef("customer", Type::Int)).column(ColumnDef("n", Type::Int)).primary_key({"customer", "n"});
}

TableDef named() {
    return TableDef("named").column(ColumnDef("name", Type::Text)).primary_key({"name"});
}

TableDef customers() {
    return TableDef("customers").column(ColumnDef("id", Type::Int)).column(ColumnDef("customer", Type::Int)).primary_key({"id"});
}

/// The example of docs/PROTOCOL.md: `shop` of four shards with `orders`
/// split by one column and the reference table `items`.
const char* const EXAMPLE = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n";

const ShardMap& shop() {
    static const ShardMap map = ShardMap::parse(
        "map 9\nshards 2,2,2,2\n" + lines({{"orders", 1}, {"items", 0}, {"gone", 1}}) + "later 5\n" + lines({{"returns", 1}, {"named", 1}, {"customers", 0}}),
        {orders().spec(), items().spec(), returns().spec(), named().spec(), customers().spec()});
    return map;
}

Route route(const codec::Request& statement) {
    return shop().route(statement, {});
}

/// The shards that hold these customers.
std::set<std::uint32_t> on(const std::vector<std::int64_t>& customers) {
    std::set<std::uint32_t> shards;
    for (const std::int64_t customer : customers) shards.insert(*shop().shard_of({customer}));
    return shards;
}

void check_on(const std::set<std::uint32_t>& shards, const codec::Request& statement) {
    const Route r = route(statement);
    CHECK(r.kind == Route::Kind::Shards);
    CHECK(r.shards == shards);
    CHECK(r.one() == (shards.size() == 1 ? std::optional<std::uint32_t>(*shards.begin()) : std::nullopt));
}

bool every(const codec::Request& statement) {
    return route(statement).kind == Route::Kind::Every;
}

bool any(const codec::Request& statement) {
    return route(statement).kind == Route::Kind::Any;
}

codec::Request q(const Query& query) {
    return rq::Query{query.spec()};
}

}  // namespace

// docs/PROTOCOL.md, "The shard map": every client is held to these.
TEST(the_hash_is_the_one_the_specification_gives) {
    CHECK_EQ(detail::shard_hash({1}), std::uint32_t{0xff5386ce});
    CHECK_EQ(detail::shard_hash({2}), std::uint32_t{0x6258b25d});
    CHECK_EQ(detail::shard_hash({"ann"}), std::uint32_t{0xa23f0cc3});
    CHECK_EQ(detail::shard_hash({1, "ann"}), std::uint32_t{0x1bbe63a2});
    CHECK_EQ(detail::shard_hash({}), std::uint32_t{0xab3e7c0b});
    // So of four shards of two bits each, Int(1) is shard 2's and Int(2)
    // shard 1's.
    CHECK_EQ(detail::shard_of({2, 2, 2, 2}, detail::shard_hash({1})), std::optional<std::uint32_t>(2));
    CHECK_EQ(detail::shard_of({2, 2, 2, 2}, detail::shard_hash({2})), std::optional<std::uint32_t>(1));
    CHECK(detail::holds(0, 0, 0xdeadbeef));
    CHECK(detail::holds(7, 32, 7) && !detail::holds(7, 32, 8));
}

TEST(a_key_falls_in_a_shard_only_as_a_value_of_its_column_s_own_type) {
    CHECK(detail::stored(Type::Int, Value(5)));
    CHECK(!detail::stored(Type::Int, Value("5")));
    CHECK(!detail::stored(Type::Int, Value(5.0)));
    CHECK(!detail::stored(Type::Timestamp, Value(5)));
    CHECK(!detail::stored(Type::Text, Value()));
    CHECK(detail::stored(Type::Uuid, Value(Uuid{})));
}

TEST(the_map_is_read_as_it_was_written) {
    const ShardMap map = ShardMap::parse(EXAMPLE, {orders().spec(), items().spec()});
    CHECK_EQ(map.version, std::uint64_t{3});
    CHECK(map.bits == std::vector<std::uint8_t>({2, 2, 2, 2}));
    const detail::Split& split = map.tables.at("orders");
    CHECK(split.key.size() == 1 && split.key[0].first == "customer" && split.key[0].second == Type::Int);
    CHECK(split.leading == std::vector<std::string>({"orders_by_item"}));
    const std::vector<std::pair<std::string, Type>> typed = {{"customer", Type::Int}, {"n", Type::Int}, {"item", Type::Int}};
    CHECK(split.columns == typed);
    const detail::Split& reference = map.tables.at("items");
    CHECK(reference.key.empty() && reference.leading.empty());
    const std::vector<std::pair<std::string, Type>> priced = {{"id", Type::Int}, {"price", Type::Int}};
    CHECK(reference.columns == priced);
    CHECK_EQ(map.tables.size(), std::size_t{2});

    // A line whose first word it does not know is passed over, and so is a
    // table the definitions do not hold; a name's hexadecimal may be in
    // either case.
    CHECK_EQ(shop().version, std::uint64_t{9});
    CHECK_EQ(shop().tables.count("gone"), std::size_t{0});
    CHECK_EQ(shop().tables.size(), std::size_t{5});
    CHECK_EQ(ShardMap::parse("map 1\nshards 0\ntable 1 6F7264657273\n", {orders().spec()}).tables.at("orders").key.size(), std::size_t{1});
    CHECK(ShardMap::parse("map 1\nshards 0\nlater 5\n", {}).bits == std::vector<std::uint8_t>({0}));

    // What it cannot read is refused.
    for (const char* bad : {"map 1\n", "shards 1,x\n", "map 1\nshards 2\nmap\n", "map 1\nshards 2\ntable 1 6f7\n", "map 1\nshards 2\ntable x 6f\n",
                            "map 1\nshards 2\ntable 1 ff\n", "map x\nshards 2\n", "shards 256\n", ""}) {
        check::part(bad, [&] {
            const DbError e = CHECK_THROWS(DbError, ShardMap::parse(bad, {orders().spec()}));
            CHECK(e.code() == ErrorCode::InvalidRequest);
        });
    }
}

TEST(a_statement_that_names_its_shard_key_runs_on_that_shard) {
    // By the hash vectors: customer 1 is shard 2's, customer 2 shard 1's.
    CHECK(on({1}) == std::set<std::uint32_t>({2}));
    CHECK(on({2}) == std::set<std::uint32_t>({1}));
    // By the key, by a run of keys under one customer, and by an index
    // that begins with the shard key.
    check_on(on({1}), q(Query::table("orders").key({1, 1})));
    check_on(on({1}), q(Query::table("orders").range(KeyRange::eq({1}))));
    check_on(on({1}), q(Query::table("orders").index("orders_by_item", KeyRange::eq({1, 3}))));
    check_on(on({2}), rq::Update{Update::table("orders").key({2, 1}).set("item", 4).spec()});
    check_on(on({2}), rq::Delete{Delete::from("orders").key({2, 1}).spec()});
    check_on(on({1}), rq::Insert{Insert::into("orders").set("customer", 1).set("n", 2).set("item", 1).spec()});
    // Rows that all fall in one shard, and rows of two.
    check_on(on({1}), rq::Insert{Insert::into("orders").columns({"customer", "n", "item"}).values({1, 1, 1}).values({1, 2, 1}).spec()});
    check_on(on({1, 2}), rq::Insert{Insert::into("orders").columns({"customer", "n", "item"}).values({1, 1, 1}).values({2, 1, 1}).spec()});
    // With the key given as a parameter.
    check_on(on({2}), Prepared(Query::table("orders").key({param(0), param(1)})).run({2, 1}));
    check_on(on({1}), Prepared(Insert::into("orders").set("customer", param(0)).set("n", 1).set("item", 1)).run({1}));
    // Several keys are for the shards that hold them.
    check_on(on({1, 2}), q(Query::table("orders").keys({{1, 1}, {2, 1}, {1, 2}})));
    // Nothing that fixes the shard key, or a key given as a value of
    // another type than its column's: every shard.
    const std::vector<codec::Request> everywhere = {
        q(Query::table("orders").planned()),
        q(Query::table("orders").index("orders_item", KeyRange::eq({3}))),
        q(Query::table("orders").range(KeyRange::new_(Bound::included({1}), Bound::included({3})))),
        q(Query::table("orders").range(KeyRange::new_(Bound::included({1}), Bound::unbounded()))),
        q(Query::table("orders").key({col("n"), col("n")})),
        q(Query::table("orders").key({"1", 1})),
        q(Query::table("orders").key({1.0, 1})),
        q(Query::table("orders").key({null(), 1})),
        q(Query::table("unknown").key({1})),
        Prepared(Query::table("orders").key({param(0), param(1)})).run({"1", 1}),
        Prepared(Query::table("orders").key({param(2), param(1)})).run({1, 1}),
        rq::Insert{Insert::into("orders").set("n", 2).set("item", 1).spec()},
        rq::Insert{Insert::into("orders").columns({"customer", "n", "item"}).values({1, 1, 1}).values({1.5, 2, 1}).spec()},
        rq::Insert{Insert::into("orders").columns({"customer", "n", "item"}).from_query(Query::table("returns").planned()).spec()},
        rq::Update{Update::table("orders").planned().set("item", 4).spec()},
    };
    for (std::size_t i = 0; i < everywhere.size(); ++i) {
        check::part("every " + std::to_string(i), [&] { CHECK(every(everywhere[i])); });
    }
    // A reference table is read anywhere and written everywhere.
    CHECK(any(q(Query::table("items").key({3}))));
    CHECK(any(q(Query::table("items").planned())));
    CHECK(every(rq::Update{Update::table("items").key({3}).set("price", 4).spec()}));
    CHECK(every(rq::Insert{Insert::into("items").set("id", 3).set("price", 4).spec()}));
    CHECK(any(q(Query::row().select("one", 1))));
    // What is not a statement is the database's.
    CHECK(every(rq::Explain{codec::boxed(q(Query::table("orders").key({1, 1})))}));
    CHECK(every(rq::Prepared{1, nullptr, {1, 1}}));
}

TEST(the_queries_inside_a_statement_hold_it_to_their_shards_too) {
    const Expr price = scalar(Query::table("items").key({3}).columns({"price"}));
    const auto theirs = [](std::int64_t customer) { return scalar(Query::table("orders").key({customer, 1}).columns({"item"})); };
    // A reference table inside, and the same shard inside: no matter.
    check_on(on({1}), rq::Insert{Insert::into("orders").set("customer", 1).set("n", 2).set("item", price).spec()});
    check_on(on({1}), rq::Update{Update::table("orders").key({1, 1}).set("item", theirs(1)).spec()});
    // Another customer's row inside: both shards, wherever it is.
    const std::vector<codec::Request> both = {
        rq::Update{Update::table("orders").key({1, 1}).set("item", theirs(2)).spec()},
        q(Query::table("orders").key({1, 1}).filter(col("item").eq(theirs(2)))),
        q(Query::table("orders").key({1, 1}).join(Query::table("orders").alias("o").key({2, 1}))),
        q(Query::table("orders").key({val(1), theirs(2)})),
        rq::Delete{Delete::from("orders").key({1, 1}).returning_expr("x", theirs(2)).spec()},
        q(Query::table("items").key({theirs(1)}).select("x", theirs(2))),
    };
    for (std::size_t i = 0; i < both.size(); ++i) {
        check::part("both " + std::to_string(i), [&] { check_on(on({1, 2}), both[i]); });
    }
    // A table split by the same key and joined on it is read in the shard
    // of each row it is joined to: the statement's own.
    const auto joined = [](const Query& inner) { return q(Query::table("orders").key({1, 1}).join(inner)); };
    check_on(on({1}), joined(Query::table("returns").key({col("customer"), col("n")})));
    check_on(on({1}), joined(Query::table("returns").range(KeyRange::eq({col("customer")}))));
    CHECK(every(q(Query::table("orders").alias("o").planned().join(Query::table("returns").key({col("o.customer"), col("n")})))));
    check_on(on({1}), rq::Update{Update::table("orders").key({1, 1}).set("item", scalar(Query::table("returns").key({col("customer"), col("n")}).columns({"n"}))).spec()});
    // Not on the key, on another table's column of its name, or on a key of
    // another type: wherever the rows may be.
    for (const Query& inner : {Query::table("returns").key({col("n"), col("n")}), Query::table("returns").key({col("x.customer"), col("n")}),
                               Query::table("returns").planned().filter(col("customer").eq(col("n"))), Query::table("named").key({col("customer")})}) {
        CHECK(every(joined(inner)));
    }
    check_on(on({1}), q(Query::table("orders").key({1, 1}).join(Query::table("items").key({col("item")})).join(Query::table("returns").key({col("customer"), col("n")}))));
    // The customers have a column of that name too.
    CHECK(every(q(Query::table("orders").key({1, 1}).join(Query::table("customers").key({col("item")})).join(Query::table("returns").key({col("customer"), col("n")})))));
    // A query inside that names no shard: every shard.
    CHECK(every(rq::Update{Update::table("orders").key({1, 1}).set("item", scalar(Query::table("orders").planned().filter(col("n").eq(1)).columns({"item"}))).spec()}));
}

// A query that names no way in, whose filter gives the shard key one
// value and fails on no row, is for that key's shard: the rows of the
// others are rows it leaves out.
TEST(a_statement_whose_filter_names_its_shard_key_runs_on_that_shard) {
    const Expr seven = col("customer").eq(7);
    const std::vector<Query> ones = {
        Query::table("orders").planned().filter(seven),
        Query::table("orders").planned().filter(val(7).eq(col("customer"))),
        Query::table("orders").planned().filter(col("customer").is_not_distinct_from(7)),
        Query::table("orders").planned().filter(col("item").gt(3).and_(seven).and_(col("n").is_null())),
        Query::table("orders").planned().filter(col("n").ne(1).and_(all({col("item").le(null()), seven}))),
        Query::table("orders").alias("o").planned().filter(col("o.customer").eq(7)),
        Query::table("orders").planned().filter(seven).select("n", count()),
    };
    for (std::size_t i = 0; i < ones.size(); ++i) {
        check::part("one " + std::to_string(i), [&] { check_on(on({7}), q(ones[i])); });
    }
    check_on(on({7}), rq::Update{Update::table("orders").planned().filter(seven).set("item", 4).spec()});
    check_on(on({7}), rq::Delete{Delete::from("orders").planned().filter(seven).spec()});
    check_on(on({7}), Prepared(Query::table("orders").planned().filter(col("customer").eq(param(0)))).run({7}));
    // Not one value, a filter that may fail on a row another shard has, a
    // way in asked for, a join, or another query's column: every shard.
    const std::vector<Query> everywhere = {
        Query::table("orders").planned().filter(col("customer").in_list(Value(Value::List{Value(7), Value(8)}))),
        Query::table("orders").planned().filter(seven.or_(col("customer").eq(8))),
        Query::table("orders").planned().filter(col("customer").ge(7)),
        Query::table("orders").planned().filter(col("customer").eq(col("n"))),
        Query::table("orders").planned().filter(col("customer").eq("7")),
        Query::table("orders").planned().filter(col("customer").eq(null())),
        Query::table("orders").planned().filter(seven.and_(col("item").div(col("n")).eq(1))),
        Query::table("orders").planned().filter(seven.and_(col("item").eq("x"))),
        Query::table("orders").planned().filter(seven.and_(col("price").eq(1))),
        Query::table("orders").planned().filter(seven.and_(seven.not_())),
        Query::table("orders").planned().filter(col("x.customer").eq(7)),
        Query::table("orders").whole().filter(seven),
        Query::table("orders").planned().filter(seven).join(Query::table("items").key({col("item")})),
    };
    for (std::size_t i = 0; i < everywhere.size(); ++i) {
        check::part("every " + std::to_string(i), [&] { CHECK(every(q(everywhere[i]))); });
    }
    // A query inside a statement, by its filter, as by its key.
    std::int64_t other = 8;
    while (on({other}) == on({7})) ++other;
    const Expr theirs = scalar(Query::table("orders").planned().filter(col("customer").eq(other)).select("n", count()));
    check_on(on({other}), q(Query::table("items").key({3}).select("x", theirs)));
    check_on(on({7, other}), rq::Update{Update::table("orders").key({7, 1}).set("item", theirs).spec()});
}

TEST(a_batch_runs_where_its_statements_do) {
    const Batch one = Batch()
                          .add(Query::table("items").key({3}))
                          .add(Update::table("orders").key({1, 1}).set("item", 4))
                          .add(Delete::from("orders").key({1, 2}))
                          .add_prepared(Prepared(Query::table("orders").key({param(0), 3})), {1});
    check_on(on({1}), rq::Batch{one.items()});
    CHECK(any(rq::Batch{Batch().add(Query::table("items").key({3})).items()}));
    check_on(on({1, 2}), rq::Batch{Batch().add(Delete::from("orders").key({1, 2})).add(Delete::from("orders").key({2, 2})).items()});
    CHECK(every(rq::Batch{Batch().add(Delete::from("orders").key({1, 2})).add(Query::table("orders").planned()).items()}));
}

// ------------------------------------------------------- over a transport

namespace {

Bytes framed(const codec::Writer& w) {
    Bytes out;
    const std::size_t len = w.buf.size();
    for (int i = 0; i < 4; ++i) out.push_back(static_cast<std::uint8_t>((len >> (8 * i)) & 0xFF));
    out.insert(out.end(), w.buf.begin(), w.buf.end());
    return out;
}

/// A result of one row, as many frames as `statements`.
Bytes rows(std::size_t statements = 1) {
    Bytes out;
    for (std::size_t i = 0; i < statements; ++i) {
        codec::Writer w;
        w.u8(3);
        w.flag(false);
        w.texts({"item"});
        w.varint(1);
        w.flag(false);
        w.varint(1);
        codec::put_value(w, Value(1));
        const Bytes frame = framed(w);
        out.insert(out.end(), frame.begin(), frame.end());
    }
    return out;
}

/// The servers of a sharded database `shop`, as the connections a client
/// opens see them: each answers its greeting as a server does, the
/// database itself with a name that says it is sharded unless the test
/// says otherwise, and every other request as below. Every request is
/// noted with the database its connection greeted, by its tag.
struct Cluster {
    std::mutex mutex;
    std::vector<std::pair<std::string, std::uint64_t>> asked;
    /// Whether the database is a sharded one.
    bool sharded = true;
    /// The error a shard answers a statement with, if any.
    std::optional<ErrorCode> from_shards;

    /// What was asked, and forgets it.
    std::vector<std::pair<std::string, std::uint64_t>> taken() {
        std::lock_guard<std::mutex> hold(mutex);
        std::vector<std::pair<std::string, std::uint64_t>> out;
        out.swap(asked);
        return out;
    }

    Bytes reply(std::string& database, const Bytes& written) {
        codec::Reader r(written.data() + 4, written.size() - 4);
        r.varint();  // timeout_ms
        const std::uint64_t tag = r.u8();
        codec::Writer w;
        if (tag == 1) {
            r.u32();
            database = r.text();
            w.u8(2);
            w.u32(codec::PROTOCOL_VERSION);
            w.text(sharded && database.find("--") == std::string::npos ? "played (sharded)" : "played");
            return framed(w);
        }
        std::lock_guard<std::mutex> hold(mutex);
        asked.emplace_back(database, tag);
        if (tag == 23) {
            w.u8(8);
            w.text("map 1\nshards 2,2,2,2\n" + lines({{"orders", 1}, {"items", 0}}));
            return framed(w);
        }
        if (tag == 14) {
            w.u8(4);
            w.varint(2);
            codec::put_table(w, orders().spec());
            codec::put_table(w, items().spec());
            return framed(w);
        }
        if (from_shards && database.find("--") != std::string::npos) {
            w.u8(10);
            w.u8(static_cast<std::uint8_t>(*from_shards));
            w.text("refused by " + database);
            w.opt_text(std::nullopt);
            w.opt_text(std::nullopt);
            return framed(w);
        }
        switch (tag) {
            case 2:
            case 4:
            case 5:
                w.u8(1);
                return framed(w);
            case 21:
                return rows(static_cast<std::size_t>(r.varint()));
            case 22: {
                w.u8(3);
                w.flag(false);
                w.texts({"index_entries", "rows_read", "rows_returned", "micros", "way"});
                w.varint(1);
                w.flag(false);
                w.varint(1);
                for (int i = 0; i < 4; ++i) codec::put_value(w, Value(0));
                codec::put_value(w, Value("\"orders\" by its key"));
                return framed(w);
            }
            default:
                return rows();
        }
    }

    Connector connector() {
        struct Link : Transport {
            Cluster* cluster;
            std::string database;
            explicit Link(Cluster* c) : cluster(c) {}
            Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds>) override { return cluster->reply(database, written); }
            void close() noexcept override {}
        };
        return [this] { return std::make_unique<Link>(this); };
    }
};

using Asked = std::vector<std::pair<std::string, std::uint64_t>>;

}  // namespace

TEST(a_statement_for_one_shard_is_sent_on_a_connection_to_that_shard) {
    Cluster cluster;
    Client db = Client::lazy(Config("", 0, "shop", "pw"), cluster.connector());
    // The first request goes to the database itself, whose greeting says
    // it is sharded; the map is read for the first statement, once.
    db.ping();
    CHECK_EQ(db.query(Query::table("orders").key({1, 1})).size(), std::size_t{1});
    db.update(Update::table("orders").key({2, 1}).set("item", 4));
    db.delete_(Delete::from("orders").key({1, 2}));
    db.insert(Insert::into("orders").set("customer", 2).set("n", 3).set("item", 1));
    db.execute(Prepared(Query::table("orders").key({param(0), param(1)})), {2, 1});
    CHECK_EQ(db.batch(Batch().add(Update::table("orders").key({1, 1}).set("item", 5)).add(Delete::from("orders").key({1, 2}))).size(), std::size_t{2});
    // What any shard answers alike goes to each in turn.
    db.query(Query::table("items").key({3}));
    db.query(Query::table("items").key({3}));
    // Everything else to the database itself: a statement for several
    // shards, a batch for two, a transaction, and what is not a statement.
    db.query(Query::table("orders").planned());
    db.batch(Batch().add(Delete::from("orders").key({1, 2})).add(Delete::from("orders").key({2, 2})));
    db.transaction([](Transaction& tx) { tx.query(Query::table("orders").key({1, 1})); });
    db.explain(Query::table("orders").key({1, 1}));
    const Asked expected = {
        {"shop", 2},     // ping
        {"shop", 23},    // the map
        {"shop", 14},    // and the tables
        {"shop--2", 9},  // a query
        {"shop--1", 11}, // an update
        {"shop--2", 12}, // a delete
        {"shop--1", 10}, // an insert
        {"shop--1", 19}, // a prepared query
        {"shop--2", 21}, // a batch
        {"shop--0", 9},  // the reference table, of one shard
        {"shop--1", 9},  // and of the next
        {"shop", 9},     {"shop", 21}, {"shop", 20}, {"shop", 4}, {"shop", 22},
    };
    CHECK(cluster.taken() == expected);
}

TEST(on_wrong_shard_the_map_is_read_again_and_the_statement_goes_to_the_database) {
    Cluster cluster;
    cluster.from_shards = ErrorCode::WrongShard;
    Client db = Client::lazy(Config("", 0, "shop", "pw"), cluster.connector());
    db.ping();
    CHECK_EQ(db.update(Update::table("orders").key({1, 1}).set("item", 4)).affected(), std::uint64_t{1});
    CHECK(cluster.taken() == Asked({{"shop", 2}, {"shop", 23}, {"shop", 14}, {"shop--2", 11}, {"shop", 23}, {"shop", 14}, {"shop", 11}}));
    // Any other error of a shard is the caller's, and the statement is not
    // sent again.
    cluster.from_shards = ErrorCode::Conflict;
    const DbError e = CHECK_THROWS(DbError, db.update(Update::table("orders").key({2, 1}).set("item", 4)));
    CHECK(e.code() == ErrorCode::Conflict);
    CHECK(cluster.taken() == Asked({{"shop--1", 11}}));
}

TEST(a_database_that_is_not_sharded_is_asked_nothing_more) {
    Cluster cluster;
    cluster.sharded = false;
    Client db = Client::lazy(Config("", 0, "shop", "pw"), cluster.connector());
    db.ping();
    db.query(Query::table("orders").key({1, 1}));
    db.batch(Batch().add(Delete::from("orders").key({1, 2})));
    CHECK(cluster.taken() == Asked({{"shop", 2}, {"shop", 9}, {"shop", 21}}));
}

CHECK_MAIN
