// A transaction of a sharded database, on its shards, against a transport
// that plays the database and its shards.

#include <cstdint>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <regex>
#include <set>
#include <stdexcept>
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

namespace {

/// The time a played shard begins a transaction at when it is given none.
constexpr std::int64_t BEGUN_AT = 1'700'000'000'000'000;
const std::string AT = "at " + std::to_string(BEGUN_AT);
const std::string MAP = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n";

TableDef orders() {
    return TableDef("orders").column(ColumnDef("customer", Type::Int)).column(ColumnDef("n", Type::Int)).column(ColumnDef("item", Type::Int)).primary_key({"customer", "n"});
}

TableDef items() {
    return TableDef("items").column(ColumnDef("id", Type::Int)).column(ColumnDef("price", Type::Int)).primary_key({"id"});
}

Bytes framed(const codec::Writer& w) {
    Bytes out;
    const std::size_t len = w.buf.size();
    for (int i = 0; i < 4; ++i) out.push_back(static_cast<std::uint8_t>((len >> (8 * i)) & 0xFF));
    out.insert(out.end(), w.buf.begin(), w.buf.end());
    return out;
}

using Log = std::vector<std::string>;

/// The servers of the sharded database `shop`: each request after the
/// greeting is noted as "<database> <request>", with what a transaction's
/// requests carry: "shard begin at <time>", "shard commit <shard>:<first
/// byte of the ticket>,...", the kind of a begin and a savepoint's name. A
/// request named in `errors` as "<database> <request>" is answered with
/// that error.
struct Played {
    std::mutex mutex;
    Log log;
    std::map<std::string, ErrorCode> errors;
    /// The requests whose connection is lost in place of an answer, as a
    /// server that lets the database go closes it: once each.
    std::set<std::string> closing;

    Log noted() {
        std::lock_guard<std::mutex> hold(mutex);
        Log out;
        out.swap(log);
        return out;
    }

    void fail(const std::string& request, ErrorCode code) {
        std::lock_guard<std::mutex> hold(mutex);
        errors[request] = code;
    }

    void clear() {
        std::lock_guard<std::mutex> hold(mutex);
        errors.clear();
    }

    Bytes reply(std::string& database, const Bytes& written) {
        codec::Reader r(written.data() + 4, written.size() - 4);
        r.varint();  // timeout_ms
        const std::uint8_t tag = r.u8();
        codec::Writer w;
        if (tag == 1) {
            r.u32();
            database = r.text();
            w.u8(2);
            w.u32(codec::PROTOCOL_VERSION);
            w.text(database.find("--") == std::string::npos ? "played (sharded)" : "played");
            return framed(w);
        }
        if (tag == 2) {
            w.u8(1);
            return framed(w);
        }
        static const std::map<std::uint8_t, std::string> asked_by_tag = {
            {3, "begin"}, {4, "commit"}, {5, "rollback"}, {6, "savepoint"}, {7, "rollback_to"}, {8, "release"},
            {9, "query"}, {10, "insert"}, {11, "update"}, {12, "delete"}, {14, "describe"}, {20, "begin_with"}};
        static const std::map<std::uint8_t, std::string> shard_asked = {
            {1, "shard map"}, {6, "shard begin"}, {7, "shard seal"}, {8, "shard commit"}, {13, "shard begin_with"}};
        const std::string asked = tag == 23 ? shard_asked.at(r.u8()) : asked_by_tag.at(tag);
        std::string noted = database + " " + asked;
        // Begun with a statement: the statement, as it would be alone.
        std::string within;
        if (asked == "shard begin" || asked == "shard begin_with") {
            if (r.flag()) noted += " at " + std::to_string(r.zigzag());
        } else if (asked == "shard commit") {
            noted += " ";
            for (std::size_t n = r.count(), i = 0; i < n; ++i) {
                if (i > 0) noted += ",";
                const std::uint64_t shard = r.varint();
                noted += std::to_string(shard) + ":" + std::to_string(r.blob().at(0));
            }
        } else if (asked == "begin" || asked == "begin_with") {
            static const char* const kinds[] = {"read", "exclusive", "optimistic"};
            noted += std::string(" ") + kinds[r.u8()];
            if (asked == "begin_with") r.varint();
        } else if (asked == "savepoint" || asked == "rollback_to" || asked == "release") {
            noted += " " + r.text();
        }
        if (asked == "begin_with" || (asked == "shard begin_with" && r.flag())) {
            within = asked_by_tag.at(r.u8());
            noted += " " + within;
        }
        std::optional<ErrorCode> error;
        {
            std::lock_guard<std::mutex> hold(mutex);
            log.push_back(noted);
            if (closing.erase(database + " " + asked) > 0) throw std::runtime_error("the connection closed");
            auto at = errors.find(database + " " + asked);
            if (at == errors.end() && !within.empty()) at = errors.find(database + " " + within);
            if (at != errors.end()) error = at->second;
        }
        const auto rows = [](codec::Writer& w) {
            w.u8(3);
            w.flag(false);
            w.texts({"item"});
            w.varint(1);
            w.flag(false);
            w.varint(1);
            codec::put_value(w, Value(1));
        };
        if (error) {
            w.u8(10);
            w.u8(static_cast<std::uint8_t>(*error));
            w.text("refused by " + database);
            w.opt_text(std::nullopt);
            w.opt_text(std::nullopt);
        } else if (asked == "shard map") {
            w.u8(8);
            w.text(MAP);
        } else if (asked == "describe") {
            w.u8(4);
            w.varint(2);
            codec::put_table(w, orders().spec());
            codec::put_table(w, items().spec());
        } else if (asked == "shard begin") {
            w.u8(6);
            w.zigzag(BEGUN_AT);
        } else if (asked == "shard seal") {
            w.u8(9);
            w.blob(Bytes(16, static_cast<std::uint8_t>(database.back() - '0')));
        } else if (asked == "shard begin_with") {
            // The time and the shard's ticket, then the statement's answer.
            w.u8(6);
            w.zigzag(BEGUN_AT);
            codec::Writer ticket;
            ticket.u8(9);
            ticket.blob(Bytes(16, static_cast<std::uint8_t>(database.back() - '0')));
            Bytes all = framed(w);
            const Bytes second = framed(ticket);
            all.insert(all.end(), second.begin(), second.end());
            if (!within.empty()) {
                codec::Writer answer;
                rows(answer);
                const Bytes third = framed(answer);
                all.insert(all.end(), third.begin(), third.end());
            }
            return all;
        } else if (asked == "query" || asked == "insert" || asked == "update" || asked == "delete" || asked == "begin_with") {
            rows(w);
        } else {
            w.u8(1);
        }
        return framed(w);
    }

    Client client(std::size_t optimistic_runs = 2) {
        struct Link : Transport {
            Played* played;
            std::string database;
            explicit Link(Played* p) : played(p) {}
            Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds>) override { return played->reply(database, written); }
            void close() noexcept override {}
        };
        Config config("", 0, "shop", "pw");
        config.optimistic_runs = optimistic_runs;
        return Client::lazy(config, [this] { return std::make_unique<Link>(this); });
    }
};

/// Customer 1's orders are in shard 2 of the four, and customer 2's in shard 1.
Query of(std::int64_t customer) {
    return Query::table("orders").key({customer, 1});
}

Log tail(const Log& log, std::size_t from) {
    return Log(log.begin() + static_cast<std::ptrdiff_t>(from), log.end());
}

template <class Work>
void refused(ErrorCode code, Work&& work, std::string_view says = "") {
    try {
        work();
    } catch (const DbError& e) {
        CHECK(e.code() == code);
        CHECK(std::string_view(e.what()).find(says) != std::string_view::npos);
        return;
    }
    CHECK(!"refused");
}

}  // namespace

TEST(a_transaction_begins_on_each_shard_it_comes_to_and_commits_on_one_there_and_on_several_through_the_database) {
    Played s;
    Client db = s.client();
    db.ping();
    // Begun, it has been sent nowhere.
    Transaction tx = db.begin_optimistic();
    CHECK(s.noted() == Log({"shop shard map", "shop describe"}));
    // Its first statement begins it on its shard, in the same round trip,
    // with no time: the one that shard answers is the transaction's clock.
    // Each further shard is begun at that time, and given the savepoints
    // that stand, oldest first, before anything else: then it is begun on
    // its own.
    tx.query(of(1));
    tx.savepoint("a");
    tx.savepoint("b");
    tx.release("b");
    tx.savepoint("c");
    tx.update(Update::table("orders").key({2, 1}).set("item", 4));
    // What any shard answers goes to one it is on already.
    tx.query(Query::table("items").key({3}));
    tx.rollback_to("a");
    tx.insert(Insert::into("orders").set("customer", 1).set("n", 2).set("item", 5));
    CHECK(tx.spans_shards());
    // Each seals its part, and the database commits the parts by their tickets.
    tx.commit();
    CHECK(s.noted() == Log({"shop--2 shard begin_with query", "shop--2 savepoint a", "shop--2 savepoint b", "shop--2 release b",
                            "shop--2 savepoint c", "shop--1 shard begin_with " + AT, "shop--1 savepoint a", "shop--1 savepoint c", "shop--1 update",
                            "shop--2 query", "shop--2 rollback_to a", "shop--1 rollback_to a", "shop--2 insert", "shop--2 shard seal",
                            "shop--1 shard seal", "shop shard commit 2:2,1:1"}));
    // On one shard it is that shard's transaction, and commits there.
    db.transaction([](Transaction& t) { t.query(of(1)); });
    CHECK(s.noted() == Log({"shop--2 shard begin_with query", "shop--2 commit"}));
    // A transaction that sent nothing has nothing to end.
    db.begin_optimistic().commit();
    CHECK(s.noted().empty());
    // Rolled back, on each shard; a later shard is begun with its first
    // statement at the first shard's time.
    Transaction rolled = db.begin_optimistic();
    rolled.query(of(1));
    rolled.query(of(2));
    rolled.rollback();
    CHECK(s.noted() == Log({"shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query", "shop--2 rollback", "shop--1 rollback"}));
    refused(ErrorCode::TransactionAborted, [&] { rolled.query(of(1)); });
    // A reading transaction is begun with Begin on each shard, and committed on each.
    Transaction reading = db.begin_read();
    reading.query(of(1));
    reading.query(of(2));
    reading.commit();
    CHECK(s.noted() == Log({"shop--2 begin read", "shop--2 query", "shop--1 begin read", "shop--1 query", "shop--2 commit", "shop--1 commit"}));

    // The database's answer to the commit is the transaction's.
    s.fail("shop shard commit", ErrorCode::Conflict);
    Transaction conflicting = db.begin_optimistic();
    conflicting.query(of(1));
    conflicting.query(of(2));
    refused(ErrorCode::Conflict, [&] { conflicting.commit(); });
    CHECK(conflicting.conflicted());
    s.clear();
    CHECK(tail(s.noted(), 2) == Log({"shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1"}));
    // A shard that cannot seal its part: the seals and the commit go at once,
    // the one that could not seal is rolled back, and the seal's error is the
    // transaction's, whatever the database answered.
    const detail::ShardMap map = detail::ShardMap::parse(MAP, {orders().spec(), items().spec()});
    std::int64_t third = 3;
    while (map.shard_of({Value(third)}) == 1u || map.shard_of({Value(third)}) == 2u) ++third;
    s.fail("shop--1 shard seal", ErrorCode::TransactionAborted);
    Transaction sealing = db.begin_optimistic();
    sealing.query(of(1));
    sealing.query(of(2));
    sealing.query(of(third));
    refused(ErrorCode::TransactionAborted, [&] { sealing.commit(); });
    s.clear();
    const std::string last = std::to_string(*map.shard_of({Value(third)}));
    CHECK(tail(s.noted(), 3) ==
          Log({"shop--2 shard seal", "shop--1 shard seal", "shop--" + last + " shard seal", "shop shard commit 2:2,1:1," + last + ":" + last, "shop--1 rollback"}));
}

TEST(a_transaction_refuses_what_it_cannot_run_on_its_shards_and_after_a_failed_statement_only_ends) {
    Played s;
    Client db = s.client();
    db.ping();
    // The only writer of one shard is not the only writer of two: the
    // second is refused before it is sent anything, and the transaction can
    // then only end, with nothing of it taking effect.
    Transaction alone = db.begin();
    alone.query(of(1));
    refused(ErrorCode::SeveralShards, [&] { alone.query(of(2)); }, "one shard");
    refused(ErrorCode::TransactionAborted, [&] { alone.query(of(1)); });
    refused(ErrorCode::TransactionAborted, [&] { alone.commit(); });
    CHECK(s.noted() == Log({"shop shard map", "shop describe", "shop--2 begin_with exclusive query", "shop--2 rollback"}));

    // A statement that names no one shard is refused before any shard
    // hears of it, and the transaction can then only be rolled back, or
    // back to a savepoint made before.
    Transaction tx = db.begin_optimistic();
    tx.query(of(1));
    tx.savepoint("s");
    refused(ErrorCode::InvalidRequest, [&] { tx.query(Query::table("orders").planned()); }, "names the shard key");
    refused(ErrorCode::TransactionAborted, [&] { tx.query(of(1)); });
    refused(ErrorCode::TransactionAborted, [&] { tx.savepoint("t"); });
    tx.rollback_to("s");
    tx.query(of(2));
    refused(ErrorCode::InvalidRequest, [&] { tx.create_table(TableDef("t").column(ColumnDef("id", Type::Int)).primary_key({"id"})); }, "outside a transaction");
    refused(ErrorCode::TransactionAborted, [&] { tx.commit(); });
    CHECK(s.noted() == Log({"shop--2 shard begin_with query", "shop--2 savepoint s", "shop--2 rollback_to s", "shop--1 shard begin_with " + AT,
                            "shop--1 savepoint s", "shop--1 query", "shop--2 rollback", "shop--1 rollback"}));
    // A statement a shard refuses does the same; in a transaction that only
    // reads, it leaves it reading.
    s.fail("shop--2 update", ErrorCode::UniqueViolation);
    Transaction writing = db.begin_optimistic();
    refused(ErrorCode::UniqueViolation, [&] { writing.update(Update::table("orders").key({1, 1}).set("item", 1)); });
    refused(ErrorCode::TransactionAborted, [&] { writing.commit(); });
    Transaction reading = db.begin_read();
    refused(ErrorCode::UniqueViolation, [&] { reading.update(Update::table("orders").key({1, 1}).set("item", 1)); });
    reading.query(of(1));
    reading.commit();
    s.clear();
    CHECK(s.noted() == Log({"shop--2 shard begin_with update", "shop--2 rollback", "shop--2 begin read", "shop--2 update", "shop--2 query", "shop--2 commit"}));

    // A shard whose connection kept in the pool was closed by its server
    // (it was let go there, as a move does): the transaction is begun there
    // again on a new connection, and goes on.
    Transaction before = db.begin_optimistic();
    before.query(of(2));
    before.rollback();
    s.noted();
    {
        std::lock_guard<std::mutex> hold(s.mutex);
        s.closing.insert("shop--1 shard begin_with");
    }
    Transaction again = db.begin_optimistic();
    again.query(of(2));
    again.commit();
    CHECK(s.noted() == Log({"shop--1 shard begin_with query", "shop--1 shard begin_with query", "shop--1 commit"}));
    // So does one begun on its own, where a savepoint stands.
    {
        std::lock_guard<std::mutex> hold(s.mutex);
        s.closing.insert("shop--1 shard begin_with");
    }
    Transaction saved = db.begin_optimistic();
    saved.savepoint("s");
    saved.query(of(2));
    saved.commit();
    CHECK(s.noted() == Log({"shop--1 shard begin_with", "shop--1 shard begin_with", "shop--1 savepoint s", "shop--1 query", "shop--1 commit"}));

    // A shard that says the map is old: the map is read again, and the
    // transaction conflicts, to be run again by the map as it is now.
    s.fail("shop--1 query", ErrorCode::WrongShard);
    Transaction moved = db.begin_optimistic();
    moved.query(of(1));
    refused(ErrorCode::Conflict, [&] { moved.query(of(2)); });
    CHECK(moved.conflicted());
    moved.rollback();
    s.clear();
    CHECK(s.noted() == Log({"shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query", "shop shard map", "shop describe",
                            "shop--2 rollback", "shop--1 rollback"}));
}

TEST(transaction_runs_one_across_shards_again_while_it_conflicts_up_to_24_runs_and_one_refused_a_second_shard_beside_the_others) {
    Played s;
    s.fail("shop shard commit", ErrorCode::Conflict);
    int runs = 0;
    const auto across = [&](Transaction& tx) {
        ++runs;
        tx.query(of(1));
        tx.query(of(2));
    };
    const auto count = [](const Log& log, const std::string& pattern) {
        const std::regex matching(pattern);
        std::size_t n = 0;
        for (const std::string& line : log) n += std::regex_search(line, matching) ? 1 : 0;
        return n;
    };
    {
        Client db = s.client();
        // Every run conflicts at its commit. One that came to two shards is
        // never run as the only writer: 24 runs, each beside the others.
        refused(ErrorCode::Conflict, [&] { db.transaction(across); });
        const Log log = s.noted();
        CHECK_EQ(runs, 24);
        CHECK_EQ(count(log, " exclusive"), std::size_t{0});
        CHECK_EQ(count(log, "^shop shard commit 2:2,1:1$"), std::size_t{24});
        // One that conflicts and stays on one shard goes on to the write lock.
        s.fail("shop--2 commit", ErrorCode::Conflict);
        runs = 0;
        db.transaction([&](Transaction& tx) {
            if (++runs == 3) s.clear();
            tx.query(of(1));
        });
        CHECK_EQ(runs, 3);
        CHECK_EQ(count(s.noted(), " exclusive"), std::size_t{1});
    }
    // Begun as the only writer, it is refused the second shard and run
    // beside the others: then committed once the commits stop conflicting.
    s.fail("shop shard commit", ErrorCode::Conflict);
    Client writer = s.client(0);
    runs = 0;
    writer.transaction([&](Transaction& tx) {
        if (runs == 2) s.clear();
        across(tx);
    });
    CHECK_EQ(runs, 3);
    Log ends;
    for (const std::string& line : s.noted()) {
        if (std::regex_search(line, std::regex("begin|commit|rollback|seal"))) ends.push_back(line);
    }
    CHECK(ends == Log({"shop--2 begin_with exclusive query", "shop--2 rollback", "shop--2 shard begin_with query", "shop--1 shard begin_with " + AT + " query",
                       "shop--2 shard seal", "shop--1 shard seal", "shop shard commit 2:2,1:1", "shop--2 shard begin_with query",
                       "shop--1 shard begin_with " + AT + " query", "shop--2 shard seal",
                       "shop--1 shard seal", "shop shard commit 2:2,1:1"}));
}

CHECK_MAIN
