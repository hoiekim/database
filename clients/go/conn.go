package database

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"net"
	"os"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
	"unicode/utf8"
)

// Where the server is, one connection to it, and the pool that shares a few.

// idleCheck is how long a pooled connection may sit idle before it is
// pinged before it is trusted with a request: a server restart may have
// closed it.
const idleCheck = 20 * time.Second

// roleSeparator stands between a database's name and a role's in the
// greeting: "shop/reader".
const roleSeparator = "/"

func lost(what string, cause error) *DbError {
	return &DbError{Code: CodeConnection, Message: "connection to the database lost: " + what, cause: cause}
}

// TLS is how a client that connects over TLS knows the server. A client
// that asks for TLS always verifies whom it reached: there is no setting
// that encrypts without verifying, and none that falls back to an open
// connection, since either would let whoever sits between the two hosts
// read the password.
type TLS struct {
	// CA is a file of PEM certificates: the authorities whose word is
	// taken for the server's certificate, and no other. Empty for the
	// authorities this system trusts.
	CA string
	// Name is the name the certificate must be for. Empty for the host
	// the client connects to; set when that is not a name the certificate
	// carries (an address, or a name that only resolves inside a
	// container network).
	Name string
}

// clientConfig is what a client's connections are verified against:
// made once for the client, so the authorities are read once.
func (t *TLS) clientConfig(host string) (*tls.Config, error) {
	config := &tls.Config{
		// The server speaks TLS 1.3 and nothing older.
		MinVersion: tls.VersionTLS13,
		ServerName: host,
	}
	if t.Name != "" {
		config.ServerName = t.Name
	}
	if t.CA != "" {
		pem, err := os.ReadFile(t.CA)
		if err != nil {
			var path *fs.PathError
			if errors.As(err, &path) {
				err = path.Err
			}
			return nil, dbError(CodeConnection, "TLS cannot be set up: %s: %v", t.CA, err)
		}
		roots := x509.NewCertPool()
		if !roots.AppendCertsFromPEM(pem) {
			return nil, dbError(CodeConnection, "TLS cannot be set up: %s: no certificate in it", t.CA)
		}
		config.RootCAs = roots
	}
	return config, nil
}

// Config is where the server is and how to talk to it. Make one with
// NewConfig or ParseURL, which fill in the defaults, and change what
// should differ.
type Config struct {
	Host string
	Port int
	// Database is empty for a connection that only administers the server.
	Database string
	Password string
	// PoolSize is how many connections are kept at most. A transaction
	// or a held lock occupies one until it ends.
	PoolSize int
	// ConnectTimeout is how long opening a connection and greeting the
	// server may take. Zero for no limit.
	ConnectTimeout time.Duration
	// StatementTimeout is how long the server may spend on one
	// statement, in whole milliseconds (a positive time below one is one).
	// Zero for no limit beyond the server's own.
	StatementTimeout time.Duration
	// LockWait is how long a write waits for the database's write lock
	// before it fails with CodeLockTimeout.
	LockWait time.Duration
	// Name is sent to the server in the greeting.
	Name string
	// Role is the role of the database to connect as, if any: Password
	// is then the role's, and the client may do what the role was
	// granted and nothing else. Empty connects with the database's own
	// password, which may do anything in it.
	Role string
	// TLS says whether connections are encrypted, and how the server is
	// then known to be the server. Nil sends everything in the clear,
	// the password included, which is right only on a network nobody
	// else can listen on. A server may refuse such a connection (its
	// DATABASE_TLS).
	TLS *TLS
	// Connector, when set, opens each connection in place of a socket to
	// a server: the database held in this process, as the module
	// github.com/hoiekim/database/bindings/go gives it. Host, Port and
	// TLS are then not used.
	Connector Connector
}

// NewConfig is a configuration with the defaults: a pool of 8, 10
// seconds to connect, 60 for a statement, 30 for the write lock.
func NewConfig(host string, port int, database, password string) Config {
	return Config{
		Host:             host,
		Port:             port,
		Database:         database,
		Password:         password,
		PoolSize:         8,
		ConnectTimeout:   10 * time.Second,
		StatementTimeout: 60 * time.Second,
		LockWait:         30 * time.Second,
	}
}

func badURL(why string) *DbError {
	return dbError(CodeInvalidRequest, "invalid database URL: %s", why)
}

func isHex(c byte) bool {
	return '0' <= c && c <= '9' || 'a' <= c && c <= 'f' || 'A' <= c && c <= 'F'
}

// unescape decodes percent-encoding. A bad escape is refused, as the
// server's own client refuses one, and so is what does not decode to UTF-8.
func unescape(text string) (string, error) {
	var out strings.Builder
	for i := 0; i < len(text); i++ {
		if text[i] != '%' {
			out.WriteByte(text[i])
			continue
		}
		if i+2 >= len(text) || !isHex(text[i+1]) || !isHex(text[i+2]) {
			return "", badURL("a bad % escape")
		}
		b, _ := strconv.ParseUint(text[i+1:i+3], 16, 8)
		out.WriteByte(byte(b))
		i += 2
	}
	if !utf8.ValidString(out.String()) {
		return "", badURL("what is escaped is not UTF-8")
	}
	return out.String(), nil
}

// ParseURL reads database://<database>:<password>@<host>[:<port>][/<database>]
// with optional ?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app
// (times in seconds), and &role=reader to connect as a role of the
// database, with the role's password in the password's place.
//
// &tls=on encrypts the connection and verifies the server against the
// system's certificate authorities; &tls_ca=<file> against the
// authorities in that file instead; &tls_name=<name> names what the
// certificate must be for, where that is not the host. Each of the last
// two turns TLS on by itself, and &tls=off is the default: see
// Config.TLS. The database may be named before the password or as the
// path; an administrator's URL names none (database://<password>@<host>),
// and so can name no role. Percent-encoding is decoded in the database,
// the password and the settings.
//
// A time longer than a time.Duration holds, about 292 years, is taken
// as the longest one.
func ParseURL(url string) (Config, error) {
	const prefix = "database://"
	if !strings.HasPrefix(url, prefix) {
		return Config{}, badURL("it must start with database://")
	}
	rest, query, _ := strings.Cut(url[len(prefix):], "?")
	at := strings.LastIndexByte(rest, '@')
	if at < 0 {
		return Config{}, badURL("no password before the host")
	}
	userinfo, address := rest[:at], rest[at+1:]
	user, password, colon := strings.Cut(userinfo, ":")
	if !colon {
		user, password = "", userinfo
	}
	hostport, path, _ := strings.Cut(address, "/")
	host, port := hostport, DefaultPort
	if i := strings.LastIndexByte(hostport, ':'); i >= 0 {
		digits := hostport[i+1:]
		n, err := strconv.Atoi(digits)
		if err != nil || digits == "" || strings.Trim(digits, "0123456789") != "" || n > 65535 {
			return Config{}, badURL("the port is not a number")
		}
		host, port = hostport[:i], n
	}
	if host == "" {
		return Config{}, badURL("no host")
	}
	if path == "" {
		path = user
	}
	database, err := unescape(path)
	if err != nil {
		return Config{}, err
	}
	if password, err = unescape(password); err != nil {
		return Config{}, err
	}
	config := NewConfig(host, port, database, password)
	var on *bool
	how := TLS{}
	verifies := false
	for _, pair := range strings.Split(query, "&") {
		if pair == "" {
			continue
		}
		key, raw, eq := strings.Cut(pair, "=")
		if !eq {
			return Config{}, badURL("a setting without a value")
		}
		value, err := unescape(raw)
		if err != nil {
			return Config{}, err
		}
		switch key {
		case "pool":
			n, err := strconv.Atoi(value)
			if err != nil || strings.Trim(value, "0123456789") != "" || n == 0 {
				return Config{}, badURL("pool must be a positive number")
			}
			config.PoolSize = n
		case "connect_timeout", "statement_timeout", "lock_wait":
			d, err := seconds(value)
			if err != nil {
				return Config{}, err
			}
			switch key {
			case "connect_timeout":
				config.ConnectTimeout = d
			case "statement_timeout":
				config.StatementTimeout = d
			default:
				config.LockWait = d
			}
		case "name":
			config.Name = value
		case "tls":
			if value != "on" && value != "off" {
				return Config{}, badURL("tls must be on or off")
			}
			v := value == "on"
			on = &v
		case "tls_ca":
			if value == "" {
				return Config{}, badURL("tls_ca must be a path")
			}
			how.CA, verifies = value, true
		case "tls_name":
			if value == "" {
				return Config{}, badURL("tls_name must be a name")
			}
			how.Name, verifies = value, true
		case "role":
			if value == "" || config.Database == "" {
				return Config{}, badURL("role must be the name of a role, of a database the URL names")
			}
			config.Role = value
		default:
			return Config{}, badURL("an unknown setting")
		}
	}
	// A setting that says how to verify the server is not one to drop
	// quietly: with tls=off beside it, the URL contradicts itself.
	if on != nil && !*on && verifies {
		return Config{}, badURL("tls=off beside a setting that only TLS uses")
	}
	if (on != nil && *on) || verifies {
		config.TLS = &how
	}
	return config, nil
}

// seconds reads a time in seconds: not NaN, not negative, and less than
// 2^64 seconds.
func seconds(value string) (time.Duration, error) {
	s, err := strconv.ParseFloat(value, 64)
	if err != nil && !errors.Is(err, strconv.ErrRange) || math.IsNaN(s) || s < 0 || s >= 1<<64 {
		return 0, badURL("a time that is not a number of seconds")
	}
	if s*1e9 >= math.MaxInt64 {
		return time.Duration(math.MaxInt64), nil
	}
	return time.Duration(math.Round(s * 1e9)), nil
}

func (c *Config) check() error {
	switch {
	case c.PoolSize < 0:
		return dbError(CodeInvalidRequest, "the pool size %d is negative", c.PoolSize)
	case c.ConnectTimeout < 0 || c.StatementTimeout < 0 || c.LockWait < 0:
		return dbError(CodeInvalidRequest, "a time in the configuration is negative")
	}
	return nil
}

// greetingDatabase is what the greeting names: the database, and the
// role after it if the connection is a role's.
func (c *Config) greetingDatabase() string {
	if c.Role == "" {
		return c.Database
	}
	return c.Database + roleSeparator + c.Role
}

// millis is a time in whole milliseconds, as a request carries it. A
// positive time below a millisecond is one, so that it is not taken for
// no limit.
func millis(d time.Duration) uint64 {
	ms := uint64(d / time.Millisecond)
	if ms == 0 && d > 0 {
		return 1
	}
	return ms
}

// sum adds times, the largest a time.Duration holds being as far as it goes.
func sum(times ...time.Duration) time.Duration {
	var total time.Duration
	for _, t := range times {
		if total > math.MaxInt64-t {
			return math.MaxInt64
		}
		total += t
	}
	return total
}

// ------------------------------------------------------------- transports

// Transport is a connection to the database that is not a socket to a
// server: the database held in this process, as the module
// github.com/hoiekim/database/bindings/go gives it. A request goes in as
// the bytes a client writes to a socket, its frame after the frame's
// length, and the answer comes back as the bytes a server writes back:
// one frame or several, each after its length.
type Transport interface {
	// Call answers frame, or returns an error once ctx is done without
	// an answer. The connection is then of no further use.
	Call(ctx context.Context, frame []byte) ([]byte, error)
	// Close ends the connection: its transaction is rolled back and its
	// named locks are let go of, as a server does when a socket closes.
	Close() error
}

// SerialTransport is a Transport whose database has serial transactions
// (see Client.Serial): the database held in the application's process.
type SerialTransport interface {
	Transport
	// BeginSerial begins a serial transaction on the connection, waiting
	// up to lockWait for the write lock, and answers as Call does: the
	// frame of an ok, or of the error that stopped it.
	BeginSerial(ctx context.Context, lockWait time.Duration) ([]byte, error)
}

// Connector opens a Transport for each connection a client makes, in
// place of a socket to a server.
type Connector func() (Transport, error)

// stream is what a connection writes requests to and reads answers from.
type stream interface {
	send(ctx context.Context, frame []byte) error
	// receive reads one frame, without its length.
	receive(ctx context.Context) ([]byte, error)
	close()
}

// errClosed is the peer's end of a stream.
var errClosed = errors.New("the server closed the connection")

// socketStream is a socket to a server, with or without TLS.
type socketStream struct{ c net.Conn }

// during runs one operation on the socket within ctx: until its
// deadline, and ended early if it is canceled.
func (s *socketStream) during(ctx context.Context, op func() error) error {
	deadline, _ := ctx.Deadline()
	s.c.SetDeadline(deadline)
	done := make(chan struct{})
	stop := context.AfterFunc(ctx, func() {
		defer close(done)
		s.c.SetDeadline(time.Unix(1, 0))
	})
	err := op()
	if !stop() {
		// The deadline in the past must be set before the next
		// operation sets its own.
		<-done
	}
	return err
}

func (s *socketStream) send(ctx context.Context, frame []byte) error {
	return s.during(ctx, func() error {
		_, err := s.c.Write(frame)
		return err
	})
}

func (s *socketStream) receive(ctx context.Context) ([]byte, error) {
	var payload []byte
	err := s.during(ctx, func() error {
		var head [4]byte
		if _, err := io.ReadFull(s.c, head[:]); err != nil {
			return err
		}
		length := binary.LittleEndian.Uint32(head[:])
		if length > MaxFrame {
			return lost("the server sent a frame larger than allowed", nil)
		}
		// The buffer grows as the bytes arrive, so a length alone does
		// not make the client set aside a quarter of a gigabyte.
		var buf bytes.Buffer
		if _, err := io.CopyN(&buf, s.c, int64(length)); err != nil {
			return err
		}
		payload = buf.Bytes()
		return nil
	})
	return payload, err
}

func (s *socketStream) close() { s.c.Close() }

// transportStream is a Transport as the socket a connection writes and
// reads: each frame sent is answered before send returns, and the answer
// is read from here.
type transportStream struct {
	t      Transport
	answer []byte
}

func (s *transportStream) send(ctx context.Context, frame []byte) error {
	answer, err := s.t.Call(ctx, frame)
	if err != nil {
		return err
	}
	s.answer = append(s.answer, answer...)
	return nil
}

func (s *transportStream) receive(context.Context) ([]byte, error) {
	if len(s.answer) < 4 {
		return nil, errClosed
	}
	length := binary.LittleEndian.Uint32(s.answer)
	if length > MaxFrame {
		return nil, lost("the server sent a frame larger than allowed", nil)
	}
	if uint64(len(s.answer)-4) < uint64(length) {
		return nil, errClosed
	}
	payload := s.answer[4 : 4+length]
	s.answer = s.answer[4+length:]
	return payload, nil
}

func (s *transportStream) close() { s.t.Close() }

// failure is what a stream's error means: the caller's context ended,
// no answer came in time, or the connection is gone.
func failure(ctx context.Context, err error, late string) *DbError {
	var db *DbError
	switch {
	case errors.As(err, &db):
		return db
	case errors.Is(ctx.Err(), context.Canceled):
		return lost(ctx.Err().Error(), ctx.Err())
	case ctx.Err() != nil || errors.Is(err, os.ErrDeadlineExceeded) || errors.Is(err, context.DeadlineExceeded):
		return lost(late, context.DeadlineExceeded)
	case errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) || errors.Is(err, errClosed):
		return lost(errClosed.Error(), err)
	}
	return lost(err.Error(), err)
}

// ------------------------------------------------------------- connection

// conn is one connection: a socket, or a Transport, that carries one
// request at a time.
type conn struct {
	s         stream
	timeoutMs uint64
	// patience is how long an answer is waited for. The server enforces
	// the statement's deadline and answers with an error; this outer
	// limit only catches a server gone silent.
	patience time.Duration
	// broken is set while the stream cannot be trusted to be between two
	// requests: after an I/O error, a timeout, or a caller that went
	// away before the answer was read.
	broken bool
	// gone is set when the server answered Unavailable: the database this
	// connection was opened on was dropped, replaced or moved to another
	// server, or takes no requests for now. The connection is not kept
	// for another request: the next one opens its own, which finds the
	// database where it now is.
	gone     bool
	lastUsed time.Time
	// secured is whether the socket is under TLS.
	secured bool
}

// dial opens a socket to the server, secured if the configuration asks
// for TLS: nothing is sent before the server is known to be the server,
// since the greeting carries the password.
func dial(ctx context.Context, config *Config, tlsConfig *tls.Config) (net.Conn, error) {
	where := fmt.Sprintf("%s:%d", config.Host, config.Port)
	host := strings.Trim(config.Host, "[]")
	var dialer net.Dialer
	c, err := dialer.DialContext(ctx, "tcp", net.JoinHostPort(host, strconv.Itoa(config.Port)))
	if err != nil {
		switch {
		case errors.Is(ctx.Err(), context.Canceled):
			return nil, &DbError{Code: CodeConnection, Message: fmt.Sprintf("connecting to the database at %s: %v", where, ctx.Err()), cause: ctx.Err()}
		case ctx.Err() != nil:
			return nil, &DbError{Code: CodeConnection, Message: "timed out connecting to the database at " + where, cause: context.DeadlineExceeded}
		}
		return nil, &DbError{Code: CodeConnection, Message: fmt.Sprintf("cannot reach the database at %s: %v", where, err), cause: err}
	}
	if config.TLS == nil {
		return c, nil
	}
	secured := tls.Client(c, tlsConfig)
	if err := secured.HandshakeContext(ctx); err != nil {
		c.Close()
		why := err.Error()
		switch {
		case ctx.Err() != nil:
			why = "no answer in time"
			if errors.Is(ctx.Err(), context.Canceled) {
				why = ctx.Err().Error()
			}
		case errors.Is(err, io.EOF) || errors.Is(err, syscall.ECONNRESET) || errors.Is(err, syscall.EPIPE):
			// A server that does not serve TLS takes the handshake for a
			// frame too large to be a greeting, and closes.
			why += ": the server closed the connection, as one that does not serve TLS does"
		}
		return nil, &DbError{Code: CodeConnection, Message: fmt.Sprintf("the TLS handshake with the database at %s failed: %s", where, why), cause: err}
	}
	return secured, nil
}

// openConn opens a connection and greets the server. tlsConfig is what
// the configuration's TLS made, for a caller that opens more than one
// connection.
func openConn(ctx context.Context, config *Config, tlsConfig *tls.Config) (*conn, error) {
	c := &conn{
		timeoutMs: millis(config.StatementTimeout),
		patience:  sum(config.StatementTimeout, config.LockWait, 10*time.Second),
		lastUsed:  time.Now(),
	}
	if config.StatementTimeout == 0 {
		c.patience = 24 * time.Hour
	}
	if config.ConnectTimeout > 0 {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, config.ConnectTimeout)
		defer cancel()
	}
	if config.Connector != nil {
		t, err := config.Connector()
		if err != nil {
			return nil, err
		}
		c.s = &transportStream{t: t}
	} else {
		if config.TLS != nil && tlsConfig == nil {
			var err error
			if tlsConfig, err = config.TLS.clientConfig(strings.Trim(config.Host, "[]")); err != nil {
				return nil, err
			}
		}
		socket, err := dial(ctx, config, tlsConfig)
		if err != nil {
			return nil, err
		}
		c.s = &socketStream{socket}
		c.secured = config.TLS != nil
	}
	answer, err := c.exchange(ctx, helloRequest(ProtocolVersion, config.greetingDatabase(), config.Password, config.Name))
	if err == nil && answer.tag != resHello {
		err = lost("unexpected answer to the greeting", nil)
	}
	if err != nil {
		c.close()
		return nil, err
	}
	return c, nil
}

func (c *conn) close() {
	c.broken = true
	c.s.close()
}

func (c *conn) send(ctx context.Context, req request) error {
	payload, err := encodeRequest(req, c.timeoutMs)
	if err != nil {
		return err
	}
	if len(payload) > MaxFrame {
		return dbError(CodeInvalidRequest, "a request of %d bytes is larger than the %d allowed", len(payload), MaxFrame)
	}
	if c.broken {
		// An earlier call that was abandoned midway left its answer
		// unread: the next answer read would be that one.
		return lost("an earlier request on this connection was abandoned before its answer was read", nil)
	}
	if err := ctx.Err(); err != nil {
		// Nothing is sent for a caller already gone, and the connection
		// is still between two requests.
		return failure(ctx, err, "the request could not be sent in time")
	}
	c.broken = true
	frame := binary.LittleEndian.AppendUint32(make([]byte, 0, 4+len(payload)), uint32(len(payload)))
	if err := c.s.send(ctx, append(frame, payload...)); err != nil {
		return failure(ctx, err, "the request could not be sent in time")
	}
	return nil
}

// receive reads one frame. The connection stays marked broken until the
// caller has read the last frame of the answer and calls settle.
func (c *conn) receive(ctx context.Context) (response, error) {
	payload, err := c.s.receive(ctx)
	if err != nil {
		return response{}, failure(ctx, err, "no answer in time")
	}
	res, err := decodeResponse(payload)
	if err != nil {
		return response{}, lost(err.(*DbError).Message, nil)
	}
	return res, nil
}

func (c *conn) settle() {
	c.broken = false
	c.lastUsed = time.Now()
}

func (c *conn) exchange(ctx context.Context, req request) (response, error) {
	if err := c.send(ctx, req); err != nil {
		return response{}, err
	}
	var merged *rowSet
	for {
		res, err := c.receive(ctx)
		if err != nil {
			return response{}, err
		}
		if res.tag == resRows {
			rows := res.rows
			if merged != nil {
				// A result in several frames: the first frame's head,
				// every frame's rows.
				merged.rows = append(merged.rows, rows.rows...)
				rows = merged
			}
			if res.more {
				merged = rows
				continue
			}
			c.settle()
			res.rows, res.more = rows, false
			return res, nil
		}
		c.settle()
		if res.tag == resError {
			if res.err.Code == CodeUnavailable {
				c.gone = true
			}
			return res, res.err
		}
		return res, nil
	}
}

// beginSerial begins a serial transaction on the connection, as
// SerialTransport.BeginSerial does: false, having done nothing, if the
// connection is a socket or its Transport has none. An error from the
// database is returned and leaves the connection usable.
func (c *conn) beginSerial(ctx context.Context, lockWait time.Duration) (bool, error) {
	s, ok := c.s.(*transportStream)
	if !ok {
		return false, nil
	}
	t, ok := s.t.(SerialTransport)
	if !ok {
		return false, nil
	}
	if c.broken {
		return false, lost("an earlier request on this connection was abandoned before its answer was read", nil)
	}
	ctx, cancel := context.WithTimeout(ctx, c.patience)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return false, failure(ctx, err, "the request could not be sent in time")
	}
	c.broken = true
	answer, err := t.BeginSerial(ctx, lockWait)
	if err != nil {
		return false, failure(ctx, err, "the request could not be sent in time")
	}
	s.answer = append(s.answer, answer...)
	res, err := c.receive(ctx)
	if err != nil {
		return false, err
	}
	switch res.tag {
	case resOk:
		c.settle()
		return true, nil
	case resError:
		c.settle()
		if res.err.Code == CodeUnavailable {
			c.gone = true
		}
		return false, res.err
	}
	return false, lost("the database answered with something other than the answer to the request", nil)
}

// call sends a request and reads its whole answer. An error from the
// server is returned and leaves the connection usable.
func (c *conn) call(ctx context.Context, req request) (response, error) {
	ctx, cancel := context.WithTimeout(ctx, c.patience)
	defer cancel()
	return c.exchange(ctx, req)
}

// ------------------------------------------------------------------- pool

// lease is a connection out of the pool. Released, it goes back, unless
// it is broken or still holds a transaction or a lock, in which case it
// is closed and the server undoes what it held.
type lease struct {
	pool       *pool
	conn       *conn
	generation uint64
	// held is set while the server holds state for this connection: an
	// open transaction, a named lock, or a restore under way.
	held bool
}

func (l *lease) release() {
	c := l.conn
	if c == nil {
		return
	}
	l.conn = nil
	l.pool.release(c, !c.broken && !c.gone && !l.held, l.generation)
}

type pool struct {
	config Config
	// slots holds a token for each connection leased: a lease waits
	// while it is full.
	slots chan struct{}

	mu   sync.Mutex
	idle []*conn
	// generation counts the calls of clear: a connection leased before
	// one is closed when it comes back.
	generation uint64
	tls        *tls.Config
}

func newPool(config Config) *pool {
	return &pool{config: config, slots: make(chan struct{}, max(1, config.PoolSize))}
}

func (p *pool) acquire(ctx context.Context) (*lease, error) {
	select {
	case p.slots <- struct{}{}:
	case <-ctx.Done():
		return nil, &DbError{Code: CodeConnection, Message: "waiting for a connection of the pool: " + ctx.Err().Error(), cause: ctx.Err()}
	}
	for {
		p.mu.Lock()
		var c *conn
		if n := len(p.idle); n > 0 {
			c, p.idle = p.idle[n-1], p.idle[:n-1]
		}
		generation := p.generation
		p.mu.Unlock()
		if c == nil {
			config, err := p.tlsConfig()
			if err == nil {
				c, err = openConn(ctx, &p.config, config)
			}
			if err != nil {
				<-p.slots
				return nil, err
			}
			return &lease{pool: p, conn: c, generation: generation}, nil
		}
		if time.Since(c.lastUsed) > idleCheck {
			if _, err := c.call(ctx, plain(reqPing)); err != nil {
				c.close()
				if ctx.Err() != nil {
					<-p.slots
					return nil, err
				}
				continue
			}
		}
		return &lease{pool: p, conn: c, generation: generation}, nil
	}
}

// tlsConfig is the client's TLS configuration, made on first use.
func (p *pool) tlsConfig() (*tls.Config, error) {
	if p.config.TLS == nil || p.config.Connector != nil {
		return nil, nil
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.tls == nil {
		config, err := p.config.TLS.clientConfig(strings.Trim(p.config.Host, "[]"))
		if err != nil {
			return nil, err
		}
		p.tls = config
	}
	return p.tls, nil
}

func (p *pool) release(c *conn, keep bool, generation uint64) {
	p.mu.Lock()
	keep = keep && generation == p.generation
	if keep {
		p.idle = append(p.idle, c)
	}
	p.mu.Unlock()
	<-p.slots
	if !keep {
		c.close()
	}
}

// clear closes the idle connections. Ones in use close when released.
func (p *pool) clear() {
	p.mu.Lock()
	p.generation++
	idle := p.idle
	p.idle = nil
	p.mu.Unlock()
	for _, c := range idle {
		c.close()
	}
}
