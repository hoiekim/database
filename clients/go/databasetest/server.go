// Package databasetest is the integration tests of the Go client, and
// the server they run against: the database binary on an empty data
// directory and a free port, stopped and removed afterwards.
//
// The binary is $DATABASE_BIN if that is set, and otherwise
// target/debug/database of this repository, built with TLS, which the
// tests ask of it (cargo build --features tls -p hoie-database). With
// neither there, the tests that need a server are skipped; with
// DATABASE_BIN set to something that is not there, they fail, so that CI
// cannot pass by testing nothing.
//
// Run runs the tests against any Harness: a Server here, and the
// database held in the test's own process in the module
// github.com/hoiekim/database/bindings/go, where the tests about what
// only a server has are skipped.
package databasetest

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	database "github.com/hoiekim/database/clients/go"
)

// The passwords the servers here are given.
const (
	AdminPassword = "admin-password"
	Password      = "test-password"
)

// ServerAlone is why a test about what only a server has does not run.
const ServerAlone = "only a server has this, and with the database held in this process there is none"

// Repository is the root of the repository this package is in.
func Repository() string {
	_, file, _, _ := runtime.Caller(0)
	return filepath.Join(filepath.Dir(file), "..", "..", "..")
}

// Fixture is a file of protocol/fixtures/tls: the test authority ca.pem,
// the server's server.pem and server.key signed by it, and a stranger's;
// and chain-ca.pem, the intermediate authority intermediate-ca.pem it
// issued, and the certificates that one issued, each followed by it:
// intermediate.pem (for the same names as server.pem), common-name.pem
// (database.test only as its subject's common name) and
// partial-wildcard.pem (for d*.example.test).
func Fixture(name string) string {
	return filepath.Join(Repository(), "protocol", "fixtures", "tls", name)
}

// binary is the server binary, or "" for none. DATABASE_BIN naming what
// is not there fails the test.
func binary(t testing.TB) string {
	if named := os.Getenv("DATABASE_BIN"); named != "" {
		if info, err := os.Stat(named); err != nil || info.IsDir() {
			t.Fatalf("DATABASE_BIN names %s, which is not there", named)
		}
		return named
	}
	built := filepath.Join(Repository(), "target", "debug", "database")
	if info, err := os.Stat(built); err == nil && !info.IsDir() {
		return built
	}
	return ""
}

const (
	firstPort = 20_000
	ports     = 10_000
)

var (
	portsMu sync.Mutex
	given   int
)

// freePort is a port for a server, which is told its port before it
// starts. Not one the system gives when asked for any (port 0): those it
// also gives to every connection a client makes, so one asked for and
// given up could be taken again before the server bound it. These are
// below the range the system gives from (32768 up on Linux, 49152 up on
// macOS), each is given once in a process, and a process begins where
// its number puts it.
func freePort() (int, error) {
	portsMu.Lock()
	defer portsMu.Unlock()
	for range ports {
		port := firstPort + (os.Getpid()*7919+given)%ports
		given++
		// Something else on this machine may hold it.
		probe, err := net.Listen("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)))
		if err != nil {
			continue
		}
		probe.Close()
		return port, nil
	}
	return 0, fmt.Errorf("no port between %d and %d is free", firstPort, firstPort+ports)
}

// Server is a database server of the test's own.
type Server struct {
	// TLS is "" for a server that serves no TLS, and "required" or
	// "optional" for one that serves it with the fixtures' certificate,
	// and connections in the clear only where it is optional.
	TLS  string
	Port int
	// certificate and key are the files of the certificate it serves,
	// where it is not the fixtures' server.pem.
	certificate, key string
	// settings are set in the server's environment besides the usual,
	// each NAME=value.
	settings []string
	path     string
	dir      string
	log      *os.File
	cmd      *exec.Cmd
	exit     chan struct{}
}

// NewServer starts a server, stopped when the test ends. Without a
// server binary the test is skipped.
func NewServer(t testing.TB, tls string) *Server {
	t.Helper()
	return NewServerWith(t, tls)
}

// NewServerWith is NewServer with settings in the server's environment
// as well, each NAME=value: DATABASE_SOCKET, DATABASE_ARCHIVE and the
// like, with {port} in a value standing for the server's port. They
// hold when it restarts too.
func NewServerWith(t testing.TB, tls string, settings ...string) *Server {
	t.Helper()
	path := binary(t)
	if path == "" {
		t.Skip("no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN")
	}
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	dir, err := os.MkdirTemp("", "database-go-test-")
	if err != nil {
		t.Fatal(err)
	}
	log, err := os.OpenFile(filepath.Join(dir, "server.log"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	s := &Server{TLS: tls, Port: port, settings: settings, path: path, dir: dir, log: log}
	t.Cleanup(s.Stop)
	s.start(t)
	return s
}

// NewServerServing is NewServer serving only under TLS, with the
// certificate (and the chain after it) in the PEM file certificate and
// its key in key. Its Config takes exactly that certificate.
func NewServerServing(t testing.TB, certificate, key string) *Server {
	t.Helper()
	path := binary(t)
	if path == "" {
		t.Skip("no server binary: run `cargo build -p hoie-database`, or set DATABASE_BIN")
	}
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	dir, err := os.MkdirTemp("", "database-go-test-")
	if err != nil {
		t.Fatal(err)
	}
	log, err := os.OpenFile(filepath.Join(dir, "server.log"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	s := &Server{TLS: "required", Port: port, certificate: certificate, key: key, path: path, dir: dir, log: log}
	t.Cleanup(s.Stop)
	s.start(t)
	return s
}

func (s *Server) environment(extra ...string) []string {
	env := append(os.Environ(),
		"DATABASE_ADMIN_PASSWORD="+AdminPassword,
		"DATABASE_DATA="+filepath.Join(s.dir, "data"),
		"DATABASE_LISTEN=127.0.0.1:"+strconv.Itoa(s.Port),
	)
	if s.TLS != "" {
		certificate, key := Fixture("server.pem"), Fixture("server.key")
		if s.certificate != "" {
			certificate, key = s.certificate, s.key
		}
		env = append(env, "DATABASE_TLS_CERT="+certificate, "DATABASE_TLS_KEY="+key, "DATABASE_TLS="+s.TLS)
	}
	for _, setting := range s.settings {
		env = append(env, strings.ReplaceAll(setting, "{port}", strconv.Itoa(s.Port)))
	}
	return append(env, extra...)
}

func (s *Server) start(t testing.TB) {
	t.Helper()
	s.cmd = exec.Command(s.path, "serve")
	s.cmd.Env = s.environment()
	s.cmd.Stdout, s.cmd.Stderr = s.log, s.log
	if err := s.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	s.exit = make(chan struct{})
	go func(cmd *exec.Cmd, exit chan struct{}) {
		cmd.Wait()
		close(exit)
	}(s.cmd, s.exit)
	deadline := time.Now().Add(60 * time.Second)
	for {
		client, err := database.ConnectConfig(context.Background(), s.Config(""))
		if err == nil {
			client.Close()
			return
		}
		select {
		case <-s.exit:
			s.Stop()
			t.Fatalf("the server did not start; its log:\n%s", s.ReadLog())
		default:
		}
		if time.Now().After(deadline) {
			s.Stop()
			t.Fatalf("the server did not start; its log:\n%s", s.ReadLog())
		}
		time.Sleep(50 * time.Millisecond)
	}
}

// HasFiles is whether the server has the files of the named database:
// in a cluster, whether it is the server that has the database now.
func (s *Server) HasFiles(database string) bool {
	_, err := os.Stat(filepath.Join(s.dir, "data", database+".db"))
	return err == nil
}

// ReadLog is what the server has written.
func (s *Server) ReadLog() string {
	data, _ := os.ReadFile(filepath.Join(s.dir, "server.log"))
	return string(data)
}

// Config is the configuration of a client on the named database, with
// the tests' password, or on none with the administrator's. Over TLS,
// verified against the fixtures' authority, if the server serves it.
func (s *Server) Config(name string) database.Config {
	password := Password
	if name == "" {
		password = AdminPassword
	}
	return s.ConfigWith(name, password, false)
}

// ConfigWith is Config with another password, and in the clear where
// clear is set whatever the server serves.
func (s *Server) ConfigWith(name, password string, clear bool) database.Config {
	config := database.NewConfig("127.0.0.1", s.Port, name, password)
	if s.TLS != "" && !clear {
		config.TLS = &database.TLS{CA: Fixture("ca.pem")}
		if s.certificate != "" {
			config.TLS = &database.TLS{Cert: s.certificate}
		}
	}
	return config
}

// Admin is a client with the administrator's password, on no database,
// closed when the test ends.
func (s *Server) Admin(t testing.TB) *database.Client {
	t.Helper()
	return connect(t, s.Config(""))
}

// Client is a client on the named database, which is created if it is
// not there yet, with the configuration changed by each of configure.
func (s *Server) Client(t testing.TB, name string, configure ...func(*database.Config)) *database.Client {
	t.Helper()
	admin := s.Admin(t)
	if err := admin.Admin().CreateDatabaseIfNotExists(context.Background(), name, Password); err != nil {
		t.Fatal(err)
	}
	admin.Close()
	config := s.Config(name)
	for _, change := range configure {
		change(&config)
	}
	return connect(t, config)
}

// Server is the server itself.
func (s *Server) Server() *Server { return s }

func connect(t testing.TB, config database.Config) *database.Client {
	t.Helper()
	client, err := database.ConnectConfig(context.Background(), config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { client.Close() })
	return client
}

// Role runs the server binary's own `database role <arguments>` against
// this server, as an operator would: the client's Roles does the same
// over a connection. password is the new role's, for create.
func (s *Server) Role(t testing.TB, password string, arguments ...string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, s.path, append([]string{"role"}, arguments...)...)
	cmd.Env = s.environment("DATABASE_PASSWORD=" + password)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("database role %v failed: %v: %s", arguments, err, out)
	}
}

func (s *Server) stopProcess() {
	if s.cmd == nil {
		return
	}
	select {
	case <-s.exit:
	default:
		s.cmd.Process.Signal(syscall.SIGTERM)
		select {
		case <-s.exit:
		case <-time.After(30 * time.Second):
			s.cmd.Process.Kill()
			<-s.exit
		}
	}
	s.cmd = nil
}

// Restart stops the server and starts it again on the same files and
// port: every connection made before is closed.
func (s *Server) Restart(t testing.TB) {
	t.Helper()
	s.stopProcess()
	s.start(t)
}

// Stop stops the server and removes its files. A second call does nothing.
func (s *Server) Stop() {
	s.stopProcess()
	if s.log != nil {
		s.log.Close()
		s.log = nil
		os.RemoveAll(s.dir)
	}
}

// errorCode is the code of a *database.DbError, failing the test when err
// is not one or has another code.
func errorCode(t testing.TB, want database.ErrorCode, err error) *database.DbError {
	t.Helper()
	var e *database.DbError
	if !errors.As(err, &e) {
		t.Fatalf("expected an error with the code %v, got %v", want, err)
	}
	if e.Code != want {
		t.Fatalf("expected an error with the code %v, got %v: %v", want, e.Code, e)
	}
	return e
}
