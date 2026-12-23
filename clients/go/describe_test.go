package database

// Between the golden vectors' JSON descriptions and this client's values.
//
// protocol/fixtures/vectors.json describes each message in JSON (the form
// protocol/tests/vectors.rs writes). The *From functions build this
// client's value from a description, to be encoded and compared with the
// vector's bytes; the *To functions describe a value this client decoded,
// to be compared with the vector's description.

import (
	"bytes"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"math/big"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"testing"
	"time"

	"github.com/hoiekim/database/clients/go/ast"
)

type object = map[string]any

type fixtures struct {
	ProtocolVersion int                       `json:"protocol_version"`
	MaxFrame        int                       `json:"max_frame"`
	MaxNesting      int                       `json:"max_nesting"`
	MaxDecimalScale int                       `json:"max_decimal_scale"`
	Tables          map[string]map[string]int `json:"tables"`
	Vectors         []struct {
		Name      string `json:"name"`
		Kind      string `json:"kind"`
		TimeoutMs string `json:"timeout_ms"`
		Hex       string `json:"hex"`
		Message   object `json:"message"`
	} `json:"vectors"`
}

// repository is the root of the repository this file is in.
func repository() string {
	_, file, _, _ := runtime.Caller(0)
	return filepath.Join(filepath.Dir(file), "..", "..")
}

func loadFixtures(t testing.TB) *fixtures {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(repository(), "protocol", "fixtures", "vectors.json"))
	if err != nil {
		t.Fatal(err)
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var f fixtures
	if err := decoder.Decode(&f); err != nil {
		t.Fatal(err)
	}
	return &f
}

// canon is a description as JSON text with its keys in order, so two
// descriptions compare whatever Go types hold their numbers.
func canon(v any) string {
	data, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var generic any
	if err := decoder.Decode(&generic); err != nil {
		panic(err)
	}
	out, _ := json.Marshal(generic)
	return string(out)
}

func str(d object, key string) string { return d[key].(string) }

func flag(d object, key string) bool { return d[key].(bool) }

func items(d object, key string) []any {
	list, _ := d[key].([]any)
	return list
}

func sub(d object, key string) object {
	o, _ := d[key].(object)
	return o
}

func i64(v any) int64 {
	var text string
	switch x := v.(type) {
	case json.Number:
		text = string(x)
	case string:
		text = x
	default:
		panic(fmt.Sprintf("not a number: %v", v))
	}
	n, err := strconv.ParseInt(text, 10, 64)
	if err != nil {
		panic(err)
	}
	return n
}

func u64(v any) uint64 {
	var text string
	switch x := v.(type) {
	case json.Number:
		text = string(x)
	case string:
		text = x
	}
	n, err := strconv.ParseUint(text, 10, 64)
	if err != nil {
		panic(err)
	}
	return n
}

func optStr(v any) *string {
	if v == nil {
		return nil
	}
	s := v.(string)
	return &s
}

func strs(v any) []string {
	list, _ := v.([]any)
	if len(list) == 0 {
		return nil
	}
	out := make([]string, len(list))
	for i, s := range list {
		out[i] = s.(string)
	}
	return out
}

func unhex(s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		panic(err)
	}
	return b
}

func floatFrom(bits string) float64 {
	return math.Float64frombits(binary.BigEndian.Uint64(unhex(bits)))
}

func floatTo(f float64) string {
	return hex.EncodeToString(binary.BigEndian.AppendUint64(nil, math.Float64bits(f)))
}

// ----------------------------------------------------------------- values

func valueFrom(d object) any {
	switch str(d, "kind") {
	case "null":
		return nil
	case "bool":
		return flag(d, "value")
	case "int":
		return i64(d["value"])
	case "float":
		return floatFrom(str(d, "bits"))
	case "decimal":
		mantissa, _ := new(big.Int).SetString(str(d, "mantissa"), 10)
		v, err := DecimalFromBig(mantissa, uint8(i64(d["scale"])))
		if err != nil {
			panic(err)
		}
		return v
	case "text":
		return str(d, "value")
	case "bytes":
		return unhex(str(d, "hex"))
	case "uuid":
		var u UUID
		copy(u[:], unhex(str(d, "hex")))
		return u
	case "timestamp":
		return Timestamp(i64(d["micros"]))
	case "date":
		return Date(i64(d["days"]))
	case "json":
		return JSON(str(d, "text"))
	case "list":
		out := []any{}
		for _, item := range items(d, "items") {
			out = append(out, valueFrom(item.(object)))
		}
		return out
	}
	panic("a value of kind " + str(d, "kind"))
}

func valueTo(v any) object {
	switch x := v.(type) {
	case nil:
		return object{"kind": "null"}
	case bool:
		return object{"kind": "bool", "value": x}
	case int64:
		return object{"kind": "int", "value": strconv.FormatInt(x, 10)}
	case float64:
		return object{"kind": "float", "bits": floatTo(x)}
	case Decimal:
		return object{"kind": "decimal", "mantissa": x.Mantissa().String(), "scale": x.Scale()}
	case string:
		return object{"kind": "text", "value": x}
	case []byte:
		return object{"kind": "bytes", "hex": hex.EncodeToString(x)}
	case UUID:
		return object{"kind": "uuid", "hex": hex.EncodeToString(x[:])}
	case time.Time:
		stamp, err := TimestampOf(x)
		if err != nil {
			panic(err)
		}
		return object{"kind": "timestamp", "micros": strconv.FormatInt(int64(stamp), 10)}
	case Date:
		return object{"kind": "date", "days": int64(x)}
	case JSON:
		return object{"kind": "json", "text": string(x)}
	case []any:
		out := []any{}
		for _, item := range x {
			out = append(out, valueTo(item))
		}
		return object{"kind": "list", "items": out}
	}
	panic(fmt.Sprintf("not a value read: %#v", v))
}

var typeTags = map[string]uint8{"bool": 1, "int": 2, "float": 3, "text": 5, "bytes": 6, "uuid": 7, "timestamp": 8, "date": 9, "json": 10}

func typeFrom(d object) ast.Type {
	switch kind := str(d, "kind"); kind {
	case "list":
		return ast.ListType(typeFrom(sub(d, "of")))
	case "decimal":
		if d["precision"] == nil {
			return ast.TypeDecimal
		}
		return ast.DecimalType(uint8(i64(d["precision"])), uint8(i64(d["scale"])))
	default:
		return ast.Type{Tag: typeTags[kind]}
	}
}

func typeTo(t ast.Type) object {
	switch t.Tag {
	case ast.TagList:
		return object{"kind": "list", "of": typeTo(*t.Of)}
	case ast.TagDecimal:
		return object{"kind": "decimal", "precision": nil, "scale": nil}
	case ast.TagDecimalScaled:
		return object{"kind": "decimal", "precision": t.Precision, "scale": t.Scale}
	}
	for kind, tag := range typeTags {
		if tag == t.Tag {
			return object{"kind": kind}
		}
	}
	panic(fmt.Sprintf("type tag %d", t.Tag))
}

// ------------------------------------------------------------ expressions

// byName finds the member of an enumeration whose String is name.
func byName[T fmt.Stringer](members []T, name string) T {
	for _, m := range members {
		if m.String() == name {
			return m
		}
	}
	panic("no member named " + name)
}

func optExprFrom(v any) ast.Node {
	if v == nil {
		return nil
	}
	return exprFrom(v.(object))
}

func optExprTo(e ast.Node) any {
	if e == nil {
		return nil
	}
	return exprTo(e)
}

func exprsFrom(v any) []ast.Node {
	list, _ := v.([]any)
	if len(list) == 0 {
		return nil
	}
	out := make([]ast.Node, len(list))
	for i, item := range list {
		out[i] = exprFrom(item.(object))
	}
	return out
}

func exprsTo(exprs []ast.Node) []any {
	out := []any{}
	for _, e := range exprs {
		out = append(out, exprTo(e))
	}
	return out
}

func exprFrom(d object) ast.Node {
	switch kind := str(d, "kind"); kind {
	case "value":
		return ast.Lit{Value: valueFrom(sub(d, "value"))}
	case "column":
		return ast.Column{Table: optStr(d["table"]), Name: str(d, "name")}
	case "excluded":
		return ast.Excluded{Name: str(d, "name")}
	case "old":
		return ast.Old{Name: str(d, "name")}
	case "depth":
		return ast.Depth{}
	case "rank":
		return ast.Rank{}
	case "not":
		return ast.Not{Expr: exprFrom(sub(d, "expr"))}
	case "and":
		return ast.And{Parts: exprsFrom(d["parts"])}
	case "or":
		return ast.Or{Parts: exprsFrom(d["parts"])}
	case "cmp":
		return ast.Cmp{Op: byName(ast.CmpOps(), str(d, "op")), Left: exprFrom(sub(d, "left")), Right: exprFrom(sub(d, "right"))}
	case "is_null":
		return ast.IsNull{Expr: exprFrom(sub(d, "expr")), Negated: flag(d, "negated")}
	case "in":
		return ast.In{Expr: exprFrom(sub(d, "expr")), List: exprFrom(sub(d, "list")), Negated: flag(d, "negated")}
	case "like":
		return ast.Like{Expr: exprFrom(sub(d, "expr")), Pattern: exprFrom(sub(d, "pattern")), CaseInsensitive: flag(d, "case_insensitive"), Negated: flag(d, "negated")}
	case "arith":
		return ast.Arith{Op: byName(ast.ArithOps(), str(d, "op")), Left: exprFrom(sub(d, "left")), Right: exprFrom(sub(d, "right"))}
	case "neg":
		return ast.Neg{Expr: exprFrom(sub(d, "expr"))}
	case "call":
		return ast.Call{Func: byName(ast.Funcs(), str(d, "func")), Args: exprsFrom(d["args"])}
	case "case":
		var branches []ast.Branch
		for _, b := range items(d, "branches") {
			branch := b.(object)
			branches = append(branches, ast.Branch{When: exprFrom(sub(branch, "when")), Then: exprFrom(sub(branch, "then"))})
		}
		return ast.Case{Branches: branches, Otherwise: optExprFrom(d["otherwise"])}
	case "cast":
		return ast.Cast{Expr: exprFrom(sub(d, "expr")), To: typeFrom(sub(d, "to")), Lenient: flag(d, "lenient")}
	case "list":
		return ast.ListOf{Items: exprsFrom(d["items"])}
	case "agg":
		return ast.Agg{Func: byName(ast.AggFuncs(), str(d, "func")), Arg: optExprFrom(d["arg"]), Filter: optExprFrom(d["filter"]), Distinct: flag(d, "distinct")}
	case "subquery":
		return ast.Subquery{Query: queryFrom(sub(d, "query")), Kind: byName(ast.SubqueryKinds(), str(d, "subquery"))}
	default:
		panic("an expression of kind " + kind)
	}
}

func exprTo(e ast.Node) object {
	switch x := e.(type) {
	case ast.Lit:
		return object{"kind": "value", "value": valueTo(x.Value)}
	case ast.Column:
		return object{"kind": "column", "table": x.Table, "name": x.Name}
	case ast.Excluded:
		return object{"kind": "excluded", "name": x.Name}
	case ast.Old:
		return object{"kind": "old", "name": x.Name}
	case ast.Depth:
		return object{"kind": "depth"}
	case ast.Rank:
		return object{"kind": "rank"}
	case ast.Not:
		return object{"kind": "not", "expr": exprTo(x.Expr)}
	case ast.And:
		return object{"kind": "and", "parts": exprsTo(x.Parts)}
	case ast.Or:
		return object{"kind": "or", "parts": exprsTo(x.Parts)}
	case ast.Cmp:
		return object{"kind": "cmp", "op": x.Op.String(), "left": exprTo(x.Left), "right": exprTo(x.Right)}
	case ast.IsNull:
		return object{"kind": "is_null", "expr": exprTo(x.Expr), "negated": x.Negated}
	case ast.In:
		return object{"kind": "in", "expr": exprTo(x.Expr), "list": exprTo(x.List), "negated": x.Negated}
	case ast.Like:
		return object{"kind": "like", "expr": exprTo(x.Expr), "pattern": exprTo(x.Pattern), "case_insensitive": x.CaseInsensitive, "negated": x.Negated}
	case ast.Arith:
		return object{"kind": "arith", "op": x.Op.String(), "left": exprTo(x.Left), "right": exprTo(x.Right)}
	case ast.Neg:
		return object{"kind": "neg", "expr": exprTo(x.Expr)}
	case ast.Call:
		return object{"kind": "call", "func": x.Func.String(), "args": exprsTo(x.Args)}
	case ast.Case:
		branches := []any{}
		for _, b := range x.Branches {
			branches = append(branches, object{"when": exprTo(b.When), "then": exprTo(b.Then)})
		}
		return object{"kind": "case", "branches": branches, "otherwise": optExprTo(x.Otherwise)}
	case ast.Cast:
		return object{"kind": "cast", "expr": exprTo(x.Expr), "to": typeTo(x.To), "lenient": x.Lenient}
	case ast.ListOf:
		return object{"kind": "list", "items": exprsTo(x.Items)}
	case ast.Agg:
		return object{"kind": "agg", "func": x.Func.String(), "arg": optExprTo(x.Arg), "filter": optExprTo(x.Filter), "distinct": x.Distinct}
	case ast.Subquery:
		return object{"kind": "subquery", "subquery": x.Kind.String(), "query": queryTo(x.Query)}
	}
	panic(fmt.Sprintf("not an expression: %#v", e))
}

// ---------------------------------------------------------------- queries

var boundNames = []string{"unbounded", "included", "excluded"}

func selectFrom(d object) ast.Select {
	return ast.Select{Name: str(d, "name"), Expr: exprFrom(sub(d, "expr"))}
}

func selectsFrom(v any) []ast.Select {
	list, _ := v.([]any)
	if len(list) == 0 {
		return nil
	}
	out := make([]ast.Select, len(list))
	for i, s := range list {
		out[i] = selectFrom(s.(object))
	}
	return out
}

func selectTo(s ast.Select) object { return object{"name": s.Name, "expr": exprTo(s.Expr)} }

func selectsTo(items []ast.Select) []any {
	out := []any{}
	for _, s := range items {
		out = append(out, selectTo(s))
	}
	return out
}

func boundFrom(d object) ast.BoundSpec {
	for i, name := range boundNames {
		if name == str(d, "kind") {
			return ast.BoundSpec{Kind: ast.BoundKind(i), Values: exprsFrom(d["values"])}
		}
	}
	panic("a bound of kind " + str(d, "kind"))
}

func boundTo(b ast.BoundSpec) object {
	if b.Kind == ast.Unbounded {
		return object{"kind": "unbounded"}
	}
	return object{"kind": boundNames[b.Kind], "values": exprsTo(b.Values)}
}

func rangesFrom(v any) []ast.KeyRangeSpec {
	list, _ := v.([]any)
	if len(list) == 0 {
		return nil
	}
	out := make([]ast.KeyRangeSpec, len(list))
	for i, item := range list {
		r := item.(object)
		out[i] = ast.KeyRangeSpec{Lower: boundFrom(sub(r, "lower")), Upper: boundFrom(sub(r, "upper")), Nulls: flag(r, "nulls")}
	}
	return out
}

func rangesTo(ranges []ast.KeyRangeSpec) []any {
	out := []any{}
	for _, r := range ranges {
		out = append(out, object{"lower": boundTo(r.Lower), "upper": boundTo(r.Upper), "nulls": r.Nulls})
	}
	return out
}

func accessFrom(d object) ast.Access {
	switch kind := str(d, "kind"); kind {
	case "primary":
		return ast.Primary{Ranges: rangesFrom(d["ranges"]), Reverse: flag(d, "reverse")}
	case "index":
		return ast.Index{Index: str(d, "index"), Ranges: rangesFrom(d["ranges"]), Reverse: flag(d, "reverse")}
	case "walk":
		var start [][]ast.Node
		for _, key := range items(d, "start") {
			start = append(start, exprsFrom(key))
		}
		return ast.Walk{
			Start:     start,
			Parent:    str(d, "parent"),
			Direction: byName([]ast.Direction{ast.DirectionUp, ast.DirectionDown}, str(d, "direction")),
			Index:     optStr(d["index"]),
			Prune:     optExprFrom(d["prune"]),
			Stop:      optExprFrom(d["stop"]),
			MaxDepth:  uint32(i64(d["max_depth"])),
		}
	case "search":
		return ast.Search{Index: str(d, "index"), Prefix: exprsFrom(d["prefix"]), Query: exprFrom(sub(d, "query")), MatchPrefix: flag(d, "match_prefix")}
	default:
		panic("access of kind " + kind)
	}
}

func accessTo(a ast.Access) object {
	switch x := a.(type) {
	case ast.Primary:
		return object{"kind": "primary", "ranges": rangesTo(x.Ranges), "reverse": x.Reverse}
	case ast.Index:
		return object{"kind": "index", "index": x.Index, "ranges": rangesTo(x.Ranges), "reverse": x.Reverse}
	case ast.Walk:
		start := []any{}
		for _, key := range x.Start {
			start = append(start, exprsTo(key))
		}
		return object{"kind": "walk", "start": start, "parent": x.Parent, "direction": x.Direction.String(), "index": x.Index, "prune": optExprTo(x.Prune), "stop": optExprTo(x.Stop), "max_depth": x.MaxDepth}
	case ast.Search:
		return object{"kind": "search", "index": x.Index, "prefix": exprsTo(x.Prefix), "query": exprTo(x.Query), "match_prefix": x.MatchPrefix}
	}
	panic(fmt.Sprintf("not an access: %#v", a))
}

func queryFrom(d object) ast.QuerySpec {
	q := ast.QuerySpec{
		Table:     str(d, "table"),
		Alias:     optStr(d["alias"]),
		Access:    accessFrom(sub(d, "access")),
		Filter:    optExprFrom(d["filter"]),
		GroupBy:   exprsFrom(d["group_by"]),
		Having:    optExprFrom(d["having"]),
		Offset:    u64(d["offset"]),
		Select:    selectsFrom(d["select"]),
		Distinct:  flag(d, "distinct"),
		WithTotal: flag(d, "with_total"),
	}
	for _, j := range items(d, "joins") {
		join := j.(object)
		q.Joins = append(q.Joins, ast.JoinSpec{Kind: byName([]ast.JoinKind{ast.JoinInner, ast.JoinLeft}, str(join, "kind")), Query: queryFrom(sub(join, "query"))})
	}
	if d["unnest"] != nil {
		s := selectFrom(sub(d, "unnest"))
		q.Unnest = &s
	}
	for _, o := range items(d, "order_by") {
		order := o.(object)
		spec := ast.OrderSpec{Expr: exprFrom(sub(order, "expr")), Desc: flag(order, "desc")}
		if order["nulls_last"] != nil {
			last := flag(order, "nulls_last")
			spec.NullsLast = &last
		}
		q.OrderBy = append(q.OrderBy, spec)
	}
	if d["limit"] != nil {
		limit := u64(d["limit"])
		q.Limit = &limit
	}
	return q
}

func queryTo(q ast.QuerySpec) object {
	joins := []any{}
	for _, j := range q.Joins {
		joins = append(joins, object{"kind": j.Kind.String(), "query": queryTo(j.Query)})
	}
	orders := []any{}
	for _, o := range q.OrderBy {
		orders = append(orders, object{"expr": exprTo(o.Expr), "desc": o.Desc, "nulls_last": o.NullsLast})
	}
	var unnest, limit any
	if q.Unnest != nil {
		unnest = selectTo(*q.Unnest)
	}
	if q.Limit != nil {
		limit = strconv.FormatUint(*q.Limit, 10)
	}
	return object{
		"table":      q.Table,
		"alias":      q.Alias,
		"access":     accessTo(q.Access),
		"joins":      joins,
		"unnest":     unnest,
		"filter":     optExprTo(q.Filter),
		"group_by":   exprsTo(q.GroupBy),
		"having":     optExprTo(q.Having),
		"order_by":   orders,
		"offset":     strconv.FormatUint(q.Offset, 10),
		"limit":      limit,
		"select":     selectsTo(q.Select),
		"distinct":   q.Distinct,
		"with_total": q.WithTotal,
	}
}

func assignsFrom(v any) []ast.Assign {
	var out []ast.Assign
	list, _ := v.([]any)
	for _, item := range list {
		a := item.(object)
		out = append(out, ast.Assign{Column: str(a, "column"), Value: exprFrom(sub(a, "value"))})
	}
	return out
}

var conflictNames = []string{"error", "do_nothing", "do_update"}

func insertFrom(d object) ast.InsertSpec {
	source, conflict := sub(d, "source"), sub(d, "on_conflict")
	i := ast.InsertSpec{Table: str(d, "table"), Columns: strs(d["columns"]), Returning: selectsFrom(d["returning"])}
	if str(source, "kind") == "values" {
		for _, row := range items(source, "rows") {
			i.Rows = append(i.Rows, exprsFrom(row))
		}
	} else {
		q := queryFrom(sub(source, "query"))
		i.Query = &q
	}
	for n, name := range conflictNames {
		if name == str(conflict, "kind") {
			i.OnConflict.Kind = ast.ConflictKind(n)
		}
	}
	i.OnConflict.Target = optStr(conflict["target"])
	i.OnConflict.Set = assignsFrom(conflict["set"])
	i.OnConflict.Filter = optExprFrom(conflict["filter"])
	return i
}

func updateFrom(d object) ast.UpdateSpec {
	return ast.UpdateSpec{Rows: queryFrom(sub(d, "rows")), Set: assignsFrom(d["set"]), Returning: selectsFrom(d["returning"])}
}

func deleteFrom(d object) ast.DeleteSpec {
	return ast.DeleteSpec{Rows: queryFrom(sub(d, "rows")), Returning: selectsFrom(d["returning"])}
}

// ----------------------------------------------------------------- schema

func columnFrom(d object) ast.ColumnSpec {
	return ast.ColumnSpec{Name: str(d, "name"), Type: typeFrom(sub(d, "type")), Nullable: flag(d, "nullable"), Default: optExprFrom(d["default"]), AutoIncrement: flag(d, "auto_increment"), KeepStart: uint32(u64(d["keep_start"]))}
}

func columnTo(c ast.ColumnSpec) object {
	return object{"name": c.Name, "type": typeTo(c.Type), "nullable": c.Nullable, "default": optExprTo(c.Default), "auto_increment": c.AutoIncrement, "keep_start": c.KeepStart}
}

func indexFrom(d object) ast.IndexSpec {
	kind := sub(d, "index")
	i := ast.IndexSpec{Name: str(d, "name"), Unique: flag(d, "unique"), Filter: optExprFrom(d["filter"])}
	for _, k := range items(d, "keys") {
		key := k.(object)
		i.Keys = append(i.Keys, ast.IndexKey{Expr: exprFrom(sub(key, "expr")), Desc: flag(key, "desc"), Each: flag(key, "each")})
	}
	switch str(kind, "kind") {
	case "summary":
		i.Summary = &ast.Summary{Names: strs(kind["names"])}
		for _, t := range items(kind, "totals") {
			total := t.(object)
			i.Summary.Totals = append(i.Summary.Totals, ast.Total{Name: str(total, "name"), Expr: exprFrom(sub(total, "expr"))})
		}
	case "full_text":
		config := byName([]ast.TextConfig{ast.TextSimple, ast.TextEnglish}, str(kind, "config"))
		i.TextConfig = &config
		for _, f := range items(kind, "fields") {
			field := f.(object)
			i.TextFields = append(i.TextFields, ast.TextField{Expr: exprFrom(sub(field, "expr")), Weight: floatFrom(str(field, "weight_bits"))})
		}
	}
	return i
}

func indexTo(i ast.IndexSpec) object {
	kind := object{"kind": "ordered"}
	if i.TextConfig != nil {
		fields := []any{}
		for _, f := range i.TextFields {
			fields = append(fields, object{"expr": exprTo(f.Expr), "weight_bits": floatTo(f.Weight)})
		}
		kind = object{"kind": "full_text", "config": i.TextConfig.String(), "fields": fields}
	}
	if i.Summary != nil {
		totals := []any{}
		for _, t := range i.Summary.Totals {
			totals = append(totals, object{"name": t.Name, "expr": exprTo(t.Expr)})
		}
		kind = object{"kind": "summary", "names": orEmpty(i.Summary.Names), "totals": totals}
	}
	keys := []any{}
	for _, k := range i.Keys {
		keys = append(keys, object{"expr": exprTo(k.Expr), "desc": k.Desc, "each": k.Each})
	}
	return object{"name": i.Name, "keys": keys, "unique": i.Unique, "filter": optExprTo(i.Filter), "index": kind}
}

func tableFrom(d object) ast.TableSpec {
	t := ast.TableSpec{Name: str(d, "name"), PrimaryKey: strs(d["primary_key"]), Volatile: flag(d, "volatile")}
	for _, c := range items(d, "columns") {
		t.Columns = append(t.Columns, columnFrom(c.(object)))
	}
	for _, i := range items(d, "indexes") {
		t.Indexes = append(t.Indexes, indexFrom(i.(object)))
	}
	for _, f := range items(d, "foreign_keys") {
		fk := f.(object)
		t.ForeignKeys = append(t.ForeignKeys, ast.ForeignKey{
			Name:       str(fk, "name"),
			Columns:    strs(fk["columns"]),
			RefTable:   str(fk, "ref_table"),
			RefColumns: strs(fk["ref_columns"]),
			OnDelete:   byName([]ast.OnDelete{ast.OnDeleteRestrict, ast.OnDeleteCascade, ast.OnDeleteSetNull}, str(fk, "on_delete")),
		})
	}
	for _, c := range items(d, "checks") {
		check := c.(object)
		t.Checks = append(t.Checks, ast.Check{Name: str(check, "name"), Expr: exprFrom(sub(check, "expr"))})
	}
	return t
}

func orEmpty(names []string) []string {
	if names == nil {
		return []string{}
	}
	return names
}

func tableTo(t ast.TableSpec) object {
	columns, indexes, keys, checks := []any{}, []any{}, []any{}, []any{}
	for _, c := range t.Columns {
		columns = append(columns, columnTo(c))
	}
	for _, i := range t.Indexes {
		indexes = append(indexes, indexTo(i))
	}
	for _, fk := range t.ForeignKeys {
		keys = append(keys, object{"name": fk.Name, "columns": orEmpty(fk.Columns), "ref_table": fk.RefTable, "ref_columns": orEmpty(fk.RefColumns), "on_delete": fk.OnDelete.String()})
	}
	for _, c := range t.Checks {
		checks = append(checks, object{"name": c.Name, "expr": exprTo(c.Expr)})
	}
	return object{"name": t.Name, "columns": columns, "primary_key": orEmpty(t.PrimaryKey), "indexes": indexes, "foreign_keys": keys, "checks": checks, "volatile": t.Volatile}
}

// --------------------------------------------------------------- messages

func requestFrom(d object) request {
	switch kind := str(d, "kind"); kind {
	case "hello":
		return helloRequest(uint32(i64(d["version"])), str(d, "database"), str(d, "password"), str(d, "client"))
	case "ping":
		return plain(reqPing)
	case "begin":
		txn := byName([]ast.TxnKind{ast.TxnRead, ast.TxnExclusive, ast.TxnOptimistic}, str(d, "txn"))
		return beginRequest(txn, u64(d["lock_wait_ms"]))
	case "commit":
		return plain(reqCommit)
	case "rollback":
		return plain(reqRollback)
	case "savepoint":
		return named(reqSavepoint, str(d, "name"))
	case "rollback_to":
		return named(reqRollbackTo, str(d, "name"))
	case "release":
		return named(reqRelease, str(d, "name"))
	case "query":
		return queryRequest(queryFrom(sub(d, "query")))
	case "insert":
		return insertRequest(insertFrom(sub(d, "insert")))
	case "update":
		return updateRequest(updateFrom(sub(d, "update")))
	case "delete":
		return deleteRequest(deleteFrom(sub(d, "delete")))
	case "describe":
		return plain(reqDescribe)
	case "lock":
		return lockRequest(str(d, "name"), u64(d["wait_ms"]))
	case "unlock":
		return named(reqUnlock, str(d, "name"))
	case "now":
		return plain(reqNow)
	case "ddl":
		return ddlFrom(sub(d, "ddl"))
	case "admin":
		return adminFrom(sub(d, "admin"))
	case "batch":
		var items []batchItem
		for _, item := range d["items"].([]any) {
			item := item.(object)
			var expect *uint64
			if item["expect"] != nil {
				n := u64(item["expect"])
				expect = &n
			}
			items = append(items, batchItem{statement: requestFrom(sub(item, "statement")), expect: expect})
		}
		return batchRequest(items)
	case "moment":
		return shardMomentRequest(requestFrom(sub(d, "request")))
	default:
		panic("a request of kind " + kind)
	}
}

func ddlFrom(d object) request {
	switch kind := str(d, "kind"); kind {
	case "create_table":
		return createTableRequest(tableFrom(sub(d, "def")), flag(d, "if_not_exists"))
	case "drop_table":
		return dropTableRequest(str(d, "name"), flag(d, "if_exists"))
	case "add_column":
		return addColumnRequest(str(d, "table"), columnFrom(sub(d, "column")), flag(d, "if_not_exists"))
	case "drop_column":
		return dropColumnRequest(str(d, "table"), str(d, "column"), flag(d, "if_exists"))
	case "create_index":
		return createIndexRequest(str(d, "table"), indexFrom(sub(d, "index")), flag(d, "if_not_exists"))
	case "drop_index":
		return dropIndexRequest(str(d, "table"), str(d, "index"), flag(d, "if_exists"))
	default:
		panic("a schema change of kind " + kind)
	}
}

func adminFrom(d object) request {
	switch kind := str(d, "kind"); kind {
	case "create_database":
		return createDatabaseRequest(str(d, "name"), str(d, "password"), flag(d, "if_not_exists"))
	case "drop_database":
		return dropDatabaseRequest(str(d, "name"), flag(d, "if_exists"))
	case "set_password":
		return setPasswordRequest(str(d, "name"), str(d, "password"))
	case "dump":
		return dumpRequest(strs(d["databases"]))
	case "restore_begin":
		return restoreBeginRequest(flag(d, "replace"))
	case "restore_chunk":
		return restoreChunkRequest(unhex(str(d, "hex")))
	case "list_databases":
		return adminRequest(adminListDatabases, nil)
	case "checkpoint":
		return adminRequest(adminCheckpoint, nil)
	case "check":
		return adminRequest(adminCheck, nil)
	case "stats":
		return adminRequest(adminStats, nil)
	case "restore_end":
		return adminRequest(adminRestoreEnd, nil)
	default:
		panic("an admin request of kind " + kind)
	}
}

func optText(s string) any {
	if s == "" {
		return nil
	}
	return s
}

func responseTo(r response, errorNames map[int]string) object {
	switch r.tag {
	case resOk:
		return object{"kind": "ok"}
	case resHello:
		return object{"kind": "hello", "version": r.version, "server": r.text}
	case resRows:
		rows := []any{}
		for _, row := range r.rows.rows {
			values := []any{}
			for _, v := range row {
				values = append(values, valueTo(v))
			}
			rows = append(rows, values)
		}
		var total any
		if r.rows.total != nil {
			total = strconv.FormatUint(*r.rows.total, 10)
		}
		return object{"kind": "rows", "more": r.more, "columns": orEmpty(r.rows.columns), "affected": strconv.FormatUint(r.rows.affected, 10), "total": total, "rows": rows}
	case resTables:
		tables := []any{}
		for _, t := range r.tables {
			tables = append(tables, tableTo(t))
		}
		return object{"kind": "tables", "tables": tables}
	case resFlag:
		return object{"kind": "flag", "value": r.flag}
	case resTime:
		return object{"kind": "time", "micros": strconv.FormatInt(r.micros, 10)}
	case resNames:
		return object{"kind": "names", "names": orEmpty(r.names)}
	case resText:
		return object{"kind": "text", "text": r.text}
	case resChunk:
		return object{"kind": "chunk", "hex": hex.EncodeToString(r.chunk)}
	case resError:
		return object{"kind": "error", "code": int(r.err.Code), "code_name": errorNames[int(r.err.Code)], "message": r.err.Message, "constraint": optText(r.err.Constraint), "table": optText(r.err.Table)}
	}
	panic(fmt.Sprintf("a response of tag %d", r.tag))
}
