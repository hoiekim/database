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

#include <algorithm>
#include <cstddef>
#include <chrono>
#include <cstdint>
#include <exception>
#include <iosfwd>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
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

namespace detail {
class Pool;
class Lease;
class Across;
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

/// What a query made the server read: the answer of `Db::explain`.
///
/// A query reads the range it names, in order, and filters what that
/// gives; one that names none reads a range the server chose from its
/// filter, or the whole table. What can be wrong with either is that far
/// more is read than the query returns, and these figures say so, with
/// the way in that was taken.
struct Explained {
    /// Entries read from indexes: those of an ordered index's range, the
    /// children a tree walk found, a search's hits.
    std::uint64_t index_entries = 0;
    /// Rows read from tables: in key order, through an index, and by joins
    /// and subqueries.
    std::uint64_t rows_read = 0;
    /// Rows the query returned.
    std::uint64_t rows_returned = 0;
    /// How long the server took over it.
    std::chrono::microseconds took{0};
    /// The way into each table: the query's own if it named one, then each
    /// the server chose, for the query or for a join or subquery of it,
    /// marked `chosen`. For example `"mails" by index "mails_user_date",
    /// chosen`, or `"mails" by the whole table, chosen` where nothing fit.
    std::string way;
};

/// A statement to run many times with different values, as a prepared
/// statement is in SQL. Where the values go it says `param(0)`,
/// `param(1)`, and so on; `Db::execute` then runs it with a value for
/// each.
///
/// Each connection sends the statement to the server once, which keeps it
/// as it is decoded; after that only its number and the values travel.
/// That is most of what a small request costs either side, so it is worth
/// doing for whatever an application runs often: build each such
/// statement once, when the application starts, and keep it.
///
///   const Prepared by_token(Query::table("sessions").index("sessions_token", KeyRange::eq({param(0)})));
///   std::optional<Row> session = db.execute(by_token, {token_hash}).opt();
///
/// Cheap to copy and to share between threads. It belongs to no client or
/// connection, and may be used with any, inside a transaction or not.
class Prepared {
public:
    explicit Prepared(const Query& query);
    explicit Prepared(const Insert& insert);
    explicit Prepared(const Update& update);
    explicit Prepared(const Delete& del);

    /// What connections know it by: unlike any other's in this process.
    std::uint64_t id() const noexcept { return id_; }
    /// The request that runs it with these values. The statement goes
    /// along; a connection that has sent it before leaves it out.
    codec::request::Prepared run(std::vector<Value> params) const;

private:
    explicit Prepared(codec::Request statement);

    std::uint64_t id_;
    codec::RequestPtr statement_;
};

/// Statements to run as one transaction, sent to the server whole: see
/// `Client::batch`. Each method returns a new batch and leaves this one
/// as it was.
class Batch {
public:
    Batch() = default;

    /// Adds a statement, to run after those added before it.
    Batch add(const Query& query) const;
    Batch add(const Insert& insert) const;
    Batch add(const Update& update) const;
    Batch add(const Delete& del) const;
    /// Adds a prepared statement with the values to run it with.
    Batch add_prepared(const Prepared& prepared, std::vector<Value> params = {}) const;
    /// Says how many rows the statement added last must affect (a query:
    /// return). If it affects any other number the batch stops there with
    /// `ErrorCode::Unmet`, and nothing of it takes effect. This is how a
    /// later statement is made to depend on an earlier one: debit an
    /// account `filter`ed on its balance and `expect(1)`, and the credit
    /// after it happens only if the debit did. A negative number is
    /// refused here, with `std::out_of_range`; on a batch of no statements
    /// this does nothing.
    Batch expect(std::int64_t rows) const;

    std::size_t size() const noexcept { return items_.size(); }
    bool empty() const noexcept { return items_.empty(); }
    const std::vector<codec::request::BatchItem>& items() const noexcept { return items_; }

private:
    Batch with(codec::Request statement) const;

    std::vector<codec::request::BatchItem> items_;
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
    /// Runs a prepared statement with a value for each of its `param`s, in
    /// order: see `Prepared`. The result is what the statement gives when
    /// run as it is: a query's rows, or what a write returns.
    Rows execute(const Prepared& prepared, std::vector<Value> params = {});
    /// Runs a query and says what it made the server read, instead of
    /// giving its rows: see `Explained`. For finding out why a query is
    /// slow, or whether one will be when the table has grown.
    Explained explain(const Query& query);
    /// The same for a prepared query run with these values.
    Explained explain_prepared(const Prepared& prepared, std::vector<Value> params = {});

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
    /// A transaction begun on the server already, on this connection.
    explicit Transaction(detail::Lease lease);
    /// A transaction that begins on the server with its first statement,
    /// as `begin` asks: the two travel as one request. Until then nothing
    /// has been sent, and it reads and holds nothing.
    Transaction(detail::Lease lease, codec::request::Begin begin);
    /// A transaction of a sharded database, which has begun nowhere: it
    /// begins on each shard its statements come to.
    explicit Transaction(std::unique_ptr<detail::Across> across);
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
    /// Whether the server has refused the transaction a second shard of
    /// a sharded database, as the only writer of the first: nothing of
    /// it took effect, and it can be run beside the other writers.
    bool came_to_several_shards() const noexcept;
    /// Whether, in a sharded database, it has come to more than one shard:
    /// no run of its work can then be the only writer.
    bool spans_shards() const noexcept;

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
class Roles;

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

    /// In a sharded database: creates a table whose rows are split
    /// between the shards by `key`, the first columns of its primary key.
    /// Rows that agree on it are in one shard, and a statement that names
    /// it runs on that shard alone. A `key` that is empty, or is not the
    /// first columns of the primary key, is refused here, before anything
    /// is sent, with a `DbError` of code `InvalidRequest`.
    void create_sharded_table(const TableDef& table, const std::vector<std::string>& key);
    /// In a sharded database: creates a reference table, copied whole
    /// into every shard. For small tables read beside the others and
    /// seldom written: every statement finds it on its own shard, and a
    /// write to it is made on all of them at once.
    void create_reference_table(const TableDef& table);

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
    ///
    /// How many runs it gets beside the others is `Config::optimistic_runs`,
    /// 2 unless set. While more than a third of this client's transactions
    /// conflict on their first run, a second such run would mostly
    /// conflict again, and a transaction that conflicts goes straight to
    /// the write lock instead; and only one transaction in eight is then
    /// run beside the others at all, which is enough to notice when the
    /// conflicts are over.
    ///
    /// On a sharded database a transaction that is the only writer is on
    /// one shard. Once a run has come to several shards, or the run as the
    /// only writer throws a `DbError` of code `SeveralShards` because
    /// `work` came to a second, `work` is run beside the other writers
    /// again, and again each time it conflicts, until it commits or 24
    /// runs were made in all: the last of them then throws its
    /// `ErrorCode::Conflict`.
    ///
    /// The transaction begins on the server with its first statement, not
    /// when `work` is called: the two are sent as one request. What it
    /// sees of the database is as of that statement. (For statements that
    /// need no answers from each other, `batch` sends the whole
    /// transaction as one.)
    template <class Work>
    auto transaction(Work&& work) -> std::invoke_result_t<Work&, Transaction&>;
    /// Runs `work(tx)`, once, in a transaction that is the database's only
    /// writer while it runs (see `begin`). It becomes the writer with its
    /// first statement, which is when it begins on the server.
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
    /// of the database, that of its first statement.
    template <class Work>
    auto read(Work&& work) -> std::invoke_result_t<Work&, Transaction&>;

    /// Runs the statements of `batch` as one transaction, in one request:
    /// all of them take effect or none does, nothing else is written
    /// between them, and they are on disk when this returns. Gives one
    /// result for each statement, in order; a batch of none sends nothing.
    ///
    /// This is for a transaction whose statements need nothing from each
    /// other's answers. Where `transaction` talks to the server once per
    /// statement and may be run again after a conflict, a batch is one
    /// round trip and runs once, as the database's only writer for the
    /// moment it takes. A statement can still be made a condition of the
    /// rest: see `Batch::expect`. A batch of queries alone reads one moment
    /// of the database and holds nobody up.
    std::vector<Rows> batch(const Batch& batch);
    /// Takes the named lock, waiting as long as it takes. The lock belongs
    /// to the guard, not to a transaction: it is held until the guard
    /// unlocks it or is destroyed. For work that only one process should
    /// do at a time, such as migrations.
    LockGuard lock(std::string_view name);
    /// Takes the named lock if nobody holds it.
    std::optional<LockGuard> try_lock(std::string_view name);

    /// Server-wide operations. Most need the administrator's password.
    Admin admin() const;
    /// The roles of this client's database: who else may connect to it,
    /// and what they may do. For a client that connected with the
    /// database's own password or the administrator's, not as a role.
    Roles roles() const;

protected:
    codec::Response call(const codec::Request& request) override;

private:
    friend class Admin;
    friend class Roles;
    friend class WeakClient;
    friend struct detail::Access;
    explicit Client(std::shared_ptr<detail::Pool> pool) : pool_(std::move(pool)) {}
    Transaction begin_kind(TxnKind kind);
    /// A serial transaction, if the connection is one that has them (see
    /// `serial`); none, having begun nothing, if not.
    std::optional<Transaction> begin_serial();
    /// A transaction that begins on the server with its first statement.
    Transaction begin_later(TxnKind kind);
    // The pool's count of conflicts, for `transaction`: see pool.hpp.
    std::uint32_t first_run();
    bool contended() const;
    void note_first_run(bool conflicted, std::uint32_t stood_for);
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

/// What a role of the database may do: one entry of `Roles::list`.
struct RoleRights {
    std::string role;
    /// The table the rights are on; none for the rights the role holds on
    /// every table, which every role is listed with, held or not.
    std::optional<std::string> table;
    Rights rights;

    friend bool operator==(const RoleRights& a, const RoleRights& b) noexcept { return a.role == b.role && a.table == b.table && a.rights == b.rights; }
    friend bool operator!=(const RoleRights& a, const RoleRights& b) noexcept { return !(a == b); }
};

/// The roles of a database. See `Client::roles`.
///
/// A role is a name with a password of its own and rights on tables. A
/// client connects as one by naming it (`Config::role`, `?role=` in the
/// URL) with the role's password, and each of its statements is then
/// refused unless the role holds the right for everything the statement
/// would read or change.
class Roles {
public:
    explicit Roles(Client client) : client_(std::move(client)) {}

    /// Makes a role, which may do nothing until it is granted rights.
    void create(std::string_view name, std::string_view password);
    /// Makes a role unless there is one of that name, which is left as it
    /// is, password and rights.
    void create_if_not_exists(std::string_view name, std::string_view password);
    /// Removes a role and its rights. Its connections are refused from
    /// their next statement on.
    void drop(std::string_view name);
    void drop_if_exists(std::string_view name);
    /// Changes a role's password. Connections already open stay open.
    void set_password(std::string_view name, std::string_view password);
    /// Gives a role rights on one table.
    void grant(std::string_view role, Rights rights, std::string_view table);
    /// Gives a role rights on every table of the database, those made
    /// later included. `Rights::SCHEMA` so given is also the right to
    /// create tables.
    void grant_everywhere(std::string_view role, Rights rights);
    /// Takes rights on one table from a role. Fails, having changed
    /// nothing, if the role holds one of them on every table: such a right
    /// is taken with `revoke_everywhere`.
    void revoke(std::string_view role, Rights rights, std::string_view table);
    /// Takes rights from a role on every table, however they were granted.
    /// When this returns, no statement that begins runs by them.
    void revoke_everywhere(std::string_view role, Rights rights);
    /// Every role and what it may do, by role and then by table.
    std::vector<RoleRights> list();

private:
    codec::Response call(codec::request::Admin action);

    Client client_;
};

/// A database held for a move: see `Admin::hold`. Destroyed, or released,
/// it closes its connection, and the database takes writes again.
class Held {
public:
    Held(detail::Lease lease, std::string name);
    Held(Held&&) noexcept;
    Held& operator=(Held&&) noexcept;
    ~Held();

    const std::string& name() const noexcept { return name_; }
    /// Drops the held database, on the connection that holds it. If the
    /// hold was lost meanwhile (the server restarted, the connection
    /// broke), so was the connection, and nothing is dropped: a database
    /// that took writes since it was copied is never removed by this. The
    /// hold ends with it, whatever the answer.
    void drop_database();
    /// Lets go of the database, which takes writes again.
    void release() noexcept;

private:
    std::unique_ptr<detail::Lease> lease_;
    std::string name_;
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

    /// Writes a base of the named databases, or of all of them when none
    /// is named, to the server's archive: the data file as of a
    /// checkpoint, which the archived log after it brings to any later
    /// moment. The server writes one by itself where the archive has none;
    /// a newer one makes a restore shorter, and lets what is older be
    /// removed from the archive. Returns a line for each base.
    std::string base(const std::vector<std::string>& databases = {});
    /// Reads the server's archive and reports what it holds of the
    /// histories `history` names: a database's name, one history's name,
    /// or nothing for all of them. An error if one is not whole: a base or
    /// a log file is damaged or missing. With `commits`, the report has a
    /// line for every commit: its position in the log, as
    /// `Moment::position` takes it, and its time.
    std::string archive(std::string_view history = "", bool commits = false);
    /// Makes the database `target` what `from` held at the moment `to`,
    /// from the server's archive. `from` is a database's name, or the
    /// name of one history in the archive. `target` must not exist unless
    /// `replace` is given; replaced, it keeps its password, and new, it
    /// takes `password`. The server is as it was if this fails.
    std::string recover(std::string_view from, const Moment& to, std::string_view target, bool replace, std::string_view password);

    /// Holds the named database for a move to another server: once this
    /// returns it takes no write, and a dump taken from then on holds
    /// every commit it ever acknowledged. Reads go on. The hold lasts as
    /// long as the guard: destroyed, or lost with its connection or with
    /// the server, the database takes writes again. See `move_database`.
    /// Only a server built with its `cluster` feature holds.
    Held hold(std::string_view name);
    /// Asks a server of a cluster to have the named database, restoring
    /// it from the cluster's archive if no server has it. With `force`,
    /// also when another server has it: for a server that is gone for
    /// good, at the price of what it committed since its last log file
    /// reached the archive.
    void attach(std::string_view name, bool force = false);
    /// Asks a server of a cluster to let the named database go: all of it
    /// is then in the cluster's archive, and the next connection to it has
    /// it restored on whichever server is given it.
    void detach(std::string_view name);
    /// Asks a server of a cluster to make a sharded database: one database
    /// to whoever connects to it by its name, split into `shards` shards,
    /// a power of two from 1 to 1024, which the cluster spreads over its
    /// servers. Its tables are made with `Client::create_sharded_table`
    /// and `Client::create_reference_table`.
    void create_sharded_database(std::string_view name, std::string_view password, std::uint32_t shards);
    /// The same, unless a database of that name exists, which is left as
    /// it is.
    void create_sharded_database_if_not_exists(std::string_view name, std::string_view password, std::uint32_t shards);
    /// Asks a server of a cluster to make database `name` sharded where it
    /// is, of at least `shards` shards, with nothing copied and writes
    /// refused only for moments. A database that is not sharded names each
    /// of its tables in `tables` with the columns it is split by, the first
    /// of its primary key, or none for a reference table; a table that may
    /// not be what that makes it is refused by name, and nothing is
    /// changed. Of a sharded database, `tables` is empty, and shards are
    /// split until there are `shards`.
    void shard_database(std::string_view name, std::uint32_t shards, const std::vector<std::pair<std::string, std::vector<std::string>>>& tables);

private:
    codec::Response call(codec::request::Admin action);
    std::string text(codec::request::Admin action, std::string_view what);

    Client client_;
};

/// Moves a database from one server to another, with everything it holds:
/// tables, rows, counters, roles and its password. `source` and
/// `destination` are clients with each server's administrator's password.
/// Returns the bytes copied.
///
/// The database takes no write from the moment the move begins: a write
/// is answered `Unavailable`, and reads go on. It is then copied as it
/// stands, and dropped from the source only once the destination holds
/// all of it. So every commit acknowledged before the move is at the
/// destination after it, and none was acknowledged during it. A move that
/// fails, or is cut off, before the destination has been sent the end of
/// the restore leaves the database on the source, taking writes again,
/// and nothing at the destination.
///
/// The outcomes that are not one of those two come after that. The
/// connection to the source lost while it is asked to drop the database:
/// whether it did is then not known here. The connection to the
/// destination lost once it has been sent the end of the restore: whether
/// the destination put the database in place is not known here. Either
/// error says so and what to look at, and nothing is removed. And a move
/// cut off once the destination has been sent that end (its process or
/// the source killed) may leave the database on both; the source's then
/// takes writes again and is the one to keep.
///
/// The source must be a server built with its `cluster` feature (see
/// `Admin::hold`), and its client must have room for two connections: one
/// holds the database while the other dumps it.
std::uint64_t move_database(const Client& source, const Client& destination, std::string_view name);

// ------------------------------------------------------------ templates

template <class Work>
auto Client::transaction(Work&& work) -> std::invoke_result_t<Work&, Transaction&> {
    using Result = std::invoke_result_t<Work&, Transaction&>;
    // Where conflicts are the rule, a run beside the others mostly
    // conflicts: a second such run is not made, and of the first runs only
    // enough to notice when that is over.
    const std::uint32_t first = first_run();
    const std::size_t runs = config().optimistic_runs;
    // How many runs a transaction on several shards of a sharded database
    // is given in all, those before it proved to be one included.
    static constexpr std::size_t RUNS_ACROSS = 24;
    // Set once the run as the only writer was refused because the
    // transaction is on several shards, which have no one writer: from
    // then on it is run beside the others, again after each conflict.
    bool across = false;
    for (std::size_t run = 0;; ++run) {
        if (across && run > 1) {
            // After the second run each waits a moment first, more each time
            // up to 10 ms, for the commits it conflicts with to be over.
            std::this_thread::sleep_for(std::chrono::milliseconds(std::min<std::size_t>(run, 10)));
        }
        if (!across && (run >= runs || (run == 0 ? first == 0 : contended()))) {
            Transaction only = begin_later(TxnKind::Exclusive);
            try {
                if constexpr (std::is_void_v<Result>) {
                    work(only);
                    only.commit();
                    return;
                } else {
                    Result value = work(only);
                    only.commit();
                    return value;
                }
            } catch (...) {
                // By what the transaction was told, not by what the
                // work throws, which may be an exception of its own.
                const bool several = only.came_to_several_shards();
                only.abandon();
                if (!several) {
                    throw;
                }
            }
            across = true;
            continue;
        }
        Transaction tx = begin_later(TxnKind::Optimistic);
        try {
            if constexpr (std::is_void_v<Result>) {
                work(tx);
                tx.commit();
                if (run == 0) note_first_run(false, first);
                return;
            } else {
                Result value = work(tx);
                tx.commit();
                if (run == 0) note_first_run(false, first);
                return value;
            }
        } catch (const std::exception&) {
            // A conflict met inside the work or at its commit, and nothing
            // else, is a reason to run it again; and across shards not
            // even that, once it has had its runs.
            const bool conflicted = tx.conflicted();
            tx.abandon();
            if (!conflicted || (across && run + 1 >= RUNS_ACROSS)) {
                throw;
            }
            // One that came to several shards cannot be their only writer.
            across = across || tx.spans_shards();
        }
        if (run == 0) note_first_run(true, 1);
    }
}

template <class Work>
auto Client::exclusive(Work&& work) -> std::invoke_result_t<Work&, Transaction&> {
    using Result = std::invoke_result_t<Work&, Transaction&>;
    Transaction tx = begin_later(TxnKind::Exclusive);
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
    Transaction tx = begin_later(TxnKind::Read);
    // The transaction only reads: it is ended, whether the work returns or
    // throws, by the rollback of its destructor.
    return work(tx);
}

}  // namespace hoie::database

#endif
