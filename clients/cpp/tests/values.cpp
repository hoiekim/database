// How C++ values stand for the database's, and the client's own parts that
// need no server: URLs and rows.

#include <chrono>
#include <cstdint>
#include <limits>
#include <stdexcept>
#include <string>
#include <vector>

#include "check.hpp"
#include "hoie/database/client.hpp"
#include "hoie/database/codec.hpp"
#include "hoie/database/connection.hpp"
#include "json.hpp"

using namespace hoie::database;

namespace {

Bytes encode(const Value& v) {
    codec::Writer w;
    codec::put_value(w, v);
    return w.buf;
}

Value decode(const Bytes& data) {
    codec::Reader r(data);
    Value v = codec::get_value(r);
    r.finish();
    return v;
}

Value back(const Value& v) {
    return decode(encode(v));
}

/// The bytes of a JSON value on the wire: its tag, its length and its text.
Bytes json_bytes(const std::string& text) {
    Bytes out{11};
    codec::Writer w;
    w.text(text);
    out.insert(out.end(), w.buf.begin(), w.buf.end());
    return out;
}

static_assert(!std::is_constructible_v<Value, int*>, "a pointer is not a value");
static_assert(!std::is_constructible_v<Value, std::chrono::seconds>, "a span of time is not a value");
static_assert(!std::is_constructible_v<Value, char>, "a character is not an integer here");
static_assert(std::is_constructible_v<Value, char*>, "a char* is text");

}  // namespace

TEST(each_cpp_type_has_one_kind) {
    Uuid seven;
    seven.bytes[15] = 7;
    using K = Value::Kind;
    struct Case {
        int tag;
        K kind;
        Value value;
    };
    std::vector<Case> cases = {{0, K::Null, nullptr},
                               {2, K::Bool, true},
                               {1, K::Bool, false},
                               {3, K::Int, 7},
                               {4, K::Float, 7.0},
                               {5, K::Decimal, Decimal(7)},
                               {6, K::Text, "7"},
                               {7, K::Bytes, Bytes{'7'}},
                               {8, K::Uuid, seven},
                               {9, K::Timestamp, timestamp_from_micros(7)},
                               {10, K::Date, Date{7}},
                               {11, K::Json, Json("7")},
                               {12, K::List, Value::List{7}}};
    for (const Case& c : cases) {
        CHECK_EQ(int{encode(c.value)[0]}, c.tag);
        CHECK_EQ(c.value.kind(), c.kind);
    }
    CHECK_EQ(encode(short{7}), encode(7));
    CHECK_EQ(encode(7u), encode(7));
    CHECK_EQ(encode(std::uint64_t{7}), encode(7));
    CHECK_EQ(encode(7LL), encode(7));
    CHECK_EQ(encode(7.0f), encode(7.0));
    CHECK_EQ(encode(std::string_view("7")), encode("7"));
    CHECK_EQ(encode(std::string("7")), encode("7"));
    // Text that is not const is text too, not a pointer.
    char seven_text[] = "7";
    char* seven_pointer = seven_text;
    CHECK_EQ(encode(seven_text), encode("7"));
    CHECK_EQ(encode(seven_pointer), encode("7"));
}

TEST(integers_are_64_bit) {
    const std::int64_t max = std::numeric_limits<std::int64_t>::max(), min = std::numeric_limits<std::int64_t>::min();
    for (std::int64_t n : {std::int64_t{0}, std::int64_t{1}, std::int64_t{-1}, std::int64_t{63}, std::int64_t{64}, std::int64_t{-64}, std::int64_t{-65},
                           std::int64_t{1} << 53, max, min}) {
        CHECK_EQ(back(n), Value(n));
    }
    CHECK_THROWS(std::out_of_range, Value(std::uint64_t{1} << 63));
    CHECK_EQ(back(std::uint64_t{max}), Value(max));
    CHECK_EQ(encode(0), (Bytes{3, 0}));
    CHECK_EQ(encode(-1), (Bytes{3, 1}));
    CHECK_EQ(encode(1), (Bytes{3, 2}));
}

TEST(decimals_are_exact) {
    for (const char* text : {"0", "-12345.67", "0.000001", "5.00", "123456789012345678.90", "170141183460469231731687303715884105727",
                             "-170141183460469231731687303715884105727", "-0.000000000000000000000000000001"}) {
        check::part(text, [&] { CHECK_EQ(back(Decimal::parse(text)).get<Decimal>().to_string(), std::string(text)); });
    }
    // As the server reads a number from text.
    CHECK_EQ(Decimal::parse("1E+3").to_string(), std::string("1000"));
    CHECK_EQ(Decimal::parse(".5").to_string(), std::string("0.5"));
    CHECK_EQ(Decimal::parse("2.5E-4").to_string(), std::string("0.00025"));
    CHECK_EQ(Decimal::parse(" +7 ").to_string(), std::string("7"));
    CHECK_EQ(back(Decimal::parse("-0")).get<Decimal>().to_string(), std::string("0"));
    CHECK_EQ(Decimal::parse("1E+38").to_string(), std::string("100000000000000000000000000000000000000"));
    // More digits after the point than can be kept are rounded away,
    // halves away from zero.
    CHECK_EQ(Decimal::parse("0.0000000000000000000000000000015").to_string(), std::string("0.000000000000000000000000000002"));
    CHECK_EQ(Decimal::parse("-0.0000000000000000000000000000015").to_string(), std::string("-0.000000000000000000000000000002"));
    CHECK_EQ(Decimal::parse("1e-31").to_string(), std::string("0.000000000000000000000000000000"));
    for (const char* bad : {"", ".", "-", "1.2.3", "abc", "1e", "0x10", "NaN", "Infinity"}) {
        check::part(bad, [&] { CHECK_THROWS(std::invalid_argument, Decimal::parse(bad)); });
    }
    for (const char* big : {"170141183460469231731687303715884105728", "-170141183460469231731687303715884105728", "1E+39",
                            "1234567890123456789012345678901234567890", "0E+100000000", "1E+10000000", "1e-300"}) {
        check::part(big, [&] { CHECK_THROWS(std::out_of_range, Decimal::parse(big)); });
    }
    // An exponent beyond 32 bits is no number the server reads either.
    CHECK_THROWS(std::invalid_argument, Decimal::parse("1E+999999999999999999"));
    // Equal numerically, different on the wire, as on the server.
    CHECK(Decimal::parse("5.00") == Decimal(5));
    CHECK(encode(Decimal::parse("5.00")) != encode(Decimal(5)));
    CHECK(Decimal::parse("-0.5") < Decimal(0));
    CHECK(Decimal::parse("0.1") < Decimal::parse("0.10000000000000000000000000001"));
    CHECK_EQ(Decimal(-1234, 2).to_string(), std::string("-12.34"));
    CHECK_THROWS(std::out_of_range, Decimal(1, 31));
    // The one mantissa that cannot be negated is refused when read.
    std::array<std::uint8_t, 16> lowest{};
    lowest[15] = 0x80;
    CHECK_THROWS(std::out_of_range, Decimal::from_bytes(lowest, 0));
    Bytes wire{5, 0};
    wire.insert(wire.end(), lowest.begin(), lowest.end());
    CHECK_THROWS(ProtocolError, decode(wire));
}

TEST(timestamps_are_microseconds_in_utc) {
    Timestamp moment = timestamp_from_micros(1'772'706'030'123'456);
    CHECK_EQ(to_string(Value(moment)), std::string("2026-03-05T10:20:30.123456Z"));
    CHECK_EQ(back(moment), Value(moment));
    CHECK_EQ(to_string(Value(timestamp_from_micros(-1))), std::string("1969-12-31T23:59:59.999999Z"));
    CHECK_EQ(micros_of(std::chrono::floor<std::chrono::microseconds>(std::chrono::system_clock::from_time_t(1))), std::int64_t{1'000'000});
    for (std::int64_t edge : {std::numeric_limits<std::int64_t>::max(), std::numeric_limits<std::int64_t>::min(), std::int64_t{0}}) {
        CHECK_EQ(back(timestamp_from_micros(edge)), Value(timestamp_from_micros(edge)));
    }
}

TEST(dates_are_days) {
    CHECK_EQ(Date::from_ymd(2026, 3, 5).days, 20'517);
    CHECK_EQ(Date::from_ymd(1969, 12, 31).days, -1);
    CHECK_EQ(Date::from_ymd(2024, 2, 29).days, 19'782);
    Date::Ymd day = Date{20'517}.ymd();
    CHECK_EQ(day.year, std::int64_t{2026});
    CHECK_EQ(day.month, 3u);
    CHECK_EQ(day.day, 5u);
    CHECK_EQ(to_string(Value(Date{-1})), std::string("1969-12-31"));
    for (std::int32_t edge : {std::numeric_limits<std::int32_t>::max(), std::numeric_limits<std::int32_t>::min(), 0}) {
        CHECK_EQ(back(Date{edge}), Value(Date{edge}));
        Date::Ymd ymd = Date{edge}.ymd();
        CHECK_EQ(Date::from_ymd(ymd.year, ymd.month, ymd.day).days, edge);
    }
    CHECK_THROWS(std::out_of_range, Date::from_ymd(2026, 2, 29));
    CHECK_THROWS(std::out_of_range, Date::from_ymd(2026, 13, 1));
    CHECK_THROWS(std::out_of_range, Date::from_ymd(2026, 4, 31));
    CHECK_THROWS(std::out_of_range, Date::from_ymd(6'000'000, 1, 1));
    // A date the server sends that 32 bits do not hold is not a date.
    codec::Writer w;
    w.u8(10);
    w.zigzag(std::int64_t{1} << 31);
    CHECK_THROWS(ProtocolError, decode(w.buf));
}

TEST(json_is_kept_as_written_and_checked) {
    const std::string text = "{\"a\":[1,2.5,null,{\"b\":\"c\"}],\"\xc3\xa9\":\"\xc3\xbc\\n\\\"\\\\\"}";
    CHECK_EQ(encode(Json(text)), json_bytes(text));
    CHECK_EQ(back(Json(text)), Value(Json(text)));
    CHECK_EQ(Json().text(), std::string("null"));
    CHECK_EQ(Json::string("a\"\\\n\x01").text(), std::string("\"a\\\"\\\\\\n\\u0001\""));
    CHECK_THROWS(std::invalid_argument, Json::string("\xff"));
    // The server keeps JSON integers within 64 bits, signed or not, and
    // reads a larger one as a float: one is refused, not changed.
    Json(" [18446744073709551615, -9223372036854775808] ");
    Json("1.1805916207174113e21");
    for (const char* bad : {"18446744073709551616", "[1,{\"b\":-9223372036854775809}]", "1180591620717411303424", "1e400", "-1e400"}) {
        check::part(bad, [&] { CHECK_THROWS(std::invalid_argument, Json(bad)); });
    }
    for (const char* bad : {"", "{", "[1,]", "01", "nan", "1 2", "\"\\ud800\"", "\"\\udc00x\"", "{\"a\" 1}", "\"\t\"", "\"\xff\"", "'a'", "tru"}) {
        check::part(bad, [&] { CHECK_THROWS(std::invalid_argument, Json(bad)); });
    }
    // A pair of escaped surrogates is one character.
    Json("\"\\ud83d\\ude00\"");
    std::string deep(Json::MAX_DEPTH, '[');
    deep += std::string(Json::MAX_DEPTH, ']');
    Json{deep};
    CHECK_THROWS(std::invalid_argument, Json("[" + deep + "]"));
    // What the server sends must be JSON too.
    CHECK_THROWS(ProtocolError, decode(json_bytes("{")));
}

TEST(text_must_be_utf8) {
    CHECK_EQ(back(std::string("\xc3\xa9\xf0\x9f\x98\x80")), Value(std::string("\xc3\xa9\xf0\x9f\x98\x80")));
    // Half a surrogate pair has no UTF-8 form.
    for (const char* bad : {"a\xed\xa0\x80" "b", "\xff", "\xc3", "\xc0\x80", "\xf4\x90\x80\x80"}) {
        check::part(tjson::hex(reinterpret_cast<const std::uint8_t*>(bad), std::char_traits<char>::length(bad)),
                    [&] { CHECK_THROWS(std::invalid_argument, encode(std::string(bad))); });
    }
    CHECK_THROWS(ProtocolError, decode(Bytes{6, 1, 0xff}));
}

TEST(lists_nest_as_deep_as_the_server_reads) {
    Value v = 1;
    for (unsigned i = 0; i < codec::MAX_DEPTH; ++i) v = Value::List{v};
    CHECK_EQ(back(v), v);
    CHECK_THROWS(std::out_of_range, encode(Value::List{v}));
}

TEST(reads_a_url) {
    Config c = Config::from_url("database://shop:s3cr%40t@db:6000?pool=3&statement_timeout=1.5&name=shop-1");
    CHECK_EQ(c.host, std::string("db"));
    CHECK_EQ(c.port, std::uint16_t{6000});
    CHECK_EQ(c.database, std::string("shop"));
    CHECK_EQ(c.password, std::string("s3cr@t"));
    CHECK_EQ(c.pool_size, std::size_t{3});
    CHECK_EQ(c.statement_timeout.count(), 1500);
    CHECK_EQ(c.name, std::string("shop-1"));
    c = Config::from_url("database://anything:pw@localhost/blog");
    CHECK_EQ(c.port, std::uint16_t{5454});
    CHECK_EQ(c.database, std::string("blog"));
    Config admin = Config::from_url("database://adminpw@localhost");
    CHECK_EQ(admin.database, std::string(""));
    CHECK_EQ(admin.password, std::string("adminpw"));
    c = Config::from_url("database://d:a%3Ab%40c@h?connect_timeout=2&lock_wait=0.25");
    CHECK_EQ(c.password, std::string("a:b@c"));
    CHECK_EQ(c.connect_timeout.count(), 2000);
    CHECK_EQ(c.lock_wait.count(), 250);
    CHECK(!c.tls);
    CHECK(!Config::from_url("database://shop:pw@db?tls=off").tls);
    CHECK(Config::from_url("database://shop:pw@db?tls=on").tls == Tls{});
    Config authority = Config::from_url("database://shop:pw@10.0.0.5?tls_ca=%2Fetc%2Fdatabase%2Fca.pem&tls_name=db.example.com");
    CHECK(authority.tls == (Tls{std::string("/etc/database/ca.pem"), std::string("db.example.com")}));
    CHECK(Config::from_url("database://shop:pw@db?tls_name=db.example.com&tls=on").tls == (Tls{std::nullopt, std::string("db.example.com")}));
    CHECK(!c.role);
    // A role is a setting, and the password before the host is then the
    // role's.
    Config role = Config::from_url("database://shop:rolepw@db?role=reader");
    CHECK_EQ(role.database, std::string("shop"));
    CHECK(role.role == std::optional<std::string>("reader"));
    CHECK_EQ(role.password, std::string("rolepw"));
    CHECK(Config::from_url("database://rolepw@db/shop?role=night%20reader").role == std::optional<std::string>("night reader"));
    CHECK_EQ(Config::from_url("database://shop:pw@[::1]:7000").host, std::string("[::1]"));
    // A socket in place of the host and port, and how many runs a
    // transaction gets beside other writers.
    CHECK(!admin.socket);
    CHECK_EQ(admin.optimistic_runs, std::size_t{2});
    Config local = Config::from_url("database://shop:pw@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock&optimistic_runs=1");
    CHECK(local.socket == std::optional<std::string>("/run/database/database.sock"));
    CHECK_EQ(local.optimistic_runs, std::size_t{1});
    CHECK_EQ(Config::from_url("database://a:b@h/d?optimistic_runs=0").optimistic_runs, std::size_t{0});
    CHECK_EQ(Config::from_url("database://a:b@h/d?optimistic_runs=%2B3").optimistic_runs, std::size_t{3});
    // The server's certificate itself, in place of an authority.
    Tls exactly;
    exactly.cert = "server.pem";
    CHECK(Config::from_url("database://shop:pw@db?tls=on&tls_cert=server.pem").tls == exactly);
    CHECK(Config::from_url("database://shop:pw@db?tls_cert=server.pem").tls == exactly);
    exactly.name = "db.example.com";
    CHECK(Config::from_url("database://shop:pw@db?tls_cert=server.pem&tls_name=db.example.com").tls == exactly);
    for (const char* bad : {
             "database://a:b@h/d?tls_cert=",
             "database://a:b@h/d?tls_ca=a&tls_cert=b",
             "database://a:b@h/d?tls_cert=a&tls_ca=b",
             "database://a:b@h/d?tls_ca=a&tls_ca=b",
             "database://a:b@h/d?tls=off&tls_cert=server.pem",
             "database://a:b@h/d?socket=",
             "database://a:b@h/d?tls=on&socket=%2Frun%2Fdb.sock",
             "database://a:b@h/d?socket=%2Frun%2Fdb.sock&tls_cert=server.pem",
             "database://a:b@h/d?optimistic_runs=two",
             "database://a:b@h/d?optimistic_runs=",
             "database://a:b@h/d?optimistic_runs=-1",
             "database://a:b@h/d?optimistic_runs=1.5",
             "database://a:b@h/d?optimistic_runs=%2B",
             "database://a:b@h/d?optimistic_runs=99999999999999999999999",
         }) {
        check::part(bad, [&] {
            DbError e = CHECK_THROWS(DbError, Config::from_url(bad));
            CHECK_EQ(e.code(), ErrorCode::InvalidRequest);
        });
    }
    for (const char* bad : {
             "database://a:b@h/d?statement_timeout=-1",
             "database://a:b@h/d?lock_wait=NaN",
             "database://a:b@h/d?connect_timeout=1e400",
             "database://a:b@h/d?connect_timeout=1e300",
             "postgres://a:b@h/d",
             "database://nohost",
             "database://a:b@:1/d",
             "database://a:b@h:x/d",
             "database://a:b@h:65536/d",
             "database://a:b@h/d?pool=0",
             "database://a:b@h/d?what=1",
             "database://a:%zz@h/d",
             "database://a:%ff@h/d",
             "database://a:b@h/d?name",
             "database://a:b@h/d?tls=yes",
             "database://a:b@h/d?tls=",
             "database://a:b@h/d?tls=off&tls_ca=ca.pem",
             "database://a:b@h/d?tls_name=db&tls=off",
             "database://a:b@h/d?tls_ca=",
             "database://a:b@h/d?tls_name=",
             "database://a:b@h/d?role=",
             "database://a:b@h/d?role",
             // A role is a role of a database, and this URL names none.
             "database://adminpw@h?role=reader",
         }) {
        check::part(bad, [&] {
            DbError e = CHECK_THROWS(DbError, Config::from_url(bad));
            CHECK_EQ(e.code(), ErrorCode::InvalidRequest);
        });
    }
}

TEST(rights_are_read_from_their_names_and_written_back) {
    CHECK(Rights::parse("read") == Rights::READ);
    CHECK(Rights::parse("read, insert") == (Rights::READ | Rights::INSERT));
    CHECK(Rights::parse("write") == (Rights::INSERT | Rights::UPDATE | Rights::DELETE));
    CHECK(Rights::parse("all") == Rights::ALL);
    CHECK_EQ(Rights::ALL.to_string(), std::string("read, insert, update, delete, schema"));
    CHECK_EQ(Rights::parse("schema,read").names(), (std::vector<std::string>{"read", "schema"}));
    CHECK(Rights::ALL.contains(Rights::WRITE) && !Rights::WRITE.contains(Rights::READ));
    CHECK(Rights::NONE.empty() && !Rights::READ.empty());
    for (const char* bad : {"drop", "", "read,", "Read"}) {
        check::part(bad, [&] {
            DbError e = CHECK_THROWS(DbError, Rights::parse(bad));
            CHECK_EQ(e.code(), ErrorCode::InvalidRequest);
        });
    }
    CHECK(CHECK_THROWS(DbError, Rights::parse("drop")).message().find("\"drop\" is not a right") == 0);
    // A bit that is no right is refused: a later version may give it a
    // meaning.
    for (unsigned bits = 0; bits <= 255; ++bits) {
        bool taken = true;
        try {
            CHECK_EQ(Rights::from_bits(static_cast<std::uint8_t>(bits)).bits, static_cast<std::uint8_t>(bits));
        } catch (const DbError& e) {
            CHECK_EQ(e.code(), ErrorCode::InvalidRequest);
            taken = false;
        }
        CHECK_EQ(taken, bits < 32);
    }
}

TEST(rows_and_their_columns) {
    Rows rows(codec::RowSet{{"id", "name"}, {{1, "ann"}, {2, "bob"}}, 2, 10});
    CHECK_EQ(rows.size(), std::size_t{2});
    CHECK_EQ(rows.affected(), std::uint64_t{2});
    CHECK(rows.total() == std::optional<std::uint64_t>(10));
    CHECK_EQ(rows.columns(), (std::vector<std::string>{"id", "name"}));
    const Row& first = rows[0];
    CHECK_EQ(first["id"], Value(1));
    CHECK_EQ(first[1], Value("ann"));
    CHECK_EQ(first[std::string("name")], Value("ann"));
    CHECK(first.find("name") != nullptr && *first.find("name") == Value("ann"));
    CHECK(first.find("nothing") == nullptr);
    CHECK_THROWS(std::out_of_range, first["nothing"]);
    CHECK_THROWS(std::out_of_range, first[2]);
    std::vector<Value> values(first.begin(), first.end());
    CHECK_EQ(values, (std::vector<Value>{1, "ann"}));
    CHECK_EQ(rows.column(), (std::vector<Value>{1, 2}));
    CHECK_EQ(rows.column("name"), (std::vector<Value>{"ann", "bob"}));
    CHECK(rows.opt() == first);
    DbError several = CHECK_THROWS(DbError, rows.one());
    CHECK_EQ(several.code(), ErrorCode::InvalidRequest);
    Rows empty{codec::RowSet{}};
    CHECK(!empty.opt());
    DbError none = CHECK_THROWS(DbError, empty.one());
    CHECK_EQ(none.code(), ErrorCode::NotFound);
}

TEST(an_error_code_this_version_does_not_know_is_internal) {
    CHECK_EQ(error_code_from_wire(200), ErrorCode::Internal);
    CHECK_EQ(error_code_from_wire(0), ErrorCode::Internal);
    CHECK_EQ(error_code_from_wire(22), ErrorCode::Conflict);
    CHECK_EQ(error_code_from_wire(24), ErrorCode::Unmet);
    CHECK_EQ(error_code_from_wire(26), ErrorCode::SeveralShards);
    CHECK_EQ(error_code_from_wire(27), ErrorCode::Internal);
    DbError e(ErrorCode::UniqueViolation, "duplicate key", std::string("users_email"), std::string("users"));
    CHECK_EQ(std::string(e.what()), std::string("duplicate key (users_email)"));
    CHECK(e.violates("users_email"));
}

CHECK_MAIN
