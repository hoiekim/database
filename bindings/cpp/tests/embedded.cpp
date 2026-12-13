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
#include <cstdlib>
#include <filesystem>
#include <iostream>
#include <map>
#include <mutex>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#include "check.hpp"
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
    return db.query(Query::table("accounts")).column("balance");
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
    proc::Ran elsewhere(const std::string& what) const {
        proc::Ran ran = proc::run(self, {"--elsewhere", what, path}, {});
        while (!ran.output.empty() && (ran.output.back() == '\n' || ran.output.back() == ' ')) ran.output.pop_back();
        return ran;
    }
};

/// Another process's part: "insert" writes a row and ends without
/// closing, as a process that is killed ends; "open" opens the directory
/// and closes it; "list" writes the names of its databases.
int elsewhere(const std::string& what, const std::string& path) {
    try {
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
    CODE(Unavailable, db.query(Query::table("accounts")));
    // Asked for again, it is a new one.
    CHECK(here.database("shop").describe().empty());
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
