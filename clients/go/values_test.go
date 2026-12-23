package database

// How Go values stand for the database's, and the client's own parts
// that need no server: URLs and rows.

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/asn1"
	"encoding/hex"
	"errors"
	"math"
	"math/big"
	"reflect"
	"strings"
	"testing"
	"time"
)

func encodeValue(v any) ([]byte, error) {
	var out []byte
	err := func() (err error) {
		defer func() {
			if p := recover(); p != nil {
				err = p.(encodeError).err
			}
		}()
		w := &writer{}
		putValue(w, v)
		out = w.buf
		return nil
	}()
	return out, err
}

func mustEncode(t *testing.T, v any) []byte {
	t.Helper()
	out, err := encodeValue(v)
	if err != nil {
		t.Fatalf("%#v: %v", v, err)
	}
	return out
}

func back(t *testing.T, v any) any {
	t.Helper()
	out, err := decode(mustEncode(t, v), getValue)
	if err != nil {
		t.Fatalf("%#v: %v", v, err)
	}
	return out
}

func refusedValue(t *testing.T, v any) {
	t.Helper()
	if _, err := encodeValue(v); err == nil {
		t.Errorf("%#v was written", v)
	}
}

func TestEachGoTypeHasOneKind(t *testing.T) {
	seven := 7
	for tag, values := range map[uint8][]any{
		tagNull:      {nil, (*int)(nil)},
		tagTrue:      {true},
		tagFalse:     {false},
		tagInt:       {7, int8(7), int16(7), int32(7), int64(7), uint(7), uint8(7), uint16(7), uint32(7), uint64(7), &seven, big.NewInt(7)},
		tagFloat:     {7.0, float32(7)},
		tagDecimal:   {NewDecimal(7, 0)},
		tagText:      {"7"},
		tagBytes:     {[]byte("7")},
		tagUUID:      {UUID{7}},
		tagTimestamp: {time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC), Timestamp(7)},
		tagDate:      {NewDate(2026, 1, 1), Date(7)},
		tagJSON:      {map[string]any{"seven": 7}, JSON("7"), JSON(`[7]`)},
		tagList:      {[]any{7}, []int{7}, [1]int{7}, []string{}},
	} {
		for _, v := range values {
			if got := mustEncode(t, normalize(v))[0]; got != tag {
				t.Errorf("%#v has the tag %d, not %d", v, got, tag)
			}
		}
	}
	if !bytes.Equal(mustEncode(t, normalize([]int{7})), mustEncode(t, []any{int64(7)})) {
		t.Error("a []int is not the list of its items")
	}
	type name string
	if !bytes.Equal(mustEncode(t, normalize(name("x"))), mustEncode(t, "x")) {
		t.Error("a string of another name is not text")
	}
}

func TestIntegersAre64Bit(t *testing.T) {
	for _, n := range []int64{0, 1, -1, 63, 64, -64, -65, 1 << 53, math.MaxInt64, math.MinInt64} {
		if got := back(t, n); got != n {
			t.Errorf("%d came back as %#v", n, got)
		}
	}
	refusedValue(t, normalize(uint64(1<<63)))
	refusedValue(t, new(big.Int).Lsh(big.NewInt(1), 63))
	refusedValue(t, normalize(new(big.Int).Lsh(big.NewInt(1), 63)))
	// A *big.Int not normalized, as in an ast.Lit written by hand, is
	// written as normalize writes it: an integer, or NULL for a nil one.
	for v, want := range map[*big.Int]any{big.NewInt(7): int64(7), big.NewInt(math.MinInt64): int64(math.MinInt64), nil: nil} {
		if got := back(t, v); got != want {
			t.Errorf("%v came back as %#v", v, got)
		}
	}
	refusedValue(t, normalize(new(big.Int).Neg(new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 63), big.NewInt(1)))))
	for n, want := range map[int64]string{0: "\x03\x00", -1: "\x03\x01", 1: "\x03\x02", 64: "\x03\x80\x01"} {
		if got := string(mustEncode(t, n)); got != want {
			t.Errorf("%d is written %x, not %x", n, got, want)
		}
	}
}

func TestDecimalsAreExact(t *testing.T) {
	for _, text := range []string{"0", "-12345.67", "0.000001", "5.00", "123456789012345678.90", "170141183460469231731687303715884105727", "-0.000000000000000000000000000001"} {
		d, err := ParseDecimal(text)
		if err != nil {
			t.Fatalf("%s: %v", text, err)
		}
		if got := back(t, d).(Decimal).String(); got != text {
			t.Errorf("%s came back as %s", text, got)
		}
	}
	for text, want := range map[string]string{"1E+3": "1000", "-0": "0", "1E+38": "100000000000000000000000000000000000000", "1.50e-2": "0.0150", "+7": "7", " 2.5 ": "2.5",
		// Digits beyond what is kept are rounded away, as protocol/src/decimal.rs does.
		"0.1234567890123456789012345678905555555555": "0.123456789012345678901234567891",
		"-2.00000000000000000000000000000049":        "-2.000000000000000000000000000000",
		"12345678901234567890123456789012345.123456": "12345678901234567890123456789012345.12",
		"1e-31": "0.000000000000000000000000000000", "5e-31": "0.000000000000000000000000000001", "-5e-31": "-0.000000000000000000000000000001"} {
		if got := back(t, MustDecimal(text)).(Decimal).String(); got != want {
			t.Errorf("%s came back as %s, not %s", text, got, want)
		}
	}
	// A scale past MaxScale, which only NewDecimal can make, is refused
	// before it is sent.
	if got := back(t, NewDecimal(1, MaxScale)).(Decimal).String(); got != "0.000000000000000000000000000001" {
		t.Errorf("came back as %s", got)
	}
	refusedValue(t, NewDecimal(1, MaxScale+1))
	if err := encodeQuery(QueryRow().Select("x", Val(NewDecimal(1, MaxScale+1)))); err == nil || !strings.Contains(err.Error(), "at most 30 digits") {
		t.Error(err)
	}
	started := time.Now()
	for _, bad := range []string{"NaN", "Infinity", "", ".", "1e", "1.2.3", "0E+100000000", "170141183460469231731687303715884105728", "-170141183460469231731687303715884105728", "1E+39", "1234567890123456789012345678901234567890", "1E+10000000", "1E+999999999999999999", "1E+99999999999999999999999"} {
		if d, err := ParseDecimal(bad); err == nil {
			t.Errorf("%s was read as %s", bad, d)
		}
	}
	// A large exponent is refused before its power of ten is worked out.
	if elapsed := time.Since(started); elapsed > time.Second {
		t.Errorf("refusing took %v", elapsed)
	}
	if _, err := DecimalFromBig(big.NewInt(1), MaxScale+1); err == nil {
		t.Error("a scale past 30 was taken")
	}
	// The mantissa the wire cannot carry, -2^127, is refused on reading.
	frame := append([]byte{tagDecimal, 0}, make([]byte, 16)...)
	frame[17] = 0x80
	if _, err := decode(frame, getValue); !isProtocolError(err) {
		t.Errorf("-2^127 was read: %v", err)
	}
	if MustDecimal("5.00").Cmp(MustDecimal("5")) != 0 || MustDecimal("5.01").Cmp(MustDecimal("5")) != 1 {
		t.Error("decimals compare by value")
	}
}

func TestTimestampsAreMicrosecondsInUTC(t *testing.T) {
	tokyo := time.FixedZone("Tokyo", 9*3600)
	moment := time.Date(2026, 3, 5, 19, 20, 30, 123456000, tokyo)
	if stamp, _ := TimestampOf(moment); stamp != 1_772_706_030_123_456 {
		t.Errorf("%v is %d", moment, stamp)
	}
	read := back(t, moment).(time.Time)
	if !read.Equal(moment) || read.Location() != time.UTC || read.Hour() != 10 {
		t.Errorf("%v came back as %v", moment, read)
	}
	// Below a microsecond, a time is taken to the microsecond before.
	if stamp, _ := TimestampOf(time.Unix(0, -1)); stamp != -1 {
		t.Errorf("a nanosecond before 1970 is %d", stamp)
	}
	if stamp, _ := TimestampOf(time.Unix(0, 1999)); stamp != 1 {
		t.Errorf("1999 nanoseconds after 1970 is %d", stamp)
	}
	for _, micros := range []int64{math.MaxInt64, math.MinInt64, 0, -1} {
		got := back(t, Timestamp(micros)).(time.Time)
		if stamp, err := TimestampOf(got); err != nil || int64(stamp) != micros {
			t.Errorf("%d came back as %v (%d, %v)", micros, got, stamp, err)
		}
	}
	refusedValue(t, Timestamp(math.MaxInt64).Time().Add(time.Microsecond))
	refusedValue(t, Timestamp(math.MinInt64).Time().Add(-time.Nanosecond))
}

func TestDatesAreDays(t *testing.T) {
	if d := NewDate(2026, 3, 5); d != 20_517 || d.String() != "2026-03-05" {
		t.Errorf("2026-03-05 is %d, %s", d, d)
	}
	if d := NewDate(1969, 12, 31); d != -1 {
		t.Errorf("1969-12-31 is %d", d)
	}
	// The day where the time is, not in UTC.
	late := time.Date(2026, 3, 5, 23, 0, 0, 0, time.FixedZone("west", -5*3600))
	if d := DateOf(late); d != 20_517 {
		t.Errorf("%v is on day %d", late, d)
	}
	for _, d := range []Date{0, -1, math.MaxInt32, math.MinInt32} {
		if got := back(t, d); got != d {
			t.Errorf("%d came back as %#v", d, got)
		}
	}
	refusedValue(t, Date(math.MaxInt32+1))
	refusedValue(t, Date(math.MinInt32-1))
}

func TestJSONIsWrittenCompactlyAndReadAsItsText(t *testing.T) {
	value := map[string]any{"a": []any{1, 2.5, nil, map[string]any{"b": "<c>"}}, "é": "ü\n\"\\"}
	if got := string(mustEncode(t, normalize(value))[2:]); got != `{"a":[1,2.5,null,{"b":"<c>"}],"é":"ü\n\"\\"}` {
		t.Errorf("written as %s", got)
	}
	if got := back(t, JSON(`[1,"two"]`)); got != JSON(`[1,"two"]`) {
		t.Errorf("came back as %#v", got)
	}
	var decoded []any
	if err := JSON(`[1,"two"]`).Decode(&decoded); err != nil || !reflect.DeepEqual(decoded, []any{1.0, "two"}) {
		t.Errorf("decoded as %#v, %v", decoded, err)
	}
	if j, err := JSONOf(map[string]any{"a": "<b>"}); err != nil || j != `{"a":"<b>"}` {
		t.Errorf("JSONOf gives %s, %v", j, err)
	}
	// The server keeps JSON integers within 64 bits, signed or not, and
	// reads a larger one as a float: one is refused, not changed.
	if got := back(t, normalize(map[string]any{"a": []any{uint64(math.MaxUint64), int64(math.MinInt64)}})); got != JSON(`{"a":[18446744073709551615,-9223372036854775808]}`) {
		t.Errorf("came back as %#v", got)
	}
	huge := new(big.Int).Lsh(big.NewInt(1), 70)
	for _, bad := range []any{
		normalize(map[string]any{"big": huge}),
		normalize(map[string]any{"a": []any{1, map[string]any{"b": new(big.Int).Sub(big.NewInt(math.MinInt64), big.NewInt(1))}}}),
		JSON(`[1180591620717411303424]`),
		JSON(`-9223372036854775809`),
		normalize(map[string]any{"x": math.NaN()}),
		JSON(`{"a":`),
		JSON("\"\xff\""),
		normalize(map[string]any{"\xff": 1}),
		normalize(map[string]any{"a": []string{"\xed\xa0\x80"}}),
	} {
		refusedValue(t, bad)
	}
	if got := back(t, JSON(`{"big":1.180591620717411e+21}`)); got != JSON(`{"big":1.180591620717411e+21}`) {
		t.Errorf("a float came back as %#v", got)
	}
	looped := map[string]any{}
	looped["self"] = looped
	refusedValue(t, normalize(looped))
	if _, err := JSONOf(looped); err == nil {
		t.Error("JSONOf took a map that holds itself")
	}
	// A field encoding/json leaves out is left out of the check for
	// UTF-8 too, also one that leads back to the value itself.
	type node struct {
		Name   string
		Parent *node  `json:"-"`
		Note   string `json:"-"`
	}
	child := &node{Name: "child", Note: "\xff"}
	child.Parent = child
	if j, err := JSONOf(child); err != nil || j != `{"Name":"child"}` {
		t.Errorf("JSONOf gives %s, %v", j, err)
	}
	child.Name = "\xff"
	if _, err := JSONOf(child); err == nil {
		t.Error("JSONOf took text that is not UTF-8")
	}
}

func TestTextMustBeUTF8(t *testing.T) {
	refusedValue(t, "a\xffb")
	refusedValue(t, []any{"ok", "\xed\xa0\x80"})
	if _, err := encodeRequest(queryRequest(QueryTable("t\xff").Planned().Spec()), 0, nil); err == nil {
		t.Error("a table name that is not UTF-8 was written")
	}
}

func TestWhatHasNoKindIsRefused(t *testing.T) {
	for _, bad := range []any{struct{}{}, complex(1, 2), map[int]int{1: 2}, make(chan int), func() {}, time.Second * 0, []any{struct{}{}}} {
		refusedValue(t, normalize(bad))
	}
}

func TestUUIDs(t *testing.T) {
	u := MustUUID("6f9619ff-8b86-d011-b42d-00c04fc964ff")
	if u.String() != "6f9619ff-8b86-d011-b42d-00c04fc964ff" || u[0] != 0x6f || u[15] != 0xff {
		t.Errorf("%s %x", u, u[:])
	}
	if plain, err := ParseUUID("6f9619ff8b86d011b42d00c04fc964ff"); err != nil || plain != u {
		t.Errorf("%s %v", plain, err)
	}
	for _, bad := range []string{"", "6f9619ff-8b86-d011-b42d-00c04fc964f", "6f9619ff+8b86-d011-b42d-00c04fc964ff", "zf9619ff8b86d011b42d00c04fc964ff"} {
		if _, err := ParseUUID(bad); err == nil {
			t.Errorf("%q was read", bad)
		}
	}
	if back(t, u) != u {
		t.Error("a uuid did not come back")
	}
}

func TestReadsAURL(t *testing.T) {
	c, err := ParseURL("database://shop:s3cr%40t@db:6000?pool=3&statement_timeout=1.5&name=shop-1")
	if err != nil || c.Host != "db" || c.Port != 6000 || c.Database != "shop" || c.Password != "s3cr@t" || c.PoolSize != 3 || c.StatementTimeout != 1500*time.Millisecond || c.Name != "shop-1" {
		t.Errorf("%+v %v", c, err)
	}
	if c.ConnectTimeout != 10*time.Second || c.LockWait != 30*time.Second || c.OptimisticRuns != 2 || c.Socket != "" {
		t.Errorf("the defaults: %+v", c)
	}
	// Through the server's Unix domain socket: the host is then only a name.
	local, err := ParseURL("database://shop:pw@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock&optimistic_runs=1")
	if err != nil || local.Socket != "/run/database/database.sock" || local.OptimisticRuns != 1 || local.address() != "/run/database/database.sock" || local.TLS != nil {
		t.Errorf("%+v %v", local, err)
	}
	if never, _ := ParseURL("database://shop:pw@localhost?optimistic_runs=0&tls=off&socket=s"); never.OptimisticRuns != 0 || never.Socket != "s" {
		t.Errorf("%+v", never)
	}
	if c, _ := ParseURL("database://shop:pw@db?tls=on&tls_cert=server.pem"); c.TLS == nil || *c.TLS != (TLS{Cert: "server.pem"}) || c.address() != "db:5454" {
		t.Errorf("%+v", c.TLS)
	}
	if c, _ := ParseURL("database://anything:pw@localhost/blog"); c.Port != DefaultPort || c.Database != "blog" {
		t.Errorf("%+v", c)
	}
	if admin, _ := ParseURL("database://adminpw@localhost"); admin.Database != "" || admin.Password != "adminpw" {
		t.Errorf("%+v", admin)
	}
	c, _ = ParseURL("database://d:a%3Ab%40c@h?connect_timeout=2&lock_wait=0.25")
	if c.Password != "a:b@c" || c.ConnectTimeout != 2*time.Second || c.LockWait != 250*time.Millisecond || c.TLS != nil || c.Role != "" {
		t.Errorf("%+v", c)
	}
	// A time longer than a time.Duration holds is the longest one.
	if c, _ := ParseURL("database://d:p@h?statement_timeout=1e10"); c.StatementTimeout != math.MaxInt64 {
		t.Errorf("%v", c.StatementTimeout)
	}
	if c, _ := ParseURL("database://shop:pw@db?tls=off"); c.TLS != nil {
		t.Errorf("%+v", c.TLS)
	}
	if c, _ := ParseURL("database://shop:pw@db?tls=on"); c.TLS == nil || *c.TLS != (TLS{}) {
		t.Errorf("%+v", c.TLS)
	}
	if c, _ := ParseURL("database://shop:pw@10.0.0.5?tls_ca=%2Fetc%2Fdatabase%2Fca.pem&tls_name=db.example.com"); c.TLS == nil || *c.TLS != (TLS{CA: "/etc/database/ca.pem", Name: "db.example.com"}) {
		t.Errorf("%+v", c.TLS)
	}
	if c, _ := ParseURL("database://shop:pw@db?tls_name=db.example.com&tls=on"); c.TLS == nil || *c.TLS != (TLS{Name: "db.example.com"}) {
		t.Errorf("%+v", c.TLS)
	}
	// A role is a setting, and the password before the host is then the role's.
	if role, _ := ParseURL("database://shop:rolepw@db?role=reader"); role.Database != "shop" || role.Role != "reader" || role.Password != "rolepw" || role.greetingDatabase() != "shop/reader" {
		t.Errorf("%+v", role)
	}
	if role, _ := ParseURL("database://rolepw@db/shop?role=night%20reader"); role.Role != "night reader" {
		t.Errorf("%+v", role)
	}
	for _, bad := range []string{
		"database://a:b@h/d?statement_timeout=-1",
		"database://a:b@h/d?lock_wait=NaN",
		"database://a:b@h/d?connect_timeout=1e400",
		"database://a:b@h/d?connect_timeout=2e19",
		"database://a:b@h/d?connect_timeout=soon",
		"postgres://a:b@h/d",
		"database://nohost",
		"database://a:b@:1/d",
		"database://a:b@h:x/d",
		"database://a:b@h:/d",
		"database://a:b@h:+1/d",
		"database://a:b@h:65536/d",
		"database://a:b@h/d?pool=0",
		"database://a:b@h/d?pool=-1",
		"database://a:b@h/d?what=1",
		"database://a:%zz@h/d",
		"database://a:%4@h/d",
		"database://a:%ff@h/d",
		"database://a:b@h/d?name",
		"database://a:b@h/d?tls=yes",
		"database://a:b@h/d?tls=",
		"database://a:b@h/d?tls=off&tls_ca=ca.pem",
		"database://a:b@h/d?tls_name=db&tls=off",
		"database://a:b@h/d?tls_ca=",
		"database://a:b@h/d?tls_name=",
		"database://a:b@h/d?tls_ca=a&tls_cert=b",
		"database://a:b@h/d?tls_cert=a&tls_cert=b",
		"database://a:b@h/d?tls_ca=a&tls_ca=b",
		"database://a:b@h/d?tls_cert=",
		"database://a:b@h/d?tls=off&tls_cert=server.pem",
		"database://a:b@h/d?socket=",
		"database://a:b@h/d?tls=on&socket=%2Frun%2Fdb.sock",
		"database://a:b@h/d?socket=%2Frun%2Fdb.sock&tls_cert=server.pem",
		"database://a:b@h/d?optimistic_runs=two",
		"database://a:b@h/d?optimistic_runs=-1",
		"database://a:b@h/d?optimistic_runs=+1",
		"database://a:b@h/d?optimistic_runs=",
		"database://a:b@h/d?role=",
		"database://a:b@h/d?role",
		// A role is a role of a database, and this URL names none.
		"database://adminpw@h?role=reader",
	} {
		_, err := ParseURL(bad)
		if code, isDb := CodeOf(err); !isDb || code != CodeInvalidRequest {
			t.Errorf("%s: %v", bad, err)
		}
	}
	if _, err := Lazy("not-a-url"); err == nil {
		t.Error("Lazy took a URL that is not one")
	}
	if _, err := LazyConfig(Config{Host: "h", StatementTimeout: -time.Second}); err == nil {
		t.Error("a negative time was taken")
	}
	// What a URL cannot say, a configuration can: it is refused when the
	// client is made.
	for _, bad := range []Config{
		{Host: "h", OptimisticRuns: -1},
		{Host: "h", Socket: "/run/db.sock", TLS: &TLS{}},
		{Host: "h", TLS: &TLS{CA: "ca.pem", Cert: "server.pem"}},
	} {
		_, err := LazyConfig(bad)
		if code, isDb := CodeOf(err); !isDb || code != CodeInvalidRequest {
			t.Errorf("%+v: %v", bad, err)
		}
	}
}

func TestTimesAsARequestCarriesThem(t *testing.T) {
	for d, want := range map[time.Duration]uint64{0: 0, time.Nanosecond: 1, 1500 * time.Microsecond: 1, time.Minute: 60_000} {
		if got := millis(d); got != want {
			t.Errorf("%v is %d ms, not %d", d, got, want)
		}
	}
	if got := sum(math.MaxInt64-1, 2*time.Second); got != math.MaxInt64 {
		t.Errorf("%v", got)
	}
}

func TestRowsAndTheirColumns(t *testing.T) {
	total := uint64(10)
	rows := newRows(&rowSet{columns: []string{"id", "name"}, rows: [][]any{{int64(1), "ann"}, {int64(2), "bob"}}, affected: 2, total: &total})
	if rows.Len() != 2 || rows.Affected != 2 || *rows.Total != 10 || !reflect.DeepEqual(rows.Columns, []string{"id", "name"}) {
		t.Errorf("%+v", rows)
	}
	first, found := rows.First()
	if !found || first.Get("id") != int64(1) || first.At(1) != "ann" || first.Len() != 2 {
		t.Errorf("%+v", first)
	}
	if v, found := first.Lookup("nothing"); found || v != nil || first.Get("nothing") != nil {
		t.Error("a column the result does not have was found")
	}
	if !reflect.DeepEqual(first.Map(), map[string]any{"id": int64(1), "name": "ann"}) || !reflect.DeepEqual(first.Values(), []any{int64(1), "ann"}) {
		t.Errorf("%v", first.Map())
	}
	if !reflect.DeepEqual(rows.ColumnAt(0), []any{int64(1), int64(2)}) || !reflect.DeepEqual(rows.Column("name"), []any{"ann", "bob"}) {
		t.Errorf("%v %v", rows.ColumnAt(0), rows.Column("name"))
	}
	if !reflect.DeepEqual(rows.Maps()[1], map[string]any{"id": int64(2), "name": "bob"}) || rows.At(1).Get("name") != "bob" || len(rows.All()) != 2 {
		t.Errorf("%v", rows.Maps())
	}
	if _, err := rows.One(); !hasCode(err, CodeInvalidRequest) {
		t.Errorf("one of two: %v", err)
	}
	empty := newRows(&rowSet{})
	if _, found := empty.First(); found {
		t.Error("an empty result has a first row")
	}
	if _, err := empty.One(); !hasCode(err, CodeNotFound) {
		t.Errorf("one of none: %v", err)
	}
}

func hasCode(err error, code ErrorCode) bool {
	got, isDb := CodeOf(err)
	return isDb && got == code
}

func TestAnErrorCodeThisVersionDoesNotKnowIsInternal(t *testing.T) {
	for wire, want := range map[uint8]ErrorCode{200: CodeInternal, 0: CodeInternal, 27: CodeInternal, 26: CodeSeveralShards, 25: CodeWrongShard, 24: CodeUnmet, 23: CodeNotPrepared, 22: CodeConflict, 1: CodeUniqueViolation} {
		if got := errorCodeOf(wire); got != want {
			t.Errorf("%d is %v, not %v", wire, got, want)
		}
	}
	e := &DbError{Code: CodeUniqueViolation, Message: "duplicate key", Constraint: "users_name_key", Table: "users"}
	if e.Error() != "duplicate key (users_name_key)" || !e.Violates("users_name_key") || e.Violates("other") || !e.IsUniqueViolation() {
		t.Errorf("%v", e)
	}
	wrapped := errors.Join(errors.New("while saving"), e)
	if code, isDb := CodeOf(wrapped); !isDb || code != CodeUniqueViolation {
		t.Errorf("%v %v", code, isDb)
	}
	if !strings.Contains(CodeConflict.String(), "Conflict") {
		t.Error(CodeConflict.String())
	}
}

// R-O12: where Go verified more than one chain and the Rust client takes
// none of them, the refusal says why it does not take the first.
func TestWhyNoChainIsTakenIsSaidOfTheFirst(t *testing.T) {
	authority := &x509.Certificate{}
	first := []*x509.Certificate{{IsCA: true}, authority}
	second := []*x509.Certificate{{Extensions: []pkix.Extension{{Id: asn1.ObjectIdentifier{2, 5, 29, 32}, Critical: true}}}, authority}
	for _, chains := range [][][]*x509.Certificate{{first, second}, {second, first}} {
		why := forServers(chains)
		if want := notTaken(chains[0]); why == nil || want == nil || why.Error() != want.Error() {
			t.Errorf("%v, not %v", why, want)
		}
	}
	if why := forServers(nil); why == nil || why.Error() != "the server's certificate leads to no authority" {
		t.Error(why)
	}
}

// R-O12: a key webpki distrusts (one of eMudhra's G3 authorities') is
// refused wherever it stands in a chain Go verified: the server's
// certificate, one above it, or the authority given. No one holds such
// a key, so each certificate here is the same one with that key written
// in place of its own, and not signed again (the chain check does not
// look at signatures; Go's verification did that).
func TestADistrustedKeyIsRefusedWhereverItStands(t *testing.T) {
	distrustedKey, err := hex.DecodeString("3076301006072a8648ce3d020106052b810400220362000473897aa0eb3cfdca8b12402ffaf0abc4e1212baf8dee778ac9ee2d6db83fac280c5e05638ae7a2acd71c322a8e361cdeb9f69c4302b9dd8d73d1cc6caab2cc0aee4e216ce979dd518a4af4b626e5684cdd658037ed0c854e4cc12f4cf8646d0d")
	if err != nil {
		t.Fatal(err)
	}
	if sum := sha256.Sum256(distrustedKey); hex.EncodeToString(sum[:]) != "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b" {
		t.Fatalf("the key copied is not the one listed: %x", sum)
	}
	issue := func(name string, authority bool, issuer *x509.Certificate, issuerKey *ecdsa.PrivateKey) (*x509.Certificate, *ecdsa.PrivateKey) {
		key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		if err != nil {
			t.Fatal(err)
		}
		template := &x509.Certificate{
			SerialNumber:          big.NewInt(1),
			Subject:               pkix.Name{CommonName: name},
			NotBefore:             time.Now().Add(-time.Hour),
			NotAfter:              time.Now().Add(time.Hour),
			BasicConstraintsValid: true,
			IsCA:                  authority,
			KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageCertSign,
			DNSNames:              []string{"localhost"},
		}
		if issuer == nil {
			issuer, issuerKey = template, key
		}
		der, err := x509.CreateCertificate(rand.Reader, template, issuer, &key.PublicKey, issuerKey)
		if err != nil {
			t.Fatal(err)
		}
		certificate, err := x509.ParseCertificate(der)
		if err != nil {
			t.Fatal(err)
		}
		return certificate, key
	}
	// distrust is certificate with the distrusted key in place of its own.
	distrust := func(certificate *x509.Certificate) *x509.Certificate {
		sequence := func(parts ...[]byte) []byte {
			der, err := asn1.Marshal(asn1.RawValue{Tag: asn1.TagSequence, IsCompound: true, Bytes: bytes.Join(parts, nil)})
			if err != nil {
				t.Fatal(err)
			}
			return der
		}
		var signed struct{ Certificate, Algorithm, Signature asn1.RawValue }
		if _, err := asn1.Unmarshal(certificate.Raw, &signed); err != nil {
			t.Fatal(err)
		}
		var parts [][]byte
		for rest := signed.Certificate.Bytes; len(rest) > 0; {
			var part asn1.RawValue
			if rest, err = asn1.Unmarshal(rest, &part); err != nil {
				t.Fatal(err)
			}
			parts = append(parts, part.FullBytes)
		}
		// version, serialNumber, signature, issuer, validity, subject,
		// subjectPublicKeyInfo.
		parts[6] = distrustedKey
		changed, err := x509.ParseCertificate(sequence(sequence(parts...), signed.Algorithm.FullBytes, signed.Signature.FullBytes))
		if err != nil {
			t.Fatal(err)
		}
		return changed
	}
	root, rootKey := issue("root", true, nil, nil)
	intermediate, intermediateKey := issue("intermediate", true, root, rootKey)
	leaf, _ := issue("localhost", false, intermediate, intermediateKey)
	if err := notTaken([]*x509.Certificate{leaf, intermediate, root}); err != nil {
		t.Fatal(err)
	}
	for name, chain := range map[string][]*x509.Certificate{
		"the server's":    {distrust(leaf), intermediate, root},
		"an intermediate": {leaf, distrust(intermediate), root},
		"the authority":   {leaf, intermediate, distrust(root)},
	} {
		if err := notTaken(chain); err == nil || !strings.Contains(err.Error(), "distrusted") {
			t.Errorf("%s: %v", name, err)
		}
	}
}
