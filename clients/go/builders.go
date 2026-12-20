package database

import (
	"fmt"
	"math/big"
	"reflect"
	"strings"
	"time"

	"github.com/hoiekim/database/clients/go/ast"
)

// The vocabulary requests are written in: QueryTable("mails"),
// Col("date").Desc(), InsertInto("users").Set("name", "ann").
//
// It follows the Rust client's, name for name in Go's spelling. Every
// builder is a value that does not change: a method returns a new one,
// so a query kept in a variable can be narrowed twice without the two
// getting in each other's way. Spec (Node for an expression) is the
// plain data the wire carries.

// Primary is the name of a table's primary key where an index name is
// asked for: as an upsert's conflict target, or in a unique violation.
const Primary = "primary"

// AllColumns is, in a returning, every column of the row under its own name.
const AllColumns = "*"

// Type is a column's type.
type Type = ast.Type

// The types without parameters.
var (
	TypeBool      = ast.TypeBool
	TypeInt       = ast.TypeInt
	TypeFloat     = ast.TypeFloat
	TypeDecimal   = ast.TypeDecimal // a decimal of any precision and scale
	TypeText      = ast.TypeText
	TypeBytes     = ast.TypeBytes
	TypeUUID      = ast.TypeUUID
	TypeTimestamp = ast.TypeTimestamp
	TypeDate      = ast.TypeDate
	TypeJSON      = ast.TypeJSON
)

// ListType is a list of items of one type.
func ListType(of Type) Type { return ast.ListType(of) }

// DecimalType is SQL's NUMERIC(precision, scale).
func DecimalType(precision, scale uint8) Type { return ast.DecimalType(precision, scale) }

// OnDelete is what deleting a parent does to its children.
type OnDelete = ast.OnDelete

// What deleting a parent does to its children.
const (
	Restrict = ast.OnDeleteRestrict
	Cascade  = ast.OnDeleteCascade
	SetNull  = ast.OnDeleteSetNull
)

// TextConfig is how a full-text index cuts its text into words.
type TextConfig = ast.TextConfig

// How a full-text index cuts its text into words.
const (
	Simple  = ast.TextSimple
	English = ast.TextEnglish
)

// invalid stands where a value was given that cannot be written, and
// says why when the request is encoded.
type invalid struct{ why error }

// normalize is a value as the codec writes it and as a decoded request
// holds it: integers as int64, floats as float64, slices as []any, a map
// as its JSON. It copies what the caller could change afterwards. What it
// does not know it leaves as it is, and the codec refuses.
func normalize(v any) any { return normalizeAt(v, 0) }

// normalizeAt is normalize of a value depth pointers and slices down. A
// value deeper than MaxDepth is refused, as the codec would refuse it,
// so that a slice or a pointer that holds itself ends in an error, not a
// crash.
func normalizeAt(v any, depth int) any {
	switch x := v.(type) {
	case nil, bool, int64, float64, string, Decimal, UUID, Timestamp, Date, JSON, time.Time, invalid:
		return v
	case []byte:
		return append([]byte{}, x...)
	case *big.Int:
		if x == nil {
			return nil
		}
		if x.IsInt64() {
			return x.Int64()
		}
		return new(big.Int).Set(x)
	case Expr, Order, KeyRange, Query, Insert, Update, Delete, ast.Node:
		return v
	case time.Duration:
		// Its integer counts nanoseconds; a span the database adds to a
		// timestamp counts microseconds.
		return invalid{fmt.Errorf("a time.Duration (%v) is not a value: Span gives its microseconds", x)}
	}
	rv := reflect.ValueOf(v)
	switch rv.Kind() {
	case reflect.Bool:
		return rv.Bool()
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return rv.Int()
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64, reflect.Uintptr:
		if n := rv.Uint(); n <= 1<<63-1 {
			return int64(n)
		}
		return new(big.Int).SetUint64(rv.Uint())
	case reflect.Float32, reflect.Float64:
		return rv.Float()
	case reflect.String:
		return rv.String()
	case reflect.Pointer, reflect.Interface:
		if rv.IsNil() {
			return nil
		}
		if depth >= MaxDepth {
			return tooDeep()
		}
		return normalizeAt(rv.Elem().Interface(), depth+1)
	case reflect.Slice, reflect.Array:
		if rv.Kind() == reflect.Slice && rv.Type().Elem().Kind() == reflect.Uint8 {
			return append([]byte{}, rv.Bytes()...)
		}
		if depth >= MaxDepth {
			return tooDeep()
		}
		items := make([]any, rv.Len())
		for i := range items {
			items[i] = normalizeAt(rv.Index(i).Interface(), depth+1)
			// The first item that cannot be written ends the walk, so a
			// slice that holds itself twice is not walked twice over.
			if bad, ok := items[i].(invalid); ok {
				return bad
			}
		}
		return items
	case reflect.Map:
		if rv.Type().Key().Kind() != reflect.String {
			return v
		}
		text, err := compactJSON(v)
		if err != nil {
			return invalid{err}
		}
		return JSON(text)
	}
	return v
}

// tooDeep stands for a value that nests deeper than the server reads.
func tooDeep() invalid {
	return invalid{fmt.Errorf("the value nests deeper than %d levels", MaxDepth)}
}

func node(v any) ast.Node {
	switch x := v.(type) {
	case Expr:
		return x.node
	case ast.Node:
		return x
	}
	return ast.Lit{Value: normalize(v)}
}

func nodes(values []any) []ast.Node {
	if len(values) == 0 {
		return nil
	}
	out := make([]ast.Node, len(values))
	for i, v := range values {
		out[i] = node(v)
	}
	return out
}

// appended is s with items after it, in a new array, so that the builder
// s came from keeps its own.
func appended[T any](s []T, items ...T) []T {
	out := make([]T, len(s), len(s)+len(items))
	copy(out, s)
	return append(out, items...)
}

// ------------------------------------------------------------ expressions

// Expr is an expression: what a filter tests, what an update assigns,
// what a query returns. NULL behaves as in SQL. Wherever an expression is
// taken, a plain value may be given instead, and stands for a constant.
type Expr struct{ node ast.Node }

// Node is the plain data the wire carries.
func (e Expr) Node() ast.Node { return e.node }

func (e Expr) cmp(op ast.CmpOp, other any) Expr {
	return Expr{ast.Cmp{Op: op, Left: e.node, Right: node(other)}}
}

func (e Expr) Eq(other any) Expr { return e.cmp(ast.CmpEq, other) }
func (e Expr) Ne(other any) Expr { return e.cmp(ast.CmpNe, other) }
func (e Expr) Lt(other any) Expr { return e.cmp(ast.CmpLt, other) }
func (e Expr) Le(other any) Expr { return e.cmp(ast.CmpLe, other) }
func (e Expr) Gt(other any) Expr { return e.cmp(ast.CmpGt, other) }
func (e Expr) Ge(other any) Expr { return e.cmp(ast.CmpGe, other) }

// IsDistinctFrom is "not equal", counting NULL as a value. Never NULL.
func (e Expr) IsDistinctFrom(other any) Expr { return e.cmp(ast.CmpIsDistinctFrom, other) }

// IsNotDistinctFrom is "equal", counting NULL as a value. Never NULL.
func (e Expr) IsNotDistinctFrom(other any) Expr { return e.cmp(ast.CmpIsNotDistinctFrom, other) }

func (e Expr) IsNull() Expr    { return Expr{ast.IsNull{Expr: e.node}} }
func (e Expr) IsNotNull() Expr { return Expr{ast.IsNull{Expr: e.node, Negated: true}} }

// IsNotTrue is true unless the value is true: NULL counts as false.
func (e Expr) IsNotTrue() Expr { return e.IsDistinctFrom(true) }

// And is true when both are. A chain of And is one And of all its parts.
func (e Expr) And(other any) Expr {
	if and, ok := e.node.(ast.And); ok {
		return Expr{ast.And{Parts: appended(and.Parts, node(other))}}
	}
	return Expr{ast.And{Parts: []ast.Node{e.node, node(other)}}}
}

// Or is true when either is. A chain of Or is one Or of all its parts.
func (e Expr) Or(other any) Expr {
	if or, ok := e.node.(ast.Or); ok {
		return Expr{ast.Or{Parts: appended(or.Parts, node(other))}}
	}
	return Expr{ast.Or{Parts: []ast.Node{e.node, node(other)}}}
}

func (e Expr) Not() Expr { return Expr{ast.Not{Expr: e.node}} }

// Between is low <= e AND e <= high.
func (e Expr) Between(low, high any) Expr {
	return Expr{ast.And{Parts: []ast.Node{e.Ge(low).node, e.Le(high).node}}}
}

// InList is whether the value equals an item of the list: a slice, a
// list column, or ListOf(query).
func (e Expr) InList(items any) Expr { return Expr{ast.In{Expr: e.node, List: node(items)}} }

func (e Expr) NotInList(items any) Expr {
	return Expr{ast.In{Expr: e.node, List: node(items), Negated: true}}
}

// Like is SQL's LIKE: % matches any run of characters, _ any one, and a
// backslash makes the next character literal.
func (e Expr) Like(pattern any) Expr { return Expr{ast.Like{Expr: e.node, Pattern: node(pattern)}} }

func (e Expr) NotLike(pattern any) Expr {
	return Expr{ast.Like{Expr: e.node, Pattern: node(pattern), Negated: true}}
}

// ILike is LIKE without regard to case.
func (e Expr) ILike(pattern any) Expr {
	return Expr{ast.Like{Expr: e.node, Pattern: node(pattern), CaseInsensitive: true}}
}

func (e Expr) arith(op ast.ArithOp, other any) Expr {
	return Expr{ast.Arith{Op: op, Left: e.node, Right: node(other)}}
}

func (e Expr) Add(other any) Expr { return e.arith(ast.ArithAdd, other) }
func (e Expr) Sub(other any) Expr { return e.arith(ast.ArithSub, other) }
func (e Expr) Mul(other any) Expr { return e.arith(ast.ArithMul, other) }
func (e Expr) Div(other any) Expr { return e.arith(ast.ArithDiv, other) }
func (e Expr) Mod(other any) Expr { return e.arith(ast.ArithMod, other) }
func (e Expr) Neg() Expr          { return Expr{ast.Neg{Expr: e.node}} }

func (e Expr) Cast(to Type) Expr { return Expr{ast.Cast{Expr: e.node, To: to}} }

// TryCast converts, giving NULL where Cast would fail.
func (e Expr) TryCast(to Type) Expr { return Expr{ast.Cast{Expr: e.node, To: to, Lenient: true}} }

func (e Expr) call(f ast.Func, others ...any) Expr {
	return Expr{ast.Call{Func: f, Args: append([]ast.Node{e.node}, nodes(others)...)}}
}

func (e Expr) Lower() Expr { return e.call(ast.FuncLower) }
func (e Expr) Upper() Expr { return e.call(ast.FuncUpper) }

// Length is the length in characters.
func (e Expr) Length() Expr { return e.call(ast.FuncLength) }

// OctetLength is the length in bytes. It does not load a large value.
func (e Expr) OctetLength() Expr { return e.call(ast.FuncOctetLength) }

func (e Expr) Trim() Expr { return e.call(ast.FuncTrim) }

// Left is the first chars characters.
func (e Expr) Left(chars any) Expr { return e.call(ast.FuncLeft, chars) }

// Substr counts characters from 1.
func (e Expr) Substr(start, length any) Expr { return e.call(ast.FuncSubstr, start, length) }

// SubstrBytes counts bytes from 1, and gives bytes.
func (e Expr) SubstrBytes(start, length any) Expr { return e.call(ast.FuncSubstrBytes, start, length) }

func (e Expr) Strpos(needle any) Expr { return e.call(ast.FuncStrpos, needle) }

// OrElse is this value, or fallback where it is NULL.
func (e Expr) OrElse(fallback any) Expr { return e.call(ast.FuncCoalesce, fallback) }

// JSON is a member of a JSON value: Col("detail").JSON("device", "name").
func (e Expr) JSON(path ...any) Expr { return e.call(ast.FuncJSONGet, path...) }

// JSONText is the same member as text.
func (e Expr) JSONText(path ...any) Expr { return e.call(ast.FuncJSONGetText, path...) }

func (e Expr) JSONContains(other any) Expr { return e.call(ast.FuncJSONContains, other) }
func (e Expr) JSONHasKey(key any) Expr     { return e.call(ast.FuncJSONHasKey, key) }
func (e Expr) JSONHasAny(keys any) Expr    { return e.call(ast.FuncJSONHasAny, keys) }
func (e Expr) JSONHasAll(keys any) Expr    { return e.call(ast.FuncJSONHasAll, keys) }
func (e Expr) JSONMerge(other any) Expr    { return e.call(ast.FuncJSONMerge, other) }
func (e Expr) JSONLen() Expr               { return e.call(ast.FuncJSONLen) }
func (e Expr) JSONPluck(key string) Expr   { return e.call(ast.FuncJSONPluck, key) }

// JSONTexts is a JSON array's items as a list of text.
func (e Expr) JSONTexts() Expr { return e.call(ast.FuncJSONTexts) }

func (e Expr) ListOverlaps(other any) Expr { return e.call(ast.FuncListOverlaps, other) }
func (e Expr) ListConcat(other any) Expr   { return e.call(ast.FuncListConcat, other) }

// Filter makes an aggregate count only the rows where the condition is
// true. On any other expression it changes nothing.
func (e Expr) Filter(condition any) Expr {
	if agg, ok := e.node.(ast.Agg); ok {
		agg.Filter = node(condition)
		return Expr{agg}
	}
	return e
}

// Distinct makes an aggregate count each distinct value once. On any
// other expression it changes nothing.
func (e Expr) Distinct() Expr {
	if agg, ok := e.node.(ast.Agg); ok {
		agg.Distinct = true
		return Expr{agg}
	}
	return e
}

// Desc is, for OrderBy, this expression descending.
func (e Expr) Desc() Order { return Order{ast.OrderSpec{Expr: e.node, Desc: true}} }

// Asc is, for OrderBy, this expression ascending.
func (e Expr) Asc() Order { return Order{ast.OrderSpec{Expr: e.node}} }

// Order is one key of an OrderBy.
type Order struct{ spec ast.OrderSpec }

// Spec is the plain data the wire carries.
func (o Order) Spec() ast.OrderSpec { return o.spec }

func (o Order) NullsLast() Order {
	last := true
	o.spec.NullsLast = &last
	return o
}

func (o Order) NullsFirst() Order {
	last := false
	o.spec.NullsLast = &last
	return o
}

func order(v any) ast.OrderSpec {
	switch x := v.(type) {
	case Order:
		return x.spec
	case ast.OrderSpec:
		return x
	}
	return ast.OrderSpec{Expr: node(v)}
}

// ------------------------------------------------------- free functions

// Col is a column: Col("name"), or Col("m.name") for the table named m.
func Col(name string) Expr {
	if table, column, ok := strings.Cut(name, "."); ok {
		return Expr{ast.Column{Table: &table, Name: column}}
	}
	return Expr{ast.Column{Name: name}}
}

// Val is a constant: any Go value the database has a kind for (see the
// table at the top of values.go).
func Val(value any) Expr { return Expr{ast.Lit{Value: normalize(value)}} }

// Null is the constant NULL.
func Null() Expr { return Expr{ast.Lit{}} }

// Now is the server's clock when the transaction began, or for a
// statement outside one, when the statement began.
func Now() Expr { return Expr{ast.Call{Func: ast.FuncNow}} }

// Excluded is, in an upsert's update, the value the insert proposed for a column.
func Excluded(column string) Expr { return Expr{ast.Excluded{Name: column}} }

// Old is, in an update's returning, a column as it was before the update.
func Old(column string) Expr { return Expr{ast.Old{Name: column}} }

// Depth is, in a tree walk, how many steps from a start row.
func Depth() Expr { return Expr{ast.Depth{}} }

// Rank is, in a full-text search, how well the row matches.
func Rank() Expr { return Expr{ast.Rank{}} }

// Call calls a function.
func Call(f ast.Func, args ...any) Expr { return Expr{ast.Call{Func: f, Args: nodes(args)}} }

// All is true when every part is. With no parts it is true.
func All(parts ...any) Expr { return Expr{ast.And{Parts: nodes(parts)}} }

// Any is true when any part is. With no parts it is false.
func Any(parts ...any) Expr { return Expr{ast.Or{Parts: nodes(parts)}} }

func Coalesce(args ...any) Expr { return Call(ast.FuncCoalesce, args...) }
func Least(args ...any) Expr    { return Call(ast.FuncLeast, args...) }
func Greatest(args ...any) Expr { return Call(ast.FuncGreatest, args...) }
func Concat(args ...any) Expr   { return Call(ast.FuncConcat, args...) }

// List is a list of expressions' values: List(Col("date"), Col("id")).Lt(List(d, id))
// is SQL's (date, id) < ($1, $2).
func List(items ...any) Expr { return Expr{ast.ListOf{Items: nodes(items)}} }

// WhenThen is one branch of a Case.
type WhenThen struct{ When, Then any }

// Case is CASE WHEN condition THEN value ... ELSE otherwise END. With
// otherwise nil, it is NULL where no branch holds.
func Case(branches []WhenThen, otherwise any) Expr {
	out := ast.Case{}
	for _, b := range branches {
		out.Branches = append(out.Branches, ast.Branch{When: node(b.When), Then: node(b.Then)})
	}
	if otherwise != nil {
		out.Otherwise = node(otherwise)
	}
	return Expr{out}
}

// When is then if the condition is true, else otherwise.
func When(condition, then, otherwise any) Expr {
	return Expr{ast.Case{Branches: []ast.Branch{{When: node(condition), Then: node(then)}}, Otherwise: node(otherwise)}}
}

// Count is the count of rows.
func Count() Expr { return Expr{ast.Agg{Func: ast.AggCount}} }

func agg(f ast.AggFunc, arg any) Expr { return Expr{ast.Agg{Func: f, Arg: node(arg)}} }

func Sum(arg any) Expr { return agg(ast.AggSum, arg) }
func Min(arg any) Expr { return agg(ast.AggMin, arg) }
func Max(arg any) Expr { return agg(ast.AggMax, arg) }
func Avg(arg any) Expr { return agg(ast.AggAvg, arg) }

// Collect is the values as a list, in the order the rows were read.
func Collect(arg any) Expr { return agg(ast.AggCollect, arg) }

// Scalar is the first column of a query's first row, or NULL.
func Scalar(q Query) Expr { return Expr{ast.Subquery{Query: q.spec, Kind: ast.SubqueryScalar}} }

// Exists is whether a query has any row.
func Exists(q Query) Expr { return Expr{ast.Subquery{Query: q.spec, Kind: ast.SubqueryExists}} }

// ListOf is the first column of each of a query's rows, as a list.
func ListOf(q Query) Expr { return Expr{ast.Subquery{Query: q.spec, Kind: ast.SubqueryList}} }

// micros is n units of unit microseconds. One past 64 bits stays a
// *big.Int, which the codec refuses with the number in its message.
func micros(n, unit int64) Expr {
	product := new(big.Int).Mul(big.NewInt(n), big.NewInt(unit))
	if product.IsInt64() {
		return Expr{ast.Lit{Value: product.Int64()}}
	}
	return Expr{ast.Lit{Value: product}}
}

// Seconds is a span of time in microseconds, to add to a timestamp:
// Now().Add(Seconds(60)).
func Seconds(n int64) Expr { return micros(n, 1_000_000) }
func Minutes(n int64) Expr { return micros(n, 60_000_000) }
func Hours(n int64) Expr   { return micros(n, 3_600_000_000) }
func Days(n int64) Expr    { return micros(n, 86_400_000_000) }

// Span is a time.Duration in microseconds, rounded to the nearest, a
// half away from zero: Now().Sub(Span(90 * time.Second)).
func Span(d time.Duration) Expr {
	whole, rest := int64(d/time.Microsecond), d%time.Microsecond
	switch {
	case rest >= time.Microsecond/2:
		whole++
	case rest <= -time.Microsecond/2:
		whole--
	}
	return Expr{ast.Lit{Value: whole}}
}

// LikeEscape escapes %, _ and \ so the text matches only itself in a Like.
func LikeEscape(text string) string {
	var out strings.Builder
	for _, r := range text {
		if r == '%' || r == '_' || r == '\\' {
			out.WriteByte('\\')
		}
		out.WriteRune(r)
	}
	return out.String()
}

// ------------------------------------------------------------- key ranges

// Bound is one end of a key range: a prefix of the key.
type Bound = ast.BoundSpec

// Unbounded is no bound.
var Unbounded = Bound{Kind: ast.Unbounded}

// Inclusive is a bound that is part of the range.
func Inclusive(values ...any) Bound { return Bound{Kind: ast.Included, Values: nodes(values)} }

// Exclusive is a bound that is not part of the range.
func Exclusive(values ...any) Bound { return Bound{Kind: ast.ExcludedBound, Values: nodes(values)} }

// KeyRange is a span of keys. Each bound is a prefix of the key: with an
// index on (user_id, date), KeyEq(u) is every entry of that user.
//
// A bound that holds a NULL names no key, so the range is empty; to read
// the rows whose key is NULL, say so with KeyIs or Nulls.
type KeyRange struct{ spec ast.KeyRangeSpec }

// Spec is the plain data the wire carries.
func (k KeyRange) Spec() ast.KeyRangeSpec { return k.spec }

// AllKeys is every key.
func AllKeys() KeyRange { return KeyRange{ast.KeyRangeSpec{Lower: Unbounded, Upper: Unbounded}} }

// KeyEq is every key that starts with these values.
func KeyEq(prefix ...any) KeyRange {
	values := nodes(prefix)
	return KeyRange{ast.KeyRangeSpec{Lower: Bound{Kind: ast.Included, Values: values}, Upper: Bound{Kind: ast.Included, Values: values}}}
}

// KeyIs is KeyEq, but a NULL among the values finds the keys that are
// NULL there: SQL's IS NOT DISTINCT FROM.
func KeyIs(prefix ...any) KeyRange { return KeyEq(prefix...).Nulls() }

// NewKeyRange is the keys between two bounds.
func NewKeyRange(lower, upper Bound) KeyRange {
	return KeyRange{ast.KeyRangeSpec{Lower: lower, Upper: upper}}
}

// KeyWithin is the keys starting with prefix whose next part lies
// between the two bounds.
func KeyWithin(prefix []any, lower, upper Bound) KeyRange {
	values := nodes(prefix)
	extend := func(b Bound) Bound {
		if b.Kind == ast.Unbounded {
			if len(values) == 0 {
				return b
			}
			return Bound{Kind: ast.Included, Values: values}
		}
		return Bound{Kind: b.Kind, Values: appended(values, b.Values...)}
	}
	return KeyRange{ast.KeyRangeSpec{Lower: extend(lower), Upper: extend(upper)}}
}

// Nulls makes a NULL in a bound stand for the keys that are NULL,
// instead of emptying the range.
func (k KeyRange) Nulls() KeyRange {
	k.spec.Nulls = true
	return k
}

// ---------------------------------------------------------------- queries

func selectColumns(names []string, short bool) []ast.Select {
	out := make([]ast.Select, len(names))
	for i, name := range names {
		as := name
		if short {
			if dot := strings.LastIndexByte(name, '.'); dot >= 0 {
				as = name[dot+1:]
			}
		}
		out[i] = ast.Select{Name: as, Expr: Col(name).node}
	}
	return out
}

var allColumns = []ast.Select{{Name: AllColumns, Expr: ast.Column{Name: AllColumns}}}

// TableQuery is a table named by QueryTable before a way in is chosen.
//
// Cannot be filtered or executed until an access method is selected
// (Key, Keys, Range, Index, IndexRanges, Ancestors, Descendants, Search,
// Whole, or Planned), preventing accidental unindexed full-table scans
// at compile time.
type TableQuery struct {
	table string
	alias *string
}

func (t TableQuery) Alias(alias string) TableQuery {
	t.alias = &alias
	return t
}

func (t TableQuery) withAccess(access ast.Access) Query {
	return Query{ast.QuerySpec{Table: t.table, Alias: t.alias, Access: access}}
}

// Key is the row with this primary key.
func (t TableQuery) Key(key ...any) Query {
	return t.withAccess(ast.Primary{Ranges: []ast.KeyRangeSpec{KeyEq(key...).spec}})
}

// Keys is the rows with these primary keys, in the order given.
func (t TableQuery) Keys(keys ...[]any) Query {
	ranges := make([]ast.KeyRangeSpec, len(keys))
	for i, k := range keys {
		ranges[i] = KeyEq(k...).spec
	}
	return t.withAccess(ast.Primary{Ranges: ranges})
}

// Range is the rows whose primary key is in the range.
func (t TableQuery) Range(r KeyRange) Query {
	return t.withAccess(ast.Primary{Ranges: []ast.KeyRangeSpec{r.spec}})
}

// Index is the rows through an index, in its order.
func (t TableQuery) Index(index string, r KeyRange) Query {
	return t.withAccess(ast.Index{Index: index, Ranges: []ast.KeyRangeSpec{r.spec}})
}

// IndexRanges is the rows through an index, one range after another: IN
// over a key.
func (t TableQuery) IndexRanges(index string, ranges ...KeyRange) Query {
	specs := make([]ast.KeyRangeSpec, len(ranges))
	for i, r := range ranges {
		specs[i] = r.spec
	}
	return t.withAccess(ast.Index{Index: index, Ranges: specs})
}

// Ancestors is the rows above the start rows: each one's parent,
// grandparent, and so on. parent is the column holding the parent's
// primary key.
func (t TableQuery) Ancestors(start [][]any, parent string) Query {
	return t.withAccess(ast.Walk{Start: startKeys(start), Parent: parent, Direction: ast.DirectionUp, MaxDepth: 1000})
}

// Descendants is the rows below the start rows. index is an index whose
// first key is the parent column.
func (t TableQuery) Descendants(start [][]any, parent, index string) Query {
	return t.withAccess(ast.Walk{Start: startKeys(start), Parent: parent, Direction: ast.DirectionDown, Index: &index, MaxDepth: 1000})
}

// Search is the rows whose indexed text holds every word of query.
func (t TableQuery) Search(index string, prefix []any, query any) Query {
	return t.withAccess(ast.Search{Index: index, Prefix: nodes(prefix), Query: node(query)})
}

// Whole is every row, read from the table itself in primary key order,
// whatever the filter: the server chooses no other way in. For a query
// meant to read the whole table, and for comparing a chosen way with it.
func (t TableQuery) Whole() Query {
	return t.withAccess(ast.Whole{})
}

// Planned leaves the way in to the server, which reads a range of the
// primary key or of an index where the filter proves the answer is the
// same, and otherwise scans the whole table.
func (t TableQuery) Planned() Query {
	return t.withAccess(ast.EveryRow())
}

// Query is a read as the client states it. A query names its way in (the
// primary key, one index, a tree walk or a full-text search) and the
// range of keys to read; the server reads those rows in key order and
// applies the rest in a fixed sequence: joins, Each, Filter, grouping,
// sort, offset and limit, select. A query that says Planned is given a
// range by the server where its filter is one, and answers the same
// either way; one that says Whole is not.
type Query struct{ spec ast.QuerySpec }

// Spec is the plain data the wire carries.
func (q Query) Spec() ast.QuerySpec { return q.spec }

// QueryTable starts a query against name. Choose a way in (Key, Keys,
// Range, Index, IndexRanges, Ancestors, Descendants, Search, Whole, or
// Planned) to obtain a Query.
func QueryTable(name string) TableQuery { return TableQuery{table: name} }

// QueryRow is one row of no table, to compute what needs none.
func QueryRow() Query { return Query{ast.QuerySpec{Table: "", Access: ast.EveryRow()}} }

func (q Query) Alias(alias string) Query {
	q.spec.Alias = &alias
	return q
}

// Key is the row with this primary key.
func (q Query) Key(key ...any) Query {
	q.spec.Access = ast.Primary{Ranges: []ast.KeyRangeSpec{KeyEq(key...).spec}}
	return q
}

// Keys is the rows with these primary keys, in the order given.
func (q Query) Keys(keys ...[]any) Query {
	ranges := make([]ast.KeyRangeSpec, len(keys))
	for i, k := range keys {
		ranges[i] = KeyEq(k...).spec
	}
	q.spec.Access = ast.Primary{Ranges: ranges}
	return q
}

// Range is the rows whose primary key is in the range.
func (q Query) Range(r KeyRange) Query {
	q.spec.Access = ast.Primary{Ranges: []ast.KeyRangeSpec{r.spec}}
	return q
}

// Index is the rows through an index, in its order.
func (q Query) Index(index string, r KeyRange) Query {
	q.spec.Access = ast.Index{Index: index, Ranges: []ast.KeyRangeSpec{r.spec}}
	return q
}

// IndexRanges is the rows through an index, one range after another: IN
// over a key.
func (q Query) IndexRanges(index string, ranges ...KeyRange) Query {
	specs := make([]ast.KeyRangeSpec, len(ranges))
	for i, r := range ranges {
		specs[i] = r.spec
	}
	q.spec.Access = ast.Index{Index: index, Ranges: specs}
	return q
}

// Whole is every row, read from the table itself in primary key order,
// whatever the filter: the server chooses no other way in. For a query
// meant to read the whole table, and for comparing a chosen way with it.
func (q Query) Whole() Query {
	q.spec.Access = ast.Whole{}
	return q
}

// Reverse reads the chosen range from its far end.
func (q Query) Reverse() Query {
	switch a := q.spec.Access.(type) {
	case ast.Primary:
		a.Reverse = true
		q.spec.Access = a
	case ast.Index:
		a.Reverse = true
		q.spec.Access = a
	}
	return q
}

func startKeys(start [][]any) [][]ast.Node {
	out := make([][]ast.Node, len(start))
	for i, k := range start {
		out[i] = nodes(k)
	}
	return out
}

// Ancestors is the rows above the start rows: each one's parent,
// grandparent, and so on. parent is the column holding the parent's
// primary key.
func (q Query) Ancestors(start [][]any, parent string) Query {
	q.spec.Access = ast.Walk{Start: startKeys(start), Parent: parent, Direction: ast.DirectionUp, MaxDepth: 1000}
	return q
}

// Descendants is the rows below the start rows. index is an index whose
// first key is the parent column.
func (q Query) Descendants(start [][]any, parent, index string) Query {
	q.spec.Access = ast.Walk{Start: startKeys(start), Parent: parent, Direction: ast.DirectionDown, Index: &index, MaxDepth: 1000}
	return q
}

func (q Query) walk(change func(*ast.Walk)) Query {
	if w, ok := q.spec.Access.(ast.Walk); ok {
		change(&w)
		q.spec.Access = w
	}
	return q
}

// Prune is, in a walk, not to reach rows for which this is false, nor
// anything beyond them.
func (q Query) Prune(keep any) Query { return q.walk(func(w *ast.Walk) { w.Prune = node(keep) }) }

// StopAt is, in a walk, to reach rows for which this is true, but go no further.
func (q Query) StopAt(condition any) Query {
	return q.walk(func(w *ast.Walk) { w.Stop = node(condition) })
}

// MaxDepth is, in a walk, the most steps from a start row; 1000 unless set.
func (q Query) MaxDepth(depth uint32) Query { return q.walk(func(w *ast.Walk) { w.MaxDepth = depth }) }

// Search is the rows whose indexed text holds every word of query.
func (q Query) Search(index string, prefix []any, query any) Query {
	q.spec.Access = ast.Search{Index: index, Prefix: nodes(prefix), Query: node(query)}
	return q
}

// MatchPrefix is, in a search, that each word of the query also matches
// longer words that start with it.
func (q Query) MatchPrefix() Query {
	if s, ok := q.spec.Access.(ast.Search); ok {
		s.MatchPrefix = true
		q.spec.Access = s
	}
	return q
}

// Join is another query, run once per row so far; rows without a match
// are dropped.
func (q Query) Join(other Query) Query {
	q.spec.Joins = appended(q.spec.Joins, ast.JoinSpec{Kind: ast.JoinInner, Query: other.spec})
	return q
}

// LeftJoin is Join, keeping rows without a match, with NULLs.
func (q Query) LeftJoin(other Query) Query {
	q.spec.Joins = appended(q.spec.Joins, ast.JoinSpec{Kind: ast.JoinLeft, Query: other.spec})
	return q
}

// Each sees each row once per distinct item of a list computed from it,
// the item readable as the column name: SQL's unnest.
func (q Query) Each(name string, items any) Query {
	q.spec.Unnest = &ast.Select{Name: name, Expr: node(items)}
	return q
}

// Filter keeps rows for which the condition is true. Called again, both
// conditions must hold.
func (q Query) Filter(condition any) Query {
	if q.spec.Filter == nil {
		q.spec.Filter = node(condition)
	} else {
		q.spec.Filter = Expr{q.spec.Filter}.And(condition).node
	}
	return q
}

func (q Query) GroupBy(keys ...any) Query {
	q.spec.GroupBy = appended(q.spec.GroupBy, nodes(keys)...)
	return q
}

func (q Query) Having(condition any) Query {
	q.spec.Having = node(condition)
	return q
}

// OrderBy adds a sort key: an Order (Col("date").Desc()), or an
// expression, ascending.
func (q Query) OrderBy(key any) Query {
	q.spec.OrderBy = appended(q.spec.OrderBy, order(key))
	return q
}

func (q Query) Offset(n uint64) Query {
	q.spec.Offset = n
	return q
}

func (q Query) Limit(n uint64) Query {
	q.spec.Limit = &n
	return q
}

// Columns returns these columns of the table instead of all of them.
func (q Query) Columns(names ...string) Query {
	q.spec.Select = appended(q.spec.Select, selectColumns(names, true)...)
	return q
}

// Select adds a named expression to what the query returns.
func (q Query) Select(name string, expr any) Query {
	q.spec.Select = appended(q.spec.Select, ast.Select{Name: name, Expr: node(expr)})
	return q
}

func (q Query) Distinct() Query {
	q.spec.Distinct = true
	return q
}

// WithTotal also counts the rows the query would give without offset and limit.
func (q Query) WithTotal() Query {
	q.spec.WithTotal = true
	return q
}

// ----------------------------------------------------------------- writes

// Insert adds rows to a table.
type Insert struct{ spec ast.InsertSpec }

// Spec is the plain data the wire carries.
func (i Insert) Spec() ast.InsertSpec { return i.spec }

func InsertInto(table string) Insert { return Insert{ast.InsertSpec{Table: table}} }

// Columns are the columns the rows give values for. The rest take their defaults.
func (i Insert) Columns(names ...string) Insert {
	i.spec.Columns = appended([]string(nil), names...)
	return i
}

// Values adds a row, its values in the order of Columns.
func (i Insert) Values(row ...any) Insert {
	if i.spec.Query != nil {
		i.spec.Query = nil
		i.spec.Rows = nil
	}
	i.spec.Rows = appended(i.spec.Rows, nodes(row))
	return i
}

// Set sets one column of a single-row insert.
func (i Insert) Set(column string, value any) Insert {
	i.spec.Columns = appended(i.spec.Columns, column)
	if i.spec.Query != nil {
		i.spec.Query = nil
		i.spec.Rows = [][]ast.Node{{node(value)}}
		return i
	}
	var first []ast.Node
	if len(i.spec.Rows) > 0 {
		first = i.spec.Rows[0]
	}
	rows := appended([][]ast.Node(nil), i.spec.Rows...)
	if len(rows) == 0 {
		rows = append(rows, nil)
	}
	rows[0] = appended(first, node(value))
	i.spec.Rows = rows
	return i
}

// FromQuery inserts one row per row of the query, its columns in order.
func (i Insert) FromQuery(q Query) Insert {
	spec := q.spec
	i.spec.Query = &spec
	i.spec.Rows = nil
	return i
}

// OnConflictDoNothing skips a row that breaks any unique index.
func (i Insert) OnConflictDoNothing() Insert {
	i.spec.OnConflict = ast.OnConflictSpec{Kind: ast.ConflictDoNothing}
	return i
}

// OnConflictDoNothingOn skips a row that conflicts on the named unique index.
func (i Insert) OnConflictDoNothingOn(index string) Insert {
	i.spec.OnConflict = ast.OnConflictSpec{Kind: ast.ConflictDoNothing, Target: &index}
	return i
}

// OnConflictUpdate updates the existing row instead, on a conflict with
// the named unique index (Primary for the primary key).
func (i Insert) OnConflictUpdate(index string) Insert {
	i.spec.OnConflict = ast.OnConflictSpec{Kind: ast.ConflictDoUpdate, Target: &index}
	return i
}

// Update assigns a column in the conflict update. Without
// OnConflictUpdate before it, it changes nothing.
func (i Insert) Update(column string, value any) Insert {
	if i.spec.OnConflict.Kind == ast.ConflictDoUpdate {
		i.spec.OnConflict.Set = appended(i.spec.OnConflict.Set, ast.Assign{Column: column, Value: node(value)})
	}
	return i
}

// UpdateExcluded takes the proposed values for these columns in the
// conflict update.
func (i Insert) UpdateExcluded(columns ...string) Insert {
	for _, c := range columns {
		i = i.Update(c, Excluded(c))
	}
	return i
}

// UpdateWhere updates only when this holds for the existing row.
func (i Insert) UpdateWhere(condition any) Insert {
	if i.spec.OnConflict.Kind == ast.ConflictDoUpdate {
		i.spec.OnConflict.Filter = node(condition)
	}
	return i
}

func (i Insert) Returning(columns ...string) Insert {
	i.spec.Returning = appended(i.spec.Returning, selectColumns(columns, false)...)
	return i
}

func (i Insert) ReturningExpr(name string, expr any) Insert {
	i.spec.Returning = appended(i.spec.Returning, ast.Select{Name: name, Expr: node(expr)})
	return i
}

// ReturningAll returns every column of each row, as SQL's RETURNING *.
func (i Insert) ReturningAll() Insert {
	i.spec.Returning = allColumns
	return i
}

// TableUpdate is a table named by UpdateTable before a way in is chosen.
//
// Cannot be assigned or executed until an access method is selected
// (Key, Keys, Range, Index, IndexRanges, Whole, or Planned).
type TableUpdate struct {
	table string
	alias *string
}

func (t TableUpdate) Alias(alias string) TableUpdate {
	t.alias = &alias
	return t
}

func (t TableUpdate) tableQuery() TableQuery {
	return TableQuery{table: t.table, alias: t.alias}
}

func (t TableUpdate) Key(key ...any) Update {
	return UpdateRows(t.tableQuery().Key(key...))
}

func (t TableUpdate) Keys(keys ...[]any) Update {
	return UpdateRows(t.tableQuery().Keys(keys...))
}

func (t TableUpdate) Range(r KeyRange) Update {
	return UpdateRows(t.tableQuery().Range(r))
}

func (t TableUpdate) Index(index string, r KeyRange) Update {
	return UpdateRows(t.tableQuery().Index(index, r))
}

func (t TableUpdate) IndexRanges(index string, ranges ...KeyRange) Update {
	return UpdateRows(t.tableQuery().IndexRanges(index, ranges...))
}

func (t TableUpdate) Whole() Update {
	return UpdateRows(t.tableQuery().Whole())
}

func (t TableUpdate) Planned() Update {
	return UpdateRows(t.tableQuery().Planned())
}

// Update changes the rows a query finds. The query's table is the one
// updated; its joins only help choose rows and supply values.
type Update struct{ spec ast.UpdateSpec }

// Spec is the plain data the wire carries.
func (u Update) Spec() ast.UpdateSpec { return u.spec }

// UpdateTable starts an update against name. Choose a way in (Key, Keys,
// Range, Index, IndexRanges, Whole, or Planned) to obtain an Update.
func UpdateTable(name string) TableUpdate { return TableUpdate{table: name} }

// UpdateRows is the rows the query finds.
func UpdateRows(rows Query) Update { return Update{ast.UpdateSpec{Rows: rows.spec}} }

func (u Update) Key(key ...any) Update {
	u.spec.Rows = Query{u.spec.Rows}.Key(key...).spec
	return u
}

func (u Update) Range(r KeyRange) Update {
	u.spec.Rows = Query{u.spec.Rows}.Range(r).spec
	return u
}

func (u Update) Index(index string, r KeyRange) Update {
	u.spec.Rows = Query{u.spec.Rows}.Index(index, r).spec
	return u
}

func (u Update) Filter(condition any) Update {
	u.spec.Rows = Query{u.spec.Rows}.Filter(condition).spec
	return u
}

func (u Update) Set(column string, value any) Update {
	u.spec.Set = appended(u.spec.Set, ast.Assign{Column: column, Value: node(value)})
	return u
}

func (u Update) Returning(columns ...string) Update {
	u.spec.Returning = appended(u.spec.Returning, selectColumns(columns, true)...)
	return u
}

func (u Update) ReturningExpr(name string, expr any) Update {
	u.spec.Returning = appended(u.spec.Returning, ast.Select{Name: name, Expr: node(expr)})
	return u
}

func (u Update) ReturningAll() Update {
	u.spec.Returning = allColumns
	return u
}

// TableDelete is a table named by DeleteFrom before a way in is chosen.
//
// Cannot be filtered or executed until an access method is selected
// (Key, Keys, Range, Index, IndexRanges, Whole, or Planned).
type TableDelete struct {
	table string
	alias *string
}

func (t TableDelete) Alias(alias string) TableDelete {
	t.alias = &alias
	return t
}

func (t TableDelete) tableQuery() TableQuery {
	return TableQuery{table: t.table, alias: t.alias}
}

func (t TableDelete) Key(key ...any) Delete {
	return DeleteRows(t.tableQuery().Key(key...))
}

func (t TableDelete) Keys(keys ...[]any) Delete {
	return DeleteRows(t.tableQuery().Keys(keys...))
}

func (t TableDelete) Range(r KeyRange) Delete {
	return DeleteRows(t.tableQuery().Range(r))
}

func (t TableDelete) Index(index string, r KeyRange) Delete {
	return DeleteRows(t.tableQuery().Index(index, r))
}

func (t TableDelete) IndexRanges(index string, ranges ...KeyRange) Delete {
	return DeleteRows(t.tableQuery().IndexRanges(index, ranges...))
}

func (t TableDelete) Whole() Delete {
	return DeleteRows(t.tableQuery().Whole())
}

func (t TableDelete) Planned() Delete {
	return DeleteRows(t.tableQuery().Planned())
}

// Delete removes the rows a query finds from the query's table.
type Delete struct{ spec ast.DeleteSpec }

// Spec is the plain data the wire carries.
func (d Delete) Spec() ast.DeleteSpec { return d.spec }

// DeleteFrom starts a delete against table. Choose a way in (Key, Keys,
// Range, Index, IndexRanges, Whole, or Planned) to obtain a Delete.
func DeleteFrom(table string) TableDelete { return TableDelete{table: table} }

// DeleteRows is the rows the query finds.
func DeleteRows(rows Query) Delete { return Delete{ast.DeleteSpec{Rows: rows.spec}} }

func (d Delete) Key(key ...any) Delete {
	d.spec.Rows = Query{d.spec.Rows}.Key(key...).spec
	return d
}

func (d Delete) Range(r KeyRange) Delete {
	d.spec.Rows = Query{d.spec.Rows}.Range(r).spec
	return d
}

func (d Delete) Index(index string, r KeyRange) Delete {
	d.spec.Rows = Query{d.spec.Rows}.Index(index, r).spec
	return d
}

func (d Delete) Filter(condition any) Delete {
	d.spec.Rows = Query{d.spec.Rows}.Filter(condition).spec
	return d
}

func (d Delete) Returning(columns ...string) Delete {
	d.spec.Returning = appended(d.spec.Returning, selectColumns(columns, false)...)
	return d
}

func (d Delete) ReturningExpr(name string, expr any) Delete {
	d.spec.Returning = appended(d.spec.Returning, ast.Select{Name: name, Expr: node(expr)})
	return d
}

func (d Delete) ReturningAll() Delete {
	d.spec.Returning = allColumns
	return d
}

// ----------------------------------------------------------------- schema

// ColumnDef is a column that cannot be NULL and has no default, until
// told otherwise.
type ColumnDef struct{ spec ast.ColumnSpec }

// Spec is the plain data the wire carries.
func (c ColumnDef) Spec() ast.ColumnSpec { return c.spec }

func NewColumn(name string, t Type) ColumnDef { return ColumnDef{ast.ColumnSpec{Name: name, Type: t}} }

func (c ColumnDef) Nullable() ColumnDef {
	c.spec.Nullable = true
	return c
}

// Default is what an insert that leaves the column out stores: a
// constant, or an expression evaluated per row.
func (c ColumnDef) Default(value any) ColumnDef {
	c.spec.Default = node(value)
	return c
}

func (c ColumnDef) DefaultNow() ColumnDef        { return c.Default(Now()) }
func (c ColumnDef) DefaultRandomUUID() ColumnDef { return c.Default(Call(ast.FuncRandomUUID)) }

// AutoIncrement makes an integer column that numbers rows.
func (c ColumnDef) AutoIncrement() ColumnDef {
	c.spec.AutoIncrement = true
	return c
}

// KeepStart keeps the first bytes bytes of a large value in its row, for
// a text or bytes column (at most 1,024): Left, and Substr or SubstrBytes
// from the start, are then answered from the row when what they ask for
// lies within those bytes. It is given when the column is created; the
// row grows by as much.
func (c ColumnDef) KeepStart(bytes uint32) ColumnDef {
	c.spec.KeepStart = bytes
	return c
}

// IndexDef is an index of a table.
type IndexDef struct{ spec ast.IndexSpec }

// Spec is the plain data the wire carries.
func (i IndexDef) Spec() ast.IndexSpec { return i.spec }

func NewIndex(name string) IndexDef { return IndexDef{ast.IndexSpec{Name: name}} }

func (i IndexDef) key(k ast.IndexKey) IndexDef {
	i.spec.Keys = appended(i.spec.Keys, k)
	return i
}

// On adds plain columns as keys, ascending.
func (i IndexDef) On(columns ...string) IndexDef {
	for _, c := range columns {
		i = i.key(ast.IndexKey{Expr: Col(c).node})
	}
	return i
}

// OnExpr adds an expression as a key.
func (i IndexDef) OnExpr(expr any) IndexDef { return i.key(ast.IndexKey{Expr: node(expr)}) }

// OnDesc adds a column as a key, descending.
func (i IndexDef) OnDesc(column string) IndexDef {
	return i.key(ast.IndexKey{Expr: Col(column).node, Desc: true})
}

// OnEach adds a list-valued expression as a key, indexing the row once
// under each distinct item.
func (i IndexDef) OnEach(expr any) IndexDef { return i.key(ast.IndexKey{Expr: node(expr), Each: true}) }

func (i IndexDef) Unique() IndexDef {
	i.spec.Unique = true
	return i
}

// Filter makes the index partial: only rows for which this is true.
func (i IndexDef) Filter(condition any) IndexDef {
	i.spec.Filter = node(condition)
	return i
}

// Field is one field of a full-text index: a text expression and the
// weight a match in it counts for.
func Field(expr any, weight float64) ast.TextField {
	return ast.TextField{Expr: node(expr), Weight: weight}
}

// FullText makes this a full-text index over the given fields.
func (i IndexDef) FullText(config TextConfig, fields ...ast.TextField) IndexDef {
	i.spec.Summary = nil
	i.spec.TextConfig = &config
	i.spec.TextFields = appended([]ast.TextField(nil), fields...)
	return i
}

// Total is one total of a summary index: the name its groups' rows give
// it, and the aggregate it keeps, Count(), Count().Filter(..), Sum(x),
// Min(x) or Max(x).
func Total(name string, aggregate any) ast.Total {
	return ast.Total{Name: name, Expr: node(aggregate)}
}

// Summary makes this a summary index: one entry per distinct value of its
// keys (a group), holding totals of the rows under it that pass its
// filter, kept by every write. A query that names it reads one row per
// group, whose columns are the keys under names, then each total under
// its own name:
//
//	NewIndex("orders_by_customer").
//		On("customer").
//		Summary([]string{"customer"},
//			Total("count", Count()),
//			Total("unpaid", Count().Filter(Col("paid").Eq(false))),
//			Total("total", Sum(Col("amount"))))
func (i IndexDef) Summary(names []string, totals ...ast.Total) IndexDef {
	summary := &ast.Summary{}
	if len(names) > 0 {
		summary.Names = appended([]string(nil), names...)
	}
	if len(totals) > 0 {
		summary.Totals = appended([]ast.Total(nil), totals...)
	}
	i.spec.TextConfig, i.spec.TextFields = nil, nil
	i.spec.Summary = summary
	return i
}

// TableDef is a table's definition.
type TableDef struct{ spec ast.TableSpec }

// Spec is the plain data the wire carries.
func (t TableDef) Spec() ast.TableSpec { return t.spec }

func NewTable(name string) TableDef { return TableDef{ast.TableSpec{Name: name}} }

func (t TableDef) Column(c ColumnDef) TableDef {
	t.spec.Columns = appended(t.spec.Columns, c.spec)
	return t
}

func (t TableDef) PrimaryKey(columns ...string) TableDef {
	t.spec.PrimaryKey = appended([]string(nil), columns...)
	return t
}

func (t TableDef) Index(i IndexDef) TableDef {
	t.spec.Indexes = appended(t.spec.Indexes, i.spec)
	return t
}

// Unique is a unique index over plain columns.
func (t TableDef) Unique(name string, columns ...string) TableDef {
	return t.Index(NewIndex(name).On(columns...).Unique())
}

// ForeignKey is a foreign key to the parent's primary key, named
// <table>_<column>_fkey.
func (t TableDef) ForeignKey(columns []string, refTable string, onDelete OnDelete) TableDef {
	return t.ForeignKeyTo(columns, refTable, nil, onDelete)
}

// ForeignKeyTo is a foreign key to columns other than the primary key:
// they must be the columns of a unique index of refTable.
func (t TableDef) ForeignKeyTo(columns []string, refTable string, refColumns []string, onDelete OnDelete) TableDef {
	key := ast.ForeignKey{
		Name:       t.spec.Name + "_" + strings.Join(columns, "_") + "_fkey",
		Columns:    appended([]string(nil), columns...),
		RefTable:   refTable,
		RefColumns: appended([]string(nil), refColumns...),
		OnDelete:   onDelete,
	}
	if len(refColumns) == 0 {
		key.RefColumns = nil
	}
	t.spec.ForeignKeys = appended(t.spec.ForeignKeys, key)
	return t
}

// Check refuses a row when this is false. NULL passes, as in SQL.
func (t TableDef) Check(name string, expr any) TableDef {
	t.spec.Checks = appended(t.spec.Checks, ast.Check{Name: name, Expr: node(expr)})
	return t
}

// Volatile makes a table whose rows need not survive a crash or a restart.
func (t TableDef) Volatile() TableDef {
	t.spec.Volatile = true
	return t
}
