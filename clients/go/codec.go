package database

import (
	"encoding/binary"
	"encoding/json"
	"fmt"
	"math"
	"math/big"
	"reflect"
	"time"
	"unicode/utf8"

	"github.com/hoiekim/database/clients/go/ast"
)

// How values, expressions, queries and definitions are written as bytes.
//
// This is docs/PROTOCOL.md in code, and the counterpart of the server's
// protocol/src/codec.rs: integers are little-endian or varints, strings
// and lists carry their length first, and every choice between kinds is
// one tag byte. protocol/fixtures/vectors.json holds messages and the
// bytes they must come out as; vectors_test.go checks this file against it.

// ----------------------------------------------------------------- writer

// encodeError is a request this client refuses to write. It is raised
// with panic inside the writer and returned by encodeRequest, which is
// the only way in.
type encodeError struct{ err error }

type writer struct {
	buf   []byte
	depth int
	// omit is the prepared statements written as their number alone:
	// those the connection keeps.
	omit map[uint64]bool
}

func (w *writer) fail(format string, args ...any) {
	panic(encodeError{fmt.Errorf(format, args...)})
}

// enter counts one more level of nesting, as the server's reader does,
// so that what the server would refuse is refused before it is sent,
// and a list that holds itself ends in an error, not a crash.
func (w *writer) enter() {
	w.depth++
	if w.depth > MaxDepth {
		w.fail("the request nests deeper than %d levels", MaxDepth)
	}
}

func (w *writer) leave() { w.depth-- }

func (w *writer) u8(v uint8) { w.buf = append(w.buf, v) }

func (w *writer) flag(v bool) {
	if v {
		w.buf = append(w.buf, 1)
	} else {
		w.buf = append(w.buf, 0)
	}
}

func (w *writer) u16(v uint16)    { w.buf = binary.LittleEndian.AppendUint16(w.buf, v) }
func (w *writer) u32(v uint32)    { w.buf = binary.LittleEndian.AppendUint32(w.buf, v) }
func (w *writer) f64(v float64)   { w.buf = binary.LittleEndian.AppendUint64(w.buf, math.Float64bits(v)) }
func (w *writer) varint(v uint64) { w.buf = binary.AppendUvarint(w.buf, v) }

// zigzag is a signed integer, small in either direction staying short.
func (w *writer) zigzag(v int64) { w.varint(uint64(v<<1) ^ uint64(v>>63)) }

func (w *writer) count(n int) { w.varint(uint64(n)) }

func (w *writer) blob(v []byte) {
	w.count(len(v))
	w.buf = append(w.buf, v...)
}

func (w *writer) text(v string) {
	if !utf8.ValidString(v) {
		w.fail("%q is not UTF-8, which the database's text must be", v)
	}
	w.count(len(v))
	w.buf = append(w.buf, v...)
}

func (w *writer) optText(v *string) {
	if v == nil {
		w.u8(0)
		return
	}
	w.u8(1)
	w.text(*v)
}

func (w *writer) texts(v []string) {
	w.count(len(v))
	for _, s := range v {
		w.text(s)
	}
}

func putList[T any](w *writer, items []T, put func(*writer, T)) {
	w.count(len(items))
	for _, item := range items {
		put(w, item)
	}
}

// ----------------------------------------------------------------- reader

// protocolError is what the server sent that this client cannot read.
func protocolError(what string) *DbError {
	return &DbError{Code: CodeConnection, Message: "malformed message: " + what}
}

// decodeError is raised with panic inside the reader and returned by
// the decode functions, which recover it.
type decodeError struct{ err *DbError }

type reader struct {
	buf   []byte
	pos   int
	depth int
}

func (r *reader) fail(what string) { panic(decodeError{protocolError(what)}) }

func (r *reader) remaining() int { return len(r.buf) - r.pos }

func (r *reader) take(n int) []byte {
	if n < 0 || r.remaining() < n {
		r.fail("ends early")
	}
	out := r.buf[r.pos : r.pos+n]
	r.pos += n
	return out
}

func (r *reader) u8() uint8 { return r.take(1)[0] }

func (r *reader) flag() bool {
	switch r.u8() {
	case 0:
		return false
	case 1:
		return true
	}
	r.fail("flag is neither 0 nor 1")
	return false
}

func (r *reader) u16() uint16  { return binary.LittleEndian.Uint16(r.take(2)) }
func (r *reader) u32() uint32  { return binary.LittleEndian.Uint32(r.take(4)) }
func (r *reader) u64() uint64  { return binary.LittleEndian.Uint64(r.take(8)) }
func (r *reader) f64() float64 { return math.Float64frombits(r.u64()) }

func (r *reader) varint() uint64 {
	var v uint64
	for shift := 0; ; shift += 7 {
		if shift > 63 {
			r.fail("number too long")
		}
		b := r.u8()
		if shift == 63 && b > 1 {
			r.fail("number too large")
		}
		v |= uint64(b&0x7F) << shift
		if b&0x80 == 0 {
			return v
		}
	}
}

func (r *reader) zigzag() int64 {
	v := r.varint()
	return int64(v>>1) ^ -int64(v&1)
}

// count is a count of items that each take at least one byte, so a
// count larger than what is left is a lie.
func (r *reader) count() int {
	n := r.varint()
	if n > uint64(r.remaining()) {
		r.fail("count exceeds the message")
	}
	return int(n)
}

func (r *reader) blob() []byte { return append([]byte{}, r.take(r.count())...) }

func (r *reader) text() string {
	b := r.take(r.count())
	if !utf8.Valid(b) {
		r.fail("text is not UTF-8")
	}
	return string(b)
}

func (r *reader) optText() *string {
	if !r.flag() {
		return nil
	}
	s := r.text()
	return &s
}

func (r *reader) texts() []string { return getList(r, (*reader).text) }

func (r *reader) enter() {
	r.depth++
	if r.depth > MaxDepth {
		r.fail("nested too deeply")
	}
}

func (r *reader) leave() { r.depth-- }

func (r *reader) finish() {
	if r.remaining() != 0 {
		r.fail("bytes left over")
	}
}

// getList reads a counted list. A list of none is nil, as the builders
// leave an empty list.
func getList[T any](r *reader, get func(*reader) T) []T {
	n := r.count()
	if n == 0 {
		return nil
	}
	out := make([]T, 0, min(n, 64))
	for range n {
		out = append(out, get(r))
	}
	return out
}

// decode runs a reader over a whole message, turning what it raises
// into an error.
func decode[T any](buf []byte, get func(*reader) T) (out T, err error) {
	defer func() {
		if p := recover(); p != nil {
			e, ok := p.(decodeError)
			if !ok {
				panic(p)
			}
			err = e.err
		}
	}()
	r := &reader{buf: buf}
	out = get(r)
	r.finish()
	return out, nil
}

// ----------------------------------------------------------------- values

const (
	tagNull uint8 = iota
	tagFalse
	tagTrue
	tagInt
	tagFloat
	tagDecimal
	tagText
	tagBytes
	tagUUID
	tagTimestamp
	tagDate
	tagJSON
	tagList
)

func putDate(w *writer, days int64) {
	if days < math.MinInt32 || days > math.MaxInt32 {
		w.fail("day %d is beyond what a date can hold", days)
	}
	w.u8(tagDate)
	w.zigzag(days)
}

func putValue(w *writer, v any) {
	switch x := v.(type) {
	case nil:
		w.u8(tagNull)
	case bool:
		if x {
			w.u8(tagTrue)
		} else {
			w.u8(tagFalse)
		}
	case int64:
		w.u8(tagInt)
		w.zigzag(x)
	case float64:
		w.u8(tagFloat)
		w.f64(x)
	case Decimal:
		if x.scale > MaxScale {
			w.fail("a decimal keeps at most %d digits after the point; this one has %d", MaxScale, x.scale)
		}
		w.u8(tagDecimal)
		w.u8(x.scale)
		w.buf = binary.LittleEndian.AppendUint64(w.buf, x.lo)
		w.buf = binary.LittleEndian.AppendUint64(w.buf, uint64(x.hi))
	case string:
		w.u8(tagText)
		w.text(x)
	case []byte:
		w.u8(tagBytes)
		w.blob(x)
	case UUID:
		w.u8(tagUUID)
		w.buf = append(w.buf, x[:]...)
	case Timestamp:
		w.u8(tagTimestamp)
		w.zigzag(int64(x))
	case time.Time:
		stamp, err := TimestampOf(x)
		if err != nil {
			w.fail("%v", err)
		}
		w.u8(tagTimestamp)
		w.zigzag(int64(stamp))
	case Date:
		putDate(w, int64(x))
	case JSON:
		if err := checkJSON(string(x)); err != nil {
			w.fail("%v", err)
		}
		w.u8(tagJSON)
		w.text(string(x))
	case []any:
		w.enter()
		w.u8(tagList)
		w.count(len(x))
		for _, item := range x {
			putValue(w, item)
		}
		w.leave()
	case *big.Int:
		// As normalize has it: a nil one is NULL, and one that fits is
		// an integer.
		switch {
		case x == nil:
			w.u8(tagNull)
		case x.IsInt64():
			w.u8(tagInt)
			w.zigzag(x.Int64())
		default:
			w.fail("%s does not fit the 64-bit integers the database keeps", x)
		}
	case invalid:
		w.fail("%v", x.why)
	case Query, Insert, Update, Delete:
		w.fail("a %T is not a value: wrap a query in Scalar, Exists or ListOf", v)
	case Expr, ast.Node, Order, KeyRange:
		w.fail("a %T is not a value: a list of expressions is List(...)", v)
	default:
		// What normalize knows comes back as another type; what it does
		// not comes back as it was.
		n := normalize(v)
		if reflect.TypeOf(n) == reflect.TypeOf(v) {
			w.fail("the database has no value for a %T: %v", v, v)
		}
		putValue(w, n)
	}
}

// getValue reads a value: a timestamp as a time.Time in UTC, which holds
// every timestamp the wire can carry, and JSON as the text the server sent.
func getValue(r *reader) any {
	switch r.u8() {
	case tagNull:
		return nil
	case tagFalse:
		return false
	case tagTrue:
		return true
	case tagInt:
		return r.zigzag()
	case tagFloat:
		return r.f64()
	case tagDecimal:
		scale := r.u8()
		lo := r.u64()
		hi := int64(r.u64())
		if scale > MaxScale || (hi == math.MinInt64 && lo == 0) {
			r.fail("decimal out of range")
		}
		return Decimal{hi: hi, lo: lo, scale: scale}
	case tagText:
		return r.text()
	case tagBytes:
		return r.blob()
	case tagUUID:
		var u UUID
		copy(u[:], r.take(16))
		return u
	case tagTimestamp:
		return Timestamp(r.zigzag()).Time()
	case tagDate:
		days := r.zigzag()
		if days < math.MinInt32 || days > math.MaxInt32 {
			r.fail("date out of range")
		}
		return Date(days)
	case tagJSON:
		text := r.text()
		if !json.Valid([]byte(text)) {
			r.fail("invalid JSON")
		}
		return JSON(text)
	case tagList:
		r.enter()
		n := r.count()
		items := make([]any, 0, min(n, 64))
		for range n {
			items = append(items, getValue(r))
		}
		r.leave()
		return items
	}
	r.fail("unknown value tag")
	return nil
}

func putType(w *writer, t ast.Type) {
	switch {
	case t.Tag >= ast.TagBool && t.Tag <= ast.TagJSON:
		w.u8(t.Tag)
	case t.Tag == ast.TagList:
		if t.Of == nil {
			w.fail("a list type must say the type of its items")
		}
		w.enter()
		w.u8(t.Tag)
		putType(w, *t.Of)
		w.leave()
	case t.Tag == ast.TagDecimalScaled:
		if t.Scale > t.Precision || t.Scale > MaxScale {
			w.fail("decimal(%d, %d): the scale must be at most the precision and at most %d", t.Precision, t.Scale, MaxScale)
		}
		w.u8(t.Tag)
		w.u8(t.Precision)
		w.u8(t.Scale)
	default:
		w.fail("no type has the tag %d", t.Tag)
	}
}

func getType(r *reader) ast.Type {
	tag := r.u8()
	switch {
	case tag >= ast.TagBool && tag <= ast.TagJSON:
		return ast.Type{Tag: tag}
	case tag == ast.TagList:
		r.enter()
		of := getType(r)
		r.leave()
		return ast.ListType(of)
	case tag == ast.TagDecimalScaled:
		precision, scale := r.u8(), r.u8()
		if scale > precision || scale > MaxScale {
			r.fail("decimal precision and scale do not fit")
		}
		return ast.DecimalType(precision, scale)
	}
	r.fail("unknown type tag")
	return ast.Type{}
}

// ------------------------------------------------------------ expressions

func putExprs(w *writer, exprs []ast.Node) { putList(w, exprs, putExpr) }

func getExprs(r *reader) []ast.Node { return getList(r, getExpr) }

func putOptExpr(w *writer, e ast.Node) {
	if e == nil {
		w.u8(0)
		return
	}
	w.u8(1)
	putExpr(w, e)
}

func getOptExpr(r *reader) ast.Node {
	if !r.flag() {
		return nil
	}
	return getExpr(r)
}

func putExpr(w *writer, e ast.Node) {
	w.enter()
	switch x := e.(type) {
	case ast.Lit:
		w.u8(1)
		putValue(w, x.Value)
	case ast.Column:
		w.u8(2)
		w.optText(x.Table)
		w.text(x.Name)
	case ast.Excluded:
		w.u8(3)
		w.text(x.Name)
	case ast.Old:
		w.u8(4)
		w.text(x.Name)
	case ast.Depth:
		w.u8(5)
	case ast.Rank:
		w.u8(6)
	case ast.Not:
		w.u8(7)
		putExpr(w, x.Expr)
	case ast.And:
		w.u8(8)
		putExprs(w, x.Parts)
	case ast.Or:
		w.u8(9)
		putExprs(w, x.Parts)
	case ast.Cmp:
		if x.Op > ast.CmpIsNotDistinctFrom {
			w.fail("no comparison has the number %d", x.Op)
		}
		w.u8(10)
		w.u8(uint8(x.Op))
		putExpr(w, x.Left)
		putExpr(w, x.Right)
	case ast.IsNull:
		w.u8(11)
		w.flag(x.Negated)
		putExpr(w, x.Expr)
	case ast.In:
		w.u8(12)
		w.flag(x.Negated)
		putExpr(w, x.Expr)
		putExpr(w, x.List)
	case ast.Like:
		w.u8(13)
		w.flag(x.CaseInsensitive)
		w.flag(x.Negated)
		putExpr(w, x.Expr)
		putExpr(w, x.Pattern)
	case ast.Arith:
		if x.Op > ast.ArithMod {
			w.fail("no operator has the number %d", x.Op)
		}
		w.u8(14)
		w.u8(uint8(x.Op))
		putExpr(w, x.Left)
		putExpr(w, x.Right)
	case ast.Neg:
		w.u8(15)
		putExpr(w, x.Expr)
	case ast.Call:
		w.u8(16)
		w.u16(uint16(x.Func))
		putExprs(w, x.Args)
	case ast.Case:
		w.u8(17)
		w.count(len(x.Branches))
		for _, b := range x.Branches {
			putExpr(w, b.When)
			putExpr(w, b.Then)
		}
		putOptExpr(w, x.Otherwise)
	case ast.Cast:
		w.u8(18)
		w.flag(x.Lenient)
		putType(w, x.To)
		putExpr(w, x.Expr)
	case ast.ListOf:
		w.u8(19)
		putExprs(w, x.Items)
	case ast.Agg:
		if x.Func > ast.AggBoolAnd {
			w.fail("no aggregate has the number %d", x.Func)
		}
		w.u8(20)
		w.u8(uint8(x.Func))
		w.flag(x.Distinct)
		putOptExpr(w, x.Arg)
		putOptExpr(w, x.Filter)
	case ast.Subquery:
		if x.Kind > ast.SubqueryList {
			w.fail("no subquery kind has the number %d", x.Kind)
		}
		w.u8(21)
		w.u8(uint8(x.Kind))
		putQuery(w, x.Query)
	case ast.Param:
		w.u8(22)
		w.varint(uint64(x.N))
	case nil:
		w.fail("an expression is missing")
	default:
		w.fail("not an expression: %T", e)
	}
	w.leave()
}

// enum reads a number that must be below count, the size of its table.
func enum[T ~uint8](r *reader, count T, what string) T {
	v := T(r.u8())
	if v >= count {
		r.fail("unknown " + what)
	}
	return v
}

func getExpr(r *reader) ast.Node {
	r.enter()
	var e ast.Node
	switch r.u8() {
	case 1:
		e = ast.Lit{Value: getValue(r)}
	case 2:
		table := r.optText()
		e = ast.Column{Table: table, Name: r.text()}
	case 3:
		e = ast.Excluded{Name: r.text()}
	case 4:
		e = ast.Old{Name: r.text()}
	case 5:
		e = ast.Depth{}
	case 6:
		e = ast.Rank{}
	case 7:
		e = ast.Not{Expr: getExpr(r)}
	case 8:
		e = ast.And{Parts: getExprs(r)}
	case 9:
		e = ast.Or{Parts: getExprs(r)}
	case 10:
		op := enum(r, ast.CmpIsNotDistinctFrom+1, "comparison")
		left := getExpr(r)
		e = ast.Cmp{Op: op, Left: left, Right: getExpr(r)}
	case 11:
		negated := r.flag()
		e = ast.IsNull{Expr: getExpr(r), Negated: negated}
	case 12:
		negated := r.flag()
		expr := getExpr(r)
		e = ast.In{Expr: expr, List: getExpr(r), Negated: negated}
	case 13:
		ci, negated := r.flag(), r.flag()
		expr := getExpr(r)
		e = ast.Like{Expr: expr, Pattern: getExpr(r), CaseInsensitive: ci, Negated: negated}
	case 14:
		op := enum(r, ast.ArithMod+1, "operator")
		left := getExpr(r)
		e = ast.Arith{Op: op, Left: left, Right: getExpr(r)}
	case 15:
		e = ast.Neg{Expr: getExpr(r)}
	case 16:
		f := ast.Func(r.u16())
		if !f.Known() {
			r.fail("unknown function")
		}
		e = ast.Call{Func: f, Args: getExprs(r)}
	case 17:
		n := r.count()
		var branches []ast.Branch
		for range n {
			when := getExpr(r)
			branches = append(branches, ast.Branch{When: when, Then: getExpr(r)})
		}
		e = ast.Case{Branches: branches, Otherwise: getOptExpr(r)}
	case 18:
		lenient := r.flag()
		to := getType(r)
		e = ast.Cast{Expr: getExpr(r), To: to, Lenient: lenient}
	case 19:
		e = ast.ListOf{Items: getExprs(r)}
	case 20:
		f := enum(r, ast.AggBoolAnd+1, "aggregate")
		distinct := r.flag()
		arg := getOptExpr(r)
		e = ast.Agg{Func: f, Arg: arg, Filter: getOptExpr(r), Distinct: distinct}
	case 21:
		kind := enum(r, ast.SubqueryList+1, "subquery kind")
		e = ast.Subquery{Query: getQuery(r), Kind: kind}
	case 22:
		n := r.varint()
		if n > math.MaxUint32 {
			r.fail("parameter number too large")
		}
		e = ast.Param{N: uint32(n)}
	default:
		r.fail("unknown expression tag")
	}
	r.leave()
	return e
}

// ---------------------------------------------------------------- queries

func putSelect(w *writer, s ast.Select) {
	w.text(s.Name)
	putExpr(w, s.Expr)
}

func getSelect(r *reader) ast.Select {
	name := r.text()
	return ast.Select{Name: name, Expr: getExpr(r)}
}

func putSelects(w *writer, items []ast.Select) { putList(w, items, putSelect) }

func getSelects(r *reader) []ast.Select { return getList(r, getSelect) }

func putBound(w *writer, b ast.BoundSpec) {
	switch b.Kind {
	case ast.Unbounded:
		w.u8(0)
	case ast.Included, ast.ExcludedBound:
		w.u8(uint8(b.Kind))
		putExprs(w, b.Values)
	default:
		w.fail("no bound has the tag %d", b.Kind)
	}
}

func getBound(r *reader) ast.BoundSpec {
	switch kind := ast.BoundKind(r.u8()); kind {
	case ast.Unbounded:
		return ast.BoundSpec{Kind: kind}
	case ast.Included, ast.ExcludedBound:
		return ast.BoundSpec{Kind: kind, Values: getExprs(r)}
	}
	r.fail("unknown bound")
	return ast.BoundSpec{}
}

func putRange(w *writer, k ast.KeyRangeSpec) {
	putBound(w, k.Lower)
	putBound(w, k.Upper)
	w.flag(k.Nulls)
}

func getRange(r *reader) ast.KeyRangeSpec {
	lower := getBound(r)
	upper := getBound(r)
	return ast.KeyRangeSpec{Lower: lower, Upper: upper, Nulls: r.flag()}
}

func putAccess(w *writer, a ast.Access) {
	switch x := a.(type) {
	case nil:
		putAccess(w, ast.EveryRow())
	case ast.Primary:
		w.u8(1)
		w.flag(x.Reverse)
		putList(w, x.Ranges, putRange)
	case ast.Index:
		w.u8(2)
		w.text(x.Index)
		w.flag(x.Reverse)
		putList(w, x.Ranges, putRange)
	case ast.Walk:
		if x.Direction > ast.DirectionDown {
			w.fail("no direction has the number %d", x.Direction)
		}
		w.u8(3)
		putList(w, x.Start, putExprs)
		w.text(x.Parent)
		w.u8(uint8(x.Direction))
		w.optText(x.Index)
		putOptExpr(w, x.Prune)
		putOptExpr(w, x.Stop)
		w.u32(x.MaxDepth)
	case ast.Search:
		w.u8(4)
		w.text(x.Index)
		putExprs(w, x.Prefix)
		putExpr(w, x.Query)
		w.flag(x.MatchPrefix)
	case ast.Whole:
		w.u8(5)
	default:
		w.fail("not a way into a table: %T", a)
	}
}

func getAccess(r *reader) ast.Access {
	switch r.u8() {
	case 1:
		reverse := r.flag()
		return ast.Primary{Ranges: getList(r, getRange), Reverse: reverse}
	case 2:
		index := r.text()
		reverse := r.flag()
		return ast.Index{Index: index, Ranges: getList(r, getRange), Reverse: reverse}
	case 3:
		var a ast.Walk
		a.Start = getList(r, getExprs)
		a.Parent = r.text()
		a.Direction = enum(r, ast.DirectionDown+1, "direction")
		a.Index = r.optText()
		a.Prune = getOptExpr(r)
		a.Stop = getOptExpr(r)
		a.MaxDepth = r.u32()
		return a
	case 4:
		var a ast.Search
		a.Index = r.text()
		a.Prefix = getExprs(r)
		a.Query = getExpr(r)
		a.MatchPrefix = r.flag()
		return a
	case 5:
		return ast.Whole{}
	}
	r.fail("unknown access")
	return nil
}

func putJoin(w *writer, j ast.JoinSpec) {
	if j.Kind > ast.JoinLeft {
		w.fail("no join kind has the number %d", j.Kind)
	}
	w.u8(uint8(j.Kind))
	putQuery(w, j.Query)
}

func getJoin(r *reader) ast.JoinSpec {
	kind := enum(r, ast.JoinLeft+1, "join kind")
	return ast.JoinSpec{Kind: kind, Query: getQuery(r)}
}

func putOrder(w *writer, o ast.OrderSpec) {
	putExpr(w, o.Expr)
	w.flag(o.Desc)
	switch {
	case o.NullsLast == nil:
		w.u8(0)
	case *o.NullsLast:
		w.u8(2)
	default:
		w.u8(1)
	}
}

func getOrder(r *reader) ast.OrderSpec {
	o := ast.OrderSpec{Expr: getExpr(r), Desc: r.flag()}
	switch r.u8() {
	case 0:
	case 1:
		last := false
		o.NullsLast = &last
	case 2:
		last := true
		o.NullsLast = &last
	default:
		r.fail("unknown null order")
	}
	return o
}

func putQuery(w *writer, q ast.QuerySpec) {
	w.enter()
	w.text(q.Table)
	w.optText(q.Alias)
	putAccess(w, q.Access)
	putList(w, q.Joins, putJoin)
	if q.Unnest == nil {
		w.u8(0)
	} else {
		w.u8(1)
		putSelect(w, *q.Unnest)
	}
	putOptExpr(w, q.Filter)
	putExprs(w, q.GroupBy)
	putOptExpr(w, q.Having)
	putList(w, q.OrderBy, putOrder)
	w.varint(q.Offset)
	if q.Limit == nil {
		w.u8(0)
	} else {
		w.u8(1)
		w.varint(*q.Limit)
	}
	putSelects(w, q.Select)
	w.flag(q.Distinct)
	w.flag(q.WithTotal)
	w.leave()
}

func getQuery(r *reader) ast.QuerySpec {
	r.enter()
	var q ast.QuerySpec
	q.Table = r.text()
	q.Alias = r.optText()
	q.Access = getAccess(r)
	q.Joins = getList(r, getJoin)
	if r.flag() {
		s := getSelect(r)
		q.Unnest = &s
	}
	q.Filter = getOptExpr(r)
	q.GroupBy = getExprs(r)
	q.Having = getOptExpr(r)
	q.OrderBy = getList(r, getOrder)
	q.Offset = r.varint()
	if r.flag() {
		limit := r.varint()
		q.Limit = &limit
	}
	q.Select = getSelects(r)
	q.Distinct = r.flag()
	q.WithTotal = r.flag()
	r.leave()
	return q
}

func putAssign(w *writer, a ast.Assign) {
	w.text(a.Column)
	putExpr(w, a.Value)
}

func getAssign(r *reader) ast.Assign {
	column := r.text()
	return ast.Assign{Column: column, Value: getExpr(r)}
}

func putInsert(w *writer, i ast.InsertSpec) {
	w.text(i.Table)
	w.texts(i.Columns)
	if i.Query == nil {
		w.u8(0)
		putList(w, i.Rows, putExprs)
	} else {
		w.u8(1)
		putQuery(w, *i.Query)
	}
	c := i.OnConflict
	switch c.Kind {
	case ast.ConflictFail:
		w.u8(0)
	case ast.ConflictDoNothing:
		w.u8(1)
		w.optText(c.Target)
	case ast.ConflictDoUpdate:
		if c.Target == nil {
			w.fail("an upsert must name the unique index it updates on")
		}
		w.u8(2)
		w.text(*c.Target)
		putList(w, c.Set, putAssign)
		putOptExpr(w, c.Filter)
	default:
		w.fail("no conflict action has the tag %d", c.Kind)
	}
	putSelects(w, i.Returning)
}

func getInsert(r *reader) ast.InsertSpec {
	var i ast.InsertSpec
	i.Table = r.text()
	i.Columns = r.texts()
	switch r.u8() {
	case 0:
		i.Rows = getList(r, getExprs)
	case 1:
		q := getQuery(r)
		i.Query = &q
	default:
		r.fail("unknown insert source")
	}
	switch r.u8() {
	case 0:
	case 1:
		i.OnConflict = ast.OnConflictSpec{Kind: ast.ConflictDoNothing, Target: r.optText()}
	case 2:
		target := r.text()
		set := getList(r, getAssign)
		i.OnConflict = ast.OnConflictSpec{Kind: ast.ConflictDoUpdate, Target: &target, Set: set, Filter: getOptExpr(r)}
	default:
		r.fail("unknown conflict action")
	}
	i.Returning = getSelects(r)
	return i
}

func putUpdate(w *writer, u ast.UpdateSpec) {
	putQuery(w, u.Rows)
	putList(w, u.Set, putAssign)
	putSelects(w, u.Returning)
}

func getUpdate(r *reader) ast.UpdateSpec {
	rows := getQuery(r)
	set := getList(r, getAssign)
	return ast.UpdateSpec{Rows: rows, Set: set, Returning: getSelects(r)}
}

func putDelete(w *writer, d ast.DeleteSpec) {
	putQuery(w, d.Rows)
	putSelects(w, d.Returning)
}

func getDelete(r *reader) ast.DeleteSpec {
	rows := getQuery(r)
	return ast.DeleteSpec{Rows: rows, Returning: getSelects(r)}
}

// ----------------------------------------------------------------- schema

// The flags in a column's last byte.
const (
	// columnAutoIncrement: the column numbers rows.
	columnAutoIncrement = 1
	// columnKeepStart: a KeepStart follows, as a varint.
	columnKeepStart = 2
)

// putColumn ends a column in a byte of flags (from version 5): bit 0 is
// AutoIncrement, bit 1 a KeepStart that follows as a varint. A column
// without KeepStart is the byte it was in version 2, 0 or 1.
func putColumn(w *writer, c ast.ColumnSpec) {
	w.text(c.Name)
	putType(w, c.Type)
	w.flag(c.Nullable)
	putOptExpr(w, c.Default)
	var flags uint8
	if c.AutoIncrement {
		flags |= columnAutoIncrement
	}
	if c.KeepStart > 0 {
		flags |= columnKeepStart
	}
	w.u8(flags)
	if c.KeepStart > 0 {
		w.varint(uint64(c.KeepStart))
	}
}

func getColumn(r *reader) ast.ColumnSpec {
	var c ast.ColumnSpec
	c.Name = r.text()
	c.Type = getType(r)
	c.Nullable = r.flag()
	c.Default = getOptExpr(r)
	flags := r.u8()
	if flags&^(columnAutoIncrement|columnKeepStart) != 0 {
		r.fail("a column has a setting this version does not know")
	}
	c.AutoIncrement = flags&columnAutoIncrement != 0
	if flags&columnKeepStart != 0 {
		n := r.varint()
		if n == 0 || n > math.MaxUint32 {
			r.fail("a column keeps a start of no length, or of too great a one")
		}
		c.KeepStart = uint32(n)
	}
	return c
}

func putIndex(w *writer, i ast.IndexSpec) {
	w.text(i.Name)
	putList(w, i.Keys, func(w *writer, k ast.IndexKey) {
		putExpr(w, k.Expr)
		w.flag(k.Desc)
		w.flag(k.Each)
	})
	w.flag(i.Unique)
	putOptExpr(w, i.Filter)
	if i.Summary != nil {
		if i.TextConfig != nil {
			w.fail("an index is either a summary or full-text, not both")
		}
		w.u8(2)
		w.texts(i.Summary.Names)
		putList(w, i.Summary.Totals, func(w *writer, t ast.Total) {
			w.text(t.Name)
			putExpr(w, t.Expr)
		})
		return
	}
	if i.TextConfig == nil {
		w.u8(0)
		return
	}
	if *i.TextConfig > ast.TextEnglish {
		w.fail("no text config has the number %d", *i.TextConfig)
	}
	w.u8(1)
	w.u8(uint8(*i.TextConfig))
	putList(w, i.TextFields, func(w *writer, f ast.TextField) {
		putExpr(w, f.Expr)
		w.f64(f.Weight)
	})
}

func getIndex(r *reader) ast.IndexSpec {
	var i ast.IndexSpec
	i.Name = r.text()
	i.Keys = getList(r, func(r *reader) ast.IndexKey {
		expr := getExpr(r)
		desc := r.flag()
		return ast.IndexKey{Expr: expr, Desc: desc, Each: r.flag()}
	})
	i.Unique = r.flag()
	i.Filter = getOptExpr(r)
	switch r.u8() {
	case 0:
	case 1:
		config := enum(r, ast.TextEnglish+1, "text config")
		i.TextConfig = &config
		i.TextFields = getList(r, func(r *reader) ast.TextField {
			expr := getExpr(r)
			return ast.TextField{Expr: expr, Weight: r.f64()}
		})
	case 2:
		names := r.texts()
		i.Summary = &ast.Summary{Names: names, Totals: getList(r, func(r *reader) ast.Total {
			name := r.text()
			return ast.Total{Name: name, Expr: getExpr(r)}
		})}
	default:
		r.fail("unknown index kind")
	}
	return i
}

func putForeignKey(w *writer, fk ast.ForeignKey) {
	if fk.OnDelete > ast.OnDeleteSetNull {
		w.fail("no delete action has the number %d", fk.OnDelete)
	}
	w.text(fk.Name)
	w.texts(fk.Columns)
	w.text(fk.RefTable)
	w.texts(fk.RefColumns)
	w.u8(uint8(fk.OnDelete))
}

func getForeignKey(r *reader) ast.ForeignKey {
	var fk ast.ForeignKey
	fk.Name = r.text()
	fk.Columns = r.texts()
	fk.RefTable = r.text()
	fk.RefColumns = r.texts()
	fk.OnDelete = enum(r, ast.OnDeleteSetNull+1, "delete action")
	return fk
}

func putTable(w *writer, t ast.TableSpec) {
	w.text(t.Name)
	putList(w, t.Columns, putColumn)
	w.texts(t.PrimaryKey)
	putList(w, t.Indexes, putIndex)
	putList(w, t.ForeignKeys, putForeignKey)
	putList(w, t.Checks, func(w *writer, c ast.Check) {
		w.text(c.Name)
		putExpr(w, c.Expr)
	})
	w.flag(t.Volatile)
}

func getTable(r *reader) ast.TableSpec {
	var t ast.TableSpec
	t.Name = r.text()
	t.Columns = getList(r, getColumn)
	t.PrimaryKey = r.texts()
	t.Indexes = getList(r, getIndex)
	t.ForeignKeys = getList(r, getForeignKey)
	t.Checks = getList(r, func(r *reader) ast.Check {
		name := r.text()
		return ast.Check{Name: name, Expr: getExpr(r)}
	})
	t.Volatile = r.flag()
	return t
}

// --------------------------------------------------------------- messages

// The request tags.
const (
	reqHello uint8 = iota + 1
	reqPing
	reqBegin
	reqCommit
	reqRollback
	reqSavepoint
	reqRollbackTo
	reqRelease
	reqQuery
	reqInsert
	reqUpdate
	reqDelete
	reqDDL
	reqDescribe
	reqLock
	reqUnlock
	reqNow
	reqAdmin
	reqPrepared
	reqBeginWith
	reqBatch
	reqExplain
	reqShard
)

// The schema changes, in a DDL request.
const (
	ddlCreateTable uint8 = iota + 1
	ddlDropTable
	ddlAddColumn
	ddlDropColumn
	ddlCreateIndex
	ddlDropIndex
)

// What this client asks in a SHARD request: the shard map, that a sharded
// database make a table, and a transaction across shards: begun on a
// shard, sealed there, and committed by the database from every shard's
// ticket. The others are for the servers of a cluster.
const (
	shardReadMap     uint8 = 1
	shardCreateTable uint8 = 2
	shardBegin       uint8 = 6
	shardSeal        uint8 = 7
	shardCommit      uint8 = 8
	shardBeginWith   uint8 = 13
)

// The administration requests, in an ADMIN request.
const (
	adminCreateDatabase uint8 = iota + 1
	adminDropDatabase
	adminSetPassword
	adminListDatabases
	adminCheckpoint
	adminCheck
	adminStats
	adminDump
	adminRestoreBegin
	adminRestoreChunk
	adminRestoreEnd
	adminCreateRole
	adminDropRole
	adminSetRolePassword
	adminGrant
	adminRevoke
	adminListRoles
	adminBase
	adminArchive
	adminRecover
	adminHold
	adminAttach
	adminDetach
	adminCreateSharded
	adminShard
)

// The response tags.
const (
	resOk uint8 = iota + 1
	resHello
	resRows
	resTables
	resFlag
	resTime
	resNames
	resText
	resChunk
	resError
)

// request is one request: its tag and how its fields are written.
type request struct {
	tag    uint8
	fields func(w *writer)
	// prepared is the numbers of the prepared statements the request
	// holds: itself, a transaction's first statement, the statements of
	// a batch. Each goes whole, unless the writer is told to omit it
	// because the connection keeps it.
	prepared []uint64
	// spec is what decides the shard of a sharded database a statement
	// is for: the ast.QuerySpec, ast.InsertSpec, ast.UpdateSpec or
	// ast.DeleteSpec of a statement, the preparedRun of a prepared
	// statement, the []batchItem of a batch, and nil for anything else.
	spec any
}

// putRequest writes a request held inside another.
func putRequest(w *writer, req request) {
	w.u8(req.tag)
	if req.fields != nil {
		req.fields(w)
	}
}

func plain(tag uint8) request { return request{tag: tag} }

func named(tag uint8, name string) request {
	return request{tag: tag, fields: func(w *writer) { w.text(name) }}
}

func helloRequest(version uint32, database, password, client string) request {
	return request{tag: reqHello, fields: func(w *writer) {
		w.u32(version)
		w.text(database)
		w.text(password)
		w.text(client)
	}}
}

func beginRequest(kind ast.TxnKind, lockWaitMs uint64) request {
	return request{tag: reqBegin, fields: func(w *writer) {
		if kind > ast.TxnOptimistic {
			w.fail("no transaction kind has the number %d", kind)
		}
		w.u8(uint8(kind))
		w.varint(lockWaitMs)
	}}
}

func lockRequest(name string, waitMs uint64) request {
	return request{tag: reqLock, fields: func(w *writer) {
		w.text(name)
		w.varint(waitMs)
	}}
}

func queryRequest(q ast.QuerySpec) request {
	return request{tag: reqQuery, fields: func(w *writer) { putQuery(w, q) }, spec: q}
}

func insertRequest(i ast.InsertSpec) request {
	return request{tag: reqInsert, fields: func(w *writer) { putInsert(w, i) }, spec: i}
}

func updateRequest(u ast.UpdateSpec) request {
	return request{tag: reqUpdate, fields: func(w *writer) { putUpdate(w, u) }, spec: u}
}

func deleteRequest(d ast.DeleteSpec) request {
	return request{tag: reqDelete, fields: func(w *writer) { putDelete(w, d) }, spec: d}
}

func ddlRequest(sub uint8, fields func(w *writer)) request {
	return request{tag: reqDDL, fields: func(w *writer) {
		w.u8(sub)
		fields(w)
	}}
}

func createTableRequest(t ast.TableSpec, ifNotExists bool) request {
	return ddlRequest(ddlCreateTable, func(w *writer) {
		putTable(w, t)
		w.flag(ifNotExists)
	})
}

func dropTableRequest(name string, ifExists bool) request {
	return ddlRequest(ddlDropTable, func(w *writer) {
		w.text(name)
		w.flag(ifExists)
	})
}

func addColumnRequest(table string, c ast.ColumnSpec, ifNotExists bool) request {
	return ddlRequest(ddlAddColumn, func(w *writer) {
		w.text(table)
		putColumn(w, c)
		w.flag(ifNotExists)
	})
}

func dropColumnRequest(table, column string, ifExists bool) request {
	return ddlRequest(ddlDropColumn, func(w *writer) {
		w.text(table)
		w.text(column)
		w.flag(ifExists)
	})
}

func createIndexRequest(table string, i ast.IndexSpec, ifNotExists bool) request {
	return ddlRequest(ddlCreateIndex, func(w *writer) {
		w.text(table)
		putIndex(w, i)
		w.flag(ifNotExists)
	})
}

func dropIndexRequest(table, index string, ifExists bool) request {
	return ddlRequest(ddlDropIndex, func(w *writer) {
		w.text(table)
		w.text(index)
		w.flag(ifExists)
	})
}

// shardMapRequest asks a sharded database for its shard map.
func shardMapRequest() request {
	return request{tag: reqShard, fields: func(w *writer) { w.u8(shardReadMap) }}
}

// shardCreateTableRequest makes a table of a sharded database: key is
// how many of the first columns of its primary key are its shard key, 0
// for a reference table.
func shardCreateTableRequest(t ast.TableSpec, key int, ifNotExists bool) request {
	return request{tag: reqShard, fields: func(w *writer) {
		w.u8(shardCreateTable)
		putTable(w, t)
		w.count(key)
		w.flag(ifNotExists)
	}}
}

// shardBeginRequest begins an optimistic transaction on a shard, its
// clock at the microseconds since the epoch at says, or with at nil at
// the shard's own; the shard answers with that time.
func shardBeginRequest(at *int64) request {
	return request{tag: reqShard, fields: func(w *writer) {
		w.u8(shardBegin)
		w.flag(at != nil)
		if at != nil {
			w.zigzag(*at)
		}
	}}
}

// shardBeginWithRequest is shardBeginRequest, which also gives the
// transaction the ticket its part will be sealed under, and the
// transaction's first statement on the shard if there is one (nil:
// none), in one round trip; the shard answers with the time, the ticket,
// then the statement's answer. From protocol version 12.
func shardBeginWithRequest(at *int64, statement *request) request {
	var prepared []uint64
	if statement != nil {
		prepared = statement.prepared
	}
	return request{tag: reqShard, fields: func(w *writer) {
		w.u8(shardBeginWith)
		w.flag(at != nil)
		if at != nil {
			w.zigzag(*at)
		}
		w.flag(statement != nil)
		if statement != nil {
			putRequest(w, *statement)
		}
	}, prepared: prepared}
}

// shardSealRequest ends a shard's part of a transaction across shards
// without committing it; the shard answers with a ticket.
func shardSealRequest() request {
	return request{tag: reqShard, fields: func(w *writer) { w.u8(shardSeal) }}
}

// sealed is a shard's part of a transaction across shards: the shard's
// number and the ticket it sealed the part with.
type sealed struct {
	shard  uint32
	ticket []byte
}

// shardCommitRequest asks the database to commit a transaction across
// shards from every shard's sealed part, on all of them or on none.
func shardCommitRequest(parts []sealed) request {
	return request{tag: reqShard, fields: func(w *writer) {
		w.u8(shardCommit)
		w.count(len(parts))
		for _, part := range parts {
			w.varint(uint64(part.shard))
			w.blob(part.ticket)
		}
	}}
}

func adminRequest(sub uint8, fields func(w *writer)) request {
	return request{tag: reqAdmin, fields: func(w *writer) {
		w.u8(sub)
		if fields != nil {
			fields(w)
		}
	}}
}

func createDatabaseRequest(name, password string, ifNotExists bool) request {
	return adminRequest(adminCreateDatabase, func(w *writer) {
		w.text(name)
		w.text(password)
		w.flag(ifNotExists)
	})
}

func dropDatabaseRequest(name string, ifExists bool) request {
	return adminRequest(adminDropDatabase, func(w *writer) {
		w.text(name)
		w.flag(ifExists)
	})
}

func setPasswordRequest(name, password string) request {
	return adminRequest(adminSetPassword, func(w *writer) {
		w.text(name)
		w.text(password)
	})
}

func dumpRequest(databases []string) request {
	return adminRequest(adminDump, func(w *writer) { w.texts(databases) })
}

func restoreBeginRequest(replace bool) request {
	return adminRequest(adminRestoreBegin, func(w *writer) { w.flag(replace) })
}

func restoreChunkRequest(chunk []byte) request {
	return adminRequest(adminRestoreChunk, func(w *writer) { w.blob(chunk) })
}

func createRoleRequest(name, password string, ifNotExists bool) request {
	return adminRequest(adminCreateRole, func(w *writer) {
		w.text(name)
		w.text(password)
		w.flag(ifNotExists)
	})
}

func dropRoleRequest(name string, ifExists bool) request {
	return adminRequest(adminDropRole, func(w *writer) {
		w.text(name)
		w.flag(ifExists)
	})
}

func setRolePasswordRequest(name, password string) request {
	return adminRequest(adminSetRolePassword, func(w *writer) {
		w.text(name)
		w.text(password)
	})
}

// rightsRequest is a grant or a revoke: on one table, or on every table
// when table is nil.
func rightsRequest(sub uint8, role string, table *string, rights Rights) request {
	return adminRequest(sub, func(w *writer) {
		if rights&^RightsAll != 0 {
			// As the server's own reading of the byte refuses it.
			w.fail("%d names a right that does not exist", uint8(rights))
		}
		w.text(role)
		w.optText(table)
		w.u8(uint8(rights))
	})
}

func baseRequest(databases []string) request {
	return adminRequest(adminBase, func(w *writer) { w.texts(databases) })
}

func archiveRequest(history string, commits bool) request {
	return adminRequest(adminArchive, func(w *writer) {
		w.text(history)
		w.flag(commits)
	})
}

func recoverRequest(from string, to Moment, target string, replace bool, password string) request {
	return adminRequest(adminRecover, func(w *writer) {
		w.text(from)
		w.u8(to.kind)
		switch to.kind {
		case momentEnd:
		case momentTime:
			w.zigzag(int64(to.time))
		case momentPosition:
			w.varint(to.generation)
			w.varint(to.offset)
		default:
			w.fail("no moment has the kind %d", to.kind)
		}
		w.text(target)
		w.flag(replace)
		w.text(password)
	})
}

func holdRequest(name string) request {
	return adminRequest(adminHold, func(w *writer) { w.text(name) })
}

func attachRequest(name string, force bool) request {
	return adminRequest(adminAttach, func(w *writer) {
		w.text(name)
		w.flag(force)
	})
}

func detachRequest(name string) request {
	return adminRequest(adminDetach, func(w *writer) { w.text(name) })
}

func createShardedRequest(name, password string, shards uint32, ifNotExists bool) request {
	return adminRequest(adminCreateSharded, func(w *writer) {
		w.text(name)
		w.text(password)
		w.varint(uint64(shards))
		w.flag(ifNotExists)
	})
}

// shardDatabaseRequest makes a database sharded where it is: tables in
// the order the caller gave them, each with the columns it is split by.
func shardDatabaseRequest(name string, shards uint32, tables []ShardKey) request {
	return adminRequest(adminShard, func(w *writer) {
		w.text(name)
		w.varint(uint64(shards))
		putList(w, tables, func(w *writer, t ShardKey) {
			w.text(t.Table)
			w.texts(t.Columns)
		})
	})
}

// preparedRequest runs a prepared statement with values for its params.
// The statement goes along, unless the connection keeps it.
func preparedRequest(p *Prepared, params []any) request {
	values := make([]any, len(params))
	for i, v := range params {
		values[i] = normalize(v)
	}
	if p == nil || p.statement.tag == 0 {
		return request{tag: reqPrepared, fields: func(w *writer) { w.fail("no prepared statement: make one with NewPrepared") }}
	}
	return request{tag: reqPrepared, fields: func(w *writer) {
		w.varint(p.id)
		if w.omit[p.id] {
			w.u8(0)
		} else {
			w.u8(1)
			putRequest(w, p.statement)
		}
		putList(w, values, putValue)
	}, prepared: []uint64{p.id}, spec: preparedRun{p.statement, values}}
}

// preparedRun is a prepared statement and the values it is run with.
type preparedRun struct {
	statement request
	params    []any
}

// beginWithRequest begins a transaction with its first statement.
func beginWithRequest(kind ast.TxnKind, lockWaitMs uint64, statement request) request {
	return request{tag: reqBeginWith, fields: func(w *writer) {
		if kind > ast.TxnOptimistic {
			w.fail("no transaction kind has the number %d", kind)
		}
		w.u8(uint8(kind))
		w.varint(lockWaitMs)
		putRequest(w, statement)
	}, prepared: statement.prepared}
}

// batchItem is one statement of a batch, and how many rows it must
// affect if that is said.
type batchItem struct {
	statement request
	expect    *uint64
}

func batchRequest(items []batchItem) request {
	var prepared []uint64
	for _, item := range items {
		prepared = append(prepared, item.statement.prepared...)
	}
	return request{tag: reqBatch, fields: func(w *writer) {
		w.count(len(items))
		for _, item := range items {
			putRequest(w, item.statement)
			if item.expect == nil {
				w.u8(0)
			} else {
				w.u8(1)
				w.varint(*item.expect)
			}
		}
	}, prepared: prepared, spec: items}
}

func explainRequest(statement request) request {
	return request{tag: reqExplain, fields: func(w *writer) { putRequest(w, statement) }, prepared: statement.prepared}
}

// encodeRequest is a request as the payload of one frame: how long the
// server may spend on it, in milliseconds (0 for no limit beyond the
// server's own), then the request. The prepared statements in omit go
// as their number alone. What cannot be written is an error that is not
// a *DbError, since nothing was sent.
func encodeRequest(req request, timeoutMs uint64, omit map[uint64]bool) (payload []byte, err error) {
	defer func() {
		if p := recover(); p != nil {
			e, ok := p.(encodeError)
			if !ok {
				panic(p)
			}
			payload, err = nil, e.err
		}
	}()
	w := &writer{omit: omit}
	w.varint(timeoutMs)
	w.u8(req.tag)
	if req.fields != nil {
		req.fields(w)
	}
	return w.buf, nil
}

// rowSet is the rows of one result, gathered from one or more frames.
type rowSet struct {
	columns  []string
	rows     [][]any
	affected uint64
	total    *uint64
}

// response is one frame from the server. Which fields are set depends on
// tag.
type response struct {
	tag     uint8
	more    bool // for rows: another frame of the same result follows
	version uint32
	text    string // the server's name in a hello, or the text of a text
	rows    *rowSet
	tables  []ast.TableSpec
	flag    bool
	micros  int64
	names   []string
	chunk   []byte
	err     *DbError
}

// maxEmptyRows is the most rows of no columns a frame may claim: such a
// row takes no bytes, so its count cannot be checked against the frame.
const maxEmptyRows = 1_000_000

func getResponse(r *reader) response {
	res := response{tag: r.u8()}
	switch res.tag {
	case resOk:
	case resHello:
		res.version = r.u32()
		res.text = r.text()
	case resRows:
		res.more = r.flag()
		set := &rowSet{columns: r.texts()}
		set.affected = r.varint()
		if r.flag() {
			total := r.varint()
			set.total = &total
		}
		n := r.varint()
		width := len(set.columns)
		if width == 0 && n > maxEmptyRows {
			r.fail("too many empty rows")
		}
		set.rows = make([][]any, 0, min(n, 64))
		for range n {
			row := make([]any, width)
			for i := range row {
				row[i] = getValue(r)
			}
			set.rows = append(set.rows, row)
		}
		res.rows = set
	case resTables:
		res.tables = getList(r, getTable)
	case resFlag:
		res.flag = r.flag()
	case resTime:
		res.micros = r.zigzag()
	case resNames:
		res.names = r.texts()
	case resText:
		res.text = r.text()
	case resChunk:
		res.chunk = r.blob()
	case resError:
		code := errorCodeOf(r.u8())
		e := &DbError{Code: code, Message: r.text()}
		if c := r.optText(); c != nil {
			e.Constraint = *c
		}
		if t := r.optText(); t != nil {
			e.Table = *t
		}
		res.err = e
	default:
		r.fail("unknown response")
	}
	return res
}

// decodeResponse reads the payload of one frame from the server.
func decodeResponse(frame []byte) (response, error) {
	return decode(frame, getResponse)
}
