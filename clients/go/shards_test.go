package database

// A sharded database: the hash of a shard key, the shard map, where a
// statement is sent by it, and what the client sends a server played
// here that says its database is sharded.

import (
	"context"
	"encoding/hex"
	"slices"
	"strings"
	"testing"

	"github.com/hoiekim/database/clients/go/ast"
)

// key is the bytes of a shard key's values, as the wire has them.
func key(t *testing.T, values ...any) []byte {
	t.Helper()
	var out []byte
	for _, v := range values {
		b, ok := valueBytes(v)
		if !ok {
			t.Fatalf("%v cannot be written", v)
		}
		out = append(out, b...)
	}
	return out
}

// docs/PROTOCOL.md, "The shard map": every client is held to these.
func TestTheHashOfAShardKeyIsTheOneTheDocumentGives(t *testing.T) {
	for _, c := range []struct {
		key  []any
		hash uint32
	}{
		{[]any{1}, 0xff5386ce},
		{[]any{2}, 0x6258b25d},
		{[]any{"ann"}, 0xa23f0cc3},
		{[]any{1, "ann"}, 0x1bbe63a2},
		{nil, 0xab3e7c0b},
	} {
		if got := shardHash(key(t, c.key...)); got != c.hash {
			t.Errorf("%v hashes to %#x, not %#x", c.key, got, c.hash)
		}
	}
	// Of four shards of two bits each, Int(1) is in shard 2 and Int(2)
	// in shard 1; a database of one shard holds every key.
	four := []uint8{2, 2, 2, 2}
	for value, want := range map[int64]uint32{1: 2, 2: 1} {
		if got, ok := shardOf(four, shardHash(key(t, value))); !ok || got != want {
			t.Errorf("Int(%d) is in shard %d (%v), not %d", value, got, ok, want)
		}
	}
	if !holds(0, 0, 0xdeadbeef) || !holds(7, 32, 7) || holds(7, 32, 8) {
		t.Error("holds")
	}
	// Four shards, of which shard 1 has split into 1 and 5, each of
	// three bits: every key is held by one of them.
	after := []uint8{2, 3, 2, 2, 0, 3}
	for n := range 4096 {
		h := shardHash(key(t, n))
		var holders []int
		for _, s := range []int{0, 1, 2, 3, 5} {
			if holds(uint32(s), after[s], h) {
				holders = append(holders, s)
			}
		}
		if len(holders) != 1 {
			t.Fatalf("%d is held by %v", n, holders)
		}
	}
}

// A key counts only as a value of its column's own type.
func TestAKeyFallsInAShardOnlyAsAValueOfItsColumnsOwnType(t *testing.T) {
	for _, c := range []struct {
		typ   ast.Type
		value any
		ok    bool
	}{
		{TypeInt, 5, true},
		{TypeInt, int8(5), true},
		{TypeInt, "5", false},
		{TypeInt, 5.0, false},
		{TypeTimestamp, 5, false},
		{TypeTimestamp, Timestamp(5), true},
		{TypeText, nil, false},
		{TypeText, JSON(`"a"`), false},
		{TypeFloat, 5.0, false},
		{TypeBool, false, true},
		{TypeDate, Date(3), true},
	} {
		if _, ok := stored(c.typ, normalize(c.value)); ok != c.ok {
			t.Errorf("%v for a column of %v: %v", c.value, c.typ, ok)
		}
	}
}

// docs/PROTOCOL.md's map of shop: four shards, orders split by one
// column, items a reference table.
const shopMap = "map 3\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\n"

func TestTheShardMapIsReadAsTheDocumentWritesIt(t *testing.T) {
	orders, items := ordersAndItems()
	m, err := parseShardMap(shopMap, []ast.TableSpec{orders.spec, items.spec})
	if err != nil {
		t.Fatal(err)
	}
	if m.version != 3 || !slices.Equal(m.bits, []uint8{2, 2, 2, 2}) || len(m.tables) != 2 {
		t.Fatalf("read as %+v", m)
	}
	if got := m.tables["orders"]; !slices.Equal(got.key, []typedColumn{{"customer", TypeInt}}) || !slices.Equal(got.columns, []typedColumn{{"customer", TypeInt}, {"n", TypeInt}}) {
		t.Errorf("orders: %+v", got)
	}
	if got := m.tables["items"]; len(got.key) != 0 || !slices.Equal(got.columns, []typedColumn{{"id", TypeInt}}) {
		t.Errorf("items: %+v", got)
	}
	// A line of a later version is passed over, as is a table the
	// definitions do not hold; a line read wrong is not.
	m, err = parseShardMap("map 1\r\nshards 0\nlater 5\ntable 1 676f6e65\n", []ast.TableSpec{orders.spec})
	if err != nil || len(m.bits) != 1 || len(m.tables) != 0 {
		t.Errorf("%+v, %v", m, err)
	}
	for _, bad := range []string{"", "map 1\n", "shards 1,x\n", "map 1\nshards 1\ntable 1 6f7\n", "map 1\nshards 1\ntable x 6f\n", "map 1\nshards 1\n\n", "shards 256\n"} {
		if _, err := parseShardMap(bad, nil); !isCode(err, CodeInvalidRequest) {
			t.Errorf("%q: %v", bad, err)
		}
	}
}

// shop is a map of four shards of two bits: orders split by the customer
// (an int), with an index that begins with it and one that does not;
// items a reference table; returns split as the orders are, named by a
// key of another type, and customers a reference table with a column
// customer.
func shop(t *testing.T) *shardMap {
	t.Helper()
	orders := NewTable("orders").
		Column(NewColumn("customer", TypeInt)).Column(NewColumn("n", TypeInt)).Column(NewColumn("item", TypeInt)).
		PrimaryKey("customer", "n").
		Index(NewIndex("orders_by_item").On("customer", "item")).
		Index(NewIndex("orders_item").On("item"))
	items := NewTable("items").Column(NewColumn("id", TypeInt)).Column(NewColumn("price", TypeInt)).PrimaryKey("id")
	returns := NewTable("returns").Column(NewColumn("customer", TypeInt)).Column(NewColumn("n", TypeInt)).PrimaryKey("customer", "n")
	named := NewTable("named").Column(NewColumn("name", TypeText)).PrimaryKey("name")
	customers := NewTable("customers").Column(NewColumn("id", TypeInt)).Column(NewColumn("customer", TypeInt)).PrimaryKey("id")
	text := shopMap
	for _, table := range []struct {
		name string
		key  string
	}{{"returns", "1"}, {"named", "1"}, {"customers", "0"}} {
		text += "table " + table.key + " " + hex.EncodeToString([]byte(table.name)) + "\n"
	}
	m, err := parseShardMap(text, []ast.TableSpec{orders.spec, items.spec, returns.spec, named.spec, customers.spec})
	if err != nil {
		t.Fatal(err)
	}
	return m
}

func on(shards ...uint32) route { return onShards(shards) }

func sameRoute(t *testing.T, what string, got, want route) {
	t.Helper()
	if got.every != want.every || !slices.Equal(got.on, want.on) {
		t.Errorf("%s: %+v, not %+v", what, got, want)
	}
}

// A customer of each shard, by the hash: Int(1) is in shard 2, Int(2) in
// shard 1.
const (
	inTwo = 1
	inOne = 2
)

func TestAStatementThatNamesItsShardKeyIsForThatShard(t *testing.T) {
	m := shop(t)
	statement := func(s Statement) route { return m.route(s.statement(), nil) }
	for what, c := range map[string]struct {
		s    Statement
		want route
	}{
		"a query by key":                   {QueryTable("orders").Key(inTwo, 1), on(2)},
		"a run of keys of one customer":    {QueryTable("orders").Range(KeyEq(inOne)), on(1)},
		"an index that begins with it":     {QueryTable("orders").Index("orders_by_item", KeyEq(inTwo, 3)), on(2)},
		"an update by key":                 {UpdateTable("orders").Key(inTwo, 1).Set("item", 4), on(2)},
		"a delete by key":                  {DeleteFrom("orders").Key(inOne, 1), on(1)},
		"an insert of one shard's rows":    {InsertInto("orders").Columns("customer", "n").Values(inTwo, 1).Values(inTwo, 2), on(2)},
		"an insert of two shards' rows":    {InsertInto("orders").Columns("customer", "n").Values(inTwo, 1).Values(inOne, 1), on(1, 2)},
		"keys of two shards":               {QueryTable("orders").Keys([]any{inTwo, 1}, []any{inOne, 1}), on(1, 2)},
		"a query with no key":              {QueryTable("orders").Planned(), everywhere},
		"an index that does not begin so":  {QueryTable("orders").Index("orders_item", KeyEq(3)), everywhere},
		"a range of customers":             {QueryTable("orders").Range(NewKeyRange(Inclusive(1), Inclusive(3))), everywhere},
		"a key of another type":            {QueryTable("orders").Key("1", 1), everywhere},
		"a key of a float":                 {QueryTable("orders").Key(1.0, 1), everywhere},
		"a key read from the row":          {QueryTable("orders").Key(Col("n"), Col("n")), everywhere},
		"a table the map does not hold":    {QueryTable("unknown").Key(1), everywhere},
		"an insert without the key":        {InsertInto("orders").Set("n", 1), everywhere},
		"an insert from a query":           {InsertInto("orders").FromQuery(QueryTable("returns").Key(inTwo, 1)), everywhere},
		"a query of the reference table":   {QueryTable("items").Key(3), anywhere},
		"a query of no table":              {QueryRow().Select("one", 1), anywhere},
		"a write to the reference table":   {UpdateTable("items").Key(3).Set("price", 4), everywhere},
		"an insert into it":                {InsertInto("items").Set("id", 3), everywhere},
		"a reference table read inside":    {InsertInto("orders").Set("customer", inTwo).Set("n", 2).Set("item", Scalar(QueryTable("items").Key(3).Columns("price"))), on(2)},
		"the same shard read inside":       {UpdateTable("orders").Key(inTwo, 1).Set("item", Scalar(QueryTable("orders").Key(inTwo, 2).Columns("item"))), on(2)},
		"another shard read inside":        {UpdateTable("orders").Key(inTwo, 1).Set("item", Scalar(QueryTable("orders").Key(inOne, 2).Columns("item"))), on(1, 2)},
		"every shard read inside":          {UpdateTable("orders").Key(inTwo, 1).Set("item", Scalar(QueryTable("orders").Planned().Columns("item"))), everywhere},
		"a join on the shard key":          {QueryTable("orders").Key(inTwo, 1).Join(QueryTable("returns").Key(Col("customer"), Col("n"))), on(2)},
		"a join not on it":                 {QueryTable("orders").Key(inTwo, 1).Join(QueryTable("returns").Key(Col("n"), Col("n"))), everywhere},
		"a join on a key of another type":  {QueryTable("orders").Key(inTwo, 1).Join(QueryTable("named").Key(Col("customer"))), everywhere},
		"a join on another table's column": {QueryTable("orders").Key(inTwo, 1).Join(QueryTable("customers").Key(Col("item"))).Join(QueryTable("returns").Key(Col("customer"), Col("n"))), everywhere},
		"a join of the reference table":    {QueryTable("orders").Key(inTwo, 1).Join(QueryTable("items").Key(Col("item"))).Join(QueryTable("returns").Key(Col("customer"), Col("n"))), on(2)},
	} {
		sameRoute(t, what, statement(c.s), c.want)
	}
	// With the key given as a parameter, of its type or not.
	byKey := NewPrepared(QueryTable("orders").Key(Param(0), Param(1)))
	sameRoute(t, "a prepared statement", m.route(preparedRequest(byKey, []any{inOne, 1}), nil), on(1))
	sameRoute(t, "one given a key of another type", m.route(preparedRequest(byKey, []any{"2", 1}), nil), everywhere)
	// A batch runs where its statements do.
	sameRoute(t, "a batch of one shard", m.route(batchRequest(NewBatch().
		Add(QueryTable("items").Key(3)).
		Add(UpdateTable("orders").Key(inTwo, 1).Set("item", 4)).
		AddPrepared(byKey, inTwo, 2).items), nil), on(2))
	sameRoute(t, "a batch of two", m.route(batchRequest(NewBatch().Add(DeleteFrom("orders").Key(inTwo, 1)).Add(DeleteFrom("orders").Key(inOne, 1)).items), nil), on(1, 2))
	sameRoute(t, "a batch of reference tables", m.route(batchRequest(NewBatch().Add(QueryTable("items").Key(3)).items), nil), anywhere)
	// Nothing else goes to a shard.
	for what, req := range map[string]request{
		"explain":     explainRequest(QueryTable("orders").Key(inTwo, 1).statement()),
		"a begin":     beginWithRequest(ast.TxnOptimistic, 0, QueryTable("orders").Key(inTwo, 1).statement()),
		"a change":    dropTableRequest("orders", false),
		"no prepared": preparedRequest(nil, nil),
	} {
		sameRoute(t, what, m.route(req, nil), everywhere)
	}
}

// A query that names no way in, whose filter gives the shard key one value
// and fails on no row, is for that key's shard: the rows of the others are
// rows it leaves out.
func TestAStatementWhoseFilterNamesItsShardKeyIsForThatShard(t *testing.T) {
	m := shop(t)
	statement := func(s Statement) route { return m.route(s.statement(), nil) }
	two := func() Expr { return Col("customer").Eq(inTwo) }
	for _, q := range []Query{
		QueryTable("orders").Planned().Filter(two()),
		QueryTable("orders").Planned().Filter(Val(inTwo).Eq(Col("customer"))),
		QueryTable("orders").Planned().Filter(Col("customer").IsNotDistinctFrom(inTwo)),
		QueryTable("orders").Planned().Filter(Col("item").Gt(3).And(two()).And(Col("n").IsNull())),
		QueryTable("orders").Planned().Filter(Col("n").Ne(1).And(All(Col("item").Le(Null()), two()))),
		QueryTable("orders").Alias("o").Planned().Filter(Col("o.customer").Eq(inTwo)),
		QueryTable("orders").Planned().Filter(Col("orders.customer").Eq(inTwo)),
		QueryTable("orders").Planned().Filter(two()).Select("n", Count()),
	} {
		sameRoute(t, "one", statement(q), on(2))
	}
	sameRoute(t, "an update", statement(UpdateTable("orders").Planned().Filter(two()).Set("item", 4)), on(2))
	sameRoute(t, "a delete", statement(DeleteFrom("orders").Planned().Filter(two())), on(2))
	byFilter := NewPrepared(QueryTable("orders").Planned().Filter(Col("customer").Eq(Param(0))))
	sameRoute(t, "a prepared statement", m.route(preparedRequest(byFilter, []any{inTwo}), nil), on(2))
	sameRoute(t, "one given no value", m.route(preparedRequest(byFilter, nil), nil), everywhere)
	// Not one value, a filter that may fail on a row another shard has, a
	// way in asked for, a join, or another query's column: every shard.
	for _, q := range []Query{
		QueryTable("orders").Planned().Filter(Col("customer").InList([]any{inTwo, inOne})),
		QueryTable("orders").Planned().Filter(two().Or(Col("customer").Eq(inOne))),
		QueryTable("orders").Planned().Filter(Col("customer").Ge(inTwo)),
		QueryTable("orders").Planned().Filter(Col("customer").Eq(Col("n"))),
		QueryTable("orders").Planned().Filter(Col("customer").Eq("1")),
		QueryTable("orders").Planned().Filter(Col("customer").Eq(Null())),
		QueryTable("orders").Planned().Filter(two().And(Col("item").Div(Col("n")).Eq(1))),
		QueryTable("orders").Planned().Filter(two().And(Col("item").Eq("x"))),
		QueryTable("orders").Planned().Filter(two().And(Col("price").Eq(1))),
		QueryTable("orders").Planned().Filter(two().And(two().Not())),
		QueryTable("orders").Planned().Filter(Col("x.customer").Eq(inTwo)),
		QueryTable("orders").Whole().Filter(two()),
		QueryTable("orders").Planned().Reverse().Filter(two()),
		QueryTable("orders").Planned().Filter(two()).Join(QueryTable("items").Key(Col("item"))),
		QueryTable("orders").Planned(),
	} {
		sameRoute(t, "every", statement(q), everywhere)
	}
	// A query inside a statement, by its filter, as by its key.
	theirs := Scalar(QueryTable("orders").Planned().Filter(Col("customer").Eq(inOne)).Select("n", Count()))
	sameRoute(t, "a query of one shard inside", statement(QueryTable("items").Key(3).Select("x", theirs)), on(1))
	sameRoute(t, "and of another", statement(UpdateTable("orders").Key(inTwo, 1).Set("item", theirs)), on(1, 2))
}

// The shard a client sends a statement to: the one it is for, or each
// shard in turn for what any shard answers alike.
func TestWhatAnyShardAnswersIsSentToEachInTurn(t *testing.T) {
	m := shop(t)
	var s shards
	var turns []uint32
	for range 5 {
		n, ok := s.shardFor(m, QueryTable("items").Key(3).statement())
		if !ok {
			t.Fatal("no shard")
		}
		turns = append(turns, n)
	}
	if !slices.Equal(turns, []uint32{0, 1, 2, 3, 0}) {
		t.Errorf("sent to %v", turns)
	}
	if n, ok := s.shardFor(m, QueryTable("orders").Key(inOne, 1).statement()); !ok || n != 1 {
		t.Errorf("%d, %v", n, ok)
	}
	if _, ok := s.shardFor(m, QueryTable("orders").Planned().statement()); ok {
		t.Error("a query of every shard went to one")
	}
}

// shardedServer is a server played as one whose database is sharded: its
// map is docs/PROTOCOL.md's, with the tables ordersAndItems makes. The
// first statements sent to a shard are refused with refusals, in order.
func shardedServer(t *testing.T, refusals ...ErrorCode) *played {
	t.Helper()
	orders, items := ordersAndItems()
	w := &writer{}
	w.u8(resTables)
	putList(w, []ast.TableSpec{orders.spec, items.spec}, putTable)
	described := w.buf
	text := append([]byte{resText, byte(len(shopMap))}, shopMap...)
	refused := make(chan ErrorCode, len(refusals))
	for _, code := range refusals {
		refused <- code
	}
	p := &played{name: "test (sharded)"}
	p.answer = func(req []byte, before int) [][]byte {
		p.mu.Lock()
		database := p.on[before]
		p.mu.Unlock()
		switch {
		case req[0] == reqShard && req[1] == shardReadMap:
			return [][]byte{text}
		case req[0] == reqDescribe:
			return [][]byte{described}
		case req[0] == reqCommit || req[0] == reqRollback:
			return [][]byte{okAnswer}
		}
		if database != "test" {
			select {
			case code := <-refused:
				return [][]byte{errorAnswer(code)}
			default:
			}
		}
		if req[0] == reqBatch {
			answers := make([][]byte, req[1])
			for i := range answers {
				answers[i] = noRows
			}
			return answers
		}
		return [][]byte{noRows}
	}
	return p
}

// sentOn checks what was sent to the played server, each request's tag
// and the database of its connection.
func sentOn(t *testing.T, p *played, want ...string) {
	t.Helper()
	p.mu.Lock()
	defer p.mu.Unlock()
	var got []string
	for i, req := range p.sent {
		got = append(got, hex.EncodeToString(req[:1])+" "+p.on[i])
	}
	if strings.Join(got, ", ") != strings.Join(want, ", ") {
		t.Errorf("sent\n%s\nnot\n%s", strings.Join(got, ", "), strings.Join(want, ", "))
	}
}

func TestAStatementForOneShardIsSentOnAConnectionToThatShard(t *testing.T) {
	ctx := context.Background()
	p := shardedServer(t)
	db := p.client(t)
	must := func(_ any, err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	// The map is read once, through the database itself, and with it
	// the tables; then each statement for one shard goes to it.
	must(db.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
	must(db.Insert(ctx, InsertInto("orders").Set("customer", inOne).Set("n", 1)))
	must(db.Execute(ctx, NewPrepared(DeleteFrom("orders").Key(Param(0), 1)), inOne))
	must(db.Batch(ctx, NewBatch().Add(UpdateTable("orders").Key(inTwo, 1).Set("n", 2)).Add(QueryTable("items").Key(1))))
	// What is for every shard, and whatever is not a statement, goes to
	// the database itself; so does a transaction.
	must(db.Query(ctx, QueryTable("orders").Planned()))
	must(db.Query(ctx, QueryTable("orders").Key("2", 1)))
	must(nil, db.Read(ctx, func(tx *Transaction) error {
		_, err := tx.Query(ctx, QueryTable("orders").Key(inTwo, 1))
		return err
	}))
	sentOn(t, p, "17 test", "0e test", "09 test--2", "0a test--1", "13 test--1", "15 test--2", "09 test", "09 test", "14 test", "05 test")
}

// A shard that says the client's map is old has run nothing: the map is
// read again, and the statement goes to the database itself that once.
// Any other error is the caller's, and nothing is sent again.
func TestAStatementRefusedAsAnotherShardsGoesToTheDatabaseAfterTheMapIsReadAgain(t *testing.T) {
	ctx := context.Background()
	p := shardedServer(t, CodeWrongShard, CodeUnavailable)
	db := p.client(t)
	if _, err := db.Update(ctx, UpdateTable("orders").Key(inTwo, 1).Set("n", 2)); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Insert(ctx, InsertInto("orders").Set("customer", inOne).Set("n", 1)); !isCode(err, CodeUnavailable) {
		t.Fatalf("the insert ended with %v", err)
	}
	sentOn(t, p, "17 test", "0e test", "0b test--2", "17 test", "0e test", "0b test", "0a test--1")
}

// Of a database that is not sharded, nothing more is asked.
func TestOfADatabaseThatIsNotShardedNothingMoreIsAsked(t *testing.T) {
	p := &played{answer: always(noRows)}
	if _, err := p.client(t).Query(context.Background(), QueryTable("orders").Key(inTwo, 1)); err != nil {
		t.Fatal(err)
	}
	sentOn(t, p, "09 test")
}
