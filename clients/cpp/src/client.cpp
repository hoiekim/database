// The client: the pool, statements, transactions, named locks and
// administration.

#include "hoie/database/client.hpp"

#include <atomic>
#include <istream>
#include <mutex>
#include <ostream>

#include "pool.hpp"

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
                if (!conn && !connector_ && config_.tls && !context_) {
                    context_ = tls_context(*config_.tls);
                }
            }
            if (!conn) {
                return Lease(shared_from_this(), std::make_unique<Conn>(config_, context_, connector_ ? &connector_ : nullptr), generation);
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
    {
        std::lock_guard<std::mutex> lock(mutex_);
        ++generation_;
        idle.swap(idle_);
    }
}

void Pool::age_idle(std::chrono::seconds ago) {
    std::lock_guard<std::mutex> lock(mutex_);
    for (auto& conn : idle_) {
        conn->set_last_used(Conn::Clock::now() - ago);
    }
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
    std::atomic<bool> conflicted{false};

    void note(const DbError& e) noexcept {
        if (e.code() == ErrorCode::Conflict) {
            conflicted = true;
        }
    }
};

Transaction::Transaction(detail::Lease lease) : state_(std::make_unique<State>()) {
    state_->lease.emplace(std::move(lease));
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
    if (!state_->lease || !state_->lease->has_conn()) {
        throw already_ended();
    }
    try {
        return state_->lease->conn().call(request);
    } catch (const DbError& e) {
        state_->note(e);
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
        std::optional<detail::Lease> lease = std::move(state_->lease);
        state_->lease.reset();
        if (!lease || !lease->has_conn()) {
            throw already_ended();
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
    return !state_->lease.has_value();
}

bool Transaction::conflicted() const noexcept {
    return state_ && state_->conflicted;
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

Response Client::call(const Request& request) {
    detail::Lease lease = pool_->acquire();
    return lease.conn().call(request);
}

void Client::ping() {
    ok(call(rq::Ping{}));
}

void Client::close() {
    pool_->clear();
}

Transaction Client::begin_kind(TxnKind kind) {
    detail::Lease lease = pool_->acquire();
    ok(lease.conn().call(rq::Begin{kind, config().lock_wait.count()}));
    lease.held = true;
    return Transaction(std::move(lease));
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

}  // namespace hoie::database
