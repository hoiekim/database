package database

// The golden vectors: this client writes the bytes the server's own code
// writes, and reads what it writes as the same messages.
//
// protocol/fixtures/vectors.json is kept by a test of the Rust crate
// (protocol/tests/vectors.rs). Every request in it is built here from its
// description and must encode to the same bytes; every response is
// decoded here from its bytes and must come out as described.

import (
	"bytes"
	"encoding/hex"
	"errors"
	"testing"

	"github.com/hoiekim/database/clients/go/ast"
)

// sameNumbers checks that the names this client gives to numbers are the
// server's, both ways.
func sameNumbers[T interface {
	~uint8 | ~uint16
	String() string
}](t *testing.T, what string, ours []T, theirs map[string]int) {
	t.Helper()
	if len(ours) != len(theirs) {
		t.Errorf("%s: %d here, %d on the server", what, len(ours), len(theirs))
	}
	for _, member := range ours {
		if number, found := theirs[member.String()]; !found || number != int(member) {
			t.Errorf("%s: %s is %d here and %d (found: %v) on the server", what, member, member, number, found)
		}
	}
}

func TestEveryNameHasTheServersNumber(t *testing.T) {
	tables := loadFixtures(t).Tables
	sameNumbers(t, "functions", ast.Funcs(), tables["functions"])
	sameNumbers(t, "comparisons", ast.CmpOps(), tables["comparisons"])
	sameNumbers(t, "arithmetic", ast.ArithOps(), tables["arithmetic"])
	sameNumbers(t, "aggregates", ast.AggFuncs(), tables["aggregates"])
	sameNumbers(t, "subqueries", ast.SubqueryKinds(), tables["subqueries"])
	sameNumbers(t, "error codes", ErrorCodes(), tables["error_codes"])
}

func TestTheLimitsAreTheServers(t *testing.T) {
	f := loadFixtures(t)
	if ProtocolVersion != f.ProtocolVersion || MaxFrame != f.MaxFrame || MaxDepth != f.MaxNesting || MaxScale != f.MaxDecimalScale {
		t.Errorf("version %d, frame %d, depth %d, scale %d here; %d, %d, %d, %d on the server",
			ProtocolVersion, MaxFrame, MaxDepth, MaxScale, f.ProtocolVersion, f.MaxFrame, f.MaxNesting, f.MaxDecimalScale)
	}
}

func TestEveryRequestEncodesToTheServersBytes(t *testing.T) {
	seen := 0
	for _, vector := range loadFixtures(t).Vectors {
		if vector.Kind != "request" {
			continue
		}
		t.Run(vector.Name, func(t *testing.T) {
			encoded, err := encodeRequest(requestFrom(vector.Message), u64(vector.TimeoutMs), nil)
			if err != nil {
				t.Fatal(err)
			}
			if got := hex.EncodeToString(encoded); got != vector.Hex {
				t.Errorf("encoded as\n%s\nnot\n%s", got, vector.Hex)
			}
		})
		seen++
	}
	if seen <= 50 {
		t.Errorf("only %d requests", seen)
	}
}

// TestWhatIsEncodedDecodesToTheSame reads the statements inside requests
// back with this client's own decoders (which the server's answers to
// Describe need) and writes them again.
func TestWhatIsEncodedDecodesToTheSame(t *testing.T) {
	type codec struct {
		get func(*reader) any
		put func(*writer, any)
	}
	codecs := map[uint8]codec{
		reqQuery:  {func(r *reader) any { return getQuery(r) }, func(w *writer, v any) { putQuery(w, v.(ast.QuerySpec)) }},
		reqInsert: {func(r *reader) any { return getInsert(r) }, func(w *writer, v any) { putInsert(w, v.(ast.InsertSpec)) }},
		reqUpdate: {func(r *reader) any { return getUpdate(r) }, func(w *writer, v any) { putUpdate(w, v.(ast.UpdateSpec)) }},
		reqDelete: {func(r *reader) any { return getDelete(r) }, func(w *writer, v any) { putDelete(w, v.(ast.DeleteSpec)) }},
	}
	seen := 0
	for _, vector := range loadFixtures(t).Vectors {
		if vector.Kind != "request" {
			continue
		}
		frame := unhex(vector.Hex)
		head := &reader{buf: frame}
		head.varint()
		tag := head.u8()
		c, found := codecs[tag]
		if !found {
			continue
		}
		seen++
		t.Run(vector.Name, func(t *testing.T) {
			decoded, err := decode(frame[head.pos:], c.get)
			if err != nil {
				t.Fatal(err)
			}
			w := &writer{}
			c.put(w, decoded)
			if !bytes.Equal(w.buf, frame[head.pos:]) {
				t.Errorf("written again as\n%x\nnot\n%x", w.buf, frame[head.pos:])
			}
			if tag == reqQuery {
				if got, want := canon(queryTo(decoded.(ast.QuerySpec))), canon(vector.Message["query"]); got != want {
					t.Errorf("decoded as\n%s\nnot\n%s", got, want)
				}
			}
		})
	}
	if seen <= 20 {
		t.Errorf("only %d statements", seen)
	}
}

func errorNames(f *fixtures) map[int]string {
	names := map[int]string{}
	for name, number := range f.Tables["error_codes"] {
		names[number] = name
	}
	return names
}

func TestEveryResponseDecodesToWhatItDescribes(t *testing.T) {
	f := loadFixtures(t)
	names := errorNames(f)
	seen := 0
	for _, vector := range f.Vectors {
		if vector.Kind != "response" {
			continue
		}
		seen++
		t.Run(vector.Name, func(t *testing.T) {
			res, err := decodeResponse(unhex(vector.Hex))
			if err != nil {
				t.Fatal(err)
			}
			if got, want := canon(responseTo(res, names)), canon(vector.Message); got != want {
				t.Errorf("decoded as\n%s\nnot\n%s", got, want)
			}
		})
	}
	if seen <= 30 {
		t.Errorf("only %d responses", seen)
	}
}

func TestTablesSurviveARoundTrip(t *testing.T) {
	for _, vector := range loadFixtures(t).Vectors {
		if vector.Name != "response.tables" {
			continue
		}
		frame := unhex(vector.Hex)
		res, err := decodeResponse(frame)
		if err != nil {
			t.Fatal(err)
		}
		w := &writer{}
		w.u8(resTables)
		putList(w, res.tables, putTable)
		if !bytes.Equal(w.buf, frame) {
			t.Errorf("written again as\n%x\nnot\n%x", w.buf, frame)
		}
		described := items(vector.Message, "tables")
		if len(described) != len(res.tables) {
			t.Fatalf("%d tables, not %d", len(res.tables), len(described))
		}
		for i, d := range described {
			// Built from the description and encoded, each is the bytes
			// the decoded one is.
			fromDescription, fromWire := &writer{}, &writer{}
			putTable(fromDescription, tableFrom(d.(object)))
			putTable(fromWire, res.tables[i])
			if !bytes.Equal(fromDescription.buf, fromWire.buf) {
				t.Errorf("table %d: %x from the description, %x from the wire", i, fromDescription.buf, fromWire.buf)
			}
		}
		return
	}
	t.Fatal("no vector response.tables")
}

func TestADamagedFrameIsAnErrorNeverACrash(t *testing.T) {
	var frames [][]byte
	for _, vector := range loadFixtures(t).Vectors {
		if vector.Kind != "response" {
			continue
		}
		frame := unhex(vector.Hex)
		for cut := range len(frame) {
			if _, err := decodeResponse(frame[:cut]); !isProtocolError(err) {
				t.Errorf("%s cut at %d: %v", vector.Name, cut, err)
			}
		}
		if _, err := decodeResponse(append(frame, 0)); !isProtocolError(err) {
			t.Errorf("%s with a byte more: %v", vector.Name, err)
		}
		if len(vector.Hex) > 40 {
			frames = append(frames, frame)
		}
	}
	state := uint64(0x1234_5678_9ABC_DEF0)
	for i := range 5_000 {
		state ^= state << 13
		state ^= state >> 7
		state ^= state << 17
		bad := append([]byte{}, frames[i%len(frames)]...)
		bad[state%uint64(len(bad))] ^= byte(state>>32) | 1
		if _, err := decodeResponse(bad); err != nil && !isProtocolError(err) {
			t.Errorf("%x: %v", bad, err)
		}
	}
}

func isProtocolError(err error) bool {
	var db *DbError
	return errors.As(err, &db) && db.Code == CodeConnection && bytes.HasPrefix([]byte(db.Message), []byte("malformed message: "))
}
