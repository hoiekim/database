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
// starts. One process has a directory at a time: while this one holds
// it, another process, or a server, cannot open it.
func Open(path string) (*Embedded, error) {
	if strings.ContainsRune(path, 0) {
		return nil, errors.New("a path with a zero byte in it")
	}
	text := C.CString(path)
	defer C.free(unsafe.Pointer(text))
	var why *C.char
	opened := C.hoie_db_open(text, &why)
	if opened == nil {
		return nil, errors.New(message(why))
	}
	d := &directory{opened}
	runtime.SetFinalizer(d, func(d *directory) { C.hoie_db_directory_free(d.c) })
	return &Embedded{directory: d}, nil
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

// Database is a client of the database name, as its owner: the database
// is created if there is none of that name. It is a client of the
// database as it is now: if the database is dropped, or restored over,
// the client is told so with CodeUnavailable; ask again. One connection
// is opened before it returns, as database.ConnectConfig does.
//
// Each call makes a client of its own, which is kept until Close: ask
// once for each database, and share the client.
func (e *Embedded) Database(ctx context.Context, name string, settings ...Setting) (*database.Client, error) {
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
	return e.client(ctx, newHandle(db), name, settings)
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
		done <- c.call(frame, timeoutMs)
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
	defer c.done()
	var data *C.uint8_t
	var length C.size_t
	var why *C.char
	var start *C.uint8_t
	if len(frame) > 0 {
		start = (*C.uint8_t)(unsafe.Pointer(&frame[0]))
	}
	switch C.hoie_db_call(c.c, start, C.size_t(len(frame)), timeoutMs, &data, &length, &why) {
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
