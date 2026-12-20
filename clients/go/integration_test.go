package database_test

import (
	"context"
	"crypto"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"testing"
	"time"

	database "github.com/hoiekim/database/clients/go"
	"github.com/hoiekim/database/clients/go/databasetest"
)

// This client against a real server: the tests of databasetest, and
// those that look inside the client at what it sent and read.

var ctx = context.Background()

// server is a server of the test's own. With DATABASE_TEST_EMBEDDED set
// there is none: the tests of databasetest then run against the database
// held in the test's process, in the module of bindings/go.
func server(t *testing.T, tls string) *databasetest.Server {
	if os.Getenv("DATABASE_TEST_EMBEDDED") != "" {
		t.Skip("with DATABASE_TEST_EMBEDDED there is no server: the tests run against the database held in the process with `go test ./...` in bindings/go")
	}
	return databasetest.NewServer(t, tls)
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func code(t *testing.T, want database.ErrorCode, err error) {
	t.Helper()
	var e *database.DbError
	if !errors.As(err, &e) || e.Code != want {
		t.Fatalf("expected an error with the code %v, got %v", want, err)
	}
}

func TestIntegration(t *testing.T) {
	databasetest.Run(t, server(t, ""))
}

// The summary index the suite makes on a server is the one of the golden
// vector, which the Rust client builds to the same bytes.
func TestTheSuitesSummaryIndexIsTheGoldenVectors(t *testing.T) {
	database.CreateIndexIsVector(t, "ddl.create_index.summary", "orders", databasetest.OrdersByTag(), true)
}

// frames sends a query on a connection of its own and reads its answer
// frame by frame.
func frames(t *testing.T, config database.Config, q database.Query) []database.Frame {
	t.Helper()
	conn, err := database.OpenRawConn(ctx, config)
	must(t, err)
	defer conn.Close()
	must(t, conn.SendQuery(ctx, q))
	var read []database.Frame
	for len(read) == 0 || read[len(read)-1].More {
		frame, err := conn.Receive(ctx)
		must(t, err)
		read = append(read, frame)
	}
	conn.Settle()
	return read
}

func TestAResultLargerThanAFrameIsSentInSeveralFrames(t *testing.T) {
	s := server(t, "")
	db := s.Client(t, "big")
	must(t, db.CreateTable(ctx, database.NewTable("big").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText)).PrimaryKey("id")))
	body := strings.Repeat("0123456789abcdef", 8192) // 128 KiB
	for start := 0; start < 48; start += 8 {
		insert := database.InsertInto("big").Columns("id", "body")
		for n := start; n < start+8; n++ {
			insert = insert.Values(n, fmt.Sprintf("%d:%s", n, body))
		}
		_, err := db.Insert(ctx, insert)
		must(t, err)
	}
	rows, err := db.Query(ctx, database.QueryTable("big").Planned())
	must(t, err)
	if rows.Len() != 48 {
		t.Fatalf("%d rows came back", rows.Len())
	}

	// On the wire it was several frames, all but the last marked so.
	read := frames(t, s.Config("big"), database.QueryTable("big").Planned())
	if len(read) < 2 {
		t.Fatalf("the answer came in %d frame", len(read))
	}
	total := 0
	for _, frame := range read {
		if !frame.IsRows || frame.Affected != 48 {
			t.Fatalf("a frame of the answer is %#v", frame)
		}
		total += frame.Rows
	}
	if total != 48 {
		t.Fatalf("the frames carry %d rows", total)
	}
}

func TestAConnectionLeftMidAnswerIsNotUsedAgain(t *testing.T) {
	s := server(t, "")
	s.Client(t, "left").Close()
	conn, err := database.OpenRawConn(ctx, s.Config("left"))
	must(t, err)
	defer conn.Close()
	must(t, conn.SendPing(ctx))
	code(t, database.CodeConnection, conn.CallPing(ctx))
}

func TestAPooledConnectionFromBeforeARestartIsReplaced(t *testing.T) {
	s := server(t, "")
	db := s.Client(t, "kept")
	must(t, db.CreateTable(ctx, database.NewTable("t").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id")))
	_, err := db.Insert(ctx, database.InsertInto("t").Set("id", 1))
	must(t, err)
	ids := func() []any {
		t.Helper()
		rows, err := db.Query(ctx, database.QueryTable("t").Planned())
		must(t, err)
		return rows.ColumnAt(0)
	}
	s.Restart(t)
	// The pooled connection is dead, and a client cannot know before it
	// tries: that request fails, and the next has a new connection.
	code(t, database.CodeConnection, db.Ping(ctx))
	if got := ids(); len(got) != 1 || got[0] != int64(1) {
		t.Fatalf("read %v", got)
	}
	// A connection that has sat idle is tried with a ping first, so its
	// caller sees nothing of the restart.
	s.Restart(t)
	if database.Idle(db) != 1 {
		t.Fatalf("%d connections are idle", database.Idle(db))
	}
	database.AgeIdle(db, time.Minute)
	if got := ids(); len(got) != 1 || got[0] != int64(1) {
		t.Fatalf("read %v", got)
	}
}

// R-O12, rule 17(d): with tls=on, a certificate for any use
// (anyExtendedKeyUsage), or one whose list of uses names none, is not one
// for a server, an authority vouches only for the names it may, and is
// asked its key but not its version or signature, as the Rust client
// reads them. The system's authorities are read once in a process, so
// the client connects in a process of its own, whose SSL_CERT_FILE is
// the authority here.
func TestWithTheSystemsAuthoritiesCertificatesAreReadAsTheRustClientReadsThem(t *testing.T) {
	if url := os.Getenv("DATABASE_TEST_SYSTEM_TLS_URL"); url != "" {
		db, err := database.Connect(ctx, url)
		must(t, err)
		defer db.Close()
		must(t, db.Ping(ctx))
		return
	}
	if runtime.GOOS == "darwin" || runtime.GOOS == "ios" || runtime.GOOS == "windows" {
		t.Skip("Go reads SSL_CERT_FILE only where it reads the system's authorities from files")
	}
	if os.Getenv("DATABASE_TEST_EMBEDDED") != "" {
		t.Skip("with DATABASE_TEST_EMBEDDED there is no server")
	}
	// connect is whether a client of the system's authorities, which
	// are authority alone, takes a server whose certificate is leaf, and
	// what it said.
	connect := func(authority, leaf *databasetest.Issued) (*databasetest.Server, string, error) {
		t.Helper()
		s := databasetest.NewServerServing(t, leaf.File, leaf.KeyFile)
		s.Client(t, "test").Close()
		child := exec.Command(os.Args[0], "-test.run=^"+t.Name()+"$", "-test.count=1", "-test.v")
		child.Env = append(os.Environ(),
			"SSL_CERT_FILE="+authority.File,
			"SSL_CERT_DIR="+t.TempDir(),
			"DATABASE_TEST_SYSTEM_TLS_URL="+databasetest.TLSURL(s, "localhost", "tls=on"))
		output, err := child.CombinedOutput()
		return s, string(output), err
	}
	authority := databasetest.IssueCertificate(t, nil, true)
	if _, output, err := connect(authority, databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageServerAuth)); err != nil {
		t.Fatalf("the system's authority was not taken: %v\n%s", err, output)
	}
	// A certificate for any use, or one whose list of uses names none.
	for _, leaf := range []*databasetest.Issued{
		databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageAny),
		databasetest.IssueCertificateWith(t, authority, false, databasetest.NoUses),
	} {
		s, output, err := connect(authority, leaf)
		refused := fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .*serverAuth", s.Port)
		if err == nil || !regexp.MustCompile(refused).MatchString(output) {
			t.Fatalf("a certificate not for a server was taken: %v\n%s", err, output)
		}
	}
	// An authority that may vouch only for names under example.test
	// does not vouch for localhost.
	limitNames := func(template *x509.Certificate) {
		template.PermittedDNSDomains = []string{".example.test"}
		template.PermittedDNSDomainsCritical = true
	}
	constrained := databasetest.IssueCertificateWith(t, nil, true, limitNames)
	s, output, err := connect(constrained, databasetest.IssueCertificate(t, constrained, false))
	refused := fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .", s.Port)
	if err == nil || !regexp.MustCompile(refused).MatchString(output) {
		t.Fatalf("a name the authority may not vouch for was taken: %v\n%s", err, output)
	}
	// The authority is not asked its version, nor how it signed itself.
	ecdsaSHA256, ecdsaSHA1 := "300a06082a8648ce3d040302", "300906072a8648ce3d0401"
	for _, unasked := range []*databasetest.Issued{
		databasetest.Resigned(t, authority, authority, ecdsaSHA256, crypto.SHA256, true),
		databasetest.Resigned(t, authority, authority, ecdsaSHA1, crypto.SHA1, false),
	} {
		if _, output, err := connect(unasked, databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageServerAuth)); err != nil {
			t.Fatalf("the system's authority was asked what the Rust client does not ask: %v\n%s", err, output)
		}
	}
	// Among the system's authorities, the server's own certificate is
	// one only where it issued itself, also beside the authority that
	// issued it (Go looks no further than a certificate the authorities
	// hold), and then not where it limits the names it may vouch for;
	// and an authority's key of 1024 bits, or of an even exponent, signs
	// nothing the Rust client takes.
	issued := databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageServerAuth)
	bundle := filepath.Join(t.TempDir(), "bundle.pem")
	own, err := os.ReadFile(issued.File)
	must(t, err)
	authorities, err := os.ReadFile(authority.File)
	must(t, err)
	must(t, os.WriteFile(bundle, append(own, authorities...), 0o600))
	selfConstrained := databasetest.IssueCertificateWith(t, nil, false, limitNames, x509.ExtKeyUsageServerAuth)
	small, err := rsa.GenerateKey(rand.Reader, 1024)
	must(t, err)
	smallAuthority := databasetest.IssueCertificateKeyed(t, nil, true, small, nil)
	evenAuthority := databasetest.IssueCertificateKeyed(t, nil, true, databasetest.RSAKeyOfExponent(t, 2*65537), nil)
	among := "among the system's authorities, and did not issue itself: remove it from them, or give its authority as tls_ca"
	for _, refusal := range []struct {
		authority, leaf *databasetest.Issued
		why             string
	}{
		{issued, issued, among},
		{&databasetest.Issued{File: bundle}, issued, among},
		{selfConstrained, selfConstrained, "nameConstraints"},
		{smallAuthority, databasetest.IssueCertificate(t, smallAuthority, false, x509.ExtKeyUsageServerAuth), "a key that is not taken"},
		{evenAuthority, databasetest.IssueCertificate(t, evenAuthority, false, x509.ExtKeyUsageServerAuth), "a key that is not taken"},
	} {
		s, output, err := connect(refusal.authority, refusal.leaf)
		refused := fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .*%s", s.Port, refusal.why)
		if err == nil || !regexp.MustCompile(refused).MatchString(output) {
			t.Fatalf("what the Rust client refuses was taken (%s): %v\n%s", refusal.why, err, output)
		}
	}
}

// R-O12: everything a connection does, it does under TLS.
func TestAClientThatVerifiesTheServerRunsItsStatementsUnderTLS(t *testing.T) {
	s := server(t, "required")
	s.Client(t, "test").Close()
	ca := "tls_ca=" + databasetest.Escaped(databasetest.Fixture("ca.pem"))
	connect := func(target any) *database.Client {
		t.Helper()
		var db *database.Client
		var err error
		if url, isURL := target.(string); isURL {
			db, err = database.Connect(ctx, url)
		} else {
			db, err = database.ConnectConfig(ctx, target.(database.Config))
		}
		must(t, err)
		t.Cleanup(func() { db.Close() })
		return db
	}
	db := connect(databasetest.TLSURL(s, "localhost", ca))
	must(t, db.CreateTable(ctx, database.NewTable("notes").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText)).PrimaryKey("id")))
	// A result of several frames, each far larger than a TLS record, and
	// requests as large.
	body := strings.Repeat("y", 500_000)
	for n := range 12 {
		_, err := db.Insert(ctx, database.InsertInto("notes").Set("id", n).Set("body", fmt.Sprintf("%d:%s", n, body)))
		must(t, err)
	}
	rows, err := db.Query(ctx, database.QueryTable("notes").Planned())
	must(t, err)
	if rows.Len() != 12 {
		t.Fatalf("%d rows came back", rows.Len())
	}
	for _, row := range rows.All() {
		if row.Get("body") != fmt.Sprintf("%d:%s", row.Get("id"), body) {
			t.Fatalf("row %v came back changed", row.Get("id"))
		}
	}
	must(t, db.Transaction(ctx, func(tx *database.Transaction) error {
		row, err := tx.QueryOne(ctx, database.QueryTable("notes").Key(3))
		if err != nil {
			return err
		}
		_, err = tx.Update(ctx, database.UpdateTable("notes").Key(3).Set("body", row.Get("body").(string)[:4]+"!"))
		return err
	}))
	row, err := db.QueryOne(ctx, database.QueryTable("notes").Key(3))
	must(t, err)
	if row.Get("body") != "3:yy!" {
		t.Fatalf("the body is %q", row.Get("body"))
	}

	conn, err := database.OpenRawConn(ctx, s.Config("test"))
	must(t, err)
	if !conn.Secured() {
		t.Fatal("the connection is not under TLS")
	}
	conn.Close()
	if read := frames(t, s.Config("test"), database.QueryTable("notes").Planned()); len(read) < 2 {
		t.Fatalf("the answer came in %d frame", len(read))
	}

	// The certificate carries the loopback address too, and a name the
	// host is not reached by can be given.
	for _, target := range []any{
		databasetest.TLSURL(s, "127.0.0.1", ca),
		databasetest.TLSURL(s, "127.0.0.1", ca+"&tls_name=database.test"),
		func() database.Config {
			config := s.Config("test")
			config.Host = "localhost"
			config.TLS = &database.TLS{CA: databasetest.Fixture("ca.pem"), Name: "::1"}
			return config
		}(),
	} {
		rows, err := connect(target).Query(ctx, database.QueryTable("notes").Key(3))
		must(t, err)
		if rows.Len() != 1 {
			t.Fatalf("%d rows came back", rows.Len())
		}
	}
}
