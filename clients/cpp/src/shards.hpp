// A sharded database, as its client sees it: one database, whose
// statements the client sends each to the shard that has its rows.
// Internal to the library; the tests reach it to check its rules.
//
// A sharded database is made of shards, each a database on some server of
// a cluster. A connection that names the database itself reaches a server
// that answers for all of it, at the price of that server sending each
// statement on. So a client that is told the database is sharded (the
// server's name in its answer to the greeting says so) asks once for its
// map, which says how many shards there are and which columns of each
// table decide a row's shard, and from then on sends a statement that
// names those columns straight to its shard: it then costs what it costs
// on any database. Whatever names no one shard still goes to the server
// the client is connected to, which answers for the whole database. A
// transaction is begun on each shard a statement of it comes to, and its
// statements go straight to their shards too (`Across`, below).
//
// A shard that is sent a row that is not its own, or a statement for rows
// by a key that is not its own, refuses it (`WrongShard`): the map
// changed, as a split changes it. The client reads the map again, and the
// statement goes the long way that once.
//
// Where a statement goes is decided by the rules of the server's
// protocol/src/shard.rs, which this follows rule for rule: where they do
// not say one shard, the statement goes to the database itself, which is
// always right, only slower.

#ifndef HOIE_DATABASE_SHARDS_HPP
#define HOIE_DATABASE_SHARDS_HPP

#include <atomic>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <unordered_map>
#include <utility>
#include <vector>

#include "hoie/database/codec.hpp"

namespace hoie::database::detail {

class Pool;

/// The hash of a shard key: FNV-1a over the bytes its values have on the
/// wire, then mixed, so that keys that differ only in their last byte
/// (numbers in a row) do not share their low bits.
std::uint32_t shard_hash(const std::vector<Value>& key);

/// Whether the shard of this number, which holds the keys whose hash ends
/// in the low `bits` bits of its number, holds a key of this hash.
bool holds(std::uint32_t number, std::uint8_t bits, std::uint32_t hash) noexcept;

/// The shard that holds a key of this hash, among shards that each hold
/// the low `bits[n]` bits of their number `n`.
std::optional<std::uint32_t> shard_of(const std::vector<std::uint8_t>& bits, std::uint32_t hash) noexcept;

/// Whether a column of a shard key of this type holds `value` as it is
/// given: a value of the column's own type. Any other is for the server to
/// make of what it can, and no client can say which shard it falls in.
bool stored(const Type& type, const Value& value) noexcept;

/// Whether a query names no way in: every key of its primary key, in
/// order, as `planned` gives it.
bool unnamed(const ast::Access& access) noexcept;

/// The shard key a query names by its filter alone, where it names no way
/// in: its filter is a comparison, or an `and` of comparisons, each of a
/// column of its table with a value of that column's own type, written out
/// or given as a parameter, and some say each column of the shard key `=`
/// one value. `type_of` gives the types of the table's columns. Such a
/// filter fails on no row, so the rows of other shards, which it would
/// leave out, are not read for it. A query that joins is left to every
/// shard.
std::optional<std::vector<Value>> keyed_by_filter(const ast::QuerySpec& q, const std::vector<std::pair<std::string, Type>>& key,
                                                  const std::function<const Type*(const std::string&)>& type_of, const std::vector<Value>& params);

/// Where a statement of a sharded database is to run.
struct Route {
    enum class Kind {
        /// On any one shard: it reads reference tables alone, or no table.
        Any,
        /// On these shards, which hold every row it names.
        Shards,
        /// On every shard: it does not say which rows it is for by their
        /// shard key, or it writes a reference table.
        Every,
    };
    Kind kind = Kind::Any;
    std::set<std::uint32_t> shards;

    static Route any() { return Route{}; }
    static Route every() { return Route{Kind::Every, {}}; }
    static Route on(std::set<std::uint32_t> shards) { return Route{Kind::Shards, std::move(shards)}; }

    /// Where two statements run together, or a statement and a query
    /// inside it.
    Route with(const Route& other) const;
    /// The one shard a statement is for, if it is for one.
    std::optional<std::uint32_t> one() const;
};

/// How one table of a sharded database is split.
struct Split {
    /// The columns of its shard key, the first of its primary key, with
    /// their types; none for a reference table, which every shard holds
    /// whole.
    std::vector<std::pair<std::string, Type>> key;
    /// Its indexes whose first columns are the shard key's.
    std::vector<std::string> leading;
    /// All its columns, with their types.
    std::vector<std::pair<std::string, Type>> columns;
};

/// A sharded database's shard map: its shards, and how each of its tables
/// is split.
struct ShardMap {
    /// One more with each change of the tables' keys or of the shards.
    std::uint64_t version = 0;
    /// For each shard, by its number: how many low bits of a key's hash
    /// say that the key is its own.
    std::vector<std::uint8_t> bits;
    std::unordered_map<std::string, Split> tables;

    /// Reads the answer to `Shard::Map`: a line `map <version>`, a line
    /// `shards <bits>,<bits>,...`, and for each table a line `table
    /// <columns of its shard key> <its name, in hexadecimal>`; and takes
    /// from the tables' definitions what the map needs of them.
    static ShardMap parse(std::string_view text, const std::vector<ast::TableSpec>& tables);

    /// The shard that holds the rows whose shard key has these values.
    std::optional<std::uint32_t> shard_of(const std::vector<Value>& key) const;
    /// Where a statement is to run. A statement that names its shard by
    /// the key of the rows it is for, with every query inside it either on
    /// a reference table or on the same shard by its own key, runs there
    /// and costs what it costs on any database. Anything else is for a
    /// server that answers for the whole database to take apart.
    Route route(const codec::Request& statement, const std::vector<Value>& params) const;
    /// The shard each row of an insert into a table that is split falls
    /// in, if every row gives its shard key: each column of it as a value
    /// of the column's type, written out or as a parameter.
    std::optional<std::vector<std::uint32_t>> rows_of(const ast::InsertSpec& insert, const std::vector<Value>& params) const;

private:
    std::optional<std::uint32_t> fixed(const Split& split, const ast::KeyRangeSpec& range, const std::vector<Value>& params) const;
    Route of_query(const ast::QuerySpec& q, const std::vector<Value>& params) const;
    Route written(const ast::QuerySpec& rows, const std::vector<Value>& params) const;
    Route inserted(const ast::InsertSpec& insert, const std::vector<Value>& params) const;
    Route with_inner(Route route, const codec::Request& statement, const std::vector<Value>& params) const;
    bool follows(const ast::QuerySpec& inner, const ast::QuerySpec& own, const std::vector<std::string>& others) const;
};

/// What a client keeps of the sharded database it is connected to.
class Shards {
public:
    explicit Shards(ShardMap map) : map_(std::make_shared<const ShardMap>(std::move(map))) {}

    /// Reads the database's map through `whole`, the connections to the
    /// database itself.
    static std::shared_ptr<Shards> read(Pool& whole);
    /// Reads the map again: a shard has said that the one kept is old.
    void read_again(Pool& whole);
    std::shared_ptr<const ShardMap> map() const;
    /// The shard a request can be sent straight to, if there is one: the
    /// one that holds every row it names, or any shard for what reads only
    /// tables that every shard holds whole.
    std::optional<std::uint32_t> shard_for(const codec::Request& request);
    /// The connections to one shard, as `whole`'s are made: shard `n` of
    /// `shop` is the database `shop--n`.
    std::shared_ptr<Pool> pool(const Pool& whole, std::uint32_t shard);
    /// Closes the idle connections to the shards.
    void clear();

private:
    mutable std::mutex mutex_;
    std::shared_ptr<const ShardMap> map_;
    /// The connections to each shard this client has sent something, by
    /// its number.
    std::map<std::uint32_t, std::shared_ptr<Pool>> pools_;
    /// Which shard is next asked what any shard can answer.
    std::atomic<std::uint32_t> next_{0};
};

class Lease;

/// A transaction of a sharded database: begun on each shard a statement of
/// it comes to, with the one clock, and ended on all of them at once.
///
/// A statement inside it names its shard, or reads tables every shard
/// holds whole. A transaction that stays on one shard is that shard's, and
/// commits there as on any database. One that came to several commits
/// through the database's order: each shard seals its part (ends it
/// without committing, keeping its requests), and a server that answers
/// for the database has every shard run its part again at one place in
/// the order, where each request must answer as it did.
class Across {
public:
    /// `whole` is the connections to the database itself.
    Across(std::shared_ptr<Pool> whole, std::shared_ptr<Shards> shards, TxnKind kind, std::int64_t lock_wait_ms);
    ~Across();
    Across(const Across&) = delete;
    Across& operator=(const Across&) = delete;

    /// Whether it has begun on more than one shard.
    bool spans() const noexcept { return open_.size() > 1; }
    codec::Response call(const codec::Request& request);
    /// Commits the transaction, or rolls it back, on every shard it has
    /// begun on.
    void finish(bool commit);

private:
    std::uint32_t shard_for(const codec::Request& request);
    Lease& on(std::uint32_t shard);
    /// Refuses an exclusive transaction a second shard.
    void second();
    /// Whether the transaction is begun on `shard` with `request`, its
    /// first statement there, in one round trip.
    bool with_begin(std::uint32_t shard, const codec::Request& request) const;
    /// Begins the transaction on `shard` with its first statement there,
    /// and answers what the statement does.
    codec::Response begin_with(std::uint32_t shard, const codec::Request& request);
    /// Sends a shard the transaction's begin and its first statement there.
    codec::Response first(std::uint32_t shard, std::unique_ptr<Lease> lease, const codec::RequestPtr& statement);
    /// Begins the transaction on a shard's connection.
    void begin(std::uint32_t shard, Lease& lease);
    /// Takes the time and the ticket a shard answered an optimistic
    /// transaction's beginning with.
    void begun(std::uint32_t shard, const std::vector<codec::Response>& answers);
    codec::Response savepoint(const codec::Request& request, const std::string& name);
    codec::Response statement(const codec::Request& request);

    std::shared_ptr<Pool> whole_;
    std::shared_ptr<Shards> shards_;
    TxnKind kind_;
    std::int64_t lock_wait_ms_;
    /// What `now()` reads in it, once it has begun somewhere.
    std::optional<std::int64_t> time_;
    /// The shards it has begun on, each with the connection it holds, in
    /// the order it came to them.
    std::vector<std::pair<std::uint32_t, std::unique_ptr<Lease>>> open_;
    /// The ticket each shard gave an optimistic transaction when it began
    /// there, for its part once sealed: the seals go with the commit that
    /// names them.
    std::vector<std::pair<std::uint32_t, Bytes>> tickets_;
    /// The savepoints that stand, the oldest first: a shard it comes to
    /// later is given them before anything else.
    std::vector<std::string> savepoints_;
    /// It was refused a second shard, as its first shard's only writer: it
    /// can only be ended, and nothing of it takes effect.
    bool refused_ = false;
    /// A statement of it failed: only a rollback is left.
    bool failed_ = false;
};

}  // namespace hoie::database::detail

#endif
