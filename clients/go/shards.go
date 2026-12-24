package database

import (
	"bytes"
	"context"
	"encoding/hex"
	"fmt"
	"math"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"unicode/utf8"

	"github.com/hoiekim/database/clients/go/ast"
)

// A sharded database, as this client sees it: one database, whose
// statements the client sends each to the shard that has its rows.
//
// A connection that names the database itself reaches a server that
// answers for all of it, at the price of that server sending each
// statement on. So a client whose greeting says the database is sharded
// asks once for its map, which says how many shards there are and which
// columns of each table decide a row's shard, and from then on sends a
// statement that names those columns straight to its shard: it then
// costs what it costs on any database. Whatever names no one shard still
// goes to the database itself (docs/PROTOCOL.md, "A client that sends
// statements to the shards"). A transaction is begun on each shard a
// statement of it comes to, and its statements go straight to their
// shards too (across, below).
//
// A shard sent a statement for rows that are not its own refuses it with
// CodeWrongShard, having run nothing: the map changed, as a split changes
// it. The client reads the map again, and the statement goes to the
// database itself that once.

// shardedSuffix ends the server's name in the answer to a greeting that
// named a sharded database.
const shardedSuffix = " (sharded)"

// shardName is the name of shard n of a database, as a connection to the
// shard names it.
func shardName(database string, n uint32) string {
	return fmt.Sprintf("%s--%d", database, n)
}

// shardHash is the hash of a shard key, over the bytes its values have on
// the wire: FNV-1a, then mixed, so that keys that differ only in their
// last byte (numbers in a row) do not share their low bits.
func shardHash(key []byte) uint32 {
	h := uint32(0x811c9dc5)
	for _, b := range key {
		h = (h ^ uint32(b)) * 0x01000193
	}
	h ^= h >> 16
	h *= 0x85ebca6b
	h ^= h >> 13
	h *= 0xc2b2ae35
	return h ^ h>>16
}

// holds is whether the shard of this number, which holds the keys whose
// hash ends in the low bits bits of its number, holds a key of this hash.
func holds(number uint32, bits uint8, hash uint32) bool {
	return hash&lowBits(bits) == number&lowBits(bits)
}

func lowBits(bits uint8) uint32 {
	if bits >= 32 {
		return math.MaxUint32
	}
	return 1<<bits - 1
}

// shardOf is the shard that holds a key of this hash, among shards that
// each hold the low bits[n] bits of their number n.
func shardOf(bits []uint8, hash uint32) (uint32, bool) {
	for n, b := range bits {
		if holds(uint32(n), b, hash) {
			return uint32(n), true
		}
	}
	return 0, false
}

// valueBytes is a value as the wire has it, if it can be written.
func valueBytes(v any) (out []byte, ok bool) {
	defer func() {
		if p := recover(); p != nil {
			if _, isEncode := p.(encodeError); !isEncode {
				panic(p)
			}
			out, ok = nil, false
		}
	}()
	w := &writer{}
	putValue(w, v)
	return w.buf, true
}

// stored is the bytes a value given for a column of a shard key is hashed
// as, if it is a value of the column's own type. Any other is for the
// server to make of what it can, and no client can say which shard it
// falls in.
func stored(t ast.Type, v any) ([]byte, bool) {
	var tags []uint8
	switch t.Tag {
	case ast.TagBool:
		tags = []uint8{tagFalse, tagTrue}
	case ast.TagInt:
		tags = []uint8{tagInt}
	case ast.TagText:
		tags = []uint8{tagText}
	case ast.TagBytes:
		tags = []uint8{tagBytes}
	case ast.TagUUID:
		tags = []uint8{tagUUID}
	case ast.TagTimestamp:
		tags = []uint8{tagTimestamp}
	case ast.TagDate:
		tags = []uint8{tagDate}
	default:
		return nil, false
	}
	b, ok := valueBytes(v)
	if !ok || len(b) == 0 || !slices.Contains(tags, b[0]) {
		return nil, false
	}
	return b, true
}

// typedColumn is a column of a table, with its type.
type typedColumn struct {
	name string
	typ  ast.Type
}

// split is how one table of a sharded database is split.
type split struct {
	// key is the columns of its shard key, the first of its primary key:
	// none for a reference table, which every shard holds whole.
	key []typedColumn
	// leading is its indexes whose first columns are the shard key's.
	leading []string
	// columns is all its columns.
	columns []typedColumn
}

// typeOf is the type of the table's column of this name, if it has one.
func (s split) typeOf(name string) (ast.Type, bool) {
	for _, c := range s.columns {
		if c.name == name {
			return c.typ, true
		}
	}
	return ast.Type{}, false
}

// shardMap is a sharded database's shard map: its shards, and how each of
// its tables is split.
type shardMap struct {
	// version is one more with each change of the tables' keys or of the
	// shards.
	version uint64
	// bits is, for each shard by its number, how many low bits of a
	// key's hash say that the key is its own.
	bits   []uint8
	tables map[string]split
}

// lines is text's lines, each ended by a line feed (and a carriage return
// before it is not part of the line), the last perhaps by nothing.
func lines(text string) []string {
	if text == "" {
		return nil
	}
	out := strings.Split(strings.TrimSuffix(text, "\n"), "\n")
	for i, line := range out {
		out[i] = strings.TrimSuffix(line, "\r")
	}
	return out
}

// parseShardMap reads the answer to a request for the shard map, and takes
// from the tables' definitions what the map needs of them: a line `map
// <version>`, a line `shards <bits>,<bits>,...`, and for each table a line
// `table <columns of its shard key> <its name, in hexadecimal>`.
func parseShardMap(text string, tables []ast.TableSpec) (*shardMap, error) {
	bad := dbError(CodeInvalidRequest, "the shard map is not one this client can read")
	m := &shardMap{tables: map[string]split{}}
	for _, line := range lines(text) {
		word, rest, found := strings.Cut(line, " ")
		if !found {
			return nil, bad
		}
		switch word {
		case "map":
			version, err := strconv.ParseUint(rest, 10, 64)
			if err != nil {
				return nil, bad
			}
			m.version = version
		case "shards":
			var bits []uint8
			for _, field := range strings.Split(rest, ",") {
				b, err := strconv.ParseUint(field, 10, 8)
				if err != nil {
					return nil, bad
				}
				bits = append(bits, uint8(b))
			}
			m.bits = bits
		case "table":
			keyText, nameText, found := strings.Cut(rest, " ")
			if !found {
				return nil, bad
			}
			key, err := strconv.ParseUint(keyText, 10, 64)
			if err != nil {
				return nil, bad
			}
			name, err := hex.DecodeString(nameText)
			if err != nil || !utf8.Valid(name) {
				return nil, bad
			}
			// A table the definitions do not hold was dropped, or made,
			// between the two answers: it is found when the map is read
			// again.
			at := slices.IndexFunc(tables, func(def ast.TableSpec) bool { return def.Name == string(name) })
			if at < 0 {
				continue
			}
			def := tables[at]
			columns := def.PrimaryKey
			if key < uint64(len(columns)) {
				columns = columns[:key]
			}
			s := split{}
			for _, column := range columns {
				c := def.Column(column)
				if c == nil {
					return nil, bad
				}
				s.key = append(s.key, typedColumn{column, c.Type})
			}
			for _, index := range def.Indexes {
				ordered := index.TextConfig == nil && index.Summary == nil
				if !ordered || uint64(len(index.Keys)) < key {
					continue
				}
				leads := true
				for i, column := range columns {
					c, isColumn := index.Keys[i].Expr.(ast.Column)
					if index.Keys[i].Each || !isColumn || c.Table != nil || c.Name != column {
						leads = false
						break
					}
				}
				if leads {
					s.leading = append(s.leading, index.Name)
				}
			}
			for _, column := range def.Columns {
				s.columns = append(s.columns, typedColumn{column.Name, column.Type})
			}
			m.tables[string(name)] = s
		default:
			// What a later version says, and this one does not need.
		}
	}
	if len(m.bits) == 0 {
		return nil, bad
	}
	return m, nil
}

// route is where a statement of a sharded database is to run: on any one
// shard where it reads reference tables alone, or no table; on the shards
// of on, which hold every row it names; or, where every is set, on every
// shard, since it does not say which rows it is for by their shard key,
// or it writes a reference table.
type route struct {
	every bool
	on    []uint32
}

var (
	anywhere   = route{}
	everywhere = route{every: true}
)

func (r route) isAny() bool { return !r.every && len(r.on) == 0 }

// onShards is the route of a statement for the rows these shards hold.
func onShards(shards []uint32) route {
	on := slices.Clone(shards)
	slices.Sort(on)
	return route{on: slices.Compact(on)}
}

// with is where two statements of a batch run together, or a statement
// and a query inside it.
func (r route) with(other route) route {
	switch {
	case r.isAny():
		return other
	case other.isAny():
		return r
	case r.every || other.every:
		return everywhere
	}
	return onShards(append(slices.Clone(r.on), other.on...))
}

// one is the one shard a statement is for, if it is for one.
func (r route) one() (uint32, bool) {
	if !r.every && len(r.on) == 1 {
		return r.on[0], true
	}
	return 0, false
}

// shardOf is the shard that holds the rows whose shard key has these
// bytes.
func (m *shardMap) shardOf(key []byte) (uint32, bool) { return shardOf(m.bits, shardHash(key)) }

// known is the value an expression gives without a row: one written in
// the statement, or the one given for a parameter.
func known(e ast.Node, params []any) (any, bool) {
	switch x := e.(type) {
	case ast.Lit:
		return x.Value, true
	case ast.Param:
		if uint64(x.N) < uint64(len(params)) {
			return params[x.N], true
		}
	}
	return nil, false
}

// given is the bytes of the values the first of exprs give the columns of
// a shard key.
func given(s split, exprs []ast.Node, params []any) ([]byte, bool) {
	if len(exprs) < len(s.key) {
		return nil, false
	}
	var key []byte
	for i, column := range s.key {
		value, ok := known(exprs[i], params)
		if !ok {
			return nil, false
		}
		b, ok := stored(column.typ, value)
		if !ok {
			return nil, false
		}
		key = append(key, b...)
	}
	return key, true
}

// bounded is whether a bound is a key, and not the end of all keys.
func bounded(b ast.BoundSpec) bool { return b.Kind == ast.Included || b.Kind == ast.ExcludedBound }

// ranges is the ranges a way into a table reads, where they are ranges
// of keys that begin with the shard key: of its primary key, or of an
// index that begins with the shard key.
func (s split) ranges(access ast.Access) ([]ast.KeyRangeSpec, bool) {
	switch a := access.(type) {
	case ast.Primary:
		return a.Ranges, true
	case ast.Index:
		if slices.Contains(s.leading, a.Index) {
			return a.Ranges, true
		}
	}
	// Nil is every row by its primary key, which fixes no key.
	return nil, false
}

// fixed is the shard a run of keys falls in, if the range says so: its
// bounds begin with the same values for every column of the shard key,
// each given as it is or as a parameter.
func (m *shardMap) fixed(s split, r ast.KeyRangeSpec, params []any) (uint32, bool) {
	if !bounded(r.Lower) || !bounded(r.Upper) {
		return 0, false
	}
	key, ok := given(s, r.Lower.Values, params)
	if !ok {
		return 0, false
	}
	if upper, ok := given(s, r.Upper.Values, params); !ok || !bytes.Equal(upper, key) {
		return 0, false
	}
	return m.shardOf(key)
}

// ofQuery is where the rows one query reads are, by its way in.
func (m *shardMap) ofQuery(q ast.QuerySpec, params []any) route {
	if q.Table == "" {
		return anywhere
	}
	s, found := m.tables[q.Table]
	if !found {
		return everywhere
	}
	if len(s.key) == 0 {
		return anywhere
	}
	if unnamed(q.Access) {
		key, ok := keyedByFilter(q, s, params)
		if !ok {
			return everywhere
		}
		n, ok := m.shardOf(key)
		if !ok {
			return everywhere
		}
		return onShards([]uint32{n})
	}
	ranges, ok := s.ranges(q.Access)
	if !ok || len(ranges) == 0 {
		return everywhere
	}
	shards := make([]uint32, 0, len(ranges))
	for _, r := range ranges {
		n, ok := m.fixed(s, r, params)
		if !ok {
			return everywhere
		}
		shards = append(shards, n)
	}
	return onShards(shards)
}

// unnamed is whether a way into a table names none: every row by its
// primary key, as Planned has it, for which the server may read a range
// that answers the same.
func unnamed(access ast.Access) bool {
	switch a := access.(type) {
	case nil:
		return true
	case ast.Primary:
		return !a.Reverse && len(a.Ranges) == 1 && a.Ranges[0].Lower.Kind == ast.Unbounded && a.Ranges[0].Upper.Kind == ast.Unbounded
	}
	return false
}

// fits is whether a value compared with a column of this type is NULL, a
// value of the column's own type, or a float for a float column: one the
// comparison takes as it is.
func fits(t ast.Type, v any) bool {
	b, ok := valueBytes(v)
	switch {
	case !ok:
		return false
	case b[0] == tagNull:
		return true
	case t.Tag == ast.TagFloat:
		return b[0] == tagFloat
	}
	_, ok = stored(t, v)
	return ok
}

// keyedByFilter is the bytes of the shard key a query names by its filter
// alone, where it names no way in: its filter is a comparison, or an and
// of comparisons, each of a column of its table with a value of that
// column's own type, written out or given as a parameter, and some say
// each column of the shard key = one value. Such a filter fails on no row,
// so the rows of other shards, which it would leave out, are not read for
// it. A query that joins is left to every shard.
func keyedByFilter(q ast.QuerySpec, s split, params []any) ([]byte, bool) {
	if len(s.key) == 0 || !unnamed(q.Access) || len(q.Joins) > 0 || q.Unnest != nil || q.Filter == nil {
		return nil, false
	}
	var conds []ast.Node
	all := []ast.Node{q.Filter}
	for len(all) > 0 {
		e := all[len(all)-1]
		all = all[:len(all)-1]
		if and, isAnd := e.(ast.And); isAnd {
			all = append(all, and.Parts...)
		} else {
			conds = append(conds, e)
		}
	}
	// A column of this table only, not one of a query it is inside.
	own := func(e ast.Node) (string, bool) {
		c, isColumn := e.(ast.Column)
		if !isColumn || c.Table != nil && *c.Table != q.Table && (q.Alias == nil || *c.Table != *q.Alias) {
			return "", false
		}
		return c.Name, true
	}
	// Each condition, as the column it compares, whether it says the
	// column is equal to the value, and the value.
	type comparison struct {
		equal  bool
		column string
		value  any
	}
	compared := make([]comparison, 0, len(conds))
	for _, cond := range conds {
		var c comparison
		switch x := cond.(type) {
		case ast.Cmp:
			left, leftOwn := own(x.Left)
			right, rightOwn := own(x.Right)
			var ok bool
			switch {
			case leftOwn && !rightOwn:
				c.column = left
				c.value, ok = known(x.Right, params)
			case rightOwn && !leftOwn:
				c.column = right
				c.value, ok = known(x.Left, params)
			}
			if !ok {
				return nil, false
			}
			c.equal = x.Op == ast.CmpEq || x.Op == ast.CmpIsNotDistinctFrom
		case ast.IsNull:
			column, ok := own(x.Expr)
			if !ok {
				return nil, false
			}
			c.column = column
		default:
			return nil, false
		}
		typ, found := s.typeOf(c.column)
		if !found || !fits(typ, c.value) {
			return nil, false
		}
		compared = append(compared, c)
	}
	var key []byte
	for _, column := range s.key {
		at := slices.IndexFunc(compared, func(c comparison) bool { return c.equal && c.column == column.name })
		if at < 0 {
			return nil, false
		}
		b, ok := stored(column.typ, compared[at].value)
		if !ok {
			return nil, false
		}
		key = append(key, b...)
	}
	return key, true
}

// route is where a statement is to run. A statement that names its shard
// by the key of the rows it is for, with every query inside it either on
// a reference table or on the same shard by its own key, runs there and
// costs what it costs on any database. Anything else is for a server that
// answers for the whole database to take apart.
func (m *shardMap) route(req request, params []any) route {
	switch s := req.spec.(type) {
	case preparedRun:
		return m.route(s.statement, s.params)
	case []batchItem:
		r := anywhere
		for _, item := range s {
			r = r.with(m.route(item.statement, nil))
		}
		return r
	case ast.QuerySpec:
		return m.withInner(m.ofQuery(s, params), s, params)
	case ast.UpdateSpec:
		return m.withInner(m.written(s.Rows, params), s, params)
	case ast.DeleteSpec:
		return m.withInner(m.written(s.Rows, params), s, params)
	case ast.InsertSpec:
		return m.withInner(m.inserted(s, params), s, params)
	}
	switch req.tag {
	case reqDescribe, reqNow, reqPing:
		return anywhere
	}
	return everywhere
}

// written is where an update or a delete of these rows runs: a reference
// table is written on every shard.
func (m *shardMap) written(rows ast.QuerySpec, params []any) route {
	if r := m.ofQuery(rows, params); !r.isAny() {
		return r
	}
	return everywhere
}

func (m *shardMap) inserted(ins ast.InsertSpec, params []any) route {
	shards, ok := m.rowsOf(ins, params)
	if !ok || len(shards) == 0 {
		return everywhere
	}
	return onShards(shards)
}

// rowsOf is the shard each row of an insert into a table that is split
// falls in, if every row gives its shard key: each column of it as a value
// of the column's type, written out or as a parameter.
func (m *shardMap) rowsOf(ins ast.InsertSpec, params []any) ([]uint32, bool) {
	s, found := m.tables[ins.Table]
	if !found || len(s.key) == 0 || ins.Query != nil {
		return nil, false
	}
	places := make([]int, len(s.key))
	for i, column := range s.key {
		if places[i] = slices.Index(ins.Columns, column.name); places[i] < 0 {
			return nil, false
		}
	}
	shards := make([]uint32, 0, len(ins.Rows))
	for _, row := range ins.Rows {
		var key []byte
		for i, at := range places {
			if at >= len(row) {
				return nil, false
			}
			value, ok := known(row[at], params)
			if !ok {
				return nil, false
			}
			b, ok := stored(s.key[i].typ, value)
			if !ok {
				return nil, false
			}
			key = append(key, b...)
		}
		n, ok := m.shardOf(key)
		if !ok {
			return nil, false
		}
		shards = append(shards, n)
	}
	return shards, true
}

// withInner is r, held to the queries inside the statement: each must be
// on a reference table, on the one shard the statement is for, or on the
// shard of the statement's own row, whichever that is.
func (m *shardMap) withInner(r route, statement any, params []any) route {
	var own *ast.QuerySpec
	switch s := statement.(type) {
	case ast.QuerySpec:
		own = &s
	case ast.UpdateSpec:
		own = &s.Rows
	case ast.DeleteSpec:
		own = &s.Rows
	}
	// Every other table the statement reads: a column of the statement's
	// own table is known for one only if none of these has a column of
	// its name.
	var others []string
	innerQueries(statement, func(q ast.QuerySpec) { others = append(others, q.Table) })
	all := r
	innerQueries(statement, func(q ast.QuerySpec) {
		inner := m.ofQuery(q, params)
		if inner.every && own != nil && m.follows(q, *own, others) {
			inner = anywhere
		}
		all = all.with(inner)
	})
	return all
}

// sameType is whether two types are one.
func sameType(a, b ast.Type) bool {
	if a.Tag != b.Tag || a.Precision != b.Precision || a.Scale != b.Scale || (a.Of == nil) != (b.Of == nil) {
		return false
	}
	return a.Of == nil || sameType(*a.Of, *b.Of)
}

// follows is whether the rows inner reads are in the shard of the row of
// own it is read for: both tables are split by keys of the same types, and
// inner names its shard key by the columns of own's shard key, in order.
// A join on the shard key is this.
func (m *shardMap) follows(inner, own ast.QuerySpec, others []string) bool {
	theirs, found := m.tables[inner.Table]
	ours, foundOurs := m.tables[own.Table]
	if !found || !foundOurs || len(theirs.key) == 0 || len(theirs.key) != len(ours.key) {
		return false
	}
	for i := range theirs.key {
		if !sameType(theirs.key[i].typ, ours.key[i].typ) {
			return false
		}
	}
	ranges, ok := theirs.ranges(inner.Access)
	if !ok || len(ranges) == 0 {
		return false
	}
	ownName := own.Table
	if own.Alias != nil {
		ownName = *own.Alias
	}
	// A column of the statement's own table, and of no other it reads:
	// the bounds of a query inside it are worked out for each of its
	// rows, before any row of the query's own is read.
	ofOwn := func(e ast.Node, column string) bool {
		c, isColumn := e.(ast.Column)
		if !isColumn || c.Name != column {
			return false
		}
		if c.Table != nil {
			return *c.Table == ownName
		}
		for _, other := range others {
			if other == inner.Table {
				continue
			}
			s, found := m.tables[other]
			if !found {
				return false
			}
			if _, has := s.typeOf(c.Name); has {
				return false
			}
		}
		return true
	}
	begins := func(b ast.BoundSpec) bool {
		if !bounded(b) || len(b.Values) < len(ours.key) {
			return false
		}
		for i, column := range ours.key {
			if !ofOwn(b.Values[i], column.name) {
				return false
			}
		}
		return true
	}
	for _, r := range ranges {
		if !begins(r.Lower) || !begins(r.Upper) {
			return false
		}
	}
	return true
}

// innerQueries calls f with every query inside a statement beside the one
// that names its rows: those it joins, and those in its expressions, at
// any depth.
func innerQueries(statement any, f func(ast.QuerySpec)) {
	selects := func(selects []ast.Select) {
		for _, s := range selects {
			inExpr(s.Expr, f)
		}
	}
	switch s := statement.(type) {
	case ast.QuerySpec:
		inside(s, f)
	case ast.UpdateSpec:
		inside(s.Rows, f)
		for _, assign := range s.Set {
			inExpr(assign.Value, f)
		}
		selects(s.Returning)
	case ast.DeleteSpec:
		inside(s.Rows, f)
		selects(s.Returning)
	case ast.InsertSpec:
		if s.Query == nil {
			for _, row := range s.Rows {
				for _, e := range row {
					inExpr(e, f)
				}
			}
		} else {
			f(*s.Query)
			inside(*s.Query, f)
		}
		if s.OnConflict.Kind == ast.ConflictDoUpdate {
			for _, assign := range s.OnConflict.Set {
				inExpr(assign.Value, f)
			}
			inExpr(s.OnConflict.Filter, f)
		}
		selects(s.Returning)
	}
}

// inside calls f with the queries inside a query: see innerQueries.
func inside(q ast.QuerySpec, f func(ast.QuerySpec)) {
	bounds := func(ranges []ast.KeyRangeSpec) {
		for _, r := range ranges {
			for _, b := range []ast.BoundSpec{r.Lower, r.Upper} {
				if bounded(b) {
					for _, e := range b.Values {
						inExpr(e, f)
					}
				}
			}
		}
	}
	switch a := q.Access.(type) {
	case ast.Primary:
		bounds(a.Ranges)
	case ast.Index:
		bounds(a.Ranges)
	case ast.Walk:
		for _, key := range a.Start {
			for _, e := range key {
				inExpr(e, f)
			}
		}
		inExpr(a.Prune, f)
		inExpr(a.Stop, f)
	case ast.Search:
		for _, e := range a.Prefix {
			inExpr(e, f)
		}
		inExpr(a.Query, f)
	}
	for _, join := range q.Joins {
		f(join.Query)
		inside(join.Query, f)
	}
	if q.Unnest != nil {
		inExpr(q.Unnest.Expr, f)
	}
	inExpr(q.Filter, f)
	for _, e := range q.GroupBy {
		inExpr(e, f)
	}
	inExpr(q.Having, f)
	for _, o := range q.OrderBy {
		inExpr(o.Expr, f)
	}
	for _, s := range q.Select {
		inExpr(s.Expr, f)
	}
}

// inExpr calls f with the queries in an expression, and inside them.
func inExpr(e ast.Node, f func(ast.QuerySpec)) {
	each := func(nodes ...ast.Node) {
		for _, n := range nodes {
			inExpr(n, f)
		}
	}
	switch x := e.(type) {
	case ast.Subquery:
		f(x.Query)
		inside(x.Query, f)
	case ast.Not:
		each(x.Expr)
	case ast.IsNull:
		each(x.Expr)
	case ast.Neg:
		each(x.Expr)
	case ast.Cast:
		each(x.Expr)
	case ast.And:
		each(x.Parts...)
	case ast.Or:
		each(x.Parts...)
	case ast.ListOf:
		each(x.Items...)
	case ast.Call:
		each(x.Args...)
	case ast.Cmp:
		each(x.Left, x.Right)
	case ast.Arith:
		each(x.Left, x.Right)
	case ast.In:
		each(x.Expr, x.List)
	case ast.Like:
		each(x.Expr, x.Pattern)
	case ast.Case:
		for _, b := range x.Branches {
			each(b.When, b.Then)
		}
		each(x.Otherwise)
	case ast.Agg:
		each(x.Arg, x.Filter)
	}
}

// ----------------------------------------------------------------- client

// shards is what a client keeps of the sharded database it is connected
// to.
type shards struct {
	// m is the map, once it has been read.
	m atomic.Pointer[shardMap]
	// reading is held while the map is read the first time, so that it is
	// read once.
	reading sync.Mutex

	mu sync.Mutex
	// pools are the connections to each shard the client has sent
	// something, by its number.
	pools map[uint32]*pool
	// next is which shard is next asked what any shard can answer.
	next atomic.Uint32
}

// read is the database's map, read through whole, the connections to the
// database itself, the first time it is asked for.
func (s *shards) read(ctx context.Context, whole *pool) (*shardMap, error) {
	if m := s.m.Load(); m != nil {
		return m, nil
	}
	s.reading.Lock()
	defer s.reading.Unlock()
	if m := s.m.Load(); m != nil {
		return m, nil
	}
	return s.readAgain(ctx, whole)
}

// readAgain reads the map, with Describe for the tables' columns and
// indexes: a shard has said that the one kept is old.
func (s *shards) readAgain(ctx context.Context, whole *pool) (*shardMap, error) {
	l, err := whole.acquire(ctx)
	if err != nil {
		return nil, err
	}
	defer l.release()
	text, err := l.conn.call(ctx, shardMapRequest())
	if err != nil {
		return nil, err
	}
	if text.tag != resText {
		return nil, unexpected("a request for the shard map")
	}
	described, err := l.conn.call(ctx, plain(reqDescribe))
	if err != nil {
		return nil, err
	}
	if described.tag != resTables {
		return nil, unexpected("describe")
	}
	m, err := parseShardMap(text.text, described.tables)
	if err != nil {
		return nil, err
	}
	s.m.Store(m)
	return m, nil
}

// shardFor is the shard a request can be sent straight to, if there is
// one: the one that holds every row it names, or any shard for what reads
// only tables that every shard holds whole.
func (s *shards) shardFor(m *shardMap, req request) (uint32, bool) {
	r := m.route(req, nil)
	if r.isAny() {
		return (s.next.Add(1) - 1) % uint32(len(m.bits)), true
	}
	return r.one()
}

// pool is the connections to shard n, made the first time they are asked
// for: with the database's own credentials, options and TLS.
func (s *shards) pool(config Config, n uint32) *pool {
	s.mu.Lock()
	defer s.mu.Unlock()
	p, made := s.pools[n]
	if !made {
		config.Database = shardName(config.Database, n)
		p = newPool(config)
		if s.pools == nil {
			s.pools = make(map[uint32]*pool)
		}
		s.pools[n] = p
	}
	return p
}

// clear closes the idle connections to the shards.
func (s *shards) clear() {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, p := range s.pools {
		p.clear()
	}
}

// onItsShard sends a statement or a batch of a sharded database outside a
// transaction straight to the shard that holds every row it names, by
// send on a connection to that shard. done is false where there is no
// such shard, or the database is not sharded, and the request then goes
// to the database itself. A shard that says the map this client keeps is
// old has run nothing: the map is read again, and the request goes to the
// database itself that once. Any other error is the caller's, as on any
// connection, and nothing is sent again.
func (c *Client) onItsShard(ctx context.Context, req request, send func(l *lease) error) (done bool, err error) {
	switch req.tag {
	case reqQuery, reqInsert, reqUpdate, reqDelete, reqPrepared, reqBatch:
	default:
		return false, nil
	}
	if !c.pool.sharded.Load() {
		return false, nil
	}
	m, err := c.shards.read(ctx, c.pool)
	if err != nil {
		return true, err
	}
	shard, found := c.shards.shardFor(m, req)
	if !found {
		return false, nil
	}
	l, err := c.shards.pool(c.pool.config, shard).acquire(ctx)
	if err != nil {
		return true, err
	}
	err = send(l)
	l.release()
	if !isCode(err, CodeWrongShard) {
		return true, err
	}
	if _, err := c.shards.readAgain(ctx, c.pool); err != nil {
		return true, err
	}
	return false, nil
}

// ------------------------------------------------------------ transactions

// across is a transaction of a sharded database: begun on each shard a
// statement of it comes to, with the one clock, and ended on all of them
// at once.
//
// A statement inside it names its shard, or reads tables every shard
// holds whole. A transaction that stays on one shard is that shard's, and
// commits there as on any database. One that came to several commits
// through the database's order: each shard seals its part (ends it
// without committing, keeping its requests), and a server that answers
// for the database has every shard run its part again at one place in
// the order, where each request must answer as it did.
type across struct {
	// whole is the connections to the database itself.
	whole      *pool
	shards     *shards
	kind       ast.TxnKind
	lockWaitMs uint64
	// time is what now() reads in it, once it has begun somewhere.
	time *int64
	// open is the shards it has begun on, each with the connection it
	// holds, in the order it came to them.
	open []openShard
	// tickets is the ticket each shard gave an optimistic transaction
	// when it began there, for its part once sealed: the seals go with
	// the commit that names them.
	tickets map[uint32][]byte
	// savepoints is the savepoints that stand, the oldest first: a shard
	// it comes to later is given them before anything else.
	savepoints []string
	// refused is whether it was refused a second shard, as its first
	// shard's only writer: it can only be ended, and nothing of it takes
	// effect.
	refused bool
	// failed is whether a statement of it failed: only a rollback is left.
	failed bool
}

// openShard is a shard a transaction across shards has begun on.
type openShard struct {
	shard uint32
	lease *lease
}

// each calls f for every shard at once, and gives what each came to:
// one request to each of several shards takes the time of the slowest,
// not of all.
func each(open []openShard, f func(i int, o openShard) error) []error {
	errs := make([]error, len(open))
	if len(open) == 1 {
		errs[0] = f(0, open[0])
		return errs
	}
	var wg sync.WaitGroup
	for i, o := range open {
		wg.Add(1)
		go func() {
			defer wg.Done()
			errs[i] = f(i, o)
		}()
	}
	wg.Wait()
	return errs
}

// firstOf is the first of errs that is not nil, or nil.
func firstOf(errs []error) error {
	for _, err := range errs {
		if err != nil {
			return err
		}
	}
	return nil
}

func failedBefore() *DbError {
	return dbError(CodeTransactionAborted, "an earlier statement failed: the transaction can only be rolled back")
}

func unexpectedOfShard(what string) *DbError {
	return dbError(CodeInternal, "a shard gave an unexpected answer to %s", what)
}

// spans is whether it has begun on more than one shard.
func (a *across) spans() bool { return len(a.open) > 1 }

// shardFor is the shard a request of the transaction is for.
func (a *across) shardFor(ctx context.Context, req request) (uint32, error) {
	if req.tag == reqDDL {
		return 0, dbError(CodeInvalidRequest, "the tables of a sharded database are changed outside a transaction")
	}
	m, err := a.shards.read(ctx, a.whole)
	if err != nil {
		return 0, err
	}
	r := m.route(req, nil)
	if r.isAny() {
		// What any shard answers alike, a shard it is on already does.
		if len(a.open) > 0 {
			return a.open[0].shard, nil
		}
		return (a.shards.next.Add(1) - 1) % uint32(len(m.bits)), nil
	}
	if shard, one := r.one(); one {
		return shard, nil
	}
	return 0, dbError(CodeInvalidRequest, "inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: this one is for several shards, or for all of them. Send it on its own, or in a batch")
}

// second refuses an exclusive transaction a second shard.
func (a *across) second() error {
	if a.kind == ast.TxnExclusive && len(a.open) > 0 {
		a.refused = true
		return dbError(CodeSeveralShards, "a transaction that is its shard's only writer is on one shard: this one has come to a second. Run it with Transaction, which runs beside other writers and may span shards")
	}
	return nil
}

// withBegin is whether the transaction is begun on shard with req, its
// first statement there, in one round trip: where it has not begun there
// yet, is not one that only reads, which goes on past a statement that
// failed, and has no savepoint the shard must be given first.
func (a *across) withBegin(shard uint32, req request) bool {
	switch req.tag {
	case reqQuery, reqInsert, reqUpdate, reqDelete, reqPrepared:
	default:
		return false
	}
	if a.kind == ast.TxnRead || len(a.savepoints) > 0 {
		return false
	}
	for _, o := range a.open {
		if o.shard == shard {
			return false
		}
	}
	return true
}

// beginWith begins the transaction on shard with its first statement
// there, and answers what the statement does. Whatever the answer, the
// shard holds the transaction from then on, unless the connection was
// lost.
func (a *across) beginWith(ctx context.Context, shard uint32, req request) (response, error) {
	if err := a.second(); err != nil {
		return response{}, err
	}
	p := a.shards.pool(a.whole.config, shard)
	l, err := p.acquire(ctx)
	if err != nil {
		return response{}, err
	}
	res, err := a.first(ctx, shard, l, req)
	if !isCode(err, CodeConnection) {
		return res, err
	}
	// As in on: the shard was let go where the connection was kept, and
	// what was sent on it was undone with it.
	p.clear()
	if l, err = p.acquire(ctx); err != nil {
		return response{}, err
	}
	return a.first(ctx, shard, l, req)
}

// first sends a shard the transaction's begin and its first statement
// there.
func (a *across) first(ctx context.Context, shard uint32, l *lease, statement request) (response, error) {
	var answers []response
	var err error
	if a.kind == ast.TxnOptimistic {
		answers, err = l.conn.callBatch(ctx, shardBeginWithRequest(a.time, &statement), 3)
	} else {
		var res response
		res, err = l.conn.call(ctx, beginWithRequest(a.kind, a.lockWaitMs, statement))
		answers = []response{res}
	}
	if isCode(err, CodeConnection) {
		// Lost, the connection took the transaction with it.
		l.release()
		return response{}, err
	}
	// Otherwise the shard holds it, to be ended.
	l.held = true
	a.open = append(a.open, openShard{shard, l})
	if err != nil {
		return response{}, err
	}
	if a.kind != ast.TxnOptimistic {
		return answers[0], nil
	}
	if err := a.begun(shard, answers); err != nil {
		return response{}, err
	}
	return answers[2], nil
}

// begun takes the time and the ticket a shard answered an optimistic
// transaction's beginning with.
func (a *across) begun(shard uint32, answers []response) error {
	if len(answers) < 2 || answers[0].tag != resTime || answers[1].tag != resChunk {
		return unexpectedOfShard("the beginning of a transaction")
	}
	a.time = &answers[0].micros
	if a.tickets == nil {
		a.tickets = map[uint32][]byte{}
	}
	a.tickets[shard] = answers[1].chunk
	return nil
}

// on is the transaction's connection to a shard, begun there if it has
// not been.
func (a *across) on(ctx context.Context, shard uint32) (*lease, error) {
	for _, o := range a.open {
		if o.shard == shard {
			return o.lease, nil
		}
	}
	if err := a.second(); err != nil {
		return nil, err
	}
	p := a.shards.pool(a.whole.config, shard)
	l, err := p.acquire(ctx)
	if err != nil {
		return nil, err
	}
	begin := func() error {
		if a.kind == ast.TxnOptimistic {
			answers, err := l.conn.callBatch(ctx, shardBeginWithRequest(a.time, nil), 2)
			if err != nil {
				return err
			}
			if err := a.begun(shard, answers); err != nil {
				return err
			}
		} else {
			res, err := l.conn.call(ctx, beginRequest(a.kind, a.lockWaitMs))
			if err != nil {
				return err
			}
			if res.tag != resOk {
				return unexpectedOfShard("the beginning of a transaction")
			}
		}
		l.held = true
		return nil
	}
	begun := func() error {
		err := begin()
		if isCode(err, CodeConnection) {
			// The shard's server closed the connection: the shard was let
			// go there, as a move does, and the connections kept to it
			// are no good. Nothing of the transaction was on it; it is
			// begun again on a new connection, which finds the shard
			// where it is now.
			l.release()
			p.clear()
			again, failed := p.acquire(ctx)
			if failed != nil {
				return failed
			}
			l = again
			err = begin()
		}
		if err != nil {
			return err
		}
		for _, name := range a.savepoints {
			if err := ok(l.conn.call(ctx, named(reqSavepoint, name))); err != nil {
				return err
			}
		}
		return nil
	}
	if err := begun(); err != nil {
		// Still held, the connection is closed, and the shard ends what
		// it began. (Released already where no new one could be had.)
		l.release()
		return nil, err
	}
	a.open = append(a.open, openShard{shard, l})
	return l, nil
}

// savepoint makes a savepoint, goes back to one or lets one go, by tag:
// on every shard the transaction has begun on.
func (a *across) savepoint(ctx context.Context, tag uint8, name string) error {
	if a.failed && tag != reqRollbackTo {
		return failedBefore()
	}
	if tag == reqSavepoint {
		a.savepoints = append(a.savepoints, name)
	} else {
		at := -1
		for i := len(a.savepoints) - 1; i >= 0; i-- {
			if a.savepoints[i] == name {
				at = i
				break
			}
		}
		if at < 0 {
			return dbError(CodeNotFound, "no savepoint %q", name)
		}
		if tag == reqRollbackTo {
			a.savepoints = a.savepoints[:at+1]
		} else {
			a.savepoints = a.savepoints[:at]
		}
	}
	errs := each(a.open, func(_ int, o openShard) error { return ok(o.lease.conn.call(ctx, named(tag, name))) })
	if err := firstOf(errs); err != nil {
		return err
	}
	// Every savepoint that stands was made before anything failed: back
	// at one, nothing has.
	if tag == reqRollbackTo {
		a.failed = false
	}
	return nil
}

func (a *across) call(ctx context.Context, req request) (response, error) {
	// After a statement that failed, only a rollback is left, to the
	// transaction's beginning or to a savepoint: as on one database,
	// where the server holds to it. Here a statement can fail before any
	// shard is sent it, and no shard knows.
	if a.failed {
		return response{}, failedBefore()
	}
	res, err := a.statement(ctx, req)
	// One that only reads has nothing to commit, and goes on.
	if err != nil && a.kind != ast.TxnRead {
		a.failed = true
	}
	return res, err
}

func (a *across) statement(ctx context.Context, req request) (response, error) {
	shard, err := a.shardFor(ctx, req)
	if err != nil {
		return response{}, err
	}
	var res response
	if a.withBegin(shard, req) {
		res, err = a.beginWith(ctx, shard, req)
	} else {
		var l *lease
		if l, err = a.on(ctx, shard); err != nil {
			return response{}, err
		}
		res, err = l.conn.call(ctx, req)
	}
	if !isCode(err, CodeWrongShard) {
		return res, err
	}
	// The shards changed under it: nothing was run, and the transaction
	// can be run again by the map as it is now.
	if _, err := a.shards.readAgain(ctx, a.whole); err != nil {
		return response{}, err
	}
	return response{}, dbError(CodeConflict, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again")
}

// end ends a shard's part of the transaction with tag, a commit or a
// rollback, and gives its connection back.
func end(ctx context.Context, l *lease, tag uint8) error {
	err := ok(l.conn.call(ctx, plain(tag)))
	if !l.conn.unsent {
		// Sent, the shard has ended it, whatever the answer; never sent,
		// it is still open there, and the connection is closed rather
		// than pooled.
		l.held = false
	}
	l.release()
	return err
}

// finish commits the transaction, or rolls it back, on every shard it
// has begun on.
func (a *across) finish(ctx context.Context, commit bool) error {
	failedEarlier := commit && a.failed && !a.refused
	refused := commit && a.refused
	// Refused a second shard, what it did on the first is undone: also
	// for whoever goes on to commit regardless.
	commit = commit && !a.refused && !a.failed
	open := a.open
	a.open = nil
	if !commit || len(open) < 2 || a.kind != ast.TxnOptimistic {
		tag := reqRollback
		if commit {
			tag = reqCommit
		}
		// Each shard ends its part at once.
		outcome := firstOf(each(open, func(_ int, o openShard) error { return end(ctx, o.lease, tag) }))
		switch {
		case refused:
			return dbError(CodeTransactionAborted, "the transaction was refused a second shard: nothing of it took effect")
		case failedEarlier:
			return failedBefore()
		}
		return outcome
	}
	// On several shards: each seals its part, under the ticket it gave
	// the transaction when it began there, and the database is asked to
	// commit the parts, at one place in its order or none of them: all at
	// once. A shard brought the commit before the seal waits for it.
	// Where nothing can be asked, each shard's part is rolled back and its
	// connection given back.
	abandon := func(err error) error {
		each(open, func(_ int, o openShard) error { return end(ctx, o.lease, reqRollback) })
		return err
	}
	parts := make([]sealed, len(open))
	for i, o := range open {
		ticket, given := a.tickets[o.shard]
		if !given {
			return abandon(unexpectedOfShard("the beginning of a transaction"))
		}
		parts[i] = sealed{o.shard, ticket}
	}
	l, err := a.whole.acquire(ctx)
	if err != nil {
		return abandon(err)
	}
	defer l.release()
	var committed error
	var asked sync.WaitGroup
	asked.Add(1)
	go func() {
		defer asked.Done()
		committed = ok(l.conn.call(ctx, shardCommitRequest(parts)))
	}()
	failed := firstOf(each(open, func(_ int, o openShard) error {
		res, err := o.lease.conn.call(ctx, shardSealRequest())
		if err == nil && res.tag != resChunk {
			err = unexpectedOfShard("the sealing of a transaction")
		}
		if err != nil {
			// A part not sealed is not committed: the database's answer
			// says so, and the seal's says why. This one is rolled back.
			end(ctx, o.lease, reqRollback)
			return err
		}
		o.lease.held = false
		o.lease.release()
		return nil
	}))
	asked.Wait()
	if failed != nil {
		return failed
	}
	return committed
}
