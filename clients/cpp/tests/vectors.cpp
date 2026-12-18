// The golden vectors: this client writes the bytes the server's own code
// writes, and reads what it writes as the same messages.
//
// protocol/fixtures/vectors.json is kept by a test of the Rust crate
// (protocol/tests/vectors.rs). Every request in it is built here from its
// description and must encode to the same bytes; every response is
// decoded here from its bytes and must come out as described.

#include <chrono>
#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <vector>

#include "check.hpp"
#include "describe.hpp"
#include "hoie/database/client.hpp"
#include "hoie/database/codec.hpp"
#include "hoie/database/connection.hpp"

namespace db = hoie::database;
namespace codec = hoie::database::codec;
using tjson::Node;

namespace {

const std::vector<Node>& vectors() {
    return describe::fixtures()["vectors"].items();
}

template <class E>
void same_table(const std::vector<std::pair<E, std::string_view>>& ours, const Node& theirs) {
    std::map<std::string, long long> mine;
    for (const auto& [member, name] : ours) mine[std::string(name)] = static_cast<long long>(member);
    std::map<std::string, long long> server;
    for (const auto& [name, number] : theirs.members()) server[name] = number.integer();
    CHECK_EQ(mine.size(), server.size());
    for (const auto& [name, number] : server) {
        check::part(name, [&, &name = name, &number = number] {
            CHECK(mine.count(name) == 1);
            CHECK_EQ(mine[name], number);
        });
    }
}

}  // namespace

TEST(every_name_has_the_servers_number) {
    const Node& tables = describe::fixtures()["tables"];
    same_table(db::FUNCTIONS, tables["functions"]);
    same_table(db::COMPARISONS, tables["comparisons"]);
    same_table(db::ARITHMETIC, tables["arithmetic"]);
    same_table(db::AGGREGATES, tables["aggregates"]);
    same_table(db::SUBQUERIES, tables["subqueries"]);
    const auto& codes = tables["error_codes"].members();
    CHECK_EQ(codes.size(), std::size_t{24});
    for (const auto& [name, number] : codes) {
        check::part(name, [&, &name = name, &number = number] {
            db::ErrorCode code = db::error_code_from_wire(static_cast<std::uint8_t>(number.integer()));
            CHECK_EQ(static_cast<long long>(code), number.integer());
            CHECK_EQ(std::string(db::name(code)), name);
        });
    }
}

TEST(the_limits_are_the_servers) {
    const Node& f = describe::fixtures();
    CHECK_EQ(static_cast<long long>(codec::PROTOCOL_VERSION), f["protocol_version"].integer());
    CHECK_EQ(static_cast<long long>(codec::MAX_FRAME), f["max_frame"].integer());
    CHECK_EQ(static_cast<long long>(codec::MAX_DEPTH), f["max_nesting"].integer());
    CHECK_EQ(static_cast<long long>(db::Json::MAX_DEPTH), f["max_json_nesting"].integer());
    CHECK_EQ(static_cast<long long>(db::Decimal::MAX_SCALE), f["max_decimal_scale"].integer());
}

TEST(every_request_encodes_to_the_servers_bytes) {
    int seen = 0;
    for (const Node& v : vectors()) {
        if (v["kind"].text() != "request") continue;
        check::part(v["name"].text(), [&] {
            codec::Request request = describe::request_from(v["message"]);
            db::Bytes encoded = codec::encode_request(request, v["timeout_ms"].unsigned_integer());
            CHECK_EQ(tjson::hex(encoded), v["hex"].text());
        });
        ++seen;
    }
    CHECK(seen > 50);
}

// The statements and definitions inside requests, read back with this
// client's own decoders (which the server's answers to `describe` need)
// and written again.
TEST(what_is_encoded_decodes_to_the_same) {
    int seen = 0;
    for (const Node& v : vectors()) {
        if (v["kind"].text() != "request") continue;
        db::Bytes frame = tjson::unhex(v["hex"].text());
        codec::Reader r(frame);
        r.varint();
        std::uint8_t tag = r.u8();
        if (tag < 9 || tag > 12) continue;
        ++seen;
        check::part(v["name"].text(), [&] {
            std::size_t start = r.position();
            codec::Writer w;
            if (tag == 9) {
                db::ast::QuerySpec q = codec::get_query(r);
                r.finish();
                codec::put_query(w, q);
                CHECK_EQ(describe::query_to(q), v["message"]["query"]);
            } else if (tag == 10) {
                db::ast::InsertSpec i = codec::get_insert(r);
                r.finish();
                codec::put_insert(w, i);
            } else if (tag == 11) {
                db::ast::UpdateSpec u = codec::get_update(r);
                r.finish();
                codec::put_update(w, u);
            } else {
                db::ast::DeleteSpec d = codec::get_delete(r);
                r.finish();
                codec::put_delete(w, d);
            }
            CHECK_EQ(tjson::hex(w.buf), tjson::hex(frame.data() + start, frame.size() - start));
        });
    }
    CHECK(seen > 20);
}

namespace {
std::map<long long, std::string> error_names() {
    std::map<long long, std::string> names;
    for (const auto& [name, number] : describe::fixtures()["tables"]["error_codes"].members()) names[number.integer()] = name;
    return names;
}
}  // namespace

TEST(every_response_decodes_to_what_it_describes) {
    auto names = error_names();
    int seen = 0;
    for (const Node& v : vectors()) {
        if (v["kind"].text() != "response") continue;
        check::part(v["name"].text(), [&] {
            codec::Response response = codec::decode_response(tjson::unhex(v["hex"].text()));
            CHECK_EQ(describe::response_to(response, names), v["message"]);
        });
        ++seen;
    }
    CHECK(seen > 30);
}

TEST(tables_survive_a_round_trip) {
    int seen = 0;
    for (const Node& v : vectors()) {
        if (v["name"].text() != "response.tables") continue;
        ++seen;
        db::Bytes frame = tjson::unhex(v["hex"].text());
        codec::Response response = codec::decode_response(frame);
        const auto* tables = std::get_if<codec::response::Tables>(&response);
        CHECK(tables != nullptr);
        codec::Writer w;
        w.u8(4);
        w.varint(tables->tables.size());
        for (const db::ast::TableSpec& t : tables->tables) codec::put_table(w, t);
        CHECK_EQ(tjson::hex(w.buf), v["hex"].text());
        // The tables the description builds are the tables decoded: they
        // write the same bytes.
        const auto& described = v["message"]["tables"].items();
        CHECK_EQ(described.size(), tables->tables.size());
        for (std::size_t i = 0; i < described.size(); ++i) {
            codec::Writer ours, theirs;
            codec::put_table(ours, describe::table_from(described[i]));
            codec::put_table(theirs, tables->tables[i]);
            CHECK_EQ(tjson::hex(ours.buf), tjson::hex(theirs.buf));
        }
    }
    CHECK_EQ(seen, 1);
}

// A column's last byte is a byte of flags: bit 0 numbers rows, bit 1 says
// a `keep_start` follows. Any other bit, and a `keep_start` of nothing or
// past 32 bits, is refused, as the server's own decoder refuses them.
TEST(a_column_with_a_setting_this_version_does_not_know_is_refused) {
    auto column = [](std::uint8_t flags, std::optional<std::uint64_t> keep_start) {
        codec::Writer w;
        w.text("c");
        codec::put_type(w, db::Type::Text);
        w.flag(false);
        w.u8(0);
        w.u8(flags);
        if (keep_start) w.varint(*keep_start);
        codec::Reader r(w.buf);
        db::ast::ColumnSpec c = codec::get_column(r);
        r.finish();
        return c;
    };
    CHECK(column(1, std::nullopt).auto_increment);
    CHECK_EQ(column(3, 64).keep_start, std::uint32_t{64});
    CHECK_EQ(column(2, 0xFFFFFFFFu).keep_start, std::uint32_t{0xFFFFFFFFu});
    CHECK_THROWS(db::ProtocolError, column(4, std::nullopt));
    CHECK_THROWS(db::ProtocolError, column(2, 0));
    CHECK_THROWS(db::ProtocolError, column(2, std::uint64_t{1} << 32));
}

TEST(a_damaged_frame_is_an_error_never_a_crash) {
    std::vector<db::Bytes> frames;
    for (const Node& v : vectors()) {
        if (v["kind"].text() != "response") continue;
        db::Bytes frame = tjson::unhex(v["hex"].text());
        check::part(v["name"].text(), [&] {
            for (std::size_t cut = 0; cut < frame.size(); ++cut) {
                CHECK_THROWS(db::ProtocolError, codec::decode_response(frame.data(), cut));
            }
            db::Bytes longer = frame;
            longer.push_back(0);
            CHECK_THROWS(db::ProtocolError, codec::decode_response(longer));
        });
        if (v["hex"].text().size() > 40) frames.push_back(frame);
    }
    CHECK(!frames.empty());
    std::uint64_t state = 0x123456789ABCDEF0u;
    for (std::size_t i = 0; i < 5000; ++i) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        db::Bytes bad = frames[i % frames.size()];
        bad[state % bad.size()] ^= static_cast<std::uint8_t>(((state >> 32) & 0xFF) | 1);
        try {
            codec::decode_response(bad);
        } catch (const db::ProtocolError&) {
        }
    }
}

namespace {

/// A connection that answers every frame with a frame of no bytes.
class EmptyFrames : public db::Transport {
public:
    db::Bytes call(const db::Bytes&, std::optional<std::chrono::milliseconds>) override { return db::Bytes(4, 0); }
    void close() noexcept override {}
};

}  // namespace

TEST(an_empty_frame_is_an_error_never_a_crash) {
    const db::Connector connector = [] { return std::make_unique<EmptyFrames>(); };
    db::DbError e = CHECK_THROWS(db::DbError, db::Conn(db::Config("", 0, "shop"), nullptr, &connector));
    CHECK_EQ(e.code(), db::ErrorCode::Connection);
}

namespace {

/// The frame of the response of the golden vectors named `name`, its length first.
db::Bytes answer(const std::string& name) {
    for (const Node& v : vectors()) {
        if (v["name"].text() != name) continue;
        db::Bytes payload = tjson::unhex(v["hex"].text());
        db::Bytes frame;
        for (int i = 0; i < 4; ++i) frame.push_back(static_cast<std::uint8_t>(payload.size() >> (8 * i)));
        frame.insert(frame.end(), payload.begin(), payload.end());
        return frame;
    }
    throw std::runtime_error("no vector " + name);
}

constexpr int hello_tag = 1;
constexpr int rollback_tag = 5;
/// What `asked` holds for a serial transaction begun.
constexpr int serial_begun = -1;

/// A connection that begins serial transactions and answers a rollback
/// with the response named `rollback`; the tags of the requests it is
/// sent, and `serial_begun` for each serial transaction, go to `asked`.
class Serial : public db::Transport {
public:
    Serial(std::string rollback, std::shared_ptr<std::vector<int>> asked) : rollback_(std::move(rollback)), asked_(std::move(asked)) {}

    db::Bytes call(const db::Bytes& written, std::optional<std::chrono::milliseconds>) override {
        // The tag is after the frame's length and its timeout_ms.
        std::size_t at = 4;
        while (written.at(at) & 0x80) ++at;
        int tag = written.at(at + 1);
        asked_->push_back(tag);
        if (tag == hello_tag) return answer("response.hello");
        return answer(tag == rollback_tag ? rollback_ : "response.ok");
    }

    std::optional<db::Bytes> begin_serial(std::chrono::milliseconds, std::optional<std::chrono::milliseconds>) override {
        asked_->push_back(serial_begun);
        return answer("response.ok");
    }

    void close() noexcept override {}

private:
    std::string rollback_;
    std::shared_ptr<std::vector<int>> asked_;
};

struct InsufficientFunds : std::runtime_error {
    InsufficientFunds() : std::runtime_error("insufficient funds") {}
};

db::Client serial_client(const std::string& rollback, const std::shared_ptr<std::vector<int>>& asked) {
    db::Config config("", 0, "shop");
    config.pool_size = 1;
    return db::Client::connect(config, [rollback, asked] { return std::make_unique<Serial>(rollback, asked); });
}

}  // namespace

// The rollback after work that throws waits for what the work read to
// reach the disk: if that fails, the caller is told so, and not what the
// work made of commits that may never have been.
TEST(serial_throws_the_rollbacks_error_not_works_when_the_rollback_after_work_fails) {
    auto asked = std::make_shared<std::vector<int>>();
    db::Client client = serial_client("response.error.Io", asked);
    db::DbError e = CHECK_THROWS(db::DbError, client.serial([](db::Transaction&) -> int { throw InsufficientFunds(); }));
    CHECK_EQ(e.code(), db::ErrorCode::Io);
    CHECK(asked->size() >= 2);
    CHECK_EQ((*asked)[asked->size() - 2], serial_begun);
    CHECK_EQ((*asked)[asked->size() - 1], rollback_tag);
}

TEST(serial_throws_works_error_when_the_rollback_after_it_is_answered) {
    auto asked = std::make_shared<std::vector<int>>();
    db::Client client = serial_client("response.ok", asked);
    CHECK_THROWS(InsufficientFunds, client.serial([](db::Transaction&) { throw InsufficientFunds(); }));
    CHECK(asked->size() >= 2);
    CHECK_EQ((*asked)[asked->size() - 2], serial_begun);
    CHECK_EQ((*asked)[asked->size() - 1], rollback_tag);
}

CHECK_MAIN
