// Where the server is, and one connection to it.

#ifndef HOIE_DATABASE_CONNECTION_HPP
#define HOIE_DATABASE_CONNECTION_HPP

#include <chrono>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <unordered_set>
#include <vector>

#include "codec.hpp"
#include "values.hpp"

namespace hoie::database {

inline constexpr std::uint16_t DEFAULT_PORT = 5454;

/// How many times `Client::transaction` runs its work beside other writers
/// before it runs it as the only one, unless `Config::optimistic_runs`
/// says otherwise.
inline constexpr std::size_t OPTIMISTIC_RUNS = 2;

/// Whether this build of the library speaks TLS (the CMake option
/// `HOIE_DATABASE_TLS`, on when OpenSSL is found). Built without it, a
/// `Config` that asks for TLS is refused when it connects, and nothing is
/// sent in the clear in its place.
bool built_with_tls() noexcept;

/// How a client that connects over TLS knows the server. A client that
/// asks for TLS always verifies whom it reached: there is no setting that
/// encrypts without verifying, and none that falls back to an open
/// connection, since either would let whoever sits between the two hosts
/// read the password.
struct Tls {
    /// A file of PEM certificates: the authorities whose word is taken for
    /// the server's certificate, and no other. None for the authorities
    /// this system trusts.
    std::optional<std::string> ca;
    /// The name the certificate must be for. None for the host the client
    /// connects to; set when that is not a name the certificate carries
    /// (an address, or a name that only resolves inside a container
    /// network).
    std::optional<std::string> name;
    /// A file of PEM certificates, the first of which the server must
    /// present exactly. Nobody else's word is taken, and the certificate's
    /// name and dates are not looked at: holding the file is knowing the
    /// server, as the server's own commands know it. Not with `ca`: a
    /// `Tls` with both is refused when it connects.
    std::optional<std::string> cert = std::nullopt;

    friend bool operator==(const Tls& a, const Tls& b) noexcept { return a.ca == b.ca && a.name == b.name && a.cert == b.cert; }
    friend bool operator!=(const Tls& a, const Tls& b) noexcept { return !(a == b); }
};

/// Where the server is and how to talk to it.
struct Config {
    std::string host;
    std::uint16_t port = DEFAULT_PORT;
    /// A Unix domain socket the server listens on (its `DATABASE_SOCKET`).
    /// When set, connections go through it and `host` and `port` are not
    /// used: for a client on the server's own host, where it saves each
    /// request the trip through the network stack. A socket is never
    /// encrypted, so a configuration with both this and `tls` is refused
    /// when it connects.
    std::optional<std::string> socket;
    /// Empty for a connection that only administers the server.
    std::string database;
    std::string password;
    /// Connections kept at most. A transaction or a held lock occupies one
    /// until it ends.
    std::size_t pool_size = 8;
    std::chrono::milliseconds connect_timeout{10'000};
    /// How long the server may spend on one statement. Zero for no limit
    /// beyond the server's own.
    std::chrono::milliseconds statement_timeout{60'000};
    /// How long a write waits for the database's write lock before it
    /// fails with `LockTimeout`.
    std::chrono::milliseconds lock_wait{30'000};
    /// How many times `Client::transaction` runs its work beside other
    /// writers before it runs it as the database's only writer: 2 unless
    /// set. With 1 a transaction goes straight to the write lock after
    /// its first conflict, which is right where conflicts are the rule
    /// (many transactions changing the same row): a second run beside the
    /// others would only conflict again. With 0 every transaction takes
    /// the lock from the start.
    std::size_t optimistic_runs = OPTIMISTIC_RUNS;
    /// Sent to the server in the greeting.
    std::string name;
    /// The role of the database to connect as, if any: `password` is then
    /// the role's, and the client may do what the role was granted and
    /// nothing else. None connects with the database's own password,
    /// which may do anything in it.
    std::optional<std::string> role;
    /// Whether connections are encrypted, and how the server is then known
    /// to be the server. None sends everything in the clear, the password
    /// included, which is right only on a network nobody else can listen
    /// on. A server may refuse such a connection (its `DATABASE_TLS`).
    std::optional<Tls> tls;

    Config() = default;
    Config(std::string host, std::uint16_t port, std::string database = "", std::string password = "")
        : host(std::move(host)), port(port), database(std::move(database)), password(std::move(password)) {}

    /// Reads `database://<database>:<password>@<host>[:<port>][/<database>]`
    /// with optional `?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app`
    /// (times in seconds, kept to the millisecond below),
    /// `&socket=/run/database/database.sock` to connect through the
    /// server's Unix domain socket instead of the host and port,
    /// `&optimistic_runs=1` (see the field), and `&role=reader` to connect
    /// as a role of the database, with the role's password in the
    /// password's place. `&tls=on` encrypts the connection and verifies
    /// the server against the system's certificate authorities;
    /// `&tls_ca=<file>` against the authorities in that file instead;
    /// `&tls_cert=<file>` by its being exactly that certificate (one of
    /// the two, not both); `&tls_name=<name>` names what the certificate
    /// must be for, where that is not the host. Each of the last three
    /// turns TLS on by itself, and `&tls=off` is the default; a socket and
    /// TLS together are refused. The database may
    /// be named before the password or as the path; an administrator's
    /// URL names none (`database://<password>@<host>`), and so can name no
    /// role. Percent-encoding is decoded in the database, the password and
    /// the settings. A malformed URL is a `DbError` of code
    /// `InvalidRequest`.
    static Config from_url(std::string_view url);
};

/// A transport that gave no answer within the time it was given.
class TimedOut : public std::runtime_error {
public:
    TimedOut() : std::runtime_error("no answer in time") {}
};

/// A connection to the database that is not a socket to a server: the
/// database held in this process, as `hoie::database::Embedded`
/// (bindings/cpp in the repository) gives it. A request goes in as the
/// bytes a client writes to a socket, its frame after the frame's four
/// bytes of length, and the answer comes back as the bytes a server
/// writes back: one frame or several, each after its length.
class Transport {
public:
    virtual ~Transport() = default;
    /// Answers `written`. Throws `TimedOut` once `timeout` has passed
    /// without an answer (none: no limit); the connection is then of no
    /// further use. Any other exception is the connection's end, as a
    /// socket's error is.
    virtual Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds> timeout) = 0;
    /// Ends the connection: its transaction is rolled back and its named
    /// locks are let go of, as a server does when a socket closes.
    virtual void close() noexcept = 0;
    /// Begins a serial transaction on the connection (see the client's
    /// `serial`), waiting up to `lock_wait` for the write lock: the frame
    /// that answers, as `call` gives it. None, as here, if the connection
    /// has no such transactions; the client's `serial` is then `exclusive`.
    virtual std::optional<Bytes> begin_serial(std::chrono::milliseconds lock_wait, std::optional<std::chrono::milliseconds> timeout) {
        (void)lock_wait;
        (void)timeout;
        return std::nullopt;
    }
};

/// Opens a `Transport` for each connection a client makes, in place of a
/// socket to a server.
using Connector = std::function<std::unique_ptr<Transport>()>;

namespace detail {
class Link;
class TlsContext;
/// For the tests, in a build with TLS: what the client asks of a chain
/// beyond OpenSSL's verification, as the Rust client asks it, of the
/// certificates `chain` (in DER, the server's first, the anchor last): 0
/// if it takes it, else OpenSSL's code for why not.
int chain_refusal(const std::vector<Bytes>& chain);
}  // namespace detail

/// What a client's connections over TLS are verified against: made once
/// for a client, so the authorities are read once. `DbError` of code
/// `Connection` if it cannot be made.
std::shared_ptr<const detail::TlsContext> tls_context(const Tls& tls);

/// One connection: a socket, or a `Transport`, that carries one request at
/// a time. A client makes these itself; they are here for a test that
/// needs to see a frame at a time.
class Conn {
public:
    using Clock = std::chrono::steady_clock;

    /// Opens the connection and greets the server. `context` is what
    /// `tls_context(*config.tls)` made, for a caller that opens more than
    /// one connection. With a `connector`, the connection is a `Transport`
    /// it opens, and the address in `config` is not used.
    explicit Conn(const Config& config, std::shared_ptr<const detail::TlsContext> context = nullptr, const Connector* connector = nullptr);
    ~Conn();
    Conn(const Conn&) = delete;
    Conn& operator=(const Conn&) = delete;

    /// Writes a request. Until `settle`, the connection is marked broken:
    /// if the caller goes away before it has read the whole answer, the
    /// connection is not used again.
    void send(const codec::Request& request, std::optional<Clock::time_point> deadline = std::nullopt);
    /// Reads one frame.
    codec::Response receive(std::optional<Clock::time_point> deadline = std::nullopt);
    /// Marks the answer read whole: the connection can carry another
    /// request.
    void settle();
    /// Marks the answer read whole when it was the server's error, which
    /// the caller then throws: as `settle`, and the connection `gone` if
    /// the error is `Unavailable`.
    void settle(const DbError& answered);
    /// Sends a request and reads its whole answer, the frames of a result
    /// in several put together. An error from the server is thrown, and
    /// leaves the connection usable.
    ///
    /// A prepared statement the server keeps for this connection is sent
    /// by its number alone; if the server has let it go meanwhile
    /// (`NotPrepared`), the request is sent again whole. Over a `Transport`
    /// every prepared statement is sent whole: the database held in the
    /// process keeps none.
    codec::Response call(const codec::Request& request);
    /// Begins a serial transaction, waiting up to `lock_wait` for the
    /// write lock, if the connection is a `Transport` that has them; false,
    /// having done nothing, if not. An error from the database is thrown.
    bool begin_serial(std::chrono::milliseconds lock_wait);
    /// Sends a batch and reads the answer of each of its `statements`, as
    /// `call` does.
    std::vector<codec::Response> call_batch(const codec::Request& request, std::size_t statements);
    /// Whether the last request never left this side: it was refused here,
    /// before a byte of it was written (too large, a value out of range,
    /// a connection already broken). The server knows nothing of it.
    bool never_left() const noexcept { return unsent_; }
    void close() noexcept;

    /// Set while the stream cannot be trusted to be between two requests:
    /// after an I/O error, a timeout, or a caller that went away before
    /// the answer was read.
    bool broken() const noexcept { return broken_; }
    /// Set when the server answered `Unavailable`: the database this
    /// connection was opened on was dropped, replaced or moved to another
    /// server, or takes no requests for now. The connection is not kept
    /// for another request.
    bool gone() const noexcept { return gone_; }
    /// Whether the connection is a socket under TLS.
    bool encrypted() const noexcept;
    Clock::time_point last_used() const noexcept { return last_used_; }
    /// For a test of the pool's idle check: when the connection was last
    /// used.
    void set_last_used(Clock::time_point when) noexcept { last_used_ = when; }

private:
    codec::Response exchange(const codec::Request& request, Clock::time_point deadline);
    std::vector<codec::Response> exchange_batch(const codec::Request& request, std::size_t statements, Clock::time_point deadline);
    /// Reads one whole answer, the frames of a result put together. The
    /// server's error is thrown, the connection settled first.
    codec::Response answer(Clock::time_point deadline);
    /// The request with each prepared statement the server keeps taken
    /// out, its number left; none if there is nothing to take.
    std::optional<codec::Request> hold_back(const codec::Request& request) const;
    /// Forgets the statements `request` sends that were taken for kept.
    void give_back(const codec::Request& request);
    /// Remembers the statements `request` sent as kept, unless `error`
    /// shows the request was refused before they were looked at.
    void note_kept(const codec::Request& request, const DbError* error);
    template <class Answer, class Run>
    Answer kept_statements(const codec::Request& request, Run run);

    std::unique_ptr<detail::Link> link_;
    std::uint64_t statement_timeout_ms_;
    std::chrono::milliseconds patience_;
    bool broken_ = false;
    bool gone_ = false;
    bool unsent_ = false;
    Clock::time_point last_used_;
    /// The prepared statements the server keeps for this connection, by
    /// number: named again, one is sent without the statement itself.
    std::unordered_set<std::uint64_t> kept_;
};

}  // namespace hoie::database

#endif
