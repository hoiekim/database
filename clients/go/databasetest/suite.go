package databasetest

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"math"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	database "github.com/hoiekim/database/clients/go"
	"github.com/hoiekim/database/clients/go/ast"
)

// Harness is where the tests get their clients from.
type Harness interface {
	// Admin is a client that administers the databases, closed when the
	// test ends.
	Admin(t testing.TB) *database.Client
	// Client is a client on the named database, which is created if it
	// is not there yet, with its configuration changed by each of
	// configure. It is closed when the test ends.
	Client(t testing.TB, name string, configure ...func(*database.Config)) *database.Client
	// Server is the server the clients talk to, or nil where there is
	// none: the tests about what only a server has are then skipped.
	Server() *Server
}

// Run runs the integration tests against h: every kind of request, each
// test on a database of its own.
func Run(t *testing.T, h Harness) {
	groups := []struct {
		name  string
		tests []test
	}{
		{"Schema", schema},
		{"Values", values},
		{"Statements", statements},
		{"Transactions", transactions},
		{"PreparedStatements", prepared},
		{"Batches", batches},
		{"FirstStatements", firstStatements},
		{"Explain", explain},
		{"Contention", contention},
		{"LocksAndTimeouts", locksAndTimeouts},
		{"Administration", administration},
		{"Roles", roles},
		{"Restarts", restarts},
		{"Socket", socket},
		{"Archive", archive},
		{"Moving", moving},
		{"Cluster", clusters},
	}
	for _, group := range groups {
		t.Run(group.name, func(t *testing.T) {
			for _, each := range group.tests {
				t.Run(each.name, func(t *testing.T) { each.run(newEnv(t, h)) })
			}
		})
	}
	t.Run("OverTLS", func(t *testing.T) { overTLS(t, h) })
}

type test struct {
	name string
	run  func(e *env)
}

var ctx = context.Background()

// env is one test: its database, and a client on it.
type env struct {
	*testing.T
	h    Harness
	name string
	db   *database.Client
}

func newEnv(t *testing.T, h Harness) *env {
	var id [6]byte
	rand.Read(id[:])
	name := "t_" + hex.EncodeToString(id[:])
	return &env{T: t, h: h, name: name, db: h.Client(t, name)}
}

// server is the server, skipping the test where there is none.
func (e *env) server() *Server {
	e.Helper()
	s := e.h.Server()
	if s == nil {
		e.Skip(ServerAlone)
	}
	return s
}

func (e *env) must(err error) {
	e.Helper()
	if err != nil {
		e.Fatal(err)
	}
}

func (e *env) rows(rows *database.Rows, err error) *database.Rows {
	e.Helper()
	e.must(err)
	return rows
}

func (e *env) row(row database.Row, err error) database.Row {
	e.Helper()
	e.must(err)
	return row
}

// found is a row that must be there.
func (e *env) found(row database.Row, ok bool, err error) database.Row {
	e.Helper()
	e.must(err)
	if !ok {
		e.Fatal("no row")
	}
	return row
}

func (e *env) code(want database.ErrorCode, err error) *database.DbError {
	e.Helper()
	return errorCode(e, want, err)
}

func (e *env) same(got, want any) {
	e.Helper()
	if !reflect.DeepEqual(got, want) {
		e.Fatalf("got %#v, want %#v", got, want)
	}
}

func (e *env) contains(text, part string) {
	e.Helper()
	if !strings.Contains(text, part) {
		e.Fatalf("%q does not contain %q", text, part)
	}
}

// ints is integers as the database gives them back.
func ints(values ...int64) []any {
	out := make([]any, len(values))
	for i, v := range values {
		out[i] = v
	}
	return out
}

// decimals is the decimals of a column, as text.
func decimals(values []any) []string {
	out := make([]string, len(values))
	for i, v := range values {
		out[i] = v.(database.Decimal).String()
	}
	return out
}

func days(month time.Month, numbers ...int) []any {
	out := make([]any, len(numbers))
	for i, n := range numbers {
		out[i] = database.NewDate(2026, month, n)
	}
	return out
}

// ----------------------------------------------------------------- schema

func users() database.TableDef {
	return database.NewTable("users").
		Column(database.NewColumn("id", database.TypeInt).AutoIncrement()).
		Column(database.NewColumn("name", database.TypeText)).
		Column(database.NewColumn("email", database.TypeText).Nullable()).
		Column(database.NewColumn("age", database.TypeInt).Default(0)).
		Column(database.NewColumn("created", database.TypeTimestamp).DefaultNow()).
		PrimaryKey("id").
		Unique("users_name_key", "name").
		Index(database.NewIndex("users_email").OnExpr(database.Col("email").Lower()).Unique().Filter(database.Col("email").IsNotNull())).
		Check("age_not_negative", database.Col("age").Ge(0))
}

func orders() database.TableDef {
	return database.NewTable("orders").
		Column(database.NewColumn("id", database.TypeUUID).DefaultRandomUUID()).
		Column(database.NewColumn("user_id", database.TypeInt)).
		Column(database.NewColumn("day", database.TypeDate)).
		Column(database.NewColumn("amount", database.DecimalType(15, 2))).
		Column(database.NewColumn("paid", database.TypeBool).Default(false)).
		PrimaryKey("id").
		Index(database.NewIndex("orders_user_day").On("user_id").OnDesc("day").On("id")).
		ForeignKey([]string{"user_id"}, "users", database.Cascade)
}

var schema = []test{
	{"TablesColumnsAndIndexes", func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, users()))
		e.must(db.CreateTable(ctx, orders()))
		e.code(database.CodeAlreadyExists, db.CreateTable(ctx, users()))
		e.must(db.CreateTableIfNotExists(ctx, users()))

		// What the server holds is what was sent, read back through the
		// decoders for definitions, expressions and types.
		tables, err := db.Describe(ctx)
		e.must(err)
		described := map[string]ast.TableSpec{}
		for _, table := range tables {
			described[table.Name] = table
		}
		e.same(len(described), 2)
		e.same(described["users"], users().Spec())
		// But for a foreign key to a primary key, whose columns the server
		// has filled in.
		stored := orders().Spec()
		e.same(stored.ForeignKeys[0].RefColumns, []string(nil))
		stored.ForeignKeys = slices.Clone(stored.ForeignKeys)
		stored.ForeignKeys[0].RefColumns = []string{"id"}
		e.same(described["orders"], stored)
		one, err := db.DescribeTable(ctx, "orders")
		e.must(err)
		e.same(*one, stored)
		none, err := db.DescribeTable(ctx, "nothing")
		e.must(err)
		if none != nil {
			e.Fatalf("a table that is not there was described: %#v", none)
		}

		e.must(db.AddColumn(ctx, "users", database.NewColumn("tags", database.ListType(database.TypeText)).Default([]string{"new"})))
		e.must(db.AddColumnIfNotExists(ctx, "users", database.NewColumn("tags", database.ListType(database.TypeText))))
		e.must(db.CreateIndex(ctx, "users", database.NewIndex("users_tags").OnEach(database.Col("tags"))))
		e.must(db.CreateIndexIfNotExists(ctx, "users", database.NewIndex("users_tags").OnEach(database.Col("tags"))))
		e.rows(db.Insert(ctx, database.InsertInto("users").Set("name", "ann")))
		tagged := e.rows(db.Query(ctx, database.QueryTable("users").Index("users_tags", database.KeyEq("new"))))
		e.same(tagged.Column("name"), []any{"ann"})
		table, err := db.DescribeTable(ctx, "users")
		e.must(err)
		e.same(table.Column("tags").Type, database.ListType(database.TypeText))
		if table.Index("users_tags") == nil {
			e.Fatal("the index users_tags was not described")
		}

		e.must(db.DropIndex(ctx, "users", "users_tags"))
		e.must(db.DropIndexIfExists(ctx, "users", "users_tags"))
		e.code(database.CodeNotFound, db.DropIndex(ctx, "users", "users_tags"))
		e.must(db.DropColumn(ctx, "users", "tags"))
		e.must(db.DropColumnIfExists(ctx, "users", "tags"))
		e.must(db.DropTable(ctx, "orders"))
		e.must(db.DropTableIfExists(ctx, "orders"))
		e.code(database.CodeNotFound, db.DropTable(ctx, "orders"))
		_, err = db.Query(ctx, database.QueryTable("orders").Planned())
		e.code(database.CodeNotFound, err)
	}},
	{"SummaryIndexesAreMadeWithATableAndOnOneDescribedAndKeptByEveryWrite", func(e *env) {
		db := e.db
		// With its table: the index of the golden vector, which the Rust
		// client builds to the same bytes (TestTheSuitesSummaryIndexIsTheGoldenVectors).
		table := database.NewTable("orders").
			Column(database.NewColumn("id", database.TypeInt)).
			Column(database.NewColumn("customer", database.TypeText)).
			Column(database.NewColumn("tags", database.ListType(database.TypeText)).Default([]string{})).
			Column(database.NewColumn("amount", database.TypeInt)).
			Column(database.NewColumn("paid", database.TypeBool).Default(false)).
			Column(database.NewColumn("note", database.TypeText).Nullable().KeepStart(64)).
			PrimaryKey("id").
			Index(OrdersByTag())
		e.must(db.CreateTable(ctx, table))
		described, err := db.DescribeTable(ctx, "orders")
		e.must(err)
		e.same(*described, table.Spec())

		add := func(id int, customer string, tags []string, amount int, paid bool) {
			e.Helper()
			e.rows(db.Insert(ctx, database.InsertInto("orders").Set("id", id).Set("customer", customer).Set("tags", tags).Set("amount", amount).Set("paid", paid)))
		}
		add(1, "ann", []string{"a", "b"}, 10, false)
		add(2, "ann", []string{"a"}, 5, true)
		add(3, "bob", []string{"b"}, 7, false)
		add(4, "bob", []string{}, 3, false)     // Under no tag: in no group of orders_by_tag.
		add(5, "ann", []string{"a"}, -1, false) // Left out by the index's filter.

		// On a table that exists, and has rows: they are counted at once.
		byCustomer := database.NewIndex("orders_by_customer").On("customer").Summary([]string{"customer"},
			database.Total("count", database.Count()),
			database.Total("total", database.Sum(database.Col("amount"))))
		e.must(db.CreateIndex(ctx, "orders", byCustomer))
		e.must(db.CreateIndexIfNotExists(ctx, "orders", byCustomer))
		described, err = db.DescribeTable(ctx, "orders")
		e.must(err)
		e.same(described.Indexes, []ast.IndexSpec{OrdersByTag().Spec(), byCustomer.Spec()})
		e.same(described.Column("note").KeepStart, uint32(64))

		groups := func(index string, r database.KeyRange) []map[string]any {
			e.Helper()
			return e.rows(db.Query(ctx, database.QueryTable("orders").Index(index, r))).Maps()
		}
		tag := func(tag string, count, unpaid, total, least, most int64) map[string]any {
			return map[string]any{"customer": "ann", "tag": tag, "count": count, "unpaid": unpaid, "total": total, "least": least, "most": most}
		}
		customer := func(name string, count, total int64) map[string]any {
			return map[string]any{"customer": name, "count": count, "total": total}
		}
		e.same(groups("orders_by_tag", database.KeyEq("ann")), []map[string]any{tag("a", 2, 1, 15, 5, 10), tag("b", 1, 1, 10, 10, 10)})
		e.same(groups("orders_by_tag", database.KeyEq("bob")), []map[string]any{
			{"customer": "bob", "tag": "b", "count": int64(1), "unpaid": int64(1), "total": int64(7), "least": int64(7), "most": int64(7)},
		})
		e.same(groups("orders_by_customer", database.AllKeys()), []map[string]any{customer("ann", 3, 14), customer("bob", 2, 10)})

		// An update moves a row between groups and changes its totals.
		e.rows(db.Update(ctx, database.UpdateTable("orders").Key(2).Set("amount", 20).Set("tags", []string{"b"})))
		e.same(groups("orders_by_tag", database.KeyEq("ann")), []map[string]any{tag("a", 1, 1, 10, 10, 10), tag("b", 2, 1, 30, 10, 20)})
		e.rows(db.Update(ctx, database.UpdateTable("orders").Key(1).Set("paid", true)))
		e.same(groups("orders_by_tag", database.KeyEq("ann")), []map[string]any{tag("a", 1, 0, 10, 10, 10), tag("b", 2, 0, 30, 10, 20)})
		// A delete takes a row out, and a group with no rows left goes.
		e.rows(db.Delete(ctx, database.DeleteFrom("orders").Key(1)))
		e.same(groups("orders_by_tag", database.KeyEq("ann")), []map[string]any{tag("b", 1, 0, 20, 20, 20)})
		e.same(groups("orders_by_customer", database.AllKeys()), []map[string]any{customer("ann", 2, 19), customer("bob", 2, 10)})
		// The rows of a summary are filtered and ordered as any table's.
		busiest := e.rows(db.Query(ctx, database.QueryTable("orders").Index("orders_by_customer", database.AllKeys()).
			Filter(database.Col("total").Gt(15)).
			OrderBy(database.Col("total").Desc())))
		e.same(busiest.Column("customer"), []any{"ann"})

		e.must(db.DropIndex(ctx, "orders", "orders_by_customer"))
		described, err = db.DescribeTable(ctx, "orders")
		e.must(err)
		e.same(described.Indexes, []ast.IndexSpec{OrdersByTag().Spec()})
	}},
}

// ----------------------------------------------------------------- values

var values = []test{
	{"EveryKindOfValueComesBackAsItWent", func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, database.NewTable("things").
			Column(database.NewColumn("id", database.TypeInt)).
			Column(database.NewColumn("flag", database.TypeBool).Nullable()).
			Column(database.NewColumn("n", database.TypeInt).Nullable()).
			Column(database.NewColumn("x", database.TypeFloat).Nullable()).
			Column(database.NewColumn("money", database.DecimalType(15, 2)).Nullable()).
			Column(database.NewColumn("exact", database.TypeDecimal).Nullable()).
			Column(database.NewColumn("text", database.TypeText).Nullable()).
			Column(database.NewColumn("blob", database.TypeBytes).Nullable()).
			Column(database.NewColumn("uid", database.TypeUUID).Nullable()).
			Column(database.NewColumn("at", database.TypeTimestamp).Nullable()).
			Column(database.NewColumn("day", database.TypeDate).Nullable()).
			Column(database.NewColumn("doc", database.TypeJSON).Nullable()).
			Column(database.NewColumn("tags", database.ListType(database.TypeText)).Nullable()).
			Column(database.NewColumn("grid", database.ListType(database.ListType(database.TypeInt))).Nullable()).
			PrimaryKey("id")))
		columns := []string{"id", "flag", "n", "x", "money", "exact", "text", "blob", "uid", "at", "day", "doc", "tags", "grid"}
		uid := database.MustUUID("6f9619ff-8b86-d011-b42d-00c04fc964ff")
		paris := time.FixedZone("UTC+2", 2*60*60)
		at := time.Date(2026, 3, 5, 12, 20, 30, 123456000, paris)
		doc := map[string]any{"b": 1, "ab": []any{1, 2.5, nil, map[string]any{"k": "v"}}}
		first := []any{1, true, int64(math.MinInt64), 1.5, database.MustDecimal("12.34"), database.MustDecimal("-0.000001"), "héllo, wörld: 日本語 🚀", []byte{0, 0xff, 7}, uid, at, database.NewDate(2026, 3, 5), doc, []string{"a", "b"}, [][]int{{1, 2}, {}, {3}}}
		last := time.Date(1969, 12, 31, 23, 59, 59, 999999000, time.UTC)
		second := []any{2, false, int64(math.MaxInt64), math.Inf(-1), database.MustDecimal("5"), database.MustDecimal("123456789012345678.90"), "", []byte{}, database.UUID{}, last, database.NewDate(1, 1, 1), database.JSON(`"just text"`), []string{}, nil}
		third := []any{3, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil}
		e.rows(db.Insert(ctx, database.InsertInto("things").Columns(columns...).Values(first...).Values(second...).Values(third...)))

		rows := e.rows(db.Query(ctx, database.QueryTable("things").Planned()))
		e.same(rows.Columns, columns)
		e.same(rows.Affected, uint64(3))
		one, two, three := rows.At(0), rows.At(1), rows.At(2)
		e.same(one.Values()[:4], []any{int64(1), true, int64(math.MinInt64), 1.5})
		e.same(one.Get("money").(database.Decimal).String(), "12.34")
		e.same(one.Get("exact").(database.Decimal).String(), "-0.000001")
		e.same(one.Values()[6:9], []any{"héllo, wörld: 日本語 🚀", []byte{0, 0xff, 7}, uid})
		// A timestamp is one instant, read back in UTC.
		read := one.Get("at").(time.Time)
		if !read.Equal(at) || read.Location() != time.UTC || read.Hour() != 10 {
			e.Fatalf("the timestamp %v came back as %v", at, read)
		}
		e.same(one.Get("day"), database.NewDate(2026, 3, 5))
		// JSON comes back as the text the database keeps: compact, its
		// keys ordered by length before bytes, where encoding/json wrote
		// them in the order of their bytes.
		e.same(one.Get("doc"), database.JSON(`{"b":1,"ab":[1,2.5,null,{"k":"v"}]}`))
		e.same(one.Get("tags"), []any{"a", "b"})
		e.same(one.Get("grid"), []any{ints(1, 2), ints(), ints(3)})

		e.same(two.Get("n"), int64(math.MaxInt64))
		e.same(two.Get("x"), math.Inf(-1))
		// A decimal column keeps its scale: 5 in a (15, 2) column is 5.00.
		e.same(two.Get("money").(database.Decimal).String(), "5.00")
		e.same(two.Get("exact").(database.Decimal).String(), "123456789012345678.90")
		e.same(two.Get("text"), "")
		e.same(len(two.Get("blob").([]byte)), 0)
		e.same(two.Get("uid"), database.UUID{})
		if got := two.Get("at").(time.Time); !got.Equal(last) {
			e.Fatalf("the timestamp %v came back as %v", last, got)
		}
		e.same(two.Get("day"), database.NewDate(1, 1, 1))
		e.same(two.Get("doc"), database.JSON(`"just text"`))
		e.same(two.Get("tags"), []any{})
		e.same(three.Values(), append([]any{int64(3)}, third[1:]...))

		// Values as keys and in expressions.
		e.same(e.found(db.Get(ctx, "things", 1)).Get("uid"), uid)
		found := e.rows(db.Query(ctx, database.QueryTable("things").Planned().Filter(database.Col("at").Eq(at)).Select("id", database.Col("id"))))
		e.same(found.ColumnAt(0), ints(1))
		found = e.rows(db.Query(ctx, database.QueryTable("things").Planned().Filter(database.Col("money").Gt(database.MustDecimal("5.001"))).Select("id", database.Col("id"))))
		e.same(found.ColumnAt(0), ints(1))
		found = e.rows(db.Query(ctx, database.QueryTable("things").Planned().Filter(database.Col("doc").JSONText("ab", 3, "k").Eq("v")).Select("id", database.Col("id"))))
		e.same(found.ColumnAt(0), ints(1))

		// The ends of what the database holds come back as they went.
		far := database.Timestamp(-(1 << 62))
		e.rows(db.Update(ctx, database.UpdateTable("things").Key(3).Set("at", far).Set("day", database.Date(-1_000_000))))
		row := e.found(db.Get(ctx, "things", 3))
		e.same(row.Get("at"), far.Time())
		e.same(row.Get("day"), database.Date(-1_000_000))
	}},
	{"WhatGoCannotSendIsRefusedBeforeItIsSent", func(e *env) {
		db := e.db
		for _, bad := range []any{uint64(1 << 63), struct{}{}, map[int]int{1: 2}, make(chan int), "\xff", time.Second} {
			_, err := db.Query(ctx, database.QueryRow().Select("v", database.Val(bad)))
			var dbErr *database.DbError
			if err == nil || errors.As(err, &dbErr) {
				e.Fatalf("%#v: expected an error before anything was sent, got %v", bad, err)
			}
		}
		// Nothing was sent, so nothing was broken.
		e.same(e.row(db.QueryOne(ctx, database.QueryRow().Select("v", database.Val(1)))).Get("v"), int64(1))
	}},
}

// ------------------------------------------------------------- statements

// withShop is a test on a database with users and orders.
func withShop(name string, run func(e *env)) test {
	return test{name, func(e *env) {
		e.must(e.db.CreateTable(ctx, users()))
		e.must(e.db.CreateTable(ctx, orders()))
		run(e)
	}}
}

var statements = []test{
	withShop("InsertUpsertUpdateDeleteWithReturning", func(e *env) {
		db := e.db
		inserted := e.rows(db.Insert(ctx, database.InsertInto("users").Set("name", "ann").Set("email", "Ann@Example.com").Returning("id", "created")))
		e.same(inserted.Affected, uint64(1))
		ann := e.row(inserted.One())
		e.same(ann.Get("id"), int64(1))
		now, err := db.Now(ctx)
		e.must(err)
		if since := now.Sub(ann.Get("created").(time.Time)); since < -time.Minute || since > time.Minute {
			e.Fatalf("created %v, but the database's time is %v", ann.Get("created"), now)
		}

		several := e.rows(db.Insert(ctx, database.InsertInto("users").Columns("name", "age").Values("bob", 30).Values("cy", 40).ReturningAll()))
		e.same(several.Affected, uint64(2))
		e.same(several.Columns, []string{"id", "name", "email", "age", "created"})
		e.same(several.Column("name"), []any{"bob", "cy"})

		// An upsert on the name: the existing row is updated, the proposed
		// values read through Excluded.
		upsert := database.InsertInto("users").Set("name", "bob").Set("age", 31).
			OnConflictUpdate("users_name_key").
			Update("age", database.Excluded("age").Add(database.Col("age"))).
			Returning("id", "age").
			ReturningExpr("was", database.Old("age"))
		e.same(e.row(e.rows(db.Insert(ctx, upsert)).One()).Map(), map[string]any{"id": int64(2), "age": int64(61), "was": int64(30)})
		skipped := e.rows(db.Insert(ctx, database.InsertInto("users").Set("name", "bob").OnConflictDoNothing()))
		e.same([]any{skipped.Affected, skipped.Len()}, []any{uint64(0), 0})
		copied := e.rows(db.Insert(ctx, database.InsertInto("users").Columns("name", "age").FromQuery(
			database.QueryTable("users").Planned().Select("name", database.Concat(database.Col("name"), "2")).Select("age", database.Col("age")))))
		e.same(copied.Affected, uint64(3))

		// Compare-and-swap: the count is the answer.
		swap := database.UpdateTable("users").Key(1).Filter(database.Col("age").Eq(0)).Set("age", database.Col("age").Add(1)).Returning("age").ReturningExpr("was", database.Old("age"))
		e.same(e.row(e.rows(db.Update(ctx, swap)).One()).Map(), map[string]any{"age": int64(1), "was": int64(0)})
		e.same(e.rows(db.Update(ctx, swap)).Affected, uint64(0))
		raised := e.rows(db.Update(ctx, database.UpdateTable("users").Planned().Filter(database.Col("age").Ge(30)).Set("age", database.Col("age").Add(100))))
		e.same(raised.Affected, uint64(4))

		gone := e.rows(db.Delete(ctx, database.DeleteFrom("users").Key(3).Returning("name")))
		e.same(e.row(gone.One()).Get("name"), "cy")
		if _, ok, err := db.Get(ctx, "users", 3); err != nil || ok {
			e.Fatalf("the deleted row is still there (%v)", err)
		}
		e.same(e.rows(db.Delete(ctx, database.DeleteFrom("users").Planned().Filter(database.Col("name").Like("%2")))).Affected, uint64(3))
		e.same(e.rows(db.Query(ctx, database.QueryTable("users").Planned())).Column("name"), []any{"ann", "bob"})
	}),
	withShop("AQueryWithARangeAJoinAFilterAndAggregates", func(e *env) {
		db := e.db
		e.rows(db.Insert(ctx, database.InsertInto("users").Columns("name", "age").Values("ann", 30).Values("bob", 40).Values("cy", 50)))
		insert := database.InsertInto("orders").Columns("user_id", "day", "amount", "paid")
		for user := 1; user <= 3; user++ {
			for n := 1; n <= 10; n++ {
				// n * user / 4, which has two digits after the point.
				insert = insert.Values(user, database.NewDate(2026, 1, n), database.NewDecimal(int64(n*user*25), 2), n%2 == 0)
			}
		}
		e.same(e.rows(db.Insert(ctx, insert)).Affected, uint64(30))

		// The newest five of one user, through the index, in its order.
		page := e.rows(db.Query(ctx, database.QueryTable("orders").Index("orders_user_day", database.KeyEq(2)).Limit(5).Columns("day", "amount")))
		e.same(page.Column("day"), days(1, 10, 9, 8, 7, 6))
		e.same(page.At(0).Get("amount").(database.Decimal).String(), "5.00")
		// The next page: the entries after a cursor (on a descending key, earlier days).
		cursor := database.KeyWithin([]any{2}, database.Exclusive(database.NewDate(2026, 1, 6)), database.Unbounded)
		e.same(e.rows(db.Query(ctx, database.QueryTable("orders").Index("orders_user_day", cursor).Limit(2))).Column("day"), days(1, 5, 4))
		backwards := e.rows(db.Query(ctx, database.QueryTable("orders").Index("orders_user_day", database.KeyEq(2)).Reverse().Limit(1)))
		e.same(backwards.Column("day"), days(1, 1))

		// Two users' orders joined to their users, filtered, grouped, counted.
		report := e.rows(db.Query(ctx, database.QueryTable("orders").Planned().
			Alias("o").
			IndexRanges("orders_user_day", database.KeyEq(1), database.KeyEq(3)).
			Join(database.QueryTable("users").Alias("u").Key(database.Col("o.user_id")).Filter(database.Col("u.age").Ge(30))).
			Filter(database.Col("o.day").Between(database.NewDate(2026, 1, 3), database.NewDate(2026, 1, 8))).
			GroupBy(database.Col("u.name")).
			Select("name", database.Col("u.name")).
			Select("orders", database.Count()).
			Select("paid", database.Count().Filter(database.Col("o.paid"))).
			Select("total", database.Sum(database.Col("o.amount"))).
			Select("largest", database.Max(database.Col("o.amount"))).
			Select("days", database.Collect(database.Col("o.day")).Distinct()).
			OrderBy(database.Col("name").Desc())))
		e.same(report.Columns, []string{"name", "orders", "paid", "total", "largest", "days"})
		e.same(report.Len(), 2)
		cy, ann := report.At(0), report.At(1)
		e.same(cy.Values()[:3], []any{"cy", int64(6), int64(3)})
		e.same(decimals(cy.Values()[3:5]), []string{"24.75", "6.00"})
		e.same(ann.Values()[:3], []any{"ann", int64(6), int64(3)})
		e.same(decimals(ann.Values()[3:5]), []string{"8.25", "2.00"})
		seen := slices.Clone(ann.Get("days").([]any))
		slices.SortFunc(seen, func(a, b any) int { return int(a.(database.Date) - b.(database.Date)) })
		e.same(seen, days(1, 3, 4, 5, 6, 7, 8))

		// A left join keeps the rows without a match; a subquery reads the enclosing row.
		e.rows(db.Insert(ctx, database.InsertInto("users").Set("name", "dee")))
		ofUser := database.QueryTable("orders").Index("orders_user_day", database.KeyEq(database.Col("u.id")))
		counted := e.rows(db.Query(ctx, database.QueryTable("users").Planned().
			Alias("u").
			LeftJoin(ofUser.Alias("o").Limit(1)).
			Select("name", database.Col("u.name")).
			Select("latest", database.Col("o.day")).
			Select("orders", database.Scalar(ofUser.Select("n", database.Count()))).
			Select("any", database.Exists(ofUser))))
		e.same(counted.Maps()[0], map[string]any{"name": "ann", "latest": database.NewDate(2026, 1, 10), "orders": int64(10), "any": true})
		e.same(counted.Maps()[3], map[string]any{"name": "dee", "latest": nil, "orders": int64(0), "any": false})

		paged := e.rows(db.Query(ctx, database.QueryTable("orders").Planned().Filter(database.Col("paid")).OrderBy(database.Col("amount").Desc()).OrderBy(database.Col("day")).Offset(2).Limit(3).WithTotal().Columns("amount")))
		if paged.Len() != 3 || paged.Affected != 3 || paged.Total == nil || *paged.Total != 15 {
			e.Fatalf("a page of %d rows, %d affected, of %v", paged.Len(), paged.Affected, paged.Total)
		}
		e.same(decimals(paged.ColumnAt(0)), []string{"5.00", "4.50", "4.00"})
		row := e.row(db.QueryOne(ctx, database.QueryRow().Select("sum", database.Val(1).Add(2)).Select("text", database.Val("a").Upper()).Select("list", database.List(1, "b"))))
		e.same(row.Map(), map[string]any{"sum": int64(3), "text": "A", "list": []any{int64(1), "b"}})
		if _, ok, err := db.QueryOpt(ctx, database.QueryTable("users").Key(99)); err != nil || ok {
			e.Fatalf("a row that is not there was found (%v)", err)
		}
		_, err := db.QueryOne(ctx, database.QueryTable("users").Key(99))
		e.code(database.CodeNotFound, err)
		_, err = db.QueryOne(ctx, database.QueryTable("users").Planned())
		e.code(database.CodeInvalidRequest, err)
	}),
	withShop("TreesAndFullTextSearch", func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, database.NewTable("pages").
			Column(database.NewColumn("id", database.TypeInt)).
			Column(database.NewColumn("parent_id", database.TypeInt).Nullable()).
			Column(database.NewColumn("title", database.TypeText)).
			PrimaryKey("id").
			Index(database.NewIndex("pages_parent").On("parent_id", "id")).
			Index(database.NewIndex("pages_search").FullText(database.English, database.Field(database.Col("title"), 1.0)))))
		insert := database.InsertInto("pages").Columns("id", "parent_id", "title")
		for _, page := range []struct {
			id     int
			parent any
			title  string
		}{{1, nil, "Invoices"}, {2, 1, "Overdue invoices"}, {3, 1, "Paid"}, {4, 2, "An overdue invoice from March"}, {5, 4, "Notes"}} {
			insert = insert.Values(page.id, page.parent, page.title)
		}
		e.rows(db.Insert(ctx, insert))
		up := e.rows(db.Query(ctx, database.QueryTable("pages").Ancestors([][]any{{5}}, "parent_id").Select("id", database.Col("id")).Select("depth", database.Depth())))
		var steps [][]any
		for _, row := range up.All() {
			steps = append(steps, row.Values())
		}
		e.same(steps, [][]any{ints(5, 0), ints(4, 1), ints(2, 2), ints(1, 3)})
		down := e.rows(db.Query(ctx, database.QueryTable("pages").Descendants([][]any{{1}}, "parent_id", "pages_parent").StopAt(database.Col("id").Eq(4)).MaxDepth(3).Select("id", database.Col("id"))))
		e.same(down.ColumnAt(0), ints(1, 2, 3, 4))
		roots := e.rows(db.Query(ctx, database.QueryTable("pages").Index("pages_parent", database.KeyIs(nil))))
		e.same(roots.Column("id"), ints(1))
		e.same(e.rows(db.Query(ctx, database.QueryTable("pages").Index("pages_parent", database.KeyEq(nil)))).Len(), 0)
		hits := e.rows(db.Query(ctx, database.QueryTable("pages").Search("pages_search", nil, "invoice overdue").Select("id", database.Col("id")).Select("rank", database.Rank()).OrderBy(database.Rank().Desc())))
		e.same(sorted(hits.Column("id")), ints(2, 4))
		for _, row := range hits.All() {
			if rank, ok := row.Get("rank").(float64); !ok || rank <= 0 {
				e.Fatalf("a hit ranked %#v", row.Get("rank"))
			}
		}
		prefixed := e.rows(db.Query(ctx, database.QueryTable("pages").Search("pages_search", nil, "inv").MatchPrefix().Select("id", database.Col("id"))))
		e.same(sorted(prefixed.ColumnAt(0)), ints(1, 2, 4))
	}),
	withShop("AResultLargerThanAFrameArrivesWhole", func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, database.NewTable("big").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText)).PrimaryKey("id")))
		body := strings.Repeat("0123456789abcdef", 8192) // 128 KiB
		for start := 0; start < 48; start += 8 {
			insert := database.InsertInto("big").Columns("id", "body")
			for n := start; n < start+8; n++ {
				insert = insert.Values(n, fmt.Sprintf("%d:%s", n, body))
			}
			e.rows(db.Insert(ctx, insert))
		}
		rows := e.rows(db.Query(ctx, database.QueryTable("big").Planned()))
		e.same([]any{rows.Len(), rows.Affected}, []any{48, uint64(48)})
		for _, row := range rows.All() {
			if row.Get("body") != fmt.Sprintf("%d:%s", row.Get("id"), body) {
				e.Fatalf("row %v came back changed", row.Get("id"))
			}
		}
		// That it was several frames on the wire, all but the last marked
		// so, is a test of the client's own: it reads the frames.
	}),
	withShop("ErrorsCarryTheirCodeAndWhatWasBroken", func(e *env) {
		db := e.db
		insert := func(i database.Insert) error {
			_, err := db.Insert(ctx, i)
			return err
		}
		query := func(q database.Query) error {
			_, err := db.Query(ctx, q)
			return err
		}
		e.must(insert(database.InsertInto("users").Set("name", "ann").Set("email", "ann@example.com")))
		duplicate := e.code(database.CodeUniqueViolation, insert(database.InsertInto("users").Set("name", "ann")))
		e.same([]string{duplicate.Constraint, duplicate.Table}, []string{"users_name_key", "users"})
		if !duplicate.Violates("users_name_key") || !duplicate.IsUniqueViolation() {
			e.Fatal("the duplicate does not say what it violates")
		}
		e.contains(duplicate.Error(), "users_name_key")
		primary := e.code(database.CodeUniqueViolation, insert(database.InsertInto("users").Set("id", 1).Set("name", "other")))
		e.same(primary.Constraint, database.Primary)
		expression := e.code(database.CodeUniqueViolation, insert(database.InsertInto("users").Set("name", "ann2").Set("email", "ANN@example.com")))
		e.same(expression.Constraint, "users_email")
		missing := e.code(database.CodeNotNullViolation, insert(database.InsertInto("users").Set("email", "x@example.com")))
		e.same(missing.Constraint, "name")
		check := e.code(database.CodeCheckViolation, insert(database.InsertInto("users").Set("name", "neg").Set("age", -1)))
		e.same(check.Constraint, "age_not_negative")
		orphan := database.InsertInto("orders").Set("user_id", 99).Set("day", database.NewDate(2026, 1, 1)).Set("amount", 1)
		e.same(e.code(database.CodeForeignKeyViolation, insert(orphan)).Constraint, "orders_user_id_fkey")
		e.code(database.CodeTypeMismatch, insert(database.InsertInto("users").Set("name", 5)))
		e.code(database.CodeTypeMismatch, query(database.QueryTable("users").Planned().Filter(database.Col("name").Eq(5))))
		e.code(database.CodeNotFound, query(database.QueryTable("nothing").Planned()))
		e.code(database.CodeNotFound, query(database.QueryTable("users").Index("no_such_index", database.AllKeys())))
		e.code(database.CodeArithmetic, query(database.QueryRow().Select("x", database.Val(1).Div(0))))
		e.code(database.CodeOutOfRange, insert(database.InsertInto("orders").Set("user_id", 1).Set("day", database.NewDate(2026, 1, 1)).Set("amount", database.MustDecimal("1e14"))))
		// An error is an answer: the connection carries on, and nothing was written.
		e.same(e.rows(db.Query(ctx, database.QueryTable("users").Planned())).Column("name"), []any{"ann"})
		// A delete takes its children with it, as the foreign key says.
		e.must(insert(database.InsertInto("orders").Set("user_id", 1).Set("day", database.NewDate(2026, 1, 1)).Set("amount", 1)))
		e.same(e.rows(db.Delete(ctx, database.DeleteFrom("users").Key(1))).Affected, uint64(1))
		e.same(e.rows(db.Query(ctx, database.QueryTable("orders").Planned())).Len(), 0)
	}),
}

// sorted is integers in order.
func sorted(values []any) []any {
	out := slices.Clone(values)
	slices.SortFunc(out, func(a, b any) int {
		switch x, y := a.(int64), b.(int64); {
		case x < y:
			return -1
		case x > y:
			return 1
		}
		return 0
	})
	return out
}
