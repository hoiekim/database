// Package embedded is the database held in the application's own
// process, where an application would otherwise embed SQLite: the client
// of github.com/hoiekim/database/clients/go, the one an application
// connects to a server with, on a data directory it holds itself.
//
//	here, err := embedded.Open("./data")
//	db, err := here.Database(ctx, "shop") // a *database.Client; the database is created if it is not there
//	err = db.CreateTableIfNotExists(ctx, database.NewTable("items").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id"))
//	err = here.Close()
//
// Each of the client's connections is a connection of the directory, in
// place of a socket: the client writes the frames it writes to a server,
// and the library hoie_database_embedded, linked into the program,
// answers them as a server would, in this process, on threads of its
// own. docs/CLIENT.md in the repository has what is the same as with a
// server and what is not.
package embedded

/*
// The library and its header are found where CGO_LDFLAGS and CGO_CFLAGS
// say: a directory that holds the static library alone (-L), so that it
// is linked into the program, and the header's (-I). In the repository
// the header is beside this module, in ../c/include, and the first line
// below finds it there.
#cgo CFLAGS: -I${SRCDIR}/../c/include
#cgo linux LDFLAGS: -lhoie_database_embedded -lm -ldl -lpthread
#cgo darwin LDFLAGS: -lhoie_database_embedded -lm
#include <stdlib.h>
#include "hoie_database.h"
*/
import "C"

import (
	"context"
	"errors"
	"fmt"
	"runtime"
	"slices"
	"strings"
	"sync"
	"time"
	"unsafe"

	database "github.com/hoiekim/database/clients/go"
)

// Version is this package's version, which is the client's.
const Version = database.Version

// message is a message the library wrote, freed.
func message(text *C.char) string {
	if text == nil {
		return "the library gave no reason"
	}
	defer C.hoie_db_string_free(text)
	return C.GoString(text)
}

// Embedded is the databases of one data directory, open in this process.
// It is safe to share between goroutines.
type Embedded struct {
	directory *directory
	mu        sync.Mutex
	// made is the clients made here, with their databases, to be closed
	// with the directory.
	made []made
	// closed is set by Close: a client made after it is ended at once.
	closed bool
}

type made struct {
	client *database.Client
	db     *handle
}

// directory is the library's handle of an open directory, freed when
// nothing refers to it any more. Freeing it does not close the directory.
type directory struct{ c *C.HoieDbDirectory }

// Open opens the databases of the directory at path, creating it if it
// is not there and recovering each database, as a server does when it
// starts, with a server's settings unless options say otherwise. One
// process has a directory at a time: while this one holds it, another
// process, or a server, cannot open it.
//
// Options that cannot be, such as a negative time, are refused with a
// *database.DbError of CodeInvalidRequest, before anything is opened.
func Open(path string, options ...Option) (*Embedded, error) {
	if strings.ContainsRune(path, 0) {
		return nil, errors.New("a path with a zero byte in it")
	}
	var settings C.HoieDbSettings
	settings.size = C.size_t(unsafe.Sizeof(settings))
	if C.hoie_db_settings_default(&settings) != C.HOIE_DB_OK {
		return nil, &database.DbError{Code: database.CodeInternal, Message: "the library did not fill the settings of the directory"}
	}
	o := &openSettings{c: &settings}
	for _, option := range options {
		option(o)
	}
	if o.refused != "" {
		return nil, &database.DbError{Code: database.CodeInvalidRequest, Message: invalidSetting + o.refused}
	}
	if o.archive != nil {
		archive := C.CString(*o.archive)
		defer C.free(unsafe.Pointer(archive))
		settings.archive = archive
	}
	text := C.CString(path)
	defer C.free(unsafe.Pointer(text))
	var why *C.char
	opened := C.hoie_db_open_with(text, &settings, &why)
	if opened == nil {
		refused := message(why)
		// Settings only the library could tell cannot be.
		if strings.HasPrefix(refused, invalidSetting) {
			return nil, &database.DbError{Code: database.CodeInvalidRequest, Message: refused}
		}
		return nil, errors.New(refused)
	}
	d := &directory{opened}
	runtime.SetFinalizer(d, func(d *directory) { C.hoie_db_directory_free(d.c) })
	return &Embedded{directory: d}, nil
}

// invalidSetting begins the message of a setting that cannot be.
const invalidSetting = "invalid setting of the directory: "

// LongestArchiveKeep is the longest an archive keeps commits for, short
// of for ever (DATABASE_ARCHIVE_DAYS): 36500 days.
const LongestArchiveKeep = 36_500 * 24 * time.Hour

// Option is a setting of the directory, as a server takes it from its
// environment (docs/OPERATIONS.md in the repository): each is a server's
// default unless given.
type Option func(*openSettings)

type openSettings struct {
	c       *C.HoieDbSettings
	archive *string
	// refused is why an option cannot be, if one cannot.
	refused string
}

// millis is d in milliseconds, with why it cannot be a time if it cannot.
func (o *openSettings) millis(what string, d time.Duration) C.uint64_t {
	if d < 0 {
		o.refused = fmt.Sprintf("%s is a negative time, %v", what, d)
		return 0
	}
	return C.uint64_t(d.Milliseconds())
}

// CacheMB is the memory for cached pages, shared by every database, in
// MB (DATABASE_CACHE_MB): 32 unless given.
func CacheMB(mb uint64) Option {
	return func(o *openSettings) {
		if mb > uint64(^uint(0)>>20) {
			o.refused = fmt.Sprintf("a page cache of %d MB is more than this machine can address", mb)
			return
		}
		o.c.cache_mb = C.uint64_t(mb)
	}
}

// Sync is whether a commit waits for the disk: true unless given. False
// is for tests: a crash can then lose the last moments of commits, never
// corrupt them.
func Sync(sync bool) Option {
	return func(o *openSettings) { o.c.sync = flag(sync) }
}

// WriteLockWait is how long a write that is not in a transaction waits
// for the database's write lock: 30 seconds unless given. A client's own
// LockWait is how long its transactions wait.
func WriteLockWait(d time.Duration) Option {
	return func(o *openSettings) { o.c.lock_wait_ms = o.millis("the write lock wait", d) }
}

// SlowStatement has a statement that takes d or longer written to the
// process's standard error, with what it read (DATABASE_SLOW_MS). None
// is unless given.
func SlowStatement(d time.Duration) Option {
	return func(o *openSettings) { o.c.slow_ms = C.int64_t(o.millis("the slow statement", d)) }
}

// Plan is whether a query that names no way in has one chosen for it
// (DATABASE_PLAN): true unless given. False: it reads its whole table.
func Plan(plan bool) Option {
	return func(o *openSettings) { o.c.plan = flag(plan) }
}

// Archive is a directory to keep the log in beyond its checkpoints, so
// that a database can be restored as it stood at a moment
// (DATABASE_ARCHIVE). None is kept unless given.
func Archive(path string) Option {
	return func(o *openSettings) {
		if path == "" || strings.ContainsRune(path, 0) {
			o.refused = "the archive is not the path of a directory"
			return
		}
		o.archive = &path
	}
}

// ArchiveEvery is, with an archive, the longest a commit waits before
// its log file is copied there (DATABASE_ARCHIVE_SECONDS): 60 seconds
// unless given; 0 leaves it to the ordinary checkpoints.
func ArchiveEvery(d time.Duration) Option {
	return func(o *openSettings) { o.c.archive_every_ms = o.millis("the archive's copy", d) }
}

// ArchiveKeep is, with an archive, how far back it restores to
// (DATABASE_ARCHIVE_DAYS): 7 days unless given; 0 keeps everything, for
// ever. At most LongestArchiveKeep.
func ArchiveKeep(d time.Duration) Option {
	return func(o *openSettings) {
		if d > LongestArchiveKeep {
			o.refused = "an archive keeps commits for at most 36500 days, or for ever (zero)"
			return
		}
		o.c.archive_keep_ms = o.millis("the archive's keep", d)
	}
}

// uncheckedArchiveKeep is ArchiveKeep as the library alone checks it: for
// a test of what the library refuses.
func uncheckedArchiveKeep(ms uint64) Option {
	return func(o *openSettings) { o.c.archive_keep_ms = C.uint64_t(ms) }
}

func flag(on bool) C.int {
	if on {
		return 1
	}
	return 0
}

// Setting changes the configuration of a client made here: of its
// fields, those that are not about reaching a server.
type Setting func(*database.Config)

// PoolSize is how many connections the client keeps at most.
func PoolSize(n int) Setting { return func(c *database.Config) { c.PoolSize = n } }

// StatementTimeout is how long a statement may run; 0 for no limit.
func StatementTimeout(d time.Duration) Setting {
	return func(c *database.Config) { c.StatementTimeout = d }
}

// LockWait is how long a statement waits for a lock.
func LockWait(d time.Duration) Setting { return func(c *database.Config) { c.LockWait = d } }

// OptimisticRuns is how many times a client's Transaction runs its work
// beside other writers before it runs it as the database's only writer:
// 2 unless given. With 0 every transaction takes the write lock from
// its start. See database.Config.OptimisticRuns.
func OptimisticRuns(n int) Setting { return func(c *database.Config) { c.OptimisticRuns = n } }

// Database is a client of the database name, as its owner: the database
// is created if there is none of that name. It is a client of the
// database as it is now: if the database is dropped, or restored over,
// the client is told so with CodeUnavailable; ask again. One connection
// is opened before it returns, as database.ConnectConfig does.
//
// Each call makes a client of its own, which is kept until Close: ask
// once for each database, and share the client.
func (e *Embedded) Database(ctx context.Context, name string, settings ...Setting) (*database.Client, error) {
	db, err := e.database(name)
	if err != nil {
		return nil, err
	}
	return e.client(ctx, db, name, settings)
}

// database is the library's handle of the database name.
func (e *Embedded) database(name string) (*handle, error) {
	if strings.ContainsRune(name, 0) {
		return nil, &database.DbError{Code: database.CodeInvalidRequest, Message: "a database name with a zero byte in it"}
	}
	text := C.CString(name)
	defer C.free(unsafe.Pointer(text))
	var why *C.char
	db := C.hoie_db_database(e.directory.c, text, &why)
	runtime.KeepAlive(e.directory)
	if db == nil {
		return nil, errors.New(message(why))
	}
	return newHandle(db), nil
}

// Admin is a client on no database: for creating, dropping and listing
// them, and restoring.
func (e *Embedded) Admin(ctx context.Context) (*database.Client, error) {
	var why *C.char
	db := C.hoie_db_admin(e.directory.c, &why)
	runtime.KeepAlive(e.directory)
	if db == nil {
		return nil, errors.New(message(why))
	}
	return e.client(ctx, newHandle(db), "", nil)
}

func (e *Embedded) client(ctx context.Context, db *handle, name string, settings []Setting) (*database.Client, error) {
	config := database.NewConfig("", 0, name, "")
	for _, setting := range settings {
		setting(&config)
	}
	config.Connector = db.connect
	client, err := database.ConnectConfig(ctx, config)
	if err != nil {
		db.release()
		return nil, err
	}
	e.mu.Lock()
	if e.closed {
		// Close ran while the client was made, and has ended those it
		// found: this one is ended here, as they were.
		e.mu.Unlock()
		db.release()
		client.Close()
		return nil, closedError()
	}
	e.made = append(e.made, made{client, db})
	e.mu.Unlock()
	return client, nil
}

// closedError is what is asked of a directory once it is closed.
func closedError() *database.DbError {
	return &database.DbError{Code: database.CodeUnavailable, Message: "the directory was closed: open it again"}
}

// Close writes a checkpoint of every database, so that the next opening
// has nothing to replay, and ends the clients made here: their requests
// are answered with CodeUnavailable from then on. A transaction or a lock
// still held keeps the files open until it ends. Not calling Close loses
// nothing: what was committed is in the log, and the next opening
// replays it. A second call does nothing.
//
// A checkpoint that cannot be written is a *database.DbError.
func (e *Embedded) Close() error {
	e.mu.Lock()
	made := e.made
	e.made = nil
	e.closed = true
	e.mu.Unlock()
	for _, m := range made {
		m.db.release()
		m.client.Close()
	}
	var code C.uint8_t
	var why *C.char
	status := C.hoie_db_close(e.directory.c, &code, &why)
	runtime.KeepAlive(e.directory)
	switch status {
	case C.HOIE_DB_OK:
		return nil
	case C.HOIE_DB_REFUSED:
		return &database.DbError{Code: errorCode(uint8(code)), Message: message(why)}
	}
	return errors.New(message(why))
}

// errorCode is a code as the wire protocol numbers it: one this version
// does not know is CodeInternal, as the client reads it.
func errorCode(number uint8) database.ErrorCode {
	if code := database.ErrorCode(number); slices.Contains(database.ErrorCodes(), code) {
		return code
	}
	return database.CodeInternal
}

// handle is the library's handle of a database, freed when nothing
// refers to it any more: neither the directory nor a client made from it.
type handle struct{ c *C.HoieDbDatabase }

func newHandle(c *C.HoieDbDatabase) *handle {
	h := &handle{c}
	runtime.SetFinalizer(h, func(h *handle) { C.hoie_db_database_free(h.c) })
	return h
}

// release makes no more connections: those asked for after it are
// refused, with the reason, as a server's error.
func (h *handle) release() {
	C.hoie_db_database_release(h.c)
	runtime.KeepAlive(h)
}

// connect is the client's Connector.
func (h *handle) connect() (database.Transport, error) {
	c := C.hoie_db_connect(h.c)
	runtime.KeepAlive(h)
	if c == nil {
		return nil, errors.New("the library made no connection")
	}
	t := &connection{c: c}
	// A connection the client drops without closing is freed, and so
	// closed, when nothing refers to it any more: a call under way
	// refers to it until it returns.
	runtime.SetFinalizer(t, (*connection).finalize)
	return t, nil
}

// errFailed is a connection's end, as a socket's error is.
type errFailed string

func (e errFailed) Error() string { return string(e) }

// connection is one connection of a database, as the client's
// Transport.
type connection struct {
	mu sync.Mutex
	c  *C.HoieDbConnection
	// calls is how many calls are under way: the connection is freed
	// once it is closed and the last of them has returned.
	calls  int
	closed bool
}

type answer struct {
	bytes []byte
	err   error
}

// Call answers a frame on a goroutine of its own, so that a caller whose
// ctx is done is not kept waiting: the connection is then closed, and
// the request goes on to its end.
func (c *connection) Call(ctx context.Context, frame []byte) ([]byte, error) {
	return c.ask(ctx, func(timeoutMs C.uint64_t) answer { return c.call(frame, timeoutMs) })
}

// ask runs calling, a call of the library, as Call runs one.
func (c *connection) ask(ctx context.Context, calling func(timeoutMs C.uint64_t) answer) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		// Nothing is asked of the library for a caller already gone.
		return nil, err
	}
	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		return nil, errFailed("the connection is closed")
	}
	c.calls++
	c.mu.Unlock()
	var timeoutMs C.uint64_t
	if deadline, ok := ctx.Deadline(); ok {
		// At least a millisecond: 0 is no limit.
		timeoutMs = C.uint64_t(max(time.Until(deadline).Milliseconds(), 1))
	}
	done := make(chan answer, 1)
	go func() {
		done <- calling(timeoutMs)
	}()
	select {
	case got := <-done:
		return got.bytes, got.err
	case <-ctx.Done():
		c.Close()
		return nil, ctx.Err()
	}
}

func (c *connection) call(frame []byte, timeoutMs C.uint64_t) answer {
	return c.answer(func(data **C.uint8_t, length *C.size_t, why **C.char) C.int {
		var start *C.uint8_t
		if len(frame) > 0 {
			start = (*C.uint8_t)(unsafe.Pointer(&frame[0]))
		}
		return C.hoie_db_call(c.c, start, C.size_t(len(frame)), timeoutMs, data, length, why)
	})
}

// BeginSerial begins a serial transaction on the connection, waiting up
// to lockWait for the write lock: the frame of its answer, as Call gives
// it, and with the same waiting for ctx.
func (c *connection) BeginSerial(ctx context.Context, lockWait time.Duration) ([]byte, error) {
	lockWaitMs := C.uint64_t(max(lockWait.Milliseconds(), 0))
	return c.ask(ctx, func(timeoutMs C.uint64_t) answer {
		return c.answer(func(data **C.uint8_t, length *C.size_t, why **C.char) C.int {
			return C.hoie_db_begin_serial(c.c, lockWaitMs, timeoutMs, data, length, why)
		})
	})
}

// answer is what the library's call gives, with the connection's call
// ended.
func (c *connection) answer(calling func(data **C.uint8_t, length *C.size_t, why **C.char) C.int) answer {
	defer c.done()
	var data *C.uint8_t
	var length C.size_t
	var why *C.char
	switch calling(&data, &length, &why) {
	case C.HOIE_DB_OK:
		defer C.hoie_db_bytes_free(data, length)
		bytes := make([]byte, length)
		if length > 0 {
			copy(bytes, unsafe.Slice((*byte)(unsafe.Pointer(data)), length))
		}
		return answer{bytes: bytes}
	case C.HOIE_DB_TIMED_OUT:
		if why != nil {
			C.hoie_db_string_free(why)
		}
		return answer{err: context.DeadlineExceeded}
	}
	return answer{err: errFailed(message(why))}
}

// done ends a call, freeing the connection if it was the last of a
// closed one.
func (c *connection) done() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.calls--
	c.free()
}

// finalize frees the connection unless Close and its last call have.
func (c *connection) finalize() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.c != nil {
		C.hoie_db_connection_free(c.c)
		c.c = nil
	}
}

func (c *connection) free() {
	if c.closed && c.calls == 0 && c.c != nil {
		C.hoie_db_connection_free(c.c)
		c.c = nil
	}
}

// Close ends the connection: its transaction is rolled back and its
// named locks are let go of, as a server does when a socket closes.
func (c *connection) Close() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !c.closed {
		c.closed = true
		C.hoie_db_connection_close(c.c)
		c.free()
	}
	return nil
}
