package databasetest

import (
	"bytes"
	"crypto"
	"crypto/ecdsa"
	"crypto/ed25519"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/rsa"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/asn1"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"math/big"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	database "github.com/hoiekim/database/clients/go"
)

// The tests here are about what only a server has: they are skipped
// where there is none.

// connect connects to a URL or a configuration, closing the client when
// the test ends.
func (e *env) connect(target any) *database.Client {
	e.Helper()
	client, err := open(target)
	e.must(err)
	e.Cleanup(func() { client.Close() })
	return client
}

// refused is the error of connecting to a URL or a configuration, which
// must have the code want.
func (e *env) refused(want database.ErrorCode, target any) *database.DbError {
	e.Helper()
	client, err := open(target)
	if err == nil {
		client.Close()
	}
	return e.code(want, err)
}

func open(target any) (*database.Client, error) {
	if url, isURL := target.(string); isURL {
		return database.Connect(ctx, url)
	}
	return database.ConnectConfig(ctx, target.(database.Config))
}

func (e *env) matches(text, pattern string) {
	e.Helper()
	if !regexp.MustCompile(pattern).MatchString(text) {
		e.Fatalf("%q does not match %q", text, pattern)
	}
}

// ------------------------------------------------------------ administration

var administration = []test{
	{"DatabasesAndPasswords", func(e *env) {
		s := e.server()
		admin := s.Admin(e).Admin()
		names, err := admin.ListDatabases(ctx)
		e.must(err)
		if !slices.Contains(names, e.name) {
			e.Fatalf("%s is not among %v", e.name, names)
		}
		other := e.name + "_other"
		at := "127.0.0.1:" + strconv.Itoa(s.Port)
		e.must(admin.CreateDatabase(ctx, other, "first"))
		e.code(database.CodeAlreadyExists, admin.CreateDatabase(ctx, other, "first"))
		e.must(admin.CreateDatabaseIfNotExists(ctx, other, "ignored"))
		e.connect(fmt.Sprintf("database://%s:first@%s", other, at))
		e.must(admin.SetPassword(ctx, other, "s3cr@t/2"))
		e.refused(database.CodeAccessDenied, fmt.Sprintf("database://%s:first@%s", other, at))
		e.connect(fmt.Sprintf("database://anything:s3cr%%40t%%2F2@%s/%s?pool=1&name=test", at, other))
		e.refused(database.CodeAccessDenied, fmt.Sprintf("database://nothing:%s@%s", Password, at))
		// A database's own password does not administer the server.
		_, err = e.db.Admin().ListDatabases(ctx)
		e.code(database.CodeAccessDenied, err)
		e.code(database.CodeAccessDenied, e.db.Admin().CreateDatabase(ctx, "x", "y"))
		e.must(admin.DropDatabase(ctx, other))
		e.must(admin.DropDatabaseIfExists(ctx, other))
		e.code(database.CodeNotFound, admin.DropDatabase(ctx, other))
		names, err = admin.ListDatabases(ctx)
		e.must(err)
		if slices.Contains(names, other) {
			e.Fatalf("the dropped %s is among %v", other, names)
		}
		unreachable := e.refused(database.CodeConnection, "database://a:b@127.0.0.1:1")
		e.contains(unreachable.Message, "127.0.0.1:1")
		// Times longer than a time.Duration holds, which a URL may ask
		// for, are taken as no limit.
		far := e.connect(fmt.Sprintf("database://%s@%s/%s?connect_timeout=1e10&statement_timeout=1e10", Password, at, e.name))
		e.must(far.Ping(ctx))
	}},
	{"LazyClientDefersConnectingUntilFirstRequest", func(e *env) {
		s := e.server()
		_, err := database.Lazy("not-a-url")
		e.code(database.CodeInvalidRequest, err)

		unreachable, err := database.Lazy("database://a:b@127.0.0.1:1")
		e.must(err)
		e.code(database.CodeConnection, unreachable.Ping(ctx))

		byURL, err := database.Lazy(fmt.Sprintf("database://%s:%s@127.0.0.1:%d", e.name, Password, s.Port))
		e.must(err)
		e.Cleanup(func() { byURL.Close() })
		e.must(byURL.CreateTable(ctx, database.NewTable("items").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id")))
		e.rows(byURL.Insert(ctx, database.InsertInto("items").Set("id", 7)))

		byConfig, err := database.LazyConfig(s.Config(e.name))
		e.must(err)
		e.Cleanup(func() { byConfig.Close() })
		e.same(e.found(byConfig.Get(ctx, "items", 7)).Get("id"), int64(7))
		byConfig.Close()
		e.must(byConfig.Ping(ctx))
	}},
	{"CheckCheckpointStatsDumpAndRestore", func(e *env) {
		s := e.server()
		db := e.db
		e.must(db.CreateTable(ctx, users()))
		e.rows(db.Insert(ctx, database.InsertInto("users").Columns("name", "age").Values("ann", 30).Values("bob", 40)))
		e.must(db.Admin().Checkpoint(ctx))
		check, err := db.Admin().Check(ctx)
		e.must(err)
		e.contains(check, "users")
		stats, err := db.Admin().Stats(ctx)
		e.must(err)
		e.contains(stats, "optimistic transactions")

		var dump bytes.Buffer
		written, err := db.Admin().Dump(ctx, &dump)
		e.must(err)
		e.same(written, int64(dump.Len()))
		if written == 0 {
			e.Fatal("the dump is empty")
		}

		admin := s.Admin(e).Admin()
		e.rows(db.Delete(ctx, database.DeleteFrom("users").Key(1)))
		e.code(database.CodeAlreadyExists, admin.Restore(ctx, bytes.NewReader(dump.Bytes()), false))
		e.must(admin.Restore(ctx, bytes.NewReader(dump.Bytes()), true))
		// The database was replaced under the old connections: they are
		// told to reconnect, and a new client reads what the dump held.
		_, err = db.Query(ctx, database.QueryTable("users").Planned())
		e.code(database.CodeUnavailable, err)
		restored := e.connect(s.Config(e.name))
		e.same(e.rows(restored.Query(ctx, database.QueryTable("users").Planned())).Column("name"), []any{"ann", "bob"})
		e.code(database.CodeInvalidRequest, admin.Restore(ctx, bytes.NewReader(dump.Bytes()[:written/2]), true))
		e.same(e.rows(restored.Query(ctx, database.QueryTable("users").Planned())).Column("name"), []any{"ann", "bob"})
	}},
}

// ------------------------------------------------------------------ roles

// withReader is a test on a database with users and orders, and a role
// reader that may read users, made by the database's owner.
func withReader(name string, run func(e *env, s *Server)) test {
	return test{name, func(e *env) {
		s := e.server()
		e.must(e.db.CreateTable(ctx, users()))
		e.must(e.db.CreateTable(ctx, orders()))
		e.rows(e.db.Insert(ctx, database.InsertInto("users").Set("name", "ann")))
		e.must(e.db.Roles().Create(ctx, "reader", "reader-password"))
		e.must(e.db.Roles().Grant(ctx, "reader", database.RightsRead, "users"))
		run(e, s)
	}}
}

func roleConfig(e *env, s *Server, role, password string) database.Config {
	config := s.ConfigWith(e.name, password, false)
	config.Role = role
	config.PoolSize = 1
	return config
}

var roles = []test{
	withReader("ARoleDoesWhatItWasGrantedAndNothingElse", func(e *env, s *Server) {
		// R-A1: the role is named in the greeting's database, which this
		// client's protocol version has like every other.
		reader := e.connect(roleConfig(e, s, "reader", "reader-password"))
		e.same(e.rows(reader.Query(ctx, database.QueryTable("users").Planned().Columns("name"))).ColumnAt(0), []any{"ann"})
		byURL := e.connect(fmt.Sprintf("database://%s:reader-password@127.0.0.1:%d?role=reader", e.name, s.Port))
		e.same(e.rows(byURL.Query(ctx, database.QueryTable("users").Planned())).Len(), 1)

		// R-A2: no statement reads or changes a table without the right,
		// and the refusal names the role.
		_, err := reader.Query(ctx, database.QueryTable("orders").Planned())
		read := e.code(database.CodeAccessDenied, err)
		e.contains(read.Message, `role "reader"`)
		e.contains(read.Message, `"orders"`)
		writes := []func() error{
			func() error {
				_, err := reader.Insert(ctx, database.InsertInto("users").Set("name", "bob"))
				return err
			},
			func() error {
				return update(reader, database.UpdateTable("users").Planned().Filter(database.Col("name").Eq("ann")).Set("age", 1))
			},
			func() error {
				_, err := reader.Delete(ctx, database.DeleteFrom("users").Planned().Filter(database.Col("name").Eq("ann")))
				return err
			},
			func() error { return reader.DropTable(ctx, "users") },
		}
		for _, write := range writes {
			e.contains(e.code(database.CodeAccessDenied, write()).Message, `role "reader"`)
		}
		// The role is still served after a refusal, and nothing was changed.
		e.same(e.rows(reader.Query(ctx, database.QueryTable("users").Planned().Columns("name", "age"))).Maps(), []map[string]any{{"name": "ann", "age": int64(0)}})

		// The database's own password does beside the role what it always did.
		e.rows(e.db.Insert(ctx, database.InsertInto("users").Set("name", "bob")))
		e.same(e.rows(e.db.Query(ctx, database.QueryTable("orders").Planned())).Len(), 0)
		e.same(e.rows(reader.Query(ctx, database.QueryTable("users").Planned().Columns("name").OrderBy(database.Col("name")))).ColumnAt(0), []any{"ann", "bob"})
	}),
	withReader("ARoleConnectsWithItsOwnPasswordAndNoOther", func(e *env, s *Server) {
		// R-A1: the password that opens a role's connection is the role's.
		e.connect(roleConfig(e, s, "reader", "reader-password")).Close()
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "reader", "not-the-password"))
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "reader", Password))
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "nobody", "reader-password"))
		e.refused(database.CodeAccessDenied, fmt.Sprintf("database://%s:%s@127.0.0.1:%d?role=reader", e.name, Password, s.Port))
		// The role's password is not the database's.
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "", "reader-password"))
		// A role that was dropped connects no more.
		e.must(e.db.Roles().Drop(ctx, "reader"))
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "reader", "reader-password"))
	}),
	withReader("ARevokeBindsTheNextStatementOfARoleAlreadyConnected", func(e *env, s *Server) {
		reader := e.connect(roleConfig(e, s, "reader", "reader-password"))
		e.same(e.rows(reader.Query(ctx, database.QueryTable("users").Planned())).Len(), 1)
		// R-A4: the revoke is answered when it returns, and the read that
		// begins after it goes over the connection made before it.
		e.must(e.db.Roles().Revoke(ctx, "reader", database.RightsRead, "users"))
		_, err := reader.Query(ctx, database.QueryTable("users").Planned())
		e.contains(e.code(database.CodeAccessDenied, err).Message, `role "reader"`)
		e.must(e.db.Roles().GrantEverywhere(ctx, "reader", database.RightsRead))
		e.same(e.rows(reader.Query(ctx, database.QueryTable("users").Planned())).Len(), 1)
		e.same(e.rows(reader.Query(ctx, database.QueryTable("orders").Planned())).Len(), 0)
		// The operator's command and the client change the same roles.
		s.Role(e, "", "revoke", e.name, "reader", "read")
		_, err = reader.Query(ctx, database.QueryTable("orders").Planned())
		e.code(database.CodeAccessDenied, err)
		listed, err := e.db.Roles().List(ctx)
		e.must(err)
		e.same(listed, []database.RoleRights{{Role: "reader", Rights: database.RightsNone}})
	}),
	{"RolesAreMadeGrantedAndListedByTheDatabasesOwner", func(e *env) {
		s := e.server()
		db := e.db
		e.must(db.CreateTable(ctx, users()))
		e.must(db.CreateTable(ctx, orders()))
		roles := db.Roles()
		listed := func() []database.RoleRights {
			e.Helper()
			listed, err := roles.List(ctx)
			e.must(err)
			return listed
		}
		e.same(len(listed()), 0)

		e.must(roles.Create(ctx, "chief", "p"))
		e.code(database.CodeAlreadyExists, roles.Create(ctx, "chief", "p"))
		e.must(roles.CreateIfNotExists(ctx, "chief", "ignored"))
		e.must(roles.GrantEverywhere(ctx, "chief", database.RightsAll))
		e.same(listed(), []database.RoleRights{{Role: "chief", Rights: database.RightsAll}})
		// The password is the first one: the second create did nothing.
		chief := e.connect(roleConfig(e, s, "chief", "p"))
		e.rows(chief.Insert(ctx, database.InsertInto("users").Set("name", "cy")))
		e.must(roles.SetPassword(ctx, "chief", "q"))
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "chief", "p"))
		e.connect(roleConfig(e, s, "chief", "q"))

		// What the requests answer where there is nothing to act on.
		e.code(database.CodeNotFound, roles.Drop(ctx, "nobody"))
		e.must(roles.DropIfExists(ctx, "nobody"))
		e.code(database.CodeNotFound, roles.Grant(ctx, "nobody", database.RightsRead, "users"))
		e.code(database.CodeNotFound, roles.Grant(ctx, "chief", database.RightsRead, "no_table"))
		e.code(database.CodeNotFound, roles.SetPassword(ctx, "nobody", "p"))
		// Names are held to what a greeting carries, and a password is
		// never empty.
		for _, bad := range []string{"", "Reader", "a/b", "a b", "a.b"} {
			e.code(database.CodeInvalidRequest, roles.Create(ctx, bad, "p"))
		}
		e.code(database.CodeInvalidRequest, roles.Create(ctx, "empty", ""))
		e.code(database.CodeInvalidRequest, roles.SetPassword(ctx, "chief", ""))

		// Rights add up grant by grant and are taken away revoke by
		// revoke, table by table and on every table; a table with none
		// left is not listed.
		e.must(roles.Create(ctx, "clerk", "p"))
		e.must(roles.Grant(ctx, "clerk", database.RightsRead|database.RightsInsert, "users"))
		e.must(roles.Grant(ctx, "clerk", database.RightsUpdate, "users"))
		e.must(roles.Grant(ctx, "clerk", database.RightsRead, "orders"))
		e.must(roles.Revoke(ctx, "clerk", database.RightsInsert|database.RightsDelete, "users"))
		e.must(roles.Revoke(ctx, "clerk", database.RightsRead, "orders"))
		e.must(roles.GrantEverywhere(ctx, "clerk", database.RightsSchema))
		var clerk []database.RoleRights
		for _, each := range listed() {
			if each.Role == "clerk" {
				clerk = append(clerk, each)
			}
		}
		e.same(clerk, []database.RoleRights{
			{Role: "clerk", Rights: database.RightsSchema},
			{Role: "clerk", Table: "users", Rights: database.RightsRead | database.RightsUpdate},
		})
		e.same(clerk[1].Rights.Names(), []string{"read", "update"})
		e.must(roles.RevokeEverywhere(ctx, "clerk", database.RightsSchema))
		clerkDb := e.connect(roleConfig(e, s, "clerk", "p"))
		e.same(e.rows(clerkDb.Query(ctx, database.QueryTable("users").Planned().Columns("name"))).ColumnAt(0), []any{"cy"})
		e.must(update(clerkDb, database.UpdateTable("users").Planned().Filter(database.Col("name").Eq("cy")).Set("age", 2)))
		_, err := clerkDb.Insert(ctx, database.InsertInto("users").Set("name", "dee"))
		e.code(database.CodeAccessDenied, err)
		e.code(database.CodeAccessDenied, clerkDb.DropTable(ctx, "orders"))
		// Nor does a role change roles, its own or any other.
		e.code(database.CodeAccessDenied, clerkDb.Roles().GrantEverywhere(ctx, "clerk", database.RightsAll))
		_, err = clerkDb.Roles().List(ctx)
		e.code(database.CodeAccessDenied, err)

		// A right the server has no name for is refused before anything
		// is sent: as every request the server would not read, with an
		// error that is not a *DbError.
		for _, err := range []error{
			roles.Grant(ctx, "clerk", database.Rights(64), "users"),
			roles.RevokeEverywhere(ctx, "clerk", database.RightsAll+1),
		} {
			if _, isDb := database.CodeOf(err); err == nil || isDb {
				e.Fatalf("a right that does not exist was refused with %v", err)
			}
			e.contains(err.Error(), "names a right that does not exist")
		}
		parsed, err := database.ParseRights("read")
		e.must(err)
		e.same(parsed, database.RightsRead)
		_, err = database.ParseRights("drop")
		e.code(database.CodeInvalidRequest, err)
		// The administrator connected to no database has no roles to list.
		_, err = s.Admin(e).Roles().List(ctx)
		e.code(database.CodeInvalidRequest, err)

		e.must(roles.Drop(ctx, "clerk"))
		e.refused(database.CodeAccessDenied, roleConfig(e, s, "clerk", "p"))
		e.same(listed(), []database.RoleRights{{Role: "chief", Rights: database.RightsAll}})
	}},
}

// --------------------------------------------------------------- restarts

var restarts = []test{
	// What a database moved to another server looks like to a client that
	// goes by its name: the server it was on answers Unavailable, and the
	// next connection leads to where the database now is.
	{"AClientWhoseDatabaseIsGoneFindsTheOneThatIsThereNext", func(e *env) {
		e.server()
		own := NewServer(e, "")
		db := own.Client(e, "moved", func(c *database.Config) { c.PoolSize = 1 })
		admin := own.Admin(e).Admin()
		table := database.NewTable("t").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id")
		e.must(db.CreateTable(ctx, table))
		e.rows(db.Insert(ctx, database.InsertInto("t").Set("id", 1)))
		e.must(admin.DropDatabase(ctx, "moved"))
		e.must(admin.CreateDatabase(ctx, "moved", Password))
		// The connection it had is told so once, and is not kept.
		_, err := db.Query(ctx, database.QueryTable("t").Planned())
		e.code(database.CodeUnavailable, err)
		e.must(db.CreateTable(ctx, table))
		e.rows(db.Insert(ctx, database.InsertInto("t").Set("id", 2)))
		e.same(e.rows(db.Query(ctx, database.QueryTable("t").Planned())).ColumnAt(0), ints(2))
	}},
}

// -------------------------------------------------------------------- TLS

// TLSURL is a URL of the database test on s, reached at host, with
// settings as its query.
func TLSURL(s *Server, host, settings string) string {
	return fmt.Sprintf("database://test:%s@%s:%d?%s", Password, host, s.Port, settings)
}

// Escaped is text as one part of a URL's query.
func Escaped(text string) string {
	return strings.ReplaceAll(url.QueryEscape(text), "+", "%20")
}

// overTLS is against a server that serves nothing in the clear, one that
// serves both, and the shared one, which serves no TLS.
func overTLS(t *testing.T, h Harness) {
	shared := h.Server()
	if shared == nil {
		t.Skip(ServerAlone)
	}
	required := NewServer(t, "required")
	optional := NewServer(t, "optional")
	for _, own := range []*Server{required, optional} {
		own.Client(t, "test").Close()
	}
	ca := "tls_ca=" + Escaped(Fixture("ca.pem"))
	run := func(name string, test func(e *env)) {
		t.Run(name, func(t *testing.T) { test(&env{T: t, h: h}) })
	}

	// R-O13: with TLS required, a greeting in the clear is refused whatever
	// password it carries, and the answer says why.
	run("AServerThatRequiresTLSRefusesAClientInTheClear", func(e *env) {
		for _, password := range []string{Password, "not-the-password"} {
			refused := e.refused(database.CodeAccessDenied, required.ConfigWith("test", password, true))
			e.contains(refused.Message, "only under TLS")
		}
	})

	// R-O13: where TLS is optional, one port serves both, and both see the
	// same data.
	run("AServerWhereTLSIsOptionalServesBoth", func(e *env) {
		secured := e.connect(optional.Config("test"))
		clear := e.connect(optional.ConfigWith("test", Password, true))
		e.must(secured.CreateTable(ctx, database.NewTable("notes").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id")))
		e.rows(secured.Insert(ctx, database.InsertInto("notes").Set("id", 1)))
		e.rows(clear.Insert(ctx, database.InsertInto("notes").Set("id", 2)))
		e.same(e.rows(secured.Query(ctx, database.QueryTable("notes").Planned())).ColumnAt(0), ints(1, 2))
		e.same(e.rows(clear.Query(ctx, database.QueryTable("notes").Planned())).ColumnAt(0), ints(1, 2))
	})

	// R-O12: a server the client cannot verify is not sent a greeting, also
	// where the server would have served the client in the clear.
	run("AClientRefusesAServerItCannotVerify", func(e *env) {
		for _, to := range []*Server{required, optional} {
			for _, settings := range []string{
				// Signed by an authority the client was not given.
				"tls_ca=" + Escaped(Fixture("stranger-ca.pem")),
				// The system's authorities have not signed it either.
				"tls=on",
				// The right authority, for a name the certificate does not carry.
				ca + "&tls_name=elsewhere.test",
			} {
				refused := e.refused(database.CodeConnection, TLSURL(to, "localhost", settings))
				e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .", to.Port))
			}
		}
		unread := e.refused(database.CodeConnection, TLSURL(required, "localhost", "tls_ca=%2Fnowhere%2Fca.pem"))
		e.matches(unread.Message, "TLS cannot be set up: /nowhere/ca.pem: .")
		empty := e.refused(database.CodeConnection, TLSURL(required, "localhost", "tls_ca="+Escaped(Fixture("server.key"))))
		e.matches(empty.Message, `TLS cannot be set up: .*server\.key holds no certificate`)
	})

	// R-O12: with no host and no tls_name there is no name to verify the
	// server's certificate for, and the client refuses before it dials,
	// as the Rust client refuses: Go's check of a certificate leaves the
	// name out when it is empty, and would take any certificate the
	// authorities issued for any name.
	run("AClientWithNoNameForTheCertificateRefusesBeforeDialing", func(e *env) {
		noName := regexp.QuoteMeta(`TLS cannot be set up: "" is not a name a certificate can be for`)
		for _, settings := range []string{ca, "tls=on", "tls_cert=" + Escaped(Fixture("server.pem"))} {
			// The URL's host [] is an empty address.
			url := fmt.Sprintf("database://test:%s@[]:%d?%s", Password, required.Port, settings)
			e.matches(e.refused(database.CodeConnection, url).Message, "^"+noName+"$")
		}
		for _, how := range []database.TLS{{CA: Fixture("ca.pem")}, {}, {Cert: Fixture("server.pem")}} {
			config := required.Config("test")
			config.Host = ""
			config.TLS = &how
			e.matches(e.refused(database.CodeConnection, config).Message, "^"+noName+"$")
		}
		// A file that cannot be read is said first, as the Rust client says it.
		unread := e.refused(database.CodeConnection, fmt.Sprintf("database://test:%s@[]:%d?tls_ca=%%2Fnowhere%%2Fca.pem", Password, required.Port))
		e.matches(unread.Message, "TLS cannot be set up: /nowhere/ca.pem: .")
	})

	// R-O12: a client given the server's certificate takes that one and
	// no other, whoever signed the other and whatever name it carries.
	run("AClientGivenTheCertificateTakesExactlyThatOne", func(e *env) {
		certificate := "tls_cert=" + Escaped(Fixture("server.pem"))
		for _, to := range []*Server{required, optional} {
			// No name is compared: neither the address nor a name the
			// certificate does not carry stands in the way.
			for _, settings := range []string{certificate, certificate + "&tls_name=not-in-the-certificate.test"} {
				e.must(e.connect(TLSURL(to, "127.0.0.1", settings)).Ping(ctx))
			}
			config := to.Config("test")
			config.TLS = &database.TLS{Cert: Fixture("server.pem")}
			e.must(e.connect(config).Ping(ctx))
			for _, other := range []string{"renewed.pem", "stranger.pem", "ca.pem"} {
				refused := e.refused(database.CodeConnection, TLSURL(to, "localhost", "tls_cert="+Escaped(Fixture(other))))
				e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .*not the one in .*%s", to.Port, regexp.QuoteMeta(other)))
			}
		}
		unread := e.refused(database.CodeConnection, TLSURL(required, "localhost", "tls_cert=%2Fnowhere%2Fserver.pem"))
		e.matches(unread.Message, "TLS cannot be set up: /nowhere/server.pem: .")
		empty := e.refused(database.CodeConnection, TLSURL(required, "localhost", "tls_cert="+Escaped(Fixture("server.key"))))
		e.matches(empty.Message, `TLS cannot be set up: .*server\.key holds no certificate`)
		// A server that serves no TLS is not talked to in the clear either.
		e.refused(database.CodeConnection, TLSURL(shared, "127.0.0.1", certificate))
	})

	// R-O12, rule 17(d): the authorities of tls_ca and the names a
	// certificate is for are read as the Rust client reads them. Each
	// certificate of a tls_ca file counts only as the issuer of one in
	// the server's chain; a name is looked for only among the
	// certificate's own names, never its common name, and a wildcard is
	// the whole leftmost label or nothing.
	run("AuthoritiesAndNamesAreReadAsTheRustClientReadsThem", func(e *env) {
		served := func(name string) *Server {
			s := NewServerServing(e, Fixture(name+".pem"), Fixture(name+".key"))
			s.Client(e, "test").Close()
			return s
		}
		file := func(name string, parts ...[]byte) string {
			path := filepath.Join(e.TempDir(), name)
			e.must(os.WriteFile(path, bytes.Join(parts, nil), 0o600))
			return path
		}
		read := func(name string) []byte {
			text, err := os.ReadFile(Fixture(name))
			e.must(err)
			return text
		}
		authority := func(path, name string) string {
			return "tls_ca=" + Escaped(path) + "&tls_name=" + name
		}
		accepted := func(to *Server, settings string) {
			e.Helper()
			e.must(e.connect(TLSURL(to, "127.0.0.1", settings)).Ping(ctx))
		}
		refused := func(to *Server, settings string) {
			e.Helper()
			refused := e.refused(database.CodeConnection, TLSURL(to, "127.0.0.1", settings))
			e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at 127.0.0.1:%d failed: .", to.Port))
		}

		// An intermediate authority is one to trust by itself, without
		// the root above it; the root is one too.
		chained := served("intermediate")
		for _, ca := range []string{"intermediate-ca.pem", "chain-ca.pem"} {
			for _, name := range []string{"database.test", "127.0.0.1"} {
				accepted(chained, authority(Fixture(ca), name))
			}
		}
		refused(chained, authority(Fixture("ca.pem"), "database.test"))
		// The server's own certificate is no authority, whether the
		// server sends the authority above it or not: it issued
		// nobody's in the chain.
		block, _ := pem.Decode(read("intermediate.pem"))
		refused(chained, authority(file("leaf.pem", pem.EncodeToMemory(block)), "database.test"))
		required := NewServer(e, "required")
		required.Client(e, "test").Close()
		refused(required, authority(Fixture("server.pem"), "localhost"))
		// Beside its authority, the root or the intermediate, it does no harm.
		accepted(required, authority(file("both.pem", read("server.pem"), read("ca.pem")), "localhost"))
		accepted(chained, authority(file("leaf-and-intermediate.pem", pem.EncodeToMemory(block), read("intermediate-ca.pem")), "database.test"))
		// A certificate that issued itself is its own authority.
		certificate, key := selfIssuedCertificate(e)
		selfIssued := NewServerServing(e, certificate, key)
		selfIssued.Client(e, "test").Close()
		accepted(selfIssued, authority(certificate, "localhost"))
		// Its own authority, it is still asked its dates.
		for _, from := range []time.Duration{-48 * time.Hour, 24 * time.Hour} {
			outdated := IssueCertificateWith(e, nil, false, func(template *x509.Certificate) {
				template.NotBefore, template.NotAfter = time.Now().Add(from), time.Now().Add(from+24*time.Hour)
			}, x509.ExtKeyUsageServerAuth)
			s := NewServerServing(e, outdated.File, outdated.KeyFile)
			s.Client(e, "test").Close()
			refused(s, authority(outdated.File, "localhost"))
		}
		// Named as its own issuer but signed with another's key, a
		// certificate did not issue itself, whatever key identifiers
		// it carries: alone it is no authority; beside the one that
		// signed it, it does no harm.
		signer := IssueCertificate(e, nil, true)
		ownKey := []byte{1, 2, 3, 4}
		directory, err := asn1.Marshal(asn1.RawValue{Class: asn1.ClassContextSpecific, Tag: 4, IsCompound: true, Bytes: signer.Certificate.RawSubject})
		e.must(err)
		otherSerial, err := asn1.Marshal(struct {
			KeyID  []byte `asn1:"tag:0"`
			Issuer asn1.RawValue
			Serial *big.Int `asn1:"tag:2"`
		}{signer.Certificate.SubjectKeyId, asn1.RawValue{Class: asn1.ClassContextSpecific, Tag: 1, IsCompound: true, Bytes: directory}, new(big.Int).Add(signer.Certificate.SerialNumber, big.NewInt(1))})
		e.must(err)
		for _, identifiers := range []func(*x509.Certificate){
			// None.
			func(*x509.Certificate) {},
			// The signer's, as the authority's.
			func(template *x509.Certificate) {
				template.SubjectKeyId, template.AuthorityKeyId = ownKey, signer.Certificate.SubjectKeyId
			},
			// Its own, as the authority's.
			func(template *x509.Certificate) { template.SubjectKeyId, template.AuthorityKeyId = ownKey, ownKey },
			// The signer's, with a serial number that is nobody's.
			func(template *x509.Certificate) {
				template.ExtraExtensions = []pkix.Extension{{Id: asn1.ObjectIdentifier{2, 5, 29, 35}, Value: otherSerial}}
			},
		} {
			named := IssueCertificateWith(e, signer, false, func(template *x509.Certificate) {
				template.RawSubject = signer.Certificate.RawSubject
				identifiers(template)
			}, x509.ExtKeyUsageServerAuth)
			s := NewServerServing(e, named.File, named.KeyFile)
			s.Client(e, "test").Close()
			own, err := os.ReadFile(named.File)
			e.must(err)
			authorities, err := os.ReadFile(signer.File)
			e.must(err)
			refused(s, authority(named.File, "localhost"))
			accepted(s, authority(file("named-and-signer.pem", own, authorities), "localhost"))
		}

		// A certificate whose subject's common name is the name, with no
		// names of its own, is for nothing; exactly that certificate is
		// still the server's.
		commonName := served("common-name")
		refused(commonName, authority(Fixture("chain-ca.pem"), "database.test"))
		accepted(commonName, "tls_cert="+Escaped(Fixture("common-name.pem"))+"&tls_name=database.test")

		// d*.example.test is for no name.
		partial := served("partial-wildcard")
		for _, name := range []string{"database.example.test", "d.example.test", "d*.example.test"} {
			refused(partial, authority(Fixture("chain-ca.pem"), name))
		}

		// Only the certificates of a file are read: a key beside them,
		// before or after, is passed over.
		accepted(chained, "tls_cert="+Escaped(file("with-key.pem", read("intermediate.key"), read("intermediate.pem"))))
		accepted(chained, authority(file("ca-with-key.pem", read("chain-ca.pem"), read("intermediate.key")), "database.test"))
	})

	// R-O12, rule 17(d): a certificate is for a server only where it
	// says so, as the Rust client (webpki) reads it: one for any use
	// (anyExtendedKeyUsage) is not, whether it is the server's own or an
	// intermediate's. Only the authority the chain ends in is not asked.
	run("ACertificateForAnyUseIsNotForAServer", func(e *env) {
		served := func(certificates ...*Issued) *Server { return servedChain(e, certificates...) }
		accepted := func(to *Server, authority *Issued) {
			e.Helper()
			e.must(e.connect(TLSURL(to, "localhost", "tls_ca="+Escaped(authority.File))).Ping(ctx))
		}
		refused := func(to *Server, authority *Issued) {
			e.Helper()
			refused := e.refused(database.CodeConnection, TLSURL(to, "localhost", "tls_ca="+Escaped(authority.File)))
			e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .*serverAuth", to.Port))
		}
		anyUse, serverAuth := x509.ExtKeyUsageAny, x509.ExtKeyUsageServerAuth

		// Its own issuer, the server's certificate is still asked.
		selfIssued := IssueCertificate(e, nil, false, anyUse)
		refused(served(selfIssued), selfIssued)

		authority := IssueCertificate(e, nil, true)
		refused(served(IssueCertificate(e, authority, false, anyUse)), authority)
		accepted(served(IssueCertificate(e, authority, false, anyUse, serverAuth)), authority)
		accepted(served(IssueCertificate(e, authority, false)), authority)

		// An intermediate for any use is asked, but not where it is the
		// authority given.
		intermediate := IssueCertificate(e, authority, true, anyUse)
		below := served(IssueCertificate(e, intermediate, false, serverAuth), intermediate)
		refused(below, authority)
		accepted(below, intermediate)

		// A list of uses that names none is no more for a server: Go
		// reads it as no limit, webpki refuses it. So for the server's
		// own certificate, its own issuer or not, and for an
		// intermediate's but where it is the authority given.
		noUses := IssueCertificateWith(e, nil, false, NoUses)
		refused(served(noUses), noUses)
		refused(served(IssueCertificateWith(e, authority, false, NoUses)), authority)
		unlisted := IssueCertificateWith(e, authority, true, NoUses)
		belowUnlisted := served(IssueCertificate(e, unlisted, false, serverAuth), unlisted)
		refused(belowUnlisted, authority)
		accepted(belowUnlisted, unlisted)
	})

	// R-O12, rule 17(d): the names an authority may vouch for
	// (nameConstraints) are kept, as the Rust client keeps them, both
	// where the authority is the one given and where it is an
	// intermediate below it.
	run("TheNamesAnAuthorityMayVouchForAreKept", func(e *env) {
		accepted := func(to *Server, authority *Issued, name string) {
			e.Helper()
			e.must(e.connect(TLSURL(to, "127.0.0.1", "tls_ca="+Escaped(authority.File)+"&tls_name="+name)).Ping(ctx))
		}
		refused := func(to *Server, authority *Issued, name string) {
			e.Helper()
			refused := e.refused(database.CodeConnection, TLSURL(to, "127.0.0.1", "tls_ca="+Escaped(authority.File)+"&tls_name="+name))
			e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at 127.0.0.1:%d failed: .", to.Port))
		}
		constrained := func(template *x509.Certificate) {
			template.PermittedDNSDomains = []string{".example.test"}
			template.PermittedDNSDomainsCritical = true
		}
		inside := NamedFor("database.example.test")

		root := IssueCertificateWith(e, nil, true, constrained)
		refused(servedChain(e, IssueCertificate(e, root, false)), root, "localhost")
		accepted(servedChain(e, IssueCertificateWith(e, root, false, inside)), root, "database.example.test")

		free := IssueCertificate(e, nil, true)
		intermediate := IssueCertificateWith(e, free, true, constrained)
		outside := servedChain(e, IssueCertificate(e, intermediate, false), intermediate)
		refused(outside, free, "localhost")
		refused(outside, intermediate, "localhost")
		within := servedChain(e, IssueCertificateWith(e, intermediate, false, inside), intermediate)
		accepted(within, free, "database.example.test")
		accepted(within, intermediate, "database.example.test")
	})

	// R-O12, rule 17(d): what else the Rust client (webpki) refuses of a
	// chain, Go's check takes or not, is refused: of the server's
	// certificate and each one above it but the authority given (and of
	// the server's own where it is that authority), the ways it is
	// signed, the keys that sign them and the server's own, an
	// authority's certificate as the server's, the extensions marked
	// critical, the uses it is for, and the version; how many stand
	// between the server's and the authority; and the names a
	// certificate that is its own authority may vouch for.
	run("WhatTheRustClientRefusesOfAChainIsRefused", func(e *env) {
		serverAuth, msSGC, nsSGC := x509.ExtKeyUsageServerAuth, x509.ExtKeyUsageMicrosoftServerGatedCrypto, x509.ExtKeyUsageNetscapeServerGatedCrypto
		rsaKey := func(bits int) crypto.Signer {
			key, err := rsa.GenerateKey(rand.Reader, bits)
			e.must(err)
			return key
		}
		p384, err := ecdsa.GenerateKey(elliptic.P384(), rand.Reader)
		e.must(err)
		p521, err := ecdsa.GenerateKey(elliptic.P521(), rand.Reader)
		e.must(err)
		_, ed25519Key, err := ed25519.GenerateKey(rand.Reader)
		e.must(err)
		// An RSA key of more than 8192 bits, of eight primes: two would
		// take long to find.
		large := &rsa.PrivateKey{PublicKey: rsa.PublicKey{N: big.NewInt(1), E: 65537}}
		for large.D == nil {
			large.N, large.Primes = big.NewInt(1), nil
			totient := big.NewInt(1)
			for range 8 {
				prime, err := rand.Prime(rand.Reader, 1026)
				e.must(err)
				large.N.Mul(large.N, prime)
				totient.Mul(totient, new(big.Int).Sub(prime, big.NewInt(1)))
				large.Primes = append(large.Primes, prime)
			}
			large.D = new(big.Int).ModInverse(big.NewInt(int64(large.E)), totient)
		}
		large.Precompute()
		signedWith := func(algorithm x509.SignatureAlgorithm) func(*x509.Certificate) {
			return func(template *x509.Certificate) { template.SignatureAlgorithm = algorithm }
		}
		pathLenZero := func(template *x509.Certificate) { template.MaxPathLenZero = true }
		markedAuthority := func(template *x509.Certificate) { template.IsCA = true }
		noBasicConstraints := func(template *x509.Certificate) { template.BasicConstraintsValid, template.IsCA = false, false }
		policies, err := asn1.Marshal([]struct{ Policy asn1.ObjectIdentifier }{{asn1.ObjectIdentifier{2, 5, 29, 32, 0}}})
		e.must(err)
		criticalPolicies := func(template *x509.Certificate) {
			template.ExtraExtensions = []pkix.Extension{{Id: asn1.ObjectIdentifier{2, 5, 29, 32}, Critical: true, Value: policies}}
		}
		constrained := func(template *x509.Certificate) {
			template.PermittedDNSDomains = []string{".example.test"}
			template.PermittedDNSDomainsCritical = true
		}

		root := IssueCertificate(e, nil, true)
		rsaRoot := IssueCertificateKeyed(e, nil, true, rsaKey(2048), nil)
		leafOf := func(issuer *Issued, change func(*x509.Certificate), usages ...x509.ExtKeyUsage) *Issued {
			return IssueCertificateWith(e, issuer, false, change, append(usages, serverAuth)...)
		}
		alone := func(change func(*x509.Certificate), usages ...x509.ExtKeyUsage) *Issued {
			if len(usages) == 0 {
				usages = []x509.ExtKeyUsage{serverAuth}
			}
			return IssueCertificateWith(e, nil, false, change, usages...)
		}
		type row struct {
			name string
			// served is the chain the server sends, its own certificate
			// first, and authority the tls_ca file.
			served    []*Issued
			authority *Issued
			// refused is what the refusal says, empty where the chain
			// is taken.
			refused string
			// byGo is where the database's server will not serve the
			// certificate (webpki refuses it there too).
			byGo bool
		}
		var rows []row
		add := func(name, refused string, authority *Issued, served ...*Issued) {
			rows = append(rows, row{name: name, served: served, authority: authority, refused: refused})
		}
		addByGo := func(name, refused string, authority *Issued, served ...*Issued) {
			rows = append(rows, row{name: name, served: served, authority: authority, refused: refused, byGo: true})
		}
		unsupported := "signed in a way that is not taken"
		weak := "has a key that is not taken"

		add("taken", "", root, leafOf(root, nil))

		// Its own authority, a certificate is not held here to the names
		// it may vouch for, as webpki holds it: so it is refused.
		selfConstrained := alone(constrained)
		add("ItsOwnAuthorityLimitingItsNames", "nameConstraints", selfConstrained, selfConstrained)

		// Server Gated Cryptography is not serverAuth (Go refuses it too).
		add("LeafForMicrosoftSGC", "usage", root, IssueCertificate(e, root, false, msSGC))
		add("LeafForNetscapeSGC", "usage", root, IssueCertificate(e, root, false, nsSGC))
		sgcIntermediate := IssueCertificate(e, root, true, msSGC)
		add("IntermediateForSGC", "usage", root, leafOf(sgcIntermediate, nil), sgcIntermediate)
		selfSGC := alone(nil, nsSGC)
		add("ItsOwnAuthorityForSGC", "usage", selfSGC, selfSGC)

		// The ways of signing, and the keys that sign.
		add("RSAPKCS1SHA256", "", rsaRoot, leafOf(rsaRoot, nil))
		add("RSAPKCS1SHA384", "", rsaRoot, leafOf(rsaRoot, signedWith(x509.SHA384WithRSA)))
		add("RSAPKCS1SHA512", "", rsaRoot, leafOf(rsaRoot, signedWith(x509.SHA512WithRSA)))
		add("RSAPKCS1SHA256WithoutParameters", "", rsaRoot, Resigned(e, leafOf(rsaRoot, nil), rsaRoot, "300b06092a864886f70d01010b", crypto.SHA256, false))
		add("RSAPKCS1SHA384WithoutParameters", "", rsaRoot, Resigned(e, leafOf(rsaRoot, nil), rsaRoot, "300b06092a864886f70d01010c", crypto.SHA384, false))
		add("RSAPKCS1SHA512WithoutParameters", "", rsaRoot, Resigned(e, leafOf(rsaRoot, nil), rsaRoot, "300b06092a864886f70d01010d", crypto.SHA512, false))
		add("RSAPSSSHA256", "", rsaRoot, leafOf(rsaRoot, signedWith(x509.SHA256WithRSAPSS)))
		add("RSAPSSSHA384", "", rsaRoot, leafOf(rsaRoot, signedWith(x509.SHA384WithRSAPSS)))
		add("RSAPSSSHA512", "", rsaRoot, leafOf(rsaRoot, signedWith(x509.SHA512WithRSAPSS)))
		add("ECDSAP256SHA384", "", root, leafOf(root, signedWith(x509.ECDSAWithSHA384)))
		p384Root := IssueCertificateKeyed(e, nil, true, p384, nil)
		add("ECDSAP384SHA256", "", p384Root, leafOf(p384Root, signedWith(x509.ECDSAWithSHA256)))
		ed25519Root := IssueCertificateKeyed(e, nil, true, ed25519Key, nil)
		add("Ed25519", "", ed25519Root, leafOf(ed25519Root, nil))
		add("ECDSASHA512", unsupported, root, leafOf(root, signedWith(x509.ECDSAWithSHA512)))
		add("ECDSASHA256WithParameters", unsupported, root, Resigned(e, leafOf(root, nil), root, "300c06082a8648ce3d0403020500", crypto.SHA256, false))
		add("RSAPSSSHA256WithoutHashParameters", unsupported, rsaRoot, Resigned(e, leafOf(rsaRoot, nil), rsaRoot,
			"303d06092a864886f70d01010a3030a00d300b0609608648016503040201a11a301806092a864886f70d010108300b0609608648016503040201a203020120",
			&rsa.PSSOptions{SaltLength: rsa.PSSSaltLengthEqualsHash, Hash: crypto.SHA256}, false))
		// SHA-1 and SHA-224 (Go refuses them too).
		add("RSAPKCS1SHA1", ".", rsaRoot, leafOf(rsaRoot, signedWith(x509.SHA1WithRSA)))
		add("RSAPKCS1SHA224", ".", rsaRoot, Resigned(e, leafOf(rsaRoot, nil), rsaRoot, "300d06092a864886f70d01010e0500", crypto.SHA224, false))
		for _, bits := range []int{1024, 1536} {
			small := IssueCertificateKeyed(e, nil, true, rsaKey(bits), nil)
			add(fmt.Sprintf("AuthorityOfRSA%d", bits), weak, small, leafOf(small, nil))
			smallIntermediate := IssueCertificateKeyed(e, root, true, rsaKey(bits), nil)
			add(fmt.Sprintf("IntermediateOfRSA%d", bits), weak, root, leafOf(smallIntermediate, nil), smallIntermediate)
		}
		// (Go refuses one of more than 8192 bits in what the server
		// sends, but not the authority given.)
		largeRoot := IssueCertificateKeyed(e, nil, true, large, nil)
		add("AuthorityOfRSAOver8192", weak, largeRoot, leafOf(largeRoot, nil))
		p521Root := IssueCertificateKeyed(e, nil, true, p521, signedWith(x509.ECDSAWithSHA256))
		add("AuthorityOfP521", weak, p521Root, leafOf(p521Root, signedWith(x509.ECDSAWithSHA256)))
		p521Intermediate := IssueCertificateKeyed(e, root, true, p521, nil)
		add("IntermediateOfP521", weak, root, leafOf(p521Intermediate, signedWith(x509.ECDSAWithSHA384)), p521Intermediate)
		// The server's own key is asked too.
		p521Leaf, err := ecdsa.GenerateKey(elliptic.P521(), rand.Reader)
		e.must(err)
		addByGo("LeafOfP521", weak, root, IssueCertificateKeyed(e, root, false, p521Leaf, nil, serverAuth))
		// An RSA key's exponent, as ring reads it: odd, 3 to 2^33-1.
		for _, exponent := range []struct {
			name     string
			exponent int
			refused  string
		}{{"3", 3, ""}, {"2^33-1", 1<<33 - 1, ""}, {"1", 1, weak}, {"Even", 2 * 65537, weak}, {"2^33+1", 1<<33 + 1, weak}} {
			exponentRoot := IssueCertificateKeyed(e, nil, true, RSAKeyOfExponent(e, exponent.exponent), nil)
			add("AuthorityOfRSAExponent"+exponent.name, exponent.refused, exponentRoot, leafOf(exponentRoot, nil))
		}
		// A point of P-256 written compressed or hybrid, as ring will not
		// take it (Go does not read it; nor does the database's server
		// serve it).
		for _, hybrid := range []bool{false, true} {
			how := map[bool]string{false: "Compressed", true: "Hybrid"}[hybrid]
			addByGo("LeafOf"+how+"Point", "elliptic curve point", root, pointWritten(e, leafOf(root, nil), root, hybrid))
			pointed := IssueCertificate(e, root, true)
			addByGo("IntermediateOf"+how+"Point", "elliptic curve point", root, leafOf(pointed, nil), pointWritten(e, pointed, root, hybrid))
		}

		// An RSA key's exponent written with a needless leading zero, as
		// ring will not read it (Go does not read it either; nor does the
		// database's server serve it).
		padded := IssueCertificateKeyed(e, root, true, rsaKey(2048), nil)
		addByGo("IntermediateOfRSAExponentWrittenLong", "RSA public exponent", root, leafOf(padded, nil), exponentPadded(e, padded, root))

		// An authority's certificate is not a server's, issued or its
		// own authority.
		add("LeafMarkedAuthority", "CA:TRUE", root, leafOf(root, markedAuthority))
		selfAuthority := alone(markedAuthority)
		add("ItsOwnAuthorityMarkedAuthority", "CA:TRUE", selfAuthority, selfAuthority)
		// An intermediate not marked an authority, or one more than one
		// above it may have below it (Go refuses them too).
		unmarked := IssueCertificateWith(e, root, true, noBasicConstraints)
		add("IntermediateNotMarkedAuthority", ".", root, leafOf(unmarked, nil), unmarked)
		lengthZero := IssueCertificateWith(e, root, true, pathLenZero)
		second := IssueCertificate(e, lengthZero, true)
		add("IntermediatesPastThePathLength", ".", root, leafOf(second, nil), second, lengthZero)
		// Version 1 (Go refuses them too: such a certificate carries no
		// names, nor marks an authority).
		ecdsaSHA256 := "300a06082a8648ce3d040302"
		intermediate := IssueCertificate(e, root, true)
		add("IntermediateOfVersion1", ".", root, leafOf(intermediate, nil), Resigned(e, intermediate, root, ecdsaSHA256, crypto.SHA256, true))
		// The authority given is not asked its version, nor how it
		// signed itself.
		add("AuthorityOfVersion1", "", Resigned(e, root, root, ecdsaSHA256, crypto.SHA256, true), leafOf(root, nil))
		add("AuthoritySignedWithSHA1", "", Resigned(e, root, root, "300906072a8648ce3d0401", crypto.SHA1, false), leafOf(root, nil))
		// At most six authorities between the server's certificate and
		// the one given (Go takes any number).
		for _, count := range []int{6, 7} {
			chain := []*Issued{root}
			for range count {
				chain = append([]*Issued{IssueCertificate(e, chain[0], true)}, chain...)
			}
			chain = append([]*Issued{leafOf(chain[0], nil)}, chain[:count]...)
			add(fmt.Sprintf("%dIntermediates", count), map[int]string{6: "", 7: "through more than 6 others"}[count], root, chain...)
		}
		addByGo("LeafOfVersion1", ".", root, Resigned(e, leafOf(root, nil), root, ecdsaSHA256, crypto.SHA256, true))
		selfV3 := alone(nil)
		selfV1 := Resigned(e, selfV3, selfV3, ecdsaSHA256, crypto.SHA256, true)
		addByGo("ItsOwnAuthorityOfVersion1", ".", selfV1, selfV1)

		// An extension marked critical that is not read: not of the
		// authority given, but of each certificate below it.
		critical := "marked critical"
		addByGo("LeafWithCriticalPolicies", critical, root, leafOf(root, criticalPolicies))
		criticalIntermediate := IssueCertificateWith(e, root, true, criticalPolicies)
		add("IntermediateWithCriticalPolicies", critical, root, leafOf(criticalIntermediate, nil), criticalIntermediate)
		selfCritical := alone(criticalPolicies)
		addByGo("ItsOwnAuthorityWithCriticalPolicies", critical, selfCritical, selfCritical)
		criticalRoot := IssueCertificateWith(e, nil, true, criticalPolicies)
		add("AuthorityWithCriticalPolicies", "", criticalRoot, leafOf(criticalRoot, nil))

		for _, row := range rows {
			e.Run(row.name, func(t *testing.T) {
				e := &env{T: t, h: e.h}
				var to *Server
				if row.byGo {
					to = servedByGo(e, row.served...)
				} else {
					to = servedChain(e, row.served...)
				}
				target := TLSURL(to, "127.0.0.1", "tls_ca="+Escaped(row.authority.File)+"&tls_name=localhost")
				if row.refused == "" {
					e.must(e.connect(target).Ping(ctx))
					return
				}
				refused := e.refused(database.CodeConnection, target)
				e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at 127.0.0.1:%d failed: .*%s", to.Port, row.refused))
			})
		}
		// An authority given whose key is a point not written in full is
		// not read (by Go, as ring would not take it).
		to := servedChain(e, leafOf(root, nil))
		for _, hybrid := range []bool{false, true} {
			pointed := pointWritten(e, root, root, hybrid)
			refused := e.refused(database.CodeConnection, TLSURL(to, "127.0.0.1", "tls_ca="+Escaped(pointed.File)+"&tls_name=localhost"))
			e.matches(refused.Message, "TLS cannot be set up: .*elliptic curve point")
		}
	})

	// R-O12: a client told to use TLS never talks in the clear instead.
	run("AClientAskedForTLSDoesNotTalkToAServerThatServesNone", func(e *env) {
		refused := e.refused(database.CodeConnection, TLSURL(shared, "127.0.0.1", ca))
		e.matches(refused.Message, fmt.Sprintf("the TLS handshake with the database at 127.0.0.1:%d failed: .*does not serve TLS", shared.Port))
		// The same client without the setting is served: it was the TLS.
		e.must(e.connect(shared.Config("")).Ping(ctx))
	})

	// R-O12: the server speaks TLS 1.3 and nothing older.
	run("APeerLimitedToTLS12IsRefused", func(e *env) {
		pem, err := os.ReadFile(Fixture("ca.pem"))
		e.must(err)
		authorities := x509.NewCertPool()
		authorities.AppendCertsFromPEM(pem)
		handshake := func(newest uint16) (uint16, error) {
			dialer := &net.Dialer{Timeout: 10 * time.Second}
			secured, err := tls.DialWithDialer(dialer, "tcp", "127.0.0.1:"+strconv.Itoa(required.Port), &tls.Config{
				RootCAs:    authorities,
				ServerName: "localhost",
				MaxVersion: newest,
			})
			if err != nil {
				return 0, err
			}
			defer secured.Close()
			return secured.ConnectionState().Version, nil
		}
		if _, err := handshake(tls.VersionTLS12); err == nil {
			e.Fatal("a peer limited to TLS 1.2 was served")
		}
		// The same peer without the limit is served: it was the version.
		version, err := handshake(tls.VersionTLS13)
		e.must(err)
		e.same(version, uint16(tls.VersionTLS13))
	})
}

// servedChain is a server that serves certificates, the first its own
// with its key, the others after it.
func servedChain(e *env, certificates ...*Issued) *Server {
	e.Helper()
	var chain []byte
	for _, certificate := range certificates {
		text, err := os.ReadFile(certificate.File)
		e.must(err)
		chain = append(chain, text...)
	}
	path := filepath.Join(e.TempDir(), "chain.pem")
	e.must(os.WriteFile(path, chain, 0o600))
	s := NewServerServing(e, path, certificates[0].KeyFile)
	s.Client(e, "test").Close()
	return s
}

// servedByGo is a TLS server of Go's own, that serves certificates as
// servedChain's does, for a certificate the database's server will not
// serve: it shakes hands, then hangs up.
func servedByGo(e *env, certificates ...*Issued) *Server {
	e.Helper()
	served := tls.Certificate{PrivateKey: certificates[0].key}
	for _, certificate := range certificates {
		served.Certificate = append(served.Certificate, certificate.Certificate.Raw)
	}
	listener, err := tls.Listen("tcp", "127.0.0.1:0", &tls.Config{Certificates: []tls.Certificate{served}})
	e.must(err)
	e.Cleanup(func() { listener.Close() })
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			conn.(*tls.Conn).Handshake()
			conn.Close()
		}
	}()
	return &Server{Port: listener.Addr().(*net.TCPAddr).Port}
}

// selfIssuedCertificate writes a certificate for localhost that is its
// own issuer and says it is no authority, and its key, and returns the
// two files.
func selfIssuedCertificate(t testing.TB) (string, string) {
	t.Helper()
	issued := IssueCertificate(t, nil, false, x509.ExtKeyUsageServerAuth)
	return issued.File, issued.KeyFile
}

// Issued is a certificate IssueCertificate wrote, in File, with its key
// in KeyFile.
type Issued struct {
	Certificate   *x509.Certificate
	key           crypto.Signer
	File, KeyFile string
}

// IssueCertificate writes a certificate for localhost issued by issuer,
// or by itself where issuer is nil, and its key. An authority may issue
// others; usages are the uses it says it is for, none for any.
func IssueCertificate(t testing.TB, issuer *Issued, authority bool, usages ...x509.ExtKeyUsage) *Issued {
	t.Helper()
	return IssueCertificateWith(t, issuer, authority, nil, usages...)
}

// IssueCertificateWith is IssueCertificate with change, where not nil,
// made to the certificate before it is signed.
func IssueCertificateWith(t testing.TB, issuer *Issued, authority bool, change func(*x509.Certificate), usages ...x509.ExtKeyUsage) *Issued {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	return IssueCertificateKeyed(t, issuer, authority, key, change, usages...)
}

// IssueCertificateKeyed is IssueCertificateWith for a certificate of key.
//
// Where the key that signs is one of RSAKeyOfExponent's and cannot sign
// the certificate, it is made again with another serial number.
func IssueCertificateKeyed(t testing.TB, issuer *Issued, authority bool, key crypto.Signer, change func(*x509.Certificate), usages ...x509.ExtKeyUsage) *Issued {
	t.Helper()
	for {
		if issued := issueCertificateOnce(t, issuer, authority, key, change, usages...); issued != nil {
			return issued
		}
	}
}

// issueCertificateOnce is IssueCertificateKeyed's one try: nil where the
// key that signs cannot sign what it is given.
func issueCertificateOnce(t testing.TB, issuer *Issued, authority bool, key crypto.Signer, change func(*x509.Certificate), usages ...x509.ExtKeyUsage) *Issued {
	t.Helper()
	serial, err := rand.Int(rand.Reader, big.NewInt(1<<62))
	if err != nil {
		t.Fatal(err)
	}
	template := &x509.Certificate{
		SerialNumber:          serial,
		Subject:               pkix.Name{CommonName: "self-issued"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		KeyUsage:              x509.KeyUsageDigitalSignature,
		ExtKeyUsage:           usages,
		BasicConstraintsValid: true,
		DNSNames:              []string{"localhost"},
	}
	if authority {
		template.Subject.CommonName = fmt.Sprintf("authority %d", serial)
		template.IsCA = true
		template.KeyUsage |= x509.KeyUsageCertSign
	} else if issuer != nil {
		template.Subject.CommonName = "localhost"
	}
	if change != nil {
		change(template)
	}
	parent, signer := template, key
	if issuer != nil {
		parent, signer = issuer.Certificate, issuer.key
	}
	der, err := x509.CreateCertificate(rand.Reader, template, parent, key.Public(), signer)
	if errors.Is(err, errNoRoot) {
		return nil
	}
	if err != nil {
		t.Fatal(err)
	}
	return written(t, der, key)
}

// errNoRoot is what a key of RSAKeyOfExponent's says of what it cannot
// sign.
var errNoRoot = errors.New("there is no root of this to sign with")

// RSAKeyOfExponent is a key of RSA of 2048 bits whose public exponent is
// exponent, which may be one no RSA key has (1, or twice an odd number):
// it signs with PKCS#1 and SHA-256, by taking the exponent's root of
// what it signs, and fails with errNoRoot where there is none (for an
// even exponent, on three in four of what it is given).
func RSAKeyOfExponent(t testing.TB, exponent int) crypto.Signer {
	t.Helper()
	odd := exponent
	if odd%2 == 0 {
		odd /= 2
	}
	if exponent <= 0 || odd%2 == 0 {
		t.Fatalf("an exponent of %d is not one or twice an odd number", exponent)
	}
	one := big.NewInt(1)
	prime := func() *big.Int {
		for {
			p, err := rand.Prime(rand.Reader, 1024)
			if err != nil {
				t.Fatal(err)
			}
			// 3 modulo 4, for its square roots, and the odd part of the
			// exponent prime to p-1, for its roots of that.
			if p.Bit(1) == 1 && new(big.Int).GCD(nil, nil, big.NewInt(int64(odd)), new(big.Int).Sub(p, one)).Cmp(one) == 0 {
				return p
			}
		}
	}
	key := &exponentKey{exponent: exponent, odd: odd, p: prime(), q: prime()}
	key.public = rsa.PublicKey{N: new(big.Int).Mul(key.p, key.q), E: exponent}
	return key
}

type exponentKey struct {
	public        rsa.PublicKey
	exponent, odd int
	p, q          *big.Int
}

func (key *exponentKey) Public() crypto.PublicKey { return &key.public }

func (key *exponentKey) Sign(_ io.Reader, digest []byte, opts crypto.SignerOpts) ([]byte, error) {
	if opts.HashFunc() != crypto.SHA256 {
		return nil, fmt.Errorf("%v is not SHA-256", opts.HashFunc())
	}
	// EMSA-PKCS1-v1_5 of SHA-256 (RFC 8017, 9.2), as long as the modulus.
	size := (key.public.N.BitLen() + 7) / 8
	prefix, _ := hex.DecodeString("3031300d060960864801650304020105000420")
	encoded := append(append(append([]byte{0, 1}, bytes.Repeat([]byte{0xff}, size-3-len(prefix)-len(digest))...), 0), append(prefix, digest...)...)
	message := new(big.Int).SetBytes(encoded)
	one := big.NewInt(1)
	// The root modulo each prime, then the one modulo both.
	root := func(p *big.Int) *big.Int {
		x := new(big.Int).Exp(message, new(big.Int).ModInverse(big.NewInt(int64(key.odd)), new(big.Int).Sub(p, one)), p)
		if key.exponent != key.odd {
			y := new(big.Int).Exp(x, new(big.Int).Rsh(new(big.Int).Add(p, one), 2), p)
			if new(big.Int).Exp(y, big.NewInt(2), p).Cmp(x) != 0 {
				return nil
			}
			x = y
		}
		return x
	}
	byP, byQ := root(key.p), root(key.q)
	if byP == nil || byQ == nil {
		return nil, errNoRoot
	}
	h := new(big.Int).Sub(byQ, byP)
	h.Mul(h, new(big.Int).ModInverse(key.p, key.q)).Mod(h, key.q)
	signature := h.Mul(h, key.p).Add(h, byP)
	return signature.FillBytes(make([]byte, size)), nil
}

// written is the certificate der of key, written to files.
func written(t testing.TB, der []byte, key crypto.Signer) *Issued {
	t.Helper()
	certificate, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatal(err)
	}
	issued := writtenUnread(t, der, key)
	issued.Certificate = certificate
	return issued
}

// writtenUnread is written for a certificate Go does not read: its
// Certificate has only its Raw. A key of RSAKeyOfExponent's, which no
// file can hold, is written to none (KeyFile is empty).
func writtenUnread(t testing.TB, der []byte, key crypto.Signer) *Issued {
	t.Helper()
	dir := t.TempDir()
	issued := &Issued{Certificate: &x509.Certificate{Raw: der}, key: key, File: filepath.Join(dir, "certificate.pem")}
	if err := os.WriteFile(issued.File, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, unwritable := key.(*exponentKey); unwritable {
		return issued
	}
	private, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	issued.KeyFile = filepath.Join(dir, "certificate.key")
	if err := os.WriteFile(issued.KeyFile, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: private}), 0o600); err != nil {
		t.Fatal(err)
	}
	return issued
}

// Resigned is issued signed again by signer as opts says, with
// algorithm (in hex) for its signatureAlgorithm, and where version1 is
// set made a certificate of version 1, which has no extensions: what Go
// will not write.
func Resigned(t testing.TB, issued, signer *Issued, algorithm string, opts crypto.SignerOpts, version1 bool) *Issued {
	t.Helper()
	return written(t, rewritten(t, issued, signer, algorithm, opts, func(parts [][]byte) [][]byte {
		if version1 {
			return parts[1:7]
		}
		return parts
	}), issued.key)
}

// pointWritten is issued, a certificate of a P-256 key, with that key's
// point written compressed, or where hybrid is set hybrid, in place of
// whole, signed again by signer (of P-256): what Go will not read.
func pointWritten(t testing.TB, issued, signer *Issued, hybrid bool) *Issued {
	t.Helper()
	key := issued.Certificate.PublicKey.(*ecdsa.PublicKey)
	point := elliptic.MarshalCompressed(key.Curve, key.X, key.Y)
	if hybrid {
		whole, err := key.ECDH()
		if err != nil {
			t.Fatal(err)
		}
		point = whole.Bytes()
		point[0] = 6 + byte(key.Y.Bit(0))
	}
	return writtenUnread(t, rewritten(t, issued, signer, "300a06082a8648ce3d040302", crypto.SHA256, func(parts [][]byte) [][]byte {
		var spki struct {
			Algorithm pkix.AlgorithmIdentifier
			Key       asn1.BitString
		}
		if _, err := asn1.Unmarshal(parts[6], &spki); err != nil {
			t.Fatal(err)
		}
		spki.Key = asn1.BitString{Bytes: point, BitLength: 8 * len(point)}
		der, err := asn1.Marshal(spki)
		if err != nil {
			t.Fatal(err)
		}
		parts[6] = der
		return parts
	}), issued.key)
}

// exponentPadded is issued, a certificate of an RSA key of exponent
// 65537, with that exponent written with a needless leading zero (02 04
// 00 01 00 01), signed again by signer (of P-256): the same key written
// as no DER INTEGER is, which Go does not read, as ring does not take it.
func exponentPadded(t testing.TB, issued, signer *Issued) *Issued {
	t.Helper()
	key := issued.Certificate.PublicKey.(*rsa.PublicKey)
	if key.E != 65537 {
		t.Fatalf("an exponent of %d is not 65537", key.E)
	}
	return writtenUnread(t, rewritten(t, issued, signer, "300a06082a8648ce3d040302", crypto.SHA256, func(parts [][]byte) [][]byte {
		var spki struct {
			Algorithm asn1.RawValue
			Key       asn1.BitString
		}
		if _, err := asn1.Unmarshal(parts[6], &spki); err != nil {
			t.Fatal(err)
		}
		modulus, err := asn1.Marshal(key.N)
		if err != nil {
			t.Fatal(err)
		}
		integers := append(modulus, 0x02, 0x04, 0x00, 0x01, 0x00, 0x01)
		written, err := asn1.Marshal(asn1.RawValue{Tag: asn1.TagSequence, IsCompound: true, Bytes: integers})
		if err != nil {
			t.Fatal(err)
		}
		spki.Key = asn1.BitString{Bytes: written, BitLength: 8 * len(written)}
		der, err := asn1.Marshal(spki)
		if err != nil {
			t.Fatal(err)
		}
		parts[6] = der
		return parts
	}), issued.key)
}

// rewritten is the certificate issued, its parts (version,
// serialNumber, signature, issuer, validity, subject,
// subjectPublicKeyInfo, extensions) as change makes them, and signed by
// signer as opts says, with algorithm (in hex) for its
// signatureAlgorithm.
func rewritten(t testing.TB, issued, signer *Issued, algorithm string, opts crypto.SignerOpts, change func(parts [][]byte) [][]byte) []byte {
	t.Helper()
	identifier, err := hex.DecodeString(algorithm)
	if err != nil {
		t.Fatal(err)
	}
	sequence := func(parts ...[]byte) []byte {
		der, err := asn1.Marshal(asn1.RawValue{Tag: asn1.TagSequence, IsCompound: true, Bytes: bytes.Join(parts, nil)})
		if err != nil {
			t.Fatal(err)
		}
		return der
	}
	var tbs asn1.RawValue
	if _, err := asn1.Unmarshal(issued.Certificate.RawTBSCertificate, &tbs); err != nil {
		t.Fatal(err)
	}
	var parts [][]byte
	for rest := tbs.Bytes; len(rest) > 0; {
		var part asn1.RawValue
		if rest, err = asn1.Unmarshal(rest, &part); err != nil {
			t.Fatal(err)
		}
		parts = append(parts, part.FullBytes)
	}
	parts[2] = identifier
	certificate := sequence(change(parts)...)
	digest := certificate
	if hash := opts.HashFunc(); hash != 0 {
		writer := hash.New()
		writer.Write(certificate)
		digest = writer.Sum(nil)
	}
	signature, err := signer.key.Sign(rand.Reader, digest, opts)
	if err != nil {
		t.Fatal(err)
	}
	bits, err := asn1.Marshal(asn1.BitString{Bytes: signature, BitLength: 8 * len(signature)})
	if err != nil {
		t.Fatal(err)
	}
	return sequence(certificate, identifier, bits)
}

// NoUses makes a certificate say what it may be used for, and name
// nothing: an extendedKeyUsage extension with an empty list.
func NoUses(template *x509.Certificate) {
	template.ExtraExtensions = append(template.ExtraExtensions, pkix.Extension{Id: asn1.ObjectIdentifier{2, 5, 29, 37}, Value: []byte{0x30, 0x00}})
}

// NamedFor makes a certificate for names, and for no other.
func NamedFor(names ...string) func(*x509.Certificate) {
	return func(template *x509.Certificate) { template.DNSNames = names }
}
