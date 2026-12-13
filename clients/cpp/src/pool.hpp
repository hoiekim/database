// The pool of connections a client shares among its threads. Internal to
// the library; the tests reach it to age a connection.

#ifndef HOIE_DATABASE_POOL_HPP
#define HOIE_DATABASE_POOL_HPP

#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <memory>
#include <mutex>
#include <vector>

#include "hoie/database/client.hpp"
#include "hoie/database/connection.hpp"

namespace hoie::database::detail {

/// A pooled connection that sat idle this long is pinged before it is
/// trusted with a request: a server restart may have closed it.
inline constexpr std::chrono::seconds IDLE_CHECK{20};

/// A connection out of the pool. Released, it goes back, unless it is
/// broken or still holds a transaction or a lock, in which case it is
/// closed and the server undoes what it held.
class Lease {
public:
    Lease(std::shared_ptr<Pool> pool, std::unique_ptr<Conn> conn, std::uint64_t generation) noexcept
        : pool_(std::move(pool)), conn_(std::move(conn)), generation_(generation) {}
    Lease(Lease&& other) noexcept = default;
    Lease& operator=(Lease&& other) noexcept {
        if (this != &other) {
            release();
            pool_ = std::move(other.pool_);
            conn_ = std::move(other.conn_);
            generation_ = other.generation_;
            held = other.held;
        }
        return *this;
    }
    Lease(const Lease&) = delete;
    Lease& operator=(const Lease&) = delete;
    ~Lease() { release(); }

    bool has_conn() const noexcept { return conn_ != nullptr; }
    Conn& conn() noexcept { return *conn_; }
    void release() noexcept;

    /// The server holds state for this connection: an open transaction or
    /// a named lock.
    bool held = false;

private:
    std::shared_ptr<Pool> pool_;
    std::unique_ptr<Conn> conn_;
    std::uint64_t generation_ = 0;
};

class Pool : public std::enable_shared_from_this<Pool> {
public:
    /// With a `connector`, the connections are the ones it opens and the
    /// address in `config` is not used.
    Pool(Config config, Connector connector);
    ~Pool();
    Pool(const Pool&) = delete;
    Pool& operator=(const Pool&) = delete;

    const Config& config() const noexcept { return config_; }
    Lease acquire();
    /// Closes the idle connections. Ones in use close when released.
    void clear();
    /// For a test of the idle check: makes every idle connection look
    /// last used `ago` before now.
    void age_idle(std::chrono::seconds ago);

private:
    friend class Lease;
    void give_back(std::unique_ptr<Conn> conn, bool keep, std::uint64_t generation) noexcept;
    void give_slot() noexcept;

    const Config config_;
    const Connector connector_;
    std::mutex mutex_;
    std::condition_variable freed_;
    std::vector<std::unique_ptr<Conn>> idle_;
    std::shared_ptr<const TlsContext> context_;
    /// Connections that may still be leased.
    std::size_t free_;
    /// Counts the calls of `clear`: a connection leased before one is
    /// closed when it comes back.
    std::uint64_t generation_ = 0;
};

/// What the tests reach inside a client.
struct Access {
    static Pool& pool(const Client& client) noexcept { return *client.pool_; }
};

}  // namespace hoie::database::detail

#endif
