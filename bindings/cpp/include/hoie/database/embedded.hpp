// The database held in the application's process: the C++ client of
// clients/cpp, the one an application connects to a server with, on a
// data directory it holds itself.
//
//   #include <hoie/database/embedded.hpp>
//   using namespace hoie::database;
//
//   Embedded here = Embedded::open("./data");
//   Client db = here.database("shop");  // the database is created if it is not there
//   db.create_table_if_not_exists(TableDef("items").column(ColumnDef("id", Type::Int)).primary_key({"id"}));
//   here.close();
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the library `hoie_database_embedded` (bindings/c) answers them as
// a server would, in this process, on threads of its own.
// docs/CLIENT.md in the repository has what is the same as with a server
// and what is not.

#ifndef HOIE_DATABASE_EMBEDDED_HPP
#define HOIE_DATABASE_EMBEDDED_HPP

#include <chrono>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <string_view>

#include <hoie/database/client.hpp>

namespace hoie::database {

class Embedded;

namespace detail {
/// A connection of the database `name` of `here`, as its clients connect
/// with: for a test that needs to see what one does.
std::unique_ptr<Transport> connect(Embedded& here, std::string_view name);
}  // namespace detail

/// The databases of one data directory, open in this process.
class Embedded {
public:
    /// What a client of the directory may be given of a `Config`; what is
    /// left out is the `Config`'s default.
    struct Settings {
        std::optional<std::size_t> pool_size;
        std::optional<std::chrono::milliseconds> statement_timeout;
        std::optional<std::chrono::milliseconds> lock_wait;
        /// How many times `Client::transaction` runs its work beside other
        /// writers before it takes the write lock (`Config::optimistic_runs`);
        /// 0: every transaction takes it from its start.
        std::optional<std::size_t> optimistic_runs;
    };

    /// How `open` opens a directory: a server's settings
    /// (docs/OPERATIONS.md in the repository). What is left out is a
    /// server's default.
    struct DirectorySettings {
        /// The longest an archive keeps commits for, short of for ever.
        static constexpr std::chrono::hours longest_archive_keep{36'500 * 24};

        /// Memory for cached pages, shared by every database, in MB
        /// (DATABASE_CACHE_MB): 32.
        std::optional<std::uint64_t> cache_mb;
        /// Whether a commit waits for the disk: true. False is for tests:
        /// a crash can then lose the last moments of commits, never
        /// corrupt them.
        std::optional<bool> sync;
        /// How long a write that is not in a transaction waits for the
        /// database's write lock: 30 seconds. A client's own
        /// `Settings::lock_wait` is how long its transactions wait.
        std::optional<std::chrono::milliseconds> lock_wait;
        /// A statement that takes this long or longer is written to the
        /// process's standard error, with what it read (DATABASE_SLOW_MS).
        /// Left out, none is.
        std::optional<std::chrono::milliseconds> slow_statement;
        /// Whether a query that names no way in has one chosen for it
        /// (DATABASE_PLAN): true. False: it reads its whole table.
        std::optional<bool> plan;
        /// A directory to keep the log in beyond its checkpoints, so that
        /// a database can be restored as it stood at a moment
        /// (DATABASE_ARCHIVE). Left out, none is kept.
        std::optional<std::string> archive;
        /// With an archive: the longest a commit waits before its log file
        /// is copied there (DATABASE_ARCHIVE_SECONDS): 60 seconds; zero
        /// leaves it to the ordinary checkpoints.
        std::optional<std::chrono::milliseconds> archive_every;
        /// With an archive: how far back it restores to
        /// (DATABASE_ARCHIVE_DAYS): 7 days; zero keeps everything, for
        /// ever. At most `longest_archive_keep`.
        std::optional<std::chrono::milliseconds> archive_keep;
    };

    /// Opens the databases of the directory at `path`, creating it if it
    /// is not there and recovering each database, as a server does when
    /// it starts. One process has a directory at a time: while this one
    /// holds it, another process, or a server, cannot open it. A
    /// directory that cannot be opened is a `DbError` of code `Io`.
    static Embedded open(const std::string& path);
    /// The same, with `settings`: the page cache, sync, the lock wait, the
    /// slow-statement log, the planner and the archive, as a server takes
    /// them from its environment. Settings that cannot be, such as a
    /// negative time, are a `DbError` of code `InvalidRequest`, and
    /// nothing is opened.
    static Embedded open(const std::string& path, const DirectorySettings& settings);

    Embedded(Embedded&&) noexcept;
    Embedded& operator=(Embedded&&) noexcept;
    Embedded(const Embedded&) = delete;
    Embedded& operator=(const Embedded&) = delete;
    /// Closes the directory if `close` was not called, and lets go of it.
    /// An error of the close is lost here: call `close` to see it.
    ~Embedded();

    /// A client of the database `name`, as its owner: the database is
    /// created if there is none of that name. It is a client of the
    /// database as it is now: if the database is dropped, or restored
    /// over, its requests fail with `Unavailable`; ask again.
    Client database(std::string_view name, const Settings& settings = {});

    /// A client on no database: for creating, dropping and listing them,
    /// and restoring.
    Client admin();

    /// Writes a checkpoint of every database, so that the next opening has
    /// nothing to replay, and closes the clients made here: their requests
    /// fail with `Unavailable` from then on. A transaction or a lock still
    /// held keeps the files open until it ends. Not calling this loses
    /// nothing: what was committed is in the log, and the next opening
    /// replays it. A checkpoint that could not be written is a `DbError`
    /// with the code the database gave it. Closing again does nothing more.
    void close();

private:
    friend std::unique_ptr<Transport> detail::connect(Embedded& here, std::string_view name);
    struct State;
    explicit Embedded(std::unique_ptr<State> state);
    Client client(std::string_view name, bool admin, const Settings& settings);

    std::unique_ptr<State> state_;
};

}  // namespace hoie::database

#endif
