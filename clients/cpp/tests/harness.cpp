#include "harness.hpp"

#include <arpa/inet.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <unistd.h>

#include <cstdlib>
#include <filesystem>
#include <map>
#include <memory>
#include <random>
#include <stdexcept>
#include <thread>

#include "check.hpp"
#include "process.hpp"

#if HOIE_DATABASE_TEST_WITH_EMBEDDED
#include "hoie/database/embedded.hpp"
#endif

namespace harness {

namespace {

const std::string REPOSITORY = HOIE_DATABASE_REPO;

/// The server binary, or none to skip.
std::optional<std::string> binary() {
    const char* named = std::getenv("DATABASE_BIN");
    if (named != nullptr && *named != '\0') {
        if (!std::filesystem::is_regular_file(named)) {
            throw std::runtime_error(std::string("DATABASE_BIN names ") + named + ", which is not there");
        }
        return std::string(named);
    }
    std::string built = REPOSITORY + "/target/debug/database";
    if (std::filesystem::is_regular_file(built)) return built;
    return std::nullopt;
}

/// A port for a server, which is told its port before it starts. Not one
/// the system gives when asked for any (port 0): those it also gives to
/// every connection a client makes, so one asked for and given up could
/// be taken again before the server bound it. These are below the range
/// the system gives from (32768 up on Linux, 49152 up on macOS), each is
/// given once in a process, and a process begins where its number puts
/// it.
std::uint16_t free_port() {
    static constexpr unsigned FIRST = 20'000, PORTS = 10'000;
    static unsigned given = 0;
    for (unsigned tried = 0; tried < PORTS; ++tried) {
        auto port = static_cast<std::uint16_t>(FIRST + (static_cast<unsigned long>(::getpid()) * 7919u + given) % PORTS);
        ++given;
        // Something else on this machine may hold it.
        int probe = ::socket(AF_INET, SOCK_STREAM, 0);
        if (probe < 0) throw std::runtime_error("cannot make a socket");
        sockaddr_in address{};
        address.sin_family = AF_INET;
        address.sin_port = htons(port);
        address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        bool free = ::bind(probe, reinterpret_cast<sockaddr*>(&address), sizeof address) == 0;
        ::close(probe);
        if (free) return port;
    }
    throw std::runtime_error("no port between 20000 and 30000 is free");
}

#if HOIE_DATABASE_TEST_WITH_EMBEDDED
/// No server: the directory of one, held in this process.
class Held : public Place {
public:
    Held() : dir_(proc::temp_dir("database-cpp-test-")), here_(db::Embedded::open(dir_ + "/data")) {}
    ~Held() override { stop(); }

    db::Client admin() override { return here_.admin(); }
    db::Client client(const std::string& database, const Settings& settings) override {
        return here_.database(database, db::Embedded::Settings{settings.pool_size, settings.statement_timeout, settings.lock_wait, std::nullopt});
    }
    void stop() override {
        if (!stopped_) {
            stopped_ = true;
            here_.close();
            std::filesystem::remove_all(dir_);
        }
    }

private:
    std::string dir_;
    db::Embedded here_;
    bool stopped_ = false;
};
#endif

std::unique_ptr<Place>& shared_slot() {
    static std::unique_ptr<Place> place;
    return place;
}

std::map<std::string, std::unique_ptr<Server>>& own_servers() {
    static std::map<std::string, std::unique_ptr<Server>> servers;
    return servers;
}

}  // namespace

bool embedded() {
    const char* set = std::getenv("DATABASE_TEST_EMBEDDED");
    return set != nullptr && *set != '\0';
}

std::string fixture(const std::string& name) {
    return REPOSITORY + "/protocol/fixtures/tls/" + name;
}

Server::Server(std::optional<std::string> tls) : Server(Options{std::move(tls), std::nullopt, false, std::nullopt, std::nullopt}) {}

Server::Server(Options options) : options_(std::move(options)) {
    std::optional<std::string> path = binary();
    if (!path) {
        check::skip("no server binary: run `cargo build --features tls -p hoie-database`, or set DATABASE_BIN");
    }
    binary_ = *path;
    dir_ = proc::temp_dir("database-cpp-test-");
    port_ = free_port();
    start();
}

Server::~Server() {
    stop();
}

std::vector<std::pair<std::string, std::string>> Server::environment() const {
    std::vector<std::pair<std::string, std::string>> env = {
        {"DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD},
        {"DATABASE_DATA", dir_ + "/data"},
        {"DATABASE_LISTEN", "127.0.0.1:" + std::to_string(port_)},
    };
    if (options_.tls) {
        env.emplace_back("DATABASE_TLS_CERT", options_.certificate ? options_.certificate->first : fixture("server.pem"));
        env.emplace_back("DATABASE_TLS_KEY", options_.certificate ? options_.certificate->second : fixture("server.key"));
        env.emplace_back("DATABASE_TLS", *options_.tls);
    }
    if (options_.socket) {
        env.emplace_back("DATABASE_SOCKET", socket_path());
    }
    if (options_.archive) {
        env.emplace_back("DATABASE_ARCHIVE", *options_.archive);
    }
    if (options_.cluster) {
        env.emplace_back("DATABASE_CLUSTER", *options_.cluster);
        env.emplace_back("DATABASE_NODE", "127.0.0.1:" + std::to_string(port_));
        env.emplace_back("DATABASE_IDLE_SECONDS", "0");
    }
    return env;
}

std::string Server::log() const {
    return proc::read_file(dir_ + "/server.log");
}

void Server::start() {
    auto env = environment();
    pid_ = proc::spawn(binary_, {"serve"}, std::map<std::string, std::string>(env.begin(), env.end()), dir_ + "/server.log");
    auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
    for (;;) {
        try {
            admin().close();
            return;
        } catch (const db::DbError&) {
            bool ended = proc::wait(pid_, std::chrono::milliseconds(0)).has_value();
            if (ended || std::chrono::steady_clock::now() > deadline) {
                if (!ended) proc::stop(pid_);
                pid_ = 0;
                std::string written = log();
                stop();
                throw std::runtime_error("the server did not start; its log:\n" + written);
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(50));
        }
    }
}

db::Config Server::config(const std::string& database, const std::string& password, bool clear) const {
    db::Config config("127.0.0.1", port_, database, database.empty() ? ADMIN_PASSWORD : password);
    if (options_.tls && !clear) {
        config.tls = options_.certificate ? db::Tls{std::nullopt, std::nullopt, options_.certificate->first} : db::Tls{fixture("ca.pem"), std::nullopt};
    }
    return config;
}

db::Client Server::admin() {
    return db::Client::connect(config());
}

db::Client Server::client(const std::string& database, const Settings& settings) {
    admin().admin().create_database_if_not_exists(database, PASSWORD);
    db::Config c = config(database);
    if (settings.pool_size) c.pool_size = *settings.pool_size;
    if (settings.statement_timeout) c.statement_timeout = *settings.statement_timeout;
    if (settings.lock_wait) c.lock_wait = *settings.lock_wait;
    return db::Client::connect(c);
}

void Server::stop_process() {
    if (pid_ != 0) {
        proc::stop(pid_);
        pid_ = 0;
    }
}

void Server::restart() {
    stop_process();
    start();
}

void Server::stop() {
    if (!stopped_) {
        stopped_ = true;
        stop_process();
        if (!dir_.empty()) std::filesystem::remove_all(dir_);
    }
}

Place& shared() {
    std::unique_ptr<Place>& place = shared_slot();
    if (!place) {
        if (embedded()) {
#if HOIE_DATABASE_TEST_WITH_EMBEDDED
            place = std::make_unique<Held>();
#else
            check::fail("DATABASE_TEST_EMBEDDED is set, but this program was built without the embedded package (HOIE_DATABASE_TEST_WITH_EMBEDDED)");
#endif
        } else {
            place = std::make_unique<Server>();
        }
    }
    return *place;
}

Server& shared_server() {
    if (embedded()) check::skip(SERVER_ALONE);
    return static_cast<Server&>(shared());
}

Server& own_server(const std::string& key, std::optional<std::string> tls) {
    return own_server(key, Options{std::move(tls), std::nullopt, false, std::nullopt, std::nullopt});
}

Server& own_server(const std::string& key, Options options) {
    if (embedded()) check::skip(SERVER_ALONE);
    std::unique_ptr<Server>& server = own_servers()[key];
    if (!server) server = std::make_unique<Server>(std::move(options));
    return *server;
}

namespace {
std::vector<std::string>& temp_dirs() {
    static std::vector<std::string> dirs;
    return dirs;
}
}  // namespace

std::string temp_dir() {
    temp_dirs().push_back(proc::temp_dir("database-cpp-test-"));
    return temp_dirs().back();
}

void need_cluster(Server& server) {
    try {
        server.admin().admin().hold("no-such-database");
    } catch (const db::DbError& e) {
        if (e.code() == db::ErrorCode::NotFound) return;
        if (e.code() == db::ErrorCode::InvalidRequest && e.message().find("without `cluster`") != std::string::npos) {
            const char* required = std::getenv("DATABASE_TEST_CLUSTER");
            const std::string why = "the server was built without `cluster`: build it with `cargo build -p hoie-database --features tls,cluster`";
            if (required != nullptr && *required != '\0') check::fail(why + ", as DATABASE_TEST_CLUSTER asks");
            check::skip(why);
        }
        throw;
    }
    check::fail("a hold of a database that is not there was answered Ok");
}

void stop_all() {
    for (auto& [key, server] : own_servers()) server->stop();
    own_servers().clear();
    for (const std::string& dir : temp_dirs()) std::filesystem::remove_all(dir);
    temp_dirs().clear();
    if (shared_slot()) {
        shared_slot()->stop();
        shared_slot().reset();
    }
}

std::string unique_name() {
    static std::mt19937_64 random{std::random_device{}()};
    static const char digits[] = "0123456789abcdef";
    std::string name = "t_";
    std::uint64_t bits = random();
    for (int i = 0; i < 12; ++i) {
        name += digits[bits & 15];
        bits >>= 4;
    }
    return name;
}

}  // namespace harness
