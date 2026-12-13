// A real server for the integration tests: the `database` binary on an
// empty data directory and a free port, stopped and removed afterwards.
//
// The binary is $DATABASE_BIN if that is set, and otherwise
// target/debug/database of this repository, built with TLS, which the
// tests ask of it (`cargo build --features tls -p hoie-database`). With
// neither there, the tests that need a server are skipped; with
// DATABASE_BIN set to something that is not there, they fail, so that CI
// cannot pass by testing nothing.
//
// With DATABASE_TEST_EMBEDDED set there is no server: the same tests run
// against a directory held in this process by bindings/cpp, and the tests
// about what only a server has are skipped. The program must then have
// been built with the embedded package (HOIE_DATABASE_TEST_WITH_EMBEDDED),
// or every test fails.

#ifndef HOIE_DATABASE_TESTS_HARNESS_HPP
#define HOIE_DATABASE_TESTS_HARNESS_HPP

#include <sys/types.h>

#include <chrono>
#include <cstdint>
#include <optional>
#include <string>
#include <vector>

#include "hoie/database/client.hpp"

namespace harness {

namespace db = hoie::database;

inline const std::string ADMIN_PASSWORD = "admin-password";
inline const std::string PASSWORD = "test-password";
/// Why a test about what only a server has does not run.
inline const std::string SERVER_ALONE = "only a server has this, and with DATABASE_TEST_EMBEDDED there is none";

/// Whether the tests run against a directory held in this process.
bool embedded();

/// A file of protocol/fixtures/tls: the test authority `ca.pem`, the
/// server's `server.pem` and `server.key` signed by it, and a stranger's.
std::string fixture(const std::string& name);

/// What a client of a test database may be given of a `Config`.
struct Settings {
    std::optional<std::size_t> pool_size;
    std::optional<std::chrono::milliseconds> statement_timeout;
    std::optional<std::chrono::milliseconds> lock_wait;
};

/// Where the tests' databases are: a server, or a directory held here.
class Place {
public:
    virtual ~Place() = default;
    /// A client on no database, as the administrator.
    virtual db::Client admin() = 0;
    /// A client on the named database, which is created if it is not
    /// there yet.
    virtual db::Client client(const std::string& database, const Settings& settings = {}) = 0;
    virtual void stop() = 0;
};

class Server : public Place {
public:
    /// With `tls`, "required" or "optional", the server serves TLS with
    /// the fixtures' certificate, and connections in the clear only where
    /// TLS is optional. Without a binary, the test that asked is skipped.
    explicit Server(std::optional<std::string> tls = std::nullopt);
    ~Server() override;
    Server(const Server&) = delete;
    Server& operator=(const Server&) = delete;

    std::uint16_t port() const noexcept { return port_; }
    const std::optional<std::string>& tls() const noexcept { return tls_; }

    /// Over TLS, verified against the fixtures' authority, if the server
    /// serves it and `clear` does not say otherwise. Without a database,
    /// the administrator's password.
    db::Config config(const std::string& database = "", const std::string& password = PASSWORD, bool clear = false) const;
    db::Client admin() override;
    db::Client client(const std::string& database, const Settings& settings = {}) override;

    /// Runs `database role <arguments>` against this server: this client
    /// greets with a protocol version that has no request to make a role
    /// or grant it anything. `password` is the new role's, for `create`.
    void role(const std::vector<std::string>& arguments, const std::string& password = "");

    /// Stops the server and starts it again on the same files and port:
    /// every connection made before is closed.
    void restart();
    void stop() override;

private:
    std::vector<std::pair<std::string, std::string>> environment() const;
    void start();
    void stop_process();
    std::string log() const;

    std::optional<std::string> tls_;
    std::string binary_;
    std::string dir_;
    std::uint16_t port_ = 0;
    pid_t pid_ = 0;
    bool stopped_ = false;
};

/// The place every test shares: made when a test first asks for it, and
/// stopped by `stop_all`.
Place& shared();
/// The shared place as a server; the test that asks is skipped when the
/// tests run against a directory held here.
Server& shared_server();
/// Servers of their own for a group of tests, made once and stopped by
/// `stop_all`.
Server& own_server(const std::string& key, std::optional<std::string> tls = std::nullopt);
/// Stops whatever was started.
void stop_all();

/// A name no other test's database has.
std::string unique_name();

}  // namespace harness

#endif
