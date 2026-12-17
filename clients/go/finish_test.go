package database

import (
	"bytes"
	"context"
	"testing"
)

// idle is how many connections the client's pool holds idle.
func idle(db *Client) int {
	db.pool.mu.Lock()
	defer db.pool.mu.Unlock()
	return len(db.pool.idle)
}

// A transaction whose commit or rollback was never sent, its caller
// gone first, is still open on the server: its connection is closed,
// never pooled for the next caller.
func TestATransactionEndedByAGoneCallerIsNotPooled(t *testing.T) {
	ctx := context.Background()
	for _, end := range []string{"commit", "rollback"} {
		t.Run(end, func(t *testing.T) {
			// The begin answered first, then the statement.
			p := &played{answer: func(_ []byte, before int) [][]byte {
				if before == 0 {
					return [][]byte{okAnswer}
				}
				return [][]byte{noRows}
			}}
			db := p.client(t)
			tx, err := db.Begin(ctx)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := tx.Execute(ctx, statement7(), 5); err != nil {
				t.Fatal(err)
			}
			gone, cancel := context.WithCancel(ctx)
			cancel()
			finish := tx.Commit
			if end == "rollback" {
				finish = tx.Rollback
			}
			if err := finish(gone); !isCode(err, CodeConnection) {
				t.Fatal(err)
			}
			if n := idle(db); n != 0 {
				t.Fatalf("%d connections pooled", n)
			}
		})
	}
}

// A restore whose end was never sent, its caller gone first, is still
// unfinished on the server: its connection is closed, never pooled.
func TestARestoreEndedByAGoneCallerIsNotPooled(t *testing.T) {
	gone, cancel := context.WithCancel(context.Background())
	defer cancel()
	// The caller is gone once its one chunk has been answered.
	p := &played{answer: func(_ []byte, before int) [][]byte {
		if before == 1 {
			defer cancel()
		}
		return [][]byte{okAnswer}
	}}
	db := p.client(t)
	if err := db.Admin().Restore(gone, bytes.NewReader([]byte("dump")), false); !isCode(err, CodeConnection) {
		t.Fatal(err)
	}
	if n := idle(db); n != 0 {
		t.Fatalf("%d connections pooled", n)
	}
}
