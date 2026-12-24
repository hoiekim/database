// How values, expressions, queries and definitions are written as bytes.
//
// This is docs/PROTOCOL.md in code, and the counterpart of the server's
// protocol/src/codec.rs: integers are little-endian or varints, strings
// and lists carry their length first, and every choice between kinds is
// one tag byte. protocol/fixtures/vectors.json holds messages and the
// bytes they must come out as; tests/vectors.cpp checks this file
// against it.
//
// An application needs none of this: the client writes its requests and
// reads their answers. It is here for a connection that is not a socket
// (see Transport in connection.hpp) and for the tests.

#ifndef HOIE_DATABASE_CODEC_HPP
#define HOIE_DATABASE_CODEC_HPP

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include "ast.hpp"
#include "errors.hpp"
#include "values.hpp"

namespace hoie::database::codec {

/// The version of the protocol this client speaks.
inline constexpr std::uint32_t PROTOCOL_VERSION = 12;
/// The largest frame either side accepts.
inline constexpr std::size_t MAX_FRAME = 256u * 1024u * 1024u;
/// How deep expressions, queries, lists and list types may nest.
inline constexpr unsigned MAX_DEPTH = 100;

/// Writes the wire's integers and strings. Every integer is checked
/// against its field's width before it is written: a number that does not
/// fit is refused with `std::out_of_range`, never wrapped. Text that is
/// not UTF-8 is refused with `std::invalid_argument`.
class Writer {
public:
    Bytes buf;

    void u8(std::uint64_t v);
    void flag(bool v);
    void u16(std::uint64_t v);
    void u32(std::uint64_t v);
    /// An unsigned 64-bit number, seven bits to a byte.
    void varint(std::uint64_t v);
    /// A number from a signed field that the wire holds unsigned: a
    /// negative one is refused.
    void count(std::int64_t v);
    /// A signed integer, small in either direction staying short.
    void zigzag(std::int64_t v);
    void f64(double v);
    void raw(const std::uint8_t* data, std::size_t len);
    void blob(const Bytes& v);
    void text(std::string_view v);
    void opt_text(const std::optional<std::string>& v);
    void texts(const std::vector<std::string>& v);

    /// Counts a level of nesting, refusing more than `MAX_DEPTH` as the
    /// server does when it reads them.
    void enter();
    void leave() noexcept { --depth_; }

private:
    unsigned depth_ = 0;
};

/// Reads what a `Writer` writes. Anything that does not read whole is a
/// `ProtocolError`.
class Reader {
public:
    Reader(const std::uint8_t* data, std::size_t len) : data_(data), len_(len) {}
    explicit Reader(const Bytes& buf) : Reader(buf.data(), buf.size()) {}

    std::size_t remaining() const noexcept { return len_ - pos_; }
    std::size_t position() const noexcept { return pos_; }
    const std::uint8_t* take(std::size_t n);
    std::uint8_t u8();
    bool flag();
    std::uint16_t u16();
    std::uint32_t u32();
    std::uint64_t varint();
    /// A varint that must fit a signed 64-bit field.
    std::int64_t count64();
    std::int64_t zigzag();
    double f64();
    /// A count of items that each take at least one byte, so a count
    /// larger than what is left is a lie.
    std::size_t count();
    Bytes blob();
    std::string text();
    std::optional<std::string> opt_text();
    std::vector<std::string> texts();
    void enter();
    void leave() noexcept { --depth_; }
    /// Fails if any byte is left over.
    void finish() const;

private:
    const std::uint8_t* data_;
    std::size_t len_;
    std::size_t pos_ = 0;
    unsigned depth_ = 0;
};

// Values, types, expressions, statements and definitions, each both ways.
void put_value(Writer& w, const Value& v);
Value get_value(Reader& r);
void put_type(Writer& w, const Type& t);
Type get_type(Reader& r);
void put_expr(Writer& w, const ast::Expr& e);
ast::ExprPtr get_expr(Reader& r);
void put_query(Writer& w, const ast::QuerySpec& q);
ast::QuerySpec get_query(Reader& r);
void put_insert(Writer& w, const ast::InsertSpec& i);
ast::InsertSpec get_insert(Reader& r);
void put_update(Writer& w, const ast::UpdateSpec& u);
ast::UpdateSpec get_update(Reader& r);
void put_delete(Writer& w, const ast::DeleteSpec& d);
ast::DeleteSpec get_delete(Reader& r);
void put_column(Writer& w, const ast::ColumnSpec& c);
ast::ColumnSpec get_column(Reader& r);
void put_index(Writer& w, const ast::IndexSpec& i);
ast::IndexSpec get_index(Reader& r);
void put_table(Writer& w, const ast::TableSpec& t);
ast::TableSpec get_table(Reader& r);

// ------------------------------------------------------------ requests

/// A request inside another (`Prepared`, `BeginWith`, `Batch`,
/// `Explain`, `Shard::BeginWith`), shared: those that hold one never
/// change it.
struct Boxed;
using RequestPtr = std::shared_ptr<const Boxed>;

namespace request {
struct Hello {
    std::uint32_t version = PROTOCOL_VERSION;
    std::string database;
    std::string password;
    std::string client;
};
struct Ping {};
struct Begin {
    TxnKind txn = TxnKind::Exclusive;
    std::int64_t lock_wait_ms = 0;
};
struct Commit {};
struct Rollback {};
struct Savepoint {
    std::string name;
};
struct RollbackTo {
    std::string name;
};
struct Release {
    std::string name;
};
struct Query {
    ast::QuerySpec query;
};
struct Insert {
    ast::InsertSpec insert;
};
struct Update {
    ast::UpdateSpec update;
};
struct Delete {
    ast::DeleteSpec del;
};
struct CreateTable {
    ast::TableSpec table;
    bool if_not_exists = false;
};
struct DropTable {
    std::string name;
    bool if_exists = false;
};
struct AddColumn {
    std::string table;
    ast::ColumnSpec column;
    bool if_not_exists = false;
};
struct DropColumn {
    std::string table;
    std::string column;
    bool if_exists = false;
};
struct CreateIndex {
    std::string table;
    ast::IndexSpec index;
    bool if_not_exists = false;
};
struct DropIndex {
    std::string table;
    std::string index;
    bool if_exists = false;
};
struct Ddl {
    std::variant<CreateTable, DropTable, AddColumn, DropColumn, CreateIndex, DropIndex> change;
};
struct Describe {};
struct Lock {
    std::string name;
    std::int64_t wait_ms = 0;
};
struct Unlock {
    std::string name;
};
struct Now {};
struct CreateDatabase {
    std::string name;
    std::string password;
    bool if_not_exists = false;
};
struct DropDatabase {
    std::string name;
    bool if_exists = false;
};
struct SetPassword {
    std::string name;
    std::string password;
};
struct ListDatabases {};
struct Checkpoint {};
struct Check {};
struct Stats {};
struct Dump {
    std::vector<std::string> databases;
};
struct RestoreBegin {
    bool replace = false;
};
struct RestoreChunk {
    Bytes chunk;
};
struct RestoreEnd {};
struct CreateRole {
    std::string name;
    std::string password;
    bool if_not_exists = false;
};
struct DropRole {
    std::string name;
    bool if_exists = false;
};
struct SetRolePassword {
    std::string name;
    std::string password;
};
struct Grant {
    std::string role;
    /// None for every table of the database.
    std::optional<std::string> table;
    Rights rights;
};
struct Revoke {
    std::string role;
    std::optional<std::string> table;
    Rights rights;
};
struct ListRoles {};
struct Base {
    std::vector<std::string> databases;
};
struct Archive {
    std::string history;
    bool commits = false;
};
struct Recover {
    std::string from;
    Moment to;
    std::string target;
    bool replace = false;
    std::string password;
};
struct Hold {
    std::string name;
};
struct Attach {
    std::string name;
    bool force = false;
};
struct Detach {
    std::string name;
};
struct CreateSharded {
    std::string name;
    std::string password;
    /// How many shards the database is split into.
    std::uint32_t shards = 0;
    bool if_not_exists = false;
};
/// Makes a database sharded where it is: `Shard` of docs/PROTOCOL.md's
/// administrative requests.
struct ShardDatabase {
    std::string name;
    /// How many shards the database has at least once it is answered.
    std::uint32_t shards = 0;
    /// Each table of a database that is not sharded, in the order given,
    /// with the columns it is split by; none for a reference table. Empty
    /// for a database that is sharded already.
    std::vector<std::pair<std::string, std::vector<std::string>>> tables;
};
struct Admin {
    std::variant<CreateDatabase, DropDatabase, SetPassword, ListDatabases, Checkpoint, Check, Stats, Dump, RestoreBegin, RestoreChunk, RestoreEnd,
                 CreateRole, DropRole, SetRolePassword, Grant, Revoke, ListRoles, Base, Archive, Recover, Hold, Attach, Detach, CreateSharded, ShardDatabase>
        action;
};
/// What a sharded database, or one of its shards, is asked that another
/// database is not. Of the kinds docs/PROTOCOL.md lists under "The request
/// `Shard`", these are the ones the client sends: the others are for the
/// servers of a cluster.
struct Shard {
    /// Asks for the shard map, which is answered as text: see "The shard
    /// map" in docs/PROTOCOL.md.
    struct Map {};
    /// Makes a table, and says how its rows are split between the shards.
    struct CreateTable {
        ast::TableSpec table;
        /// How many of the first columns of the primary key are the shard
        /// key; 0 for a reference table, copied whole into every shard.
        std::uint32_t key = 0;
        bool if_not_exists = false;
    };
    /// Begins an optimistic transaction on a shard, its clock at `at`
    /// (microseconds since the epoch, the time it began at on the first
    /// shard it came to) or, with none, at the shard's own: answered with
    /// that time.
    struct Begin {
        std::optional<std::int64_t> at;
    };
    /// `Begin`, which also gives the transaction the ticket its part will
    /// be sealed under, and the transaction's first statement on the shard
    /// if there is one (null: none), in one round trip: answered with the
    /// time, the ticket, then the statement's answer. From protocol
    /// version 12.
    struct BeginWith {
        std::optional<std::int64_t> at;
        RequestPtr statement;
    };
    /// Ends a shard's part of a transaction across shards without
    /// committing it: answered with a ticket of 16 bytes.
    struct Seal {};
    /// Asked of the database itself: commits a transaction across shards
    /// from each shard's number and the ticket it sealed its part with, on
    /// every shard or on none.
    struct Commit {
        std::vector<std::pair<std::uint32_t, Bytes>> parts;
    };
    std::variant<CreateTable, Map, Begin, Seal, Commit, BeginWith> asked;
};
}  // namespace request

namespace request {
/// A statement the connection keeps under `id`: sent with it the first
/// time, and named by the number alone after that. See "Prepared
/// statements" in docs/PROTOCOL.md.
struct Prepared {
    std::uint64_t id = 0;
    /// Null to name a statement the connection keeps.
    RequestPtr statement;
    std::vector<Value> params;
};
/// A `Begin` and the transaction's first statement in one.
struct BeginWith {
    TxnKind kind = TxnKind::Exclusive;
    std::int64_t lock_wait_ms = 0;
    RequestPtr statement;
};
struct BatchItem {
    RequestPtr statement;
    std::optional<std::uint64_t> expect;
};
/// Statements run as one transaction, in one request.
struct Batch {
    std::vector<BatchItem> items;
};
/// A query run for what it read in place of its rows.
struct Explain {
    RequestPtr statement;
};
}  // namespace request

/// One request. Its alternatives are in the order of their tags on the
/// wire, from 1.
using Request = std::variant<request::Hello, request::Ping, request::Begin, request::Commit, request::Rollback, request::Savepoint, request::RollbackTo,
                             request::Release, request::Query, request::Insert, request::Update, request::Delete, request::Ddl, request::Describe,
                             request::Lock, request::Unlock, request::Now, request::Admin, request::Prepared, request::BeginWith, request::Batch,
                             request::Explain, request::Shard>;

struct Boxed {
    Request request;
};

/// A request put behind a shared pointer, to stand inside another.
RequestPtr boxed(Request request);

/// A request as the payload of one frame: how long the server may spend on
/// it, in milliseconds (0 for no limit beyond the server's own), then the
/// request.
Bytes encode_request(const Request& request, std::uint64_t timeout_ms);

// ----------------------------------------------------------- responses

/// Rows a statement returned, as the wire carries them.
struct RowSet {
    std::vector<std::string> columns;
    std::vector<std::vector<Value>> rows;
    /// Rows inserted, updated or deleted by a write; rows returned by a
    /// read.
    std::uint64_t affected = 0;
    /// For a query `with_total`: rows before offset and limit.
    std::optional<std::uint64_t> total;
};

namespace response {
struct Ok {};
struct Hello {
    std::uint32_t version = 0;
    std::string server;
};
struct Rows {
    RowSet rows;
    /// Whether another frame of the same result follows.
    bool more = false;
};
struct Tables {
    std::vector<ast::TableSpec> tables;
};
struct Flag {
    bool value = false;
};
struct Time {
    std::int64_t micros = 0;
};
struct Names {
    std::vector<std::string> names;
};
struct Text {
    std::string text;
};
struct Chunk {
    Bytes chunk;
};
struct Error {
    DbError error;
};
}  // namespace response

/// One response frame. Its alternatives are in the order of their tags on
/// the wire, from 1.
using Response = std::variant<response::Ok, response::Hello, response::Rows, response::Tables, response::Flag, response::Time, response::Names,
                              response::Text, response::Chunk, response::Error>;

/// Reads the payload of one frame from the server.
Response decode_response(const std::uint8_t* frame, std::size_t len);
inline Response decode_response(const Bytes& frame) {
    return decode_response(frame.data(), frame.size());
}

/// The error an error response carries, after its tag.
DbError get_error(Reader& r);

}  // namespace hoie::database::codec

#endif
