// The pool of connections a client shares among its threads. Internal to
// the library; the tests reach it to age a connection.

#ifndef HOIE_DATABASE_POOL_HPP
#define HOIE_DATABASE_POOL_HPP

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include "hoie/database/client.hpp"
#include "hoie/database/connection.hpp"

namespace hoie::database::detail {

/// A pooled connection that sat idle this long is pinged before it is
/// trusted with a request: a server restart may have closed it.
inline constexpr std::chrono::seconds IDLE_CHECK{20};

class Shards;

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
    /// Closes the idle connections, and those of the shards. Ones in use
    /// close when released.
    void clear();
    /// The connections to another database, as this pool's are made: the
    /// same address, password, role, options and TLS, or the same
    /// connector.
    std::shared_ptr<Pool> of(std::string database) const;
    /// Whether a server has said that the database is a sharded one.
    bool sharded() const noexcept { return sharded_.load(std::memory_order_relaxed); }
    /// What the client keeps of the sharded database this pool is
    /// connected to (shards.hpp), read from the server the first time it
    /// is asked for: null if no server has said that the database is one.
    std::shared_ptr<Shards> shards();
    /// For a test of the idle check: makes every idle connection look
    /// last used `ago` before now.
    void age_idle(std::chrono::seconds ago);
    /// How many connections wait for a request: for the tests.
    std::size_t idle_count();

    /// Notes how a transaction's first run beside other writers ended. A
    /// conflict counts for two commits, so that the count rises while
    /// more than a third of the transactions conflict. A commit counts for
    /// the transactions the run `stood_for`: one, or those that went
    /// straight to the lock around it (`first_run`).
    void note_first_run(bool conflicted, std::uint32_t stood_for) noexcept;
    /// Whether conflicts have lately been the rule. A transaction that
    /// conflicts then is not run beside the others a second time, where
    /// it would conflict again: it goes straight to the write lock.
    bool contended() const noexcept;
    /// Whether a transaction that begins now is run beside the other
    /// writers first, and how many transactions that run then stands for:
    /// always, and for itself, unless conflicts have lately been the rule.
    /// Then one in `PROBE_EVERY` still is, so that the client goes on
    /// learning how such runs end and notices when the conflicts are over,
    /// and the others go straight to the write lock (0).
    std::uint32_t first_run() noexcept;

    /// Where `conflicts_` stops rising, and from where it counts as
    /// contention.
    static constexpr std::uint32_t CONFLICTS_MOST = 16;
    static constexpr std::uint32_t CONFLICTS_MANY = 8;
    /// While conflicts are the rule, one transaction in this many is still
    /// run beside the others first.
    static constexpr std::uint32_t PROBE_EVERY = 8;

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
    /// How often transactions have lately conflicted on their first run.
    std::atomic<std::uint32_t> conflicts_{0};
    /// Counts the transactions begun while conflicts were the rule.
    std::atomic<std::uint32_t> begun_contended_{0};
    /// Whether a server has said that the database is a sharded one.
    std::atomic<bool> sharded_{false};
    /// One reading of the shard map at a time, and what was read.
    std::mutex reading_;
    std::shared_ptr<Shards> shards_;
};

/// What the tests reach inside a client.
struct Access {
    static Pool& pool(const Client& client) noexcept { return *client.pool_; }
};

}  // namespace hoie::database::detail

#endif
