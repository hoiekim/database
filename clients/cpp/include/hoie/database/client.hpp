// The C++ client for the database server.
//
//   #include <hoie/database/client.hpp>
//   using namespace hoie::database;
//
//   auto db = Client::connect("database://shop:secret@database:5454");
//   db.create_table_if_not_exists(
//       TableDef("users")
//           .column(ColumnDef("id", Type::Uuid).default_random_uuid())
//           .column(ColumnDef("username", Type::Text))
//           .column(ColumnDef("created", Type::Timestamp).default_now())
//           .primary_key({"id"})
//           .unique("users_username_key", {"username"}));
//   auto id = db.insert(Insert::into("users").set("username", "ann").returning({"id"})).one()["id"];
//   auto ann = db.query_opt(Query::table("users").index("users_username_key", KeyRange::eq({"ann"})));
//
// There is no SQL: a query says which key or index to read and in what
// range, and the server does exactly that. docs/CLIENT.md in the
// repository describes the vocabulary (for the Rust client, which this
// one follows name for name); docs/PROTOCOL.md is the wire protocol.

#ifndef HOIE_DATABASE_CLIENT_HPP
#define HOIE_DATABASE_CLIENT_HPP

#include <cstddef>
#include <cstdint>
#include <exception>
#include <iosfwd>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <vector>

#include "ast.hpp"
#include "builders.hpp"
#include "codec.hpp"
#include "connection.hpp"
#include "errors.hpp"
#include "values.hpp"

namespace hoie::database {

/// How many times `Client::transaction` runs its work beside other writers
/// before it runs it as the only one.
inline constexpr int OPTIMISTIC_RUNS = 2;

namespace detail {
class Pool;
class Lease;
struct Access;
}  // namespace detail

/// One row of a result: its values in order, also read by column name
/// (`row["name"]`).
class Row {
public:
    Row(std::shared_ptr<const std::vector<std::string>> columns, std::vector<Value> values) : columns_(std::move(columns)), values_(std::move(values)) {}

    const std::vector<std::string>& columns() const noexcept { return *columns_; }
    const std::vector<Value>& values() const noexcept { return values_; }
    std::size_t size() const noexcept { return values_.size(); }
    /// The value at a position; `std::out_of_range` past the end.
    const Value& operator[](std::size_t index) const { return values_.at(index); }
    /// The value of a column; `std::out_of_range` if the result has no
    /// such column. A template, so that `row[0]` is not taken for a name.
    template <class Name, std::enable_if_t<std::is_convertible_v<const Name&, std::string_view>, int> = 0>
    const Value& operator[](const Name& name) const {
        return by_name(name);
    }
    /// The column's value, or null if the result has no such column.
    const Value* find(std::string_view name) const noexcept;
    std::vector<Value>::const_iterator begin() const noexcept { return values_.begin(); }
    std::vector<Value>::const_iterator end() const noexcept { return values_.end(); }

    friend bool operator==(const Row& a, const Row& b) noexcept { return *a.columns_ == *b.columns_ && a.values_ == b.values_; }
    friend bool operator!=(const Row& a, const Row& b) noexcept { return !(a == b); }

private:
    const Value& by_name(std::string_view name) const;

    std::shared_ptr<const std::vector<std::string>> columns_;
    std::vector<Value> values_;
};

/// The rows a statement returned, and how many rows it touched.
class Rows {
public:
    explicit Rows(codec::RowSet rows);

    const std::vector<std::string>& columns() const noexcept { return *columns_; }
    /// Rows a write inserted, updated or deleted, whether or not it
    /// returned them; rows a read returned.
    std::uint64_t affected() const noexcept { return affected_; }
    /// For a query built `with_total`: how many rows there are before
    /// offset and limit.
    std::optional<std::uint64_t> total() const noexcept { return total_; }

    std::size_t size() const noexcept { return rows_.size(); }
    bool empty() const noexcept { return rows_.empty(); }
    const Row& operator[](std::size_t index) const { return rows_.at(index); }
    std::vector<Row>::const_iterator begin() const noexcept { return rows_.begin(); }
    std::vector<Row>::const_iterator end() const noexcept { return rows_.end(); }

    /// The first row, if there is one.
    std::optional<Row> opt() const;
    /// The only row. `DbError` of code `NotFound` if there is none, and of
    /// code `InvalidRequest` if there is more than one.
    const Row& one() const;
    /// One column of every row: the first, or the one named.
    std::vector<Value> column(std::size_t index = 0) const;
    std::vector<Value> column(std::string_view name) const;

private:
    std::shared_ptr<const std::vector<std::string>> columns_;
    std::uint64_t affected_;
    std::optional<std::uint64_t> total_;
    std::vector<Row> rows_;
};

/// What a `Client` and a `Transaction` have in common, so code that reads
/// and writes can be handed either.
///
/// On a `Client` each statement is its own transaction: it takes effect
/// whole or not at all, and is durable when the call returns.
class Db {
public:
    virtual ~Db() = default;

    /// Runs a query.
    Rows query(const Query& query);
    /// Runs a query and gives its first row, if it has one.
    std::optional<Row> query_opt(const Query& query);
    /// Runs a query that must give exactly one row.
    Row query_one(const Query& query);
    /// The row with this primary key.
    std::optional<Row> get(std::string_view table, std::vector<Expr> key);
    /// Inserts rows. The result holds what `returning` asked for and, as
    /// `affected`, how many rows were inserted or updated.
    Rows insert(const Insert& insert);
    Rows update(const Update& update);
    Rows delete_(const Delete& del);

    /// Creates a table. An error if one of that name exists.
    void create_table(const TableDef& table);
    /// Creates a table unless one of that name exists. Does not compare the
    /// definitions.
    void create_table_if_not_exists(const TableDef& table);
    void drop_table(std::string_view name);
    void drop_table_if_exists(std::string_view name);
    /// Adds a column. Existing rows read its default, or NULL.
    void add_column(std::string_view table, const ColumnDef& column);
    void add_column_if_not_exists(std::string_view table, const ColumnDef& column);
    void drop_column(std::string_view table, std::string_view column);
    void drop_column_if_exists(std::string_view table, std::string_view column);
    /// Adds an index and fills it from the rows already there.
    void create_index(std::string_view table, const IndexDef& index);
    void create_index_if_not_exists(std::string_view table, const IndexDef& index);
    void drop_index(std::string_view table, std::string_view index);
    void drop_index_if_exists(std::string_view table, std::string_view index);
    /// Every table's definition as the server holds it.
    std::vector<ast::TableSpec> describe();
    /// One table's definition, if the table exists.
    std::optional<ast::TableSpec> describe_table(std::string_view name);
    /// The server's clock. Inside a transaction, the moment it began.
    Timestamp now();

protected:
    virtual codec::Response call(const codec::Request& request) = 0;

private:
    void ddl(codec::request::Ddl change);
};

/// An open transaction. Statements run through it see each other's
/// effects; nobody else sees them until `commit`.
///
/// After a statement fails, the transaction can only be rolled back, or
/// rolled back to a savepoint taken before the failure. One that is
/// destroyed while still open is rolled back. It is used by one thread at
/// a time.
class Transaction : public Db {
public:
    explicit Transaction(detail::Lease lease);
    Transaction(Transaction&&) noexcept;
    Transaction& operator=(Transaction&&) noexcept;
    ~Transaction() override;

    /// Makes the transaction's changes permanent and visible. When this
    /// returns they are on disk.
    void commit();
    void rollback();
    /// Marks a point to return to with `rollback_to`.
    void savepoint(std::string_view name);
    /// Undoes everything since the savepoint, which stays in place. Also
    /// clears the failed state a statement error left behind.
    void rollback_to(std::string_view name);
    /// Forgets the savepoint, keeping what was done since.
    void release(std::string_view name);

    bool ended() const noexcept;
    /// Whether the server has ended the transaction because a commit made
    /// beside it changed something it had read: it can be run again. Only
    /// an optimistic transaction ever is.
    bool conflicted() const noexcept;

    /// Rolls back if still open, and reports nothing.
    void abandon() noexcept;

protected:
    codec::Response call(const codec::Request& request) override;

private:
    struct State;
    void finish(const codec::Request& request);
    std::unique_ptr<State> state_;
};

/// A named lock held on the server. See `Client::lock`. Destroyed, it
/// gives the lock up.
class LockGuard {
public:
    LockGuard(detail::Lease lease, std::string name);
    LockGuard(LockGuard&&) noexcept;
    LockGuard& operator=(LockGuard&&) noexcept;
    ~LockGuard();

    const std::string& name() const noexcept { return name_; }
    /// Gives the lock up. If the server cannot be told, the connection is
    /// closed, which gives the lock up too.
    void unlock();

private:
    std::unique_ptr<detail::Lease> lease_;
    std::string name_;
};

class Admin;

/// A handle on the database, safe to share between threads. It keeps a
/// small pool of connections and opens them as they are needed. Copies
/// share the pool; the pool's idle connections are closed when the last
/// copy, and the last transaction or lock made from it, is gone.
class Client : public Db {
public:
    /// With a `connector`, the connections are the ones it opens and the
    /// address in `config` is not used.
    explicit Client(Config config, Connector connector = nullptr);

    /// Builds a client from a `database://` URL or a `Config` without
    /// opening a connection. A malformed URL still throws here;
    /// connections open on the first request, so a service can start while
    /// the database is temporarily unreachable.
    static Client lazy(std::string_view url);
    static Client lazy(Config config, Connector connector = nullptr);
    /// Connects to a `database://` URL or a `Config`, checking the address
    /// and the password with one connection. With a `connector`, the
    /// connections are the ones it opens, and the address is not used.
    static Client connect(std::string_view url);
    static Client connect(Config config, Connector connector = nullptr);

    const Config& config() const noexcept;

    /// Whether the server answers.
    void ping();
    /// Closes idle connections. The client can still be used and will
    /// reconnect.
    void close();

    /// Starts a transaction that is the database's only writer until it
    /// ends. It waits for any other writer to finish, and every other
    /// writer then waits for it: keep it short. Its commit cannot
    /// conflict.
    Transaction begin();
    /// Starts a transaction that may write and holds nobody up: it runs
    /// beside other writers, on a copy of the database that only it sees.
    /// Its `commit` checks that no commit made meanwhile has changed
    /// anything it was told; if one has, the commit fails with
    /// `ErrorCode::Conflict`, nothing of the transaction takes effect, and
    /// it can be run again. `transaction` does all of that.
    Transaction begin_optimistic();
    /// Starts a transaction that only reads. It sees the database as of
    /// this moment whatever is written meanwhile, and blocks nobody.
    Transaction begin_read();

    /// Runs `work(tx)` in a writing transaction: commits if it returns,
    /// rolls back if it throws. The result is as if nothing else had
    /// written while it ran.
    ///
    /// `work` may be called more than once. It runs first beside other
    /// writers (see `begin_optimistic`). If another writer's commit then
    /// proves to have changed something it read, that run is undone whole
    /// and `work` is called again: once more the same way, and after that
    /// as the database's only writer, which cannot fail so. `work` should
    /// therefore do nothing but talk to the database through the
    /// transaction it is given; use `exclusive` for work that must run
    /// exactly once.
    template <class Work>
    auto transaction(Work&& work) -> std::invoke_result_t<Work&, Transaction&>;
    /// Runs `work(tx)`, once, in a transaction that is the database's only
    /// writer while it runs (see `begin`).
    template <class Work>
    auto exclusive(Work&& work) -> std::invoke_result_t<Work&, Transaction&>;
    /// Runs `work(tx)`, once, in a transaction that is the database's only
    /// writer while it runs, as `exclusive` does, but without first
    /// waiting for the commits before it to reach the disk: for
    /// transactions that queue for the same rows.
    ///
    /// An `exclusive` transaction shows `work` only what is on disk, so
    /// each begins by waiting for the sync of the one before it, and a
    /// queue of them moves at one sync apiece. Here `work` reads the
    /// newest commit as it stands, which a crash in the next moment may
    /// still take back, and nothing leaves this call until that cannot
    /// happen: the value `work` returns, or what it throws, is given to
    /// the caller only once every commit the transaction read is on disk,
    /// and its own with them. The transactions then follow each other as
    /// fast as they run and share the syncs.
    ///
    /// If that never comes to pass, because the disk fails first, the call
    /// throws the disk's error whatever `work` did: what `work` made of a
    /// commit that may never have been is nobody's to act on.
    ///
    /// The price is a rule for `work`: it must do nothing but talk to the
    /// database through the transaction it is given. Whatever else it did
    /// with what it read (a message sent, a line written) could be about a
    /// commit that, after a crash, was never made. What it returns is safe
    /// to act on, as with any other transaction.
    ///
    /// Only a database held in this process (hoie::database::Embedded) has
    /// such transactions. Over a connection to a server this is
    /// `exclusive`.
    template <class Work>
    auto serial(Work&& work) -> std::invoke_result_t<Work&, Transaction&>;
    /// The same for a transaction that only reads: `work` sees one moment
    /// of the database.
    template <class Work>
    auto read(Work&& work) -> std::invoke_result_t<Work&, Transaction&>;

    /// Takes the named lock, waiting as long as it takes. The lock belongs
    /// to the guard, not to a transaction: it is held until the guard
    /// unlocks it or is destroyed. For work that only one process should
    /// do at a time, such as migrations.
    LockGuard lock(std::string_view name);
    /// Takes the named lock if nobody holds it.
    std::optional<LockGuard> try_lock(std::string_view name);

    /// Server-wide operations. Most need the administrator's password.
    Admin admin() const;

protected:
    codec::Response call(const codec::Request& request) override;

private:
    friend class Admin;
    friend class WeakClient;
    friend struct detail::Access;
    explicit Client(std::shared_ptr<detail::Pool> pool) : pool_(std::move(pool)) {}
    Transaction begin_kind(TxnKind kind);
    /// A serial transaction, if the connection is one that has them (see
    /// `serial`); none, having begun nothing, if not.
    std::optional<Transaction> begin_serial();
    std::optional<LockGuard> lock_for(std::string_view name, std::int64_t wait_ms);

    std::shared_ptr<detail::Pool> pool_;
};

/// A client that does not keep its pool alive: for whoever wants to close
/// the clients it made without owning them.
class WeakClient {
public:
    explicit WeakClient(const Client& client);
    /// The client, if a copy of it is still about.
    std::optional<Client> lock() const;

private:
    std::weak_ptr<detail::Pool> pool_;
};

/// Server-wide operations. See `Client::admin`.
class Admin {
public:
    explicit Admin(Client client) : client_(std::move(client)) {}

    void create_database(std::string_view name, std::string_view password);
    void create_database_if_not_exists(std::string_view name, std::string_view password);
    /// Removes a database and its files.
    void drop_database(std::string_view name);
    void drop_database_if_exists(std::string_view name);
    void set_password(std::string_view name, std::string_view password);
    std::vector<std::string> list_databases();
    /// Moves everything the log holds into the data file.
    void checkpoint();
    /// Verifies the files of the connection's database, or of every
    /// database on an administering connection. Returns a report; throws
    /// if anything is wrong.
    std::string check();
    std::string stats();
    /// Writes a dump of the named databases, or of all of them when none is
    /// named, to `out`. The dump is each database as of one moment, taken
    /// without stopping writers. Returns the bytes written.
    std::uint64_t dump(std::ostream& out, const std::vector<std::string>& databases = {});
    /// Loads a dump read from `source`. Each database in it is created;
    /// one that already exists is an error unless `replace`, which swaps
    /// it for the dump's. Nothing is changed unless the whole dump is read
    /// and verified.
    void restore(std::istream& source, bool replace = false);

private:
    codec::Response call(codec::request::Admin action);
    std::string text(codec::request::Admin action, std::string_view what);

    Client client_;
};

// ------------------------------------------------------------ templates

template <class Work>
auto Client::transaction(Work&& work) -> std::invoke_result_t<Work&, Transaction&> {
    using Result = std::invoke_result_t<Work&, Transaction&>;
    for (int run = 0; run < OPTIMISTIC_RUNS; ++run) {
        Transaction tx = begin_optimistic();
        bool conflicted = false;
        try {
            if constexpr (std::is_void_v<Result>) {
                work(tx);
                tx.commit();
                return;
            } else {
                Result value = work(tx);
                tx.commit();
                return value;
            }
        } catch (const std::exception&) {
            // A conflict met inside the work or at its commit, and nothing
            // else, is a reason to run it again.
            conflicted = tx.conflicted();
            tx.abandon();
            if (!conflicted) {
                throw;
            }
        }
    }
    return exclusive(std::forward<Work>(work));
}

template <class Work>
auto Client::exclusive(Work&& work) -> std::invoke_result_t<Work&, Transaction&> {
    using Result = std::invoke_result_t<Work&, Transaction&>;
    Transaction tx = begin();
    if constexpr (std::is_void_v<Result>) {
        work(tx);
        tx.commit();
    } else {
        Result value = work(tx);
        tx.commit();
        return value;
    }
}

template <class Work>
auto Client::serial(Work&& work) -> std::invoke_result_t<Work&, Transaction&> {
    using Result = std::invoke_result_t<Work&, Transaction&>;
    std::optional<Transaction> tx = begin_serial();
    if (!tx) {
        return exclusive(std::forward<Work>(work));
    }
    // What the work throws is given once its rollback is on disk; a
    // rollback that fails is thrown in its place, as the disk's error.
    // Work that ended the transaction itself keeps what it did.
    auto undo = [&tx]() {
        if (!tx->ended()) {
            tx->rollback();
        }
    };
    if constexpr (std::is_void_v<Result>) {
        try {
            work(*tx);
        } catch (...) {
            undo();
            throw;
        }
        tx->commit();
    } else {
        Result value = [&]() -> Result {
            try {
                return work(*tx);
            } catch (...) {
                undo();
                throw;
            }
        }();
        tx->commit();
        return value;
    }
}

template <class Work>
auto Client::read(Work&& work) -> std::invoke_result_t<Work&, Transaction&> {
    Transaction tx = begin_read();
    // The transaction only reads: it is ended, whether the work returns or
    // throws, by the rollback of its destructor.
    return work(tx);
}

}  // namespace hoie::database

#endif
