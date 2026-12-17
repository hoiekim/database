/*
 * The database held in the application's process, for C and for every
 * language that calls C: the library `hoie_database_embedded`
 * (`libhoie_database_embedded.so`, `.dylib`, or `.a` to link it in).
 *
 * The library answers the frames of the wire protocol (docs/PROTOCOL.md
 * in the repository) as a server would, on a data directory this process
 * holds. A client writes to a connection of the library the bytes it
 * writes to a server's socket, and reads back the bytes a server writes:
 * the clients in Go, C#, Swift and C++ of the repository do exactly that,
 * in place of a socket, and nothing above it changes.
 *
 * Every function blocks the thread that called it until it is done, and
 * may be called from any thread. A handle is freed once, with the
 * function named for it. A function that can fail returns a status, and
 * writes a message to `error` unless it is null: the caller frees the
 * message with `hoie_db_string_free`.
 */

#ifndef HOIE_DATABASE_H
#define HOIE_DATABASE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The call did what it was asked. */
#define HOIE_DB_OK 0
/* The call failed: `error` says why. */
#define HOIE_DB_FAILED 1
/* No answer came within the time the caller gave. */
#define HOIE_DB_TIMED_OUT 2
/* The directory could not write its last checkpoint: `code` is the
   error's code, as the wire protocol numbers it. */
#define HOIE_DB_REFUSED 3

/* A data directory, open in this process. */
typedef struct HoieDbDirectory HoieDbDirectory;
/* A database of a directory, or none of them, as it was when asked for. */
typedef struct HoieDbDatabase HoieDbDatabase;
/* One connection to a database of a directory. */
typedef struct HoieDbConnection HoieDbConnection;

/* Opens the data directory at `path`, creating it if it is not there and
   recovering each database, as a server does when it starts. One process
   has a directory at a time. NULL if it cannot be opened. */
HoieDbDirectory *hoie_db_open(const char *path, char **error);

/* How a directory is opened, as a server's settings say it
   (docs/OPERATIONS.md, "The server"): its `size` set by the caller,
   filled with a server's defaults by hoie_db_settings_default, then
   changed where the caller likes:

       HoieDbSettings settings;
       settings.size = sizeof settings;
       hoie_db_settings_default(&settings);
       settings.cache_mb = 64;

   Fields are only ever added at the end. A later library reads a caller's
   settings for the fields the caller has, the rest being a server's
   defaults; an earlier one reads its own fields alone. */
typedef struct HoieDbSettings {
    /* sizeof(HoieDbSettings) as the caller was built with it, set by the
       caller: the library writes and reads no byte past it. */
    size_t size;
    /* Memory for cached pages, shared by every database, in MB
       (DATABASE_CACHE_MB). */
    uint64_t cache_mb;
    /* Nonzero: a commit waits for the disk. Zero is for tests: a crash can
       then lose the last moments of commits, never corrupt them. */
    int sync;
    /* How long a write that is not in a transaction waits for the
       database's write lock, in milliseconds. */
    uint64_t lock_wait_ms;
    /* A statement that takes this many milliseconds or more is written to
       standard error with what it read (DATABASE_SLOW_MS); negative writes
       none. */
    int64_t slow_ms;
    /* Nonzero: a query that names no way in has one chosen for it. Zero:
       it reads its whole table (DATABASE_PLAN=off). */
    int plan;
    /* A directory to keep the log in beyond its checkpoints, so that a
       database can be restored as it stood at a moment (DATABASE_ARCHIVE);
       NULL keeps none. Read while hoie_db_open_with runs, not after. */
    const char *archive;
    /* With an archive: the longest a commit waits before its log file is
       copied there, in milliseconds; 0 leaves it to the ordinary
       checkpoints (DATABASE_ARCHIVE_SECONDS). */
    uint64_t archive_every_ms;
    /* With an archive: how far back it restores to, in milliseconds; 0
       keeps everything, for ever. At most 36500 days
       (DATABASE_ARCHIVE_DAYS). */
    uint64_t archive_keep_ms;
} HoieDbSettings;

/* Fills `settings` with a server's defaults, which hoie_db_open opens
   with: a 32 MB page cache, every commit synced, 30 seconds' wait for the
   write lock, no statement logged, queries planned, no archive (and, for
   one, a copy within 60 seconds, kept 7 days). Only the fields within the
   `size` the caller set, which is kept, are written. HOIE_DB_FAILED, with
   nothing written, if `settings` is NULL or its `size` is less than any
   version of the settings has. */
int hoie_db_settings_default(HoieDbSettings *settings);

/* Opens the data directory at `path` as hoie_db_open does, with
   `settings` (NULL: a server's defaults). Settings that cannot be, such as
   an archive kept longer than 36500 days, are refused before anything is
   opened, with an `error` that begins "invalid setting of the directory:
   "; so is a `size` less than any version of the settings has. NULL if it
   cannot be opened. */
HoieDbDirectory *hoie_db_open_with(const char *path, const HoieDbSettings *settings, char **error);

/* The database `name`, created if there is none of that name. One that
   cannot be had is still a handle: each of its connections answers with
   the reason, as a server's error. It is the database as it is now: if
   it is dropped, or restored over, its connections are told so with
   Unavailable, and it is to be asked for again. NULL only if `directory`
   or `name` is. */
HoieDbDatabase *hoie_db_database(const HoieDbDirectory *directory, const char *name, char **error);

/* No database: for creating, dropping and listing them, and restoring.
   NULL only if `directory` is. */
HoieDbDatabase *hoie_db_admin(const HoieDbDirectory *directory, char **error);

/* Writes a checkpoint of every database, so that the next opening has
   nothing to replay, and makes no more databases. HOIE_DB_REFUSED, with
   the error's code in `code`, if the checkpoint could not be written. The
   files are let go of once every handle made from the directory is
   freed. */
int hoie_db_close(const HoieDbDirectory *directory, uint8_t *code, char **error);

/* Frees a directory. It does not close it: what was committed is in the
   log, and the next opening replays it. */
void hoie_db_directory_free(HoieDbDirectory *directory);

/* A connection, whose first request is a greeting, as on a server's
   socket. NULL only if `database` is. */
HoieDbConnection *hoie_db_connect(const HoieDbDatabase *database);

/* Makes no more connections: the ones asked for after this are refused.
   The ones made go on until they close. */
void hoie_db_database_release(const HoieDbDatabase *database);

/* Frees a database. Its connections go on. */
void hoie_db_database_free(HoieDbDatabase *database);

/* Answers a request as a client writes it to a socket, `len` bytes from
   `frame`: one whole frame, its four bytes of length (little-endian)
   first. The
   answer is what a server writes back, one frame or several, each after
   its length; it is freed with `hoie_db_bytes_free`. HOIE_DB_FAILED is the
   connection's end, as a socket's error is.

   `timeout_ms` is how long to wait, 0 for as long as it takes. Past it
   the call returns HOIE_DB_TIMED_OUT: the request goes on to its end, and
   the connection is closed. */
int hoie_db_call(const HoieDbConnection *connection, const uint8_t *frame, size_t len, uint64_t timeout_ms,
                 uint8_t **answer, size_t *answer_len, char **error);

/* Begins a serial transaction on the connection: a writer that reads the
   newest commit whether or not it is on disk yet, and whose commit or
   rollback is answered only once everything it read is. It is what a
   client's `serial` does on a connection of this library, where over a
   socket it begins an exclusive transaction (docs/CLIENT.md). The
   connection must have been greeted, and hold no transaction.

   `lock_wait_ms` is how long to wait for the database's write lock. The
   answer is what a server would write back to a request that began the
   transaction, as hoie_db_call gives it: the frame of Ok, or of the
   error. The transaction's statements, its commit and its rollback are
   then sent with hoie_db_call. `timeout_ms` and every status are as in
   hoie_db_call. */
int hoie_db_begin_serial(const HoieDbConnection *connection, uint64_t lock_wait_ms, uint64_t timeout_ms,
                         uint8_t **answer, size_t *answer_len, char **error);

/* Ends the connection, at once or after the request it is answering: its
   transaction is rolled back and its named locks are let go of, as a
   server does when a socket closes. */
void hoie_db_connection_close(const HoieDbConnection *connection);

/* Frees a connection, and closes it. */
void hoie_db_connection_free(HoieDbConnection *connection);

/* Frees an answer of `hoie_db_call`; `len` is the length written with it. */
void hoie_db_bytes_free(uint8_t *bytes, size_t len);

/* Frees a message the library wrote. */
void hoie_db_string_free(char *text);

#ifdef __cplusplus
}
#endif

#endif
