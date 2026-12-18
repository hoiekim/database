// Package ast holds requests as plain data: what the builders of the
// package database make and its codec writes.
//
// Each type here is one structure of docs/PROTOCOL.md, field for field.
// The builders (database.QueryTable, database.Col and the rest) produce
// these, and Describe returns them. They hold no behaviour. A field that
// the wire writes as opt(X) is a pointer, or for an expression a nil Node,
// so that "absent" and "empty" stay apart.
package ast

import "fmt"

// CmpOp is a comparison.
type CmpOp uint8

// The comparisons, numbered as on the wire.
const (
	CmpEq CmpOp = iota
	CmpNe
	CmpLt
	CmpLe
	CmpGt
	CmpGe
	// CmpIsDistinctFrom is "not equal", where NULL counts as a value:
	// never NULL itself.
	CmpIsDistinctFrom
	CmpIsNotDistinctFrom
)

var cmpNames = []string{"eq", "ne", "lt", "le", "gt", "ge", "is_distinct_from", "is_not_distinct_from"}

// CmpOps is every comparison, in the order of their numbers.
func CmpOps() []CmpOp {
	out := make([]CmpOp, len(cmpNames))
	for i := range out {
		out[i] = CmpOp(i)
	}
	return out
}

// String is the comparison's name in docs/PROTOCOL.md: "eq", "is_distinct_from".
func (op CmpOp) String() string { return name(cmpNames, int(op), "comparison") }

// ArithOp is an arithmetic operator.
type ArithOp uint8

// The operators, numbered as on the wire.
const (
	ArithAdd ArithOp = iota
	ArithSub
	ArithMul
	ArithDiv
	ArithMod
)

var arithNames = []string{"add", "sub", "mul", "div", "mod"}

// ArithOps is every operator, in the order of their numbers.
func ArithOps() []ArithOp {
	out := make([]ArithOp, len(arithNames))
	for i := range out {
		out[i] = ArithOp(i)
	}
	return out
}

func (op ArithOp) String() string { return name(arithNames, int(op), "operator") }

// AggFunc is an aggregate.
type AggFunc uint8

// The aggregates, numbered as on the wire.
const (
	// AggCount counts rows, or the values that are not NULL when given
	// an argument.
	AggCount AggFunc = iota
	AggSum
	AggMin
	AggMax
	AggAvg
	// AggCollect gives the values as a list, in the order the rows were read.
	AggCollect
	AggBoolOr
	AggBoolAnd
)

var aggNames = []string{"count", "sum", "min", "max", "avg", "collect", "bool_or", "bool_and"}

// AggFuncs is every aggregate, in the order of their numbers.
func AggFuncs() []AggFunc {
	out := make([]AggFunc, len(aggNames))
	for i := range out {
		out[i] = AggFunc(i)
	}
	return out
}

func (f AggFunc) String() string { return name(aggNames, int(f), "aggregate") }

// SubqueryKind is what a query inside an expression gives.
type SubqueryKind uint8

// The kinds of subquery, numbered as on the wire.
const (
	// SubqueryScalar is the first column of the first row, or NULL if
	// there is none.
	SubqueryScalar SubqueryKind = iota
	// SubqueryExists is whether there is any row.
	SubqueryExists
	// SubqueryList is the first column of every row, as a list.
	SubqueryList
)

var subqueryNames = []string{"scalar", "exists", "list"}

// SubqueryKinds is every kind of subquery, in the order of their numbers.
func SubqueryKinds() []SubqueryKind {
	return []SubqueryKind{SubqueryScalar, SubqueryExists, SubqueryList}
}

func (k SubqueryKind) String() string { return name(subqueryNames, int(k), "subquery kind") }

// Func is a function an expression can call. docs/PROTOCOL.md says what
// each takes and gives.
type Func uint16

// The functions, numbered as on the wire.
const (
	FuncLower          Func = 1
	FuncUpper          Func = 2
	FuncLength         Func = 3
	FuncOctetLength    Func = 4
	FuncTrim           Func = 5
	FuncLeft           Func = 6
	FuncSubstr         Func = 7
	FuncSubstrBytes    Func = 8
	FuncStrpos         Func = 9
	FuncConcat         Func = 10
	FuncReplace        Func = 11
	FuncHex            Func = 12
	FuncSimilarity     Func = 13
	FuncAbs            Func = 20
	FuncCeil           Func = 21
	FuncFloor          Func = 22
	FuncRound          Func = 23
	FuncPower          Func = 24
	FuncLeast          Func = 25
	FuncGreatest       Func = 26
	FuncSign           Func = 27
	FuncCoalesce       Func = 30
	FuncNullif         Func = 31
	FuncNow            Func = 40
	FuncParseTimestamp Func = 41
	FuncRandomUUID     Func = 42
	FuncDatePart       Func = 43
	FuncJSONGet        Func = 50
	FuncJSONGetText    Func = 51
	FuncJSONTypeof     Func = 52
	FuncJSONLen        Func = 53
	FuncJSONContains   Func = 54
	FuncJSONHasKey     Func = 55
	FuncJSONHasAny     Func = 56
	FuncJSONHasAll     Func = 57
	FuncJSONMerge      Func = 58
	FuncJSONStripNulls Func = 59
	FuncJSONRemove     Func = 60
	FuncJSONElems      Func = 61
	FuncJSONPluck      Func = 62
	FuncJSONArray      Func = 63
	FuncJSONObject     Func = 64
	FuncToJSON         Func = 65
	FuncJSONTexts      Func = 66
	FuncListLen        Func = 80
	FuncListOverlaps   Func = 81
	FuncListConcat     Func = 82
	FuncListDistinct   Func = 83
	FuncListPosition   Func = 84
	FuncMatches        Func = 90
	FuncMatchRank      Func = 91
	FuncHeadline       Func = 92
)

var funcNames = map[Func]string{
	FuncLower: "lower", FuncUpper: "upper", FuncLength: "length", FuncOctetLength: "octet_length",
	FuncTrim: "trim", FuncLeft: "left", FuncSubstr: "substr", FuncSubstrBytes: "substr_bytes",
	FuncStrpos: "strpos", FuncConcat: "concat", FuncReplace: "replace", FuncHex: "hex",
	FuncSimilarity: "similarity", FuncAbs: "abs", FuncCeil: "ceil", FuncFloor: "floor",
	FuncRound: "round", FuncPower: "power", FuncLeast: "least", FuncGreatest: "greatest",
	FuncSign: "sign", FuncCoalesce: "coalesce", FuncNullif: "nullif", FuncNow: "now",
	FuncParseTimestamp: "parse_timestamp", FuncRandomUUID: "random_uuid", FuncDatePart: "date_part",
	FuncJSONGet: "json_get", FuncJSONGetText: "json_get_text", FuncJSONTypeof: "json_typeof",
	FuncJSONLen: "json_len", FuncJSONContains: "json_contains", FuncJSONHasKey: "json_has_key",
	FuncJSONHasAny: "json_has_any", FuncJSONHasAll: "json_has_all", FuncJSONMerge: "json_merge",
	FuncJSONStripNulls: "json_strip_nulls", FuncJSONRemove: "json_remove", FuncJSONElems: "json_elems",
	FuncJSONPluck: "json_pluck", FuncJSONArray: "json_array", FuncJSONObject: "json_object",
	FuncToJSON: "to_json", FuncJSONTexts: "json_texts", FuncListLen: "list_len",
	FuncListOverlaps: "list_overlaps", FuncListConcat: "list_concat", FuncListDistinct: "list_distinct",
	FuncListPosition: "list_position", FuncMatches: "matches", FuncMatchRank: "match_rank",
	FuncHeadline: "headline",
}

// Funcs is every function, in the order of their numbers.
func Funcs() []Func {
	out := make([]Func, 0, len(funcNames))
	for f := Func(0); len(out) < len(funcNames); f++ {
		if _, ok := funcNames[f]; ok {
			out = append(out, f)
		}
	}
	return out
}

// Known reports whether the function is one of this version's.
func (f Func) Known() bool {
	_, ok := funcNames[f]
	return ok
}

func (f Func) String() string {
	if n, ok := funcNames[f]; ok {
		return n
	}
	return fmt.Sprintf("function %d", uint16(f))
}

// Direction is the way a tree walk goes.
type Direction uint8

const (
	// DirectionUp goes from a row to its parent, and on up.
	DirectionUp Direction = iota
	// DirectionDown goes from a row to its children, and on down.
	DirectionDown
)

func (d Direction) String() string { return name([]string{"up", "down"}, int(d), "direction") }

// JoinKind is what a join does with a row that has no match.
type JoinKind uint8

const (
	// JoinInner drops rows without a match.
	JoinInner JoinKind = iota
	// JoinLeft keeps rows without a match, with NULL for the joined columns.
	JoinLeft
)

func (k JoinKind) String() string { return name([]string{"inner", "left"}, int(k), "join kind") }

// OnDelete is what deleting a parent does to its children.
type OnDelete uint8

const (
	// OnDeleteRestrict refuses to delete a parent that still has children.
	OnDeleteRestrict OnDelete = iota
	// OnDeleteCascade deletes the children with it.
	OnDeleteCascade
	// OnDeleteSetNull sets the children's columns to NULL.
	OnDeleteSetNull
)

func (d OnDelete) String() string {
	return name([]string{"restrict", "cascade", "set_null"}, int(d), "delete action")
}

// TextConfig is how a full-text index cuts its text into words.
type TextConfig uint8

const (
	// TextSimple: runs of letters and digits, lower-cased.
	TextSimple TextConfig = iota
	// TextEnglish: the same, without common English words and endings.
	TextEnglish
)

func (c TextConfig) String() string {
	return name([]string{"simple", "english"}, int(c), "text config")
}

// TxnKind is the kind of a transaction.
type TxnKind uint8

const (
	// TxnRead only reads: one moment of the database, and it holds up nobody.
	TxnRead TxnKind = iota
	// TxnExclusive is the database's one writer from its beginning to its end.
	TxnExclusive
	// TxnOptimistic may write, and runs beside other writers on a copy of its own.
	TxnOptimistic
)

func (k TxnKind) String() string {
	return name([]string{"read", "exclusive", "optimistic"}, int(k), "transaction kind")
}

func name(names []string, i int, what string) string {
	if i >= 0 && i < len(names) {
		return names[i]
	}
	return fmt.Sprintf("%s %d", what, i)
}

// ------------------------------------------------------------------ types

// The tags of the types, as on the wire.
const (
	TagBool          uint8 = 1
	TagInt           uint8 = 2
	TagFloat         uint8 = 3
	TagDecimal       uint8 = 4
	TagText          uint8 = 5
	TagBytes         uint8 = 6
	TagUUID          uint8 = 7
	TagTimestamp     uint8 = 8
	TagDate          uint8 = 9
	TagJSON          uint8 = 10
	TagList          uint8 = 11
	TagDecimalScaled uint8 = 12
)

// Type is a column's type. Use the variables and helpers: TypeInt,
// DecimalType(15, 2), ListType(TypeText).
type Type struct {
	// Tag is the type's tag on the wire.
	Tag uint8
	// Of is the type of a list's items, and nil for every other type.
	Of *Type
	// Precision and Scale are those of a decimal(p, s) (Tag 12).
	Precision uint8
	Scale     uint8
}

// The types without parameters.
var (
	TypeBool      = Type{Tag: TagBool}
	TypeInt       = Type{Tag: TagInt}
	TypeFloat     = Type{Tag: TagFloat}
	TypeDecimal   = Type{Tag: TagDecimal} // a decimal of any precision and scale
	TypeText      = Type{Tag: TagText}
	TypeBytes     = Type{Tag: TagBytes}
	TypeUUID      = Type{Tag: TagUUID}
	TypeTimestamp = Type{Tag: TagTimestamp}
	TypeDate      = Type{Tag: TagDate}
	TypeJSON      = Type{Tag: TagJSON}
)

// ListType is a list of items of one type.
func ListType(of Type) Type { return Type{Tag: TagList, Of: &of} }

// DecimalType is SQL's NUMERIC(precision, scale). The scale is at most
// the precision and at most 30; the codec refuses any other.
func DecimalType(precision, scale uint8) Type {
	return Type{Tag: TagDecimalScaled, Precision: precision, Scale: scale}
}

var typeNames = []string{"", "bool", "int", "float", "decimal", "text", "bytes", "uuid", "timestamp", "date", "json"}

func (t Type) String() string {
	switch {
	case t.Tag == TagList && t.Of != nil:
		return "list of " + t.Of.String()
	case t.Tag == TagDecimalScaled:
		return fmt.Sprintf("decimal(%d, %d)", t.Precision, t.Scale)
	case t.Tag >= TagBool && t.Tag <= TagJSON:
		return typeNames[t.Tag]
	}
	return fmt.Sprintf("type %d", t.Tag)
}

// ------------------------------------------------------------ expressions

// Node is one expression. It is one of the types below.
type Node interface{ isNode() }

// Lit is a constant: any value the package database can write.
type Lit struct{ Value any }

// Column is a column, optionally of one named table (or alias) of the
// query. Without a table, the innermost table that has the column.
type Column struct {
	Table *string
	Name  string
}

// Excluded is, in an upsert's update, the value the insert proposed.
type Excluded struct{ Name string }

// Old is, in an update's returning, the column as it was before.
type Old struct{ Name string }

// Depth is, in a tree walk, how many steps from a start row.
type Depth struct{}

// Rank is, in a full-text search, how well the row matches.
type Rank struct{}

// Not is the negation of its expression.
type Not struct{ Expr Node }

// And is true when every part is; an empty list is true.
type And struct{ Parts []Node }

// Or is true when any part is; an empty list is false.
type Or struct{ Parts []Node }

// Cmp is a comparison.
type Cmp struct {
	Op          CmpOp
	Left, Right Node
}

// IsNull is IS NULL, or IS NOT NULL when Negated.
type IsNull struct {
	Expr    Node
	Negated bool
}

// In is whether the value equals an item of the list.
type In struct {
	Expr, List Node
	Negated    bool
}

// Like is SQL's LIKE.
type Like struct {
	Expr, Pattern   Node
	CaseInsensitive bool
	Negated         bool
}

// Arith is arithmetic on two values.
type Arith struct {
	Op          ArithOp
	Left, Right Node
}

// Neg is the value negated.
type Neg struct{ Expr Node }

// Call is a function called with its arguments.
type Call struct {
	Func Func
	Args []Node
}

// Branch is one WHEN ... THEN ... of a Case.
type Branch struct{ When, Then Node }

// Case is the value of the first branch whose condition is true, else
// Otherwise, else NULL.
type Case struct {
	Branches  []Branch
	Otherwise Node
}

// Cast converts a value to a type. A Lenient one gives NULL where the
// value cannot be converted, instead of an error.
type Cast struct {
	Expr    Node
	To      Type
	Lenient bool
}

// ListOf is a list of the items' values.
type ListOf struct{ Items []Node }

// Agg is an aggregate.
type Agg struct {
	Func     AggFunc
	Arg      Node
	Filter   Node
	Distinct bool
}

// Subquery is a query inside an expression.
type Subquery struct {
	Query QuerySpec
	Kind  SubqueryKind
}

// Param is, in a prepared statement, the Nth value it is run with,
// counting from 0.
type Param struct{ N uint32 }

func (Lit) isNode()      {}
func (Column) isNode()   {}
func (Excluded) isNode() {}
func (Old) isNode()      {}
func (Depth) isNode()    {}
func (Rank) isNode()     {}
func (Not) isNode()      {}
func (And) isNode()      {}
func (Or) isNode()       {}
func (Cmp) isNode()      {}
func (IsNull) isNode()   {}
func (In) isNode()       {}
func (Like) isNode()     {}
func (Arith) isNode()    {}
func (Neg) isNode()      {}
func (Call) isNode()     {}
func (Case) isNode()     {}
func (Cast) isNode()     {}
func (ListOf) isNode()   {}
func (Agg) isNode()      {}
func (Subquery) isNode() {}
func (Param) isNode()    {}

// ---------------------------------------------------------------- queries

// Select is one named value a query returns.
type Select struct {
	Name string
	Expr Node
}

// OrderSpec is one key of an order_by.
type OrderSpec struct {
	Expr Node
	Desc bool
	// NullsLast says where NULLs go. Nil puts them last ascending and
	// first descending, as Postgres does.
	NullsLast *bool
}

// BoundKind says what one end of a key range is.
type BoundKind uint8

const (
	// Unbounded: no bound.
	Unbounded BoundKind = iota
	// Included: a bound that is part of the range.
	Included
	// ExcludedBound: a bound that is not.
	ExcludedBound
)

// BoundSpec is one end of a key range: a prefix of the key.
type BoundSpec struct {
	Kind   BoundKind
	Values []Node
}

// KeyRangeSpec is a span of keys.
type KeyRangeSpec struct {
	Lower, Upper BoundSpec
	// Nulls makes a NULL in a bound stand for the keys that are NULL.
	Nulls bool
}

// Access is a query's way into its table: one of Primary, Index, Walk,
// Search and Whole.
type Access interface{ isAccess() }

// Primary reads rows by primary key, in key order.
type Primary struct {
	Ranges  []KeyRangeSpec
	Reverse bool
}

// Index reads rows through an index, in the index's order.
type Index struct {
	Index   string
	Ranges  []KeyRangeSpec
	Reverse bool
}

// Walk reads the rows of a tree held in one table.
type Walk struct {
	Start     [][]Node
	Parent    string
	Direction Direction
	Index     *string
	Prune     Node
	Stop      Node
	MaxDepth  uint32
}

// Search reads the rows matching a full-text search, through a full-text index.
type Search struct {
	Index       string
	Prefix      []Node
	Query       Node
	MatchPrefix bool
}

// Whole reads every row of the table in primary key order, whatever the
// filter: the server chooses no other way in.
type Whole struct{}

func (Primary) isAccess() {}
func (Index) isAccess()   {}
func (Walk) isAccess()    {}
func (Search) isAccess()  {}
func (Whole) isAccess()   {}

// EveryRow is every row of a table, by primary key.
func EveryRow() Access {
	return Primary{Ranges: []KeyRangeSpec{{Lower: BoundSpec{Kind: Unbounded}, Upper: BoundSpec{Kind: Unbounded}}}}
}

// JoinSpec is another query, run once for each row so far.
type JoinSpec struct {
	Kind  JoinKind
	Query QuerySpec
}

// QuerySpec is a read as the wire carries it.
type QuerySpec struct {
	Table string
	Alias *string
	// Access is the way in. Nil is written as EveryRow.
	Access  Access
	Joins   []JoinSpec
	Unnest  *Select
	Filter  Node
	GroupBy []Node
	Having  Node
	OrderBy []OrderSpec
	Offset  uint64
	Limit   *uint64
	// Select is empty for every column of Table.
	Select    []Select
	Distinct  bool
	WithTotal bool
}

// Assign is one column given a value.
type Assign struct {
	Column string
	Value  Node
}

// ConflictKind is what an insert does with a row that breaks a unique index.
type ConflictKind uint8

const (
	// ConflictFail fails the insert.
	ConflictFail ConflictKind = iota
	// ConflictDoNothing skips the row.
	ConflictDoNothing
	// ConflictDoUpdate updates the existing row instead.
	ConflictDoUpdate
)

// OnConflictSpec is what an insert does on a conflict.
type OnConflictSpec struct {
	Kind ConflictKind
	// Target is the unique index; a DoUpdate must name one.
	Target *string
	Set    []Assign
	Filter Node
}

// InsertSpec is an insert as the wire carries it.
type InsertSpec struct {
	Table   string
	Columns []string
	// Rows are the rows to insert, unused when Query is given.
	Rows       [][]Node
	Query      *QuerySpec
	OnConflict OnConflictSpec
	Returning  []Select
}

// UpdateSpec changes the rows a query finds.
type UpdateSpec struct {
	Rows      QuerySpec
	Set       []Assign
	Returning []Select
}

// DeleteSpec removes the rows a query finds.
type DeleteSpec struct {
	Rows      QuerySpec
	Returning []Select
}

// ----------------------------------------------------------------- schema

// ColumnSpec is a column of a table.
type ColumnSpec struct {
	Name          string
	Type          Type
	Nullable      bool
	Default       Node
	AutoIncrement bool
	// KeepStart is how many bytes of the start of a large text or bytes
	// value the row keeps, so that a read of its start needs no second
	// lookup: 0 for none, at most 1,024.
	KeepStart uint32
}

// IndexKey is one key of an index.
type IndexKey struct {
	Expr Node
	Desc bool
	// Each: the expression gives a list, and the row is indexed once
	// under each distinct item.
	Each bool
}

// TextField is one field of a full-text index.
type TextField struct {
	Expr Node
	// Weight is how much a match in this field counts toward the rank.
	Weight float64
}

// IndexSpec is an index of a table.
type IndexSpec struct {
	Name   string
	Keys   []IndexKey
	Unique bool
	Filter Node
	// TextConfig is, for a full-text index, how its text is cut into
	// words; nil for an ordinary, ordered index.
	TextConfig *TextConfig
	TextFields []TextField
	// Summary is, for a summary index, what each of its groups is read
	// as; nil for any other kind.
	Summary *Summary
}

// Summary is what a summary index keeps: one entry per distinct value of
// its keys (a group), holding totals of the rows under it.
type Summary struct {
	// Names are the names a group's row gives its keys, one per key.
	Names []string
	// Totals are the totals kept for each group, read under their names
	// after the keys.
	Totals []Total
}

// Total is a total a summary index keeps for each group: an aggregate,
// count(), count(x), sum(x), min(x) or max(x), with or without a filter.
type Total struct {
	Name string
	Expr Node
}

// ForeignKey points at the parent's primary key, or at the columns of one
// of its unique indexes.
type ForeignKey struct {
	Name     string
	Columns  []string
	RefTable string
	// RefColumns is empty for the parent's primary key.
	RefColumns []string
	OnDelete   OnDelete
}

// Check is a condition every row must meet.
type Check struct {
	Name string
	Expr Node
}

// TableSpec is a table's definition.
type TableSpec struct {
	Name        string
	Columns     []ColumnSpec
	PrimaryKey  []string
	Indexes     []IndexSpec
	ForeignKeys []ForeignKey
	Checks      []Check
	Volatile    bool
}

// Column is the column of that name, or nil.
func (t TableSpec) Column(name string) *ColumnSpec {
	for i := range t.Columns {
		if t.Columns[i].Name == name {
			return &t.Columns[i]
		}
	}
	return nil
}

// Index is the index of that name, or nil.
func (t TableSpec) Index(name string) *IndexSpec {
	for i := range t.Indexes {
		if t.Indexes[i].Name == name {
			return &t.Indexes[i]
		}
	}
	return nil
}
