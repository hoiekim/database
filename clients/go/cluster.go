package database

import (
	"context"
	"fmt"
	"io"
	"sync"
)

// The archive, and moving a database from one server to another.

const (
	momentEnd uint8 = iota
	momentTime
	momentPosition
)

// Moment is a moment of a database's history: what Admin.Recover
// restores. The zero Moment is MomentEnd.
type Moment struct {
	kind       uint8
	time       Timestamp
	generation uint64
	offset     uint64
}

// MomentEnd is the last commit the archive holds.
func MomentEnd() Moment { return Moment{kind: momentEnd} }

// MomentTime is the last commit made at or before a time.
func MomentTime(t Timestamp) Moment { return Moment{kind: momentTime, time: t} }

// MomentPosition is the commit that ends at offset of log file
// generation. Admin.Archive lists these.
func MomentPosition(generation, offset uint64) Moment {
	return Moment{kind: momentPosition, generation: generation, offset: offset}
}

func (a *Admin) archived(ctx context.Context, req request, what string) (string, error) {
	res, err := a.client.call(ctx, req)
	if err != nil {
		return "", err
	}
	if res.tag != resText {
		return "", unexpected(what)
	}
	return res.text, nil
}

// Base writes a base of the named databases, or of all of them when none
// is named, to the server's archive (its DATABASE_ARCHIVE): the data
// file as of a checkpoint, which the archived log after it brings to any
// later moment. The server writes one by itself where the archive has
// none; a newer one makes a restore shorter, and lets what is older be
// removed from the archive. It returns a line for each base.
func (a *Admin) Base(ctx context.Context, databases ...string) (string, error) {
	return a.archived(ctx, baseRequest(databases), "base")
}

// Archive reads the server's archive and reports what it holds of the
// histories that history names: a database's name, one history's name,
// or "" for all of them. An error if one is not whole: a base or a log
// file is damaged or missing. With commits, the report has a line for
// every commit: its position in the log, as MomentPosition takes it, and
// its time.
func (a *Admin) Archive(ctx context.Context, history string, commits bool) (string, error) {
	return a.archived(ctx, archiveRequest(history, commits), "archive")
}

// Recover makes the database target what from held at the moment to,
// from the server's archive. from is a database's name, or the name of
// one history in the archive. target must not exist unless replace is
// set; replaced, it keeps its password, and new, it takes password. The
// server is as it was if this fails.
func (a *Admin) Recover(ctx context.Context, from string, to Moment, target string, replace bool, password string) (string, error) {
	return a.archived(ctx, recoverRequest(from, to, target, replace, password), "recover")
}

// Hold holds the named database for a move to another server: once this
// returns it takes no write, and a dump taken from then on holds every
// commit it ever acknowledged. Reads go on. The hold lasts until
// Held.Release, or until its connection or the server is lost: the
// database then takes writes again. See MoveDatabase. Only a server
// built with its cluster feature holds a database.
func (a *Admin) Hold(ctx context.Context, name string) (*Held, error) {
	l, err := a.client.pool.acquire(ctx)
	if err != nil {
		return nil, err
	}
	// Closed when the hold ends, never used again by another.
	l.held = true
	if err := ok(l.conn.call(ctx, holdRequest(name))); err != nil {
		l.release()
		return nil, err
	}
	return &Held{lease: l, name: name}, nil
}

// Attach asks a server of a cluster to have the named database,
// restoring it from the cluster's archive if no server has it. With
// force, also when another server has it: for a server that is gone for
// good, at the price of what it committed since its last log file
// reached the archive.
func (a *Admin) Attach(ctx context.Context, name string, force bool) error {
	return ok(a.client.call(ctx, attachRequest(name, force)))
}

// Detach asks a server of a cluster to let the named database go: all
// of it is then in the cluster's archive, and the next connection to it
// has it restored on whichever server is given it.
func (a *Admin) Detach(ctx context.Context, name string) error {
	return ok(a.client.call(ctx, detachRequest(name)))
}

// Held is a database held for a move: see Admin.Hold.
type Held struct {
	mu    sync.Mutex
	lease *lease
	name  string
}

// Name is the held database's name.
func (h *Held) Name() string { return h.name }

// DropDatabase drops the held database, on the connection that holds it,
// and so ends the hold. If the hold was lost meanwhile (the server
// restarted, the connection broke), so was the connection, and nothing
// is dropped: a database that took writes since it was copied is never
// removed by this.
func (h *Held) DropDatabase(ctx context.Context) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	l := h.lease
	if l == nil {
		return dbError(CodeInvalidRequest, "the hold on database %q has already ended", h.name)
	}
	h.lease = nil
	defer l.release()
	return ok(l.conn.call(ctx, dropDatabaseRequest(h.name, false)))
}

// Release lets go of the database, which takes writes again. A second
// call does nothing.
func (h *Held) Release() {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.lease != nil {
		h.lease.release()
		h.lease = nil
	}
}

// moved is an error of a move: the cause's code, with what became of the
// database.
func moved(cause error, format string, args ...any) *DbError {
	code, isDb := CodeOf(cause)
	if !isDb {
		code = CodeConnection
	}
	return &DbError{Code: code, Message: fmt.Sprintf(format, args...), cause: cause}
}

func message(err error) string {
	if db, isDb := err.(*DbError); isDb {
		return db.Message
	}
	return err.Error()
}

// MoveDatabase moves a database from one server to another, with
// everything it holds: tables, rows, counters, roles and its password.
// source and destination are clients with each server's administrator's
// password. It returns the bytes copied. The source must be a server
// built with its cluster feature (see Admin.Hold).
//
// The database takes no write from the moment the move begins: a write
// is answered CodeUnavailable, and reads go on. It is then copied as it
// stands, and dropped from the source only once the destination holds
// all of it. So every commit acknowledged before the move is at the
// destination after it, and none was acknowledged during it. A move that
// fails, or is cut off, before the destination has been sent the end of
// the restore leaves the database on the source, taking writes again,
// and nothing at the destination.
//
// The outcomes that are not one of those two come after that. The
// connection to the source lost while it is asked to drop the database:
// whether it did is then not known here. The connection to the
// destination lost (CodeConnection) once it may have been sent the end
// of the restore: whether the destination put the database in place is
// not known here. Either error says so and what to look at, and nothing
// is removed. And a move cut off once the destination has been sent that
// end (ctx cancelled, or the process or the source killed) may leave the
// database on both; the source's then takes writes again and is the one
// to keep.
func MoveDatabase(ctx context.Context, source, destination *Client, name string) (int64, error) {
	there, err := destination.Admin().ListDatabases(ctx)
	if err != nil {
		return 0, err
	}
	for _, database := range there {
		if database == name {
			return 0, dbError(CodeAlreadyExists, "the destination already has a database %q: nothing was moved", name)
		}
	}
	held, err := source.Admin().Hold(ctx, name)
	if err != nil {
		return 0, err
	}
	defer held.Release()
	from, into := io.Pipe()
	var dumped int64
	var dumpErr error
	done := make(chan struct{})
	go func() {
		defer close(done)
		dumped, dumpErr = source.Admin().Dump(ctx, into, name)
		// The end of the stream, which the restore waits for.
		into.Close()
	}()
	restoreErr := destination.Admin().Restore(ctx, from, false)
	// When the restore ended early, the dump stops at its next write
	// instead of waiting for a reader.
	from.CloseWithError(io.ErrClosedPipe)
	<-done
	// A restore that failed stopped the dump too: its reason is the one.
	// The connection to the destination lost: the restore's end may have
	// reached it, and it may then have put the database in place.
	if isCode(restoreErr, CodeConnection) {
		return 0, moved(restoreErr, "database %q was not moved: the connection to the destination was lost (%s); it takes writes again here; if the destination now has %q (`database list` there), drop it there", name, message(restoreErr), name)
	}
	if restoreErr != nil {
		return 0, moved(restoreErr, "database %q was not moved: the destination did not take it: %s", name, message(restoreErr))
	}
	if dumpErr != nil {
		// The restore ended on a stream that did: it loaded nothing, or
		// it would have failed. Nothing is left to chance.
		destination.Admin().DropDatabaseIfExists(ctx, name)
		return 0, moved(dumpErr, "database %q was not moved: the source did not give it whole: %s", name, message(dumpErr))
	}
	err = held.DropDatabase(ctx)
	if err == nil {
		return dumped, nil
	}
	if isCode(err, CodeConnection) {
		return 0, moved(err, "database %q was copied to the destination, and the connection to the source was lost as it was asked to drop it: %s. Look at the source (`database list`). If it no longer has %q, the move is done. If it has, it takes writes again and is the one to keep: drop the copy at the destination", name, message(err), name)
	}
	// The source refused, and keeps the database: the copy goes.
	copied := "the copy at the destination was removed"
	if cleaning := destination.Admin().DropDatabase(ctx, name); cleaning != nil {
		copied = fmt.Sprintf("the copy at the destination could not be removed (%s): drop it there", message(cleaning))
	}
	return 0, moved(err, "database %q was not moved: the source would not drop it (%s); it takes writes again, and %s", name, message(err), copied)
}
