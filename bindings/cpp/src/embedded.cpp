#include "hoie/database/embedded.hpp"

#include <hoie_database.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <limits>
#include <mutex>
#include <stdexcept>
#include <utility>
#include <vector>

namespace hoie::database {

namespace {

/// A message the library wrote, as a string, and the library's copy
/// freed.
std::string take(char* message) {
    if (message == nullptr) {
        return {};
    }
    std::string text(message);
    hoie_db_string_free(message);
    return text;
}

/// A database of the directory, freed with the last client that connects
/// to it.
class NativeDatabase {
public:
    explicit NativeDatabase(HoieDbDatabase* handle) : handle_(handle) {}
    ~NativeDatabase() { hoie_db_database_free(handle_); }
    NativeDatabase(const NativeDatabase&) = delete;
    NativeDatabase& operator=(const NativeDatabase&) = delete;

    HoieDbDatabase* handle() const noexcept { return handle_; }
    /// Makes no more connections; the ones made go on until they close.
    void release() noexcept { hoie_db_database_release(handle_); }

private:
    HoieDbDatabase* handle_;
};

/// One connection of the directory, in place of a socket.
class Connection : public Transport {
public:
    explicit Connection(std::shared_ptr<NativeDatabase> database) : database_(std::move(database)), handle_(hoie_db_connect(database_->handle())) {
        if (handle_ == nullptr) {
            throw std::runtime_error("the directory made no connection");
        }
    }
    ~Connection() override { hoie_db_connection_free(handle_); }
    Connection(const Connection&) = delete;
    Connection& operator=(const Connection&) = delete;

    Bytes call(const Bytes& written, std::optional<std::chrono::milliseconds> timeout) override {
        return answered([&](std::uint8_t** bytes, std::size_t* len, char** error) {
            return hoie_db_call(handle_, written.data(), written.size(), library_wait(timeout), bytes, len, error);
        });
    }

    std::optional<Bytes> begin_serial(std::chrono::milliseconds lock_wait, std::optional<std::chrono::milliseconds> timeout) override {
        const auto wait = static_cast<std::uint64_t>(std::max<std::chrono::milliseconds::rep>(lock_wait.count(), 0));
        return answered([&](std::uint8_t** bytes, std::size_t* len, char** error) {
            return hoie_db_begin_serial(handle_, wait, library_wait(timeout), bytes, len, error);
        });
    }

    void close() noexcept override { hoie_db_connection_close(handle_); }

private:
    /// A timeout as the library takes it: it waits forever for 0, so a
    /// time already up is the shortest wait it has.
    static std::uint64_t library_wait(std::optional<std::chrono::milliseconds> timeout) {
        if (!timeout) {
            return 0;
        }
        return static_cast<std::uint64_t>(std::max<std::chrono::milliseconds::rep>(timeout->count(), 1));
    }

    /// What a call of the library answered, its copy freed; or the
    /// connection's end, thrown.
    template <class Call>
    static Bytes answered(Call&& call) {
        std::uint8_t* answer = nullptr;
        std::size_t len = 0;
        char* error = nullptr;
        const int status = call(&answer, &len, &error);
        std::string message = take(error);
        if (status == HOIE_DB_OK) {
            Bytes out(answer, answer + len);
            hoie_db_bytes_free(answer, len);
            return out;
        }
        if (status == HOIE_DB_TIMED_OUT) {
            throw TimedOut();
        }
        throw std::runtime_error(message.empty() ? "the connection ended" : message);
    }

    std::shared_ptr<NativeDatabase> database_;
    HoieDbConnection* handle_;
};

}  // namespace

struct Embedded::State {
    HoieDbDirectory* directory = nullptr;
    /// Set under `mutex` once `close` has taken the list, so that a client
    /// made while it closes is not added after it; read alone by the
    /// destructor and the move.
    std::atomic<bool> closed{false};
    std::mutex mutex;
    /// The clients made here and their databases, to be closed with the
    /// directory; neither is kept alive by being here.
    std::vector<std::pair<WeakClient, std::weak_ptr<NativeDatabase>>> made;

    ~State() {
        if (directory != nullptr) {
            hoie_db_directory_free(directory);
        }
    }
};

Embedded::Embedded(std::unique_ptr<State> state) : state_(std::move(state)) {}
Embedded::Embedded(Embedded&&) noexcept = default;
Embedded& Embedded::operator=(Embedded&& other) noexcept {
    if (this != &other) {
        if (state_ && !state_->closed.load()) {
            try {
                close();
            } catch (...) {
                // As in the destructor: an error of the close is lost.
            }
        }
        state_ = std::move(other.state_);
    }
    return *this;
}

Embedded::~Embedded() {
    if (state_ && !state_->closed.load()) {
        try {
            close();
        } catch (...) {
            // What was committed is in the log either way.
        }
    }
}

namespace {

DbError invalid_setting(const std::string& why) {
    return DbError(ErrorCode::InvalidRequest, "invalid setting of the directory: " + why);
}

/// A time of the settings in milliseconds, as the library takes it.
std::uint64_t millis(std::chrono::milliseconds time, const char* name) {
    if (time.count() < 0) {
        throw invalid_setting(std::string(name) + " is a negative time");
    }
    return static_cast<std::uint64_t>(time.count());
}

}  // namespace

Embedded Embedded::open(const std::string& path) {
    return open(path, DirectorySettings{});
}

Embedded Embedded::open(const std::string& path, const DirectorySettings& settings) {
    // The library reads the path up to its first zero byte, so one with a
    // zero byte in it would be another path.
    if (path.find('\0') != std::string::npos) {
        throw DbError(ErrorCode::Io, "the path " + path + " holds a zero byte");
    }
    HoieDbSettings native;
    native.size = sizeof native;
    if (hoie_db_settings_default(&native) != HOIE_DB_OK) {
        throw DbError(ErrorCode::Internal, "the library did not fill the settings of the directory");
    }
    if (settings.cache_mb) {
        if (*settings.cache_mb > (std::numeric_limits<std::size_t>::max() >> 20)) {
            throw invalid_setting("a page cache of " + std::to_string(*settings.cache_mb) + " MB is more than this machine can address");
        }
        native.cache_mb = *settings.cache_mb;
    }
    if (settings.sync) native.sync = *settings.sync ? 1 : 0;
    if (settings.lock_wait) native.lock_wait_ms = millis(*settings.lock_wait, "the lock wait");
    if (settings.slow_statement) {
        native.slow_ms = static_cast<std::int64_t>(std::min<std::uint64_t>(millis(*settings.slow_statement, "the slow statement"),
                                                                           static_cast<std::uint64_t>(std::numeric_limits<std::int64_t>::max())));
    }
    if (settings.plan) native.plan = *settings.plan ? 1 : 0;
    if (settings.archive) {
        if (settings.archive->empty() || settings.archive->find('\0') != std::string::npos) {
            throw invalid_setting("the archive is not the path of a directory");
        }
        native.archive = settings.archive->c_str();
    }
    if (settings.archive_every) native.archive_every_ms = millis(*settings.archive_every, "the archive's wait");
    if (settings.archive_keep) {
        if (*settings.archive_keep > DirectorySettings::longest_archive_keep) {
            throw invalid_setting("an archive keeps commits for at most 36500 days, or for ever (zero)");
        }
        native.archive_keep_ms = millis(*settings.archive_keep, "the archive's keep");
    }
    char* error = nullptr;
    HoieDbDirectory* directory = hoie_db_open_with(path.c_str(), &native, &error);
    std::string message = take(error);
    if (directory == nullptr) {
        throw DbError(ErrorCode::Io, message.empty() ? "the directory " + path + " cannot be opened" : message);
    }
    auto state = std::make_unique<State>();
    state->directory = directory;
    return Embedded(std::move(state));
}

Client Embedded::database(std::string_view name, const Settings& settings) {
    return client(name, false, settings);
}

Client Embedded::admin() {
    return client("", true, {});
}

Client Embedded::client(std::string_view name, bool admin, const Settings& settings) {
    if (!state_) {
        throw DbError(ErrorCode::Unavailable, "the directory was moved from");
    }
    if (name.find('\0') != std::string_view::npos) {
        throw DbError(ErrorCode::InvalidRequest, "a database's name cannot hold a zero byte");
    }
    char* error = nullptr;
    const std::string named(name);
    HoieDbDatabase* handle = admin ? hoie_db_admin(state_->directory, &error) : hoie_db_database(state_->directory, named.c_str(), &error);
    std::string message = take(error);
    if (handle == nullptr) {
        throw DbError(ErrorCode::InvalidRequest, message.empty() ? "no such database: " + named : message);
    }
    auto database = std::make_shared<NativeDatabase>(handle);
    Config config("", 0, named);
    if (settings.pool_size) config.pool_size = *settings.pool_size;
    if (settings.statement_timeout) config.statement_timeout = *settings.statement_timeout;
    if (settings.lock_wait) config.lock_wait = *settings.lock_wait;
    if (settings.optimistic_runs) config.optimistic_runs = *settings.optimistic_runs;
    Client made = Client::connect(config, [database] { return std::make_unique<Connection>(database); });
    std::unique_lock<std::mutex> hold(state_->mutex);
    if (state_->closed.load()) {
        // The directory was closed while this client was made: it is
        // closed here, as `close` would have closed it.
        hold.unlock();
        database->release();
        made.close();
        throw DbError(ErrorCode::Unavailable, "the directory was closed");
    }
    auto& list = state_->made;
    list.erase(std::remove_if(list.begin(), list.end(), [](const auto& entry) { return !entry.first.lock(); }), list.end());
    list.emplace_back(WeakClient(made), database);
    return made;
}

std::unique_ptr<Transport> detail::connect(Embedded& here, std::string_view name) {
    if (!here.state_) {
        throw DbError(ErrorCode::Unavailable, "the directory was moved from");
    }
    char* error = nullptr;
    const std::string named(name);
    HoieDbDatabase* handle = hoie_db_database(here.state_->directory, named.c_str(), &error);
    std::string message = take(error);
    if (handle == nullptr) {
        throw DbError(ErrorCode::InvalidRequest, message);
    }
    return std::make_unique<Connection>(std::make_shared<NativeDatabase>(handle));
}

void Embedded::close() {
    if (!state_) {
        return;
    }
    std::vector<std::pair<WeakClient, std::weak_ptr<NativeDatabase>>> made;
    {
        std::lock_guard<std::mutex> hold(state_->mutex);
        state_->closed = true;
        made.swap(state_->made);
    }
    // Each database makes no more connections before its client is
    // closed, so that a connection its pool asks for in between is
    // refused and not left open.
    for (auto& entry : made) {
        if (std::shared_ptr<NativeDatabase> native = entry.second.lock()) {
            native->release();
        }
    }
    for (auto& entry : made) {
        if (std::optional<Client> held = entry.first.lock()) {
            held->close();
        }
    }
    std::uint8_t code = 0;
    char* error = nullptr;
    const int status = hoie_db_close(state_->directory, &code, &error);
    std::string message = take(error);
    if (status == HOIE_DB_REFUSED) {
        throw DbError(error_code_from_wire(code), message);
    }
    if (status != HOIE_DB_OK) {
        throw DbError(ErrorCode::Io, message);
    }
}

}  // namespace hoie::database
