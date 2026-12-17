package database

// Serial over a transport that begins serial transactions, scripted
// here: what reaches the caller when work fails and the rollback that
// follows fails too. The rollback waits for what work read to reach the
// disk; if that fails, the caller is told so, and not what work made of
// commits that may never have been.

import (
	"context"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"reflect"
	"sync"
	"testing"
	"time"
)

const (
	tagHello    = 1
	tagRollback = 5
)

// scripted is a connection that begins serial transactions and answers a
// rollback with the response of the golden vectors named rollback. The
// tags of the requests it is sent, and -1 for each serial transaction
// begun, go to asked.
type scripted struct {
	answers  map[string][]byte
	rollback string
	mu       *sync.Mutex
	asked    *[]int
}

func (s scripted) Call(_ context.Context, frame []byte) ([]byte, error) {
	// The tag is after the frame's length and its timeout_ms.
	at := 4
	for frame[at]&0x80 != 0 {
		at++
	}
	tag := int(frame[at+1])
	s.mu.Lock()
	*s.asked = append(*s.asked, tag)
	s.mu.Unlock()
	switch tag {
	case tagHello:
		return s.answers["response.hello"], nil
	case tagRollback:
		return s.answers[s.rollback], nil
	}
	return s.answers["response.ok"], nil
}

func (s scripted) BeginSerial(context.Context, time.Duration) ([]byte, error) {
	s.mu.Lock()
	*s.asked = append(*s.asked, -1)
	s.mu.Unlock()
	return s.answers["response.ok"], nil
}

func (s scripted) Close() error { return nil }

// scriptedClient is a client of one scripted connection, and what it was asked.
func scriptedClient(t *testing.T, rollback string) (*Client, func() []int) {
	t.Helper()
	answers := map[string][]byte{}
	for _, v := range loadFixtures(t).Vectors {
		payload, err := hex.DecodeString(v.Hex)
		if err != nil {
			t.Fatal(err)
		}
		answers[v.Name] = binary.LittleEndian.AppendUint32(nil, uint32(len(payload)))
		answers[v.Name] = append(answers[v.Name], payload...)
	}
	var mu sync.Mutex
	var asked []int
	config := NewConfig("", 0, "test", "")
	config.PoolSize = 1
	config.Connector = func() (Transport, error) {
		return scripted{answers: answers, rollback: rollback, mu: &mu, asked: &asked}, nil
	}
	db, err := ConnectConfig(context.Background(), config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return db, func() []int {
		mu.Lock()
		defer mu.Unlock()
		return append([]int(nil), asked...)
	}
}

var errInsufficient = errors.New("insufficient funds")

func failing(*Transaction) error { return errInsufficient }

func TestSerialGivesTheRollbacksErrorNotWorksWhenTheRollbackAfterWorkFails(t *testing.T) {
	db, asked := scriptedClient(t, "response.error.Io")
	err := db.Serial(context.Background(), failing)
	var e *DbError
	if !errors.As(err, &e) || e.Code != CodeIo {
		t.Fatalf("expected the rollback's Io, got %v", err)
	}
	if got := asked(); !reflect.DeepEqual(got[len(got)-2:], []int{-1, tagRollback}) {
		t.Fatalf("asked %v", got)
	}
}

func TestSerialGivesWorksErrorWhenTheRollbackAfterItIsAnswered(t *testing.T) {
	db, asked := scriptedClient(t, "response.ok")
	if err := db.Serial(context.Background(), failing); !errors.Is(err, errInsufficient) {
		t.Fatalf("expected work's error, got %v", err)
	}
	if got := asked(); !reflect.DeepEqual(got[len(got)-2:], []int{-1, tagRollback}) {
		t.Fatalf("asked %v", got)
	}
}
