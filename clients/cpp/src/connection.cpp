// One connection: a socket, under TLS or not, or a Transport; and the
// frames it carries.

#include "hoie/database/connection.hpp"

#include <arpa/inet.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <climits>
#include <cstdint>
#include <cstring>
#include <iterator>
#include <limits>

#include "hoie/database/errors.hpp"

#if HOIE_DATABASE_TLS
#include <openssl/bio.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/ssl.h>
#include <openssl/x509v3.h>

#include "tls.hpp"
#endif

namespace hoie::database {

using Clock = Conn::Clock;
using std::chrono::milliseconds;

namespace {

/// What stands between a database's name and a role's in the greeting:
/// `shop/reader`.
constexpr char ROLE_SEPARATOR = '/';

/// What the server's name in its answer to the greeting ends in on a
/// connection to a sharded database.
constexpr std::string_view SHARDED = " (sharded)";

/// The flag that makes `send` return an error instead of raising SIGPIPE
/// when the peer has gone. Where there is none, the socket is told with
/// SO_NOSIGPIPE instead when it is made.
#ifdef MSG_NOSIGNAL
constexpr int NO_SIGNAL = MSG_NOSIGNAL;
#else
constexpr int NO_SIGNAL = 0;
#endif

DbError lost(const std::string& what) {
    return DbError(ErrorCode::Connection, "connection to the database lost: " + what);
}

/// `now + d`, or the clock's end where that does not fit: a URL may ask
/// for a wait of millions of years, and the clock counts nanoseconds.
Clock::time_point after(milliseconds d) {
    const Clock::time_point now = Clock::now();
    const auto room = std::chrono::duration_cast<milliseconds>(Clock::time_point::max() - now);
    return d >= room ? Clock::time_point::max() : now + d;
}

/// What is left until `deadline`, for poll: at least 1 ms, so a wait
/// that has a moment left still looks once, and at most what an int
/// holds; a longer wait is taken in pieces.
int poll_wait(Clock::time_point deadline) {
    const auto left = std::chrono::duration_cast<milliseconds>(deadline - Clock::now()).count();
    return static_cast<int>(std::clamp<std::int64_t>(left, 1, INT_MAX));
}

std::string os_error(int number) {
    return std::strerror(number);
}

/// Waits until the socket can be read from or written to, as `events`
/// asks. False once `deadline` has passed.
bool wait_for(int fd, short events, Clock::time_point deadline) {
    for (;;) {
        if (Clock::now() >= deadline) {
            return false;
        }
        pollfd p{fd, events, 0};
        const int n = ::poll(&p, 1, poll_wait(deadline));
        if (n > 0) {
            return true;
        }
        if (n < 0 && errno != EINTR) {
            throw lost(os_error(errno));
        }
    }
}

class Socket {
public:
    explicit Socket(int fd) noexcept : fd_(fd) {}
    Socket(const Socket&) = delete;
    Socket& operator=(const Socket&) = delete;
    ~Socket() { close(); }
    int fd() const noexcept { return fd_; }
    void close() noexcept {
        if (fd_ >= 0) {
            ::close(fd_);
            fd_ = -1;
        }
    }

private:
    int fd_;
};

/// A socket to the server, connected, without blocking and without delay.
std::unique_ptr<Socket> open_socket(const std::string& host, std::uint16_t port, const std::string& where, Clock::time_point deadline) {
    addrinfo hints{};
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    addrinfo* found = nullptr;
    const int status = ::getaddrinfo(host.c_str(), std::to_string(port).c_str(), &hints, &found);
    if (status != 0) {
        throw DbError(ErrorCode::Connection, "cannot reach the database at " + where + ": " + ::gai_strerror(status));
    }
    std::unique_ptr<addrinfo, decltype(&::freeaddrinfo)> addresses(found, &::freeaddrinfo);
    std::string why = "no address";
    for (const addrinfo* a = found; a != nullptr; a = a->ai_next) {
        auto sock = std::make_unique<Socket>(::socket(a->ai_family, a->ai_socktype, a->ai_protocol));
        if (sock->fd() < 0) {
            why = os_error(errno);
            continue;
        }
        const int flags = ::fcntl(sock->fd(), F_GETFL);
        if (flags < 0 || ::fcntl(sock->fd(), F_SETFL, flags | O_NONBLOCK) < 0 || ::fcntl(sock->fd(), F_SETFD, FD_CLOEXEC) < 0) {
            why = os_error(errno);
            continue;
        }
#ifdef SO_NOSIGPIPE
        const int no_sigpipe = 1;
        ::setsockopt(sock->fd(), SOL_SOCKET, SO_NOSIGPIPE, &no_sigpipe, sizeof no_sigpipe);
#endif
        if (::connect(sock->fd(), a->ai_addr, a->ai_addrlen) != 0) {
            if (errno != EINPROGRESS) {
                why = os_error(errno);
                continue;
            }
            if (!wait_for(sock->fd(), POLLOUT, deadline)) {
                throw DbError(ErrorCode::Connection, "timed out connecting to the database at " + where);
            }
            int error = 0;
            socklen_t len = sizeof error;
            if (::getsockopt(sock->fd(), SOL_SOCKET, SO_ERROR, &error, &len) != 0) {
                error = errno;
            }
            if (error != 0) {
                why = os_error(error);
                continue;
            }
        }
        // Requests are small and each waits for its answer: never delay
        // one to batch it with the next.
        const int on = 1;
        ::setsockopt(sock->fd(), IPPROTO_TCP, TCP_NODELAY, &on, sizeof on);
        return sock;
    }
    throw DbError(ErrorCode::Connection, "cannot reach the database at " + where + ": " + why);
}

/// A Unix domain socket to the server, connected, without blocking.
std::unique_ptr<Socket> open_unix(const std::string& path, Clock::time_point deadline) {
    const auto unreachable = [&](const std::string& why) { return DbError(ErrorCode::Connection, "cannot reach the database at " + path + ": " + why); };
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    // A NUL would end the path early, or name an abstract socket.
    if (path.empty() || path.size() >= sizeof address.sun_path || path.find('\0') != std::string::npos) {
        throw unreachable("the path is not one a Unix domain socket can have");
    }
    std::memcpy(address.sun_path, path.data(), path.size());
    auto sock = std::make_unique<Socket>(::socket(AF_UNIX, SOCK_STREAM, 0));
    if (sock->fd() < 0) {
        throw unreachable(os_error(errno));
    }
    const int flags = ::fcntl(sock->fd(), F_GETFL);
    if (flags < 0 || ::fcntl(sock->fd(), F_SETFL, flags | O_NONBLOCK) < 0 || ::fcntl(sock->fd(), F_SETFD, FD_CLOEXEC) < 0) {
        throw unreachable(os_error(errno));
    }
#ifdef SO_NOSIGPIPE
    const int no_sigpipe = 1;
    ::setsockopt(sock->fd(), SOL_SOCKET, SO_NOSIGPIPE, &no_sigpipe, sizeof no_sigpipe);
#endif
    if (::connect(sock->fd(), reinterpret_cast<const sockaddr*>(&address), sizeof address) != 0) {
        // A connect in progress, or one a signal broke off (it goes on by
        // itself), is waited for. Anything else is final: a listener whose
        // queue is full answers EAGAIN on Linux, which leaves this socket
        // unconnected, so it is a database that cannot be reached now, as
        // the Rust client says too.
        if (errno != EINPROGRESS && errno != EINTR) {
            throw unreachable(os_error(errno));
        }
        if (!wait_for(sock->fd(), POLLOUT, deadline)) {
            throw DbError(ErrorCode::Connection, "timed out connecting to the database at " + path);
        }
        int error = 0;
        socklen_t len = sizeof error;
        if (::getsockopt(sock->fd(), SOL_SOCKET, SO_ERROR, &error, &len) != 0) {
            error = errno;
        }
        if (error != 0) {
            throw unreachable(os_error(error));
        }
    }
    return sock;
}

}  // namespace

// ------------------------------------------------------------------- links

namespace detail {

/// Where a connection's bytes go: a socket, a socket under TLS, or a
/// Transport.
class Link {
public:
    virtual ~Link() = default;
    /// Writes all of `data`, or throws.
    virtual void send(const Bytes& data, Clock::time_point deadline) = 0;
    /// Reads exactly `n` bytes, or throws.
    virtual void read(std::uint8_t* into, std::size_t n, Clock::time_point deadline) = 0;
    virtual void close() noexcept = 0;
    virtual bool encrypted() const noexcept { return false; }
    /// Whether what is at the other end keeps the prepared statements it
    /// is sent, to be named again by number: a server does; the database
    /// held in this process (a Transport) keeps none, as the Rust client's
    /// connection to it never holds a statement back.
    virtual bool keeps_statements() const noexcept { return true; }
    /// Begins a serial transaction, its answer then read as a sent frame's
    /// is; false, having done nothing, if the link has none (a socket).
    virtual bool begin_serial(milliseconds lock_wait, Clock::time_point deadline) {
        (void)lock_wait;
        (void)deadline;
        return false;
    }
};

}  // namespace detail

namespace {

class PlainLink : public detail::Link {
public:
    explicit PlainLink(std::unique_ptr<Socket> sock) : sock_(std::move(sock)) {}

    void send(const Bytes& data, Clock::time_point deadline) override {
        std::size_t done = 0;
        while (done < data.size()) {
            // A peer that has gone is an error here, not a SIGPIPE that
            // ends the process.
            const ssize_t n = ::send(sock_->fd(), data.data() + done, data.size() - done, NO_SIGNAL);
            if (n > 0) {
                done += static_cast<std::size_t>(n);
            } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                if (!wait_for(sock_->fd(), POLLOUT, deadline)) {
                    throw lost("the request could not be sent in time");
                }
            } else if (n < 0 && errno != EINTR) {
                throw lost(os_error(errno));
            }
        }
    }

    void read(std::uint8_t* into, std::size_t n, Clock::time_point deadline) override {
        std::size_t done = 0;
        while (done < n) {
            const ssize_t got = ::recv(sock_->fd(), into + done, n - done, 0);
            if (got > 0) {
                done += static_cast<std::size_t>(got);
            } else if (got == 0) {
                throw lost("the server closed the connection");
            } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                if (!wait_for(sock_->fd(), POLLIN, deadline)) {
                    throw lost("no answer in time");
                }
            } else if (errno != EINTR) {
                throw lost(os_error(errno));
            }
        }
    }

    void close() noexcept override { sock_->close(); }

private:
    std::unique_ptr<Socket> sock_;
};

/// A `Transport` as the stream a connection writes and reads: each frame
/// sent is answered before `send` returns, and the answer is read from
/// here.
class TransportLink : public detail::Link {
public:
    explicit TransportLink(std::unique_ptr<Transport> transport) : transport_(std::move(transport)) {
        if (!transport_) {
            throw lost("the connector opened no connection");
        }
    }

    ~TransportLink() override { close(); }
    bool keeps_statements() const noexcept override { return false; }

    void send(const Bytes& data, Clock::time_point deadline) override {
        std::optional<milliseconds> timeout = left(deadline);
        Bytes answer;
        try {
            answer = transport_->call(data, timeout);
        } catch (const TimedOut&) {
            throw lost("no answer in time");
        } catch (const std::exception& e) {
            throw lost(e.what());
        }
        take(answer);
    }

    bool begin_serial(milliseconds lock_wait, Clock::time_point deadline) override {
        std::optional<Bytes> answer;
        try {
            answer = transport_->begin_serial(lock_wait, left(deadline));
        } catch (const TimedOut&) {
            throw lost("no answer in time");
        } catch (const std::exception& e) {
            throw lost(e.what());
        }
        if (!answer) {
            return false;
        }
        take(*answer);
        return true;
    }

    void read(std::uint8_t* into, std::size_t n, Clock::time_point) override {
        if (answer_.size() - read_ < n) {
            throw lost("the server closed the connection");
        }
        // An empty frame is read into nowhere: `into` may be null then,
        // which memcpy does not take even for nothing.
        if (n > 0) {
            std::memcpy(into, answer_.data() + read_, n);
            read_ += n;
        }
    }

    void close() noexcept override {
        if (!closed_) {
            closed_ = true;
            transport_->close();
        }
    }

private:
    /// What is left until `deadline`, as a transport is given it: none for no limit.
    static std::optional<milliseconds> left(Clock::time_point deadline) {
        if (deadline == Clock::time_point::max()) {
            return std::nullopt;
        }
        return milliseconds(poll_wait(deadline));
    }

    /// Puts `answer` after what was not read yet, to be read next.
    void take(const Bytes& answer) {
        answer_.erase(answer_.begin(), answer_.begin() + static_cast<std::ptrdiff_t>(read_));
        read_ = 0;
        answer_.insert(answer_.end(), answer.begin(), answer.end());
    }

    std::unique_ptr<Transport> transport_;
    Bytes answer_;
    std::size_t read_ = 0;
    bool closed_ = false;
};

}  // namespace

// --------------------------------------------------------------------- tls

#if HOIE_DATABASE_TLS

namespace detail {

class TlsContext {
public:
    explicit TlsContext(SSL_CTX* ctx) noexcept : ctx(ctx) {}
    TlsContext(const TlsContext&) = delete;
    TlsContext& operator=(const TlsContext&) = delete;
    ~TlsContext() {
        SSL_CTX_free(ctx);
        X509_free(pinned);
    }
    SSL_CTX* ctx;
    /// For `Tls::cert`: the certificate the server must present, byte
    /// for byte.
    X509* pinned = nullptr;
};

}  // namespace detail

namespace {

/// The reason OpenSSL gave for its last error, and its queue emptied.
std::string openssl_error(const std::string& otherwise) {
    std::string why;
    unsigned long code;
    while ((code = ERR_get_error()) != 0) {
        char buf[256];
        ERR_error_string_n(code, buf, sizeof buf);
        if (why.empty()) {
            why = buf;
        }
    }
    return why.empty() ? otherwise : why;
}

// OpenSSL's own socket BIO writes with write(2), which raises SIGPIPE when
// the peer has gone and ends a process that has not set that signal aside.
// This BIO is the same socket written with send(2) as the plain connection
// writes it, so that a lost server is an error returned, as it is without
// TLS. It holds the Socket, not its descriptor, so that once the
// connection is closed it reads and writes nothing, rather than whatever
// another connection was given that descriptor for.

int bio_write(BIO* bio, const char* data, int len) {
    const int fd = static_cast<const Socket*>(BIO_get_data(bio))->fd();
    BIO_clear_retry_flags(bio);
    const ssize_t n = ::send(fd, data, static_cast<std::size_t>(len), NO_SIGNAL);
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) {
        BIO_set_retry_write(bio);
    }
    return static_cast<int>(n);
}

int bio_read(BIO* bio, char* into, int len) {
    const int fd = static_cast<const Socket*>(BIO_get_data(bio))->fd();
    BIO_clear_retry_flags(bio);
    const ssize_t n = ::recv(fd, into, static_cast<std::size_t>(len), 0);
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) {
        BIO_set_retry_read(bio);
    }
    return static_cast<int>(n);
}

long bio_ctrl(BIO*, int command, long, void*) {
    // A socket has nothing buffered to flush; every other question is
    // answered "not supported", as OpenSSL's own socket BIO answers most.
    return command == BIO_CTRL_FLUSH ? 1 : 0;
}

int bio_create(BIO* bio) {
    BIO_set_init(bio, 1);
    return 1;
}

BIO_METHOD* socket_method() {
    // Made once, for the life of the process, as OpenSSL's own are.
    static BIO_METHOD* method = [] {
        BIO_METHOD* m = BIO_meth_new(BIO_get_new_index() | BIO_TYPE_SOURCE_SINK, "hoie database socket");
        if (m != nullptr) {
            BIO_meth_set_write(m, bio_write);
            BIO_meth_set_read(m, bio_read);
            BIO_meth_set_ctrl(m, bio_ctrl);
            BIO_meth_set_create(m, bio_create);
        }
        return m;
    }();
    return method;
}

/// Whether OpenSSL's error is the stream ending in the middle of a record,
/// which OpenSSL 3 reports so and earlier versions as a bare end.
bool unexpected_eof(unsigned long reason) {
#ifdef SSL_R_UNEXPECTED_EOF_WHILE_READING
    return ERR_GET_LIB(reason) == ERR_LIB_SSL && ERR_GET_REASON(reason) == SSL_R_UNEXPECTED_EOF_WHILE_READING;
#else
    static_cast<void>(reason);
    return false;
#endif
}

bool is_address(const std::string& name) {
    in6_addr v6;
    in_addr v4;
    return ::inet_pton(AF_INET, name.c_str(), &v4) == 1 || ::inet_pton(AF_INET6, name.c_str(), &v6) == 1;
}

class TlsLink : public detail::Link {
public:
    TlsLink(std::unique_ptr<Socket> sock, std::shared_ptr<const detail::TlsContext> context, const std::string& name, const std::string& where,
            Clock::time_point deadline)
        : sock_(std::move(sock)), context_(std::move(context)) {
        const auto failed = [&](const std::string& why) { return DbError(ErrorCode::Connection, "the TLS handshake with the database at " + where + " failed: " + why); };
        ERR_clear_error();
        ssl_.reset(SSL_new(context_->ctx));
        BIO_METHOD* method = socket_method();
        BIO* bio = method != nullptr ? BIO_new(method) : nullptr;
        if (!ssl_ || bio == nullptr) {
            BIO_free(bio);
            throw failed(openssl_error("out of memory"));
        }
        BIO_set_data(bio, sock_.get());
        // The SSL owns the BIO from here, and frees it with itself.
        SSL_set_bio(ssl_.get(), bio, bio);
        // The certificate must be for the name, or for the address, as the
        // Rust client (webpki) has it: in its subject alternative names
        // alone, never its common name, and with a wildcard only as a whole
        // first label (`*.example.test`, never `d*.example.test`).
        SSL_set_hostflags(ssl_.get(), X509_CHECK_FLAG_NEVER_CHECK_SUBJECT | X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS);
        bool named;
        if (is_address(name)) {
            named = X509_VERIFY_PARAM_set1_ip_asc(SSL_get0_param(ssl_.get()), name.c_str()) == 1;
        } else {
            named = SSL_set1_host(ssl_.get(), name.c_str()) == 1 && SSL_set_tlsext_host_name(ssl_.get(), name.c_str()) == 1;
        }
        if (!named) {
            throw failed(openssl_error("the name " + name + " cannot be checked"));
        }
        for (;;) {
            errno = 0;
            const int r = SSL_connect(ssl_.get());
            if (r == 1) {
                break;
            }
            const int error = SSL_get_error(ssl_.get(), r);
            const int saved = errno;
            if (error == SSL_ERROR_WANT_READ || error == SSL_ERROR_WANT_WRITE) {
                if (!wait_for(sock_->fd(), error == SSL_ERROR_WANT_READ ? POLLIN : POLLOUT, deadline)) {
                    throw failed("no answer in time");
                }
                continue;
            }
            const long verified = SSL_get_verify_result(ssl_.get());
            if (verified != X509_V_OK) {
                ERR_clear_error();
                throw failed(X509_verify_cert_error_string(verified));
            }
            const unsigned long reason = ERR_peek_error();
            const bool eof = (error == SSL_ERROR_SYSCALL && (saved == 0 || saved == ECONNRESET || saved == EPIPE)) ||
                             error == SSL_ERROR_ZERO_RETURN || unexpected_eof(reason);
            if (eof) {
                // A server that does not serve TLS takes the handshake for
                // a frame too large to be a greeting, and closes.
                ERR_clear_error();
                throw failed((saved != 0 ? os_error(saved) : std::string("unexpected end of the stream")) +
                             ": the server closed the connection, as one that does not serve TLS does");
            }
            throw failed(openssl_error(saved != 0 ? os_error(saved) : "the server's answer is not TLS"));
        }
    }

    void send(const Bytes& data, Clock::time_point deadline) override {
        std::size_t done = 0;
        while (done < data.size()) {
            const int piece = static_cast<int>(std::min<std::size_t>(data.size() - done, INT_MAX));
            std::size_t written = 0;
            ERR_clear_error();
            errno = 0;
            const int r = SSL_write_ex(ssl_.get(), data.data() + done, static_cast<std::size_t>(piece), &written);
            if (r == 1) {
                done += written;
                continue;
            }
            step(SSL_get_error(ssl_.get(), r), deadline, "the request could not be sent in time");
        }
    }

    void read(std::uint8_t* into, std::size_t n, Clock::time_point deadline) override {
        std::size_t done = 0;
        while (done < n) {
            std::size_t got = 0;
            ERR_clear_error();
            errno = 0;
            const int r = SSL_read_ex(ssl_.get(), into + done, n - done, &got);
            if (r == 1) {
                done += got;
                continue;
            }
            const int error = SSL_get_error(ssl_.get(), r);
            if (error == SSL_ERROR_ZERO_RETURN) {
                throw lost("the server closed the connection");
            }
            step(error, deadline, "no answer in time");
        }
    }

    void close() noexcept override { sock_->close(); }
    bool encrypted() const noexcept override { return true; }

private:
    /// After a read or write that did not complete: waits for the socket,
    /// or throws what went wrong.
    void step(int error, Clock::time_point deadline, const char* late) {
        const int saved = errno;
        if (error == SSL_ERROR_WANT_READ || error == SSL_ERROR_WANT_WRITE) {
            if (!wait_for(sock_->fd(), error == SSL_ERROR_WANT_READ ? POLLIN : POLLOUT, deadline)) {
                throw lost(late);
            }
            return;
        }
        if ((error == SSL_ERROR_SYSCALL && saved == 0 && ERR_peek_error() == 0) || unexpected_eof(ERR_peek_error())) {
            ERR_clear_error();
            throw lost("the server closed the connection");
        }
        throw lost(openssl_error(saved != 0 ? os_error(saved) : "TLS failed"));
    }

    std::unique_ptr<Socket> sock_;
    std::shared_ptr<const detail::TlsContext> context_;
    std::unique_ptr<SSL, decltype(&SSL_free)> ssl_{nullptr, &SSL_free};
};

/// The DER encoding of a certificate; empty if it has none.
std::vector<unsigned char> der_of(X509* certificate) {
    const int len = i2d_X509(certificate, nullptr);
    if (len <= 0) {
        return {};
    }
    std::vector<unsigned char> out(static_cast<std::size_t>(len));
    unsigned char* at = out.data();
    i2d_X509(certificate, &at);
    return out;
}

using Certificate = std::unique_ptr<X509, decltype(&X509_free)>;

/// The certificates of a PEM file, in order, read as the Rust client reads
/// them: its CERTIFICATE blocks alone, whatever else the file holds (the
/// server's private key, say). A file that cannot be read, a block that is
/// not PEM, a certificate that cannot be read, or no certificate at all
/// is a `Connection` error.
std::vector<Certificate> certificates_of(const std::string& path) {
    const auto refused = [&](const std::string& fallback) { return DbError(ErrorCode::Connection, "TLS cannot be set up: " + path + ": " + openssl_error(fallback)); };
    ERR_clear_error();
    std::unique_ptr<BIO, decltype(&BIO_free)> in(BIO_new_file(path.c_str(), "r"), &BIO_free);
    if (!in) {
        throw refused("the file cannot be read");
    }
    std::vector<Certificate> certificates;
    for (;;) {
        char* name = nullptr;
        char* header = nullptr;
        unsigned char* data = nullptr;
        long length = 0;
        if (PEM_read_bio(in.get(), &name, &header, &data, &length) != 1) {
            const unsigned long last = ERR_peek_last_error();
            if (ERR_GET_LIB(last) == ERR_LIB_PEM && ERR_GET_REASON(last) == PEM_R_NO_START_LINE) {
                // No block after the last one.
                ERR_clear_error();
                break;
            }
            throw refused("the file is not PEM");
        }
        const bool certificate = std::strcmp(name, PEM_STRING_X509) == 0;
        X509* read = nullptr;
        if (certificate) {
            const unsigned char* at = data;
            read = d2i_X509(nullptr, &at, length);
            if (read != nullptr && at != data + length) {
                // Bytes after the certificate, which the Rust client
                // refuses: the block is not a certificate alone.
                X509_free(read);
                read = nullptr;
            }
        }
        OPENSSL_free(name);
        OPENSSL_free(header);
        OPENSSL_free(data);
        if (certificate) {
            if (read == nullptr) {
                throw refused("a certificate in the file cannot be read");
            }
            certificates.emplace_back(read, &X509_free);
        }
    }
    if (certificates.empty()) {
        throw DbError(ErrorCode::Connection, "TLS cannot be set up: " + path + " holds no certificate");
    }
    return certificates;
}

/// Whether a certificate is its own issuer, as webpki takes a trust anchor
/// to be one: its issuer is its subject, and its own key signed it. Its
/// key usage is not looked at, as webpki does not look at an anchor's.
bool own_issuer(X509* certificate) {
    EVP_PKEY* key = X509_get0_pubkey(certificate);
    const bool own = X509_NAME_cmp(X509_get_subject_name(certificate), X509_get_issuer_name(certificate)) == 0 && key != nullptr &&
                     X509_verify(certificate, key) == 1;
    ERR_clear_error();
    return own;
}

/// Whether a certificate is one of those in a store, byte for byte.
bool in_store(X509_STORE* store, X509* certificate) {
    STACK_OF(X509_OBJECT)* objects = X509_STORE_get0_objects(store);
    for (int i = 0; i < sk_X509_OBJECT_num(objects); ++i) {
        X509* held = X509_OBJECT_get0_X509(sk_X509_OBJECT_value(objects, i));
        if (held != nullptr && X509_cmp(held, certificate) == 0) {
            return true;
        }
    }
    return false;
}

/// Bytes in hexadecimal.
std::string hex(const unsigned char* from, const unsigned char* to) {
    static const char digits[] = "0123456789abcdef";
    std::string written;
    for (; from != to; ++from) {
        written += digits[*from >> 4];
        written += digits[*from & 0x0f];
    }
    return written;
}

/// The contents of an AlgorithmIdentifier as it is encoded (what follows
/// its SEQUENCE's tag and length), in hexadecimal; empty if it has none.
std::string algorithm_of(const X509_ALGOR* algorithm) {
    unsigned char* der = nullptr;
    const int length = algorithm != nullptr ? i2d_X509_ALGOR(const_cast<X509_ALGOR*>(algorithm), &der) : 0;
    std::string id;
    if (length >= 2) {
        // The tag, then the length: in one byte, or in the bytes the first names.
        const int header = 2 + ((der[1] & 0x80) != 0 ? (der[1] & 0x7f) : 0);
        id = hex(der + header, der + length);
    }
    OPENSSL_free(der);
    return id;
}

/// The signatures the Rust client (webpki with ring) verifies on a
/// certificate, as their AlgorithmIdentifiers are encoded, and nothing
/// else (rustls' SUPPORTED_SIG_ALGS, with rustls-pki-types' alg_id): RSA
/// PKCS#1 with SHA-256, -384 and -512 (with NULL parameters, or none),
/// RSA-PSS with the same (MGF1 of the same hash, salt as long as the
/// hash), ECDSA with SHA-256 and -384, and Ed25519.
bool signature_rust_takes(X509* certificate) {
    static const char* const taken[] = {
        "06092a864886f70d01010b0500",
        "06092a864886f70d01010c0500",
        "06092a864886f70d01010d0500",
        "06092a864886f70d01010b",
        "06092a864886f70d01010c",
        "06092a864886f70d01010d",
        "06092a864886f70d01010a3034a00f300d06096086480165030402010500a11c301a06092a864886f70d010108300d06096086480165030402010500a203020120",
        "06092a864886f70d01010a3034a00f300d06096086480165030402020500a11c301a06092a864886f70d010108300d06096086480165030402020500a203020130",
        "06092a864886f70d01010a3034a00f300d06096086480165030402030500a11c301a06092a864886f70d010108300d06096086480165030402030500a203020140",
        "06082a8648ce3d040302",
        "06082a8648ce3d040303",
        "06032b6570",
    };
    const X509_ALGOR* algorithm = nullptr;
    X509_get0_signature(nullptr, &algorithm, certificate);
    const std::string id = algorithm_of(algorithm);
    return std::any_of(std::begin(taken), std::end(taken), [&](const char* one) { return id == one; });
}

/// The public exponent of an RSA key as it is encoded (an RSAPublicKey:
/// the modulus, then the exponent), or 0 if it is not one of 64 bits or
/// fewer and positive, or the key is not written as ring reads it: both
/// INTEGERs non-empty, without a needless leading zero (which OpenSSL's
/// reading of the sequence refuses, where its reading of the key takes it),
/// and neither negative (which OpenSSL takes of a modulus), with nothing
/// after the sequence (which OpenSSL's reading of the sequence leaves
/// unread).
std::uint64_t exponent_of(const unsigned char* key, int length) {
    const unsigned char* const start = key;
    STACK_OF(ASN1_TYPE)* parts = d2i_ASN1_SEQUENCE_ANY(nullptr, &key, length);
    std::uint64_t exponent = 0;
    if (parts != nullptr && key == start + length && sk_ASN1_TYPE_num(parts) == 2) {
        const ASN1_TYPE* modulus = sk_ASN1_TYPE_value(parts, 0);
        const ASN1_TYPE* part = sk_ASN1_TYPE_value(parts, 1);
        if (modulus->type != V_ASN1_INTEGER || ASN1_STRING_type(modulus->value.integer) != V_ASN1_INTEGER || part->type != V_ASN1_INTEGER ||
            ASN1_INTEGER_get_uint64(&exponent, part->value.integer) != 1) {
            exponent = 0;
        }
    }
    sk_ASN1_TYPE_pop_free(parts, ASN1_TYPE_free);
    ERR_clear_error();
    return exponent;
}

/// Whether the Rust client verifies a signature with a certificate's key,
/// as ring reads it: RSA (rsaEncryption) of 2048 to 8192 bits with an odd
/// public exponent of 3 to 2^33 - 1, ECDSA on P-256 or P-384 (by a named
/// curve) with its point uncompressed, or Ed25519.
bool key_rust_takes(X509* certificate) {
    X509_ALGOR* algorithm = nullptr;
    const unsigned char* point = nullptr;
    int length = 0;
    X509_PUBKEY* key = X509_get_X509_PUBKEY(certificate);
    if (key == nullptr || X509_PUBKEY_get0_param(nullptr, &point, &length, &algorithm, key) != 1) {
        return false;
    }
    const std::string id = algorithm_of(algorithm);
    if (id == "06092a864886f70d0101010500") {
        EVP_PKEY* rsa = X509_get0_pubkey(certificate);
        const int bits = rsa != nullptr ? EVP_PKEY_bits(rsa) : 0;
        ERR_clear_error();
        const std::uint64_t exponent = exponent_of(point, length);
        return bits >= 2048 && bits <= 8192 && exponent % 2 == 1 && exponent >= 3 && exponent <= (std::uint64_t{1} << 33) - 1;
    }
    // An EC point: 0x04, then both coordinates in full.
    const bool uncompressed = length > 0 && point[0] == 0x04;
    if (id == "06072a8648ce3d020106082a8648ce3d030107") {
        return uncompressed && length == 65;
    }
    if (id == "06072a8648ce3d020106052b81040022") {
        return uncompressed && length == 97;
    }
    return id == "06032b6570";
}

/// Whether a certificate's key is one the Rust client (webpki) refuses
/// wherever it is in a chain, the anchor included (verify_cert.rs
/// DISTRUSTED_SPKIS, eMudhra's G3 authorities): by the SHA-256 of its
/// whole SubjectPublicKeyInfo.
bool distrusted(X509* certificate) {
    static const char* const keys[] = {
        "ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
        "49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
        "e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
        "5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
        "ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
        "92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
        "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
        "63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8",
    };
    unsigned char* der = nullptr;
    const int length = i2d_X509_PUBKEY(X509_get_X509_PUBKEY(certificate), &der);
    unsigned char digest[EVP_MAX_MD_SIZE];
    unsigned int size = 0;
    const bool hashed = length > 0 && EVP_Digest(der, static_cast<std::size_t>(length), digest, &size, EVP_sha256(), nullptr) == 1;
    OPENSSL_free(der);
    ERR_clear_error();
    const std::string hash = hashed ? hex(digest, digest + size) : std::string();
    return std::any_of(std::begin(keys), std::end(keys), [&](const char* one) { return hash == one; });
}

/// Whether every critical extension of a certificate is one the Rust
/// client (webpki) reads: key usage, subject alternative name, basic
/// constraints, name constraints, CRL distribution points and extended
/// key usage. OpenSSL reads more (certificate policies, say).
bool critical_extensions_rust_reads(X509* certificate) {
    for (int i = 0; i < X509_get_ext_count(certificate); ++i) {
        X509_EXTENSION* extension = X509_get_ext(certificate, i);
        if (X509_EXTENSION_get_critical(extension) == 0) {
            continue;
        }
        switch (OBJ_obj2nid(X509_EXTENSION_get_object(extension))) {
            case NID_key_usage:
            case NID_subject_alt_name:
            case NID_basic_constraints:
            case NID_name_constraints:
            case NID_crl_distribution_points:
            case NID_ext_key_usage:
                break;
            default:
                return false;
        }
    }
    return true;
}

/// What the Rust client (webpki) asks of a chain that OpenSSL verified,
/// beyond what OpenSSL asks: X509_V_OK, or why the chain is refused. Its
/// top is the anchor, which webpki takes as it is (but for the key, which
/// verifies the signature below it, and is no key webpki distrusts, as no
/// key of the chain may be); every certificate below it is asked
/// the rest. One certificate alone is the anchor and the server's own at
/// once, and asked both: it must be its own issuer, and, as webpki holds
/// it to its own name constraints and OpenSSL does not, it may have none.
int as_rust_reads(STACK_OF(X509)* chain) {
    const int length = chain != nullptr ? sk_X509_num(chain) : 0;
    if (length == 0) {
        return X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY;
    }
    // At most six authorities between the server's certificate and the
    // one trusted, as webpki goes no further.
    if (length > 8) {
        return X509_V_ERR_CERT_CHAIN_TOO_LONG;
    }
    const int below = length > 1 ? length - 1 : 1;
    if (length == 1) {
        X509* alone = sk_X509_value(chain, 0);
        if (!own_issuer(alone)) {
            return X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY;
        }
        if (X509_get_ext_by_NID(alone, NID_name_constraints, -1) >= 0) {
            return X509_V_ERR_UNSUPPORTED_CONSTRAINT_TYPE;
        }
    }
    for (int i = 0; i < length; ++i) {
        X509* certificate = sk_X509_value(chain, i);
        if (distrusted(certificate)) {
            return X509_V_ERR_CERT_REJECTED;
        }
        // Every key verifies a signature: the server's that of the handshake.
        if (!key_rust_takes(certificate)) {
            return i == 0 ? X509_V_ERR_EE_KEY_TOO_SMALL : X509_V_ERR_CA_KEY_TOO_SMALL;
        }
        if (i >= below) {
            continue;
        }
        if (X509_get_version(certificate) != 2) {
            return X509_V_ERR_APPLICATION_VERIFICATION;
        }
        if (!signature_rust_takes(certificate)) {
            return X509_V_ERR_CA_MD_TOO_WEAK;
        }
        if (!critical_extensions_rust_reads(certificate)) {
            return X509_V_ERR_UNHANDLED_CRITICAL_EXTENSION;
        }
        // An extended key usage, where there is one, lists the server's
        // use itself: Server Gated Cryptography, which OpenSSL takes for
        // it, is not it. None at all is all of them.
        if ((X509_get_extended_key_usage(certificate) & XKU_SSL_SERVER) == 0) {
            return X509_V_ERR_INVALID_PURPOSE;
        }
        const bool authority = (X509_get_extension_flags(certificate) & EXFLAG_CA) != 0;
        if (i == 0 && authority) {
            // An authority is not the server.
            return X509_V_ERR_INVALID_PURPOSE;
        }
        if (i > 0) {
            // Only basic constraints make an authority (OpenSSL 1.1.1 takes
            // a key usage for signing certificates alone), and its path
            // length counts every authority below it (OpenSSL passes over
            // those whose issuer is their subject).
            if (!authority) {
                return X509_V_ERR_INVALID_CA;
            }
            const long most = X509_get_pathlen(certificate);
            if (most >= 0 && i - 1 > most) {
                return X509_V_ERR_PATH_LENGTH_EXCEEDED;
            }
        }
    }
    return X509_V_OK;
}

/// OpenSSL's verification with what the Rust client asks beyond it
/// (as_rust_reads), for `tls=on`, once the whole chain is verified.
int as_rust(int verified, X509_STORE_CTX* store) {
    if (verified == 1 && X509_STORE_CTX_get_error_depth(store) == 0) {
        const int refused = as_rust_reads(X509_STORE_CTX_get0_chain(store));
        if (refused != X509_V_OK) {
            X509_STORE_CTX_set_error(store, refused);
            return 0;
        }
    }
    return verified;
}

/// OpenSSL's verification, for `Tls::ca`, with each certificate of the
/// file trusted only as the issuer of one in the chain, as the Rust client
/// (webpki) trusts it. With X509_V_FLAG_PARTIAL_CHAIN, OpenSSL also takes
/// the server's own certificate found in the file as trusted by itself,
/// whether its chain is then that certificate alone or that certificate
/// and the authorities the server sent after it, none of them in the
/// file. So the chain is taken only if its top is a certificate of the
/// file, and, when that top is the server's own certificate, only if it
/// is its own issuer (as_rust_reads): else nothing in the file issued it.
int as_issuers(int verified, X509_STORE_CTX* store) {
    if (verified == 1 && X509_STORE_CTX_get_error_depth(store) == 0) {
        STACK_OF(X509)* chain = X509_STORE_CTX_get0_chain(store);
        const int length = chain != nullptr ? sk_X509_num(chain) : 0;
        X509* top = length > 0 ? sk_X509_value(chain, length - 1) : nullptr;
        if (top == nullptr || !in_store(X509_STORE_CTX_get0_store(store), top)) {
            X509_STORE_CTX_set_error(store, X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY);
            return 0;
        }
    }
    return as_rust(verified, store);
}

/// In place of OpenSSL's verification, for `Tls::cert`: the server's
/// certificate must be the one given, byte for byte. Nobody's signature
/// on it, its names and its dates are not looked at. That the server
/// holds its key is still proved, by the handshake's own signature,
/// which OpenSSL checks against the certificate whatever is said here.
int exactly(X509_STORE_CTX* store, void* pinned) {
    X509* presented = X509_STORE_CTX_get0_cert(store);
    if (presented != nullptr && der_of(presented) == der_of(static_cast<X509*>(pinned))) {
        X509_STORE_CTX_set_error(store, X509_V_OK);
        return 1;
    }
    X509_STORE_CTX_set_error(store, X509_V_ERR_APPLICATION_VERIFICATION);
    return 0;
}

}  // namespace

namespace detail {

int chain_refusal(const std::vector<Bytes>& chain) {
    STACK_OF(X509)* certificates = sk_X509_new_null();
    int refused = X509_V_ERR_UNSPECIFIED;
    bool read = certificates != nullptr;
    for (const Bytes& der : chain) {
        const unsigned char* at = der.data();
        X509* certificate = read ? d2i_X509(nullptr, &at, static_cast<long>(der.size())) : nullptr;
        if (certificate == nullptr || sk_X509_push(certificates, certificate) == 0) {
            X509_free(certificate);
            read = false;
        }
    }
    if (read) {
        refused = as_rust_reads(certificates);
    }
    sk_X509_pop_free(certificates, X509_free);
    ERR_clear_error();
    return refused;
}

}  // namespace detail

bool built_with_tls() noexcept {
    return true;
}

std::shared_ptr<const detail::TlsContext> tls_context(const Tls& tls) {
    if (tls.ca && tls.cert) {
        throw DbError(ErrorCode::Connection, "TLS cannot be set up: give one of a file of authorities (ca) and the server's certificate (cert), not both");
    }
    const std::optional<std::string>& file = tls.cert ? tls.cert : tls.ca;
    const std::string where = file ? *file + ": " : "";
    const auto refused = [&](const std::string& fallback) { return DbError(ErrorCode::Connection, "TLS cannot be set up: " + where + openssl_error(fallback)); };
    ERR_clear_error();
    // This kind of context verifies the certificate and its name, and
    // trusts no authority until it is given one.
    SSL_CTX* ctx = SSL_CTX_new(TLS_client_method());
    if (ctx == nullptr) {
        throw refused("out of memory");
    }
    auto context = std::make_shared<detail::TlsContext>(ctx);
    SSL_CTX_set_verify(ctx, SSL_VERIFY_PEER, nullptr);
    // The server speaks TLS 1.3 and nothing older.
    if (SSL_CTX_set_min_proto_version(ctx, TLS1_3_VERSION) != 1) {
        throw refused("TLS 1.3 is not available");
    }
    if (tls.cert) {
        // The first certificate of the file, whatever comes before or
        // after it.
        context->pinned = certificates_of(*tls.cert).front().release();
        SSL_CTX_set_cert_verify_callback(ctx, exactly, context->pinned);
        return context;
    }
    if (!tls.ca) {
        if (SSL_CTX_set_default_verify_paths(ctx) != 1) {
            throw refused("the system's certificate authorities cannot be read");
        }
        SSL_CTX_set_verify(ctx, SSL_VERIFY_PEER, as_rust);
        return context;
    }
    X509_STORE* store = SSL_CTX_get_cert_store(ctx);
    for (const Certificate& certificate : certificates_of(*tls.ca)) {
        if (X509_STORE_add_cert(store, certificate.get()) != 1) {
            throw refused("a certificate of the file cannot be trusted");
        }
    }
    // Every certificate in the file is trusted as an issuer, as the Rust
    // client trusts it: an authority that is itself signed by another (an
    // intermediate) ends the chain, and the one above it need not be
    // there; the server's own certificate is trusted only if it is its
    // own issuer (as_issuers).
    if (X509_VERIFY_PARAM_set_flags(SSL_CTX_get0_param(ctx), X509_V_FLAG_PARTIAL_CHAIN) != 1) {
        throw refused("the authorities cannot be set up");
    }
    SSL_CTX_set_verify(ctx, SSL_VERIFY_PEER, as_issuers);
    return context;
}

#else

namespace detail {
class TlsContext {};
}  // namespace detail

bool built_with_tls() noexcept {
    return false;
}

std::shared_ptr<const detail::TlsContext> tls_context(const Tls&) {
    throw DbError(ErrorCode::Connection,
                  "TLS cannot be set up: this build of the client has no TLS (it was built without OpenSSL), and a connection that asks for TLS is not "
                  "made in the clear instead");
}

#endif

// -------------------------------------------------------------- connection

namespace {

std::unique_ptr<detail::Link> open_link(const Config& config, std::shared_ptr<const detail::TlsContext> context, const Connector* connector) {
    if (connector != nullptr && *connector) {
        return std::make_unique<TransportLink>((*connector)());
    }
    if (config.socket) {
        if (config.tls) {
            throw DbError(ErrorCode::InvalidRequest, "a Unix domain socket is not encrypted: configure a socket or TLS, not both");
        }
        return std::make_unique<PlainLink>(open_unix(*config.socket, after(config.connect_timeout)));
    }
    const std::string where = config.host + ":" + std::to_string(config.port);
    std::string host = config.host;
    if (host.size() >= 2 && host.front() == '[' && host.back() == ']') {
        host = host.substr(1, host.size() - 2);
    }
    if (config.tls && !context) {
        context = tls_context(*config.tls);
    }
    // An empty name (no host, the URL's host `[]`, or an empty tls_name)
    // is no name a certificate can be for: refused before anything is
    // dialed, as the Rust client refuses it, and not left to OpenSSL,
    // which refuses it only once the server is dialed, as a name it
    // cannot send.
    if (config.tls && config.tls->name.value_or(host).empty()) {
        throw DbError(ErrorCode::Connection, "TLS cannot be set up: \"\" is not a name a certificate can be for");
    }
    const Clock::time_point deadline = after(config.connect_timeout);
    std::unique_ptr<Socket> sock = open_socket(host, config.port, where, deadline);
    if (!config.tls) {
        return std::make_unique<PlainLink>(std::move(sock));
    }
#if HOIE_DATABASE_TLS
    // Nothing is sent before the server is known to be the server: the
    // greeting carries the password.
    return std::make_unique<TlsLink>(std::move(sock), std::move(context), config.tls->name.value_or(host), where, deadline);
#else
    // tls_context refused above; this is not reached.
    throw DbError(ErrorCode::Connection, "TLS cannot be set up: this build of the client has no TLS");
#endif
}

std::string greeting_database(const Config& config) {
    return config.role ? config.database + ROLE_SEPARATOR + *config.role : config.database;
}

}  // namespace

Conn::Conn(const Config& config, std::shared_ptr<const detail::TlsContext> context, const Connector* connector) {
    if (config.connect_timeout.count() < 0 || config.statement_timeout.count() < 0 || config.lock_wait.count() < 0) {
        throw DbError(ErrorCode::InvalidRequest, "a time in the configuration is negative");
    }
    statement_timeout_ms_ = static_cast<std::uint64_t>(config.statement_timeout.count());
    // The server enforces the statement's deadline and answers with an
    // error; this outer limit only catches a server gone silent.
    if (config.statement_timeout.count() == 0) {
        patience_ = std::chrono::hours(24);
    } else {
        const std::int64_t most = std::numeric_limits<std::int64_t>::max();
        std::int64_t sum = config.statement_timeout.count();
        for (std::int64_t more : {config.lock_wait.count(), std::int64_t{10'000}}) {
            sum = sum > most - more ? most : sum + more;
        }
        patience_ = milliseconds(sum);
    }
    last_used_ = Clock::now();
    link_ = open_link(config, std::move(context), connector);
    try {
        codec::request::Hello hello;
        hello.database = greeting_database(config);
        hello.password = config.password;
        hello.client = config.name;
        const codec::Response answer = exchange(hello, after(config.connect_timeout));
        const auto* welcome = std::get_if<codec::response::Hello>(&answer);
        if (welcome == nullptr) {
            throw lost("unexpected answer to the greeting");
        }
        const std::string_view server = welcome->server;
        sharded_ = server.size() >= SHARDED.size() && server.substr(server.size() - SHARDED.size()) == SHARDED;
    } catch (...) {
        close();
        throw;
    }
}

Conn::~Conn() {
    close();
}

void Conn::close() noexcept {
    broken_ = true;
    if (link_) {
        link_->close();
    }
}

bool Conn::encrypted() const noexcept {
    return link_ && link_->encrypted();
}

void Conn::send(const codec::Request& request, std::optional<Clock::time_point> deadline) {
    // Until the frame is on its way, nothing of the request has left.
    unsent_ = true;
    Bytes payload = codec::encode_request(request, statement_timeout_ms_);
    if (payload.size() > codec::MAX_FRAME) {
        throw DbError(ErrorCode::InvalidRequest,
                      "a request of " + std::to_string(payload.size()) + " bytes is larger than the " + std::to_string(codec::MAX_FRAME) + " allowed");
    }
    if (broken_) {
        // An earlier call that was abandoned midway left its answer unread:
        // the next answer read would be that one.
        throw lost("an earlier request on this connection was abandoned before its answer was read");
    }
    unsent_ = false;
    broken_ = true;
    Bytes frame;
    frame.reserve(4 + payload.size());
    const auto len = static_cast<std::uint32_t>(payload.size());
    for (int i = 0; i < 4; ++i) {
        frame.push_back(static_cast<std::uint8_t>((len >> (8 * i)) & 0xFF));
    }
    frame.insert(frame.end(), payload.begin(), payload.end());
    link_->send(frame, deadline.value_or(after(patience_)));
}

codec::Response Conn::receive(std::optional<Clock::time_point> deadline) {
    const Clock::time_point until = deadline.value_or(after(patience_));
    std::uint8_t head[4];
    link_->read(head, 4, until);
    const std::uint32_t length = static_cast<std::uint32_t>(head[0]) | (static_cast<std::uint32_t>(head[1]) << 8) |
                                 (static_cast<std::uint32_t>(head[2]) << 16) | (static_cast<std::uint32_t>(head[3]) << 24);
    if (length > codec::MAX_FRAME) {
        throw lost("the server sent a frame larger than allowed");
    }
    Bytes payload(length);
    link_->read(payload.data(), length, until);
    try {
        return codec::decode_response(payload);
    } catch (const ProtocolError& e) {
        throw lost(e.message());
    }
}

void Conn::settle() {
    broken_ = false;
    last_used_ = Clock::now();
}

void Conn::settle(const DbError& answered) {
    settle();
    if (answered.code() == ErrorCode::Unavailable) {
        gone_ = true;
    }
}

codec::Response Conn::answer(Clock::time_point deadline) {
    std::optional<codec::RowSet> merged;
    for (;;) {
        codec::Response response = receive(deadline);
        if (auto* rows = std::get_if<codec::response::Rows>(&response)) {
            if (merged) {
                // A result in several frames: the first frame's head, every
                // frame's rows.
                for (auto& row : rows->rows.rows) {
                    merged->rows.push_back(std::move(row));
                }
            } else {
                merged = std::move(rows->rows);
            }
            if (rows->more) {
                continue;
            }
            return codec::response::Rows{std::move(*merged), false};
        }
        if (auto* error = std::get_if<codec::response::Error>(&response)) {
            settle(error->error);
            throw error->error;
        }
        return response;
    }
}

codec::Response Conn::exchange(const codec::Request& request, Clock::time_point deadline) {
    send(request, deadline);
    codec::Response response = answer(deadline);
    settle();
    return response;
}

std::vector<codec::Response> Conn::exchange_batch(const codec::Request& request, std::size_t statements, Clock::time_point deadline) {
    send(request, deadline);
    std::vector<codec::Response> answers;
    answers.reserve(statements);
    // A batch that failed is answered with its error and nothing else,
    // which `answer` throws.
    for (std::size_t i = 0; i < statements; ++i) {
        answers.push_back(answer(deadline));
    }
    settle();
    return answers;
}

namespace {

/// How many statements a connection remembers having sent the server to
/// keep before it forgets them all and sends each again when next used.
/// The server keeps 256, and says so when asked for one it let go.
constexpr std::size_t REMEMBERED_STATEMENTS = 4 * 256;

/// Calls `f` with each prepared statement a request holds: itself, a
/// transaction's first statement, an explained one, the statements of a
/// batch.
template <class F>
void each_prepared(const codec::Request& request, F&& f) {
    if (const auto* prepared = std::get_if<codec::request::Prepared>(&request)) {
        f(*prepared);
    } else if (const auto* begin = std::get_if<codec::request::BeginWith>(&request)) {
        if (begin->statement) each_prepared(begin->statement->request, f);
    } else if (const auto* shard = std::get_if<codec::request::Shard>(&request)) {
        const auto* begin_with = std::get_if<codec::request::Shard::BeginWith>(&shard->asked);
        if (begin_with != nullptr && begin_with->statement) each_prepared(begin_with->statement->request, f);
    } else if (const auto* explain = std::get_if<codec::request::Explain>(&request)) {
        if (explain->statement) each_prepared(explain->statement->request, f);
    } else if (const auto* batch = std::get_if<codec::request::Batch>(&request)) {
        for (const codec::request::BatchItem& item : batch->items) {
            if (item.statement) each_prepared(item.statement->request, f);
        }
    }
}

/// The request with the statement of each prepared one that `kept` names
/// taken out; none if it holds no such statement.
std::optional<codec::Request> without(const codec::Request& request, const std::unordered_set<std::uint64_t>& kept) {
    namespace rq = codec::request;
    if (const auto* prepared = std::get_if<rq::Prepared>(&request)) {
        if (!prepared->statement || kept.count(prepared->id) == 0) return std::nullopt;
        rq::Prepared named = *prepared;
        named.statement = nullptr;
        return codec::Request(std::move(named));
    }
    if (const auto* begin = std::get_if<rq::BeginWith>(&request)) {
        if (!begin->statement) return std::nullopt;
        std::optional<codec::Request> inner = without(begin->statement->request, kept);
        if (!inner) return std::nullopt;
        return codec::Request(rq::BeginWith{begin->kind, begin->lock_wait_ms, codec::boxed(std::move(*inner))});
    }
    if (const auto* shard = std::get_if<rq::Shard>(&request)) {
        const auto* begin = std::get_if<rq::Shard::BeginWith>(&shard->asked);
        if (begin == nullptr || !begin->statement) return std::nullopt;
        std::optional<codec::Request> inner = without(begin->statement->request, kept);
        if (!inner) return std::nullopt;
        return codec::Request(rq::Shard{rq::Shard::BeginWith{begin->at, codec::boxed(std::move(*inner))}});
    }
    if (const auto* explain = std::get_if<rq::Explain>(&request)) {
        if (!explain->statement) return std::nullopt;
        std::optional<codec::Request> inner = without(explain->statement->request, kept);
        if (!inner) return std::nullopt;
        return codec::Request(rq::Explain{codec::boxed(std::move(*inner))});
    }
    if (const auto* batch = std::get_if<rq::Batch>(&request)) {
        rq::Batch out;
        bool changed = false;
        for (const rq::BatchItem& item : batch->items) {
            std::optional<codec::Request> inner = item.statement ? without(item.statement->request, kept) : std::nullopt;
            if (inner) {
                out.items.push_back(rq::BatchItem{codec::boxed(std::move(*inner)), item.expect});
                changed = true;
            } else {
                out.items.push_back(item);
            }
        }
        if (!changed) return std::nullopt;
        return codec::Request(std::move(out));
    }
    return std::nullopt;
}

}  // namespace

std::optional<codec::Request> Conn::hold_back(const codec::Request& request) const {
    if (kept_.empty()) return std::nullopt;
    return without(request, kept_);
}

void Conn::give_back(const codec::Request& request) {
    each_prepared(request, [&](const codec::request::Prepared& prepared) {
        if (prepared.statement) kept_.erase(prepared.id);
    });
}

void Conn::note_kept(const codec::Request& request, const DbError* error) {
    // Nothing is kept where nothing keeps it: every request goes whole.
    if (!link_ || !link_->keeps_statements()) return;
    // A request refused as it stood, before its statements were looked
    // at, proves nothing.
    if (error != nullptr) {
        switch (error->code()) {
            case ErrorCode::Connection:
            case ErrorCode::InvalidRequest:
            case ErrorCode::NotPrepared:
            case ErrorCode::Unavailable:
                return;
            default:
                break;
        }
    }
    each_prepared(request, [&](const codec::request::Prepared& prepared) {
        if (!prepared.statement) return;
        if (kept_.size() >= REMEMBERED_STATEMENTS) kept_.clear();
        kept_.insert(prepared.id);
    });
}

template <class Answer, class Run>
Answer Conn::kept_statements(const codec::Request& request, Run run) {
    const std::optional<codec::Request> held = hold_back(request);
    // What was sent last: what the server kept, if anything, is what it
    // was sent. A statement held back was kept already.
    const codec::Request* sent = held ? &*held : &request;
    try {
        Answer answer = [&] {
            if (held) {
                try {
                    return run(*held);
                } catch (const DbError& e) {
                    if (e.code() != ErrorCode::NotPrepared) throw;
                }
                // The server keeps fewer statements than this connection
                // thought: it is sent them again.
                give_back(request);
                sent = &request;
            }
            return run(request);
        }();
        note_kept(*sent, nullptr);
        return answer;
    } catch (const DbError& e) {
        note_kept(*sent, &e);
        throw;
    }
}

codec::Response Conn::call(const codec::Request& request) {
    return kept_statements<codec::Response>(request, [&](const codec::Request& sent) { return exchange(sent, after(patience_)); });
}

std::vector<codec::Response> Conn::call_batch(const codec::Request& request, std::size_t statements) {
    return kept_statements<std::vector<codec::Response>>(request,
                                                          [&](const codec::Request& sent) { return exchange_batch(sent, statements, after(patience_)); });
}

bool Conn::begin_serial(milliseconds lock_wait) {
    if (broken_) {
        throw lost("an earlier request on this connection was abandoned before its answer was read");
    }
    broken_ = true;
    const Clock::time_point deadline = after(patience_);
    if (!link_->begin_serial(lock_wait, deadline)) {
        broken_ = false;
        return false;
    }
    const codec::Response response = receive(deadline);
    if (const auto* error = std::get_if<codec::response::Error>(&response)) {
        settle(error->error);
        throw error->error;
    }
    settle();
    if (!std::holds_alternative<codec::response::Ok>(response)) {
        throw lost("unexpected answer to the beginning of a serial transaction");
    }
    return true;
}

}  // namespace hoie::database
