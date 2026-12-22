package databasetest

import (
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"

	database "github.com/hoiekim/database/clients/go"
)

// The tests here are about what a server is set up to do besides serve
// over TCP: a Unix domain socket, an archive, a database held and moved,
// a cluster. They start servers of their own, and are skipped where
// there is no server.

// tempDir is a directory of the test's own, short enough for a socket's
// path, removed when the test ends (after the servers started after it
// have stopped).
func (e *env) tempDir() string {
	e.Helper()
	dir, err := os.MkdirTemp("", "dbgo-")
	e.must(err)
	e.Cleanup(func() { os.RemoveAll(dir) })
	return dir
}

func events() database.TableDef {
	return database.NewTable("events").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText).Nullable()).PrimaryKey("id")
}

// ids are the ids of the events db sees.
func (e *env) ids(db database.Db) []any {
	e.Helper()
	return e.rows(db.Query(ctx, database.QueryTable("events").Planned().OrderBy(database.Col("id")))).Column("id")
}

// at is a URL of the named database on s, with the tests' password.
func at(s *Server, name string) string {
	return fmt.Sprintf("database://%s:%s@127.0.0.1:%d", name, Password, s.Port)
}

// ----------------------------------------------------------------- socket

var socket = []test{
	// R-O6 beside R-O13: the socket never leaves the host, and is served
	// in the clear where TCP takes nothing but TLS.
	{"TheUnixSocketIsServedInTheClearWhereTCPRequiresTLS", func(e *env) {
		e.server()
		path := filepath.Join(e.tempDir(), "database.sock")
		s := NewServerWith(e, "required", "DATABASE_SOCKET="+path)
		local := database.NewConfig("localhost", s.Port, "", AdminPassword)
		local.Socket = path
		e.must(e.connect(local).Admin().CreateDatabase(ctx, "test", Password))
		local.Database, local.Password = "test", Password
		db := e.connect(local)
		e.must(db.CreateTable(ctx, events()))
		e.rows(db.Insert(ctx, database.InsertInto("events").Set("id", 1)))
		// The same in a URL, whatever host it names: the host is not
		// reached.
		byURL := e.connect(fmt.Sprintf("database://test:%s@nowhere.invalid?socket=%s", Password, Escaped(path)))
		e.same(e.ids(byURL), ints(1))
		// TCP in the clear is still refused, and TCP under TLS reads the same.
		e.refused(database.CodeAccessDenied, s.ConfigWith("test", Password, true))
		e.same(e.ids(e.connect(s.Config("test"))), ints(1))

		// A socket is not encrypted: asked for both, the client refuses.
		both := local
		both.TLS = &database.TLS{CA: Fixture("ca.pem")}
		e.refused(database.CodeInvalidRequest, both)
		_, err := database.ParseURL(fmt.Sprintf("database://test:%s@localhost?socket=%s&tls=on", Password, Escaped(path)))
		e.code(database.CodeInvalidRequest, err)
		// A socket that is not there is named in the refusal.
		missing := local
		missing.Socket = path + ".gone"
		e.contains(e.refused(database.CodeConnection, missing).Message, path+".gone")
	}},
}

// ---------------------------------------------------------------- archive

var archive = []test{
	// R-O9: what the archive holds is listed, and a database is restored
	// from it as of a commit, as of a time and as of its end.
	{"ADatabaseIsRestoredFromTheArchiveAsOfAMoment", func(e *env) {
		e.server()
		s := NewServerWith(e, "", "DATABASE_ARCHIVE="+e.tempDir(), "DATABASE_ARCHIVE_SECONDS=1")
		admin := s.Admin(e).Admin()
		db := s.Client(e, "shop")
		e.must(db.CreateTable(ctx, events()))
		for id := range 10 {
			e.rows(db.Insert(ctx, database.InsertInto("events").Set("id", id).Set("body", "tea")))
		}
		e.must(admin.Checkpoint(ctx))
		base, err := admin.Base(ctx, "shop")
		e.must(err)
		e.contains(base, "shop")
		// Each commit is listed with its position: the moment before the
		// rows are deleted is the commit before the delete.
		beforeDelete, err := database.TimestampOf(time.Now())
		e.must(err)
		_, err = db.Delete(ctx, database.DeleteFrom("events").Planned().Filter(database.Col("id").Ge(5)))
		e.must(err)
		e.must(admin.Checkpoint(ctx))
		listed, err := admin.Archive(ctx, "shop", true)
		e.must(err)
		var positions []string
		for _, line := range strings.Split(listed, "\n") {
			if strings.Contains(line, " bytes") && !strings.Contains(line, "base") {
				positions = append(positions, strings.Fields(line)[0])
			}
		}
		if len(positions) != 12 {
			e.Fatalf("expected the table, ten rows and the delete, got %d commits in:\n%s", len(positions), listed)
		}
		generation, offset, _ := strings.Cut(positions[10], ":")
		g, err := strconv.ParseUint(generation, 10, 64)
		e.must(err)
		o, err := strconv.ParseUint(offset, 10, 64)
		e.must(err)
		before := database.MomentPosition(g, o)
		summary, err := admin.Archive(ctx, "shop", false)
		e.must(err)
		if strings.Contains(summary, positions[10]) {
			e.Fatalf("without the commits, none is listed:\n%s", summary)
		}

		// Only the administrator restores; not over a database unasked;
		// not to a name without a password; not from a history that is
		// not there.
		_, err = db.Admin().Recover(ctx, "shop", before, "shop", true, "")
		e.code(database.CodeAccessDenied, err)
		_, err = admin.Recover(ctx, "shop", before, "shop", false, "")
		e.code(database.CodeAlreadyExists, err)
		_, err = admin.Recover(ctx, "shop", before, "copy", false, "")
		e.contains(e.code(database.CodeInvalidRequest, err).Message, "no password yet")
		_, err = admin.Recover(ctx, "none", before, "copy", false, Password)
		e.code(database.CodeNotFound, err)

		// As of a time before the delete, a copy has the ten rows there
		// were then.
		_, err = admin.Recover(ctx, "shop", database.MomentTime(beforeDelete), "earlier", false, Password)
		e.must(err)
		e.same(len(e.ids(e.connect(at(s, "earlier")))), 10)

		// Restored over itself as of the commit before the delete: its
		// connections are told, and a new one finds the ten rows.
		_, err = admin.Recover(ctx, "shop", before, "shop", true, "")
		e.must(err)
		_, err = db.Query(ctx, database.QueryTable("events").Planned())
		e.code(database.CodeUnavailable, err)
		restored := e.connect(at(s, "shop"))
		e.same(len(e.ids(restored)), 10)
		e.rows(restored.Insert(ctx, database.InsertInto("events").Set("id", 10)))
		now, err := database.TimestampOf(time.Now())
		e.must(err)
		// The archive is whole up to the checkpoint.
		e.must(admin.Checkpoint(ctx))

		// As of its end, and as of the time after the last commit, a copy
		// has all eleven.
		report, err := admin.Recover(ctx, "shop", database.MomentEnd(), "then", false, Password)
		e.must(err)
		e.contains(report, "restored from shop.")
		e.same(len(e.ids(e.connect(at(s, "then")))), 11)
		_, err = admin.Recover(ctx, "shop", database.MomentTime(now), "then", true, "")
		e.must(err)
		e.same(len(e.ids(e.connect(at(s, "then")))), 11)
		// The zero Moment is the end.
		_, err = admin.Recover(ctx, "shop", database.Moment{}, "then", true, "")
		e.must(err)
		e.same(len(e.ids(e.connect(at(s, "then")))), 11)
		_, err = e.connect(at(s, "then")).Admin().Check(ctx)
		e.must(err)
	}},
	{"AServerWithoutAnArchiveSaysSo", func(e *env) {
		admin := e.server().Admin(e).Admin()
		_, err := admin.Base(ctx)
		e.contains(e.code(database.CodeInvalidRequest, err).Message, "DATABASE_ARCHIVE")
		_, err = admin.Archive(ctx, e.name, false)
		e.contains(err.Error(), "DATABASE_ARCHIVE")
	}},
}

// ----------------------------------------------------------------- moving

// cluster skips the test where the server was built without its cluster
// feature, which holds, moves and attaches databases: the CI builds it
// with the feature.
func (e *env) cluster() *Server {
	e.Helper()
	s := e.server()
	_, err := s.Admin(e).Admin().Hold(ctx, "nothing_here")
	if code, _ := database.CodeOf(err); code == database.CodeInvalidRequest && strings.Contains(err.Error(), "without `cluster`") {
		e.Skip("the server was built without `cluster`: cargo build -p hoie-database --features tls,cluster")
	}
	e.code(database.CodeNotFound, err)
	return s
}

var moving = []test{
	// R-O15: a held database answers reads and takes no write until it
	// is let go of.
	{"AHeldDatabaseTakesNoWriteUntilItIsLetGo", func(e *env) {
		s := e.cluster()
		db := e.db
		e.must(db.CreateTable(ctx, events()))
		e.rows(db.Insert(ctx, database.InsertInto("events").Set("id", 1)))
		// Begun before the hold, beside the writers: it has read, and
		// holds no lock for the hold to wait on.
		beside, err := db.BeginOptimistic(ctx)
		e.must(err)
		e.rows(beside.Insert(ctx, database.InsertInto("events").Set("id", 2)))

		admin := s.Admin(e)
		held, err := admin.Admin().Hold(ctx, e.name)
		e.must(err)
		e.same(held.Name(), e.name)
		_, err = db.Insert(ctx, database.InsertInto("events").Set("id", 3))
		e.contains(e.code(database.CodeUnavailable, err).Message, "being moved")
		e.code(database.CodeUnavailable, beside.Commit(ctx))
		e.code(database.CodeUnavailable, update(db, database.UpdateTable("events").Key(1).Set("body", "x")))
		_, err = db.Batch(ctx, database.NewBatch().Add(database.InsertInto("events").Set("id", 4)))
		e.code(database.CodeUnavailable, err)
		_, err = db.Begin(ctx)
		e.code(database.CodeUnavailable, err)
		e.code(database.CodeUnavailable, db.Roles().Create(ctx, "reader", "role-password"))
		// Reads go on, and so does what looks after the files.
		e.same(e.ids(db), ints(1))
		e.must(db.Read(ctx, func(tx *database.Transaction) error {
			e.same(e.ids(tx), ints(1))
			return nil
		}))
		e.must(admin.Admin().Checkpoint(ctx))
		// One holder at a time, and only the administrator.
		other := s.Admin(e)
		_, err = other.Admin().Hold(ctx, e.name)
		e.code(database.CodeUnavailable, err)
		_, err = db.Admin().Hold(ctx, e.name)
		e.code(database.CodeAccessDenied, err)

		held.Release()
		held.Release()
		e.code(database.CodeInvalidRequest, held.DropDatabase(ctx))
		// The server lets go when it sees the connection close.
		deadline := time.Now().Add(10 * time.Second)
		for {
			_, err := db.Insert(ctx, database.InsertInto("events").Set("id", 3))
			if err == nil {
				break
			}
			e.code(database.CodeUnavailable, err)
			if time.Now().After(deadline) {
				e.Fatal("a database let go of takes no write")
			}
			time.Sleep(10 * time.Millisecond)
		}
		e.same(e.ids(db), ints(1, 3))
		// It can be held again, and dropped by its holder.
		held, err = other.Admin().Hold(ctx, e.name)
		e.must(err)
		e.must(held.DropDatabase(ctx))
		e.code(database.CodeInvalidRequest, held.DropDatabase(ctx))
		names, err := admin.Admin().ListDatabases(ctx)
		e.must(err)
		if slices.Contains(names, e.name) {
			e.Fatalf("%s was dropped and is among %v", e.name, names)
		}
	}},
	// R-O15: a moved database is on the destination with everything it
	// held, and gone from the source.
	{"ADatabaseMovesWithEverythingItHolds", func(e *env) {
		e.cluster()
		from, to := NewServer(e, ""), NewServer(e, "")
		stays := from.Client(e, "stays")
		e.must(stays.CreateTable(ctx, events()))
		e.rows(stays.Insert(ctx, database.InsertInto("events").Set("id", 7)))
		shop := from.Client(e, "shop", func(c *database.Config) { c.PoolSize = 1 })
		e.must(shop.CreateTable(ctx, database.NewTable("orders").
			Column(database.NewColumn("id", database.TypeInt).AutoIncrement()).
			Column(database.NewColumn("item", database.TypeText)).
			PrimaryKey("id").
			Index(database.NewIndex("orders_item").On("item"))))
		for _, item := range []string{"tea", "milk", "bread"} {
			e.rows(shop.Insert(ctx, database.InsertInto("orders").Set("item", item)))
		}
		e.rows(shop.Delete(ctx, database.DeleteFrom("orders").Key(3)))
		e.must(shop.Roles().Create(ctx, "reporting", "role-password"))
		e.must(shop.Roles().Grant(ctx, "reporting", database.RightsRead, "orders"))

		moved, err := database.MoveDatabase(ctx, from.Admin(e), to.Admin(e), "shop")
		e.must(err)
		if moved <= 0 {
			e.Fatalf("%d bytes moved", moved)
		}
		names := func(s *Server) []string {
			names, err := s.Admin(e).Admin().ListDatabases(ctx)
			e.must(err)
			return names
		}
		e.same(names(from), []string{"stays"})
		e.same(names(to), []string{"shop"})
		_, err = to.Admin(e).Admin().Check(ctx)
		e.must(err)
		// The client that was connected is told so, once, and then
		// refused by the server that no longer has it.
		_, err = shop.Query(ctx, database.QueryTable("orders").Planned())
		e.code(database.CodeUnavailable, err)
		_, err = shop.Query(ctx, database.QueryTable("orders").Planned())
		e.code(database.CodeAccessDenied, err)
		there := e.connect(at(to, "shop"))
		e.same(e.rows(there.Query(ctx, database.QueryTable("orders").Planned())).Column("item"), []any{"tea", "milk"})
		e.same(e.rows(there.Query(ctx, database.QueryTable("orders").Index("orders_item", database.KeyEq("milk")))).Column("item"), []any{"milk"})
		// The counter goes on from where it was, past the deleted row.
		e.same(e.row(e.rows(there.Insert(ctx, database.InsertInto("orders").Set("item", "jam").Returning("id"))).One()).Get("id"), int64(4))
		// The role came too, with its password and its rights.
		reporting := e.connect(fmt.Sprintf("database://shop:role-password@127.0.0.1:%d?role=reporting", to.Port))
		e.same(e.rows(reporting.Query(ctx, database.QueryTable("orders").Planned())).Len(), 3)
		_, err = reporting.Insert(ctx, database.InsertInto("orders").Set("item", "x"))
		e.code(database.CodeAccessDenied, err)
		// What was not moved is where it was.
		e.same(e.ids(stays), ints(7))
	}},
	// R-O15: a move that cannot be made changes nothing on either server.
	{"AMoveThatFailsLeavesTheDatabaseWhereItWas", func(e *env) {
		e.cluster()
		from, to := NewServer(e, ""), NewServer(e, "")
		shop := from.Client(e, "shop")
		e.must(shop.CreateTable(ctx, events()))
		e.rows(shop.Insert(ctx, database.InsertInto("events").Set("id", 1)))
		other := to.Client(e, "shop")
		e.must(other.CreateTable(ctx, events()))
		e.rows(other.Insert(ctx, database.InsertInto("events").Set("id", 99)))

		// The destination has a database of that name: it is not replaced.
		_, err := database.MoveDatabase(ctx, from.Admin(e), to.Admin(e), "shop")
		e.contains(e.code(database.CodeAlreadyExists, err).Message, "nothing was moved")
		// To the server it is on: likewise.
		_, err = database.MoveDatabase(ctx, from.Admin(e), from.Admin(e), "shop")
		e.code(database.CodeAlreadyExists, err)
		// A database the source does not have.
		_, err = database.MoveDatabase(ctx, from.Admin(e), to.Admin(e), "nothing")
		e.code(database.CodeNotFound, err)
		// A database's own password moves nothing.
		_, err = database.MoveDatabase(ctx, from.Client(e, "mine"), to.Admin(e), "mine")
		e.code(database.CodeAccessDenied, err)
		names, err := to.Admin(e).Admin().ListDatabases(ctx)
		e.must(err)
		e.same(names, []string{"shop"})
		// Both are as they were, and the source takes writes.
		e.rows(shop.Insert(ctx, database.InsertInto("events").Set("id", 2)))
		e.same(e.ids(shop), ints(1, 2))
		e.same(e.ids(other), ints(99))
	}},
	// R-O15: a connection to the destination lost during the restore. The
	// move cannot tell from here whether the restore's end reached the
	// destination, which then put the database in place, so it says what
	// to look at; this one is cut before the end, and the destination has
	// none.
	{"AMoveWhoseConnectionToTheDestinationIsLostSaysWhatToLookAt", func(e *env) {
		e.cluster()
		from, to := NewServer(e, ""), NewServer(e, "")
		shop := from.Client(e, "shop")
		e.must(shop.CreateTable(ctx, events()))
		body := strings.Repeat("x", 4000)
		for id := range 100 {
			e.rows(shop.Insert(ctx, database.InsertInto("events").Set("id", id).Set("body", body)))
		}

		// The destination reached through a forwarder that cuts a
		// connection once it has carried 64 KiB to the server: part way
		// through the dump of 400 KB, and long after the greeting.
		destination := to.Config("")
		destination.Port = cutting(e, to.Port, 64<<10)
		lost, err := database.MoveDatabase(ctx, from.Admin(e), e.connect(destination), "shop")
		if lost != 0 {
			e.Fatalf("%d bytes moved", lost)
		}
		message := e.code(database.CodeConnection, err).Message
		if !strings.HasPrefix(message, `database "shop" was not moved: the connection to the destination was lost (`) ||
			!strings.HasSuffix(message, `); it takes writes again here; if the destination now has "shop" (`+"`database list`"+` there), drop it there`) {
			e.Fatalf("%s", message)
		}
		// It is here, taking writes once the source has seen the holding
		// connection close; and cut before its end, the restore kept
		// nothing there.
		deadline := time.Now().Add(30 * time.Second)
		for {
			_, err := shop.Insert(ctx, database.InsertInto("events").Set("id", 100))
			if err == nil {
				break
			}
			if e.code(database.CodeUnavailable, err); time.Now().After(deadline) {
				e.Fatalf("still unavailable: %s", err)
			}
			time.Sleep(5 * time.Millisecond)
		}
		e.same(len(e.ids(shop)), 101)
		names, err := to.Admin(e).Admin().ListDatabases(ctx)
		e.must(err)
		e.same(len(names), 0)
	}},
}

// cutting is the port of a forwarder to onward that cuts each connection,
// both ways as a network cut leaves it, once it has carried after bytes
// to the server. It stops when the test ends.
func cutting(e *env, onward, after int) int {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	e.must(err)
	e.Cleanup(func() { listener.Close() })
	go func() {
		for {
			client, err := listener.Accept()
			if err != nil {
				return
			}
			go func() {
				defer client.Close()
				server, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", onward))
				if err != nil {
					return
				}
				defer server.Close()
				go io.Copy(client, server)
				io.CopyN(server, client, int64(after))
			}()
		}
	}()
	return listener.Addr().(*net.TCPAddr).Port
}

// ---------------------------------------------------------------- cluster

// node starts a server of the cluster whose archive and record of who
// has which database are in dir.
func (e *env) node(dir string) *Server {
	e.Helper()
	return NewServerWith(e, "",
		"DATABASE_ARCHIVE="+filepath.Join(dir, "archive"),
		"DATABASE_CLUSTER="+filepath.Join(dir, "cluster"),
		"DATABASE_NODE=127.0.0.1:{port}",
		"DATABASE_IDLE_SECONDS=0")
}

var clusters = []test{
	// R-O16: a database is let go of by hand, and asked for by hand on
	// another server of the cluster, which has it from the archive.
	{"ADatabaseIsLetGoOfAndAttachedByHand", func(e *env) {
		shared := e.cluster()
		dir := e.tempDir()
		e.must(os.Mkdir(filepath.Join(dir, "archive"), 0o755))
		nodes := []*Server{e.node(dir), e.node(dir)}
		direct := []*database.Admin{nodes[0].Admin(e).Admin(), nodes[1].Admin(e).Admin()}
		e.must(direct[0].CreateDatabase(ctx, "shop", Password))
		e.code(database.CodeAlreadyExists, direct[1].CreateDatabase(ctx, "shop", Password))
		e.must(direct[0].Attach(ctx, "shop", false))
		holder := slices.IndexFunc(nodes, func(s *Server) bool { return s.HasFiles("shop") })
		if holder < 0 {
			e.Fatal("no server has the database")
		}
		elsewhere := 1 - holder
		shop := e.connect(at(nodes[holder], "shop"))
		e.must(shop.CreateTable(ctx, events()))
		e.rows(shop.Insert(ctx, database.InsertInto("events").Set("id", 1)))

		// Let go of by hand: only where it is.
		e.code(database.CodeNotFound, direct[elsewhere].Detach(ctx, "shop"))
		e.must(direct[holder].Detach(ctx, "shop"))
		_, err := shop.Query(ctx, database.QueryTable("events").Planned())
		e.code(database.CodeConnection, err)
		// Asked for on the other, which has it from the archive, as often
		// as it is asked.
		e.must(direct[elsewhere].Attach(ctx, "shop", false))
		e.must(direct[elsewhere].Attach(ctx, "shop", false))
		if !nodes[elsewhere].HasFiles("shop") || nodes[holder].HasFiles("shop") {
			e.Fatal("the database is not on the server that attached it, and only there")
		}
		e.same(e.ids(e.connect(at(nodes[elsewhere], "shop"))), ints(1))
		// The server that does not have it takes it only by force.
		e.code(database.CodeUnavailable, direct[holder].Attach(ctx, "shop", false))
		e.must(direct[elsewhere].Detach(ctx, "shop"))

		// A server that is not one of a cluster says so.
		e.code(database.CodeInvalidRequest, shared.Admin(e).Admin().Attach(ctx, "shop", false))
		e.code(database.CodeInvalidRequest, shared.Admin(e).Admin().Detach(ctx, "shop"))
	}},
	// R-O21, R-O22: a sharded database is one database to this client,
	// which sends a statement for one shard straight to it and the rest
	// to the server it is connected to. A table says how it is split, a query that names no key is answered
	// by every shard, and a transaction that writes on two shards takes
	// effect on both or on neither, beside the other writers: none is
	// the only writer of both.
	{"AShardedDatabaseIsOneDatabaseToItsClient", func(e *env) {
		shared := e.cluster()
		dir := e.tempDir()
		e.must(os.Mkdir(filepath.Join(dir, "archive"), 0o755))
		node := e.node(dir)
		admin := node.Admin(e).Admin()
		e.must(admin.CreateShardedDatabase(ctx, "shop", Password, 2))
		e.code(database.CodeAlreadyExists, admin.CreateShardedDatabase(ctx, "shop", Password, 2))
		e.must(admin.CreateShardedDatabaseIfNotExists(ctx, "shop", Password, 2))
		// A server that is not one of a cluster makes none.
		e.code(database.CodeInvalidRequest, shared.Admin(e).Admin().CreateShardedDatabase(ctx, "shop", Password, 2))
		shop := e.connect(at(node, "shop"))

		orders := database.NewTable("orders").
			Column(database.NewColumn("customer", database.TypeInt)).
			Column(database.NewColumn("n", database.TypeInt)).
			Column(database.NewColumn("item", database.TypeInt)).
			PrimaryKey("customer", "n")
		items := database.NewTable("items").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("price", database.TypeInt)).PrimaryKey("id")
		e.must(shop.CreateShardedTable(ctx, orders, "customer"))
		e.must(shop.CreateReferenceTable(ctx, items))
		e.code(database.CodeAlreadyExists, shop.CreateShardedTable(ctx, orders, "customer"))
		// A table that does not say how it is split is not made, nor is
		// one that does in a database that is not sharded.
		e.contains(e.code(database.CodeInvalidRequest, shop.CreateTable(ctx, events())).Message, "how it is split")
		e.code(database.CodeInvalidRequest, e.db.CreateShardedTable(ctx, orders, "customer"))
		e.code(database.CodeInvalidRequest, e.db.CreateReferenceTable(ctx, items))

		e.same(e.rows(shop.Insert(ctx, database.InsertInto("items").Columns("id", "price").Values(1, 5).Values(2, 7))).Affected, uint64(2))
		var customers []any
		for customer := 1; customer <= 20; customer++ {
			e.same(e.rows(shop.Insert(ctx, database.InsertInto("orders").Set("customer", customer).Set("n", 1).Set("item", 1))).Affected, uint64(1))
			customers = append(customers, int64(customer))
		}
		// Each shard is a database of the cluster: it has the reference
		// table whole, and the orders of its own customers.
		held := func(shard int) []any {
			e.Helper()
			db := e.connect(at(node, fmt.Sprintf("shop--%d", shard)))
			e.same(e.rows(db.Query(ctx, database.QueryTable("items").Planned().OrderBy(database.Col("id")))).Column("price"), ints(5, 7))
			return e.rows(db.Query(ctx, database.QueryTable("orders").Planned())).Column("customer")
		}
		first, second := held(0), held(1)
		if !slices.Contains(first, any(int64(1))) || !slices.Contains(second, any(int64(2))) || len(first)+len(second) != 20 {
			e.Fatalf("customer 1 is not in the first shard and customer 2 in the second, each of the 20 in one: %v and %v", first, second)
		}

		// One query reads the rows of every shard, and what orders and
		// cuts them holds over all of them.
		all := e.rows(shop.Query(ctx, database.QueryTable("orders").Planned())).Column("customer")
		slices.SortFunc(all, func(a, b any) int { return int(a.(int64) - b.(int64)) })
		e.same(all, customers)
		last := e.rows(shop.Query(ctx, database.QueryTable("orders").Planned().OrderBy(database.Col("customer").Desc()).Limit(3)))
		e.same(last.Column("customer"), ints(20, 19, 18))
		e.same(e.rows(shop.Query(ctx, database.QueryTable("items").Planned().OrderBy(database.Col("id")))).Column("price"), ints(5, 7))

		// A transaction that writes the orders of customers 1 and 2, who
		// are in different shards, reads both as it wrote them. Committed,
		// both are written.
		items12 := func(db database.Db) []int64 {
			e.Helper()
			var read []int64
			for _, customer := range []int{1, 2} {
				read = append(read, e.found(db.Get(ctx, "orders", customer, 1)).Get("item").(int64))
			}
			return read
		}
		var seen []int64
		setBoth := func(tx *database.Transaction, item int) error {
			for _, customer := range []int{1, 2} {
				if err := update(tx, database.UpdateTable("orders").Key(customer, 1).Set("item", item)); err != nil {
					return err
				}
			}
			seen = items12(tx)
			return nil
		}
		e.must(shop.Transaction(ctx, func(tx *database.Transaction) error { return setBoth(tx, 2) }))
		e.same(seen, []int64{2, 2})
		e.same(items12(shop), []int64{2, 2})
		// Rolled back, neither is.
		err := shop.Transaction(ctx, func(tx *database.Transaction) error {
			if err := setBoth(tx, 3); err != nil {
				return err
			}
			return errChangedMyMind
		})
		if !errors.Is(err, errChangedMyMind) {
			e.Fatalf("expected the work's own error, got %v", err)
		}
		e.same(seen, []int64{3, 3})
		e.same(items12(shop), []int64{2, 2})
		// The only writer of one shard is refused the other. Exclusive
		// ends there; Transaction, told to run its work so from the
		// start, then runs it beside the other writers, and commits.
		e.code(database.CodeSeveralShards, shop.Exclusive(ctx, func(tx *database.Transaction) error { return setBoth(tx, 4) }))
		e.same(items12(shop), []int64{2, 2})
		calls := 0
		e.must(e.connect(at(node, "shop")+"?optimistic_runs=0").Transaction(ctx, func(tx *database.Transaction) error {
			calls++
			return setBoth(tx, 5)
		}))
		e.same(calls, 2)
		e.same(items12(shop), []int64{5, 5})

		// It is listed once, by its own name, and dropped as one.
		listed, err := admin.ListDatabases(ctx)
		e.must(err)
		e.same(listed, []string{"shop"})
		e.must(admin.DropDatabase(ctx, "shop"))
		listed, err = admin.ListDatabases(ctx)
		e.must(err)
		e.same(len(listed), 0)
	}},
}
