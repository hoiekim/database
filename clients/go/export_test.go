package database

import (
	"context"
	"crypto/tls"
	"slices"
	"testing"
	"time"
)

// What the tests of package database_test reach inside the client for.

// RawConn is one connection outside any pool, for tests that look at the
// frames of an answer.
type RawConn struct{ c *conn }

// OpenRawConn opens a connection and greets the server.
func OpenRawConn(ctx context.Context, config Config) (*RawConn, error) {
	c, err := openConn(ctx, &config, nil)
	if err != nil {
		return nil, err
	}
	return &RawConn{c}, nil
}

// SendQuery sends a query without reading its answer.
func (r *RawConn) SendQuery(ctx context.Context, q Query) error {
	return r.c.send(ctx, queryRequest(q.spec))
}

// SendPing sends a ping without reading its answer.
func (r *RawConn) SendPing(ctx context.Context) error { return r.c.send(ctx, plain(reqPing)) }

// CallPing sends a ping and reads its answer.
func (r *RawConn) CallPing(ctx context.Context) error { return ok(r.c.call(ctx, plain(reqPing))) }

// Frame is one frame of an answer of rows.
type Frame struct {
	IsRows   bool
	More     bool
	Affected uint64
	Rows     int
}

// Receive reads one frame.
func (r *RawConn) Receive(ctx context.Context) (Frame, error) {
	res, err := r.c.receive(ctx)
	if err != nil || res.tag != resRows {
		return Frame{}, err
	}
	return Frame{IsRows: true, More: res.more, Affected: res.rows.affected, Rows: len(res.rows.rows)}, nil
}

// Settle marks the answer read whole.
func (r *RawConn) Settle() { r.c.settle() }

// Secured is whether the connection is a socket under TLS.
func (r *RawConn) Secured() bool {
	s, isSocket := r.c.s.(*socketStream)
	if !isSocket {
		return false
	}
	_, isTLS := s.c.(*tls.Conn)
	return isTLS && r.c.secured
}

// Close closes the connection.
func (r *RawConn) Close() { r.c.close() }

// AgeIdle makes the client's idle connections look unused for a while
// longer than they have been.
func AgeIdle(c *Client, by time.Duration) {
	c.pool.mu.Lock()
	defer c.pool.mu.Unlock()
	for _, idle := range c.pool.idle {
		idle.lastUsed = idle.lastUsed.Add(-by)
	}
}

// Idle is how many connections the client keeps idle.
func Idle(c *Client) int {
	c.pool.mu.Lock()
	defer c.pool.mu.Unlock()
	return len(c.pool.idle)
}

// ShardsReached is the numbers of the shards of a sharded database the
// client has sent a statement straight to.
func ShardsReached(c *Client) []uint32 {
	c.shards.mu.Lock()
	defer c.shards.mu.Unlock()
	reached := make([]uint32, 0, len(c.shards.pools))
	for n := range c.shards.pools {
		reached = append(reached, n)
	}
	slices.Sort(reached)
	return reached
}

// CreateIndexIsVector checks that a request to create the index encodes
// to the bytes of the golden vector request.<name>, for the builders of
// package databasetest, which the tests of this package cannot import.
func CreateIndexIsVector(t *testing.T, name, table string, index IndexDef, ifNotExists bool) {
	t.Helper()
	sameAs(t, vectorsByName(t), name, createIndexRequest(table, index.spec, ifNotExists))
}
