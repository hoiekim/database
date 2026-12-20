package database

// The builders say what the Rust client's builders say.
//
// Each request here is written with this client's builders the way
// protocol/tests/vectors.rs writes it with the Rust ones, and must come
// out as the same bytes: so QueryTable(..).Filter(..).Filter(..),
// KeyWithin, Returning and the rest mean the same in both.

import (
	"encoding/hex"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/hoiekim/database/clients/go/ast"
)

type vector struct{ hex, timeoutMs string }

func vectorsByName(t *testing.T) map[string]vector {
	t.Helper()
	out := map[string]vector{}
	for _, v := range loadFixtures(t).Vectors {
		out[v.Name] = vector{v.Hex, v.TimeoutMs}
	}
	return out
}

func sameAs(t *testing.T, vectors map[string]vector, name string, req request) {
	t.Helper()
	v, found := vectors["request."+name]
	if !found {
		t.Fatalf("no vector request.%s", name)
	}
	want := v.hex
	encoded, err := encodeRequest(req, u64(v.timeoutMs), nil)
	if err != nil {
		t.Fatalf("%s: %v", name, err)
	}
	if got := hex.EncodeToString(encoded); got != want {
		t.Errorf("%s: encoded as\n%s\nnot\n%s", name, got, want)
	}
}

var one = UUID{1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1}

func sampleQuery() Query {
	return QueryTable("mails").
		Alias("m").
		Index("mails_user_date", KeyWithin([]any{one}, Unbounded, Exclusive(5))).
		Reverse().
		Join(QueryTable("map").Alias("x").Key(Col("m.user_id"), "INBOX", Col("m.mail_id"))).
		LeftJoin(QueryTable("users").Alias("u").Key(Col("m.user_id")).Limit(1)).
		Each("address", Col("to").JSONPluck("address")).
		Filter(Col("expunged").Eq(false).And(Col("subject").ILike("%hi%")).And(Col("cc").IsNull().Not())).
		Filter(Any(Col("a").InList([]int{1, 2}), Exists(QueryTable("t").Key(Col("m.id"))))).
		GroupBy(Col("user_id")).
		Having(Count().Gt(1)).
		OrderBy(Col("date").Desc().NullsLast()).
		OrderBy(Max(Col("date")).Filter(Col("read").Eq(false))).
		Offset(3).
		Limit(10).
		Select("n", Count().Distinct()).
		Select("score", When(Col("x").Gt(1), Col("x").Mul(2).Add(1), Null()).Cast(TypeFloat)).
		Select("j", Col("doc").JSONText("a", 0)).
		Select("s", Scalar(QueryTable("t").Planned().Select("m", Max(Col("v"))))).
		Distinct().
		WithTotal()
}

func sampleTable() TableDef {
	return NewTable("users").
		Column(NewColumn("id", TypeUUID).DefaultRandomUUID()).
		Column(NewColumn("email", TypeText).Nullable()).
		Column(NewColumn("n", TypeInt).AutoIncrement()).
		Column(NewColumn("amount", DecimalType(15, 2)).Default(0)).
		Column(NewColumn("ratio", TypeDecimal).Nullable()).
		Column(NewColumn("tags", ListType(TypeText)).Default([]string{})).
		Column(NewColumn("grid", ListType(ListType(TypeInt))).Nullable()).
		Column(NewColumn("at", TypeTimestamp).DefaultNow()).
		Column(NewColumn("day", TypeDate).Nullable()).
		Column(NewColumn("flag", TypeBool).Default(false)).
		Column(NewColumn("score", TypeFloat).Default(1.5)).
		Column(NewColumn("blob", TypeBytes).Nullable()).
		Column(NewColumn("doc", TypeJSON).Nullable()).
		Column(NewColumn("account", TypeUUID).Nullable()).
		Column(NewColumn("body", TypeText).Nullable().KeepStart(256)).
		Column(NewColumn("note", TypeBytes).KeepStart(1024).Default([]byte{})).
		PrimaryKey("id").
		Unique("users_n", "n").
		Index(NewIndex("users_email").OnExpr(Col("email").Lower()).Unique().Filter(Col("email").IsNotNull())).
		Index(NewIndex("users_tags").On("id").OnEach(Col("tags")).OnDesc("at")).
		Index(NewIndex("users_text").On("id").FullText(English, Field(Col("email"), 1.0), Field(Col("doc").JSONText("bio"), 0.4))).
		Index(NewIndex("users_words").FullText(Simple, Field(Col("email"), 1.0))).
		Index(NewIndex("users_totals").Summary(nil, Total("count", Count()))).
		Index(NewIndex("users_by_tag").On("account").OnEach(Col("tags")).Filter(Col("flag").Eq(false)).Summary(
			[]string{"account", "tag"},
			Total("count", Count().Filter(Col("email").IsNotNull())),
			Total("amount", Sum(Col("amount"))),
			Total("first", Min(Col("n"))),
			Total("last", Max(Col("at"))))).
		ForeignKey([]string{"id"}, "accounts", Cascade).
		ForeignKey([]string{"account"}, "accounts", SetNull).
		ForeignKeyTo([]string{"email"}, "addresses", []string{"address"}, Restrict).
		Check("positive", Col("n").Ge(0)).
		Volatile()
}

func TestQueries(t *testing.T) {
	v := vectorsByName(t)
	query := func(name string, q Query) { t.Helper(); sameAs(t, v, "query."+name, queryRequest(q.Spec())) }
	query("table", QueryTable("mails").Planned())
	query("key", QueryTable("mails").Key(7))
	query("keys", QueryTable("mails").Keys([]any{1, "a"}, []any{2, "b"}))
	query("range", QueryTable("mails").Range(NewKeyRange(Exclusive(10), Unbounded)).Limit(50))
	query("index", QueryTable("mails").Index("mails_user_date", KeyEq(one)).Limit(50))
	query("index_ranges", QueryTable("mails").IndexRanges("mails_user_date",
		KeyEq(1), KeyIs(nil), AllKeys(), NewKeyRange(Inclusive(1, 2), Exclusive(3)).Nulls()))
	query("sample", sampleQuery())
	query("row", QueryRow().Select("taken", Exists(QueryTable("t").Key(1))).Select("at", Now()))
	query("columns", QueryTable("mails").Alias("m").Planned().Columns("m.subject", "date"))
	query("ancestors", QueryTable("pages").Ancestors([][]any{{9}}, "parent_id"))
	query("descendants", QueryTable("pages").
		Descendants([][]any{{1}, {2}}, "parent_id", "pages_parent").
		Prune(Col("deleted_at").IsNull()).
		StopAt(Col("id").Eq(9)).
		MaxDepth(5).
		Select("d", Depth()))
	query("search", QueryTable("mails").Search("mails_search", []any{1}, "hello world").MatchPrefix().OrderBy(Rank().Desc()))
	query("order", QueryTable("t").Planned().OrderBy(Col("a")).OrderBy(Col("b").Desc()).OrderBy(Col("c").Asc().NullsFirst()).OrderBy(Col("d").Desc().NullsLast()))
}

func TestEveryExpression(t *testing.T) {
	sameAs(t, vectorsByName(t), "query.every_expression", queryRequest(QueryTable("t").Planned().
		Select("value", Val("x")).
		Select("column", Col("a")).
		Select("qualified", Col("t.a")).
		Select("excluded", Excluded("a")).
		Select("old", Old("a")).
		Select("depth", Depth()).
		Select("rank", Rank()).
		Select("not", Col("a").Not()).
		Select("and", All()).
		Select("or", Any(Col("a"), Col("b"), Col("c"))).
		Select("is_null", Col("a").IsNull()).
		Select("is_not_null", Col("a").IsNotNull()).
		Select("in", Col("a").InList([]string{"x", "y"})).
		Select("not_in", Col("a").NotInList(ListOf(QueryTable("u").Planned().Columns("a")))).
		Select("like", Col("a").Like(`a\%%`)).
		Select("not_like", Col("a").NotLike("_")).
		Select("ilike", Col("a").ILike("%A%")).
		Select("neg", Col("a").Neg()).
		Select("case", Case([]WhenThen{{Col("a").Gt(1), "many"}, {Col("a").Eq(1), "one"}}, nil)).
		Select("when", When(Col("a").IsNull(), 0, Col("a"))).
		Select("cast", Col("a").Cast(DecimalType(15, 2))).
		Select("try_cast", Col("a").TryCast(ListType(TypeUUID))).
		Select("list", List(Col("a"), 1).Lt(List(2, 3))).
		Select("count", Count()).
		Select("count_distinct", Count().Distinct().Filter(Col("a").Gt(0))).
		Select("scalar", Scalar(QueryTable("u").Key(Col("t.a")).Columns("b"))).
		Select("exists", Exists(QueryTable("u").Key(Col("t.a")))).
		Select("between", Col("a").Between(1, 9)).
		Select("span", Now().Sub(Minutes(5))).
		Spec()))
}

func TestEveryFunctionAndOperator(t *testing.T) {
	v := vectorsByName(t)
	every := QueryRow()
	// In the order the fixtures list them, which is the server's.
	functions := loadFixtures(t).Tables["functions"]
	for _, f := range orderedFunctions(t, functions) {
		every = every.Select(f.String(), Call(f, Col("a")))
	}
	sameAs(t, v, "query.every_function", queryRequest(every.Spec()))
	every = QueryTable("t").Planned()
	for _, op := range ast.CmpOps() {
		every = every.Select(op.String(), Expr{ast.Cmp{Op: op, Left: Col("a").Node(), Right: Val(1).Node()}})
	}
	for _, op := range ast.ArithOps() {
		every = every.Select(op.String(), Expr{ast.Arith{Op: op, Left: Col("a").Node(), Right: Val(2).Node()}})
	}
	for _, f := range ast.AggFuncs() {
		every = every.Select(f.String(), Expr{ast.Agg{Func: f, Arg: Col("a").Node()}})
	}
	sameAs(t, v, "query.every_operator", queryRequest(every.Spec()))
}

// orderedFunctions is the functions in the order of the fixtures' JSON
// object, which encoding/json does not keep: read from the file's text.
func orderedFunctions(t *testing.T, numbers map[string]int) []ast.Func {
	t.Helper()
	var out []ast.Func
	for _, f := range ast.Funcs() {
		if _, found := numbers[f.String()]; !found {
			t.Fatalf("the server has no function %s", f)
		}
	}
	data, err := os.ReadFile(filepath.Join(repository(), "protocol", "fixtures", "vectors.json"))
	if err != nil {
		t.Fatal(err)
	}
	text := string(data)
	start := strings.Index(text, `"functions"`)
	end := strings.Index(text[start:], "}")
	section := text[start : start+end]
	type at struct {
		f   ast.Func
		pos int
	}
	var found []at
	for _, f := range ast.Funcs() {
		found = append(found, at{f, strings.Index(section, `"`+f.String()+`"`)})
	}
	for len(found) > 0 {
		first := 0
		for i := range found {
			if found[i].pos < found[first].pos {
				first = i
			}
		}
		out = append(out, found[first].f)
		found = append(found[:first], found[first+1:]...)
	}
	return out
}

func TestTheOperatorsAndSpansAreTheirMethods(t *testing.T) {
	same := func(got, want any) {
		t.Helper()
		if !reflect.DeepEqual(got, want) {
			t.Errorf("%#v, not %#v", got, want)
		}
	}
	same(Span(1500*1e6).Node(), ast.Lit{Value: int64(1_500_000)})
	same(Span(-500).Node(), ast.Lit{Value: int64(-1)})
	same(Span(-499).Node(), ast.Lit{Value: int64(0)})
	same(Span(1499).Node(), ast.Lit{Value: int64(1)})
	same(Seconds(2).Node(), ast.Lit{Value: int64(2_000_000)})
	same(Minutes(2).Node(), ast.Lit{Value: int64(120_000_000)})
	same(Hours(2).Node(), ast.Lit{Value: int64(7_200_000_000)})
	same(Days(1).Node(), ast.Lit{Value: int64(86_400_000_000)})
	same(LikeEscape(`50%_\`), `50\%\_\\`)
	// A path is a list of keys, each its own argument.
	same(Col("d").JSON("device").Node(), ast.Call{Func: ast.FuncJSONGet, Args: []ast.Node{Col("d").Node(), ast.Lit{Value: "device"}}})
	same(Col("d").JSONText("a", 1).Node(), ast.Call{Func: ast.FuncJSONGetText, Args: []ast.Node{Col("d").Node(), ast.Lit{Value: "a"}, ast.Lit{Value: int64(1)}}})
	// Go's integers and slices are the database's int and list.
	same(Val(uint8(7)).Node(), ast.Lit{Value: int64(7)})
	same(Val([]int32{1, 2}).Node(), ast.Lit{Value: []any{int64(1), int64(2)}})
	same(Val(map[string]int{"a": 1}).Node(), ast.Lit{Value: JSON(`{"a":1}`)})
	seven := 7
	same(Val(&seven).Node(), ast.Lit{Value: int64(7)})
	same(Val((*int)(nil)).Node(), ast.Lit{Value: nil})
	// And, Or and Filter gather their parts into one list.
	same(Col("a").And(1).And(2).Node(), ast.And{Parts: []ast.Node{Col("a").Node(), ast.Lit{Value: int64(1)}, ast.Lit{Value: int64(2)}}})
	same(Col("a").Or(1).Or(2).Node(), ast.Or{Parts: []ast.Node{Col("a").Node(), ast.Lit{Value: int64(1)}, ast.Lit{Value: int64(2)}}})
	// Filter and Distinct are for aggregates only.
	same(Col("a").Filter(true), Col("a"))
	same(Col("a").Distinct(), Col("a"))
	// A walk's settings change nothing on a query that is not a walk.
	same(QueryTable("t").Planned().MaxDepth(3).Prune(true).StopAt(true).MatchPrefix(), QueryTable("t").Planned())
	same(QueryTable("t").Ancestors([][]any{{1}}, "p").Reverse(), QueryTable("t").Ancestors([][]any{{1}}, "p"))
}

func encodeQuery(q Query) error {
	_, err := encodeRequest(queryRequest(q.Spec()), 0, nil)
	return err
}

func TestANumberPastItsFieldsWidthIsRefused(t *testing.T) {
	refused := func(what string, q Query, wants string) {
		t.Helper()
		err := encodeQuery(q)
		if err == nil || !strings.Contains(err.Error(), wants) {
			t.Errorf("%s: %v", what, err)
		}
		if _, isDb := CodeOf(err); isDb {
			t.Errorf("%s: refused as the server's error %v, though nothing was sent", what, err)
		}
	}
	if err := encodeQuery(QueryTable("t").Ancestors([][]any{{1}}, "parent").MaxDepth(1<<32 - 1)); err != nil {
		t.Error(err)
	}
	refused("scale above the precision", QueryTable("t").Planned().Select("x", Col("a").Cast(DecimalType(2, 3))), "decimal(2, 3)")
	refused("scale above 30", QueryTable("t").Planned().Select("x", Col("a").Cast(DecimalType(40, 31))), "decimal(40, 31)")
	refused("seconds past 64 bits", QueryTable("t").Planned().Select("x", Col("a").Add(Seconds(10_000_000_000_000))), "10000000000000000000")
	refused("days past 64 bits", QueryTable("t").Planned().Select("x", Col("a").Add(Days(110_000_000))), "9504000000000000000")
	refused("an unsigned integer past 63 bits", QueryTable("t").Planned().Select("x", Val(uint64(1<<63))), "9223372036854775808")
	refused("a query as a value", QueryTable("t").Planned().Filter(Col("a").Eq(QueryTable("u").Planned())), "Scalar, Exists or ListOf")
	refused("a comparison number past the table", QueryTable("t").Planned().Filter(Expr{ast.Cmp{Op: 8, Left: Col("a").Node(), Right: Col("b").Node()}}), "comparison")
}

func TestAnUpsertMustNameItsIndex(t *testing.T) {
	spec := InsertInto("t").Set("a", 1).Spec()
	spec.OnConflict = ast.OnConflictSpec{Kind: ast.ConflictDoUpdate}
	if _, err := encodeRequest(insertRequest(spec), 0, nil); err == nil || !strings.Contains(err.Error(), "unique index") {
		t.Error(err)
	}
}

func TestNestingDeeperThanTheServerReadsIsRefused(t *testing.T) {
	deep := Col("a")
	for range MaxDepth - 2 {
		deep = deep.Not()
	}
	// The query is a level, and so is each expression in it.
	if err := encodeQuery(QueryTable("t").Planned().Filter(deep)); err != nil {
		t.Errorf("%d levels: %v", MaxDepth, err)
	}
	if err := encodeQuery(QueryTable("t").Planned().Filter(deep.Not())); err == nil || !strings.Contains(err.Error(), "nests deeper") {
		t.Errorf("%d levels: %v", MaxDepth+1, err)
	}
	// A list that holds itself ends in that error, not a crash.
	loop := []any{nil}
	loop[0] = loop
	if err := encodeQuery(QueryRow().Select("x", Expr{ast.Lit{Value: loop}})); err == nil || !strings.Contains(err.Error(), "nests deeper") {
		t.Error(err)
	}
	// So does one given to Val, which copies it first, and so do one
	// that holds itself twice and a pointer that points at itself.
	twice := []any{nil, nil}
	twice[0], twice[1] = twice, twice
	var self any
	self = &self
	for _, looped := range []any{loop, twice, &self} {
		if err := encodeQuery(QueryRow().Select("x", Val(looped))); err == nil || !strings.Contains(err.Error(), "nests deeper") {
			t.Error(err)
		}
	}
}

func TestWrites(t *testing.T) {
	v := vectorsByName(t)
	sameAs(t, v, "insert.upsert", insertRequest(InsertInto("t").
		Columns("a", "b").
		Values(1, Now().Add(Seconds(5))).
		Values(2, nil).
		OnConflictUpdate(Primary).
		Update("b", Excluded("b")).
		UpdateExcluded("a").
		UpdateWhere(Col("b").Lt(Excluded("b"))).
		Returning("a").
		ReturningExpr("old_b", Old("b")).
		Spec()))
	sameAs(t, v, "insert.set", insertRequest(InsertInto("users").Set("username", "ann").Set("age", 30).Returning("id", "created").Spec()))
	sameAs(t, v, "insert.from_query", insertRequest(InsertInto("t").Columns("a").FromQuery(QueryTable("s").Planned().Columns("a")).OnConflictDoNothing().Spec()))
	sameAs(t, v, "insert.do_nothing_on", insertRequest(InsertInto("t").Set("a", 1).OnConflictDoNothingOn("t_a").ReturningAll().Spec()))
	sameAs(t, v, "insert.empty", insertRequest(InsertInto("t").Spec()))
	sameAs(t, v, "update.rows", updateRequest(UpdateRows(sampleQuery()).Set("hits", Col("hits").Add(1)).Returning("hits").ReturningExpr("was", Old("hits")).Spec()))
	sameAs(t, v, "update.key", updateRequest(UpdateTable("auth_codes").Key([]byte{1, 2, 3}).Filter(Col("used_at").IsNull()).Set("used_at", Now()).Returning("m.client_id").Spec()))
	sameAs(t, v, "delete.index", deleteRequest(DeleteFrom("t").Index("t_a", KeyEq(1)).Filter(Col("b").Lt(Now())).Returning("a").Spec()))
	sameAs(t, v, "delete.key", deleteRequest(DeleteFrom("access").Key("u", "svc").ReturningAll().Spec()))
}

func TestAnInsertsSourceIsRowsOrAQuery(t *testing.T) {
	fromQuery := InsertInto("t").Columns("a").FromQuery(QueryTable("s").Planned())
	if spec := fromQuery.Values(1).Spec(); spec.Query != nil || len(spec.Rows) != 1 {
		t.Errorf("values after a query: %#v", spec)
	}
	if spec := fromQuery.Set("b", 2).Spec(); spec.Query != nil || !reflect.DeepEqual(spec.Columns, []string{"a", "b"}) || len(spec.Rows) != 1 || len(spec.Rows[0]) != 1 {
		t.Errorf("a set after a query: %#v", spec)
	}
	// The conflict update's settings do nothing without OnConflictUpdate.
	if spec := InsertInto("t").Set("a", 1).Update("a", 2).UpdateExcluded("a").UpdateWhere(true).Spec(); !reflect.DeepEqual(spec.OnConflict, ast.OnConflictSpec{}) {
		t.Errorf("%#v", spec.OnConflict)
	}
}

func TestABuilderIsNotChangedByWhatIsBuiltFromIt(t *testing.T) {
	base := QueryTable("t").Planned().Filter(Col("a").Eq(1))
	narrowed := base.Filter(Col("b").Eq(2)).Limit(1)
	if base.Spec().Limit != nil {
		t.Error("the limit reached the base")
	}
	if _, isCmp := base.Spec().Filter.(ast.Cmp); !isCmp {
		t.Errorf("the base's filter is %#v", base.Spec().Filter)
	}
	if _, isAnd := narrowed.Spec().Filter.(ast.And); !isAnd {
		t.Errorf("the narrowed filter is %#v", narrowed.Spec().Filter)
	}
	insert := InsertInto("t").Set("a", 1)
	insert.Set("b", 2)
	if !reflect.DeepEqual(insert.Spec().Columns, []string{"a"}) || len(insert.Spec().Rows[0]) != 1 {
		t.Errorf("%#v", insert.Spec())
	}
	// Two builders made from one do not share where they add.
	selected := QueryTable("t").Planned().Select("a", 1)
	left, right := selected.Select("b", 2), selected.Select("c", 3)
	if left.Spec().Select[1].Name != "b" || right.Spec().Select[1].Name != "c" {
		t.Errorf("%v %v", left.Spec().Select, right.Spec().Select)
	}
	and := Col("a").And(1)
	first, second := and.And(2), and.And(3)
	if !reflect.DeepEqual(first.Node().(ast.And).Parts[2], ast.Lit{Value: int64(2)}) || !reflect.DeepEqual(second.Node().(ast.And).Parts[2], ast.Lit{Value: int64(3)}) {
		t.Errorf("%#v %#v", first, second)
	}
	// A slice given as a value is copied.
	values := []int{1, 2}
	in := Col("a").InList(values)
	values[0] = 9
	if !reflect.DeepEqual(in.Node().(ast.In).List, ast.Lit{Value: []any{int64(1), int64(2)}}) {
		t.Errorf("%#v", in.Node())
	}
}

func TestSchema(t *testing.T) {
	v := vectorsByName(t)
	sameAs(t, v, "ddl.create_table", createTableRequest(sampleTable().Spec(), true))
	sameAs(t, v, "ddl.create_table.small", createTableRequest(NewTable("t").Column(NewColumn("a", TypeInt)).PrimaryKey("a").Spec(), false))
	sameAs(t, v, "ddl.add_column", addColumnRequest("t", NewColumn("c", TypeJSON).Nullable().Spec(), true))
	sameAs(t, v, "ddl.create_index", createIndexRequest("t", NewIndex("i").On("a").Spec(), false))
	sameAs(t, v, "ddl.add_column.keep_start", addColumnRequest("t", NewColumn("body", TypeText).Nullable().KeepStart(200).Spec(), false))
}
