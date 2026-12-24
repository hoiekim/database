// The client: the pool, statements, transactions, named locks and
// administration.

#include "hoie/database/client.hpp"

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <deque>
#include <exception>
#include <istream>
#include <mutex>
#include <ostream>
#include <streambuf>
#include <thread>

#include "pool.hpp"
#include "shards.hpp"

namespace hoie::database {

using codec::Request;
using codec::Response;
namespace rq = codec::request;
namespace rs = codec::response;

namespace {

DbError unexpected(const std::string& what) {
    return DbError(ErrorCode::Connection, "the server answered " + what + " with something else");
}

DbError already_ended() {
    return DbError(ErrorCode::TransactionAborted, "the transaction has already ended");
}

Rows rows_of(Response response) {
    auto* rows = std::get_if<rs::Rows>(&response);
    if (rows == nullptr) {
        throw unexpected("a statement");
    }
    return Rows(std::move(rows->rows));
}

void ok(const Response& response) {
    if (!std::holds_alternative<rs::Ok>(response)) {
        throw unexpected("a command");
    }
}

}  // namespace

// -------------------------------------------------------------------- pool

namespace detail {

void Lease::release() noexcept {
    if (conn_) {
        const bool keep = !conn_->broken() && !conn_->gone() && !held;
        pool_->give_back(std::move(conn_), keep, generation_);
    }
    pool_.reset();
}

Pool::Pool(Config config, Connector connector) : config_(std::move(config)), connector_(std::move(connector)), free_(std::max<std::size_t>(1, config_.pool_size)) {}

Pool::~Pool() = default;

Lease Pool::acquire() {
    {
        std::unique_lock<std::mutex> lock(mutex_);
        freed_.wait(lock, [&] { return free_ > 0; });
        --free_;
    }
    try {
        for (;;) {
            std::unique_ptr<Conn> conn;
            std::uint64_t generation;
            {
                std::lock_guard<std::mutex> lock(mutex_);
                if (!idle_.empty()) {
                    conn = std::move(idle_.back());
                    idle_.pop_back();
                }
                generation = generation_;
                if (!conn && !connector_ && config_.tls && !config_.socket && !context_) {
                    context_ = tls_context(*config_.tls);
                }
            }
            if (!conn) {
                auto made = std::make_unique<Conn>(config_, context_, connector_ ? &connector_ : nullptr);
                if (made->sharded()) {
                    sharded_.store(true, std::memory_order_relaxed);
                }
                return Lease(shared_from_this(), std::move(made), generation);
            }
            if (Conn::Clock::now() - conn->last_used() > IDLE_CHECK) {
                try {
                    conn->call(rq::Ping{});
                } catch (const DbError&) {
                    continue;
                }
            }
            return Lease(shared_from_this(), std::move(conn), generation);
        }
    } catch (...) {
        give_slot();
        throw;
    }
}

void Pool::give_slot() noexcept {
    {
        std::lock_guard<std::mutex> lock(mutex_);
        ++free_;
    }
    freed_.notify_one();
}

void Pool::give_back(std::unique_ptr<Conn> conn, bool keep, std::uint64_t generation) noexcept {
    {
        std::lock_guard<std::mutex> lock(mutex_);
        keep = keep && generation == generation_;
        if (keep) {
            try {
                idle_.push_back(std::move(conn));
            } catch (...) {
                // No room to keep it: it is closed below instead.
            }
        }
        ++free_;
    }
    freed_.notify_one();
    // Closed outside the lock: closing a connection may wait on its peer.
    conn.reset();
}

void Pool::clear() {
    std::vector<std::unique_ptr<Conn>> idle;
    std::shared_ptr<Shards> shards;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        ++generation_;
        idle.swap(idle_);
        shards = shards_;
    }
    if (shards) {
        shards->clear();
    }
}

std::shared_ptr<Pool> Pool::of(std::string database) const {
    Config config = config_;
    config.database = std::move(database);
    return std::make_shared<Pool>(std::move(config), connector_);
}

std::shared_ptr<Shards> Pool::shards() {
    if (!sharded()) {
        return nullptr;
    }
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (shards_) {
            return shards_;
        }
    }
    std::lock_guard<std::mutex> reading(reading_);
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (shards_) {
            return shards_;
        }
    }
    std::shared_ptr<Shards> read = Shards::read(*this);
    std::lock_guard<std::mutex> lock(mutex_);
    shards_ = read;
    return read;
}

void Pool::age_idle(std::chrono::seconds ago) {
    std::lock_guard<std::mutex> lock(mutex_);
    for (auto& conn : idle_) {
        conn->set_last_used(Conn::Clock::now() - ago);
    }
}

std::size_t Pool::idle_count() {
    std::lock_guard<std::mutex> lock(mutex_);
    return idle_.size();
}

void Pool::note_first_run(bool conflicted, std::uint32_t stood_for) noexcept {
    std::uint32_t n = conflicts_.load(std::memory_order_relaxed);
    for (;;) {
        const std::uint32_t next = conflicted ? std::min(n + 2, CONFLICTS_MOST) : (n > stood_for ? n - stood_for : 0);
        if (conflicts_.compare_exchange_weak(n, next, std::memory_order_relaxed)) return;
    }
}

bool Pool::contended() const noexcept {
    return conflicts_.load(std::memory_order_relaxed) >= CONFLICTS_MANY;
}

std::uint32_t Pool::first_run() noexcept {
    if (!contended()) return 1;
    return begun_contended_.fetch_add(1, std::memory_order_relaxed) % PROBE_EVERY == 0 ? PROBE_EVERY : 0;
}

}  // namespace detail

// -------------------------------------------------------------------- rows

const Value& Row::by_name(std::string_view name) const {
    if (const Value* v = find(name)) {
        return *v;
    }
    throw std::out_of_range("no column '" + std::string(name) + "' in the result");
}

const Value* Row::find(std::string_view name) const noexcept {
    const std::vector<std::string>& names = *columns_;
    for (std::size_t i = 0; i < names.size() && i < values_.size(); ++i) {
        if (names[i] == name) {
            return &values_[i];
        }
    }
    return nullptr;
}

Rows::Rows(codec::RowSet rows)
    : columns_(std::make_shared<const std::vector<std::string>>(std::move(rows.columns))), affected_(rows.affected), total_(rows.total) {
    rows_.reserve(rows.rows.size());
    for (std::vector<Value>& values : rows.rows) {
        rows_.emplace_back(columns_, std::move(values));
    }
}

std::optional<Row> Rows::opt() const {
    if (rows_.empty()) {
        return std::nullopt;
    }
    return rows_.front();
}

const Row& Rows::one() const {
    if (rows_.size() == 1) {
        return rows_.front();
    }
    if (rows_.empty()) {
        throw DbError(ErrorCode::NotFound, "expected one row, got none");
    }
    throw DbError(ErrorCode::InvalidRequest, "expected one row, got several");
}

std::vector<Value> Rows::column(std::size_t index) const {
    std::vector<Value> out;
    for (const Row& row : rows_) {
        out.push_back(row[index]);
    }
    return out;
}

std::vector<Value> Rows::column(std::string_view name) const {
    std::vector<Value> out;
    for (const Row& row : rows_) {
        out.push_back(row[name]);
    }
    return out;
}

// ---------------------------------------------------------------------- db

Rows Db::query(const Query& query) {
    return rows_of(call(rq::Query{query.spec()}));
}

std::optional<Row> Db::query_opt(const Query& query) {
    return this->query(query).opt();
}

Row Db::query_one(const Query& query) {
    return this->query(query).one();
}

std::optional<Row> Db::get(std::string_view table, std::vector<Expr> key) {
    return query_opt(Query::table(table).key(std::move(key)));
}

Rows Db::insert(const Insert& insert) {
    return rows_of(call(rq::Insert{insert.spec()}));
}

Rows Db::update(const Update& update) {
    return rows_of(call(rq::Update{update.spec()}));
}

Rows Db::delete_(const Delete& del) {
    return rows_of(call(rq::Delete{del.spec()}));
}

Rows Db::execute(const Prepared& prepared, std::vector<Value> params) {
    return rows_of(call(prepared.run(std::move(params))));
}

namespace {

Explained explained(Response response) {
    const Rows rows = rows_of(std::move(response));
    const Row& row = rows.one();
    const auto figure = [&](const char* column) {
        const Value& v = row[column];
        if (!v.is<std::int64_t>()) throw unexpected("explain");
        return static_cast<std::uint64_t>(std::max<std::int64_t>(v.get<std::int64_t>(), 0));
    };
    Explained out;
    out.index_entries = figure("index_entries");
    out.rows_read = figure("rows_read");
    out.rows_returned = figure("rows_returned");
    out.took = std::chrono::microseconds(static_cast<std::int64_t>(std::min<std::uint64_t>(figure("micros"), INT64_MAX)));
    const Value& way = row["way"];
    if (!way.is<std::string>()) throw unexpected("explain");
    out.way = way.get<std::string>();
    return out;
}

}  // namespace

Explained Db::explain(const Query& query) {
    return explained(call(rq::Explain{codec::boxed(rq::Query{query.spec()})}));
}

Explained Db::explain_prepared(const Prepared& prepared, std::vector<Value> params) {
    return explained(call(rq::Explain{codec::boxed(prepared.run(std::move(params)))}));
}

// ---------------------------------------------------------------- prepared

Prepared::Prepared(Request statement) : statement_(codec::boxed(std::move(statement))) {
    static std::atomic<std::uint64_t> next{1};
    id_ = next.fetch_add(1, std::memory_order_relaxed);
}

Prepared::Prepared(const Query& query) : Prepared(Request(rq::Query{query.spec()})) {}
Prepared::Prepared(const Insert& insert) : Prepared(Request(rq::Insert{insert.spec()})) {}
Prepared::Prepared(const Update& update) : Prepared(Request(rq::Update{update.spec()})) {}
Prepared::Prepared(const Delete& del) : Prepared(Request(rq::Delete{del.spec()})) {}

rq::Prepared Prepared::run(std::vector<Value> params) const {
    return rq::Prepared{id_, statement_, std::move(params)};
}

Batch Batch::with(Request statement) const {
    Batch out = *this;
    out.items_.push_back(rq::BatchItem{codec::boxed(std::move(statement)), std::nullopt});
    return out;
}

Batch Batch::add(const Query& query) const {
    return with(rq::Query{query.spec()});
}
Batch Batch::add(const Insert& insert) const {
    return with(rq::Insert{insert.spec()});
}
Batch Batch::add(const Update& update) const {
    return with(rq::Update{update.spec()});
}
Batch Batch::add(const Delete& del) const {
    return with(rq::Delete{del.spec()});
}
Batch Batch::add_prepared(const Prepared& prepared, std::vector<Value> params) const {
    return with(prepared.run(std::move(params)));
}

Batch Batch::expect(std::int64_t rows) const {
    if (rows < 0) {
        throw std::out_of_range(std::to_string(rows) + " is not a number of rows a statement can affect");
    }
    Batch out = *this;
    if (!out.items_.empty()) {
        out.items_.back().expect = static_cast<std::uint64_t>(rows);
    }
    return out;
}

void Db::ddl(rq::Ddl change) {
    ok(call(std::move(change)));
}

void Db::create_table(const TableDef& table) {
    ddl({rq::CreateTable{table.spec(), false}});
}
void Db::create_table_if_not_exists(const TableDef& table) {
    ddl({rq::CreateTable{table.spec(), true}});
}
void Db::drop_table(std::string_view name) {
    ddl({rq::DropTable{std::string(name), false}});
}
void Db::drop_table_if_exists(std::string_view name) {
    ddl({rq::DropTable{std::string(name), true}});
}
void Db::add_column(std::string_view table, const ColumnDef& column) {
    ddl({rq::AddColumn{std::string(table), column.spec(), false}});
}
void Db::add_column_if_not_exists(std::string_view table, const ColumnDef& column) {
    ddl({rq::AddColumn{std::string(table), column.spec(), true}});
}
void Db::drop_column(std::string_view table, std::string_view column) {
    ddl({rq::DropColumn{std::string(table), std::string(column), false}});
}
void Db::drop_column_if_exists(std::string_view table, std::string_view column) {
    ddl({rq::DropColumn{std::string(table), std::string(column), true}});
}
void Db::create_index(std::string_view table, const IndexDef& index) {
    ddl({rq::CreateIndex{std::string(table), index.spec(), false}});
}
void Db::create_index_if_not_exists(std::string_view table, const IndexDef& index) {
    ddl({rq::CreateIndex{std::string(table), index.spec(), true}});
}
void Db::drop_index(std::string_view table, std::string_view index) {
    ddl({rq::DropIndex{std::string(table), std::string(index), false}});
}
void Db::drop_index_if_exists(std::string_view table, std::string_view index) {
    ddl({rq::DropIndex{std::string(table), std::string(index), true}});
}

std::vector<ast::TableSpec> Db::describe() {
    Response response = call(rq::Describe{});
    auto* tables = std::get_if<rs::Tables>(&response);
    if (tables == nullptr) {
        throw unexpected("describe");
    }
    return std::move(tables->tables);
}

std::optional<ast::TableSpec> Db::describe_table(std::string_view name) {
    for (ast::TableSpec& table : describe()) {
        if (table.name == name) {
            return std::move(table);
        }
    }
    return std::nullopt;
}

Timestamp Db::now() {
    const Response response = call(rq::Now{});
    const auto* time = std::get_if<rs::Time>(&response);
    if (time == nullptr) {
        throw unexpected("now");
    }
    return timestamp_from_micros(time->micros);
}

// ------------------------------------------------------------- transaction

struct Transaction::State {
    std::mutex mutex;
    std::optional<detail::Lease> lease;
    /// In a sharded database: the transaction as it is on each shard it
    /// has come to, in place of `lease`. None once it has ended.
    std::unique_ptr<detail::Across> across;
    std::atomic<bool> spans{false};
    /// How to begin it, while it has not begun on the server: its first
    /// statement takes the begin along.
    std::optional<rq::Begin> pending;
    std::atomic<bool> conflicted{false};
    std::atomic<bool> several_shards{false};

    void note(const DbError& e) noexcept {
        if (e.code() == ErrorCode::Conflict) {
            conflicted = true;
        }
        if (e.code() == ErrorCode::SeveralShards) {
            several_shards = true;
        }
    }
};

Transaction::Transaction(detail::Lease lease) : state_(std::make_unique<State>()) {
    state_->lease.emplace(std::move(lease));
}

Transaction::Transaction(detail::Lease lease, rq::Begin begin) : state_(std::make_unique<State>()) {
    state_->lease.emplace(std::move(lease));
    state_->pending = begin;
}

Transaction::Transaction(std::unique_ptr<detail::Across> across) : state_(std::make_unique<State>()) {
    state_->across = std::move(across);
}

Transaction::Transaction(Transaction&&) noexcept = default;

Transaction& Transaction::operator=(Transaction&& other) noexcept {
    if (this != &other) {
        abandon();
        state_ = std::move(other.state_);
    }
    return *this;
}

Transaction::~Transaction() {
    abandon();
}

Response Transaction::call(const Request& request) {
    if (!state_) {
        throw already_ended();
    }
    std::lock_guard<std::mutex> lock(state_->mutex);
    if (detail::Across* across = state_->across.get()) {
        try {
            Response answer = across->call(request);
            state_->spans = state_->spans || across->spans();
            return answer;
        } catch (const DbError& e) {
            state_->spans = state_->spans || across->spans();
            state_->note(e);
            throw;
        }
    }
    if (!state_->lease || !state_->lease->has_conn()) {
        throw already_ended();
    }
    detail::Lease& lease = *state_->lease;
    const std::optional<rq::Begin> begin = state_->pending;
    state_->pending.reset();
    // Its first statement: the server begins the transaction and runs the
    // statement in it. Whatever it answers, the connection then carries a
    // transaction that has to be ended (see `BeginWith`).
    const auto undo = [&] {
        if (begin && lease.conn().never_left()) {
            // Refused here, before it was sent (too large to send, a value
            // out of range): the server has begun nothing. The transaction
            // is still to begin, with whatever statement comes next; were
            // it taken for begun, that statement would go out alone.
            state_->pending = begin;
            lease.held = false;
        }
    };
    try {
        if (!begin) {
            return lease.conn().call(request);
        }
        lease.held = true;
        return lease.conn().call(rq::BeginWith{begin->txn, begin->lock_wait_ms, codec::boxed(request)});
    } catch (const DbError& e) {
        undo();
        state_->note(e);
        throw;
    } catch (...) {
        undo();
        throw;
    }
}

void Transaction::finish(const Request& request) {
    if (!state_) {
        throw already_ended();
    }
    Response response;
    {
        std::lock_guard<std::mutex> lock(state_->mutex);
        if (std::unique_ptr<detail::Across> across = std::move(state_->across)) {
            try {
                across->finish(std::holds_alternative<rq::Commit>(request));
            } catch (const DbError& e) {
                state_->note(e);
                throw;
            }
            return;
        }
        std::optional<detail::Lease> lease = std::move(state_->lease);
        state_->lease.reset();
        if (!lease || !lease->has_conn()) {
            throw already_ended();
        }
        if (state_->pending) {
            // It ran no statement, so it never began: there is nothing on
            // the server to end.
            state_->pending.reset();
            return;
        }
        // Whatever the answer, the transaction is over: the connection goes
        // back to the pool, or is closed if the answer was not read whole.
        lease->held = false;
        try {
            response = lease->conn().call(request);
        } catch (const DbError& e) {
            state_->note(e);
            throw;
        }
    }
    ok(response);
}

bool Transaction::ended() const noexcept {
    if (!state_) {
        return true;
    }
    std::lock_guard<std::mutex> lock(state_->mutex);
    return !state_->lease.has_value() && !state_->across;
}

bool Transaction::conflicted() const noexcept {
    return state_ && state_->conflicted;
}

bool Transaction::came_to_several_shards() const noexcept {
    return state_ && state_->several_shards;
}

bool Transaction::spans_shards() const noexcept {
    return state_ && state_->spans;
}

void Transaction::commit() {
    finish(rq::Commit{});
}

void Transaction::rollback() {
    finish(rq::Rollback{});
}

void Transaction::savepoint(std::string_view name) {
    ok(call(rq::Savepoint{std::string(name)}));
}

void Transaction::rollback_to(std::string_view name) {
    ok(call(rq::RollbackTo{std::string(name)}));
}

void Transaction::release(std::string_view name) {
    ok(call(rq::Release{std::string(name)}));
}

void Transaction::abandon() noexcept {
    if (ended()) {
        return;
    }
    try {
        rollback();
    } catch (...) {
        // The rollback could not be sent or was refused: the connection
        // was then closed, which rolls the transaction back on the server.
    }
}

// --------------------------------------------------------------- lock guard

LockGuard::LockGuard(detail::Lease lease, std::string name) : lease_(std::make_unique<detail::Lease>(std::move(lease))), name_(std::move(name)) {}

LockGuard::LockGuard(LockGuard&&) noexcept = default;

LockGuard& LockGuard::operator=(LockGuard&& other) noexcept {
    if (this != &other) {
        try {
            unlock();
        } catch (...) {
            // See the destructor.
        }
        lease_ = std::move(other.lease_);
        name_ = std::move(other.name_);
    }
    return *this;
}

LockGuard::~LockGuard() {
    try {
        unlock();
    } catch (...) {
        // The connection, closed for not having been told, gave the lock up.
    }
}

void LockGuard::unlock() {
    std::unique_ptr<detail::Lease> lease = std::move(lease_);
    if (!lease || !lease->has_conn()) {
        return;
    }
    // Released when it goes out of scope: back to the pool if the lock was
    // given up, closed (which gives the lock up too) if not.
    ok(lease->conn().call(rq::Unlock{name_}));
    lease->held = false;
}

// ------------------------------------------------------------------ client

Client::Client(Config config, Connector connector) : pool_(std::make_shared<detail::Pool>(std::move(config), std::move(connector))) {}

Client Client::lazy(std::string_view url) {
    return Client(Config::from_url(url));
}

Client Client::lazy(Config config, Connector connector) {
    return Client(std::move(config), std::move(connector));
}

Client Client::connect(std::string_view url) {
    Client client = lazy(url);
    client.ping();
    return client;
}

Client Client::connect(Config config, Connector connector) {
    Client client = lazy(std::move(config), std::move(connector));
    client.ping();
    return client;
}

const Config& Client::config() const noexcept {
    return pool_->config();
}

namespace {

/// Whether a request may go straight to a shard: a statement or a batch,
/// which on a client is outside a transaction.
bool for_a_shard(const Request& request) noexcept {
    return std::holds_alternative<rq::Query>(request) || std::holds_alternative<rq::Insert>(request) || std::holds_alternative<rq::Update>(request) ||
           std::holds_alternative<rq::Delete>(request) || std::holds_alternative<rq::Prepared>(request) || std::holds_alternative<rq::Batch>(request);
}

/// Sends `request` with `call` on a connection of `whole`. Of a sharded
/// database, a statement or a batch goes straight to the shard that holds
/// every row it names, if there is one.
template <class Call>
auto send(detail::Pool& whole, const Request& request, Call call) -> decltype(call(std::declval<Conn&>())) {
    if (std::shared_ptr<detail::Shards> shards = for_a_shard(request) ? whole.shards() : nullptr) {
        if (std::optional<std::uint32_t> shard = shards->shard_for(request)) {
            try {
                detail::Lease lease = shards->pool(whole, *shard)->acquire();
                return call(lease.conn());
            } catch (const DbError& e) {
                if (e.code() != ErrorCode::WrongShard) {
                    throw;
                }
            }
            // The map this client keeps is old: it is read again, and the
            // statement, which the shard did not run, goes the long way
            // this once.
            shards->read_again(whole);
        }
    }
    detail::Lease lease = whole.acquire();
    return call(lease.conn());
}

}  // namespace

Response Client::call(const Request& request) {
    return send(*pool_, request, [&](Conn& conn) { return conn.call(request); });
}

void Client::ping() {
    ok(call(rq::Ping{}));
}

void Client::close() {
    pool_->clear();
}

namespace {

/// Names as a refusal lists them: `["customer", "n"]`.
std::string listed(const std::vector<std::string>& names) {
    std::string out = "[";
    for (const std::string& name : names) {
        if (out.size() > 1) out += ", ";
        out += detail::quoted(name);
    }
    out += ']';
    return out;
}

}  // namespace

void Client::create_sharded_table(const TableDef& table, const std::vector<std::string>& key) {
    const ast::TableSpec& spec = table.spec();
    if (key.empty() || key.size() > spec.primary_key.size() || !std::equal(key.begin(), key.end(), spec.primary_key.begin())) {
        throw DbError(ErrorCode::InvalidRequest, "the shard key of table " + detail::quoted(spec.name) + " is the first columns of its primary key " +
                                                     listed(spec.primary_key) + ": not " + listed(key));
    }
    ok(call(rq::Shard{rq::Shard::CreateTable{spec, static_cast<std::uint32_t>(key.size()), false}}));
}

void Client::create_reference_table(const TableDef& table) {
    ok(call(rq::Shard{rq::Shard::CreateTable{table.spec(), 0, false}}));
}

Transaction Client::begin_kind(TxnKind kind) {
    detail::Lease lease = pool_->acquire();
    if (pool_->sharded()) {
        lease.release();
        return Transaction(std::make_unique<detail::Across>(pool_, pool_->shards(), kind, config().lock_wait.count()));
    }
    ok(lease.conn().call(rq::Begin{kind, config().lock_wait.count()}));
    lease.held = true;
    return Transaction(std::move(lease));
}

Transaction Client::begin_later(TxnKind kind) {
    detail::Lease lease = pool_->acquire();
    // In a sharded database a transaction begins on each shard its
    // statements come to, and on none before.
    if (pool_->sharded()) {
        lease.release();
        return Transaction(std::make_unique<detail::Across>(pool_, pool_->shards(), kind, config().lock_wait.count()));
    }
    return Transaction(std::move(lease), rq::Begin{kind, config().lock_wait.count()});
}

std::uint32_t Client::first_run() {
    return pool_->first_run();
}

bool Client::contended() const {
    return pool_->contended();
}

void Client::note_first_run(bool conflicted, std::uint32_t stood_for) {
    pool_->note_first_run(conflicted, stood_for);
}

std::vector<Rows> Client::batch(const Batch& batch) {
    const std::size_t statements = batch.size();
    if (statements == 0) {
        return {};
    }
    const Request request = rq::Batch{batch.items()};
    std::vector<Response> answers = send(*pool_, request, [&](Conn& conn) { return conn.call_batch(request, statements); });
    std::vector<Rows> out;
    out.reserve(answers.size());
    for (Response& answer : answers) {
        out.push_back(rows_of(std::move(answer)));
    }
    return out;
}

Transaction Client::begin() {
    return begin_kind(TxnKind::Exclusive);
}

std::optional<Transaction> Client::begin_serial() {
    detail::Lease lease = pool_->acquire();
    if (!lease.conn().begin_serial(config().lock_wait)) {
        return std::nullopt;
    }
    lease.held = true;
    return Transaction(std::move(lease));
}

Transaction Client::begin_optimistic() {
    return begin_kind(TxnKind::Optimistic);
}

Transaction Client::begin_read() {
    return begin_kind(TxnKind::Read);
}

std::optional<LockGuard> Client::lock_for(std::string_view name, std::int64_t wait_ms) {
    detail::Lease lease = pool_->acquire();
    const Response response = lease.conn().call(rq::Lock{std::string(name), wait_ms});
    const auto* flag = std::get_if<rs::Flag>(&response);
    if (flag == nullptr) {
        throw unexpected("lock");
    }
    if (!flag->value) {
        return std::nullopt;
    }
    lease.held = true;
    return LockGuard(std::move(lease), std::string(name));
}

LockGuard Client::lock(std::string_view name) {
    // Asked in slices, so a wait of any length stays within the server's
    // own limit on one request.
    for (;;) {
        if (std::optional<LockGuard> guard = lock_for(name, 5'000)) {
            return std::move(*guard);
        }
    }
}

std::optional<LockGuard> Client::try_lock(std::string_view name) {
    return lock_for(name, 0);
}

Admin Client::admin() const {
    return Admin(*this);
}

Roles Client::roles() const {
    return Roles(*this);
}

WeakClient::WeakClient(const Client& client) : pool_(client.pool_) {}

std::optional<Client> WeakClient::lock() const {
    if (std::shared_ptr<detail::Pool> pool = pool_.lock()) {
        return Client(std::move(pool));
    }
    return std::nullopt;
}

// ------------------------------------------------------------------- admin

Response Admin::call(rq::Admin action) {
    return client_.call(std::move(action));
}

void Admin::create_database(std::string_view name, std::string_view password) {
    ok(call({rq::CreateDatabase{std::string(name), std::string(password), false}}));
}

void Admin::create_database_if_not_exists(std::string_view name, std::string_view password) {
    ok(call({rq::CreateDatabase{std::string(name), std::string(password), true}}));
}

void Admin::drop_database(std::string_view name) {
    ok(call({rq::DropDatabase{std::string(name), false}}));
}

void Admin::drop_database_if_exists(std::string_view name) {
    ok(call({rq::DropDatabase{std::string(name), true}}));
}

void Admin::set_password(std::string_view name, std::string_view password) {
    ok(call({rq::SetPassword{std::string(name), std::string(password)}}));
}

std::vector<std::string> Admin::list_databases() {
    Response response = call({rq::ListDatabases{}});
    auto* names = std::get_if<rs::Names>(&response);
    if (names == nullptr) {
        throw unexpected("list databases");
    }
    return std::move(names->names);
}

void Admin::checkpoint() {
    ok(call({rq::Checkpoint{}}));
}

std::string Admin::text(rq::Admin action, std::string_view what) {
    Response response = call(std::move(action));
    auto* text = std::get_if<rs::Text>(&response);
    if (text == nullptr) {
        throw unexpected(std::string(what));
    }
    return std::move(text->text);
}

std::string Admin::check() {
    return text({rq::Check{}}, "check");
}

std::string Admin::stats() {
    return text({rq::Stats{}}, "stats");
}

std::uint64_t Admin::dump(std::ostream& out, const std::vector<std::string>& databases) {
    detail::Lease lease = client_.pool_->acquire();
    Conn& conn = lease.conn();
    conn.send(rq::Admin{rq::Dump{databases}});
    std::uint64_t written = 0;
    for (;;) {
        Response response = conn.receive();
        if (const auto* chunk = std::get_if<rs::Chunk>(&response)) {
            out.write(reinterpret_cast<const char*>(chunk->chunk.data()), static_cast<std::streamsize>(chunk->chunk.size()));
            if (!out) {
                // The rest of the answer is left unread, and the connection
                // is closed when it goes back.
                throw std::ios_base::failure("the dump could not be written");
            }
            written += chunk->chunk.size();
        } else if (std::holds_alternative<rs::Ok>(response)) {
            conn.settle();
            out.flush();
            if (!out) {
                throw std::ios_base::failure("the dump could not be written");
            }
            return written;
        } else if (auto* error = std::get_if<rs::Error>(&response)) {
            // An Unavailable database is not asked again on this
            // connection, as with any other request.
            conn.settle(error->error);
            throw error->error;
        } else {
            throw unexpected("dump");
        }
    }
}

void Admin::restore(std::istream& source, bool replace) {
    detail::Lease lease = client_.pool_->acquire();
    Conn& conn = lease.conn();
    // Until the restore ends, the server holds it for this connection: if
    // this stops midway, the connection is closed, and the restore with it.
    lease.held = true;
    ok(conn.call(rq::Admin{rq::RestoreBegin{replace}}));
    std::vector<char> buf(1u << 20);
    for (;;) {
        source.read(buf.data(), static_cast<std::streamsize>(buf.size()));
        const auto n = static_cast<std::size_t>(source.gcount());
        if (n == 0) {
            break;
        }
        ok(conn.call(rq::Admin{rq::RestoreChunk{Bytes(buf.begin(), buf.begin() + static_cast<std::ptrdiff_t>(n))}}));
    }
    if (source.bad()) {
        throw std::ios_base::failure("the dump could not be read");
    }
    try {
        ok(conn.call(rq::Admin{rq::RestoreEnd{}}));
    } catch (...) {
        lease.held = false;
        throw;
    }
    lease.held = false;
}


std::string Admin::base(const std::vector<std::string>& databases) {
    return text({rq::Base{databases}}, "base");
}

std::string Admin::archive(std::string_view history, bool commits) {
    return text({rq::Archive{std::string(history), commits}}, "archive");
}

std::string Admin::recover(std::string_view from, const Moment& to, std::string_view target, bool replace, std::string_view password) {
    return text({rq::Recover{std::string(from), to, std::string(target), replace, std::string(password)}}, "recover");
}

Held Admin::hold(std::string_view name) {
    detail::Lease lease = client_.pool_->acquire();
    // Closed when the guard goes, never used again by another.
    lease.held = true;
    ok(lease.conn().call(rq::Admin{rq::Hold{std::string(name)}}));
    return Held(std::move(lease), std::string(name));
}

void Admin::attach(std::string_view name, bool force) {
    ok(call({rq::Attach{std::string(name), force}}));
}

void Admin::detach(std::string_view name) {
    ok(call({rq::Detach{std::string(name)}}));
}

void Admin::create_sharded_database(std::string_view name, std::string_view password, std::uint32_t shards) {
    ok(call({rq::CreateSharded{std::string(name), std::string(password), shards, false}}));
}

void Admin::create_sharded_database_if_not_exists(std::string_view name, std::string_view password, std::uint32_t shards) {
    ok(call({rq::CreateSharded{std::string(name), std::string(password), shards, true}}));
}

void Admin::shard_database(std::string_view name, std::uint32_t shards, const std::vector<std::pair<std::string, std::vector<std::string>>>& tables) {
    ok(call({rq::ShardDatabase{std::string(name), shards, tables}}));
}

// -------------------------------------------------------------------- held

Held::Held(detail::Lease lease, std::string name) : lease_(std::make_unique<detail::Lease>(std::move(lease))), name_(std::move(name)) {}

Held::Held(Held&&) noexcept = default;

Held& Held::operator=(Held&& other) noexcept {
    if (this != &other) {
        release();
        lease_ = std::move(other.lease_);
        name_ = std::move(other.name_);
    }
    return *this;
}

Held::~Held() {
    release();
}

void Held::drop_database() {
    std::unique_ptr<detail::Lease> lease = std::move(lease_);
    if (!lease || !lease->has_conn()) {
        throw DbError(ErrorCode::InvalidRequest, "the hold on database " + detail::quoted(name_) + " was let go of already");
    }
    // The lease is still held: whatever the answer, its connection is
    // closed when it goes, and the hold with it.
    ok(lease->conn().call(rq::Admin{rq::DropDatabase{name_, false}}));
}

void Held::release() noexcept {
    // Held, the connection is closed when the lease goes, which ends the
    // hold on the server.
    lease_.reset();
}

// ------------------------------------------------------------------- roles

Response Roles::call(rq::Admin action) {
    return client_.call(std::move(action));
}

void Roles::create(std::string_view name, std::string_view password) {
    ok(call({rq::CreateRole{std::string(name), std::string(password), false}}));
}

void Roles::create_if_not_exists(std::string_view name, std::string_view password) {
    ok(call({rq::CreateRole{std::string(name), std::string(password), true}}));
}

void Roles::drop(std::string_view name) {
    ok(call({rq::DropRole{std::string(name), false}}));
}

void Roles::drop_if_exists(std::string_view name) {
    ok(call({rq::DropRole{std::string(name), true}}));
}

void Roles::set_password(std::string_view name, std::string_view password) {
    ok(call({rq::SetRolePassword{std::string(name), std::string(password)}}));
}

void Roles::grant(std::string_view role, Rights rights, std::string_view table) {
    ok(call({rq::Grant{std::string(role), std::string(table), rights}}));
}

void Roles::grant_everywhere(std::string_view role, Rights rights) {
    ok(call({rq::Grant{std::string(role), std::nullopt, rights}}));
}

void Roles::revoke(std::string_view role, Rights rights, std::string_view table) {
    ok(call({rq::Revoke{std::string(role), std::string(table), rights}}));
}

void Roles::revoke_everywhere(std::string_view role, Rights rights) {
    ok(call({rq::Revoke{std::string(role), std::nullopt, rights}}));
}

std::vector<RoleRights> Roles::list() {
    Response response = call({rq::ListRoles{}});
    auto* rows = std::get_if<rs::Rows>(&response);
    if (rows == nullptr) {
        throw unexpected("list roles");
    }
    std::vector<RoleRights> listed;
    listed.reserve(rows->rows.rows.size());
    for (std::vector<Value>& row : rows->rows.rows) {
        if (row.size() != 3 || !row[0].is<std::string>() || !(row[1].is<std::string>() || row[1].is_null()) || !row[2].is<Value::List>()) {
            throw unexpected("list roles");
        }
        RoleRights entry;
        entry.role = row[0].get<std::string>();
        if (row[1].is<std::string>()) {
            entry.table = row[1].get<std::string>();
        }
        for (const Value& name : row[2].get<Value::List>()) {
            if (!name.is<std::string>()) {
                throw unexpected("list roles");
            }
            entry.rights = entry.rights | Rights::parse(name.get<std::string>());
        }
        listed.push_back(std::move(entry));
    }
    return listed;
}

// -------------------------------------------------------------------- move

namespace {

/// A pipe in memory between two threads, of at most `room` bytes: what a
/// dump writes, a restore reads as it comes. Either end may close; the
/// writer then fails, or the reader reads the end of the stream.
class Pipe {
public:
    explicit Pipe(std::size_t room) : room_(room) {}

    /// False if the reader has gone.
    bool write(const char* data, std::size_t n) {
        std::unique_lock<std::mutex> lock(mutex_);
        while (n > 0) {
            changed_.wait(lock, [&] { return reader_closed_ || buffer_.size() < room_; });
            if (reader_closed_) {
                return false;
            }
            const std::size_t take = std::min(n, room_ - buffer_.size());
            buffer_.insert(buffer_.end(), data, data + take);
            data += take;
            n -= take;
            changed_.notify_all();
        }
        return true;
    }

    /// Up to `n` bytes; 0 at the end of the stream.
    std::size_t read(char* into, std::size_t n) {
        std::unique_lock<std::mutex> lock(mutex_);
        changed_.wait(lock, [&] { return writer_closed_ || !buffer_.empty(); });
        const std::size_t take = std::min(n, buffer_.size());
        std::copy(buffer_.begin(), buffer_.begin() + static_cast<std::ptrdiff_t>(take), into);
        buffer_.erase(buffer_.begin(), buffer_.begin() + static_cast<std::ptrdiff_t>(take));
        changed_.notify_all();
        return take;
    }

    void close_writer() {
        std::lock_guard<std::mutex> lock(mutex_);
        writer_closed_ = true;
        changed_.notify_all();
    }

    void close_reader() {
        std::lock_guard<std::mutex> lock(mutex_);
        reader_closed_ = true;
        buffer_.clear();
        changed_.notify_all();
    }

private:
    const std::size_t room_;
    std::mutex mutex_;
    std::condition_variable changed_;
    std::deque<char> buffer_;
    bool writer_closed_ = false;
    bool reader_closed_ = false;
};

class PipeOut : public std::streambuf {
public:
    explicit PipeOut(Pipe& pipe) : pipe_(pipe) {}

protected:
    std::streamsize xsputn(const char* data, std::streamsize n) override { return pipe_.write(data, static_cast<std::size_t>(n)) ? n : 0; }
    int_type overflow(int_type ch) override {
        if (traits_type::eq_int_type(ch, traits_type::eof())) {
            return traits_type::not_eof(ch);
        }
        const char c = traits_type::to_char_type(ch);
        return pipe_.write(&c, 1) ? ch : traits_type::eof();
    }

private:
    Pipe& pipe_;
};

class PipeIn : public std::streambuf {
public:
    explicit PipeIn(Pipe& pipe) : pipe_(pipe), buf_(64 * 1024) {}

protected:
    int_type underflow() override {
        if (gptr() < egptr()) {
            return traits_type::to_int_type(*gptr());
        }
        const std::size_t n = pipe_.read(buf_.data(), buf_.size());
        if (n == 0) {
            return traits_type::eof();
        }
        setg(buf_.data(), buf_.data(), buf_.data() + n);
        return traits_type::to_int_type(*gptr());
    }

private:
    Pipe& pipe_;
    std::vector<char> buf_;
};

/// An exception as a database error: one of the client's, or, for a
/// stream that failed, `Io`.
DbError as_error(const std::exception_ptr& thrown) {
    try {
        std::rethrow_exception(thrown);
    } catch (const DbError& e) {
        return e;
    } catch (const std::exception& e) {
        return DbError(ErrorCode::Io, e.what());
    } catch (...) {
        return DbError(ErrorCode::Internal, "an exception that is not an error");
    }
}

}  // namespace

std::uint64_t move_database(const Client& source, const Client& destination, std::string_view name) {
    const std::string quoted = detail::quoted(name);
    const std::string named(name);
    for (const std::string& there : destination.admin().list_databases()) {
        if (there == name) {
            throw DbError(ErrorCode::AlreadyExists, "the destination already has a database " + quoted + ": nothing was moved");
        }
    }
    Held held = source.admin().hold(name);
    Pipe pipe(1u << 20);
    std::uint64_t bytes = 0;
    std::exception_ptr dumped;
    std::thread dump([&] {
        try {
            PipeOut out_buf(pipe);
            std::ostream out(&out_buf);
            bytes = source.admin().dump(out, {named});
        } catch (...) {
            dumped = std::current_exception();
        }
        // The end of the stream, which the restore waits for.
        pipe.close_writer();
    });
    std::exception_ptr restored;
    try {
        PipeIn in_buf(pipe);
        std::istream in(&in_buf);
        destination.admin().restore(in, false);
    } catch (...) {
        restored = std::current_exception();
    }
    // When the restore ends early, the dump stops at its next write
    // instead of waiting for a reader.
    pipe.close_reader();
    dump.join();
    // A restore that failed stopped the dump too: its reason is the one.
    if (restored) {
        const DbError e = as_error(restored);
        // Lost on the way, the restore's end may have reached the
        // destination, which then put the database in place.
        if (e.code() == ErrorCode::Connection) {
            throw DbError(e.code(), "database " + quoted + " was not moved: the connection to the destination was lost (" + e.message() +
                                        "); it takes writes again here; if the destination now has " + quoted +
                                        " (`database list` there), drop it there");
        }
        throw DbError(e.code(), "database " + quoted + " was not moved: the destination did not take it: " + e.message());
    }
    if (dumped) {
        // The restore ended on a stream that did: it loaded nothing, or it
        // would have failed. Nothing is left to chance.
        try {
            destination.admin().drop_database_if_exists(name);
        } catch (const std::exception&) {
            // The move failed for the reason below; this was only tidying.
        }
        const DbError e = as_error(dumped);
        throw DbError(e.code(), "database " + quoted + " was not moved: the source did not give it whole: " + e.message());
    }
    try {
        held.drop_database();
        return bytes;
    } catch (const DbError& e) {
        if (e.code() == ErrorCode::Connection) {
            throw DbError(ErrorCode::Connection, "database " + quoted +
                                                     " was copied to the destination, and the connection to the source was lost as it was asked to drop it: " +
                                                     e.message() + ". Look at the source (`database list`). If it no longer has " + quoted +
                                                     ", the move is done. If it has, it takes writes again and is the one to keep: drop the copy at the destination");
        }
        // The source refused, and keeps the database: the copy goes.
        std::string copy = "the copy at the destination was removed";
        try {
            destination.admin().drop_database(name);
        } catch (const DbError& cleaning) {
            copy = "the copy at the destination could not be removed (" + cleaning.message() + "): drop it there";
        }
        throw DbError(e.code(), "database " + quoted + " was not moved: the source would not drop it (" + e.message() + "); it takes writes again, and " + copy);
    }
}

}  // namespace hoie::database
