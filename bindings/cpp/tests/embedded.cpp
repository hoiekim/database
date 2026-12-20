// What a directory held in this process does that a server does not: it
// is opened and closed by the application, one process at a time, and a
// client of it is the client of clients/cpp. That the client works on it,
// request by request, is the client's own suite, run in clients/cpp with
// DATABASE_TEST_EMBEDDED.
//
// What another process does is done by this program again, started with
// `--elsewhere <what> <path>`: a process started fresh, because a fork of
// one whose library has started threads may not run them.

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <iostream>
#include <limits>
#include <map>
#include <mutex>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#include "check.hpp"
#include "hoie/database/codec.hpp"
#include "hoie/database/embedded.hpp"
#include "process.hpp"

using namespace hoie::database;

namespace {

/// This program, to start again as another process.
std::string self;

TableDef accounts() {
    return TableDef("accounts").column(ColumnDef("id", Type::Int)).column(ColumnDef("balance", Type::Int)).primary_key({"id"});
}

std::vector<Value> balances(Client& db) {
    return db.query(Query::table("accounts").planned()).column("balance");
}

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

/// An empty directory of its own for each test, and the path of the data
/// directory in it, which is not there yet.
struct Directory {
    std::string dir = proc::temp_dir("database-cpp-embedded-");
    std::string path = dir + "/data";

    Directory() = default;
    Directory(const Directory&) = delete;
    Directory& operator=(const Directory&) = delete;
    ~Directory() {
        std::error_code ignored;
        std::filesystem::remove_all(dir, ignored);
    }

    /// Runs `what` (see `elsewhere` below) in a process of its own, on
    /// this directory: what it wrote, and whether it succeeded. It fails
    /// the test if it does not end of itself within a minute.
    proc::Ran elsewhere(const std::string& what) const { return elsewhere(what, path); }

    /// The same, on the data directory `at`.
    proc::Ran elsewhere(const std::string& what, const std::string& at) const {
        proc::Ran ran = proc::run(self, {"--elsewhere", what, at}, {});
        while (!ran.output.empty() && (ran.output.back() == '\n' || ran.output.back() == ' ')) ran.output.pop_back();
        return ran;
    }
};

/// Another process's part: "insert" writes a row and ends without
/// closing, as a process that is killed ends; "open" opens the directory
/// and closes it; "list" writes the names of its databases; "planned",
/// "unplanned" and "quiet" make ten rows and query one of them by its key,
/// the first two with every statement logged as slow and the query
/// planned or not, the third with nothing logged.
int elsewhere(const std::string& what, const std::string& path) {
    try {
        if (what == "planned" || what == "unplanned" || what == "quiet") {
            Embedded::DirectorySettings settings;
            settings.plan = what != "unplanned";
            if (what != "quiet") settings.slow_statement = std::chrono::milliseconds(0);
            Embedded logged = Embedded::open(path, settings);
            Client db = logged.database("shop");
            db.create_table(TableDef("items").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
            for (int id = 1; id <= 10; ++id) db.insert(Insert::into("items").set("id", id));
            db.query(Query::table("items").planned().filter(col("id").eq(3)));
            logged.close();
            return 0;
        }
        Embedded here = Embedded::open(path);
        if (what == "insert") {
            Client db = here.database("shop");
            db.insert(Insert::into("accounts").set("id", 2).set("balance", 20));
            std::cout.flush();
            // Ends here, with nothing closed or freed and the client idle.
            std::_Exit(0);
        }
        if (what == "list") {
            std::vector<std::string> names = here.admin().admin().list_databases();
            std::string joined;
            for (const std::string& n : names) joined += (joined.empty() ? "" : ",") + n;
            std::cout << joined << std::endl;
        }
        here.close();
        return 0;
    } catch (const std::exception& e) {
        std::cout << e.what() << std::endl;
        return 1;
    }
}

}  // namespace

TEST(a_client_of_the_directory_is_the_client_of_clients_cpp_and_its_owner) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    Client db = here.database("shop");
    db.create_table(accounts());
    db.insert(Insert::into("accounts").set("id", 1).set("balance", 10));
    db.transaction([](Transaction& tx) { tx.update(Update::table("accounts").key({1}).set("balance", 11)); });
    CHECK_EQ(balances(db), std::vector<Value>{11});

    // Whoever holds the directory is its administrator, with no password.
    Client admin = here.admin();
    CODE(InvalidRequest, admin.admin().create_database("other", ""));
    admin.admin().create_database("other", "other-password");
    std::vector<std::string> names = admin.admin().list_databases();
    std::sort(names.begin(), names.end());
    CHECK_EQ(names, (std::vector<std::string>{"other", "shop"}));
    admin.admin().drop_database("other");
    CHECK_EQ(admin.admin().list_databases(), std::vector<std::string>{"shop"});
    // A dump is a server's, streamed to a connection.
    std::ostringstream out;
    DbError dump = CODE(InvalidRequest, admin.admin().dump(out));
    CHECK(contains(dump.message(), "database dump"));
    // A name that cannot be a database's is refused as a server refuses
    // it.
    CODE(InvalidRequest, here.database("no/such name"));
    here.close();
}

TEST(what_was_committed_is_there_when_the_directory_is_opened_again) {
    Directory d;
    {
        Embedded here = Embedded::open(d.path);
        Client db = here.database("shop");
        db.create_table(accounts());
        db.insert(Insert::into("accounts").set("id", 1).set("balance", 10));
        here.close();
    }

    // Opened again after a clean close, in this process. Then written to
    // by another that ends without closing, as a process that is killed
    // ends, and with its client idle: an idle client keeps no process
    // alive. The next opening replays the log.
    {
        Embedded here = Embedded::open(d.path);
        Client db = here.database("shop");
        CHECK_EQ(balances(db), std::vector<Value>{10});
        here.close();
    }
    proc::Ran inserted = d.elsewhere("insert");
    CHECK_EQ(inserted.status, 0);
    CHECK_EQ(inserted.output, std::string());
    {
        Embedded here = Embedded::open(d.path);
        Client db = here.database("shop");
        CHECK_EQ(balances(db), (std::vector<Value>{10, 20}));
        here.close();
    }
}

TEST(one_process_has_the_directory_at_a_time) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    here.database("shop").close();
    DbError again = CODE(Io, Embedded::open(d.path));
    CHECK(contains(again.message(), "in use"));
    proc::Ran other = d.elsewhere("open");
    CHECK_EQ(other.status, 1);
    CHECK(contains(other.output, "in use"));
    here.close();
    proc::Ran listed = d.elsewhere("list");
    CHECK_EQ(listed.status, 0);
    CHECK_EQ(listed.output, std::string("shop"));
}

TEST(closing_the_directory_ends_the_clients_made_from_it) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    Client db = here.database("shop");
    db.ping();
    here.close();
    CODE(Unavailable, db.ping());
    CODE(Unavailable, here.database("shop"));
    here.close();
}

TEST(a_client_made_while_the_directory_closes_is_closed_with_it) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    here.database("shop").close();
    // Clients are asked for on other threads while the directory closes:
    // each one that was made is ended with it, whichever came first.
    std::mutex mutex;
    std::vector<Client> made;
    std::vector<std::thread> threads;
    for (int i = 0; i < 4; ++i) {
        threads.emplace_back([&] {
            for (int j = 0; j < 20; ++j) {
                try {
                    Client db = here.database("shop");
                    std::lock_guard<std::mutex> hold(mutex);
                    made.push_back(db);
                } catch (const DbError&) {
                    // Asked for after the close, or closed as it was made.
                }
            }
        });
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(5));
    here.close();
    for (std::thread& thread : threads) thread.join();
    for (Client& db : made) {
        CODE(Unavailable, db.ping());
    }
}

TEST(a_zero_byte_in_a_path_or_a_name_is_refused) {
    Directory d;
    CODE(Io, Embedded::open(d.path + std::string("\0other", 6)));
    CHECK(!std::filesystem::exists(d.path));
    Embedded here = Embedded::open(d.path);
    CODE(InvalidRequest, here.database(std::string("shop\0other", 10)));
    CHECK(here.admin().admin().list_databases().empty());
    here.close();
}

TEST(a_database_that_was_dropped_is_gone_for_those_who_held_it) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    Client db = here.database("shop");
    db.create_table(accounts());
    here.admin().admin().drop_database("shop");
    CODE(Unavailable, db.query(Query::table("accounts").planned()));
    // Asked for again, it is a new one.
    CHECK(here.database("shop").describe().empty());
    here.close();
}

namespace {

/// The whole number in `report` just before ` <after>`, on its line that starts `line`.
std::uint64_t number_before(const std::string& report, const std::string& line, const std::string& after) {
    std::istringstream lines(report);
    for (std::string each; std::getline(lines, each);) {
        const std::size_t start = each.find_first_not_of(' ');
        if (start == std::string::npos || each.compare(start, line.size(), line) != 0) continue;
        const std::size_t end = each.find(" " + after);
        if (end == std::string::npos) break;
        const std::size_t space = each.rfind(' ', end - 1);
        return std::stoull(each.substr(space + 1, end - space - 1));
    }
    check::fail("no \"" + line + "\" line with \"" + after + "\" in " + report);
}

}  // namespace

TEST(a_directory_is_opened_as_its_settings_say) {
    Directory d;
    for (bool sync : {false, true}) {
        const std::uint64_t cache_mb = sync ? 5 : 3;
        const std::string archive = d.dir + "/archive-" + (sync ? "synced" : "unsynced");
        Embedded::DirectorySettings settings;
        settings.cache_mb = cache_mb;
        settings.sync = sync;
        settings.lock_wait = std::chrono::milliseconds(200);
        settings.archive = archive;
        Embedded here = Embedded::open(d.dir + "/data-" + (sync ? "synced" : "unsynced"), settings);
        Client db = here.database("shop");
        db.create_table(accounts());
        const std::uint64_t before = number_before(db.admin().stats(), "database shop:", "syncs of the log");
        for (int id = 1; id <= 5; ++id) db.insert(Insert::into("accounts").set("id", id).set("balance", 0));
        const std::string report = db.admin().stats();
        CHECK_EQ(number_before(report, "cache:", "pages"), cache_mb * (1 << 20) / 8192);
        // Each of the five commits is synced, or none is.
        const std::uint64_t synced = number_before(report, "database shop:", "syncs of the log") - before;
        CHECK(sync ? synced >= 5 : synced == 0);
        CHECK(contains(report, "\narchive of shop:"));
        // A write waits for the write lock as long as the directory says.
        {
            Transaction tx = db.begin();
            tx.update(Update::table("accounts").key({1}).set("balance", 1));
            Client other = here.database("shop");
            DbError waited = CODE(LockTimeout, other.insert(Insert::into("accounts").set("id", 9).set("balance", 0)));
            CHECK(contains(waited.what(), "waited 200ms for the write lock"));
        }
        here.close();
        CHECK(!std::filesystem::is_empty(archive));
    }
    // Unless changed, each setting is a server's.
    Embedded here = Embedded::open(d.path, {});
    CHECK_EQ(number_before(here.admin().admin().stats(), "cache:", "pages"), std::uint64_t{32} * (1 << 20) / 8192);
    here.close();
}

TEST(a_directory_logs_its_slow_statements_and_plans_its_queries_as_its_settings_say) {
    Directory d;
    // The line the other process logged for its query.
    auto slow_query = [&](const std::string& what) {
        proc::Ran ran = d.elsewhere(what, d.dir + "/" + what);
        CHECK_EQ(ran.status, 0);
        std::istringstream lines(ran.output);
        for (std::string line; std::getline(lines, line);) {
            if (line.rfind("database: slow:", 0) == 0 && contains(line, "query")) return line;
        }
        check::fail("no slow query in " + ran.output);
    };
    // Planned, the query reads the one row its key names; not, the whole table.
    CHECK(contains(slow_query("planned"), "read 0 index entries and 1 rows; chose "));
    const std::string unplanned = slow_query("unplanned");
    const std::string whole = "read 0 index entries and 10 rows";
    CHECK(unplanned.size() >= whole.size() && unplanned.compare(unplanned.size() - whole.size(), whole.size(), whole) == 0);
    proc::Ran quiet = d.elsewhere("quiet", d.dir + "/quiet");
    CHECK_EQ(quiet.status, 0);
    CHECK(!contains(quiet.output, "database: slow:"));
}

TEST(settings_that_cannot_be_are_refused_before_anything_is_opened) {
    Directory d;
    std::vector<Embedded::DirectorySettings> refused(6);
    refused[0].cache_mb = std::numeric_limits<std::uint64_t>::max();
    refused[1].lock_wait = std::chrono::milliseconds(-1);
    refused[2].slow_statement = std::chrono::milliseconds(-1);
    refused[3].archive_every = std::chrono::milliseconds(-1);
    refused[4].archive = "";
    refused[5].archive_keep = Embedded::DirectorySettings::longest_archive_keep + std::chrono::milliseconds(1);
    for (const Embedded::DirectorySettings& settings : refused) {
        DbError why = CODE(InvalidRequest, Embedded::open(d.path, settings));
        CHECK(std::string(why.what()).rfind("invalid setting of the directory: ", 0) == 0);
    }
    CHECK(!std::filesystem::exists(d.path));
    // The longest an archive keeps is allowed.
    Embedded::DirectorySettings longest;
    longest.archive = d.dir + "/archive";
    longest.archive_keep = Embedded::DirectorySettings::longest_archive_keep;
    Embedded::open(d.path, longest).close();
}

namespace {

/// A connection of the directory that counts the serial transactions it begins.
class Counting : public Transport {
public:
    Counting(std::unique_ptr<Transport> inner, std::vector<std::chrono::milliseconds>& begun) : inner_(std::move(inner)), begun_(begun) {}

    Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds> timeout) override { return inner_->call(written, timeout); }

    std::optional<Bytes> begin_serial(std::chrono::milliseconds lock_wait, std::optional<std::chrono::milliseconds> timeout) override {
        // None: the connection has none, and the client falls back to an exclusive one.
        std::optional<Bytes> answer = inner_->begin_serial(lock_wait, timeout);
        if (answer) begun_.push_back(lock_wait);
        return answer;
    }

    void close() noexcept override { inner_->close(); }

private:
    std::unique_ptr<Transport> inner_;
    std::vector<std::chrono::milliseconds>& begun_;
};

}  // namespace

TEST(serial_begins_a_serial_transaction_on_the_directorys_connection) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    {
        // A client of the directory as Embedded makes one, on connections
        // that count the serial transactions they begin.
        std::vector<std::chrono::milliseconds> begun;
        Config config("", 0, "shop");
        config.lock_wait = std::chrono::seconds(7);
        Client db = Client::connect(config, [&] { return std::make_unique<Counting>(detail::connect(here, "shop"), begun); });
        db.create_table(accounts());
        db.insert(Insert::into("accounts").set("id", 1).set("balance", 100));
        const std::int64_t seen = db.serial([](Transaction& tx) {
            const std::int64_t before = (*tx.get("accounts", {1}))["balance"].get<std::int64_t>();
            tx.update(Update::table("accounts").key({1}).set("balance", before - 30));
            return before;
        });
        CHECK_EQ(seen, std::int64_t{100});
        CHECK(begun == std::vector<std::chrono::milliseconds>{std::chrono::seconds(7)});
        CHECK_EQ(balances(db), std::vector<Value>{70});
        CHECK_THROWS(std::runtime_error, db.serial([](Transaction& tx) {
            tx.update(Update::table("accounts").key({1}).set("balance", 0));
            throw std::runtime_error("insufficient funds");
        }));
        CHECK_EQ(balances(db), std::vector<Value>{70});
        CHECK_EQ(begun.size(), std::size_t{2});
        db.close();
    }
    // A client of Embedded does the same.
    Client held = here.database("other");
    held.create_table(accounts());
    held.serial([](Transaction& tx) { tx.insert(Insert::into("accounts").set("id", 1).set("balance", 5)); });
    CHECK_EQ(balances(held), std::vector<Value>{5});
    here.close();
}

namespace {

/// A connection of the directory that notes, for each call, whether it
/// carried a prepared statement with its statement ('+'), by its number
/// alone ('-'), or none ('.').
class Calls : public Transport {
public:
    Calls(std::unique_ptr<Transport> inner, std::string& seen) : inner_(std::move(inner)), seen_(seen) {}

    Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds> timeout) override {
        codec::Reader r(written.data() + 4, written.size() - 4);
        r.varint();  // timeout_ms
        if (r.u8() == 19) {
            r.varint();  // its number
            seen_ += r.flag() ? '+' : '-';
        } else {
            seen_ += '.';
        }
        return inner_->call(written, timeout);
    }

    void close() noexcept override { inner_->close(); }

private:
    std::unique_ptr<Transport> inner_;
    std::string& seen_;
};

}  // namespace

// The directory keeps no prepared statement for a connection: ten runs of
// one are ten calls, each carrying the statement, and none is refused.
TEST(a_prepared_statement_is_handed_to_the_directory_whole_each_time) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    here.database("shop").create_table(accounts());
    std::string seen;
    Config config("", 0, "shop");
    config.pool_size = 1;
    Client db = Client::connect(config, [&] { return std::make_unique<Calls>(detail::connect(here, "shop"), seen); });
    Prepared add(Insert::into("accounts").set("id", param(0)).set("balance", 0));
    seen.clear();
    for (int id = 1; id <= 10; ++id) db.execute(add, {id});
    CHECK_EQ(seen, std::string("++++++++++"));
    CHECK_EQ(balances(db).size(), std::size_t{10});
    db.close();
    here.close();
}

// A client asked for with optimistic_runs takes it: with none, a
// transaction holds the write lock from its start, and another writer
// that waits only briefly for it times out.
TEST(a_client_takes_its_optimistic_runs) {
    Directory d;
    Embedded here = Embedded::open(d.path);
    Embedded::Settings none;
    none.optimistic_runs = 0;
    Client db = here.database("shop", none);
    db.create_table(accounts());
    db.insert(Insert::into("accounts").set("id", 1).set("balance", 100));
    Embedded::Settings brief;
    brief.lock_wait = std::chrono::milliseconds(50);
    Client other = here.database("shop", brief);
    int runs = 0;
    db.transaction([&](Transaction& tx) {
        ++runs;
        const std::int64_t before = (*tx.get("accounts", {1}))["balance"].get<std::int64_t>();
        CODE(LockTimeout, other.exclusive([](Transaction& elsewhere) { elsewhere.update(Update::table("accounts").key({1}).set("balance", 0)); }));
        tx.update(Update::table("accounts").key({1}).set("balance", before + 1));
    });
    CHECK_EQ(runs, 1);
    CHECK_EQ(balances(db), std::vector<Value>{101});
    here.close();
}

int main(int argc, char** argv) {
    std::error_code ignored;
    std::filesystem::path running = std::filesystem::read_symlink("/proc/self/exe", ignored);
    self = running.empty() ? std::filesystem::absolute(argv[0]).string() : running.string();
    if (argc == 4 && std::string(argv[1]) == "--elsewhere") {
        return elsewhere(argv[2], argv[3]);
    }
    return check::run(argc, argv);
}
