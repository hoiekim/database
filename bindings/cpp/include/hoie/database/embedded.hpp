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
#include <memory>
#include <optional>
#include <string>
#include <string_view>

#include <hoie/database/client.hpp>

namespace hoie::database {

/// The databases of one data directory, open in this process.
class Embedded {
public:
    /// What a client of the directory may be given of a `Config`; what is
    /// left out is the `Config`'s default.
    struct Settings {
        std::optional<std::size_t> pool_size;
        std::optional<std::chrono::milliseconds> statement_timeout;
        std::optional<std::chrono::milliseconds> lock_wait;
    };

    /// Opens the databases of the directory at `path`, creating it if it
    /// is not there and recovering each database, as a server does when
    /// it starts. One process has a directory at a time: while this one
    /// holds it, another process, or a server, cannot open it. A
    /// directory that cannot be opened is a `DbError` of code `Io`.
    static Embedded open(const std::string& path);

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
    struct State;
    explicit Embedded(std::unique_ptr<State> state);
    Client client(std::string_view name, bool admin, const Settings& settings);

    std::unique_ptr<State> state_;
};

}  // namespace hoie::database

#endif
