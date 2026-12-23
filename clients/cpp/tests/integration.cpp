// This client against a real server: every kind of request, over TCP. Or,
// with DATABASE_TEST_EMBEDDED (harness.hpp), against a directory held in
// this process, but for what only a server has.

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <exception>
#include <functional>
#include <memory>
#include <limits>
#include <mutex>
#include <regex>
#include <set>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#include <arpa/inet.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include "check.hpp"
#include "harness.hpp"
#include "hoie/database/client.hpp"
#include "json.hpp"
#include "summary.hpp"
#include "../src/pool.hpp"
#include "../src/shards.hpp"

#if HOIE_DATABASE_TEST_TLS
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/rsa.h>
#include <openssl/ssl.h>
#include <openssl/x509v3.h>

#include "../src/tls.hpp"
#endif

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

using namespace hoie::database;
using harness::PASSWORD;

namespace {

/// Each test gets a database of its own on the shared server.
struct Case {
    harness::Place& place = harness::shared();
    std::string name = harness::unique_name();
    Client db = place.client(name);
};

template <class F>
DbError expect_code(ErrorCode expected, F&& body, const char* text, const char* file, int line) {
    DbError e = check::throws<DbError>(std::forward<F>(body), text, file, line);
    if (e.code() != expected) {
        check::fail(check::where(file, line) + text + " failed with " + std::string(name(e.code())) + " (" + e.what() + "), not " +
                    std::string(name(expected)));
    }
    return e;
}

#define CODE(expected, expression) expect_code(ErrorCode::expected, [&] { (void)(expression); }, #expression, __FILE__, __LINE__)

bool contains(const std::string& text, const std::string& part) {
    return text.find(part) != std::string::npos;
}

std::string table_bytes(const ast::TableSpec& t) {
    codec::Writer w;
    codec::put_table(w, t);
    return tjson::hex(w.buf);
}

std::vector<Expr> exprs(const std::vector<Value>& values) {
    return std::vector<Expr>(values.begin(), values.end());
}

std::vector<Value> ints(std::initializer_list<std::int64_t> numbers) {
    return std::vector<Value>(numbers.begin(), numbers.end());
}

std::vector<Value> sorted(std::vector<Value> values) {
    std::sort(values.begin(), values.end(), [](const Value& a, const Value& b) {
        if (a.is<std::int64_t>()) return a.get<std::int64_t>() < b.get<std::int64_t>();
        return a.get<Date>() < b.get<Date>();
    });
    return values;
}

Date jan(unsigned day) {
    return Date::from_ymd(2026, 1, day);
}

TableDef users() {
    return TableDef("users")
        .column(ColumnDef("id", Type::Int).auto_increment())
        .column(ColumnDef("name", Type::Text))
        .column(ColumnDef("email", Type::Text).nullable())
        .column(ColumnDef("age", Type::Int).default_(0))
        .column(ColumnDef("created", Type::Timestamp).default_now())
        .primary_key({"id"})
        .unique("users_name_key", {"name"})
        .index(IndexDef("users_email").on_expr(col("email").lower()).unique().filter(col("email").is_not_null()))
        .check("age_not_negative", col("age").ge(0));
}

TableDef orders() {
    return TableDef("orders")
        .column(ColumnDef("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef("user_id", Type::Int))
        .column(ColumnDef("day", Type::Date))
        .column(ColumnDef("amount", Type::decimal(15, 2)))
        .column(ColumnDef("paid", Type::Bool).default_(false))
        .primary_key({"id"})
        .index(IndexDef("orders_user_day").on({"user_id"}).on_desc("day").on({"id"}))
        .foreign_key({"user_id"}, "users", OnDelete::Cascade);
}

/// The frames of one query's answer, read one by one from a connection of
/// its own.
std::vector<codec::response::Rows> frames_of(const Config& config, const Query& query) {
    Conn conn(config);
    conn.send(codec::request::Query{query.spec()});
    std::vector<codec::response::Rows> frames;
    while (frames.empty() || frames.back().more) {
        codec::Response r = conn.receive();
        const auto* rows = std::get_if<codec::response::Rows>(&r);
        if (rows == nullptr) check::fail("an answer of other than rows");
        frames.push_back(*rows);
    }
    conn.settle();
    return frames;
}

}  // namespace

// ------------------------------------------------------------------ schema

TEST(tables_columns_and_indexes) {
    Case c;
    Client& db = c.db;
    db.create_table(users());
    db.create_table(orders());
    CODE(AlreadyExists, db.create_table(users()));
    db.create_table_if_not_exists(users());

    // What the server holds is what was sent, read back through the
    // decoders for definitions, expressions and types.
    std::vector<ast::TableSpec> described = db.describe();
    CHECK_EQ(described.size(), std::size_t{2});
    std::sort(described.begin(), described.end(), [](const ast::TableSpec& a, const ast::TableSpec& b) { return a.name < b.name; });
    CHECK_EQ(described[0].name, std::string("orders"));
    CHECK_EQ(table_bytes(described[1]), table_bytes(users().spec()));
    // But for a foreign key to a primary key, whose columns the server
    // has filled in.
    ast::TableSpec stored = orders().spec();
    CHECK(stored.foreign_keys[0].ref_columns.empty());
    stored.foreign_keys[0].ref_columns = {"id"};
    CHECK_EQ(table_bytes(described[0]), table_bytes(stored));
    std::optional<ast::TableSpec> one = db.describe_table("orders");
    CHECK(one.has_value());
    CHECK_EQ(table_bytes(*one), table_bytes(stored));
    CHECK(!db.describe_table("nothing"));

    db.add_column("users", ColumnDef("tags", Type::list(Type::Text)).default_(Value::List{"new"}));
    db.add_column_if_not_exists("users", ColumnDef("tags", Type::list(Type::Text)));
    db.create_index("users", IndexDef("users_tags").on_each(col("tags")));
    db.create_index_if_not_exists("users", IndexDef("users_tags").on_each(col("tags")));
    db.insert(Insert::into("users").set("name", "ann"));
    Rows tagged = db.query(Query::table("users").index("users_tags", KeyRange::eq({"new"})));
    CHECK_EQ(tagged.column("name"), std::vector<Value>{"ann"});
    std::optional<ast::TableSpec> table = db.describe_table("users");
    CHECK(table && table->column("tags") != nullptr);
    CHECK_EQ(table->column("tags")->type, Type::list(Type::Text));
    CHECK(table->index("users_tags") != nullptr);

    db.drop_index("users", "users_tags");
    db.drop_index_if_exists("users", "users_tags");
    CODE(NotFound, db.drop_index("users", "users_tags"));
    db.drop_column("users", "tags");
    db.drop_column_if_exists("users", "tags");
    db.drop_table("orders");
    db.drop_table_if_exists("orders");
    CODE(NotFound, db.drop_table("orders"));
    CODE(NotFound, db.query(Query::table("orders").planned()));
}

TEST(summary_indexes_made_with_a_table_and_on_one_described_kept_by_every_write) {
    Case c;
    Client& db = c.db;
    // With its table: the index of the golden vector, which the Rust
    // client builds to the same bytes (builders.cpp).
    TableDef table = TableDef("orders")
                         .column(ColumnDef("id", Type::Int))
                         .column(ColumnDef("customer", Type::Text))
                         .column(ColumnDef("tags", Type::list(Type::Text)).default_(Value::List{}))
                         .column(ColumnDef("amount", Type::Int))
                         .column(ColumnDef("paid", Type::Bool).default_(false))
                         .column(ColumnDef("note", Type::Text).nullable().keep_start(64))
                         .primary_key({"id"})
                         .index(summary::orders_by_tag());
    db.create_table(table);
    std::optional<ast::TableSpec> made = db.describe_table("orders");
    CHECK(made.has_value());
    CHECK_EQ(table_bytes(*made), table_bytes(table.spec()));

    auto add = [&](std::int64_t id, const char* customer, Value::List tags, std::int64_t amount, bool paid = false) {
        db.insert(Insert::into("orders").set("id", id).set("customer", customer).set("tags", std::move(tags)).set("amount", amount).set("paid", paid));
    };
    add(1, "ann", {"a", "b"}, 10);
    add(2, "ann", {"a"}, 5, true);
    add(3, "bob", {"b"}, 7);
    // Under no tag: in no group of `orders_by_tag`.
    add(4, "bob", {}, 3);
    // Left out by the index's filter.
    add(5, "ann", {"a"}, -1);

    // On a table that exists, and has rows: they are counted at once.
    IndexDef by_customer = IndexDef("orders_by_customer").on({"customer"}).summary({"customer"}, {{"count", count()}, {"total", sum(col("amount"))}});
    db.create_index("orders", by_customer);
    db.create_index_if_not_exists("orders", by_customer);
    std::optional<ast::TableSpec> described = db.describe_table("orders");
    CHECK(described.has_value());
    ast::TableSpec both = table.spec();
    both.indexes.push_back(by_customer.spec());
    CHECK_EQ(table_bytes(*described), table_bytes(both));
    CHECK(described->index("orders_by_customer") != nullptr && described->index("orders_by_customer")->summary.has_value());
    CHECK(described->column("note") != nullptr);
    CHECK_EQ(described->column("note")->keep_start, std::uint32_t{64});

    using Group = std::vector<Value>;
    auto groups = [&](const std::string& index, const KeyRange& range, const std::vector<std::string>& columns) {
        Rows rows = db.query(Query::table("orders").index(index, range));
        CHECK_EQ(rows.columns(), columns);
        std::vector<Group> values;
        for (const Row& row : rows) values.push_back(row.values());
        return values;
    };
    const std::vector<std::string> by_tag_columns = {"customer", "tag", "count", "unpaid", "total", "least", "most"};
    const std::vector<std::string> by_customer_columns = {"customer", "count", "total"};
    auto tags_of = [&](const char* customer) { return groups("orders_by_tag", KeyRange::eq({customer}), by_tag_columns); };
    auto tag = [](const char* tag, std::int64_t count, std::int64_t unpaid, std::int64_t total, std::int64_t least, std::int64_t most) {
        return Group{"ann", tag, count, unpaid, total, least, most};
    };
    CHECK_EQ(tags_of("ann"), (std::vector<Group>{tag("a", 2, 1, 15, 5, 10), tag("b", 1, 1, 10, 10, 10)}));
    CHECK_EQ(tags_of("bob"), (std::vector<Group>{Group{"bob", "b", 1, 1, 7, 7, 7}}));
    CHECK_EQ(groups("orders_by_customer", KeyRange::all(), by_customer_columns), (std::vector<Group>{Group{"ann", 3, 14}, Group{"bob", 2, 10}}));

    // An update moves a row between groups and changes its totals.
    db.update(Update::table("orders").key({2}).set("amount", 20).set("tags", Value::List{"b"}));
    CHECK_EQ(tags_of("ann"), (std::vector<Group>{tag("a", 1, 1, 10, 10, 10), tag("b", 2, 1, 30, 10, 20)}));
    db.update(Update::table("orders").key({1}).set("paid", true));
    CHECK_EQ(tags_of("ann"), (std::vector<Group>{tag("a", 1, 0, 10, 10, 10), tag("b", 2, 0, 30, 10, 20)}));
    // A delete takes a row out, and a group with no rows left goes.
    db.delete_(Delete::from("orders").key({1}));
    CHECK_EQ(tags_of("ann"), (std::vector<Group>{tag("b", 1, 0, 20, 20, 20)}));
    CHECK_EQ(groups("orders_by_customer", KeyRange::all(), by_customer_columns), (std::vector<Group>{Group{"ann", 2, 19}, Group{"bob", 2, 10}}));
    // The rows of a summary are filtered and ordered as any table's.
    Rows busiest = db.query(Query::table("orders").index("orders_by_customer", KeyRange::all()).filter(col("total").gt(15)).order_by(col("total").desc()));
    CHECK_EQ(busiest.column("customer"), std::vector<Value>{"ann"});

    db.drop_index("orders", "orders_by_customer");
    std::optional<ast::TableSpec> dropped = db.describe_table("orders");
    CHECK(dropped.has_value());
    CHECK_EQ(table_bytes(*dropped), table_bytes(table.spec()));
}

// ------------------------------------------------------------------ values

TEST(every_kind_of_value_comes_back_as_it_went) {
    Case c;
    Client& db = c.db;
    db.create_table(TableDef("things")
                        .column(ColumnDef("id", Type::Int))
                        .column(ColumnDef("flag", Type::Bool).nullable())
                        .column(ColumnDef("n", Type::Int).nullable())
                        .column(ColumnDef("x", Type::Float).nullable())
                        .column(ColumnDef("money", Type::decimal(15, 2)).nullable())
                        .column(ColumnDef("exact", Type::Decimal).nullable())
                        .column(ColumnDef("text", Type::Text).nullable())
                        .column(ColumnDef("blob", Type::Bytes).nullable())
                        .column(ColumnDef("uid", Type::Uuid).nullable())
                        .column(ColumnDef("at", Type::Timestamp).nullable())
                        .column(ColumnDef("day", Type::Date).nullable())
                        .column(ColumnDef("doc", Type::Json).nullable())
                        .column(ColumnDef("tags", Type::list(Type::Text)).nullable())
                        .column(ColumnDef("grid", Type::list(Type::list(Type::Int))).nullable())
                        .primary_key({"id"}));
    std::vector<std::string> columns = {"id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day", "doc", "tags", "grid"};
    Uuid uid = Uuid::parse("6f9619ff-8b86-d011-b42d-00c04fc964ff");
    // 2026-03-05T12:20:30.123456+02:00.
    Timestamp at = timestamp_from_micros(1'772'706'030'123'456);
    std::vector<Value> first = {1,
                                true,
                                std::numeric_limits<std::int64_t>::min(),
                                1.5,
                                Decimal::parse("12.34"),
                                Decimal::parse("-0.000001"),
                                "h\xc3\xa9llo, w\xc3\xb6rld: \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e \xf0\x9f\x9a\x80",
                                Bytes{0, 0xff, 7},
                                uid,
                                at,
                                Date::from_ymd(2026, 3, 5),
                                Json(R"({"b": 1, "a": [1, 2.5, null, {"k": "v"}]})"),
                                Value::List{"a", "b"},
                                Value::List{Value::List{1, 2}, Value::List{}, Value::List{3}}};
    std::vector<Value> second = {2,
                                 false,
                                 std::numeric_limits<std::int64_t>::max(),
                                 -std::numeric_limits<double>::infinity(),
                                 Decimal(5),
                                 Decimal::parse("123456789012345678.90"),
                                 "",
                                 Bytes{},
                                 Uuid{},
                                 timestamp_from_micros(-1),
                                 Date::from_ymd(1, 1, 1),
                                 Json::string("just text"),
                                 Value::List{},
                                 nullptr};
    std::vector<Value> third(14);
    third[0] = 3;
    db.insert(Insert::into("things").columns(columns).values(exprs(first)).values(exprs(second)).values(exprs(third)));

    Rows rows = db.query(Query::table("things").planned());
    CHECK_EQ(rows.columns(), columns);
    CHECK_EQ(rows.affected(), std::uint64_t{3});
    CHECK_EQ(rows.size(), std::size_t{3});
    const Row& one = rows[0];
    const Row& two = rows[1];
    const Row& three = rows[2];
    CHECK_EQ(std::vector<Value>(one.values().begin(), one.values().begin() + 11), std::vector<Value>(first.begin(), first.begin() + 11));
    CHECK(one["flag"].is<bool>());
    // JSON comes back in its stored form: no spaces, and keys by length,
    // then by bytes.
    CHECK_EQ(one["doc"], Value(Json(R"({"a":[1,2.5,null,{"k":"v"}],"b":1})")));
    CHECK_EQ(one["tags"], first[12]);
    CHECK_EQ(one["grid"], first[13]);

    CHECK_EQ(two["n"], Value(std::numeric_limits<std::int64_t>::max()));
    CHECK_EQ(two["x"], Value(-std::numeric_limits<double>::infinity()));
    // A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
    CHECK_EQ(two["money"].get<Decimal>().to_string(), std::string("5.00"));
    CHECK_EQ(two["exact"].get<Decimal>().to_string(), std::string("123456789012345678.90"));
    CHECK_EQ(std::vector<Value>(two.values().begin() + 6, two.values().end()), std::vector<Value>(second.begin() + 6, second.end()));
    CHECK_EQ(two["doc"].get<Json>().text(), std::string("\"just text\""));
    CHECK_EQ(three.values(), third);

    // Values as keys and in expressions.
    std::optional<Row> got = db.get("things", {1});
    CHECK(got && (*got)["uid"] == Value(uid));
    CHECK_EQ(db.query(Query::table("things").planned().filter(col("at").eq(at)).select("id", col("id"))).column(), ints({1}));
    CHECK_EQ(db.query(Query::table("things").planned().filter(col("money").gt(Decimal::parse("5.001"))).select("id", col("id"))).column(), ints({1}));
    CHECK_EQ(db.query(Query::table("things").planned().filter(col("doc").json_text({"a", 3, "k"}).eq("v")).select("id", col("id"))).column(), ints({1}));

    // Times far from now are read as they are held.
    Timestamp far = timestamp_from_micros(-(std::int64_t{1} << 62));
    db.update(Update::table("things").key({3}).set("at", far).set("day", Date{-1'000'000}));
    std::optional<Row> row = db.get("things", {3});
    CHECK(row.has_value());
    CHECK_EQ((*row)["at"], Value(far));
    CHECK_EQ((*row)["day"], Value(Date{-1'000'000}));
}

TEST(what_cannot_be_sent_is_refused_before_it_is_sent) {
    Case c;
    Client& db = c.db;
    // An integer past 64 signed bits, text that is not UTF-8, and a list
    // nested deeper than the server reads.
    CHECK_THROWS(std::out_of_range, db.query(Query::row().select("v", val(std::uint64_t{1} << 63))));
    CHECK_THROWS(std::invalid_argument, db.query(Query::row().select("v", val(std::string("\xff")))));
    Value deep = Value::List{};
    for (int i = 0; i < 100; ++i) deep = Value::List{deep};
    CHECK_THROWS(std::out_of_range, db.query(Query::row().select("v", val(deep))));
    // Nothing was sent, so nothing was broken.
    CHECK_EQ(db.query_one(Query::row().select("v", val(1)))["v"], Value(1));
}

// -------------------------------------------------------------- statements

namespace {
struct Statements : Case {
    Statements() {
        db.create_table(users());
        db.create_table(orders());
    }
};
}  // namespace

TEST(insert_upsert_update_delete_with_returning) {
    Statements c;
    Client& db = c.db;
    Rows inserted = db.insert(Insert::into("users").set("name", "ann").set("email", "Ann@Example.com").returning({"id", "created"}));
    CHECK_EQ(inserted.affected(), std::uint64_t{1});
    const Row& ann = inserted.one();
    CHECK_EQ(ann["id"], Value(1));
    CHECK(ann["created"].is<Timestamp>());
    CHECK(std::llabs(micros_of(ann["created"].get<Timestamp>()) - micros_of(db.now())) < 60'000'000);

    Rows several = db.insert(Insert::into("users").columns({"name", "age"}).values({"bob", 30}).values({"cy", 40}).returning_all());
    CHECK_EQ(several.affected(), std::uint64_t{2});
    CHECK_EQ(several.columns(), (std::vector<std::string>{"id", "name", "email", "age", "created"}));
    CHECK_EQ(several.column("name"), (std::vector<Value>{"bob", "cy"}));

    // An upsert on the name: the existing row is updated, the proposed
    // values read through excluded().
    Insert upsert = Insert::into("users")
                        .set("name", "bob")
                        .set("age", 31)
                        .on_conflict_update("users_name_key")
                        .update("age", excluded("age") + col("age"))
                        .returning({"id", "age"})
                        .returning_expr("was", old("age"));
    Rows upserted = db.insert(upsert);
    CHECK_EQ(upserted.columns(), (std::vector<std::string>{"id", "age", "was"}));
    CHECK_EQ(upserted.one().values(), ints({2, 61, 30}));
    Rows skipped = db.insert(Insert::into("users").set("name", "bob").on_conflict_do_nothing());
    CHECK_EQ(skipped.affected(), std::uint64_t{0});
    CHECK_EQ(skipped.size(), std::size_t{0});
    Rows copied = db.insert(Insert::into("users").columns({"name", "age"}).from_query(
        Query::table("users").planned().select("name", concat({col("name"), "2"})).select("age", col("age"))));
    CHECK_EQ(copied.affected(), std::uint64_t{3});

    // Compare-and-swap: the count is the answer.
    Update swap = Update::table("users").key({1}).filter(col("age").eq(0)).set("age", col("age") + 1).returning({"age"}).returning_expr("was", old("age"));
    CHECK_EQ(db.update(swap).one().values(), ints({1, 0}));
    CHECK_EQ(db.update(swap).affected(), std::uint64_t{0});
    CHECK_EQ(db.update(Update::table("users").planned().filter(col("age").ge(30)).set("age", col("age") + 100)).affected(), std::uint64_t{4});

    Rows gone = db.delete_(Delete::from("users").key({3}).returning({"name"}));
    CHECK_EQ(gone.one()["name"], Value("cy"));
    CHECK(!db.get("users", {3}));
    CHECK_EQ(db.delete_(Delete::from("users").planned().filter(col("name").like("%2"))).affected(), std::uint64_t{3});
    CHECK_EQ(db.query(Query::table("users").planned()).column("name"), (std::vector<Value>{"ann", "bob"}));
}

TEST(a_query_with_a_range_a_join_a_filter_and_aggregates) {
    Statements c;
    Client& db = c.db;
    db.insert(Insert::into("users").columns({"name", "age"}).values({"ann", 30}).values({"bob", 40}).values({"cy", 50}));
    Insert insert = Insert::into("orders").columns({"user_id", "day", "amount", "paid"});
    for (int user = 1; user <= 3; ++user) {
        for (unsigned n = 1; n <= 10; ++n) {
            // n * user / 4, exactly.
            insert = insert.values({user, jan(n), Decimal(static_cast<std::int64_t>(n) * user * 25, 2), n % 2 == 0});
        }
    }
    CHECK_EQ(db.insert(insert).affected(), std::uint64_t{30});

    // The newest five of one user, through the index, in its order.
    Rows page = db.query(Query::table("orders").index("orders_user_day", KeyRange::eq({2})).limit(5).columns({"day", "amount"}));
    CHECK_EQ(page.column("day"), (std::vector<Value>{jan(10), jan(9), jan(8), jan(7), jan(6)}));
    CHECK_EQ(page[0]["amount"].get<Decimal>().to_string(), std::string("5.00"));
    // The next page: the entries after a cursor (on a descending key,
    // earlier days).
    KeyRange cursor = KeyRange::within({2}, Bound::excluded({jan(6)}), Bound::unbounded());
    CHECK_EQ(db.query(Query::table("orders").index("orders_user_day", cursor).limit(2)).column("day"), (std::vector<Value>{jan(5), jan(4)}));
    Rows backwards = db.query(Query::table("orders").index("orders_user_day", KeyRange::eq({2})).reverse().limit(1));
    CHECK_EQ(backwards.column("day"), std::vector<Value>{jan(1)});

    // Two users' orders joined to their users, filtered, grouped, counted.
    Rows report = db.query(Query::table("orders")
                               .alias("o")
                               .index_ranges("orders_user_day", {KeyRange::eq({1}), KeyRange::eq({3})})
                               .join(Query::table("users").alias("u").key({col("o.user_id")}).filter(col("u.age").ge(30)))
                               .filter(col("o.day").between(jan(3), jan(8)))
                               .group_by({col("u.name")})
                               .select("name", col("u.name"))
                               .select("orders", count())
                               .select("paid", count().filter(col("o.paid")))
                               .select("total", sum(col("o.amount")))
                               .select("largest", max(col("o.amount")))
                               .select("days", collect(col("o.day")).distinct())
                               .order_by(col("name").desc()));
    CHECK_EQ(report.columns(), (std::vector<std::string>{"name", "orders", "paid", "total", "largest", "days"}));
    CHECK_EQ(report.size(), std::size_t{2});
    const Row& cy = report[0];
    const Row& ann = report[1];
    CHECK_EQ(std::vector<Value>(cy.values().begin(), cy.values().begin() + 5), (std::vector<Value>{"cy", 6, 3, Decimal::parse("24.75"), Decimal::parse("6.00")}));
    CHECK_EQ(std::vector<Value>(ann.values().begin(), ann.values().begin() + 5), (std::vector<Value>{"ann", 6, 3, Decimal::parse("8.25"), Decimal::parse("2.00")}));
    CHECK_EQ(sorted(ann["days"].get<Value::List>()), (std::vector<Value>{jan(3), jan(4), jan(5), jan(6), jan(7), jan(8)}));

    // A left join keeps the rows without a match; a subquery reads the
    // enclosing row.
    db.insert(Insert::into("users").set("name", "dee"));
    Rows counted = db.query(
        Query::table("users")
            .alias("u").planned()
            .left_join(Query::table("orders").alias("o").index("orders_user_day", KeyRange::eq({col("u.id")})).limit(1))
            .select("name", col("u.name"))
            .select("latest", col("o.day"))
            .select("orders", scalar(Query::table("orders").index("orders_user_day", KeyRange::eq({col("u.id")})).select("n", count())))
            .select("any", exists(Query::table("orders").index("orders_user_day", KeyRange::eq({col("u.id")})))));
    CHECK_EQ(counted.columns(), (std::vector<std::string>{"name", "latest", "orders", "any"}));
    CHECK_EQ(counted[0].values(), (std::vector<Value>{"ann", jan(10), 10, true}));
    CHECK_EQ(counted[3].values(), (std::vector<Value>{"dee", nullptr, 0, false}));

    Rows paged =
        db.query(Query::table("orders").planned().filter(col("paid")).order_by(col("amount").desc()).order_by(col("day")).offset(2).limit(3).with_total().columns({"amount"}));
    CHECK_EQ(paged.size(), std::size_t{3});
    CHECK_EQ(paged.affected(), std::uint64_t{3});
    CHECK(paged.total() == std::optional<std::uint64_t>(15));
    CHECK_EQ(paged.column(), (std::vector<Value>{Decimal::parse("5.00"), Decimal::parse("4.50"), Decimal::parse("4.00")}));
    Row row = db.query_one(Query::row().select("sum", val(1) + 2).select("text", val("a").upper()).select("list", list({1, "b"})));
    CHECK_EQ(row.values(), (std::vector<Value>{3, "A", Value::List{1, "b"}}));
    CHECK(!db.query_opt(Query::table("users").key({99})));
    CODE(NotFound, db.query_one(Query::table("users").key({99})));
    CODE(InvalidRequest, db.query_one(Query::table("users").planned()));
}

TEST(trees_and_full_text_search) {
    Statements c;
    Client& db = c.db;
    db.create_table(TableDef("pages")
                        .column(ColumnDef("id", Type::Int))
                        .column(ColumnDef("parent_id", Type::Int).nullable())
                        .column(ColumnDef("title", Type::Text))
                        .primary_key({"id"})
                        .index(IndexDef("pages_parent").on({"parent_id", "id"}))
                        .index(IndexDef("pages_search").full_text(TextConfig::English, {{col("title"), 1.0}})));
    db.insert(Insert::into("pages")
                  .columns({"id", "parent_id", "title"})
                  .values({1, nullptr, "Invoices"})
                  .values({2, 1, "Overdue invoices"})
                  .values({3, 1, "Paid"})
                  .values({4, 2, "An overdue invoice from March"})
                  .values({5, 4, "Notes"}));
    Rows up = db.query(Query::table("pages").ancestors({{5}}, "parent_id").select("id", col("id")).select("depth", depth()));
    std::vector<std::vector<Value>> walked;
    for (const Row& r : up) walked.push_back(r.values());
    CHECK_EQ(walked, (std::vector<std::vector<Value>>{ints({5, 0}), ints({4, 1}), ints({2, 2}), ints({1, 3})}));
    Rows down = db.query(Query::table("pages").descendants({{1}}, "parent_id", "pages_parent").stop_at(col("id").eq(4)).max_depth(3).select("id", col("id")));
    CHECK_EQ(down.column(), ints({1, 2, 3, 4}));
    CHECK_EQ(db.query(Query::table("pages").index("pages_parent", KeyRange::is({null()}))).column("id"), ints({1}));
    CHECK_EQ(db.query(Query::table("pages").index("pages_parent", KeyRange::eq({null()}))).size(), std::size_t{0});
    Rows hits = db.query(Query::table("pages").search("pages_search", {}, "invoice overdue").select("id", col("id")).select("rank", rank()).order_by(rank().desc()));
    CHECK_EQ(sorted(hits.column("id")), ints({2, 4}));
    for (const Row& r : hits) CHECK(r["rank"].is<double>() && r["rank"].get<double>() > 0);
    Rows prefixed = db.query(Query::table("pages").search("pages_search", {}, "inv").match_prefix().select("id", col("id")));
    CHECK_EQ(sorted(prefixed.column()), ints({1, 2, 4}));
}

TEST(a_result_larger_than_a_frame_arrives_whole) {
    Statements c;
    Client& db = c.db;
    db.create_table(TableDef("big").column(ColumnDef("id", Type::Int)).column(ColumnDef("body", Type::Text)).primary_key({"id"}));
    std::string body;
    for (int i = 0; i < 8192; ++i) body += "0123456789abcdef";  // 128 KiB
    for (int start = 0; start < 48; start += 8) {
        Insert insert = Insert::into("big").columns({"id", "body"});
        for (int n = start; n < start + 8; ++n) insert = insert.values({n, std::to_string(n) + ":" + body});
        db.insert(insert);
    }
    Rows rows = db.query(Query::table("big").planned());
    CHECK_EQ(rows.size(), std::size_t{48});
    CHECK_EQ(rows.affected(), std::uint64_t{48});
    for (const Row& row : rows) CHECK(row["body"].get<std::string>() == std::to_string(row["id"].get<std::int64_t>()) + ":" + body);

    // On the wire it was several frames, all but the last marked so.
    if (harness::embedded()) return;
    std::vector<codec::response::Rows> frames = frames_of(harness::shared_server().config(c.name), Query::table("big").planned());
    CHECK(frames.size() > 1);
    std::size_t count = 0;
    for (const auto& f : frames) {
        CHECK_EQ(f.rows.affected, std::uint64_t{48});
        count += f.rows.rows.size();
    }
    CHECK_EQ(count, std::size_t{48});
}

TEST(errors_carry_their_code_and_what_was_broken) {
    Statements c;
    Client& db = c.db;
    db.insert(Insert::into("users").set("name", "ann").set("email", "ann@example.com"));
    DbError duplicate = CODE(UniqueViolation, db.insert(Insert::into("users").set("name", "ann")));
    CHECK(duplicate.constraint() == std::optional<std::string>("users_name_key"));
    CHECK(duplicate.table() == std::optional<std::string>("users"));
    CHECK(duplicate.violates("users_name_key") && duplicate.is_unique_violation());
    CHECK(contains(duplicate.what(), "users_name_key"));
    DbError primary = CODE(UniqueViolation, db.insert(Insert::into("users").set("id", 1).set("name", "other")));
    CHECK(primary.constraint() == std::optional<std::string>(PRIMARY));
    DbError expression = CODE(UniqueViolation, db.insert(Insert::into("users").set("name", "ann2").set("email", "ANN@example.com")));
    CHECK(expression.constraint() == std::optional<std::string>("users_email"));
    DbError missing = CODE(NotNullViolation, db.insert(Insert::into("users").set("email", "x@example.com")));
    CHECK(missing.constraint() == std::optional<std::string>("name"));
    DbError check = CODE(CheckViolation, db.insert(Insert::into("users").set("name", "neg").set("age", -1)));
    CHECK(check.constraint() == std::optional<std::string>("age_not_negative"));
    Insert orphan = Insert::into("orders").set("user_id", 99).set("day", jan(1)).set("amount", 1);
    CHECK(CODE(ForeignKeyViolation, db.insert(orphan)).constraint() == std::optional<std::string>("orders_user_id_fkey"));
    CODE(TypeMismatch, db.insert(Insert::into("users").set("name", 5)));
    CODE(TypeMismatch, db.query(Query::table("users").planned().filter(col("name").eq(5))));
    CODE(NotFound, db.query(Query::table("nothing").planned()));
    CODE(NotFound, db.query(Query::table("users").index("no_such_index", KeyRange::all())));
    CODE(Arithmetic, db.query(Query::row().select("x", val(1) / 0)));
    CODE(OutOfRange, db.insert(Insert::into("orders").set("user_id", 1).set("day", jan(1)).set("amount", Decimal::parse("1e14"))));
    // An error is an answer: the connection carries on, and nothing was
    // written.
    CHECK_EQ(db.query(Query::table("users").planned()).column("name"), std::vector<Value>{"ann"});
    // A delete takes its children with it, as the foreign key says.
    db.insert(Insert::into("orders").set("user_id", 1).set("day", jan(1)).set("amount", 1));
    CHECK_EQ(db.delete_(Delete::from("users").key({1})).affected(), std::uint64_t{1});
    CHECK_EQ(db.query(Query::table("orders").planned()).size(), std::size_t{0});
}

// ------------------------------------------------------------ transactions

namespace {
struct Transactions : Case {
    Transactions() {
        db.create_table(TableDef("accounts").column(ColumnDef("id", Type::Int)).column(ColumnDef("balance", Type::Int)).primary_key({"id"}));
        db.insert(Insert::into("accounts").columns({"id", "balance"}).values({1, 100}).values({2, 100}));
    }
};

std::int64_t balance(Db& db, std::int64_t account) {
    std::optional<Row> row = db.get("accounts", {account});
    if (!row) check::fail("no account " + std::to_string(account));
    return (*row)["balance"].get<std::int64_t>();
}

Update set_balance(std::int64_t account, const Expr& to) {
    return Update::table("accounts").key({account}).set("balance", to);
}
}  // namespace

TEST(commit_and_rollback) {
    Transactions c;
    Client& db = c.db;
    Transaction tx = db.begin();
    tx.update(set_balance(1, 50));
    CHECK_EQ(balance(tx, 1), std::int64_t{50});
    // Nobody else sees it until the commit.
    CHECK_EQ(balance(db, 1), std::int64_t{100});
    tx.commit();
    CHECK_EQ(balance(db, 1), std::int64_t{50});
    CHECK(tx.ended());
    CODE(TransactionAborted, tx.query(Query::table("accounts").planned()));
    CODE(TransactionAborted, tx.commit());

    // One that is left by an exception is rolled back.
    CHECK_THROWS(std::runtime_error, [&] {
        Transaction left = db.begin_optimistic();
        left.update(set_balance(1, 0));
        throw std::runtime_error("changed my mind");
    }());
    CHECK_EQ(balance(db, 1), std::int64_t{50});

    Transaction undone = db.begin();
    undone.update(set_balance(1, 1));
    undone.rollback();
    CHECK_EQ(balance(db, 1), std::int64_t{50});
    CHECK_EQ(db.exclusive([](Transaction& t) { return t.update(set_balance(1, 60)).affected(); }), std::uint64_t{1});
    CHECK_EQ(balance(db, 1), std::int64_t{60});
}

TEST(serial_runs_its_work_once_alone_and_gives_the_caller_its_outcome) {
    // Over a server this is `exclusive`; on a directory held in this
    // process (DATABASE_TEST_EMBEDDED) it begins a serial transaction. The
    // outcome is the same.
    Transactions c;
    Client& db = c.db;
    int runs = 0;
    const std::int64_t seen = db.serial([&](Transaction& tx) {
        ++runs;
        const std::int64_t before = balance(tx, 1);
        tx.update(set_balance(1, before - 30));
        return before;
    });
    CHECK_EQ(seen, std::int64_t{100});
    CHECK_EQ(runs, 1);
    CHECK_EQ(balance(db, 1), std::int64_t{70});
    // What the work throws is the caller's, and nothing of it is written.
    CHECK_THROWS(std::runtime_error, db.serial([](Transaction& tx) {
        tx.update(set_balance(1, 0));
        throw std::runtime_error("insufficient funds");
    }));
    CHECK_EQ(balance(db, 1), std::int64_t{70});
    // A statement that fails fails the call, and the rest goes with it.
    CODE(UniqueViolation, db.serial([](Transaction& tx) {
        tx.update(set_balance(2, 0));
        tx.insert(Insert::into("accounts").set("id", 1).set("balance", 0));
    }));
    CHECK_EQ(balance(db, 2), std::int64_t{100});
    // Work that ends the transaction itself: its rollback is kept, and what it throws given.
    CHECK_THROWS(std::logic_error, db.serial([](Transaction& tx) {
        tx.update(set_balance(2, 0));
        tx.rollback();
        throw std::logic_error("rolled back by hand");
    }));
    CHECK_EQ(balance(db, 2), std::int64_t{100});
    // The connection it ran on goes back to the pool holding nothing.
    CHECK_EQ(db.exclusive([](Transaction& tx) { return balance(tx, 2); }), std::int64_t{100});
}

TEST(a_failed_statement_ends_the_transaction_unless_a_savepoint_was_taken) {
    Transactions c;
    Client& db = c.db;
    Transaction tx = db.begin();
    tx.update(set_balance(1, 10));
    tx.savepoint("before");
    CODE(UniqueViolation, tx.insert(Insert::into("accounts").set("id", 1).set("balance", 0)));
    CODE(TransactionAborted, tx.query(Query::table("accounts").planned()));
    tx.rollback_to("before");
    tx.update(set_balance(2, 20));
    tx.savepoint("again");
    tx.update(set_balance(2, 0));
    tx.rollback_to("again");
    tx.release("again");
    tx.commit();
    CHECK_EQ(balance(db, 1), std::int64_t{10});
    CHECK_EQ(balance(db, 2), std::int64_t{20});

    Transaction failed = db.begin();
    CODE(NotFound, failed.query(Query::table("nothing").planned()));
    CODE(TransactionAborted, failed.commit());
    CHECK(failed.ended());
}

TEST(a_transaction_that_conflicts_is_run_again) {
    Transactions c;
    Client& db = c.db;
    Client other = c.place.client(c.name);

    // By hand: what this one read was changed by a commit made beside it.
    {
        Transaction tx = db.begin_optimistic();
        std::int64_t seen = balance(tx, 1);
        other.update(set_balance(1, col("balance") + 1));
        tx.update(set_balance(1, seen - 30));
        CHECK(!tx.conflicted());
        CODE(Conflict, tx.commit());
        CHECK(tx.conflicted());
        CHECK_EQ(balance(db, 1), std::int64_t{101});
    }

    // `transaction` does the running again by itself.
    std::vector<int> runs;
    auto transfer = [&](Transaction& tx) {
        runs.push_back(static_cast<int>(runs.size()));
        std::int64_t available = balance(tx, 1);
        if (runs.size() == 1) {
            // Another writer gets in between the read and the write.
            other.update(set_balance(1, col("balance") + 1));
        }
        tx.update(set_balance(1, available - 30));
        tx.update(set_balance(2, col("balance") + 30));
        return available;
    };
    CHECK_EQ(db.transaction(transfer), std::int64_t{102});
    CHECK_EQ(runs, (std::vector<int>{0, 1}));
    CHECK_EQ(balance(db, 1), std::int64_t{72});
    CHECK_EQ(balance(db, 2), std::int64_t{130});

    // Beaten twice, the third run is the database's only writer: it
    // cannot conflict, and the other writer waits for it.
    runs.clear();
    db.transaction([&](Transaction& tx) {
        runs.push_back(static_cast<int>(runs.size()));
        std::int64_t available = balance(tx, 1);
        if (runs.size() <= 2) other.update(set_balance(1, col("balance") + 1));
        tx.update(set_balance(1, available - 1));
    });
    CHECK_EQ(runs, (std::vector<int>{0, 1, 2}));
    CHECK_EQ(balance(db, 1), std::int64_t{73});

    // An error of the work's own is not a conflict: it is thrown, once.
    runs.clear();
    CHECK_THROWS(std::out_of_range, db.transaction([&](Transaction& tx) {
        runs.push_back(1);
        tx.update(set_balance(2, 0));
        throw std::out_of_range("no");
    }));
    CHECK_EQ(runs, std::vector<int>{1});
    CHECK_EQ(balance(db, 2), std::int64_t{130});
}

TEST(a_transaction_that_conflicts_before_its_commit_is_run_again) {
    Transactions c;
    Client& db = c.db;
    Client other = c.place.client(c.name);
    Update bump = set_balance(1, col("balance") + 1);

    // More than eight rows in one insert is more than the server does
    // twice: a transaction asked for it becomes the database's writer
    // there and then, running what it did again on the newest version. If
    // another commit has changed what it read, that fails with Conflict
    // at the insert, before any commit.
    auto many = [](std::int64_t start) {
        Insert insert = Insert::into("accounts").columns({"id", "balance"});
        for (std::int64_t id = start; id < start + 9; ++id) insert = insert.values({id, 0});
        return insert;
    };
    {
        Transaction tx = db.begin_optimistic();
        balance(tx, 1);
        other.update(bump);
        CODE(Conflict, tx.insert(many(10)));
        CHECK(tx.conflicted());
        CODE(Conflict, tx.commit());
    }

    // `transaction` runs the work again when that happens.
    std::vector<int> runs;
    db.transaction([&](Transaction& tx) {
        runs.push_back(static_cast<int>(runs.size()));
        std::int64_t available = balance(tx, 1);
        if (runs.size() == 1) other.update(bump);
        tx.insert(many(10 * static_cast<std::int64_t>(runs.size())));
        tx.update(set_balance(1, available - 1));
    });
    CHECK_EQ(runs, (std::vector<int>{0, 1}));
    CHECK_EQ(balance(db, 1), std::int64_t{101});
    CHECK_EQ(db.query(Query::table("accounts").planned().filter(col("id").ge(10))).column("id"), ints({20, 21, 22, 23, 24, 25, 26, 27, 28}));
}

TEST(a_reading_transaction_sees_one_moment) {
    Transactions c;
    Client& db = c.db;
    {
        Transaction tx = db.begin_read();
        CHECK_EQ(balance(tx, 1), std::int64_t{100});
        db.update(set_balance(1, 7));
        db.insert(Insert::into("accounts").set("id", 3).set("balance", 1));
        CHECK_EQ(balance(tx, 1), std::int64_t{100});
        CHECK_EQ(tx.query(Query::table("accounts").planned()).size(), std::size_t{2});
        CODE(InvalidRequest, tx.update(set_balance(1, 0)));
        Timestamp moment = tx.now();
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
        CHECK(tx.now() == moment);
    }
    CHECK_EQ(balance(db, 1), std::int64_t{7});
    std::int64_t total = db.read([](Transaction& tx) {
        std::int64_t sum = 0;
        for (const Value& v : tx.query(Query::table("accounts").planned()).column("balance")) sum += v.get<std::int64_t>();
        return sum;
    });
    CHECK_EQ(total, std::int64_t{108});
}

TEST(many_threads_share_the_pool) {
    Transactions c;
    harness::Settings settings;
    settings.pool_size = 3;
    Client db = c.place.client(c.name, settings);
    std::mutex mutex;
    std::vector<std::string> errors;
    std::vector<std::thread> threads;
    for (int t = 0; t < 8; ++t) {
        threads.emplace_back([&] {
            try {
                for (int i = 0; i < 10; ++i) {
                    db.transaction([](Transaction& tx) { tx.update(set_balance(2, balance(tx, 2) + 1)); });
                }
            } catch (const std::exception& e) {
                std::lock_guard<std::mutex> hold(mutex);
                errors.push_back(e.what());
            }
        });
    }
    for (std::thread& t : threads) t.join();
    CHECK_EQ(errors, std::vector<std::string>{});
    CHECK_EQ(balance(db, 2), std::int64_t{180});
}

// --------------------------------------------------- locks and timeouts

TEST(a_named_lock_is_held_by_one_at_a_time) {
    Case c;
    Client& db = c.db;
    Client other = c.place.client(c.name);
    std::optional<LockGuard> guard = db.try_lock("migrate");
    CHECK(guard.has_value());
    CHECK_EQ(guard->name(), std::string("migrate"));
    CHECK(!other.try_lock("migrate"));
    std::optional<LockGuard> elsewhere = other.try_lock("something else");
    CHECK(elsewhere.has_value());
    elsewhere->unlock();

    std::atomic<bool> started{false};
    std::atomic<bool> done{false};
    std::atomic<double> waited{0};
    // What the waiter throws is thrown here once it has ended, so that a
    // failure there fails the test rather than ending the process.
    std::exception_ptr failed;
    std::thread waiter([&] {
        try {
            auto began = std::chrono::steady_clock::now();
            started = true;
            LockGuard held = other.lock("migrate");
            waited = std::chrono::duration<double>(std::chrono::steady_clock::now() - began).count();
            done = true;
        } catch (...) {
            failed = std::current_exception();
        }
    });
    // The lock is let go of 200 ms after the waiter began to wait, however
    // late its thread started.
    while (!started.load()) std::this_thread::yield();
    std::this_thread::sleep_for(std::chrono::milliseconds(200));
    bool early = done;
    try {
        guard->unlock();
    } catch (...) {
        waiter.join();
        throw;
    }
    waiter.join();
    if (failed) std::rethrow_exception(failed);
    CHECK(!early);
    CHECK(done.load());
    CHECK(waited.load() > 0.15);
    {
        LockGuard again = db.lock("migrate");
        CHECK(!other.try_lock("migrate"));
    }
}

TEST(a_statement_past_its_deadline_is_stopped) {
    Case c;
    Client& db = c.db;
    db.create_table(TableDef("big").column(ColumnDef("id", Type::Int)).column(ColumnDef("text", Type::Text)).primary_key({"id"}));
    std::string text;
    for (int i = 0; i < 40; ++i) text += "lorem ipsum dolor sit amet ";
    for (int batch = 0; batch < 8; ++batch) {
        Insert insert = Insert::into("big").columns({"id", "text"});
        for (int n = 0; n < 500; ++n) insert = insert.values({batch * 500 + n, text});
        db.insert(insert);
    }
    // Every row is read and matched against a pattern that never matches.
    Query slow = Query::table("big").planned().filter(col("text").ilike("%a%b%c%d%e%f%g%h%zzz%")).select("n", count());
    auto quickest = std::chrono::steady_clock::duration::max();
    for (int i = 0; i < 3; ++i) {
        auto began = std::chrono::steady_clock::now();
        CHECK_EQ(db.query_one(slow)["n"], Value(0));
        quickest = std::min(quickest, std::chrono::steady_clock::now() - began);
    }
    // The deadline must fall while the statement runs, however fast the
    // machine is.
    harness::Settings settings;
    settings.statement_timeout = std::max(std::chrono::duration_cast<std::chrono::milliseconds>(quickest / 8), std::chrono::milliseconds(1));
    Client hurried = c.place.client(c.name, settings);
    CODE(Timeout, hurried.query(slow));
    CODE(Timeout, hurried.update(Update::table("big").planned().filter(col("text").ilike("%a%b%c%d%e%f%g%h%zzz%").not_()).set("text", "x")));
    // The connection is still good, and nothing was changed.
    std::optional<Row> row = hurried.get("big", {1});
    CHECK(row && (*row)["text"].get<std::string>().size() == text.size());
}

TEST(a_connection_left_mid_answer_is_not_used_again) {
    harness::Server& server = harness::shared_server();
    Case c;
    Conn conn(server.config(c.name));
    conn.send(codec::request::Ping{});
    DbError e = CHECK_THROWS(DbError, conn.call(codec::request::Ping{}));
    CHECK_EQ(e.code(), ErrorCode::Connection);
}

// ---------------------------------------------------------- administration

TEST(databases_and_passwords) {
    harness::Server& server = harness::shared_server();
    Case c;
    const std::string port = std::to_string(server.port());
    Client admin = server.admin();
    std::vector<std::string> names = admin.admin().list_databases();
    CHECK(std::find(names.begin(), names.end(), c.name) != names.end());
    std::string other = c.name + "_other";
    admin.admin().create_database(other, "first");
    CODE(AlreadyExists, admin.admin().create_database(other, "first"));
    admin.admin().create_database_if_not_exists(other, "ignored");
    Client::connect("database://" + other + ":first@127.0.0.1:" + port).close();
    admin.admin().set_password(other, "s3cr@t/2");
    CODE(AccessDenied, Client::connect("database://" + other + ":first@127.0.0.1:" + port));
    Client::connect("database://anything:s3cr%40t%2F2@127.0.0.1:" + port + "/" + other + "?pool=1&name=test").close();
    CODE(AccessDenied, Client::connect("database://nothing:" + PASSWORD + "@127.0.0.1:" + port));
    // A database's own password does not administer the server.
    CODE(AccessDenied, c.db.admin().list_databases());
    CODE(AccessDenied, c.db.admin().create_database("x", "y"));
    admin.admin().drop_database(other);
    admin.admin().drop_database_if_exists(other);
    CODE(NotFound, admin.admin().drop_database(other));
    names = admin.admin().list_databases();
    CHECK(std::find(names.begin(), names.end(), other) == names.end());
    DbError unreachable = CODE(Connection, Client::connect("database://a:b@127.0.0.1:1"));
    CHECK(contains(unreachable.message(), "127.0.0.1:1"));
    // Times longer than a socket's timeout holds, which a URL may ask
    // for, are waited in pieces.
    Client::connect("database://" + PASSWORD + "@127.0.0.1:" + port + "/" + c.name + "?connect_timeout=1e10&statement_timeout=1e10").ping();
}

TEST(lazy_client_defers_connecting_until_first_request) {
    harness::Server& server = harness::shared_server();
    Case c;
    CODE(InvalidRequest, Client::lazy("not-a-url"));
    Client unreachable = Client::lazy("database://a:b@127.0.0.1:1");
    CODE(Connection, unreachable.ping());

    Client by_url = Client::lazy("database://" + c.name + ":" + PASSWORD + "@127.0.0.1:" + std::to_string(server.port()));
    by_url.create_table(TableDef("items").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
    by_url.insert(Insert::into("items").set("id", 7));

    Client by_config = Client::lazy(server.config(c.name));
    std::optional<Row> row = by_config.get("items", {7});
    CHECK(row && (*row)["id"] == Value(7));
    by_config.close();
    by_config.ping();
}

TEST(check_checkpoint_stats_dump_and_restore) {
    harness::Server& server = harness::shared_server();
    Case c;
    Client& db = c.db;
    db.create_table(users());
    db.insert(Insert::into("users").columns({"name", "age"}).values({"ann", 30}).values({"bob", 40}));
    db.admin().checkpoint();
    CHECK(contains(db.admin().check(), "users"));
    CHECK(contains(db.admin().stats(), "optimistic transactions"));

    std::stringstream dump;
    std::uint64_t written = db.admin().dump(dump);
    CHECK_EQ(written, static_cast<std::uint64_t>(dump.str().size()));
    CHECK(written > 0);
    // A dump whose last bytes cannot be written out is a failure, not a
    // count of bytes.
    struct Unflushable : std::stringbuf {
        int sync() override { return -1; }
    };
    Unflushable unflushable;
    std::ostream unwritable(&unflushable);
    CHECK_THROWS(std::ios_base::failure, db.admin().dump(unwritable));

    Client admin = server.admin();
    db.delete_(Delete::from("users").key({1}));
    std::istringstream again(dump.str());
    CODE(AlreadyExists, admin.admin().restore(again));
    std::istringstream replacing(dump.str());
    admin.admin().restore(replacing, true);
    // The database was replaced under the old connections: they are told
    // to reconnect, and a new client reads what the dump held.
    CODE(Unavailable, db.query(Query::table("users").planned()));
    Client restored = Client::connect(server.config(c.name));
    CHECK_EQ(restored.query(Query::table("users").planned()).column("name"), (std::vector<Value>{"ann", "bob"}));
    std::istringstream half(dump.str().substr(0, written / 2));
    CODE(InvalidRequest, admin.admin().restore(half, true));
    CHECK_EQ(restored.query(Query::table("users").planned()).column("name"), (std::vector<Value>{"ann", "bob"}));
}

// ------------------------------------------------------------------- roles

namespace {
/// A database with users and orders, and a role `reader` that may read
/// users.
struct RoleCase : Case {
    harness::Server& server;

    RoleCase() : server(static_cast<harness::Server&>(place)) {
        db.create_table(users());
        db.create_table(orders());
        db.insert(Insert::into("users").set("name", "ann"));
        db.roles().create("reader", "reader-password");
        db.roles().grant("reader", Rights::READ, "users");
    }

    Config config(std::optional<std::string> role, const std::string& password) const {
        Config c = server.config(name, password);
        c.role = std::move(role);
        c.pool_size = 1;
        return c;
    }
};
}  // namespace

TEST(a_role_does_what_it_was_granted_and_nothing_else) {
    harness::shared_server();
    RoleCase c;
    // The role is named in the greeting's database, which this client's
    // protocol version has like every other.
    Client reader = Client::connect(c.config("reader", "reader-password"));
    CHECK_EQ(reader.query(Query::table("users").planned().columns({"name"})).column(), std::vector<Value>{"ann"});
    Client by_url = Client::connect("database://" + c.name + ":reader-password@127.0.0.1:" + std::to_string(c.server.port()) + "?role=reader");
    CHECK_EQ(by_url.query(Query::table("users").planned()).size(), std::size_t{1});

    // No statement reads or changes a table without the right, and the
    // refusal names the role.
    DbError read = CODE(AccessDenied, reader.query(Query::table("orders").planned()));
    CHECK(contains(read.message(), "role \"reader\""));
    CHECK(contains(read.message(), "\"orders\""));
    std::vector<DbError> refused = {
        CODE(AccessDenied, reader.insert(Insert::into("users").set("name", "bob"))),
        CODE(AccessDenied, reader.update(Update::table("users").planned().filter(col("name").eq("ann")).set("age", 1))),
        CODE(AccessDenied, reader.delete_(Delete::from("users").planned().filter(col("name").eq("ann")))),
        CODE(AccessDenied, reader.drop_table("users")),
    };
    for (const DbError& e : refused) CHECK(contains(e.message(), "role \"reader\""));
    // The role is still served after a refusal, and nothing was changed.
    Rows left = reader.query(Query::table("users").planned().columns({"name", "age"}));
    CHECK_EQ(left.size(), std::size_t{1});
    CHECK_EQ(left[0].values(), (std::vector<Value>{"ann", 0}));

    // The database's own password does beside the role what it always did.
    c.db.insert(Insert::into("users").set("name", "bob"));
    CHECK_EQ(c.db.query(Query::table("orders").planned()).size(), std::size_t{0});
    CHECK_EQ(reader.query(Query::table("users").planned().columns({"name"}).order_by(col("name"))).column(), (std::vector<Value>{"ann", "bob"}));
}

TEST(a_role_connects_with_its_own_password_and_no_other) {
    harness::shared_server();
    RoleCase c;
    Client::connect(c.config("reader", "reader-password")).close();
    CODE(AccessDenied, Client::connect(c.config("reader", "not-the-password")));
    CODE(AccessDenied, Client::connect(c.config("reader", PASSWORD)));
    CODE(AccessDenied, Client::connect(c.config("nobody", "reader-password")));
    CODE(AccessDenied, Client::connect("database://" + c.name + ":" + PASSWORD + "@127.0.0.1:" + std::to_string(c.server.port()) + "?role=reader"));
    // The role's password is not the database's.
    CODE(AccessDenied, Client::connect(c.config(std::nullopt, "reader-password")));
    // A role that was dropped connects no more.
    c.db.roles().drop("reader");
    CODE(AccessDenied, Client::connect(c.config("reader", "reader-password")));
}

TEST(a_revoke_binds_the_next_statement_of_a_role_already_connected) {
    harness::shared_server();
    RoleCase c;
    Client reader = Client::connect(c.config("reader", "reader-password"));
    CHECK_EQ(reader.query(Query::table("users").planned()).size(), std::size_t{1});
    // The revoke is answered when it is done, and the read that begins
    // after it goes over the connection made before it.
    c.db.roles().revoke("reader", Rights::READ, "users");
    DbError refused = CODE(AccessDenied, reader.query(Query::table("users").planned()));
    CHECK(contains(refused.message(), "role \"reader\""));
    c.db.roles().grant_everywhere("reader", Rights::READ);
    CHECK_EQ(reader.query(Query::table("users").planned()).size(), std::size_t{1});
    CHECK_EQ(reader.query(Query::table("orders").planned()).size(), std::size_t{0});
}

// ------------------------------------------------------ prepared statements

TEST(a_prepared_statement_runs_with_the_values_it_is_given) {
    Transactions c;
    Client& db = c.db;
    Prepared by_id(Query::table("accounts").key({param(0)}).columns({"balance"}));
    CHECK_EQ(db.execute(by_id, {1}).column("balance"), ints({100}));
    CHECK_EQ(db.execute(by_id, {3}).size(), std::size_t{0});
    Prepared open(Insert::into("accounts").set("id", param(0)).set("balance", param(1)));
    CHECK_EQ(db.execute(open, {3, 30}).affected(), std::uint64_t{1});
    Prepared pay(Update::table("accounts").key({param(0)}).set("balance", col("balance") - param(1)));
    db.transaction([&](Transaction& tx) {
        tx.execute(pay, {1, 10});
        tx.execute(pay, {3, 10});
        CHECK_EQ(tx.execute(by_id, {3}).column("balance"), ints({20}));
    });
    CHECK_EQ(balance(db, 1), std::int64_t{90});
    CHECK_EQ(balance(db, 3), std::int64_t{20});
    Prepared close(Delete::from("accounts").key({param(0)}));
    CHECK_EQ(db.execute(close, {3}).affected(), std::uint64_t{1});
    // A value is checked where it is used, as one written in would be;
    // a parameter no value was given for is refused.
    CODE(UniqueViolation, db.execute(open, {1, 0}));
    CODE(InvalidRequest, db.execute(by_id));
    CHECK_THROWS(std::out_of_range, param(-1));
    CHECK_THROWS(std::out_of_range, param(std::int64_t{1} << 32));
}

TEST(a_connection_sends_a_statement_once_and_names_it_by_its_number_after) {
    harness::Server& server = harness::shared_server();
    Transactions c;
    namespace rq = codec::request;
    auto count = [](const codec::Response& r) { return std::get<codec::response::Rows>(r).rows.rows.size(); };
    const rq::Prepared every{1, codec::boxed(rq::Query{Query::table("accounts").planned().spec()}), {}};
    const rq::Prepared nothing{1, codec::boxed(rq::Query{Query::table("nothing").planned().spec()}), {}};
    Conn conn(server.config(c.name));
    CHECK_EQ(count(conn.call(every)), std::size_t{2});
    // Number 1 is kept, so its statement is not sent again: here the
    // server runs the one it kept, which reads a table that is there.
    CHECK_EQ(count(conn.call(nothing)), std::size_t{2});
    // A connection that kept nothing is sent the statement.
    Conn fresh(server.config(c.name));
    CODE(NotFound, fresh.call(nothing));
    CODE(NotPrepared, fresh.call(rq::Prepared{77, nullptr, {}}));
}

TEST(a_statement_the_server_let_go_of_is_sent_again) {
    Transactions c;
    harness::Settings one;
    one.pool_size = 1;
    Client db = c.place.client(c.name, one);
    Prepared first(Query::table("accounts").key({param(0)}));
    // More statements than a connection keeps, used after `first`: the
    // server lets go of `first`, and the client finds out when it next
    // names it.
    auto crowd = [&] {
        for (std::int64_t n = 1; n <= 300; ++n) db.execute(Prepared(Query::table("accounts").key({param(0)}).limit(n)), {1});
    };
    CHECK_EQ(db.execute(first, {1}).size(), std::size_t{1});
    crowd();
    CHECK_EQ(db.execute(first, {1}).size(), std::size_t{1});
    crowd();
    CHECK_EQ(db.batch(Batch().add_prepared(first, {2})).at(0).size(), std::size_t{1});
    crowd();
    CHECK_EQ(db.read([&](Transaction& tx) { return tx.execute(first, {2}).size(); }), std::size_t{1});
    crowd();
    CHECK_EQ(db.explain_prepared(first, {2}).rows_returned, std::uint64_t{1});
}

// ------------------------------------------- transactions begun with a statement

namespace {
/// Whether a writer could begin now: one that waits a tenth of a second
/// for the write lock begins, and is rolled back.
struct Probe {
    Client client;
    explicit Probe(harness::Place& place, const std::string& name) : client(place.client(name, hurried())) {}

    static harness::Settings hurried() {
        harness::Settings s;
        s.lock_wait = std::chrono::milliseconds(100);
        return s;
    }

    bool free() {
        try {
            client.begin().rollback();
            return true;
        } catch (const DbError& e) {
            if (e.code() != ErrorCode::LockTimeout) throw;
            return false;
        }
    }
};
}  // namespace

TEST(a_transaction_run_by_the_client_begins_with_its_first_statement) {
    Transactions c;
    Client& db = c.db;
    Probe probe(c.place, c.name);
    db.exclusive([&](Transaction& tx) {
        CHECK(probe.free());
        balance(tx, 1);
        CHECK(!probe.free());
        tx.update(set_balance(1, 5));
    });
    CHECK(probe.free());
    // A statement that could not be sent begins nothing: the next does.
    db.exclusive([&](Transaction& tx) {
        CHECK_THROWS(std::out_of_range, tx.query(Query::table("accounts").planned().offset(-1)));
        CHECK(probe.free());
        tx.update(set_balance(2, 6));
        CHECK(!probe.free());
    });
    CHECK_EQ(balance(db, 1), std::int64_t{5});
    CHECK_EQ(balance(db, 2), std::int64_t{6});
    // A reading transaction sees the moment of its first statement.
    db.read([&](Transaction& tx) {
        db.update(set_balance(1, 7));
        CHECK_EQ(balance(tx, 1), std::int64_t{7});
        db.update(set_balance(1, 8));
        CHECK_EQ(balance(tx, 1), std::int64_t{7});
        return 0;
    });
    // A first statement that ran and failed leaves the transaction as any
    // failed statement does.
    CODE(TransactionAborted, db.exclusive([&](Transaction& tx) {
        CODE(NotFound, tx.query(Query::table("nothing").planned()));
        CODE(TransactionAborted, balance(tx, 1));
    }));
    // One that could not begin leaves a transaction that runs nothing,
    // whose commit answers why.
    Transaction holder = probe.client.begin();
    Client waiting = c.place.client(c.name, Probe::hurried());
    CODE(LockTimeout, waiting.exclusive([&](Transaction& tx) {
        CODE(LockTimeout, tx.update(set_balance(1, 0)));
        CODE(TransactionAborted, balance(tx, 2));
    }));
    holder.rollback();
    CHECK_EQ(balance(db, 1), std::int64_t{8});
    // Explained, a first statement begins it too.
    CHECK_EQ(db.read([&](Transaction& tx) { return tx.explain(Query::table("accounts").key({1})).rows_returned; }), std::uint64_t{1});
}

namespace {
/// Runs `db.transaction` once, and gives each run it made: `o` beside the
/// other writers, `e` as the only one. A run beside the others conflicts,
/// made to by another writer's commit, unless `commits`.
std::string runs_of(Client& db, Probe& probe, bool commits) {
    std::string runs;
    db.transaction([&](Transaction& tx) {
        balance(tx, 1);
        std::unique_ptr<Transaction> other;
        try {
            other = std::make_unique<Transaction>(probe.client.begin());
        } catch (const DbError& e) {
            if (e.code() != ErrorCode::LockTimeout) throw;
        }
        runs += other ? 'o' : 'e';
        if (other) {
            if (!commits) other->update(set_balance(1, col("balance") + 1));
            other->commit();
        }
        tx.update(set_balance(2, col("balance") + 1));
    });
    return runs;
}
}  // namespace

TEST(a_client_where_conflicts_are_the_rule_goes_straight_to_the_write_lock) {
    Transactions c;
    Probe probe(c.place, c.name);
    // A client of its own, whose count of conflicts begins at none.
    Client db = c.place.client(c.name);
    // Each first run that conflicts counts two, and from eight on the
    // client is contended: a conflicted transaction is not run beside the
    // others a second time.
    for (int n = 0; n < 3; ++n) CHECK_EQ(runs_of(db, probe, false), "ooe");
    CHECK_EQ(runs_of(db, probe, false), "oe");
    // Contended, one transaction in eight is still run beside the others
    // first, and the rest go straight to the write lock.
    CHECK_EQ(runs_of(db, probe, false), "oe");
    for (int n = 0; n < 7; ++n) CHECK_EQ(runs_of(db, probe, false), "e");
    // That one commits, and counts for the eight: the client is no longer
    // contended, and a conflicted transaction is run beside the others
    // twice again.
    CHECK_EQ(runs_of(db, probe, true), "o");
    CHECK_EQ(runs_of(db, probe, false), "ooe");
}

TEST(optimistic_runs_says_how_many_runs_are_made_beside_the_others) {
    harness::Server& server = harness::shared_server();
    Transactions c;
    Probe probe(c.place, c.name);
    for (std::size_t n : {0, 1, 2, 3}) {
        Config config = server.config(c.name);
        config.optimistic_runs = n;
        Client db = Client::connect(config);
        CHECK_EQ(runs_of(db, probe, false), std::string(n, 'o') + "e");
    }
    Client by_url = Client::connect("database://" + c.name + ":" + PASSWORD + "@127.0.0.1:" + std::to_string(server.port()) + "?optimistic_runs=1");
    CHECK_EQ(by_url.config().optimistic_runs, std::size_t{1});
    CHECK_EQ(runs_of(by_url, probe, false), "oe");
}

// ------------------------------------------------------------------ batches

TEST(a_batch_runs_whole_or_not_at_all) {
    Transactions c;
    Client& db = c.db;
    Prepared by_id(Query::table("accounts").key({param(0)}));
    std::vector<Rows> results = db.batch(Batch()
                                             .add(set_balance(1, col("balance") - 30).filter(col("balance").ge(30)))
                                             .expect(1)
                                             .add(set_balance(2, col("balance") + 30))
                                             .expect(1)
                                             .add(Insert::into("accounts").set("id", 3).set("balance", 0).returning({"id"}))
                                             .add_prepared(by_id, {1})
                                             .add(Query::table("accounts").planned())
                                             .add(Delete::from("accounts").key({3})));
    CHECK_EQ(results.size(), std::size_t{6});
    CHECK_EQ(results[0].affected(), std::uint64_t{1});
    CHECK_EQ(results[2].column("id"), ints({3}));
    CHECK_EQ(results[3].column("balance"), ints({70}));
    CHECK_EQ(results[4].size(), std::size_t{3});
    CHECK_EQ(results[5].affected(), std::uint64_t{1});
    CHECK_EQ(balance(db, 2), std::int64_t{130});

    // A statement that does not affect as many rows as expected stops the
    // batch, and nothing of it takes effect.
    DbError unmet = CODE(Unmet, db.batch(Batch().add(set_balance(2, 0)).add(set_balance(1, col("balance") - 100).filter(col("balance").ge(100))).expect(1)));
    CHECK(contains(unmet.message(), "2"));
    CHECK_EQ(balance(db, 2), std::int64_t{130});
    // Nor does a statement's own failure.
    DbError failed = CODE(UniqueViolation, db.batch(Batch().add(set_balance(2, 0)).add(Insert::into("accounts").set("id", 1).set("balance", 0))));
    CHECK(contains(failed.message(), "2"));
    CHECK_EQ(balance(db, 2), std::int64_t{130});
    // A query's expect is the rows it returns.
    CODE(Unmet, db.batch(Batch().add(Query::table("accounts").planned()).expect(1)));
    CHECK_EQ(db.batch(Batch().add(Query::table("accounts").planned()).expect(2)).at(0).size(), std::size_t{2});
    // A batch of nothing sends nothing.
    CHECK(Client::lazy("database://a:b@127.0.0.1:1").batch(Batch()).empty());
    CHECK_THROWS(std::out_of_range, Batch().add(Query::table("accounts").planned()).expect(-1));
}

// ------------------------------------------------------------------ explain

TEST(explain_says_what_a_query_read_and_which_way) {
    Transactions c;
    Client& db = c.db;
    Explained one = db.explain(Query::table("accounts").key({1}));
    CHECK_EQ(one.rows_read, std::uint64_t{1});
    CHECK_EQ(one.rows_returned, std::uint64_t{1});
    CHECK_EQ(one.index_entries, std::uint64_t{0});
    CHECK_EQ(one.way, std::string("\"accounts\" by its primary key"));
    // The whole table, asked for and chosen.
    Explained whole = db.explain(Query::table("accounts").whole());
    CHECK_EQ(whole.rows_returned, std::uint64_t{2});
    CHECK_EQ(whole.way, std::string("\"accounts\" by the whole table"));
    CHECK_EQ(db.explain(Query::table("accounts").planned()).way, std::string("\"accounts\" by the whole table, chosen"));
    CHECK_EQ(db.explain(Query::table("accounts").planned().filter(col("id").lt(2))).way, std::string("\"accounts\" by its primary key, chosen"));
    CHECK_EQ(db.query(Query::table("accounts").whole().filter(col("balance").eq(100))).size(), std::size_t{2});
    Prepared by_id(Query::table("accounts").key({param(0)}));
    CHECK_EQ(db.explain_prepared(by_id, {2}).rows_returned, std::uint64_t{1});
    CODE(NotFound, db.explain(Query::table("nothing").planned()));
}

namespace {
/// A query on `accounts` whose filter is nested as deep as a query sent
/// alone may be: the deepest one the client encodes.
Query deepest_query() {
    auto with = [](unsigned levels) {
        Expr filter = col("id").eq(1);
        for (unsigned i = 0; i < levels; ++i) filter = !filter;
        return Query::table("accounts").planned().filter(filter);
    };
    unsigned levels = 0;
    for (;; ++levels) {
        try {
            codec::encode_request(codec::request::Query{with(levels + 1).spec()}, 0);
        } catch (const std::out_of_range&) {
            break;
        }
    }
    CHECK(levels > 90);
    return with(levels);
}
}  // namespace

TEST(a_query_as_deep_as_may_be_sent_alone_may_be_sent_inside_another_request) {
    Transactions c;
    Client& db = c.db;
    Query deep = deepest_query();
    std::size_t alone = db.query(deep).size();
    // As a transaction's first statement, which begins it.
    CHECK_EQ(db.exclusive([&](Transaction& tx) { return tx.query(deep).size(); }), alone);
    CHECK_EQ(db.transaction([&](Transaction& tx) { return tx.query(deep).size(); }), alone);
    CHECK_EQ(db.read([&](Transaction& tx) { return tx.query(deep).size(); }), alone);
    // Explained, alone and as a transaction's first statement.
    CHECK_EQ(db.explain(deep).rows_returned, std::uint64_t{alone});
    CHECK_EQ(db.read([&](Transaction& tx) { return tx.explain(deep).rows_returned; }), std::uint64_t{alone});
    // Prepared, on its first run and explained, and in a batch.
    Prepared prepared(deep);
    CHECK_EQ(db.execute(prepared).size(), alone);
    Prepared explained(deep);
    CHECK_EQ(db.explain_prepared(explained, {}).rows_returned, std::uint64_t{alone});
    std::vector<Rows> results = db.batch(Batch().add(deep).add_prepared(Prepared(deep)));
    CHECK_EQ(results.at(0).size(), alone);
    CHECK_EQ(results.at(1).size(), alone);
}

// ------------------------------------------------------------- roles, by API

TEST(roles_are_made_granted_listed_and_dropped) {
    harness::Server& server = harness::shared_server();
    Case c;
    c.db.create_table(users());
    c.db.insert(Insert::into("users").set("name", "ann"));
    Roles roles = c.db.roles();
    roles.create("clerk", "first");
    CODE(AlreadyExists, roles.create("clerk", "other"));
    roles.create_if_not_exists("clerk", "ignored");
    roles.grant("clerk", Rights::READ | Rights::INSERT, "users");
    roles.grant_everywhere("clerk", Rights::READ);
    std::vector<RoleRights> listed = roles.list();
    CHECK_EQ(listed.size(), std::size_t{2});
    CHECK(listed.at(0) == (RoleRights{"clerk", std::nullopt, Rights::READ}));
    CHECK(listed.at(1) == (RoleRights{"clerk", std::string("users"), Rights::READ | Rights::INSERT}));
    // A right held on every table is not taken on one.
    CODE(InvalidRequest, roles.revoke("clerk", Rights::READ, "users"));
    roles.revoke("clerk", Rights::INSERT, "users");

    auto as_clerk = [&](const std::string& password) {
        Config config = server.config(c.name, password);
        config.role = "clerk";
        return Client::connect(config);
    };
    Client clerk = as_clerk("first");
    CHECK_EQ(clerk.query(Query::table("users").planned()).size(), std::size_t{1});
    CODE(AccessDenied, clerk.insert(Insert::into("users").set("name", "bob")));
    // A role manages no roles.
    CODE(AccessDenied, clerk.roles().create("other", "x"));
    roles.set_password("clerk", "second");
    CODE(AccessDenied, as_clerk("first"));
    as_clerk("second").close();
    roles.revoke_everywhere("clerk", Rights::ALL);
    CODE(AccessDenied, clerk.query(Query::table("users").planned()));
    CHECK(roles.list() == (std::vector<RoleRights>{{"clerk", std::nullopt, Rights::NONE}}));
    roles.drop("clerk");
    CODE(NotFound, roles.drop("clerk"));
    roles.drop_if_exists("clerk");
    CHECK(roles.list().empty());
}

// ------------------------------------------------------------ the archive

TEST(the_archive_brings_a_database_back_as_of_any_commit) {
    if (harness::embedded()) check::skip(harness::SERVER_ALONE);
    harness::Options options;
    options.archive = harness::temp_dir();
    harness::Server& own = harness::own_server("archive", options);
    Client admin = own.admin();
    Client db = own.client("shop");
    db.create_table(TableDef("orders").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
    CHECK(contains(admin.admin().base({"shop"}), "shop"));
    for (int id = 0; id < 5; ++id) db.insert(Insert::into("orders").set("id", id));
    admin.admin().checkpoint();
    const Timestamp between = db.now();
    std::this_thread::sleep_for(std::chrono::milliseconds(5));
    db.delete_(Delete::from("orders").planned().filter(col("id").ge(3)));
    admin.admin().checkpoint();
    // Each commit is listed with its position: the one before the
    // delete is the moment to go back to.
    std::string listed = admin.admin().archive("shop", true);
    CHECK(contains(admin.admin().archive(), "whole"));
    std::vector<std::string> positions;
    std::istringstream lines(listed);
    for (std::string line; std::getline(lines, line);) {
        if (contains(line, " bytes") && !contains(line, "base")) positions.push_back(line.substr(0, line.find(' ')));
    }
    CHECK_EQ(positions.size(), std::size_t{7});
    const std::string& at = positions.at(5);
    const Moment before = Moment::position(std::stoull(at.substr(0, at.find(':'))), std::stoull(at.substr(at.find(':') + 1)));

    CODE(AccessDenied, db.admin().recover("shop", before, "shop", true, ""));
    CODE(AlreadyExists, admin.admin().recover("shop", before, "shop", false, ""));
    CHECK(contains(CODE(InvalidRequest, admin.admin().recover("shop", before, "copy", false, "")).message(), "no password yet"));
    CODE(NotFound, admin.admin().recover("none", before, "copy", false, PASSWORD));

    CHECK(contains(admin.admin().recover("shop", before, "copy", false, "copy-password"), "restored from"));
    Client copy = Client::connect(own.config("copy", "copy-password"));
    CHECK_EQ(copy.query(Query::table("orders").planned()).size(), std::size_t{5});
    // As of a time: the database's, or one before what the archive
    // holds of it.
    admin.admin().recover("shop", Moment::time(between), "then", false, PASSWORD);
    CHECK_EQ(Client::connect(own.config("then")).query(Query::table("orders").planned()).size(), std::size_t{5});
    DbError early = CODE(InvalidRequest, admin.admin().recover("shop", Moment::time(std::int64_t{0}), "early", false, PASSWORD));
    CHECK(contains(early.message(), "cannot be restored to that moment"));
    // Over itself, to its end: the connections it had are told.
    admin.admin().recover("shop", Moment::end(), "shop", true, "");
    CODE(Unavailable, db.query(Query::table("orders").planned()));
    CHECK_EQ(db.query(Query::table("orders").planned()).size(), std::size_t{3});

    // A server without an archive says so.
    DbError plain = CODE(InvalidRequest, harness::shared_server().admin().admin().base());
    CHECK(contains(plain.message(), "DATABASE_ARCHIVE"));
}

// ----------------------------------------------------------- moving, clusters

namespace {
// Until `awaited` stops failing with Unavailable. A hold that is let go of
// closes its connection, and the server lets go of the database when its
// session reads the end of that connection, a moment later and later still
// on a loaded machine. Each try asks the server the very thing awaited, so
// a slow machine makes the wait longer, not the test wrong; the deadline is
// only there so that a server that never lets go fails the test.
template <class F>
auto once_let_go(F awaited) -> decltype(awaited()) {
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
    for (;;) {
        try {
            return awaited();
        } catch (const DbError& e) {
            if (e.code() != ErrorCode::Unavailable || std::chrono::steady_clock::now() > deadline) throw;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(2));
    }
}
}  // namespace

TEST(a_held_database_takes_no_write_until_it_is_let_go) {
    harness::Server& server = harness::shared_server();
    harness::need_cluster(server);
    Transactions c;
    Client& db = c.db;
    Client admin = server.admin();
    {
        Held held = admin.admin().hold(c.name);
        CHECK_EQ(held.name(), c.name);
        DbError refused = CODE(Unavailable, db.update(set_balance(1, 0)));
        CHECK(contains(refused.message(), "being moved"));
        CODE(Unavailable, db.batch(Batch().add(set_balance(1, 0))));
        CHECK_EQ(balance(db, 1), std::int64_t{100});
        // One holder at a time, and only the administrator.
        CODE(Unavailable, server.admin().admin().hold(c.name));
        CODE(AccessDenied, db.admin().hold(c.name));
        CODE(NotFound, admin.admin().hold("nothing"));
    }
    // Gone, the hold's connection closes, and the server lets go when it
    // sees that.
    once_let_go([&] { db.update(set_balance(1, 1)); });
    CHECK_EQ(balance(db, 1), std::int64_t{1});
    Held again = admin.admin().hold(c.name);
    again.release();
    again.release();
    CHECK(contains(CODE(InvalidRequest, again.drop_database()).message(), "let go of already"));
    // Let go of by release() as by going out of scope: the next hold is
    // taken once the server has seen the connection end.
    Held last = once_let_go([&] { return admin.admin().hold(c.name); });
    last.drop_database();
    std::vector<std::string> names = admin.admin().list_databases();
    CHECK(std::find(names.begin(), names.end(), c.name) == names.end());
}

TEST(a_database_moves_to_another_server_with_everything_it_holds) {
    if (harness::embedded()) check::skip(harness::SERVER_ALONE);
    harness::Server& from = harness::own_server("move-from");
    harness::need_cluster(from);
    harness::Server& to = harness::own_server("move-to");
    Client shop = from.client("shop");
    shop.create_table(users());
    for (const char* name : {"ann", "bob"}) shop.insert(Insert::into("users").set("name", name));
    shop.roles().create("reporting", "role-password");
    shop.roles().grant("reporting", Rights::READ, "users");
    Client stays = from.client("stays");
    stays.create_table(users());

    CHECK(move_database(from.admin(), to.admin(), "shop") > 0);
    CHECK_EQ(from.admin().admin().list_databases(), std::vector<std::string>{"stays"});
    CHECK_EQ(to.admin().admin().list_databases(), std::vector<std::string>{"shop"});
    CODE(Unavailable, shop.query(Query::table("users").planned()));
    Client moved = Client::connect(to.config("shop"));
    CHECK_EQ(moved.query(Query::table("users").planned().columns({"name"})).column(), (std::vector<Value>{"ann", "bob"}));
    Config reporting = to.config("shop", "role-password");
    reporting.role = "reporting";
    CHECK_EQ(Client::connect(reporting).query(Query::table("users").planned()).size(), std::size_t{2});

    // A move that cannot be made changes nothing.
    from.client("shop");
    DbError there = CODE(AlreadyExists, move_database(from.admin(), to.admin(), "shop"));
    CHECK(contains(there.message(), "the destination already has a database \"shop\": nothing was moved"));
    CODE(AlreadyExists, move_database(from.admin(), from.admin(), "stays"));
    CODE(NotFound, move_database(from.admin(), to.admin(), "nothing"));
    CODE(AccessDenied, move_database(stays, to.admin(), "stays"));
    stays.insert(Insert::into("users").set("name", "cat"));
    CHECK_EQ(to.admin().admin().list_databases(), std::vector<std::string>{"shop"});
}

namespace {
/// A TCP forwarder on a port of its own to a server's: each connection
/// carries what the client sends until it has carried `limit` bytes to the
/// server, and is then closed both ways, as a network cut leaves it.
class Cutter {
public:
    Cutter(std::uint16_t onward, std::size_t limit) : onward_(onward), limit_(limit) {
        listener_ = ::socket(AF_INET, SOCK_STREAM, 0);
        sockaddr_in at{};
        at.sin_family = AF_INET;
        at.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        socklen_t length = sizeof at;
        if (listener_ < 0 || ::bind(listener_, reinterpret_cast<sockaddr*>(&at), sizeof at) != 0 || ::listen(listener_, 8) != 0 ||
            ::getsockname(listener_, reinterpret_cast<sockaddr*>(&at), &length) != 0) {
            check::fail("cannot listen for a forwarder");
        }
        port_ = ntohs(at.sin_port);
        if (::pipe(stop_) != 0) check::fail("cannot make a forwarder's stop pipe");
        accepting_ = std::thread([this] {
            for (;;) {
                pollfd fds[2] = {{listener_, POLLIN, 0}, {stop_[0], POLLIN, 0}};
                if (::poll(fds, 2, -1) < 0 || fds[1].revents != 0) return;
                const int client = ::accept(listener_, nullptr, nullptr);
                if (client < 0) return;
                const int server = ::socket(AF_INET, SOCK_STREAM, 0);
                sockaddr_in to{};
                to.sin_family = AF_INET;
                to.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
                to.sin_port = htons(onward_);
                if (server < 0 || ::connect(server, reinterpret_cast<sockaddr*>(&to), sizeof to) != 0) {
                    if (server >= 0) ::close(server);
                    ::close(client);
                    continue;
                }
#ifdef SO_NOSIGPIPE
                // Where send has no MSG_NOSIGNAL, a peer gone is an error
                // here too, not a SIGPIPE.
                const int no_sigpipe = 1;
                ::setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &no_sigpipe, sizeof no_sigpipe);
                ::setsockopt(server, SOL_SOCKET, SO_NOSIGPIPE, &no_sigpipe, sizeof no_sigpipe);
#endif
                std::lock_guard<std::mutex> lock(mutex_);
                pairs_.push_back({client, server});
                carrying_.emplace_back([this, client, server] { carry(client, server); });
            }
        });
    }
    ~Cutter() {
        const char stop = 0;
        (void)!::write(stop_[1], &stop, 1);
        accepting_.join();
        {
            std::lock_guard<std::mutex> lock(mutex_);
            for (const auto& [client, server] : pairs_) {
                ::shutdown(client, SHUT_RDWR);
                ::shutdown(server, SHUT_RDWR);
            }
        }
        for (std::thread& t : carrying_) t.join();
        for (const auto& [client, server] : pairs_) {
            ::close(client);
            ::close(server);
        }
        ::close(stop_[0]);
        ::close(stop_[1]);
        ::close(listener_);
    }
    Cutter(const Cutter&) = delete;
    Cutter& operator=(const Cutter&) = delete;
    std::uint16_t port() const { return port_; }

private:
    static bool send_all(int fd, const char* data, std::size_t size) {
        while (size > 0) {
            const ssize_t sent = ::send(fd, data, size, MSG_NOSIGNAL);
            if (sent <= 0) return false;
            data += sent;
            size -= static_cast<std::size_t>(sent);
        }
        return true;
    }
    void carry(int client, int server) {
        std::thread back([client, server] {
            char buf[8192];
            for (;;) {
                const ssize_t got = ::recv(server, buf, sizeof buf, 0);
                if (got <= 0 || !send_all(client, buf, static_cast<std::size_t>(got))) return;
            }
        });
        char buf[8192];
        std::size_t carried = 0;
        while (carried < limit_) {
            const ssize_t got = ::recv(client, buf, sizeof buf, 0);
            if (got <= 0 || !send_all(server, buf, static_cast<std::size_t>(got))) break;
            carried += static_cast<std::size_t>(got);
        }
        // Both ways closed, as a network cut leaves them.
        ::shutdown(client, SHUT_RDWR);
        ::shutdown(server, SHUT_RDWR);
        back.join();
    }

    std::uint16_t onward_;
    std::size_t limit_;
    int listener_ = -1;
    int stop_[2] = {-1, -1};
    std::uint16_t port_ = 0;
    std::thread accepting_;
    std::mutex mutex_;
    std::vector<std::pair<int, int>> pairs_;
    std::vector<std::thread> carrying_;
};
}  // namespace

// R-O15: a connection to the destination lost during the restore. The
// move cannot tell from here whether the restore's end reached the
// destination, which then put the database in place, so it says what to
// look at; this one is cut before the end, and the destination has none.
TEST(a_move_whose_connection_to_the_destination_is_lost_says_what_to_look_at) {
    if (harness::embedded()) check::skip(harness::SERVER_ALONE);
    harness::Server& from = harness::own_server("cut-move-from");
    harness::need_cluster(from);
    harness::Server& to = harness::own_server("cut-move-to");
    Client shop = from.client("shop");
    shop.create_table(TableDef("events")
                          .column(ColumnDef("id", Type::Int))
                          .column(ColumnDef("body", Type::Text).default_(""))
                          .primary_key({"id"}));
    const std::string body(4000, 'x');
    Insert insert = Insert::into("events").columns({"id", "body"});
    for (std::int64_t id = 0; id < 100; ++id) insert = insert.values({id, body});
    shop.insert(insert);

    // The destination reached through a forwarder that cuts a connection
    // once it has carried 64 KiB to the server: part way through the dump
    // of 400 KB, and long after the greeting.
    Cutter cutter(to.port(), 64u << 10);
    Config through = to.config();
    through.port = cutter.port();
    Client destination = Client::connect(through);

    DbError lost = CODE(Connection, move_database(from.admin(), destination, "shop"));
    const std::string start = "database \"shop\" was not moved: the connection to the destination was lost (";
    const std::string end = "); it takes writes again here; if the destination now has \"shop\" (`database list` there), drop it there";
    CHECK(lost.message().rfind(start, 0) == 0);
    CHECK(lost.message().size() >= start.size() + end.size() &&
          lost.message().compare(lost.message().size() - end.size(), end.size(), end) == 0);
    // It is here, taking writes once the source has seen the holding
    // connection close; and cut before its end, the restore kept nothing
    // there.
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
    for (;;) {
        try {
            shop.insert(Insert::into("events").set("id", std::int64_t{100}));
            break;
        } catch (const DbError& e) {
            if (e.code() != ErrorCode::Unavailable || std::chrono::steady_clock::now() > deadline) throw;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
    }
    CHECK_EQ(shop.query(Query::table("events").planned()).size(), std::size_t{101});
    CHECK(to.admin().admin().list_databases().empty());
}

TEST(servers_of_a_cluster_hand_a_database_on) {
    // A binary without `cluster` would not start as one of a cluster.
    harness::need_cluster(harness::shared_server());
    harness::Options options;
    options.archive = harness::temp_dir();
    options.cluster = harness::temp_dir();
    harness::Server& one = harness::own_server("cluster-one", options);
    harness::Server& two = harness::own_server("cluster-two", options);
    Client db = one.client("shop");
    db.create_table(users());
    db.insert(Insert::into("users").set("name", "ann"));
    // The server that does not have it takes it only by force; it lets
    // go of none it does not have.
    CODE(Unavailable, two.admin().admin().attach("shop"));
    CODE(NotFound, two.admin().admin().detach("shop"));
    one.admin().admin().detach("shop");
    two.admin().admin().attach("shop");
    two.admin().admin().attach("shop");
    CHECK_EQ(Client::connect(two.config("shop")).query(Query::table("users").planned()).size(), std::size_t{1});
    two.admin().admin().detach("shop");
    one.admin().admin().attach("shop");
    CHECK_EQ(Client::connect(one.config("shop")).query(Query::table("users").planned()).size(), std::size_t{1});
    // A server of no cluster has nothing to attach.
    DbError alone = CODE(InvalidRequest, harness::shared_server().admin().admin().attach("shop"));
    CHECK(contains(alone.message(), "not one of a cluster"));
}

TEST(a_sharded_database_is_one_database_to_its_client) {
    // A binary without `cluster` would not start as one of a cluster.
    harness::need_cluster(harness::shared_server());
    harness::Options options;
    options.archive = harness::temp_dir();
    options.cluster = harness::temp_dir();
    harness::Server& own = harness::own_server("sharded", options);
    Client admin = own.admin();
    admin.admin().create_sharded_database("shop", PASSWORD, 2);
    CODE(AlreadyExists, admin.admin().create_sharded_database("shop", PASSWORD, 2));
    admin.admin().create_sharded_database_if_not_exists("shop", PASSWORD, 2);
    CHECK_EQ(admin.admin().list_databases(), std::vector<std::string>{"shop"});
    Client db = Client::connect(own.config("shop"));

    // A table says how it is split when it is made: by the first columns
    // of its primary key, or not at all, a copy in every shard.
    TableDef orders = TableDef("orders")
                          .column(ColumnDef("customer", Type::Int))
                          .column(ColumnDef("n", Type::Int))
                          .column(ColumnDef("item", Type::Int))
                          .primary_key({"customer", "n"});
    TableDef items = TableDef("items").column(ColumnDef("id", Type::Int)).column(ColumnDef("price", Type::Int)).primary_key({"id"});
    CODE(InvalidRequest, db.create_table(orders));
    db.create_sharded_table(orders, {"customer"});
    db.create_reference_table(items);
    db.insert(Insert::into("items").columns({"id", "price"}).values({1, 10}).values({2, 20}));
    std::vector<Value> customers;
    for (std::int64_t customer = 1; customer <= 20; ++customer) {
        customers.emplace_back(customer);
        CHECK_EQ(db.insert(Insert::into("orders").set("customer", customer).set("n", 1).set("item", 1)).affected(), std::uint64_t{1});
    }

    // A query that names no shard key is answered by both shards, and its
    // order and limit hold over the rows of both.
    CHECK_EQ(sorted(db.query(Query::table("orders").planned()).column("customer")), customers);
    CHECK_EQ(db.query(Query::table("orders").planned().order_by(col("customer").desc()).limit(3)).column("customer"), ints({20, 19, 18}));
    // Each shard is a database of its own, which holds the orders of its
    // customers and every item. Of two shards, customer 1 is in the first
    // and customer 2 in the second.
    Client first = Client::connect(own.config("shop--0"));
    Client second = Client::connect(own.config("shop--1"));
    CHECK(first.get("orders", {1, 1}).has_value());
    CHECK(second.get("orders", {2, 1}).has_value());
    CHECK_EQ(first.query(Query::table("orders").planned()).size() + second.query(Query::table("orders").planned()).size(), std::size_t{20});
    CHECK_EQ(first.query(Query::table("items").planned()).size(), std::size_t{2});
    CHECK_EQ(second.query(Query::table("items").planned()).size(), std::size_t{2});
    // A shard takes no row that is another's.
    CODE(WrongShard, second.insert(Insert::into("orders").set("customer", 1).set("n", 2).set("item", 1)));

    // A transaction that writes in both shards takes effect in both or in
    // neither.
    const auto item = [&](std::int64_t customer) {
        std::optional<Row> row = db.get("orders", {customer, 1});
        if (!row) check::fail("no order of customer " + std::to_string(customer));
        return (*row)["item"].get<std::int64_t>();
    };
    const auto set_item = [](std::int64_t customer, std::int64_t to) { return Update::table("orders").key({customer, 1}).set("item", to); };
    db.transaction([&](Transaction& tx) {
        CHECK_EQ(tx.update(set_item(1, 2)).affected(), std::uint64_t{1});
        CHECK_EQ(tx.update(set_item(2, 2)).affected(), std::uint64_t{1});
    });
    CHECK_EQ(item(1), std::int64_t{2});
    CHECK_EQ(item(2), std::int64_t{2});
    CHECK_THROWS(std::runtime_error, db.transaction([&](Transaction& tx) {
        tx.update(set_item(1, 1));
        tx.update(set_item(2, 1));
        throw std::runtime_error("changed my mind");
    }));
    CHECK_EQ(item(1), std::int64_t{2});
    CHECK_EQ(item(2), std::int64_t{2});

    // A transaction that is the only writer is on one shard: its statement
    // for a second is refused, and nothing of it is kept.
    CODE(SeveralShards, db.exclusive([&](Transaction& tx) {
        tx.update(set_item(1, 3));
        tx.update(set_item(2, 3));
    }));
    CHECK_EQ(item(1), std::int64_t{2});
    CHECK_EQ(item(2), std::int64_t{2});
    // `transaction`, refused so in its run as the only writer, which a
    // client of no runs beside the others makes first, runs beside them
    // after all, and commits in both shards.
    Config at_once = own.config("shop");
    at_once.optimistic_runs = 0;
    Client alone = Client::connect(at_once);
    int runs = 0;
    alone.transaction([&](Transaction& tx) {
        ++runs;
        tx.update(set_item(1, 3));
        tx.update(set_item(2, 3));
    });
    CHECK_EQ(runs, 2);
    CHECK_EQ(item(1), std::int64_t{3});
    CHECK_EQ(item(2), std::int64_t{3});

    admin.admin().drop_database("shop");
    CHECK(admin.admin().list_databases().empty());
}

// A statement of a sharded database that names its shard key goes
// straight to its shard, on a connection to the shard's own database, and
// is answered there as the database itself would answer it.
TEST(a_statement_for_one_shard_goes_straight_to_it) {
    harness::need_cluster(harness::shared_server());
    harness::Options options;
    options.archive = harness::temp_dir();
    options.cluster = harness::temp_dir();
    harness::Server& own = harness::own_server("sharded straight", options);
    own.admin().admin().create_sharded_database("shop", PASSWORD, 4);
    Client db = Client::connect(own.config("shop"));
    db.create_sharded_table(TableDef("orders")
                                .column(ColumnDef("customer", Type::Int))
                                .column(ColumnDef("n", Type::Int))
                                .column(ColumnDef("item", Type::Int))
                                .primary_key({"customer", "n"}),
                            {"customer"});
    db.create_reference_table(TableDef("items").column(ColumnDef("id", Type::Int)).column(ColumnDef("price", Type::Int)).primary_key({"id"}));
    db.insert(Insert::into("items").set("id", 1).set("price", 10));

    // Customers 1 to 16 are in all four shards.
    std::vector<Value> tens;
    for (std::int64_t customer = 1; customer <= 16; ++customer) {
        CHECK_EQ(db.insert(Insert::into("orders").set("customer", customer).set("n", 1).set("item", customer)).affected(), std::uint64_t{1});
        tens.emplace_back(customer * 10);
    }
    const Prepared second(Insert::into("orders").set("customer", param(0)).set("n", 2).set("item", param(1)));
    for (std::int64_t customer = 1; customer <= 16; ++customer) {
        std::optional<Row> row = db.get("orders", {customer, 1});
        CHECK(row.has_value());
        CHECK_EQ((*row)["item"].get<std::int64_t>(), customer);
        CHECK_EQ(db.update(Update::table("orders").key({customer, 1}).set("item", customer * 10)).affected(), std::uint64_t{1});
        db.execute(second, {customer, 1});
    }
    std::vector<Rows> both = db.batch(Batch().add(Update::table("orders").key({7, 1}).set("item", 70)).add(Query::table("orders").range(KeyRange::eq({7}))));
    CHECK_EQ(both.at(1).column("item"), ints({70, 1}));
    CHECK_EQ(db.delete_(Delete::from("orders").key({7, 2})).affected(), std::uint64_t{1});
    CHECK_EQ(db.query_one(Query::table("items").key({1}))["price"].get<std::int64_t>(), std::int64_t{10});

    // Each shard was reached on a connection of its own, which waits in
    // that shard's pool.
    detail::Pool& whole = detail::Access::pool(db);
    std::shared_ptr<detail::Shards> shards = whole.shards();
    CHECK(shards != nullptr);
    CHECK(shards->map()->bits == std::vector<std::uint8_t>({2, 2, 2, 2}));
    std::set<std::uint32_t> reached;
    for (std::int64_t customer = 1; customer <= 16; ++customer) reached.insert(shards->map()->shard_of({customer}).value());
    CHECK_EQ(reached.size(), std::size_t{4});
    for (const std::uint32_t shard : reached) CHECK(shards->pool(whole, shard)->idle_count() > 0);

    // A query that names no way in, whose filter gives the shard key one
    // value, goes to that key's shard: a client that has asked nothing
    // else has a connection to that shard alone.
    Client fresh = Client::connect(own.config("shop"));
    CHECK_EQ(fresh.query(Query::table("orders").planned().filter(col("customer").eq(5)).order_by(col("n").asc())).column("item"), ints({50, 1}));
    detail::Pool& freshly = detail::Access::pool(fresh);
    std::shared_ptr<detail::Shards> seen = freshly.shards();
    CHECK(seen != nullptr);
    const std::uint32_t five = seen->map()->shard_of({5}).value();
    for (std::uint32_t shard = 0; shard < 4; ++shard) CHECK_EQ(seen->pool(freshly, shard)->idle_count() > 0, shard == five);

    // The database itself answers for all of it.
    CHECK_EQ(db.query(Query::table("orders").planned().filter(col("n").eq(1)).order_by(col("customer").asc())).column("item"), tens);
    CHECK_EQ(db.query(Query::table("orders").planned()).size(), std::size_t{31});
    own.admin().admin().drop_database("shop");
}

namespace {
/// A TCP forwarder on a port of its own to a server's, which counts the
/// requests each database is sent after the greeting.
class Counter {
public:
    explicit Counter(std::uint16_t onward) : onward_(onward) {
        listener_ = ::socket(AF_INET, SOCK_STREAM, 0);
        sockaddr_in at{};
        at.sin_family = AF_INET;
        at.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        socklen_t length = sizeof at;
        if (listener_ < 0 || ::bind(listener_, reinterpret_cast<sockaddr*>(&at), sizeof at) != 0 || ::listen(listener_, 8) != 0 ||
            ::getsockname(listener_, reinterpret_cast<sockaddr*>(&at), &length) != 0) {
            check::fail("cannot listen for a forwarder");
        }
        port_ = ntohs(at.sin_port);
        if (::pipe(stop_) != 0) check::fail("cannot make a forwarder's stop pipe");
        accepting_ = std::thread([this] {
            for (;;) {
                pollfd fds[2] = {{listener_, POLLIN, 0}, {stop_[0], POLLIN, 0}};
                if (::poll(fds, 2, -1) < 0 || fds[1].revents != 0) return;
                const int client = ::accept(listener_, nullptr, nullptr);
                if (client < 0) return;
                const int server = ::socket(AF_INET, SOCK_STREAM, 0);
                sockaddr_in to{};
                to.sin_family = AF_INET;
                to.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
                to.sin_port = htons(onward_);
                if (server < 0 || ::connect(server, reinterpret_cast<sockaddr*>(&to), sizeof to) != 0) {
                    if (server >= 0) ::close(server);
                    ::close(client);
                    continue;
                }
#ifdef SO_NOSIGPIPE
                const int no_sigpipe = 1;
                ::setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &no_sigpipe, sizeof no_sigpipe);
                ::setsockopt(server, SOL_SOCKET, SO_NOSIGPIPE, &no_sigpipe, sizeof no_sigpipe);
#endif
                std::lock_guard<std::mutex> lock(mutex_);
                pairs_.push_back({client, server});
                carrying_.emplace_back([this, client, server] { carry(client, server); });
            }
        });
    }
    ~Counter() {
        const char stop = 0;
        (void)!::write(stop_[1], &stop, 1);
        accepting_.join();
        {
            std::lock_guard<std::mutex> lock(mutex_);
            for (const auto& [client, server] : pairs_) {
                ::shutdown(client, SHUT_RDWR);
                ::shutdown(server, SHUT_RDWR);
            }
        }
        for (std::thread& t : carrying_) t.join();
        for (const auto& [client, server] : pairs_) {
            ::close(client);
            ::close(server);
        }
        ::close(stop_[0]);
        ::close(stop_[1]);
        ::close(listener_);
    }
    Counter(const Counter&) = delete;
    Counter& operator=(const Counter&) = delete;
    std::uint16_t port() const { return port_; }

    /// How many requests each of `databases` was sent.
    std::vector<int> of(const std::vector<std::string>& databases) {
        std::lock_guard<std::mutex> lock(mutex_);
        std::vector<int> out;
        for (const std::string& database : databases) out.push_back(asked_[database]);
        return out;
    }

private:
    static bool send_all(int fd, const std::uint8_t* data, std::size_t size) {
        while (size > 0) {
            const ssize_t sent = ::send(fd, data, size, MSG_NOSIGNAL);
            if (sent <= 0) return false;
            data += sent;
            size -= static_cast<std::size_t>(sent);
        }
        return true;
    }
    static bool recv_all(int fd, std::uint8_t* data, std::size_t size) {
        while (size > 0) {
            const ssize_t got = ::recv(fd, data, size, 0);
            if (got <= 0) return false;
            data += got;
            size -= static_cast<std::size_t>(got);
        }
        return true;
    }
    void carry(int client, int server) {
        std::thread back([client, server] {
            std::uint8_t buf[8192];
            for (;;) {
                const ssize_t got = ::recv(server, buf, sizeof buf, 0);
                if (got <= 0 || !send_all(client, buf, static_cast<std::size_t>(got))) return;
            }
        });
        std::optional<std::string> database;
        for (;;) {
            std::uint8_t length[4];
            if (!recv_all(client, length, 4)) break;
            Bytes payload(static_cast<std::size_t>(length[0]) | static_cast<std::size_t>(length[1]) << 8 | static_cast<std::size_t>(length[2]) << 16 |
                          static_cast<std::size_t>(length[3]) << 24);
            if (!recv_all(client, payload.data(), payload.size())) break;
            if (!database) {
                // The greeting: its timeout_ms, its tag, the version, then the database.
                codec::Reader r(payload);
                r.varint();
                r.u8();
                r.u32();
                database = r.text();
            } else {
                std::lock_guard<std::mutex> lock(mutex_);
                ++asked_[*database];
            }
            // In one piece, which a small write after another would not be
            // until the first was answered.
            payload.insert(payload.begin(), length, length + 4);
            if (!send_all(server, payload.data(), payload.size())) break;
        }
        ::shutdown(client, SHUT_RDWR);
        ::shutdown(server, SHUT_RDWR);
        back.join();
    }

    std::uint16_t onward_;
    int listener_ = -1;
    int stop_[2] = {-1, -1};
    std::uint16_t port_ = 0;
    std::thread accepting_;
    std::mutex mutex_;
    std::vector<std::pair<int, int>> pairs_;
    std::vector<std::thread> carrying_;
    std::map<std::string, int> asked_;
};
}  // namespace

// R-O22: a transaction of a sharded database is begun on each shard it
// comes to, and its statements go straight to their shards; it commits on
// all of them or on none.
TEST(a_transactions_statements_go_straight_to_their_shards_and_it_commits_on_all_of_them_or_on_none) {
    harness::need_cluster(harness::shared_server());
    harness::Options options;
    options.archive = harness::temp_dir();
    options.cluster = harness::temp_dir();
    harness::Server& own = harness::own_server("sharded transactions", options);
    own.admin().admin().create_sharded_database("bank", PASSWORD, 4);
    Counter forwarder(own.port());
    Config config = own.config("bank");
    config.port = forwarder.port();
    Client bank = Client::connect(config);
    bank.create_sharded_table(TableDef("accounts").column(ColumnDef("id", Type::Int)).column(ColumnDef("balance", Type::Int)).primary_key({"id"}), {"id"});
    bank.create_reference_table(TableDef("items").column(ColumnDef("id", Type::Int)).column(ColumnDef("price", Type::Int)).primary_key({"id"}));
    bank.insert(Insert::into("items").set("id", 1).set("price", 5));
    // Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
    const std::int64_t here = 1, there = 2, elsewhere = 9;
    for (const std::int64_t id : {here, there, elsewhere}) bank.insert(Insert::into("accounts").set("id", id).set("balance", 100));
    const auto balance = [](Db& db, std::int64_t id) { return db.query_one(Query::table("accounts").key({id}))["balance"].get<std::int64_t>(); };
    const auto balances = [&] { return std::vector<std::int64_t>{balance(bank, here), balance(bank, there)}; };
    const auto to = [](std::int64_t id, Expr value) { return Update::table("accounts").key({id}).set("balance", std::move(value)); };
    const std::vector<std::string> databases = {"bank", "bank--0", "bank--1", "bank--2"};
    const auto since = [&](const std::vector<int>& before) {
        std::vector<int> now = forwarder.of(databases);
        for (std::size_t i = 0; i < now.size(); ++i) now[i] -= before[i];
        return now;
    };

    // Read on two shards, written on two, committed on both. Each shard is
    // sent its statements alone, the first with the transaction's
    // beginning, and its seal; the database, the commit of the two.
    std::vector<int> before = forwarder.of(databases);
    const std::int64_t moved = bank.transaction([&](Transaction& tx) {
        const std::int64_t from = balance(tx, here), into = balance(tx, there);
        const std::int64_t price = tx.query_one(Query::table("items").key({1}))["price"].get<std::int64_t>();
        tx.update(to(here, Expr(from - price)));
        tx.update(to(there, Expr(into + price)));
        // It reads its own writes on each shard, and one clock on both.
        CHECK(std::vector<std::int64_t>({balance(tx, here), balance(tx, there)}) == std::vector<std::int64_t>({95, 105}));
        const auto clock = [&](std::int64_t id) { return tx.query_one(Query::table("accounts").key({id}).select("at", now()))["at"]; };
        CHECK(clock(here) == clock(there));
        return price;
    });
    // Shard 2: begin with a read, the item, an update, a read, the clock,
    // the seal. Shard 1: begin with a read, an update, a read, the clock,
    // the seal. The database: the commit.
    CHECK(since(before) == std::vector<int>({1, 0, 5, 6}));
    CHECK_EQ(moved, std::int64_t{5});
    CHECK(balances() == std::vector<std::int64_t>({95, 105}));

    // What it read on one shard is changed by another's commit before it
    // commits: it conflicts as a whole, and its write on the other shard is
    // not made.
    Transaction tx = bank.begin_optimistic();
    const std::int64_t seen = balance(tx, there);
    tx.update(to(here, Expr(seen + 1000)));
    bank.update(to(there, Expr(0)));
    CODE(Conflict, tx.commit());
    CHECK(balances() == std::vector<std::int64_t>({95, 0}));
    // Rolled back, it leaves nothing on any shard, and the database itself
    // is asked nothing.
    before = forwarder.of(databases);
    Transaction rolled = bank.begin_optimistic();
    rolled.update(to(here, Expr(1)));
    rolled.update(to(there, Expr(1)));
    rolled.rollback();
    CHECK(since(before) == std::vector<int>({0, 0, 2, 2}));
    CHECK(balances() == std::vector<std::int64_t>({95, 0}));
    // A savepoint stands on every shard it comes to, before and after.
    Transaction saved = bank.begin_optimistic();
    saved.update(to(here, Expr(96)));
    saved.savepoint("s");
    saved.update(to(here, Expr(1)));
    saved.update(to(there, Expr(1)));
    saved.rollback_to("s");
    saved.update(to(there, Expr(2)));
    saved.commit();
    CHECK(balances() == std::vector<std::int64_t>({96, 2}));

    // On one shard it is that shard's transaction, of any kind, and the
    // database itself hears nothing of it.
    before = forwarder.of(databases);
    bank.transaction([&](Transaction& t) { t.update(to(elsewhere, col("balance") + 1)); });
    bank.exclusive([&](Transaction& t) { t.update(to(elsewhere, col("balance") + 1)); });
    CHECK(since(before) == std::vector<int>({0, 4, 0, 0}));
    CHECK_EQ(balance(bank, elsewhere), std::int64_t{102});
    // The only writer of one shard is not the only writer of two.
    Transaction alone = bank.begin();
    alone.update(to(here, Expr(7)));
    CHECK(contains(CODE(SeveralShards, alone.update(to(there, Expr(7)))).message(), "one shard"));
    // Committed regardless, nothing of it takes effect.
    CODE(TransactionAborted, alone.commit());
    CHECK_EQ(balance(bank, here), std::int64_t{96});
    // A statement inside a transaction says which shard it is for.
    Transaction keyless = bank.begin_optimistic();
    CHECK(contains(CODE(InvalidRequest, keyless.update(Update::table("accounts").planned().filter(col("balance").gt(0)).set("balance", 0))).message(),
                   "names the shard key"));
    keyless.rollback();
    // After a statement that failed, only a rollback is left, and a commit
    // commits nothing.
    Transaction failing = bank.begin_optimistic();
    failing.update(to(here, Expr(1)));
    failing.update(to(there, Expr(1)));
    CODE(UniqueViolation, failing.insert(Insert::into("accounts").set("id", there).set("balance", 1)));
    CODE(TransactionAborted, failing.update(to(here, Expr(2))));
    CODE(TransactionAborted, failing.commit());
    CHECK(std::vector<std::int64_t>({balance(bank, here), balance(bank, there), balance(bank, elsewhere)}) == std::vector<std::int64_t>({96, 2, 102}));
    // One that only reads reads each shard as it was when it came to it,
    // and a statement of it that is refused leaves it reading.
    Transaction reading = bank.begin_read();
    CHECK_EQ(balance(reading, here), std::int64_t{96});
    bank.update(to(here, Expr(97)));
    CHECK_EQ(balance(reading, here), std::int64_t{96});
    CHECK_THROWS(DbError, reading.update(to(here, Expr(1))));
    CHECK_EQ(balance(reading, there), std::int64_t{2});
    reading.commit();
    // No shard was left holding the rows: the next transaction on them
    // commits at once.
    bank.transaction([&](Transaction& t) {
        t.update(to(here, Expr(90)));
        t.update(to(there, Expr(10)));
    });
    CHECK(balances() == std::vector<std::int64_t>({90, 10}));
    own.admin().admin().drop_database("bank");
}

// ---------------------------------------------------------------- restarts

TEST(a_pooled_connection_from_before_a_restart_is_replaced) {
    if (harness::embedded()) check::skip(harness::SERVER_ALONE);
    harness::Server own;
    Client db = own.client("kept");
    db.create_table(TableDef("t").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
    db.insert(Insert::into("t").set("id", 1));
    own.restart();
    // The pooled connection is dead, and a client cannot know before it
    // tries: that request fails, and the next has a new connection.
    CODE(Connection, db.ping());
    CHECK_EQ(db.query(Query::table("t").planned()).column(), ints({1}));
    // A connection that has sat idle is tried with a ping first, so its
    // caller sees nothing of the restart.
    own.restart();
    detail::Access::pool(db).age_idle(std::chrono::seconds(60));
    CHECK_EQ(db.query(Query::table("t").planned()).column(), ints({1}));
}

TEST(a_client_whose_database_is_gone_from_the_server_finds_the_one_that_is_there_next) {
    if (harness::embedded()) check::skip(harness::SERVER_ALONE);
    // What a database moved to another server looks like to a client that
    // goes by its name: the server it was on answers Unavailable, and the
    // next connection leads to where the database now is.
    harness::Server own;
    harness::Settings settings;
    settings.pool_size = 1;
    Client db = own.client("moved", settings);
    Client admin = own.admin();
    TableDef table = TableDef("t").column(ColumnDef("id", Type::Int)).primary_key({"id"});
    db.create_table(table);
    db.insert(Insert::into("t").set("id", 1));
    admin.admin().drop_database("moved");
    admin.admin().create_database("moved", PASSWORD);
    // The connection it had is told so once, and is not kept.
    CODE(Unavailable, db.query(Query::table("t").planned()));
    db.create_table(table);
    db.insert(Insert::into("t").set("id", 2));
    CHECK_EQ(db.query(Query::table("t").planned()).column(), ints({2}));
    // A dump is told so the same way, and its connection is not kept
    // either.
    admin.admin().drop_database("moved");
    admin.admin().create_database("moved", PASSWORD);
    std::ostringstream dumped;
    CODE(Unavailable, db.admin().dump(dumped));
    db.create_table(table);
}

// ----------------------------------------------------------------- over TLS
//
// Against a server that serves nothing in the clear, one that serves
// both, and the shared one, which serves no TLS.

namespace {

harness::Server& required() {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    harness::Server& own = harness::own_server("required", "required");
    own.client("test");
    return own;
}

harness::Server& optional() {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    harness::Server& own = harness::own_server("optional", "optional");
    own.client("test");
    return own;
}

std::string percent(const std::string& text) {
    static const char digits[] = "0123456789ABCDEF";
    std::string out;
    for (unsigned char ch : text) {
        if (std::isalnum(ch) || ch == '-' || ch == '.' || ch == '_' || ch == '~') {
            out += static_cast<char>(ch);
        } else {
            out += '%';
            out += digits[ch >> 4];
            out += digits[ch & 15];
        }
    }
    return out;
}

std::string url(const harness::Server& to, const std::string& host, const std::string& settings) {
    return "database://test:" + PASSWORD + "@" + host + ":" + std::to_string(to.port()) + "?" + settings;
}

std::string ca() {
    return "tls_ca=" + percent(harness::fixture("ca.pem"));
}

DbError refused(ErrorCode expected, const std::string& target, const char* file, int line) {
    return expect_code(expected, [&] { Client::connect(target).close(); }, target.c_str(), file, line);
}

DbError refused(ErrorCode expected, const Config& target, const char* file, int line) {
    return expect_code(expected, [&] { Client::connect(target).close(); }, "connecting", file, line);
}

#define REFUSED(expected, target) refused(ErrorCode::expected, target, __FILE__, __LINE__)

void matches(const std::string& text, const std::string& pattern) {
    if (!std::regex_search(text, std::regex(pattern))) check::fail("\"" + text + "\" does not match " + pattern);
}

}  // namespace

// Everything a connection does, it does under TLS.
TEST(a_client_that_verifies_the_server_runs_its_statements_under_tls) {
    harness::Server& to = required();
    Client db = Client::connect(url(to, "localhost", ca()));
    db.create_table(TableDef("notes").column(ColumnDef("id", Type::Int)).column(ColumnDef("body", Type::Text)).primary_key({"id"}));
    // A result of several frames, each far larger than a TLS record, and
    // requests as large.
    std::string body(500'000, 'y');
    for (int n = 0; n < 12; ++n) db.insert(Insert::into("notes").set("id", n).set("body", std::to_string(n) + ":" + body));
    Rows rows = db.query(Query::table("notes").planned());
    CHECK_EQ(rows.size(), std::size_t{12});
    for (const Row& row : rows) CHECK(row["body"].get<std::string>() == std::to_string(row["id"].get<std::int64_t>()) + ":" + body);

    db.transaction([](Transaction& tx) {
        std::string kept = tx.query_one(Query::table("notes").key({3}))["body"].get<std::string>();
        tx.update(Update::table("notes").key({3}).set("body", kept.substr(0, 4) + "!"));
    });
    CHECK_EQ(db.query_one(Query::table("notes").key({3}))["body"], Value("3:yy!"));

    Config config = to.config("test");
    Conn conn(config);
    CHECK(conn.encrypted());
    conn.close();
    // A connection closed reads nothing more, though its descriptor may
    // be another connection's by now: it fails at once, and does not wait
    // for an answer on a descriptor it no longer has.
    Conn next(config);
    next.send(codec::request::Ping{});
    DbError closed = CODE(Connection, conn.receive(Conn::Clock::now() + std::chrono::seconds(5)));
    CHECK(!contains(closed.message(), "in time"));
    CHECK(std::holds_alternative<codec::response::Ok>(next.receive()));
    next.settle();
    CHECK(frames_of(config, Query::table("notes").planned()).size() > 1);

    // The certificate carries the loopback address too, and a name the
    // host is not reached by can be given.
    CHECK_EQ(Client::connect(url(to, "127.0.0.1", ca())).query(Query::table("notes").key({3})).size(), std::size_t{1});
    CHECK_EQ(Client::connect(url(to, "127.0.0.1", ca() + "&tls_name=database.test")).query(Query::table("notes").key({3})).size(), std::size_t{1});
    Config by_named_address = to.config("test");
    by_named_address.host = "localhost";
    by_named_address.tls = Tls{harness::fixture("ca.pem"), std::string("::1")};
    CHECK_EQ(Client::connect(by_named_address).query(Query::table("notes").key({3})).size(), std::size_t{1});
}

// With TLS required, a greeting in the clear is refused whatever password
// it carries, and the answer says why.
TEST(a_server_that_requires_tls_refuses_a_client_in_the_clear) {
    harness::Server& to = required();
    for (const std::string& password : {PASSWORD, std::string("not-the-password")}) {
        DbError e = REFUSED(AccessDenied, to.config("test", password, true));
        CHECK(contains(e.message(), "only under TLS"));
    }
}

// Where TLS is optional, one port serves both, and both see the same data.
TEST(a_server_where_tls_is_optional_serves_both) {
    harness::Server& to = optional();
    Client secured = Client::connect(to.config("test"));
    Client clear = Client::connect(to.config("test", PASSWORD, true));
    secured.create_table(TableDef("notes").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
    secured.insert(Insert::into("notes").set("id", 1));
    clear.insert(Insert::into("notes").set("id", 2));
    CHECK_EQ(secured.query(Query::table("notes").planned()).column(), ints({1, 2}));
    CHECK_EQ(clear.query(Query::table("notes").planned()).column(), ints({1, 2}));
}

// A server the client cannot verify is not sent a greeting, also where
// the server would have served the client in the clear.
TEST(a_client_refuses_a_server_it_cannot_verify) {
    harness::Server* servers[] = {&required(), &optional()};
    for (harness::Server* to : servers) {
        for (const std::string& settings : {
                 // Signed by an authority the client was not given.
                 "tls_ca=" + percent(harness::fixture("stranger-ca.pem")),
                 // The system's authorities have not signed it either.
                 std::string("tls=on"),
                 // The right authority, for a name the certificate does
                 // not carry.
                 ca() + "&tls_name=elsewhere.test",
             }) {
            check::part(*to->tls() + " " + settings, [&] {
                DbError e = REFUSED(Connection, url(*to, "localhost", settings));
                matches(e.message(), "the TLS handshake with the database at localhost:" + std::to_string(to->port()) + " failed: .");
            });
        }
    }
    DbError unread = REFUSED(Connection, url(required(), "localhost", "tls_ca=%2Fnowhere%2Fca.pem"));
    matches(unread.message(), "TLS cannot be set up: /nowhere/ca.pem: .");
    DbError empty = REFUSED(Connection, url(required(), "localhost", "tls_ca=" + percent(harness::fixture("server.key"))));
    matches(empty.message(), "TLS cannot be set up: .*server\\.key holds no certificate");
}

// A client told to use TLS never talks in the clear instead.
TEST(a_client_asked_for_tls_does_not_talk_to_a_server_that_serves_none) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    harness::Server& shared = harness::shared_server();
    DbError e = REFUSED(Connection, url(shared, "127.0.0.1", ca()));
    matches(e.message(), "the TLS handshake with the database at 127.0.0.1:" + std::to_string(shared.port()) + " failed: .*does not serve TLS");
    // The same client without the setting is served: it was the TLS.
    Client::connect(shared.config()).ping();
}

// A client built without TLS refuses a config that asks for it, and sends
// nothing in the clear in its place.
TEST(a_client_without_tls_refuses_to_connect_in_the_clear) {
    if (built_with_tls()) check::skip("this build of the client has TLS");
    Config config("127.0.0.1", 1, "test", PASSWORD);
    config.tls = Tls{};
    DbError e = REFUSED(Connection, config);
    CHECK(contains(e.message(), "built without OpenSSL"));
}

// A certificate given is the only one taken: neither an authority nor
// the name is asked after.
TEST(a_client_given_the_servers_certificate_takes_that_one_and_no_other) {
    harness::Server& to = required();
    const std::string cert = "tls_cert=" + percent(harness::fixture("server.pem"));
    Client pinned = Client::connect(url(to, "localhost", cert));
    pinned.create_table(TableDef("pinned").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
    pinned.insert(Insert::into("pinned").set("id", 1));
    // Not the name: the certificate is the server.
    CHECK_EQ(Client::connect(url(to, "127.0.0.1", cert + "&tls_name=elsewhere.test")).query(Query::table("pinned").planned()).size(), std::size_t{1});
    Config config = to.config("test");
    config.tls = Tls{std::nullopt, std::nullopt, harness::fixture("server.pem")};
    CHECK_EQ(Client::connect(config).query(Query::table("pinned").planned()).size(), std::size_t{1});
    // Any other certificate is refused: the authority's, a stranger's, and
    // one the same authority signed for the same names.
    for (const char* other : {"ca.pem", "stranger.pem", "renewed.pem"}) {
        check::part(other, [&] {
            DbError e = REFUSED(Connection, url(to, "localhost", "tls_cert=" + percent(harness::fixture(other))));
            matches(e.message(), "the TLS handshake with the database at localhost:" + std::to_string(to.port()) + " failed: .");
        });
    }
    DbError none = REFUSED(Connection, url(to, "localhost", "tls_cert=" + percent(harness::fixture("server.key"))));
    matches(none.message(), "TLS cannot be set up: .*server\\.key holds no certificate");
    DbError unread = REFUSED(Connection, url(to, "localhost", "tls_cert=%2Fnowhere%2Fserver.pem"));
    matches(unread.message(), "TLS cannot be set up: /nowhere/server.pem: .");
    Config both = to.config("test");
    both.tls = Tls{harness::fixture("ca.pem"), std::nullopt, harness::fixture("server.pem")};
    DbError rejected = REFUSED(Connection, both);
    CHECK(contains(rejected.message(), "not both"));
}

// Over a Unix domain socket, on the same machine as the server.
TEST(a_client_connects_over_a_unix_domain_socket) {
    if (harness::embedded()) check::skip(harness::SERVER_ALONE);
    harness::Options options;
    options.socket = true;
    harness::Server& own = harness::own_server("socket", options);
    Client by_tcp = own.client("test");
    by_tcp.create_table(TableDef("t").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
    by_tcp.insert(Insert::into("t").set("id", 1));
    // The host and port are not used.
    Config config = own.config("test");
    config.host = "nowhere.invalid";
    config.port = 1;
    config.socket = own.socket_path();
    Client by_socket = Client::connect(config);
    CHECK_EQ(by_socket.query(Query::table("t").planned()).column(), ints({1}));
    by_socket.transaction([](Transaction& tx) { tx.insert(Insert::into("t").set("id", 2)); });
    CHECK_EQ(by_tcp.query(Query::table("t").planned()).column(), ints({1, 2}));
    Client by_url = Client::connect("database://test:" + PASSWORD + "@nowhere.invalid?socket=" + percent(own.socket_path()));
    CHECK_EQ(by_url.query(Query::table("t").planned()).column(), ints({1, 2}));

    Config missing = config;
    missing.socket = own.socket_path() + ".none";
    DbError gone = REFUSED(Connection, missing);
    CHECK(contains(gone.message(), *missing.socket));
    // A NUL ends no path early, as the Rust client refuses it.
    Config cut = config;
    cut.socket = own.socket_path() + std::string("\0extra", 6);
    CHECK(contains(REFUSED(Connection, cut).message(), "the path is not one a Unix domain socket can have"));
    Config encrypted = config;
    encrypted.tls = Tls{harness::fixture("ca.pem"), std::nullopt};
    DbError both = REFUSED(InvalidRequest, encrypted);
    CHECK(contains(both.message(), "not encrypted"));
}

// A listener whose queue is full takes no more connections: the client
// says it cannot reach the database there, at once, as the Rust client
// does, and does not take the socket for a connected one.
TEST(a_unix_domain_socket_whose_queue_is_full_cannot_be_reached) {
#ifndef __linux__
    check::skip("a full queue answers EAGAIN on Linux; elsewhere a connect may wait or be refused");
#else
    const std::string path = harness::temp_dir() + "/full.sock";
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    std::memcpy(address.sun_path, path.data(), path.size());
    const auto* at = reinterpret_cast<const sockaddr*>(&address);
    struct Fd {
        int fd = ::socket(AF_UNIX, SOCK_STREAM, 0);
        ~Fd() { ::close(fd); }
    } listener, waiting;
    CHECK(listener.fd >= 0 && waiting.fd >= 0);
    // A queue of none holds the one connection that waits in it, and
    // nothing is ever taken from it.
    CHECK_EQ(::bind(listener.fd, at, sizeof address), 0);
    CHECK_EQ(::listen(listener.fd, 0), 0);
    CHECK_EQ(::connect(waiting.fd, at, sizeof address), 0);
    Config config;
    config.socket = path;
    config.database = "test";
    config.password = PASSWORD;
    DbError full = REFUSED(Connection, config);
    CHECK(contains(full.message(), "cannot reach the database at " + path + ": "));
#endif
}

#if HOIE_DATABASE_TEST_TLS
namespace {
/// The version a TLS handshake with the server agreed on, for a peer that
/// offers nothing newer than `newest`; none if the handshake failed.
std::optional<std::string> handshake(std::uint16_t port, int newest) {
    std::unique_ptr<SSL_CTX, decltype(&SSL_CTX_free)> context(SSL_CTX_new(TLS_client_method()), &SSL_CTX_free);
    SSL_CTX_load_verify_locations(context.get(), harness::fixture("ca.pem").c_str(), nullptr);
    SSL_CTX_set_verify(context.get(), SSL_VERIFY_PEER, nullptr);
    SSL_CTX_set_max_proto_version(context.get(), newest);
    addrinfo hints{};
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    addrinfo* found = nullptr;
    if (getaddrinfo("127.0.0.1", std::to_string(port).c_str(), &hints, &found) != 0) check::fail("cannot resolve 127.0.0.1");
    int fd = ::socket(found->ai_family, found->ai_socktype, found->ai_protocol);
    bool connected = fd >= 0 && ::connect(fd, found->ai_addr, found->ai_addrlen) == 0;
    freeaddrinfo(found);
    if (!connected) {
        if (fd >= 0) ::close(fd);
        check::fail("cannot connect to the server");
    }
    std::unique_ptr<SSL, decltype(&SSL_free)> ssl(SSL_new(context.get()), &SSL_free);
    SSL_set_fd(ssl.get(), fd);
    SSL_set_tlsext_host_name(ssl.get(), "localhost");
    SSL_set1_host(ssl.get(), "localhost");
    std::optional<std::string> version;
    if (SSL_connect(ssl.get()) == 1) {
        version = SSL_get_version(ssl.get());
        SSL_shutdown(ssl.get());
    }
    ERR_clear_error();
    ssl.reset();
    ::close(fd);
    return version;
}
}  // namespace

// The server speaks TLS 1.3 and nothing older.
TEST(a_peer_limited_to_tls_1_2_is_refused) {
    harness::Server& to = required();
    CHECK(!handshake(to.port(), TLS1_2_VERSION));
    // The same peer without the limit is served: it was the version.
    CHECK(handshake(to.port(), TLS1_3_VERSION) == std::optional<std::string>("TLSv1.3"));
}

namespace {
using Key = std::unique_ptr<EVP_PKEY, decltype(&EVP_PKEY_free)>;
using Certificate = std::unique_ptr<X509, decltype(&X509_free)>;

/// A new key of the kind `type` (EVP_PKEY_EC, EVP_PKEY_RSA, EVP_PKEY_RSA_PSS
/// or EVP_PKEY_ED25519), on the curve or of the bits `size`: by default a
/// P-256 key, of the kind the fixtures' certificates have.
Key new_key(int type = EVP_PKEY_EC, int size = NID_X9_62_prime256v1) {
    std::unique_ptr<EVP_PKEY_CTX, decltype(&EVP_PKEY_CTX_free)> ctx(EVP_PKEY_CTX_new_id(type, nullptr), &EVP_PKEY_CTX_free);
    EVP_PKEY* key = nullptr;
    if (!ctx || EVP_PKEY_keygen_init(ctx.get()) != 1 || (type == EVP_PKEY_EC && EVP_PKEY_CTX_set_ec_paramgen_curve_nid(ctx.get(), size) != 1) ||
        ((type == EVP_PKEY_RSA || type == EVP_PKEY_RSA_PSS) && EVP_PKEY_CTX_set_rsa_keygen_bits(ctx.get(), size) != 1) ||
        EVP_PKEY_keygen(ctx.get(), &key) != 1) {
        check::fail("cannot make a key");
    }
    return Key(key, &EVP_PKEY_free);
}

/// Signs a certificate again, with `signer` and the digest `digest` (none
/// for Ed25519), with RSA-PSS (a salt as long as the digest) if `pss`.
void sign(X509* x, EVP_PKEY* signer, const EVP_MD* digest, bool pss = false) {
    std::unique_ptr<EVP_MD_CTX, decltype(&EVP_MD_CTX_free)> ctx(EVP_MD_CTX_new(), &EVP_MD_CTX_free);
    EVP_PKEY_CTX* options = nullptr;
    if (!ctx || EVP_DigestSignInit(ctx.get(), &options, digest, nullptr, signer) != 1 ||
        (pss && (EVP_PKEY_CTX_set_rsa_padding(options, RSA_PKCS1_PSS_PADDING) != 1 || EVP_PKEY_CTX_set_rsa_pss_saltlen(options, RSA_PSS_SALTLEN_DIGEST) != 1)) ||
        X509_sign_ctx(x, ctx.get()) == 0) {
        check::fail("cannot sign");
    }
}

using Extensions = std::vector<std::pair<int, std::string>>;

/// A certificate of `key` with the common name `common` and `extensions`
/// (in OpenSSL's configuration words), valid from `from` until `until`
/// seconds from now, named as issued by `issuer` (by itself when there is
/// no issuer) and signed by `signer` (its own key when there is none).
/// `more` adds to it what the words cannot say, before it is signed.
Certificate make(EVP_PKEY* key, const std::string& common, X509* issuer, EVP_PKEY* signer, const Extensions& extensions, long from = -3600,
                 long until = 30L * 24 * 3600, const std::function<void(X509*)>& more = {}) {
    static long serial = 1;
    Certificate made(X509_new(), &X509_free);
    X509* x = made.get();
    X509_set_version(x, 2);
    ASN1_INTEGER_set(X509_get_serialNumber(x), serial++);
    X509_gmtime_adj(X509_getm_notBefore(x), from);
    X509_gmtime_adj(X509_getm_notAfter(x), until);
    X509_set_pubkey(x, key);
    X509_NAME_add_entry_by_txt(X509_get_subject_name(x), "CN", MBSTRING_ASC, reinterpret_cast<const unsigned char*>(common.c_str()), -1, -1, 0);
    X509_set_issuer_name(x, issuer != nullptr ? X509_get_subject_name(issuer) : X509_get_subject_name(x));
    X509V3_CTX v3;
    X509V3_set_ctx(&v3, issuer != nullptr ? issuer : x, x, nullptr, nullptr, 0);
    for (const auto& [nid, value] : extensions) {
        X509_EXTENSION* extension = X509V3_EXT_nconf_nid(nullptr, &v3, nid, value.c_str());
        if (extension == nullptr || X509_add_ext(x, extension, -1) != 1) check::fail("cannot add " + value);
        X509_EXTENSION_free(extension);
    }
    if (more) more(x);
    EVP_PKEY* by = signer != nullptr ? signer : key;
    sign(x, by, EVP_PKEY_id(by) == EVP_PKEY_ED25519 ? nullptr : EVP_sha256());
    return made;
}

/// A certificate of `key` with the common name `common`, signed by
/// `signer` as `issuer` (by itself when there is no issuer): an authority,
/// or a server's certificate for the subject alternative names `names`
/// (none when empty), with the key usage `usage` (none when empty).
Certificate certify(EVP_PKEY* key, const std::string& common, bool authority, const std::string& names, X509* issuer, EVP_PKEY* signer,
                    const std::string& usage = "") {
    Extensions extensions;
    if (authority) {
        extensions = {{NID_basic_constraints, "critical,CA:TRUE"}, {NID_key_usage, "critical,keyCertSign,cRLSign"}};
    } else {
        extensions = {{NID_basic_constraints, "critical,CA:FALSE"}, {NID_ext_key_usage, "serverAuth"}};
        if (!names.empty()) extensions.emplace_back(NID_subject_alt_name, names);
        if (!usage.empty()) extensions.emplace_back(NID_key_usage, usage);
    }
    return make(key, common, issuer, signer, extensions);
}

/// Writes the certificates to a new file, in order, and says where.
std::string write_certificates(const std::string& path, std::initializer_list<X509*> certificates) {
    std::unique_ptr<BIO, decltype(&BIO_free)> out(BIO_new_file(path.c_str(), "w"), &BIO_free);
    for (X509* certificate : certificates) {
        if (!out || PEM_write_bio_X509(out.get(), certificate) != 1) check::fail("cannot write " + path);
    }
    return path;
}

std::string write_key(const std::string& path, EVP_PKEY* key) {
    std::unique_ptr<BIO, decltype(&BIO_free)> out(BIO_new_file(path.c_str(), "w"), &BIO_free);
    if (!out || PEM_write_bio_PrivateKey(out.get(), key, nullptr, nullptr, 0, nullptr, nullptr) != 1) check::fail("cannot write " + path);
    return path;
}

/// Writes the key and then the certificates to one new file, as a server's
/// certificate and key are sometimes kept, and says where.
std::string write_key_and_certificates(const std::string& path, EVP_PKEY* key, std::initializer_list<X509*> certificates) {
    std::unique_ptr<BIO, decltype(&BIO_free)> out(BIO_new_file(path.c_str(), "w"), &BIO_free);
    if (!out || PEM_write_bio_PrivateKey(out.get(), key, nullptr, nullptr, 0, nullptr, nullptr) != 1) check::fail("cannot write " + path);
    for (X509* certificate : certificates) {
        if (PEM_write_bio_X509(out.get(), certificate) != 1) check::fail("cannot write " + path);
    }
    return path;
}

/// A server of its own serving the first certificate in `chain` (and the
/// authorities after it) with `key`, with a database "test".
harness::Server& serving(const std::string& name, const std::string& chain, const std::string& key) {
    harness::Options options;
    options.tls = "required";
    options.certificate = std::make_pair(chain, key);
    harness::Server& own = harness::own_server(name, options);
    own.client("test");
    return own;
}

void handshake_refused(std::uint16_t port, const std::string& host, const std::string& settings) {
    DbError e = REFUSED(Connection, "database://test:" + PASSWORD + "@" + host + ":" + std::to_string(port) + "?" + settings);
    matches(e.message(), "the TLS handshake with the database at " + host + ":" + std::to_string(port) + " failed: .");
}

void handshake_refused(const harness::Server& to, const std::string& host, const std::string& settings) {
    handshake_refused(to.port(), host, settings);
}

/// While it lives, the system's certificate authorities, which `tls=on`
/// trusts, are those of one file alone (OpenSSL reads SSL_CERT_FILE and
/// SSL_CERT_DIR when a client is set up).
class SystemAuthorities {
public:
    explicit SystemAuthorities(const std::string& file) {
        for (const char* name : {"SSL_CERT_FILE", "SSL_CERT_DIR"}) {
            const char* was = std::getenv(name);
            before_.emplace_back(name, was != nullptr ? std::optional<std::string>(was) : std::nullopt);
        }
        setenv("SSL_CERT_FILE", file.c_str(), 1);
        setenv("SSL_CERT_DIR", harness::temp_dir().c_str(), 1);
    }
    ~SystemAuthorities() {
        for (const auto& [name, was] : before_) {
            if (was) {
                setenv(name, was->c_str(), 1);
            } else {
                unsetenv(name);
            }
        }
    }
    SystemAuthorities(const SystemAuthorities&) = delete;
    SystemAuthorities& operator=(const SystemAuthorities&) = delete;

private:
    std::vector<std::pair<const char*, std::optional<std::string>>> before_;
};

/// Connects to `to` for localhost, with the certificates of `anchors` as
/// the file of authorities (tls_ca) and then as the system's (tls=on): the
/// server is verified in both, or refused in both.
void verified(std::uint16_t port, const std::string& anchors, bool taken) {
    for (const std::string& how : {"tls_ca=" + percent(anchors), std::string("tls=on")}) {
        const std::string mode = how == "tls=on" ? how : "tls_ca";
        try {
            std::optional<SystemAuthorities> system;
            if (mode == "tls=on") system.emplace(anchors);
            if (taken) {
                Client::connect("database://test:" + PASSWORD + "@localhost:" + std::to_string(port) + "?" + how).ping();
            } else {
                handshake_refused(port, "localhost", how);
            }
        } catch (const check::Failure& f) {
            check::fail(mode + ": " + f.what);
        } catch (const std::exception& e) {
            check::fail(mode + ": threw " + e.what());
        }
    }
}

void verified(const harness::Server& to, const std::string& anchors, bool taken) {
    verified(to.port(), anchors, taken);
}

/// A TLS 1.3 server of OpenSSL's on a port of its own, serving a chain the
/// database server will not serve (it reads its own certificate as the
/// Rust client does), to every client until it is dropped; it answers
/// nothing after the handshake.
class OpenSslServer {
public:
    OpenSslServer(const std::string& chain, const std::string& key) {
        if (!context_ || SSL_CTX_set_min_proto_version(context_.get(), TLS1_3_VERSION) != 1 ||
            SSL_CTX_use_certificate_chain_file(context_.get(), chain.c_str()) != 1 ||
            SSL_CTX_use_PrivateKey_file(context_.get(), key.c_str(), SSL_FILETYPE_PEM) != 1) {
            check::fail("cannot set up a TLS server for " + chain);
        }
        listener_ = ::socket(AF_INET, SOCK_STREAM, 0);
        sockaddr_in at{};
        at.sin_family = AF_INET;
        at.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        socklen_t length = sizeof at;
        if (listener_ < 0 || ::bind(listener_, reinterpret_cast<sockaddr*>(&at), sizeof at) != 0 || ::listen(listener_, 8) != 0 ||
            ::getsockname(listener_, reinterpret_cast<sockaddr*>(&at), &length) != 0) {
            check::fail("cannot listen for a TLS server");
        }
        port_ = ntohs(at.sin_port);
        if (::pipe(stop_) != 0) check::fail("cannot make a TLS server's stop pipe");
        serving_ = std::thread([this] {
            for (;;) {
                // Woken by a client, or by the stop pipe: a listener's
                // shutdown wakes accept on Linux alone.
                pollfd fds[2] = {{listener_, POLLIN, 0}, {stop_[0], POLLIN, 0}};
                if (::poll(fds, 2, -1) < 0 || fds[1].revents != 0) return;
                const int fd = ::accept(listener_, nullptr, nullptr);
                if (fd < 0) return;
                std::unique_ptr<SSL, decltype(&SSL_free)> ssl(SSL_new(context_.get()), &SSL_free);
                if (ssl && SSL_set_fd(ssl.get(), fd) == 1) SSL_accept(ssl.get());
                ERR_clear_error();
                ssl.reset();
                ::close(fd);
            }
        });
    }
    ~OpenSslServer() {
        const char stop = 0;
        (void)!::write(stop_[1], &stop, 1);
        serving_.join();
        ::close(stop_[0]);
        ::close(stop_[1]);
        ::close(listener_);
    }
    OpenSslServer(const OpenSslServer&) = delete;
    OpenSslServer& operator=(const OpenSslServer&) = delete;
    std::uint16_t port() const { return port_; }

private:
    std::unique_ptr<SSL_CTX, decltype(&SSL_CTX_free)> context_{SSL_CTX_new(TLS_server_method()), &SSL_CTX_free};
    int listener_ = -1;
    int stop_[2] = {-1, -1};
    std::uint16_t port_ = 0;
    std::thread serving_;
};
}  // namespace

// The name is checked as the Rust client (webpki) checks it: in the
// certificate's subject alternative names alone, with a wildcard only as
// a whole first label; and an authority in the `tls_ca` file is trusted
// as it is, an intermediate one alone included.
TEST(a_name_is_taken_from_the_alternative_names_and_any_authority_given_is_trusted) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string dir = harness::temp_dir();
    Key root_key = new_key();
    Certificate root = certify(root_key.get(), "test root", true, "", nullptr, nullptr);
    Key middle_key = new_key();
    Certificate middle = certify(middle_key.get(), "test intermediate", true, "", root.get(), root_key.get());
    const std::string root_file = write_certificates(dir + "/root.pem", {root.get()});
    const std::string middle_file = write_certificates(dir + "/intermediate.pem", {middle.get()});

    // A certificate whose name is only its common name is for no name.
    Key bare_key = new_key();
    Certificate bare = certify(bare_key.get(), "localhost", false, "", root.get(), root_key.get());
    harness::Server& common = serving("common-name-only", write_certificates(dir + "/bare.pem", {bare.get()}), write_key(dir + "/bare.key", bare_key.get()));
    handshake_refused(common, "localhost", "tls_ca=" + percent(root_file));
    handshake_refused(common, "127.0.0.1", "tls_ca=" + percent(root_file) + "&tls_name=localhost");
    // Taken as itself, its names are not looked at: it was the name.
    Client::connect(url(common, "localhost", "tls_cert=" + percent(dir + "/bare.pem"))).ping();

    // Signed by the intermediate authority, which the server sends with it.
    Key leaf_key = new_key();
    Certificate leaf =
        certify(leaf_key.get(), "server", false, "DNS:localhost, DNS:d*.example.test, DNS:*.wild.test", middle.get(), middle_key.get());
    harness::Server& chained = serving("intermediate", write_certificates(dir + "/leaf.pem", {leaf.get(), middle.get()}),
                                       write_key(dir + "/leaf.key", leaf_key.get()));
    for (const std::string& file : {root_file, middle_file}) {
        check::part(file, [&] {
            const std::string authority = "tls_ca=" + percent(file);
            Client::connect(url(chained, "localhost", authority)).ping();
            // A wildcard that is the whole first label stands for any one.
            Client::connect(url(chained, "127.0.0.1", authority + "&tls_name=db.wild.test")).ping();
            // One that is part of a label stands for nothing.
            handshake_refused(chained, "127.0.0.1", authority + "&tls_name=db.example.test");
            handshake_refused(chained, "127.0.0.1", authority + "&tls_name=d.example.test");
        });
    }
    // An authority that did not sign it is still refused.
    handshake_refused(chained, "localhost", "tls_ca=" + percent(harness::fixture("ca.pem")));
}

// A certificate in the `tls_ca` file is trusted as the issuer of one in
// the chain, as the Rust client (webpki) trusts it: the server's own
// certificate alone in the file is refused, since nothing there issued
// it, unless it is its own issuer. And only the file's certificates are
// read, whatever else it holds.
TEST(a_file_of_authorities_trusts_issuers_and_reads_only_its_certificates) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string dir = harness::temp_dir();
    Key root_key = new_key();
    Certificate root = certify(root_key.get(), "test root", true, "", nullptr, nullptr);
    Key leaf_key = new_key();
    Certificate leaf = certify(leaf_key.get(), "server", false, "DNS:localhost", root.get(), root_key.get());
    const std::string leaf_file = write_certificates(dir + "/leaf.pem", {leaf.get()});
    harness::Server& signed_by_root = serving("leaf-alone", leaf_file, write_key(dir + "/leaf.key", leaf_key.get()));

    // The server's certificate alone, as the file of authorities: refused,
    // here and with the fixtures' server, whose authority is ca.pem.
    handshake_refused(signed_by_root, "localhost", "tls_ca=" + percent(leaf_file));
    handshake_refused(required(), "localhost", "tls_ca=" + percent(harness::fixture("server.pem")));
    // Its authority verifies it, and so does the certificate taken as itself.
    Client::connect(url(signed_by_root, "localhost", "tls_ca=" + percent(write_certificates(dir + "/root.pem", {root.get()})))).ping();
    Client::connect(url(signed_by_root, "localhost", "tls_cert=" + percent(leaf_file))).ping();

    // So it is when the server sends its intermediate authority after it:
    // nothing in the file issued it. Beside an authority that is above it,
    // the file is trusted through that authority.
    Key middle_key = new_key();
    Certificate middle = certify(middle_key.get(), "test intermediate", true, "", root.get(), root_key.get());
    Key below_key = new_key();
    Certificate below = certify(below_key.get(), "server", false, "DNS:localhost", middle.get(), middle_key.get());
    harness::Server& chained = serving("leaf-and-intermediate", write_certificates(dir + "/chain.pem", {below.get(), middle.get()}),
                                       write_key(dir + "/below.key", below_key.get()));
    handshake_refused(chained, "localhost", "tls_ca=" + percent(write_certificates(dir + "/below.pem", {below.get()})));
    Client::connect(url(chained, "localhost", "tls_ca=" + percent(write_certificates(dir + "/below-and-root.pem", {below.get(), root.get()})))).ping();
    Client::connect(url(chained, "localhost", "tls_ca=" + percent(write_certificates(dir + "/root-and-below.pem", {root.get(), below.get()})))).ping();
    Client::connect(url(chained, "localhost", "tls_ca=" + percent(write_certificates(dir + "/below-and-middle.pem", {below.get(), middle.get()})))).ping();

    // A certificate that is its own issuer is trusted alone, whatever its
    // key usage says (webpki does not look at an anchor's).
    Key own_key = new_key();
    Certificate own = certify(own_key.get(), "server", false, "DNS:localhost", nullptr, nullptr, "critical,digitalSignature");
    const std::string own_file = write_certificates(dir + "/own.pem", {own.get()});
    harness::Server& self_signed = serving("self-signed", own_file, write_key(dir + "/own.key", own_key.get()));
    Client::connect(url(self_signed, "localhost", "tls_ca=" + percent(own_file))).ping();
    // Its name is still checked.
    handshake_refused(self_signed, "127.0.0.1", "tls_ca=" + percent(own_file) + "&tls_name=elsewhere.test");

    // A file that holds a private key beside its certificates: the key is
    // passed over, as tls_ca and as tls_cert, which takes the first
    // certificate after it.
    const std::string combined_ca = write_key_and_certificates(dir + "/root-and-key.pem", root_key.get(), {root.get()});
    Client::connect(url(signed_by_root, "localhost", "tls_ca=" + percent(combined_ca))).ping();
    const std::string combined = write_key_and_certificates(dir + "/leaf-and-key.pem", leaf_key.get(), {leaf.get(), root.get()});
    Client::connect(url(signed_by_root, "localhost", "tls_cert=" + percent(combined))).ping();
    // The first certificate is the one taken: the server's is not first here.
    const std::string root_first = write_key_and_certificates(dir + "/root-first.pem", leaf_key.get(), {root.get(), leaf.get()});
    handshake_refused(signed_by_root, "localhost", "tls_cert=" + percent(root_first));
    // A file with no certificate is refused before anything is sent.
    const std::string key_only = write_key(dir + "/key-only.pem", leaf_key.get());
    for (const std::string setting : {"tls_ca=", "tls_cert="}) {
        check::part(setting, [&] {
            DbError e = REFUSED(Connection, url(signed_by_root, "localhost", setting + percent(key_only)));
            CHECK_EQ(e.message(), "TLS cannot be set up: " + key_only + " holds no certificate");
        });
    }
}

namespace {
/// Adds an extended key usage that lists nothing.
void empty_usage(X509* x) {
    EXTENDED_KEY_USAGE* none = sk_ASN1_OBJECT_new_null();
    if (none == nullptr || X509_add1_ext_i2d(x, NID_ext_key_usage, none, 0, X509V3_ADD_DEFAULT) != 1) check::fail("cannot add an empty usage");
    sk_ASN1_OBJECT_free(none);
}

/// Adds an authority key identifier naming the certificate itself, by its
/// own key's identifier, its own name and the serial number `serial`.
void naming_itself(X509* x, long serial) {
    AUTHORITY_KEYID* id = AUTHORITY_KEYID_new();
    GENERAL_NAME* name = GENERAL_NAME_new();
    unsigned char digest[EVP_MAX_MD_SIZE];
    unsigned int length = 0;
    if (id == nullptr || name == nullptr || X509_pubkey_digest(x, EVP_sha1(), digest, &length) != 1) check::fail("cannot name the certificate");
    id->keyid = ASN1_OCTET_STRING_new();
    ASN1_OCTET_STRING_set(id->keyid, digest, static_cast<int>(length));
    name->type = GEN_DIRNAME;
    name->d.directoryName = X509_NAME_dup(X509_get_subject_name(x));
    id->issuer = sk_GENERAL_NAME_new_null();
    sk_GENERAL_NAME_push(id->issuer, name);
    id->serial = ASN1_INTEGER_new();
    ASN1_INTEGER_set(id->serial, serial);
    if (X509_add1_ext_i2d(x, NID_authority_key_identifier, id, 0, X509V3_ADD_DEFAULT) != 1) check::fail("cannot name the certificate");
    AUTHORITY_KEYID_free(id);
}

/// The extensions, and an extended key usage of `usage`.
Extensions with(Extensions extensions, const char* usage) {
    extensions.emplace_back(NID_ext_key_usage, usage);
    return extensions;
}

const long DAY = 24L * 3600;
}  // namespace

// The server's own certificate in the `tls_ca` file is trusted alone only
// if it is its own issuer, as the Rust client (webpki) takes it: its
// issuer is its subject and its own key signed it, whatever its key
// identifiers say. Trusted so, it is still the server's certificate, and
// its dates and its extended key usage are asked as any server's are. So
// it is among the system's authorities, with tls=on.
TEST(a_certificate_that_is_its_own_issuer_signed_itself_and_is_still_asked_its_dates_and_usage) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string dir = harness::temp_dir();
    const Extensions server = {{NID_basic_constraints, "critical,CA:FALSE"}, {NID_subject_alt_name, "DNS:localhost"}};
    const Extensions for_servers = with(server, "serverAuth");
    Extensions identified = for_servers;
    identified.emplace_back(NID_subject_key_identifier, "hash");
    Key other_key = new_key();
    struct Case {
        const char* name;
        Extensions extensions;
        EVP_PKEY* signer;
        long from, until;
        std::function<void(X509*)> more;
    };
    const Case cases[] = {
        // Named as its own issuer, but another key signed it: with no key
        // identifier, with its own as the authority's, and with that and
        // a serial number that is not its own.
        {"signed-by-another", for_servers, other_key.get(), -3600, 30 * DAY, {}},
        {"signed-by-another-identified", identified, other_key.get(), -3600, 30 * DAY, [](X509* x) { naming_itself(x, 0); }},
        {"signed-by-another-other-serial", identified, other_key.get(), -3600, 30 * DAY, [](X509* x) { naming_itself(x, 999'999); }},
        // Its own, but out of date, or not yet in date.
        {"expired", for_servers, nullptr, -2 * DAY, -DAY, {}},
        {"not-yet-valid", for_servers, nullptr, DAY, 2 * DAY, {}},
        // Its own, for another use, for any use, or for none listed.
        {"for-clients", with(server, "clientAuth"), nullptr, -3600, 30 * DAY, {}},
        {"for-any-use", with(server, "anyExtendedKeyUsage"), nullptr, -3600, 30 * DAY, {}},
        {"for-no-use", server, nullptr, -3600, 30 * DAY, empty_usage},
        // For Server Gated Cryptography, which is not the server's use.
        {"for-ms-sgc", with(server, "msSGC"), nullptr, -3600, 30 * DAY, {}},
        {"for-ns-sgc", with(server, "nsSGC"), nullptr, -3600, 30 * DAY, {}},
    };
    for (const Case& c : cases) {
        check::part(c.name, [&] {
            Key key = new_key();
            Certificate certificate = make(key.get(), "server", nullptr, c.signer, c.extensions, c.from, c.until, c.more);
            const std::string file = write_certificates(dir + "/" + c.name + ".pem", {certificate.get()});
            harness::Server& to = serving(std::string("own-issuer-") + c.name, file, write_key(dir + "/" + c.name + ".key", key.get()));
            // As the file of authorities, and as the system's.
            verified(to, file, false);
            // Taken as itself it is served, and taken: it was the trust.
            Client::connect(url(to, "localhost", "tls_cert=" + percent(file))).ping();
        });
    }
}

// An extended key usage, where a certificate has one, must list the
// server's use, on the server's certificate and on every authority
// between it and the one trusted (in the `tls_ca` file, or the system's
// with tls=on), as the Rust client (webpki) asks: one for any use alone,
// for Server Gated Cryptography (which OpenSSL takes for the server's),
// or one that lists nothing, is refused. A certificate without one is
// for any use.
TEST(an_extended_key_usage_must_list_the_servers_on_the_certificate_and_its_intermediates) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string dir = harness::temp_dir();
    Key root_key = new_key();
    Certificate root = certify(root_key.get(), "test root", true, "", nullptr, nullptr);
    const std::string root_file = write_certificates(dir + "/root.pem", {root.get()});
    const Extensions server = {{NID_basic_constraints, "critical,CA:FALSE"}, {NID_subject_alt_name, "DNS:localhost"}};
    const Extensions issuer = {{NID_basic_constraints, "critical,CA:TRUE"}, {NID_key_usage, "critical,keyCertSign,cRLSign"}};
    struct Case {
        const char* name;
        Extensions extensions;
        std::function<void(X509*)> more;
        bool taken;
    };
    const Case leaves[] = {
        {"none", server, {}, true},
        {"also-any", with(server, "anyExtendedKeyUsage, serverAuth"), {}, true},
        {"for-clients", with(server, "clientAuth"), {}, false},
        {"for-any-use", with(server, "anyExtendedKeyUsage"), {}, false},
        {"for-no-use", server, empty_usage, false},
        {"for-ms-sgc", with(server, "msSGC"), {}, false},
        {"for-ns-sgc", with(server, "nsSGC"), {}, false},
    };
    for (const Case& c : leaves) {
        check::part(std::string("server certificate ") + c.name, [&] {
            Key key = new_key();
            Certificate leaf = make(key.get(), "server", root.get(), root_key.get(), c.extensions, -3600, 30 * DAY, c.more);
            const std::string name = std::string("usage-leaf-") + c.name;
            harness::Server& to = serving(name, write_certificates(dir + "/" + name + ".pem", {leaf.get()}), write_key(dir + "/" + name + ".key", key.get()));
            verified(to, root_file, c.taken);
        });
    }
    const Case intermediates[] = {
        {"for-servers", with(issuer, "serverAuth"), {}, true},
        {"for-clients", with(issuer, "clientAuth"), {}, false},
        {"for-any-use", with(issuer, "anyExtendedKeyUsage"), {}, false},
        {"for-no-use", issuer, empty_usage, false},
        {"for-ms-sgc", with(issuer, "msSGC"), {}, false},
        {"for-ns-sgc", with(issuer, "nsSGC"), {}, false},
    };
    for (const Case& c : intermediates) {
        check::part(std::string("intermediate ") + c.name, [&] {
            Key middle_key = new_key();
            Certificate middle = make(middle_key.get(), "test intermediate", root.get(), root_key.get(), c.extensions, -3600, 30 * DAY, c.more);
            Key key = new_key();
            Certificate leaf = certify(key.get(), "server", false, "DNS:localhost", middle.get(), middle_key.get());
            const std::string name = std::string("usage-intermediate-") + c.name;
            harness::Server& to = serving(name, write_certificates(dir + "/" + name + ".pem", {leaf.get(), middle.get()}),
                                          write_key(dir + "/" + name + ".key", key.get()));
            verified(to, root_file, c.taken);
        });
    }
}

// The names an authority is limited to hold below it, for the one in the
// `tls_ca` file as for an intermediate, as the Rust client (webpki) holds
// them: a certificate for a name outside them is refused.
TEST(an_authority_limited_to_names_holds_the_certificates_below_it_to_them) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string dir = harness::temp_dir();
    const Extensions limited = {{NID_basic_constraints, "critical,CA:TRUE"},
                                {NID_key_usage, "critical,keyCertSign,cRLSign"},
                                {NID_name_constraints, "critical,permitted;DNS:.example.test"}};
    Key limited_key = new_key();
    Certificate limited_root = make(limited_key.get(), "limited root", nullptr, nullptr, limited);
    const std::string limited_file = write_certificates(dir + "/limited-root.pem", {limited_root.get()});
    Key root_key = new_key();
    Certificate root = certify(root_key.get(), "test root", true, "", nullptr, nullptr);
    const std::string root_file = write_certificates(dir + "/root.pem", {root.get()});
    Key middle_key = new_key();
    Certificate middle = make(middle_key.get(), "limited intermediate", root.get(), root_key.get(), limited);
    const std::string middle_file = write_certificates(dir + "/limited-intermediate.pem", {middle.get()});

    // Under the limited root, for a name outside the limit and for one in it.
    Key outside_key = new_key();
    Certificate outside = certify(outside_key.get(), "server", false, "DNS:localhost, IP:127.0.0.1", limited_root.get(), limited_key.get());
    harness::Server& outside_root = serving("limited-root-outside", write_certificates(dir + "/outside.pem", {outside.get()}),
                                            write_key(dir + "/outside.key", outside_key.get()));
    Key inside_key = new_key();
    Certificate inside = certify(inside_key.get(), "server", false, "DNS:db.example.test", limited_root.get(), limited_key.get());
    harness::Server& inside_root =
        serving("limited-root-inside", write_certificates(dir + "/inside.pem", {inside.get()}), write_key(dir + "/inside.key", inside_key.get()));
    check::part(limited_file, [&] {
        handshake_refused(outside_root, "localhost", "tls_ca=" + percent(limited_file));
        handshake_refused(outside_root, "127.0.0.1", "tls_ca=" + percent(limited_file));
        Client::connect(url(inside_root, "127.0.0.1", "tls_ca=" + percent(limited_file) + "&tls_name=db.example.test")).ping();
    });

    // Under the limited intermediate, which is the file's or is below it.
    Key below_key = new_key();
    Certificate below = certify(below_key.get(), "server", false, "DNS:localhost, IP:127.0.0.1", middle.get(), middle_key.get());
    harness::Server& outside_middle = serving("limited-intermediate-outside", write_certificates(dir + "/below.pem", {below.get(), middle.get()}),
                                              write_key(dir + "/below.key", below_key.get()));
    Key within_key = new_key();
    Certificate within = certify(within_key.get(), "server", false, "DNS:db.example.test", middle.get(), middle_key.get());
    harness::Server& inside_middle = serving("limited-intermediate-inside", write_certificates(dir + "/within.pem", {within.get(), middle.get()}),
                                             write_key(dir + "/within.key", within_key.get()));
    for (const std::string& file : {root_file, middle_file}) {
        check::part(file, [&] {
            handshake_refused(outside_middle, "localhost", "tls_ca=" + percent(file));
            handshake_refused(outside_middle, "127.0.0.1", "tls_ca=" + percent(file));
            Client::connect(url(inside_middle, "127.0.0.1", "tls_ca=" + percent(file) + "&tls_name=db.example.test")).ping();
        });
    }
}

namespace {
/// A server's chain made for a test: the server's key, the certificates
/// it serves (its own first), and those trusted.
struct Chain {
    Key key{nullptr, &EVP_PKEY_free};
    std::vector<Certificate> served;
    std::vector<Certificate> trusted;
};

using Again = std::function<void(X509*, EVP_PKEY*)>;

const Extensions SERVER = {{NID_basic_constraints, "critical,CA:FALSE"}, {NID_subject_alt_name, "DNS:localhost"}};
const Extensions AUTHORITY = {{NID_basic_constraints, "critical,CA:TRUE"}, {NID_key_usage, "critical,keyCertSign,cRLSign"}};

Extensions plus(Extensions extensions, int nid, const char* value) {
    extensions.emplace_back(nid, value);
    return extensions;
}

/// Made as version 1. Give it no extensions: a certificate of version 1
/// has none, and OpenSSL 3.5 will not serve one that carries them.
void version_1(X509* x) {
    X509_set_version(x, 0);
}

/// Signs it again with the issuer's key and `digest`.
Again with_digest(const EVP_MD* (*digest)()) {
    return [digest](X509* x, EVP_PKEY* signer) { sign(x, signer, digest()); };
}

/// The server's certificate, made with `extensions` and `more`, issued by
/// a root of `root_key`, which is trusted, and signed `again` if given.
Chain issued(Key root_key, const Extensions& extensions, const std::function<void(X509*)>& more = {}, const Again& again = {}, Key key = new_key()) {
    Chain chain;
    chain.trusted.push_back(make(root_key.get(), "test root", nullptr, nullptr, AUTHORITY));
    chain.served.push_back(make(key.get(), "server", chain.trusted[0].get(), root_key.get(), extensions, -3600, 30 * DAY, more));
    if (again) again(chain.served[0].get(), root_key.get());
    chain.key = std::move(key);
    return chain;
}

/// The server's certificate, issued by an intermediate authority of
/// `middle_key` made with `extensions` and `more` (and signed `again` if
/// given), which a trusted root issued.
Chain through(const Extensions& extensions, const std::function<void(X509*)>& more = {}, const Again& again = {}, Key middle_key = new_key()) {
    Chain chain;
    Key root_key = new_key();
    chain.trusted.push_back(make(root_key.get(), "test root", nullptr, nullptr, AUTHORITY));
    Certificate middle = make(middle_key.get(), "test intermediate", chain.trusted[0].get(), root_key.get(), extensions, -3600, 30 * DAY, more);
    if (again) again(middle.get(), root_key.get());
    chain.key = new_key();
    chain.served.push_back(make(chain.key.get(), "server", middle.get(), middle_key.get(), SERVER));
    chain.served.push_back(std::move(middle));
    return chain;
}

/// A server's certificate that is its own issuer, made with `extensions`
/// and `more` (and signed `again` if given), trusted as it is.
Chain own(const Extensions& extensions, const std::function<void(X509*)>& more = {}, const Again& again = {}, Key key = new_key()) {
    Chain chain;
    chain.served.push_back(make(key.get(), "server", nullptr, nullptr, extensions, -3600, 30 * DAY, more));
    if (again) again(chain.served[0].get(), key.get());
    chain.trusted.emplace_back(X509_dup(chain.served[0].get()), &X509_free);
    chain.key = std::move(key);
    return chain;
}

/// Its key's bytes (what its BIT STRING holds) as `rewrite` writes them
/// again, under the same algorithm.
void rewrite_key(X509* x, const std::function<std::vector<unsigned char>(const std::vector<unsigned char>&)>& rewrite) {
    X509_PUBKEY* key = X509_get_X509_PUBKEY(x);
    const unsigned char* bits = nullptr;
    int length = 0;
    X509_ALGOR* algorithm = nullptr;
    if (key == nullptr || X509_PUBKEY_get0_param(nullptr, &bits, &length, &algorithm, key) != 1) check::fail("no key to write again");
    const std::vector<unsigned char> now = rewrite(std::vector<unsigned char>(bits, bits + length));
    const ASN1_OBJECT* object = nullptr;
    int type = 0;
    const void* parameter = nullptr;
    X509_ALGOR_get0(&object, &type, &parameter, algorithm);
    void* curve = type == V_ASN1_OBJECT ? OBJ_nid2obj(OBJ_obj2nid(static_cast<const ASN1_OBJECT*>(parameter))) : nullptr;
    auto* copy = static_cast<unsigned char*>(OPENSSL_malloc(now.size()));
    if (copy == nullptr) check::fail("cannot write the key again");
    std::memcpy(copy, now.data(), now.size());
    if (X509_PUBKEY_set0_param(key, OBJ_nid2obj(OBJ_obj2nid(object)), type, curve, copy, static_cast<int>(now.size())) != 1) {
        check::fail("cannot write the key again");
    }
}

/// Its key's EC point written compressed (0x02 or 0x03, then x alone), as
/// OpenSSL reads it and ring does not: the key is the same.
void compressed(X509* x) {
    rewrite_key(x, [](std::vector<unsigned char> point) {
        if (point.size() < 3 || point[0] != 0x04) check::fail("no uncompressed point to compress");
        const std::size_t half = (point.size() - 1) / 2;
        point[0] = (point.back() & 1) != 0 ? 0x03 : 0x02;
        point.resize(half + 1);
        return point;
    });
}

/// Its key's EC point written hybrid (0x06 or 0x07, then x and y), as
/// OpenSSL reads it and ring does not: as long as an uncompressed one.
void hybrid(X509* x) {
    rewrite_key(x, [](std::vector<unsigned char> point) {
        if (point.size() < 3 || point[0] != 0x04) check::fail("no uncompressed point to write hybrid");
        point[0] = (point.back() & 1) != 0 ? 0x07 : 0x06;
        return point;
    });
}

using Integer = std::vector<unsigned char>;

/// The contents of the DER element of `tag` at `at`, which is moved past it.
Integer element(const std::vector<unsigned char>& der, std::size_t& at, unsigned char tag) {
    if (at + 2 > der.size() || der[at] != tag) check::fail("not the element expected");
    std::size_t length = der[at + 1];
    at += 2;
    if ((length & 0x80) != 0) {
        const std::size_t count = length & 0x7f;
        length = 0;
        for (std::size_t i = 0; i < count && at < der.size(); ++i) length = length << 8 | der[at++];
    }
    if (length > der.size() - at) check::fail("an element longer than what holds it");
    const Integer contents(der.begin() + static_cast<std::ptrdiff_t>(at), der.begin() + static_cast<std::ptrdiff_t>(at + length));
    at += length;
    return contents;
}

/// A DER element of `tag` holding `contents`.
std::vector<unsigned char> written(unsigned char tag, const std::vector<unsigned char>& contents) {
    std::vector<unsigned char> der{tag};
    if (contents.size() < 0x80) {
        der.push_back(static_cast<unsigned char>(contents.size()));
    } else {
        std::vector<unsigned char> length;
        for (std::size_t n = contents.size(); n != 0; n >>= 8) length.insert(length.begin(), static_cast<unsigned char>(n & 0xff));
        der.push_back(static_cast<unsigned char>(0x80 | length.size()));
        der.insert(der.end(), length.begin(), length.end());
    }
    der.insert(der.end(), contents.begin(), contents.end());
    return der;
}

/// Its RSA key written again, its modulus and exponent (the contents of
/// their INTEGERs) as `change` leaves them: the same values written
/// otherwise, as OpenSSL may read them and ring does not.
std::function<void(X509*)> rsa_written(const std::function<void(Integer& modulus, Integer& exponent)>& change) {
    return [change](X509* x) {
        rewrite_key(x, [&](const std::vector<unsigned char>& key) {
            std::size_t at = 0;
            const std::vector<unsigned char> sequence = element(key, at, 0x30);
            at = 0;
            Integer modulus = element(sequence, at, 0x02);
            Integer exponent = element(sequence, at, 0x02);
            change(modulus, exponent);
            std::vector<unsigned char> both = written(0x02, modulus);
            const std::vector<unsigned char> second = written(0x02, exponent);
            both.insert(both.end(), second.begin(), second.end());
            return written(0x30, both);
        });
    };
}

/// A new RSA key of `bits` with the public exponent `exponent`.
Key rsa_key(int bits, std::uint64_t exponent) {
    std::unique_ptr<EVP_PKEY_CTX, decltype(&EVP_PKEY_CTX_free)> ctx(EVP_PKEY_CTX_new_id(EVP_PKEY_RSA, nullptr), &EVP_PKEY_CTX_free);
    std::unique_ptr<BIGNUM, decltype(&BN_free)> e(BN_new(), &BN_free);
    EVP_PKEY* key = nullptr;
    if (!ctx || !e || BN_set_word(e.get(), static_cast<BN_ULONG>(exponent)) != 1 || EVP_PKEY_keygen_init(ctx.get()) != 1 ||
        EVP_PKEY_CTX_set_rsa_keygen_bits(ctx.get(), bits) != 1) {
        check::fail("cannot make a key");
    }
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    if (EVP_PKEY_CTX_set1_rsa_keygen_pubexp(ctx.get(), e.get()) != 1) check::fail("cannot make a key");
#else
    if (EVP_PKEY_CTX_set_rsa_keygen_pubexp(ctx.get(), e.get()) != 1) check::fail("cannot make a key");
    e.release();  // the context's now
#endif
    if (EVP_PKEY_keygen(ctx.get(), &key) != 1) check::fail("cannot make a key");
    return Key(key, &EVP_PKEY_free);
}

/// A key of RSA above 8192 bits, made once in a run, as making it is slow.
Key rsa_8200() {
    static Key key = new_key(EVP_PKEY_RSA, 8200);
    if (EVP_PKEY_up_ref(key.get()) != 1) check::fail("cannot share a key");
    return Key(key.get(), &EVP_PKEY_free);
}

/// The server's certificate issued by a trusted root of `root_key`, made
/// with `root_extensions` and `root_more` and signed by itself
/// `root_again` if given.
Chain under(Key root_key, const Extensions& root_extensions, const std::function<void(X509*)>& root_more, const Again& root_again = {}) {
    Chain chain;
    chain.trusted.push_back(make(root_key.get(), "test root", nullptr, nullptr, root_extensions, -3600, 30 * DAY, root_more));
    if (root_again) root_again(chain.trusted[0].get(), root_key.get());
    chain.key = new_key();
    chain.served.push_back(make(chain.key.get(), "server", chain.trusted[0].get(), root_key.get(), SERVER));
    return chain;
}

/// The server's certificate below `count` intermediate authorities, each
/// issued by the one above it, the first by a trusted root.
Chain below(int count) {
    Chain chain;
    Key root_key = new_key();
    chain.trusted.push_back(make(root_key.get(), "test root", nullptr, nullptr, AUTHORITY));
    std::vector<Certificate> middles;
    Key above = std::move(root_key);
    X509* issuer = chain.trusted[0].get();
    for (int i = 0; i < count; ++i) {
        Key middle_key = new_key();
        middles.push_back(make(middle_key.get(), "test intermediate " + std::to_string(i), issuer, above.get(), AUTHORITY));
        issuer = middles.back().get();
        above = std::move(middle_key);
    }
    chain.key = new_key();
    chain.served.push_back(make(chain.key.get(), "server", issuer, above.get(), SERVER));
    for (auto middle = middles.rbegin(); middle != middles.rend(); ++middle) chain.served.push_back(std::move(*middle));
    return chain;
}

/// Writes the certificates to a new file, in order, and says where.
std::string write_all(const std::string& path, const std::vector<Certificate>& certificates) {
    std::unique_ptr<BIO, decltype(&BIO_free)> out(BIO_new_file(path.c_str(), "w"), &BIO_free);
    for (const Certificate& certificate : certificates) {
        if (!out || PEM_write_bio_X509(out.get(), certificate.get()) != 1) check::fail("cannot write " + path);
    }
    return path;
}
}  // namespace

// The rest of what the Rust client (webpki, with ring's algorithms) asks
// of a server's chain, with a file of authorities and with the system's:
// below the trusted authority, every certificate is version 3, is signed
// by one of the algorithms it verifies, has no critical extension it does
// not read, and the server's is no authority while every one between is
// one, within its path length, and there are at most six of them; every
// key is one it verifies with, as ring reads it (an EC point
// uncompressed, an RSA exponent odd and of 3 to 2^33 - 1, RSA of at most
// 8192 bits, its INTEGERs written as DER writes them, with nothing after
// them); the trusted root
// itself is not asked its signature, version
// or extensions; and a certificate that is its own issuer is held to no
// name constraints of its own (webpki holds it to them, OpenSSL does not:
// the client refuses it). Where OpenSSL already refuses, the row guards it.
TEST(a_chain_is_asked_what_the_rust_client_asks_of_it) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string dir = harness::temp_dir();
    struct Case {
        const char* name;
        std::function<Chain()> chain;
        bool taken;
        // Served by OpenSSL, as the database server will not serve as its
        // own a certificate webpki cannot read (of version 1, with a
        // critical extension it does not read, or with its key's point
        // compressed).
        bool by_openssl = false;
    };
    const Case cases[] = {
        // The server's certificate, issued by the trusted root.
        {"server-version-1", [] { return issued(new_key(), {}, version_1); }, false, true},
        {"server-an-authority", [] { return issued(new_key(), {{NID_basic_constraints, "critical,CA:TRUE"}, {NID_subject_alt_name, "DNS:localhost"}}); }, false},
        {"server-critical-policies", [] { return issued(new_key(), plus(SERVER, NID_certificate_policies, "critical,DER:30:07:30:05:06:03:2a:03:04")); }, false, true},
        {"server-policies", [] { return issued(new_key(), plus(SERVER, NID_certificate_policies, "DER:30:07:30:05:06:03:2a:03:04")); }, true},
        {"server-ecdsa-sha1", [] { return issued(new_key(), SERVER, {}, with_digest(EVP_sha1)); }, false},
        {"server-ecdsa-sha224", [] { return issued(new_key(), SERVER, {}, with_digest(EVP_sha224)); }, false},
        {"server-ecdsa-sha384", [] { return issued(new_key(), SERVER, {}, with_digest(EVP_sha384)); }, true},
        {"server-ecdsa-sha512", [] { return issued(new_key(), SERVER, {}, with_digest(EVP_sha512)); }, false},
        {"server-key-ed25519", [] { return issued(new_key(), SERVER, {}, {}, new_key(EVP_PKEY_ED25519, 0)); }, true},
        {"server-compressed", [] { return issued(new_key(), SERVER, compressed); }, false, true},
        // The key of the root that signed it.
        {"root-rsa-2048", [] { return issued(new_key(EVP_PKEY_RSA, 2048), SERVER); }, true},
        {"root-rsa-2048-sha512", [] { return issued(new_key(EVP_PKEY_RSA, 2048), SERVER, {}, with_digest(EVP_sha512)); }, true},
        {"root-rsa-2048-pss",
         [] { return issued(new_key(EVP_PKEY_RSA, 2048), SERVER, {}, [](X509* x, EVP_PKEY* signer) { sign(x, signer, EVP_sha256(), true); }); },
         true},
        {"root-rsa-2048-sha224", [] { return issued(new_key(EVP_PKEY_RSA, 2048), SERVER, {}, with_digest(EVP_sha224)); }, false},
        {"root-rsa-1024", [] { return issued(new_key(EVP_PKEY_RSA, 1024), SERVER); }, false},
        {"root-rsa-pss-key", [] { return issued(new_key(EVP_PKEY_RSA_PSS, 2048), SERVER); }, false},
        {"root-p384-sha256", [] { return issued(new_key(EVP_PKEY_EC, NID_secp384r1), SERVER); }, true},
        {"root-p521", [] { return issued(new_key(EVP_PKEY_EC, NID_secp521r1), SERVER); }, false},
        {"root-ed25519", [] { return issued(new_key(EVP_PKEY_ED25519, 0), SERVER); }, true},
        {"root-rsa-8200", [] { return issued(rsa_8200(), SERVER); }, false},
        {"root-rsa-exponent-2^33-1", [] { return issued(rsa_key(2048, (std::uint64_t{1} << 33) - 1), SERVER); }, true},
        {"root-rsa-exponent-2^33+1", [] { return issued(rsa_key(2048, (std::uint64_t{1} << 33) + 1), SERVER); }, false},
        {"root-p256-compressed", [] { return under(new_key(), AUTHORITY, compressed); }, false},
        {"root-p384-compressed", [] { return under(new_key(EVP_PKEY_EC, NID_secp384r1), AUTHORITY, compressed); }, false},
        {"root-p256-hybrid", [] { return under(new_key(), AUTHORITY, hybrid); }, false},
        // The root itself is not asked its signature, version or extensions.
        {"root-sha1", [] { return under(new_key(EVP_PKEY_RSA, 2048), AUTHORITY, {}, with_digest(EVP_sha1)); }, true},
        {"root-version-1", [] { return under(new_key(), {}, version_1); }, true},
        // An intermediate authority between the server's and the root.
        {"intermediate-version-1", [] { return through(Extensions{}, version_1); }, false},
        {"intermediate-key-usage-alone", [] { return through({{NID_key_usage, "critical,keyCertSign,cRLSign"}}); }, false},
        {"intermediate-critical-policies", [] { return through(plus(AUTHORITY, NID_certificate_policies, "critical,DER:30:07:30:05:06:03:2a:03:04")); }, false},
        {"intermediate-ecdsa-sha512", [] { return through(AUTHORITY, {}, with_digest(EVP_sha512)); }, false},
        {"intermediate-p521", [] { return through(AUTHORITY, {}, {}, new_key(EVP_PKEY_EC, NID_secp521r1)); }, false},
        {"intermediate-compressed", [] { return through(AUTHORITY, compressed); }, false},
        // An RSA key of the same values, its INTEGERs written as ring does
        // not read them: with a needless leading zero (e = 65537 as 00 01
        // 00 01), or the modulus without the zero that keeps it positive;
        // or with bytes after its sequence (a DER NULL, 05 00).
        {"intermediate-rsa-written-again", [] { return through(AUTHORITY, rsa_written([](Integer&, Integer&) {}), {}, new_key(EVP_PKEY_RSA, 2048)); }, true},
        {"intermediate-rsa-exponent-padded",
         [] { return through(AUTHORITY, rsa_written([](Integer&, Integer& e) { e.insert(e.begin(), 0x00); }), {}, new_key(EVP_PKEY_RSA, 2048)); },
         false},
        {"intermediate-rsa-modulus-padded",
         [] { return through(AUTHORITY, rsa_written([](Integer& n, Integer&) { n.insert(n.begin(), 0x00); }), {}, new_key(EVP_PKEY_RSA, 2048)); },
         false},
        {"intermediate-rsa-modulus-negative",
         [] {
             return through(AUTHORITY, rsa_written([](Integer& n, Integer&) {
                                if (n.size() < 2 || n[0] != 0x00 || (n[1] & 0x80) == 0) check::fail("no zero before the modulus");
                                n.erase(n.begin());
                            }),
                            {}, new_key(EVP_PKEY_RSA, 2048));
         },
         false},
        {"intermediate-rsa-trailing-bytes",
         [] {
             return through(AUTHORITY,
                            [](X509* x) {
                                rsa_written([](Integer&, Integer&) {})(x);
                                rewrite_key(x, [](std::vector<unsigned char> key) {
                                    key.push_back(0x05);
                                    key.push_back(0x00);
                                    return key;
                                });
                            },
                            {}, new_key(EVP_PKEY_RSA, 2048));
         },
         false},
        {"six-intermediates", [] { return below(6); }, true},
        {"seven-intermediates", [] { return below(7); }, false},
        {"intermediate-path-length-0",
         [] { return through({{NID_basic_constraints, "critical,CA:TRUE,pathlen:0"}, {NID_key_usage, "critical,keyCertSign,cRLSign"}}); },
         true},
        {"intermediate-path-length-0-above-another",
         [] {
             Chain chain;
             Key root_key = new_key();
             chain.trusted.push_back(make(root_key.get(), "test root", nullptr, nullptr, AUTHORITY));
             Key limited_key = new_key();
             Certificate limited = make(limited_key.get(), "limited intermediate", chain.trusted[0].get(), root_key.get(),
                                        {{NID_basic_constraints, "critical,CA:TRUE,pathlen:0"}, {NID_key_usage, "critical,keyCertSign,cRLSign"}});
             Key lower_key = new_key();
             Certificate lower = make(lower_key.get(), "lower intermediate", limited.get(), limited_key.get(), AUTHORITY);
             chain.key = new_key();
             chain.served.push_back(make(chain.key.get(), "server", lower.get(), lower_key.get(), SERVER));
             chain.served.push_back(std::move(lower));
             chain.served.push_back(std::move(limited));
             return chain;
         },
         false},
        {"intermediate-path-length-0-above-a-self-issued-one",
         [] {
             // Below the limited one, one of the same name (as a new key
             // of the same authority is): OpenSSL does not count such an
             // intermediate against a path length, webpki does.
             const Extensions identified = {{NID_subject_key_identifier, "hash"}, {NID_authority_key_identifier, "keyid"}};
             Extensions limiting = {{NID_basic_constraints, "critical,CA:TRUE,pathlen:0"}, {NID_key_usage, "critical,keyCertSign,cRLSign"}};
             limiting.insert(limiting.end(), identified.begin(), identified.end());
             Extensions renewed = AUTHORITY;
             renewed.insert(renewed.end(), identified.begin(), identified.end());
             Extensions server = SERVER;
             server.insert(server.end(), identified.begin(), identified.end());
             Chain chain;
             Key root_key = new_key();
             chain.trusted.push_back(make(root_key.get(), "test root", nullptr, nullptr, {{NID_basic_constraints, "critical,CA:TRUE"}, {NID_subject_key_identifier, "hash"}}));
             Key limited_key = new_key();
             Certificate limited = make(limited_key.get(), "intermediate", chain.trusted[0].get(), root_key.get(), limiting);
             Key lower_key = new_key();
             Certificate lower = make(lower_key.get(), "intermediate", limited.get(), limited_key.get(), renewed);
             chain.key = new_key();
             chain.served.push_back(make(chain.key.get(), "server", lower.get(), lower_key.get(), server));
             chain.served.push_back(std::move(lower));
             chain.served.push_back(std::move(limited));
             return chain;
         },
         false},
        // A certificate that is its own issuer, trusted as it is.
        {"own-version-1", [] { return own({}, version_1); }, false, true},
        {"own-an-authority", [] { return own({{NID_basic_constraints, "critical,CA:TRUE"}, {NID_subject_alt_name, "DNS:localhost"}}); }, false},
        {"own-critical-policies", [] { return own(plus(SERVER, NID_certificate_policies, "critical,DER:30:07:30:05:06:03:2a:03:04")); }, false, true},
        {"own-ecdsa-sha512", [] { return own(SERVER, {}, with_digest(EVP_sha512)); }, false},
        {"own-name-constraints", [] { return own(plus(SERVER, NID_name_constraints, "critical,permitted;DNS:.example.test")); }, false},
        {"own-p384", [] { return own(SERVER, {}, {}, new_key(EVP_PKEY_EC, NID_secp384r1)); }, true},
        {"own-ed25519", [] { return own(SERVER, {}, {}, new_key(EVP_PKEY_ED25519, 0)); }, true},
    };
    for (const Case& c : cases) {
        check::part(c.name, [&] {
            const Chain chain = c.chain();
            const std::string name = std::string("as-rust-reads-") + c.name;
            const std::string served = write_all(dir + "/" + name + ".pem", chain.served);
            const std::string key = write_key(dir + "/" + name + ".key", chain.key.get());
            const std::string trusted = write_all(dir + "/" + name + "-trusted.pem", chain.trusted);
            if (c.by_openssl) {
                OpenSslServer to(served, key);
                verified(to.port(), trusted, c.taken);
            } else {
                verified(serving(name, served, key), trusted, c.taken);
            }
        });
    }
}

// A key webpki distrusts (verify_cert.rs DISTRUSTED_SPKIS, eMudhra's G3
// authorities) is refused wherever it is in a chain, the anchor included.
// Nobody here holds such a key, so no handshake can show it: the chain
// check is asked of the certificates, the key put in place of each one's
// in turn.
TEST(a_chain_with_a_key_webpki_distrusts_is_refused) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    // EMDVTLSCAG3B.spki.der, after its SEQUENCE's tag and length.
    const std::string spki_hex =
        "3076301006072a8648ce3d020106052b8104002203620004e79ed9c04a9773c4735e51111da85ac2bd5e64ab374b80e12cbc2038ec1e4f0e3b812fc9859e1e67afb04e2"
        "f8bc97f7485ba65aa911ee8a4e45b62d5cc03d56be678b3c38cb4dc937ca2460e238453c892935d29d44f91e15606b63ccedab468";
    Bytes spki;
    for (std::size_t i = 0; i + 1 < spki_hex.size(); i += 2) spki.push_back(static_cast<std::uint8_t>(std::stoi(spki_hex.substr(i, 2), nullptr, 16)));
    const unsigned char* at = spki.data();
    Key distrusted(d2i_PUBKEY(nullptr, &at, static_cast<long>(spki.size())), &EVP_PKEY_free);
    if (!distrusted) check::fail("cannot read the distrusted key");
    auto der = [](auto write, auto* of) {
        unsigned char* out = nullptr;
        const int length = write(of, &out);
        if (length <= 0) check::fail("cannot write DER");
        Bytes bytes(out, out + length);
        OPENSSL_free(out);
        return bytes;
    };
    const Chain chain = through(AUTHORITY);
    X509* const certificates[] = {chain.served[0].get(), chain.served[1].get(), chain.trusted[0].get()};
    std::vector<Bytes> taken;
    for (X509* certificate : certificates) taken.push_back(der(i2d_X509, certificate));
    CHECK_EQ(detail::chain_refusal(taken), X509_V_OK);
    const char* const where[] = {"server", "intermediate", "anchor"};
    for (int i = 0; i < 3; ++i) {
        check::part(where[i], [&] {
            Certificate changed(X509_dup(certificates[i]), &X509_free);
            if (!changed || X509_set_pubkey(changed.get(), distrusted.get()) != 1) check::fail("cannot put the key in");
            // Signed again, by any key, so that it is written again: the
            // check does not look at the signatures of a chain this long.
            sign(changed.get(), chain.key.get(), EVP_sha256());
            CHECK(der(i2d_X509_PUBKEY, X509_get_X509_PUBKEY(changed.get())) == spki);
            std::vector<Bytes> chain_of = taken;
            chain_of[static_cast<std::size_t>(i)] = der(i2d_X509, changed.get());
            CHECK_EQ(detail::chain_refusal(chain_of), X509_V_ERR_CERT_REJECTED);
        });
    }
}

// A certificate block holding bytes after the certificate is refused, in
// a tls_ca file as in a tls_cert file, as the Rust client refuses it.
TEST(a_certificate_followed_by_more_bytes_is_refused) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    std::unique_ptr<BIO, decltype(&BIO_free)> in(BIO_new_file(harness::fixture("ca.pem").c_str(), "r"), &BIO_free);
    std::unique_ptr<X509, decltype(&X509_free)> read(in ? PEM_read_bio_X509(in.get(), nullptr, nullptr, nullptr) : nullptr, &X509_free);
    if (!read) check::fail("cannot read ca.pem");
    Bytes block(static_cast<std::size_t>(i2d_X509(read.get(), nullptr)));
    unsigned char* at = block.data();
    i2d_X509(read.get(), &at);
    block.push_back(0x05);
    block.push_back(0x00);
    const std::string path = harness::temp_dir() + "/trailing.pem";
    std::unique_ptr<BIO, decltype(&BIO_free)> out(BIO_new_file(path.c_str(), "w"), &BIO_free);
    if (!out || PEM_write_bio(out.get(), PEM_STRING_X509, "", block.data(), static_cast<long>(block.size())) <= 0) check::fail("cannot write " + path);
    out.reset();
    const std::string nowhere = "database://test:" + PASSWORD + "@localhost:1?";
    for (const std::string& setting : {std::string("tls_ca="), std::string("tls_cert=")}) {
        check::part(setting, [&] {
            CHECK_EQ(REFUSED(Connection, nowhere + setting + percent(path)).message(), "TLS cannot be set up: " + path + ": a certificate in the file cannot be read");
        });
    }
}

// With no host and no tls_name there is no name the certificate could be
// for: the client refuses before it dials, however the server is to be
// verified, as the Rust client refuses.
TEST(a_client_with_no_name_for_the_certificate_refuses_before_dialing) {
    if (!built_with_tls()) check::skip("this build of the client has no TLS");
    const std::string no_name = "TLS cannot be set up: \"\" is not a name a certificate can be for";
    // Nothing listens on the port: a client that dialed would say so.
    const std::string nowhere = "database://test:" + PASSWORD + "@[]:1?";
    const std::string cert = harness::fixture("server.pem");
    for (const std::string& settings : {ca(), std::string("tls=on"), "tls_cert=" + percent(cert)}) {
        check::part(settings, [&] { CHECK_EQ(REFUSED(Connection, nowhere + settings).message(), no_name); });
    }
    for (const Tls& how : {Tls{harness::fixture("ca.pem"), std::nullopt, std::nullopt}, Tls{}, Tls{std::nullopt, std::nullopt, cert}}) {
        Config config("", 1, "test", PASSWORD);
        config.tls = how;
        CHECK_EQ(REFUSED(Connection, config).message(), no_name);
    }
    // An empty name given is no name either, whatever the host.
    for (const Tls& how : {Tls{harness::fixture("ca.pem"), std::string()}, Tls{std::nullopt, std::string()}, Tls{std::nullopt, std::string(), cert}}) {
        Config config("localhost", 1, "test", PASSWORD);
        config.tls = how;
        CHECK_EQ(REFUSED(Connection, config).message(), no_name);
    }
    // A file that cannot be read is said first, as the Rust client says it.
    matches(REFUSED(Connection, nowhere + "tls_ca=%2Fnowhere%2Fca.pem").message(), "TLS cannot be set up: /nowhere/ca.pem: .");
}
#endif

int main(int argc, char** argv) {
    int status = check::run(argc, argv);
    try {
        harness::stop_all();
    } catch (const std::exception& e) {
        std::cout << "stopping the servers failed: " << e.what() << std::endl;
        if (status != 1) status = 1;
    }
    return status;
}
