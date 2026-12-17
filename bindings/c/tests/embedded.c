/*
 * The C library as a C program uses it: a directory opened, a connection
 * of its administrator greeted and asked two things in the bytes of the
 * wire protocol, the directory refused to a second opening while it is
 * held, and everything closed and freed. The requests are golden vectors
 * of protocol/fixtures/vectors.json, written out here with the four
 * bytes of length a frame has before them.
 *
 * Exits 0 when every check holds, and 1 at the first that does not.
 */

#define _XOPEN_SOURCE 700
#ifdef __APPLE__
/* macOS hides mkdtemp under _XOPEN_SOURCE alone. */
#define _DARWIN_C_SOURCE
#endif

#include <hoie_database.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <ftw.h>
#include <unistd.h>

static int checks;

#define CHECK(condition)                                                              \
    do {                                                                              \
        ++checks;                                                                     \
        if (!(condition)) {                                                           \
            fprintf(stderr, "%s:%d: CHECK(%s) does not hold\n", __FILE__, __LINE__, #condition); \
            exit(1);                                                                  \
        }                                                                             \
    } while (0)

/* "request.hello.admin": a greeting of protocol version 10, on no
   database, with the password "admin-password" and no client name. */
static const uint8_t HELLO_ADMIN[] = {
    0x17, 0x00, 0x00, 0x00, /* 23 bytes follow */
    0x00, 0x01, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x61, 0x64, 0x6d, 0x69, 0x6e, 0x2d, 0x70,
    0x61, 0x73, 0x73, 0x77, 0x6f, 0x72, 0x64, 0x00,
};

/* "request.admin.create_database": create the database "d" with the
   password "p", if it is not there. */
static const uint8_t CREATE_DATABASE[] = {
    0x08, 0x00, 0x00, 0x00, 0x00, 0x12, 0x01, 0x01, 0x64, 0x01, 0x70, 0x01,
};

/* "request.admin.list_databases". */
static const uint8_t LIST_DATABASES[] = {
    0x03, 0x00, 0x00, 0x00, 0x00, 0x12, 0x04,
};

/* The answers: "response.ok", and the names ["d"] as "response.names"
   writes ["a", "b"]. */
static const uint8_t OK[] = {0x01, 0x00, 0x00, 0x00, 0x01};
static const uint8_t NAMES_D[] = {0x04, 0x00, 0x00, 0x00, 0x07, 0x01, 0x01, 0x64};

/* Removes one entry of the test's directory, its contents first. */
static int remove_entry(const char *path, const struct stat *status, int kind, struct FTW *walk) {
    (void)status;
    (void)kind;
    (void)walk;
    return remove(path);
}

/* Sends one frame and returns the answer's status; the answer, or the
   message, is left for the caller to check and free. */
static int call(const HoieDbConnection *connection, const uint8_t *frame, size_t len, uint8_t **answer, size_t *answer_len, char **error) {
    *answer = NULL;
    *answer_len = 0;
    *error = NULL;
    return hoie_db_call(connection, frame, len, 10000, answer, answer_len, error);
}

/* Sends one frame and checks that the answer is `expected`, byte for
   byte. */
static void exchange(const HoieDbConnection *connection, const uint8_t *frame, size_t len, const uint8_t *expected, size_t expected_len) {
    uint8_t *answer;
    size_t answer_len;
    char *error;
    CHECK(call(connection, frame, len, &answer, &answer_len, &error) == HOIE_DB_OK);
    CHECK(error == NULL);
    CHECK(answer_len == expected_len);
    CHECK(memcmp(answer, expected, expected_len) == 0);
    hoie_db_bytes_free(answer, answer_len);
}

int main(void) {
    char dir[] = "/tmp/hoie-database-c-test-XXXXXX";
    CHECK(mkdtemp(dir) != NULL);
    char path[sizeof dir + 8];
    snprintf(path, sizeof path, "%s/data", dir);

    char *error = NULL;
    HoieDbDirectory *directory = hoie_db_open(path, &error);
    CHECK(directory != NULL);
    CHECK(error == NULL);

    HoieDbDatabase *admin = hoie_db_admin(directory, &error);
    CHECK(admin != NULL);
    HoieDbConnection *connection = hoie_db_connect(admin);
    CHECK(connection != NULL);

    /* The greeting is answered as a server answers it: one frame, of tag
       2 (hello), the newest protocol version the library speaks, which
       is at least the 2 asked for, and the server's name, which is
       "database" and its version. */
    uint8_t *answer;
    size_t answer_len;
    CHECK(call(connection, HELLO_ADMIN, sizeof HELLO_ADMIN, &answer, &answer_len, &error) == HOIE_DB_OK);
    CHECK(answer_len >= 4 + 6);
    uint32_t length = (uint32_t)answer[0] | (uint32_t)answer[1] << 8 | (uint32_t)answer[2] << 16 | (uint32_t)answer[3] << 24;
    CHECK(length == answer_len - 4);
    CHECK(answer[4] == 0x02);
    uint32_t version = (uint32_t)answer[5] | (uint32_t)answer[6] << 8 | (uint32_t)answer[7] << 16 | (uint32_t)answer[8] << 24;
    CHECK(version >= 2);
    size_t name_len = answer[9];
    CHECK(name_len < 0x80 && 10 + name_len == answer_len);
    CHECK(name_len > 9 && memcmp(answer + 10, "database ", 9) == 0);
    printf("greeted by %.*s, of protocol version %u\n", (int)name_len, (const char *)(answer + 10), (unsigned)version);
    hoie_db_bytes_free(answer, answer_len);

    /* Whoever holds the directory administers it. */
    exchange(connection, CREATE_DATABASE, sizeof CREATE_DATABASE, OK, sizeof OK);
    exchange(connection, LIST_DATABASES, sizeof LIST_DATABASES, NAMES_D, sizeof NAMES_D);

    /* Bytes that are not one whole frame end the connection, with a
       message, as a socket's error does. */
    CHECK(call(connection, LIST_DATABASES, sizeof LIST_DATABASES - 1, &answer, &answer_len, &error) == HOIE_DB_FAILED);
    CHECK(answer == NULL);
    CHECK(error != NULL && strlen(error) > 0);
    hoie_db_string_free(error);

    /* One process has a directory at a time, and this one has it. */
    HoieDbDirectory *again = hoie_db_open(path, &error);
    CHECK(again == NULL);
    CHECK(error != NULL && strstr(error, "in use") != NULL);
    hoie_db_string_free(error);

    hoie_db_connection_close(connection);
    hoie_db_connection_free(connection);
    hoie_db_database_free(admin);
    uint8_t code = 0;
    error = NULL;
    CHECK(hoie_db_close(directory, &code, &error) == HOIE_DB_OK);
    CHECK(error == NULL);
    hoie_db_directory_free(directory);

    /* With every handle freed, the files are let go of: the directory
       opens again, and has what was created in it. */
    directory = hoie_db_open(path, &error);
    CHECK(directory != NULL);
    admin = hoie_db_admin(directory, &error);
    connection = hoie_db_connect(admin);
    CHECK(call(connection, HELLO_ADMIN, sizeof HELLO_ADMIN, &answer, &answer_len, &error) == HOIE_DB_OK);
    hoie_db_bytes_free(answer, answer_len);
    exchange(connection, LIST_DATABASES, sizeof LIST_DATABASES, NAMES_D, sizeof NAMES_D);
    hoie_db_connection_free(connection);
    hoie_db_database_free(admin);
    CHECK(hoie_db_close(directory, &code, NULL) == HOIE_DB_OK);
    hoie_db_directory_free(directory);

    CHECK(nftw(dir, remove_entry, 16, FTW_DEPTH | FTW_PHYS) == 0);
    printf("%d checks held\n", checks);
    return 0;
}
