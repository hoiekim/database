// What a connection sends, seen from the other end: a server played by the
// test, over a Unix domain socket, that answers as it is told and notes
// each request. For what a real server cannot show, as when a connection
// sends a prepared statement's text and when only its number, or a
// transaction's `Begin` that never went. The same server played as a
// `Transport`, as the database held in a process is, shows what is sent
// there.

#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#include "check.hpp"
#include "hoie/database/client.hpp"
#include "hoie/database/codec.hpp"
#include "hoie/database/connection.hpp"

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

using namespace hoie::database;
namespace rq = hoie::database::codec::request;

namespace {

/// One request as the server saw it: its tag, and, for a prepared
/// statement, alone or inside a `BeginWith`, an `Explain` or a batch of
/// one, its number and whether its statement came with it; for a
/// `BeginWith`, the kind of transaction it begins.
struct Seen {
    std::uint64_t tag = 0;
    std::optional<std::uint64_t> id;
    bool with_statement = false;
    std::optional<std::uint64_t> begins;
};

Seen parse(const Bytes& written) {
    codec::Reader r(written.data() + 4, written.size() - 4);
    r.varint();  // timeout_ms
    Seen seen;
    seen.tag = r.u8();
    std::uint64_t tag = seen.tag;
    if (tag == 20) {
        seen.begins = r.u8();
        r.varint();
        tag = r.u8();
    } else if (tag == 22) {
        tag = r.u8();
    } else if (tag == 21) {
        if (r.varint() != 1) check::fail("a batch of more than one statement");
        tag = r.u8();
    }
    if (tag == 19) {
        seen.id = r.varint();
        seen.with_statement = r.flag();
    }
    return seen;
}

Bytes framed(const codec::Writer& w) {
    Bytes out;
    const std::size_t len = w.buf.size();
    for (int i = 0; i < 4; ++i) out.push_back(static_cast<std::uint8_t>((len >> (8 * i)) & 0xFF));
    out.insert(out.end(), w.buf.begin(), w.buf.end());
    return out;
}

Bytes hello() {
    codec::Writer w;
    w.u8(2);
    w.u32(codec::PROTOCOL_VERSION);
    w.text("played");
    return framed(w);
}

Bytes ok() {
    codec::Writer w;
    w.u8(1);
    return framed(w);
}

/// Rows of no columns, as many frames as `statements`.
Bytes rows(std::size_t statements = 1) {
    Bytes out;
    for (std::size_t i = 0; i < statements; ++i) {
        codec::Writer w;
        w.u8(3);
        w.flag(false);
        w.texts({});
        w.varint(0);
        w.flag(false);
        w.varint(0);
        Bytes frame = framed(w);
        out.insert(out.end(), frame.begin(), frame.end());
    }
    return out;
}

/// What `Explain` answers.
Bytes explained() {
    codec::Writer w;
    w.u8(3);
    w.flag(false);
    w.texts({"index_entries", "rows_read", "rows_returned", "micros", "way"});
    w.varint(1);
    w.flag(false);
    w.varint(1);
    for (int i = 0; i < 4; ++i) codec::put_value(w, Value(0));
    codec::put_value(w, Value("\"t\" by the whole table"));
    return framed(w);
}

Bytes error(ErrorCode code) {
    codec::Writer w;
    w.u8(10);
    w.u8(static_cast<std::uint8_t>(code));
    w.text("as the test said");
    w.opt_text(std::nullopt);
    w.opt_text(std::nullopt);
    return framed(w);
}

/// The server: answers the greeting itself, and every other request as
/// `answer` says, or as a server that keeps every statement would where
/// `answer` gives nothing. It is reached over a Unix domain socket
/// (`config`), as a server is, or as a `Transport` (`connector`), as the
/// database held in a process is: there each request is one call.
struct Played {
    std::mutex mutex;
    std::vector<Seen> seen;
    std::function<std::optional<Bytes>(const Seen&)> answer = [](const Seen&) { return std::nullopt; };

    Played() = default;
    Played(const Played&) = delete;
    Played& operator=(const Played&) = delete;

    ~Played() {
        if (stop_[1] >= 0) {
            static_cast<void>(::write(stop_[1], "x", 1));
        }
        if (accepting_.joinable()) accepting_.join();
        for (std::thread& t : serving_) t.join();
        for (int fd : {listener_, stop_[0], stop_[1]}) {
            if (fd >= 0) ::close(fd);
        }
        if (!dir_.empty()) {
            ::unlink((dir_ + "/s").c_str());
            ::rmdir(dir_.c_str());
        }
    }

    /// What was seen after the greeting, and forgets it.
    std::vector<Seen> taken() {
        std::lock_guard<std::mutex> hold(mutex);
        std::vector<Seen> out;
        for (const Seen& s : seen) {
            if (s.tag != 1) out.push_back(s);
        }
        seen.clear();
        return out;
    }

    /// The answer to one request, each frame after its length.
    Bytes reply(const Bytes& written) {
        std::lock_guard<std::mutex> hold(mutex);
        Seen s = parse(written);
        seen.push_back(s);
        if (s.tag == 1) return hello();
        if (std::optional<Bytes> given = answer(s)) return *given;
        switch (s.tag) {
            case 3:
            case 4:
            case 5:
                return ok();
            case 22:
                return explained();
            default:
                return rows();
        }
    }

    /// A client's config of a pool of one connection to this server over
    /// its socket, which it starts listening on.
    Config config() {
        if (listener_ < 0) listen();
        Config c;
        c.socket = dir_ + "/s";
        c.database = "test";
        c.password = "password";
        c.pool_size = 1;
        return c;
    }

    /// This server as a `Transport`, for each connection a client makes.
    Connector connector() {
        struct Link : Transport {
            Played* played;
            explicit Link(Played* p) : played(p) {}
            Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds>) override { return played->reply(written); }
            void close() noexcept override {}
        };
        return [this] { return std::make_unique<Link>(this); };
    }

private:
    void listen() {
        char dir[] = "/tmp/played-XXXXXX";
        if (::mkdtemp(dir) == nullptr || ::pipe(stop_) != 0) check::fail("cannot make the played server's socket");
        dir_ = dir;
        sockaddr_un address{};
        address.sun_family = AF_UNIX;
        const std::string path = dir_ + "/s";
        std::memcpy(address.sun_path, path.c_str(), path.size() + 1);
        listener_ = ::socket(AF_UNIX, SOCK_STREAM, 0);
        if (listener_ < 0 || ::bind(listener_, reinterpret_cast<const sockaddr*>(&address), sizeof address) != 0 || ::listen(listener_, 8) != 0) {
            check::fail("cannot listen on the played server's socket");
        }
        accepting_ = std::thread([this] {
            for (;;) {
                pollfd fds[2] = {{listener_, POLLIN, 0}, {stop_[0], POLLIN, 0}};
                if (::poll(fds, 2, -1) < 0 || fds[1].revents != 0) return;
                const int fd = ::accept(listener_, nullptr, nullptr);
                if (fd >= 0) serving_.emplace_back([this, fd] { serve(fd); });
            }
        });
    }

    /// Answers one connection's requests until it ends, or the server
    /// stops.
    void serve(int fd) {
        const auto read_exactly = [&](std::uint8_t* into, std::size_t n) {
            while (n > 0) {
                pollfd fds[2] = {{fd, POLLIN, 0}, {stop_[0], POLLIN, 0}};
                if (::poll(fds, 2, -1) < 0 || fds[1].revents != 0) return false;
                const ssize_t got = ::recv(fd, into, n, 0);
                if (got <= 0) return false;
                into += got;
                n -= static_cast<std::size_t>(got);
            }
            return true;
        };
        for (;;) {
            Bytes written(4);
            if (!read_exactly(written.data(), 4)) break;
            std::size_t len = 0;
            for (int i = 0; i < 4; ++i) len |= std::size_t{written[static_cast<std::size_t>(i)]} << (8 * i);
            written.resize(4 + len);
            if (len > 0 && !read_exactly(written.data() + 4, len)) break;
            const Bytes out = reply(written);
            std::size_t sent = 0;
            while (sent < out.size()) {
                const ssize_t n = ::send(fd, out.data() + sent, out.size() - sent, MSG_NOSIGNAL);
                if (n <= 0) break;
                sent += static_cast<std::size_t>(n);
            }
            if (sent < out.size()) break;
        }
        ::close(fd);
    }

    std::string dir_;
    int listener_ = -1;
    int stop_[2] = {-1, -1};
    std::thread accepting_;
    std::vector<std::thread> serving_;
};

/// The tag of each request, and a `+` after one sent with its statement
/// or a `-` after one named by its number.
std::string shapes(const std::vector<Seen>& seen) {
    std::string out;
    for (const Seen& s : seen) {
        if (!out.empty()) out += ' ';
        out += std::to_string(s.tag);
        if (s.id) out += s.with_statement ? "+" : "-";
    }
    return out;
}

rq::Prepared prepared(std::uint64_t id) {
    return rq::Prepared{id, codec::boxed(rq::Query{Query::table("t").planned().spec()}), {}};
}

}  // namespace

TEST(a_prepared_statement_is_sent_once_and_named_by_its_number_after) {
    Played server;
    Client db(server.config());
    Prepared p(Query::table("t").key({param(0)}));
    db.execute(p, {1});
    db.execute(p, {2});
    CHECK_EQ(shapes(server.taken()), "19+ 19-");
    // Inside a batch, explained, and as a transaction's first statement.
    db.batch(Batch().add_prepared(p, {3}));
    db.explain_prepared(p, {4});
    db.exclusive([&](Transaction& tx) { tx.execute(p, {5}); });
    CHECK_EQ(shapes(server.taken()), "21- 22- 20- 4");
    // Another statement goes with its text, the first time.
    Prepared other(Query::table("t").planned());
    db.batch(Batch().add_prepared(other));
    db.execute(other);
    CHECK_EQ(shapes(server.taken()), "21+ 19-");
}

TEST(a_statement_the_server_let_go_of_is_sent_again_whole) {
    Played server;
    Client db(server.config());
    Prepared p(Query::table("t").planned());
    db.execute(p);
    bool forgot = true;
    server.answer = [&](const Seen& s) -> std::optional<Bytes> {
        if (s.id && !s.with_statement && forgot) {
            forgot = false;
            return error(ErrorCode::NotPrepared);
        }
        return std::nullopt;
    };
    db.execute(p);
    db.execute(p);
    CHECK_EQ(shapes(server.taken()), "19+ 19- 19+ 19-");
    // So is a transaction's first statement, in its `BeginWith`, and a
    // batch's.
    forgot = true;
    db.read([&](Transaction& tx) { return tx.execute(p); });
    forgot = true;
    db.batch(Batch().add_prepared(p));
    db.explain_prepared(p);
    CHECK_EQ(shapes(server.taken()), "20- 20+ 5 21- 21+ 22-");
}

TEST(what_the_server_kept_is_what_it_was_sent) {
    Played played;
    Conn conn(played.config());
    // A statement that ran and failed was kept all the same.
    played.answer = [](const Seen&) -> std::optional<Bytes> { return error(ErrorCode::NotFound); };
    CHECK_THROWS(DbError, conn.call(prepared(1)));
    CHECK_THROWS(DbError, conn.call(prepared(1)));
    CHECK_EQ(shapes(played.taken()), "19+ 19-");
    // A request refused as it stood proves nothing: it goes whole again.
    for (ErrorCode code : {ErrorCode::InvalidRequest, ErrorCode::NotPrepared, ErrorCode::Unavailable}) {
        check::part(std::string(name(code)), [&] {
            const std::uint64_t id = 10 + static_cast<std::uint64_t>(code);
            played.answer = [&](const Seen&) -> std::optional<Bytes> { return error(code); };
            DbError e = CHECK_THROWS(DbError, conn.call(prepared(id)));
            CHECK_EQ(e.code(), code);
            played.answer = [](const Seen&) { return std::nullopt; };
            conn.call(prepared(id));
            conn.call(prepared(id));
            CHECK_EQ(shapes(played.taken()), "19+ 19+ 19-");
        });
    }
    // A statement named by its number alone that was never sent is the
    // server's to refuse; there is nothing to send again.
    played.answer = [](const Seen& s) -> std::optional<Bytes> {
        if (s.id && !s.with_statement) return error(ErrorCode::NotPrepared);
        return std::nullopt;
    };
    DbError unknown = CHECK_THROWS(DbError, conn.call(rq::Prepared{999, nullptr, {}}));
    CHECK_EQ(unknown.code(), ErrorCode::NotPrepared);
    CHECK_EQ(shapes(played.taken()), "19-");
}

TEST(a_connection_that_remembers_too_many_statements_forgets_them_all) {
    Played played;
    Conn conn(played.config());
    for (std::uint64_t id = 1; id <= 1024; ++id) conn.call(prepared(id));
    // Each was sent with its statement once, and is remembered.
    conn.call(prepared(1));
    conn.call(prepared(1024));
    std::vector<Seen> seen = played.taken();
    CHECK_EQ(seen.size(), std::size_t{1026});
    CHECK_EQ(shapes({seen[1023], seen[1024], seen[1025]}), "19+ 19- 19-");
    // One more, and those before it are sent again.
    conn.call(prepared(1025));
    conn.call(prepared(1025));
    conn.call(prepared(1));
    conn.call(prepared(1));
    CHECK_EQ(shapes(played.taken()), "19+ 19- 19+ 19-");
}

// The database held in the process keeps no prepared statements: each
// run hands it the statement whole, in one call, alone, in a batch, in a
// transaction's beginning and explained; and none is taken for kept.
TEST(the_database_held_in_the_process_is_handed_every_statement_whole) {
    Played played;
    Config c = played.config();
    c.socket.reset();
    Client db(c, played.connector());
    Prepared p(Query::table("t").key({param(0)}));
    for (int n = 0; n < 10; ++n) db.execute(p, {n});
    std::vector<Seen> seen = played.taken();
    CHECK_EQ(seen.size(), std::size_t{10});
    CHECK_EQ(shapes(seen), "19+ 19+ 19+ 19+ 19+ 19+ 19+ 19+ 19+ 19+");
    db.batch(Batch().add_prepared(p, {3}));
    db.explain_prepared(p, {4});
    db.exclusive([&](Transaction& tx) { tx.execute(p, {5}); });
    db.execute(p, {6});
    CHECK_EQ(shapes(played.taken()), "21+ 22+ 20+ 4 19+");
    // A connection of its own: what it sent ran, and is sent again whole.
    Connector connector = played.connector();
    Conn conn(c, nullptr, &connector);
    conn.call(prepared(1));
    conn.call(prepared(1));
    CHECK_EQ(shapes(played.taken()), "19+ 19+");
}

TEST(a_transaction_begins_with_its_first_statement_that_left) {
    Played server;
    Client db(server.config());
    // One that sends nothing ends sending nothing.
    db.exclusive([](Transaction&) {});
    CHECK_EQ(db.read([](Transaction&) { return 1; }), 1);
    db.transaction([](Transaction&) {});
    CHECK_EQ(shapes(server.taken()), "");
    // A statement that could not be sent did not begin it: the next one
    // does.
    db.exclusive([](Transaction& tx) {
        CHECK_THROWS(std::out_of_range, tx.query(Query::table("t").planned().offset(-1)));
        tx.query(Query::table("t").planned());
        tx.query(Query::table("t").planned());
    });
    CHECK_EQ(shapes(server.taken()), "20 9 4");
    // One the server refused did: what follows is in that transaction,
    // and its commit answers for it.
    server.answer = [](const Seen& s) -> std::optional<Bytes> {
        if (s.tag == 20) return error(ErrorCode::LockTimeout);
        if (s.tag == 4) return error(ErrorCode::LockTimeout);
        return std::nullopt;
    };
    DbError e = CHECK_THROWS(DbError, db.exclusive([](Transaction& tx) {
        CHECK_THROWS(DbError, tx.query(Query::table("t").planned()));
        tx.query(Query::table("t").planned());
    }));
    CHECK_EQ(e.code(), ErrorCode::LockTimeout);
    CHECK_EQ(shapes(server.taken()), "20 9 4");
    // An explicit `begin` begins there and then.
    server.answer = [](const Seen&) { return std::nullopt; };
    db.begin().commit();
    CHECK_EQ(shapes(server.taken()), "3 4");
}

namespace {

/// A server as it answers a transaction of two statements. Each run
/// beside the other writers conflicts at its commit until one as the only
/// writer has been begun, and `more` times after that. `sharded`, it
/// refuses the run as the only writer with `SeveralShards`, as a sharded
/// database refuses one that writes on two shards: at its second
/// statement, or `at_commit`. `runs` gets an `e` for each run begun as
/// the only writer and an `o` for each begun beside the others.
struct Conflicting {
    bool sharded = true;
    bool at_commit = false;
    int more = 0;
    std::string runs;

    std::optional<Bytes> answer(const Seen& s) {
        constexpr std::uint64_t exclusive = 1, commit = 4, rollback = 5;
        if (s.begins) {
            alone_ = *s.begins == exclusive;
            was_alone_ = was_alone_ || alone_;
            runs += alone_ ? 'e' : 'o';
            return std::nullopt;
        }
        if (s.tag == rollback) return std::nullopt;
        if (alone_) {
            if (sharded && at_commit == (s.tag == commit)) return error(ErrorCode::SeveralShards);
            return std::nullopt;
        }
        if (s.tag != commit) return std::nullopt;
        if (was_alone_) {
            if (more == 0) return std::nullopt;
            --more;
        }
        return error(ErrorCode::Conflict);
    }

    /// The runs of one `db.transaction` of two statements.
    std::string of(Client& db) {
        was_alone_ = false;
        runs.clear();
        db.transaction(two_statements);
        return runs;
    }

    static void two_statements(Transaction& tx) {
        tx.update(Update::table("t").key({1}).set("a", 0));
        tx.update(Update::table("t").key({2}).set("a", 0));
    }

private:
    bool alone_ = false;
    bool was_alone_ = false;
};

}  // namespace

// A transaction on several shards of a sharded database cannot be the
// only writer of them all. Refused as one, it is run beside the others
// again for as long as it conflicts, and has 24 runs in all.
TEST(a_transaction_refused_as_the_only_writer_of_several_shards_is_run_beside_the_others_again) {
    Played server;
    Conflicting script;
    server.answer = [&](const Seen& s) { return script.answer(s); };
    Config alone_at_once = server.config();
    alone_at_once.optimistic_runs = 0;
    // Each part begins with the script as it is made and nothing seen.
    const auto begin = [&] {
        script = Conflicting();
        server.taken();
    };
    check::part("refused at a statement", [&] {
        begin();
        Client db(alone_at_once);
        CHECK_EQ(script.of(db), "eo");
        CHECK_EQ(shapes(server.taken()), "20 11 5 20 11 4");
    });
    check::part("refused at the commit", [&] {
        begin();
        script.at_commit = true;
        Client db(alone_at_once);
        CHECK_EQ(script.of(db), "eo");
        CHECK_EQ(shapes(server.taken()), "20 11 4 20 11 4");
    });
    // It is the transaction that was refused, whatever the work makes of
    // the refusal: an exception of its own is no end to it.
    check::part("refused at a statement, which the work answers with an exception of its own", [&] {
        begin();
        Client db(alone_at_once);
        db.transaction([](Transaction& tx) {
            try {
                Conflicting::two_statements(tx);
            } catch (const DbError& e) {
                throw std::runtime_error(std::string("the work could not write: ") + e.what());
            }
        });
        CHECK_EQ(script.runs, "eo");
        CHECK_EQ(shapes(server.taken()), "20 11 5 20 11 4");
    });
    // The run that was refused, and those after it, are neither conflicts
    // nor commits to the client's count of them: each first run that
    // conflicts counts two, as ever, and from eight on the client is
    // contended, and makes no second run before the one as the only writer.
    check::part("after its runs beside the others", [&] {
        begin();
        Client db(server.config());
        for (int n = 0; n < 3; ++n) CHECK_EQ(script.of(db), "ooeo");
        CHECK_EQ(script.of(db), "oeo");
    });
    const std::string all = "ooe" + std::string(21, 'o');
    check::part("committing in its 24th run", [&] {
        begin();
        script.more = 20;
        Client db(server.config());
        CHECK_EQ(script.of(db), all);
    });
    check::part("conflicting in its 24th run", [&] {
        begin();
        script.more = 21;
        Client db(server.config());
        DbError last = CHECK_THROWS(DbError, script.of(db));
        CHECK_EQ(last.code(), ErrorCode::Conflict);
        CHECK_EQ(script.runs, all);
    });
    // A database that is not sharded refuses no run as the only writer,
    // and its transactions have the runs they are set to, however many.
    check::part("on one database", [&] {
        begin();
        script.sharded = false;
        Config many = server.config();
        many.optimistic_runs = 30;
        Client db(many);
        CHECK_EQ(script.of(db), std::string(30, 'o') + "e");
    });
    // Any other error ends it, as it ends a run on one database.
    check::part("another error", [&] {
        begin();
        Client db(alone_at_once);
        int beside = 0;
        server.answer = [&](const Seen& s) -> std::optional<Bytes> {
            if (s.begins && *s.begins == 2) {
                ++beside;
                return error(ErrorCode::NotFound);
            }
            return script.answer(s);
        };
        DbError e = CHECK_THROWS(DbError, db.transaction(Conflicting::two_statements));
        CHECK_EQ(e.code(), ErrorCode::NotFound);
        CHECK_EQ(beside, 1);
    });
}

CHECK_MAIN
