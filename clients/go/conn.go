package database

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/ed25519"
	"crypto/elliptic"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/asn1"
	"encoding/binary"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"net"
	"os"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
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
	// taken for the server's certificate, and no other. Each counts as
	// the issuer of a certificate of the server's chain: an intermediate
	// authority alone will do, the server's own certificate only where
	// it issued itself. Empty for the authorities this system trusts.
	CA string
	// Cert, in place of CA, is a file of PEM certificates whose first
	// the server must present, byte for byte. Nobody else's word is
	// taken, and the certificate's name and dates are not looked at:
	// holding the file is knowing the server. The server still proves
	// that it holds the certificate's key.
	Cert string
	// Name is the name the certificate must be for. Empty for the host
	// the client connects to; set when that is not a name the certificate
	// carries (an address, or a name that only resolves inside a
	// container network). With TLS, a client whose name is empty, with
	// no host and no Name, is refused before it dials, as the Rust
	// client refuses it, whichever of CA and Cert is set.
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
	if t.Cert != "" {
		certificates, err := pemCertificates(t.Cert)
		if err != nil {
			return nil, err
		}
		want := certificates[0].Raw
		// The chain and the name are not what is checked: the
		// certificate itself is. The handshake still checks the
		// server's signature with that certificate's key.
		config.InsecureSkipVerify = true
		config.VerifyConnection = func(state tls.ConnectionState) error {
			if len(state.PeerCertificates) == 0 || !bytes.Equal(state.PeerCertificates[0].Raw, want) {
				return fmt.Errorf("the server's certificate is not the one in %s", t.Cert)
			}
			return nil
		}
		if err := certificateName(config.ServerName); err != nil {
			return nil, err
		}
		return config, nil
	}
	if t.CA != "" {
		authorities, err := pemCertificates(t.CA)
		if err != nil {
			return nil, err
		}
		// Each certificate of the file is taken as the issuer of one in
		// the server's chain, as the Rust client takes it, and as no
		// more. Go's own check would take the server's certificate for
		// verified as soon as the file holds it, whoever issued it: so
		// the chain is verified here, with that certificate left out of
		// the authorities unless it is its own issuer.
		name := config.ServerName
		config.InsecureSkipVerify = true
		config.VerifyConnection = func(state tls.ConnectionState) error {
			return verifyChain(state.PeerCertificates, authorities, name)
		}
	} else {
		// The system's authorities: Go has verified the chain and the
		// name, and what Go takes and the Rust client does not is
		// refused here.
		config.VerifyConnection = func(state tls.ConnectionState) error {
			return forServers(state.VerifiedChains)
		}
	}
	if err := certificateName(config.ServerName); err != nil {
		return nil, err
	}
	return config, nil
}

// certificateName refuses a name no certificate can be for, as the Rust
// client refuses it, whichever way the server is known: an empty one
// (an empty host, or the URL's host []) would leave Go's check of the
// name out, and take any certificate the authorities issued.
func certificateName(name string) error {
	if name == "" {
		return dbError(CodeConnection, "TLS cannot be set up: %q is not a name a certificate can be for", name)
	}
	return nil
}

// verifyChain is whether the chain a server presented, its own
// certificate first, leads to one of the authorities and is for name.
// An authority that is the server's own certificate counts only where
// that certificate issued itself.
func verifyChain(chain []*x509.Certificate, authorities []*x509.Certificate, name string) error {
	if len(chain) == 0 {
		return errors.New("the server presented no certificate")
	}
	own := chain[0]
	roots := x509.NewCertPool()
	for _, authority := range authorities {
		if issuedItself(own) || !bytes.Equal(authority.Raw, own.Raw) {
			roots.AddCert(authority)
		}
	}
	intermediates := x509.NewCertPool()
	for _, certificate := range chain[1:] {
		intermediates.AddCert(certificate)
	}
	chains, err := own.Verify(x509.VerifyOptions{DNSName: name, Roots: roots, Intermediates: intermediates})
	if err != nil {
		return err
	}
	return forServers(chains)
}

// issuedItself is whether a certificate is named as its own issuer and
// signed with its own key.
func issuedItself(certificate *x509.Certificate) bool {
	return bytes.Equal(certificate.RawIssuer, certificate.RawSubject) &&
		certificate.CheckSignature(certificate.SignatureAlgorithm, certificate.RawTBSCertificate, certificate.Signature) == nil
}

// maxIntermediates is how many authorities webpki takes between the
// server's certificate and the one given (MAX_SUB_CA_COUNT).
const maxIntermediates = 6

var (
	// extendedKeyUsage is the extension that says what a certificate
	// may be used for (RFC 5280, 4.2.1.12), and nameConstraints the one
	// that says what names an authority may vouch for (4.2.1.10).
	extendedKeyUsage = asn1.ObjectIdentifier{2, 5, 29, 37}
	nameConstraints  = asn1.ObjectIdentifier{2, 5, 29, 30}
	// readWhereCritical are the extensions webpki reads, and so the only
	// ones it takes marked critical: keyUsage, subjectAltName,
	// basicConstraints, nameConstraints, cRLDistributionPoints and
	// extendedKeyUsage.
	readWhereCritical = []asn1.ObjectIdentifier{{2, 5, 29, 15}, {2, 5, 29, 17}, {2, 5, 29, 19}, nameConstraints, {2, 5, 29, 31}, extendedKeyUsage}
	// signedAsTaken are the ways of signing a certificate the Rust client
	// takes (rustls with ring), each a signatureAlgorithm byte for byte,
	// in hex: RSA PKCS#1 with SHA-256, 384 and 512, its parameters NULL
	// or absent; RSA-PSS with SHA-256, 384 and 512, MGF1 of the same
	// hash and a salt as long as the hash; ECDSA with SHA-256 and 384;
	// Ed25519.
	signedAsTaken = []string{
		"300d06092a864886f70d01010b0500", "300d06092a864886f70d01010c0500", "300d06092a864886f70d01010d0500",
		"300b06092a864886f70d01010b", "300b06092a864886f70d01010c", "300b06092a864886f70d01010d",
		"304106092a864886f70d01010a3034a00f300d06096086480165030402010500a11c301a06092a864886f70d010108300d06096086480165030402010500a203020120",
		"304106092a864886f70d01010a3034a00f300d06096086480165030402020500a11c301a06092a864886f70d010108300d06096086480165030402020500a203020130",
		"304106092a864886f70d01010a3034a00f300d06096086480165030402030500a11c301a06092a864886f70d010108300d06096086480165030402030500a203020140",
		"300a06082a8648ce3d040302", "300a06082a8648ce3d040303",
		"300506032b6570",
	}
	// distrusted are the keys webpki refuses wherever they stand in a
	// chain, the authority's included (DISTRUSTED_SPKIS, eMudhra's G3
	// authorities): the SHA-256 of each one's whole subjectPublicKeyInfo,
	// in hex.
	distrusted = []string{
		"ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
		"49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
		"e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
		"5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
		"ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
		"92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
		"43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
		"63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8",
	}
)

// forServers is whether one of the chains Go verified, the server's
// certificate first and the authority it ends in last, is one the Rust
// client (webpki) takes, and if none is, why the first is not.
func forServers(chains [][]*x509.Certificate) error {
	var why error
	for _, chain := range chains {
		err := notTaken(chain)
		if err == nil {
			return nil
		}
		if why == nil {
			why = err
		}
	}
	if why == nil {
		return errors.New("the server's certificate leads to no authority")
	}
	return why
}

// notTaken is what in a chain Go verified webpki does not take, where Go
// does: the authority it ends in is not asked but for its key, unless the
// server's certificate is that authority, which webpki takes only where
// it issued itself.
func notTaken(chain []*x509.Certificate) error {
	own, below := chain[0], chain[:len(chain)-1]
	if len(chain) == 1 {
		// Go takes a certificate the authorities hold for verified as
		// it is: whoever issued it, and without holding it to the names
		// it may vouch for, as webpki holds it as an authority. Only the
		// system's authorities can hold one that did not issue itself
		// (verifyChain leaves it out of tls_ca's), and Go then looks no
		// further, where webpki looks past it for its issuer.
		if !issuedItself(own) {
			return errors.New("the server's certificate is among the system's authorities, and did not issue itself: remove it from them, or give its authority as tls_ca")
		}
		if slices.ContainsFunc(own.Extensions, func(extension pkix.Extension) bool { return extension.Id.Equal(nameConstraints) }) {
			return errors.New("the server's certificate is its own authority, and limits the names it may vouch for (nameConstraints), which are not read of it: give the authority that issued it")
		}
		below = chain
	}
	if own.IsCA {
		return errors.New("the server's certificate is an authority's (CA:TRUE), not a server's")
	}
	if len(chain) > 2+maxIntermediates {
		return fmt.Errorf("the server's certificate leads to its authority through more than %d others", maxIntermediates)
	}
	for _, certificate := range below {
		for _, extension := range certificate.Extensions {
			if extension.Critical && !slices.ContainsFunc(readWhereCritical, extension.Id.Equal) {
				return fmt.Errorf("the server's certificate, or one above it, has an extension marked critical that is not read (%v)", extension.Id)
			}
		}
		// Go takes anyExtendedKeyUsage for any use, and an extension
		// that lists no use at all for no limit; webpki takes neither.
		limited := slices.ContainsFunc(certificate.Extensions, func(extension pkix.Extension) bool { return extension.Id.Equal(extendedKeyUsage) })
		if limited && !slices.Contains(certificate.ExtKeyUsage, x509.ExtKeyUsageServerAuth) {
			return errors.New("the server's certificate, or one above it, is not for a server's authentication (serverAuth)")
		}
		var signed struct {
			Certificate asn1.RawValue
			Algorithm   asn1.RawValue
			Signature   asn1.BitString
		}
		if _, err := asn1.Unmarshal(certificate.Raw, &signed); err != nil || !slices.Contains(signedAsTaken, hex.EncodeToString(signed.Algorithm.FullBytes)) {
			return errors.New("the server's certificate, or one above it, is signed in a way that is not taken: RSA PKCS#1 or PSS with SHA-256, 384 or 512, ECDSA with SHA-256 or 384, or Ed25519")
		}
	}
	// The key of each: each signs the certificate below it, and the
	// server's own its side of the handshake. An RSA key's exponent is
	// as ring takes it (odd, 3 to 2^33-1), where Go takes any; a point
	// of P-256 or P-384 not written in full (compressed or hybrid) Go
	// does not read, as ring does not take it; nor does Go read an RSA
	// key's integers written longer than they need be, or negative, as
	// ring does not take them.
	for _, certificate := range chain {
		if spki := sha256.Sum256(certificate.RawSubjectPublicKeyInfo); slices.Contains(distrusted, hex.EncodeToString(spki[:])) {
			return errors.New("the server's certificate, or one above it, has a key that is distrusted (one of eMudhra's G3 authorities)")
		}
		taken := false
		switch key := certificate.PublicKey.(type) {
		case *rsa.PublicKey:
			taken = 2048 <= key.N.BitLen() && key.N.BitLen() <= 8192 &&
				key.E%2 == 1 && 3 <= key.E && int64(key.E) <= 1<<33-1
		case *ecdsa.PublicKey:
			taken = key.Curve == elliptic.P256() || key.Curve == elliptic.P384()
		case ed25519.PublicKey:
			taken = true
		}
		if !taken {
			return errors.New("the server's certificate, or one above it, has a key that is not taken: RSA of 2048 to 8192 bits with an odd exponent of 3 to 2^33-1, P-256, P-384 or Ed25519")
		}
	}
	return nil
}

// pemCertificates is the certificates of a PEM file, in order. Its other
// blocks, a private key for one, are passed over.
func pemCertificates(path string) ([]*x509.Certificate, error) {
	text, err := os.ReadFile(path)
	if err != nil {
		var pathErr *fs.PathError
		if errors.As(err, &pathErr) {
			err = pathErr.Err
		}
		return nil, dbError(CodeConnection, "TLS cannot be set up: %s: %v", path, err)
	}
	var certificates []*x509.Certificate
	for {
		var block *pem.Block
		block, text = pem.Decode(text)
		if block == nil {
			break
		}
		if block.Type != "CERTIFICATE" {
			continue
		}
		certificate, err := x509.ParseCertificate(block.Bytes)
		if err != nil {
			return nil, dbError(CodeConnection, "TLS cannot be set up: %s: %v", path, err)
		}
		certificates = append(certificates, certificate)
	}
	if len(certificates) == 0 {
		return nil, dbError(CodeConnection, "TLS cannot be set up: %s holds no certificate", path)
	}
	return certificates, nil
}

// Config is where the server is and how to talk to it. Make one with
// NewConfig or ParseURL, which fill in the defaults, and change what
// should differ.
type Config struct {
	Host string
	Port int
	// Socket is a Unix domain socket the server listens on (its
	// DATABASE_SOCKET). When set, connections go through it and Host and
	// Port are not used: for a client on the server's own host, where it
	// saves each request the trip through the network stack. Such a
	// socket is never encrypted, so a configuration with both this and
	// TLS is refused.
	Socket string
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
	// OptimisticRuns is how many times Client.Transaction runs its work
	// beside other writers before it runs it as the database's only
	// writer: OptimisticRuns, 2, in what NewConfig and ParseURL make.
	// With 1 a transaction goes straight to the write lock after its
	// first conflict, which is right where conflicts are the rule (many
	// transactions changing the same row): a second run beside the
	// others would only conflict again. With 0 every transaction takes
	// the lock from the start.
	OptimisticRuns int
	// Name is sent to the server in the greeting.
	Name string
	// Role is the role of the database to connect as, if any: Password
	// is then the role's, and the client may do what the role was
	// granted and nothing else. Empty connects with the database's own
	// password, which may do anything in it.
	Role string
	// TLS says whether connections over TCP are encrypted, and how the
	// server is then known to be the server. Nil sends everything in the clear,
	// the password included, which is right only on a network nobody
	// else can listen on. A server may refuse such a connection (its
	// DATABASE_TLS).
	TLS *TLS
	// Connector, when set, opens each connection in place of a socket to
	// a server: the database held in this process, as the module
	// github.com/hoiekim/database/bindings/go gives it. Host, Port,
	// Socket and TLS are then not used.
	Connector Connector
}

// NewConfig is a configuration with the defaults: a pool of 8, 10
// seconds to connect, 60 for a statement, 30 for the write lock, and two
// runs of a transaction beside other writers.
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
		OptimisticRuns:   OptimisticRuns,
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
// (times in seconds), &socket=/run/database/database.sock to connect
// through the server's Unix domain socket instead of the host and port,
// &optimistic_runs=1 (see Config.OptimisticRuns), and &role=reader to
// connect as a role of the database, with the role's password in the
// password's place.
//
// &tls=on encrypts the connection and verifies the server against the
// system's certificate authorities; &tls_ca=<file> against the
// authorities in that file instead; &tls_cert=<file> by its being
// exactly the first certificate in that file; &tls_name=<name> names
// what the certificate must be for, where that is not the host. Each of
// the last three turns TLS on by itself, and &tls=off is the default:
// see Config.TLS. The database may be named before the password or as the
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
		case "optimistic_runs":
			n, err := strconv.Atoi(value)
			if err != nil || value == "" || strings.Trim(value, "0123456789") != "" {
				return Config{}, badURL("optimistic_runs must be a number")
			}
			config.OptimisticRuns = n
		case "socket":
			if value == "" {
				return Config{}, badURL("socket must be a path")
			}
			config.Socket = value
		case "name":
			config.Name = value
		case "tls":
			if value != "on" && value != "off" {
				return Config{}, badURL("tls must be on or off")
			}
			v := value == "on"
			on = &v
		case "tls_ca", "tls_cert":
			if value == "" || how.CA != "" || how.Cert != "" {
				return Config{}, badURL("one of tls_ca and tls_cert, which must be a path")
			}
			if key == "tls_ca" {
				how.CA = value
			} else {
				how.Cert = value
			}
			verifies = true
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
	if config.TLS != nil && config.Socket != "" {
		return Config{}, badURL("a Unix domain socket is not encrypted: give socket or TLS, not both")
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
	case c.OptimisticRuns < 0:
		return dbError(CodeInvalidRequest, "the optimistic runs %d are negative", c.OptimisticRuns)
	case c.Connector == nil && c.Socket != "" && c.TLS != nil:
		return dbError(CodeInvalidRequest, "a Unix domain socket is not encrypted: configure a socket or TLS, not both")
	case c.TLS != nil && c.TLS.CA != "" && c.TLS.Cert != "":
		return dbError(CodeInvalidRequest, "TLS takes one of CA and Cert, not both")
	}
	return nil
}

// address is where connections go, for messages.
func (c *Config) address() string {
	if c.Socket != "" {
		return c.Socket
	}
	return fmt.Sprintf("%s:%d", c.Host, c.Port)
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
	// kept is the prepared statements the server keeps for this
	// connection, by number: named again, one is sent without the
	// statement itself.
	kept map[uint64]bool
	// near is whether the connection is a Transport to the database held
	// in this process, whose sessions keep no prepared statements: every
	// one is sent whole, every time.
	near bool
	// unsent is whether the last request ended without having left: it
	// was refused here, before a byte of it was written.
	unsent bool
	// sharded is whether the server's greeting said the database is a
	// sharded one.
	sharded bool
}

// rememberedStatements is how many statements a connection remembers
// having sent the server to keep before it forgets them all and sends
// each again when next used. The server keeps 256, fewer, and says so
// when asked for one it let go.
const rememberedStatements = 4 * 256

// dial opens a socket to the server, secured if the configuration asks
// for TLS: nothing is sent before the server is known to be the server,
// since the greeting carries the password.
func dial(ctx context.Context, config *Config, tlsConfig *tls.Config) (net.Conn, error) {
	where := config.address()
	var dialer net.Dialer
	network, address := "tcp", net.JoinHostPort(strings.Trim(config.Host, "[]"), strconv.Itoa(config.Port))
	if config.Socket != "" {
		network, address = "unix", config.Socket
	}
	c, err := dialer.DialContext(ctx, network, address)
	if err != nil {
		switch {
		case errors.Is(ctx.Err(), context.Canceled):
			return nil, &DbError{Code: CodeConnection, Message: fmt.Sprintf("connecting to the database at %s: %v", where, ctx.Err()), cause: ctx.Err()}
		case ctx.Err() != nil:
			return nil, &DbError{Code: CodeConnection, Message: "timed out connecting to the database at " + where, cause: context.DeadlineExceeded}
		}
		return nil, &DbError{Code: CodeConnection, Message: fmt.Sprintf("cannot reach the database at %s: %v", where, err), cause: err}
	}
	if config.TLS == nil || config.Socket != "" {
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
		c.near = true
	} else {
		if config.TLS != nil && config.Socket == "" && tlsConfig == nil {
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
		c.secured = config.TLS != nil && config.Socket == ""
	}
	answer, err := c.exchange(ctx, helloRequest(ProtocolVersion, config.greetingDatabase(), config.Password, config.Name), nil)
	if err == nil && answer.tag != resHello {
		err = lost("unexpected answer to the greeting", nil)
	}
	if err != nil {
		c.close()
		return nil, err
	}
	c.sharded = strings.HasSuffix(answer.text, shardedSuffix)
	return c, nil
}

func (c *conn) close() {
	c.broken = true
	c.s.close()
}

func (c *conn) send(ctx context.Context, req request) error { return c.sendOmitting(ctx, req, nil) }

// sendOmitting sends a request, the prepared statements in omit as their
// number alone.
func (c *conn) sendOmitting(ctx context.Context, req request, omit map[uint64]bool) error {
	c.unsent = true
	payload, err := encodeRequest(req, c.timeoutMs, omit)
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
	c.unsent = false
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

// answer reads one whole answer: a result that came in several frames
// is put back together. The error is the connection's; an error the
// server answered with is the response's.
func (c *conn) answer(ctx context.Context) (response, error) {
	var merged *rowSet
	for {
		res, err := c.receive(ctx)
		if err != nil {
			return response{}, err
		}
		if res.tag != resRows {
			return res, nil
		}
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
		res.rows, res.more = rows, false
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

// refused is the server's error in an answer, noting what it says of the
// connection's database.
func (c *conn) refused(res response) error {
	if res.err.Code == CodeUnavailable {
		c.gone = true
	}
	return res.err
}

func (c *conn) exchange(ctx context.Context, req request, omit map[uint64]bool) (response, error) {
	if err := c.sendOmitting(ctx, req, omit); err != nil {
		return response{}, err
	}
	res, err := c.answer(ctx)
	if err != nil {
		return response{}, err
	}
	c.settle()
	if res.tag == resError {
		return res, c.refused(res)
	}
	return res, nil
}

// exchangeBatch sends a batch and reads the answer of each of its
// statements. A batch that failed is answered with its error alone.
func (c *conn) exchangeBatch(ctx context.Context, req request, omit map[uint64]bool, statements int) ([]response, error) {
	if err := c.sendOmitting(ctx, req, omit); err != nil {
		return nil, err
	}
	answers := make([]response, 0, statements)
	for range statements {
		res, err := c.answer(ctx)
		if err != nil {
			return nil, err
		}
		if res.tag == resError {
			c.settle()
			return nil, c.refused(res)
		}
		answers = append(answers, res)
	}
	c.settle()
	return answers, nil
}

// call sends a request and reads its whole answer. An error from the
// server is returned and leaves the connection usable.
func (c *conn) call(ctx context.Context, req request) (response, error) {
	var res response
	err := c.sendingPrepared(req, func(omit map[uint64]bool) error {
		ctx, cancel := context.WithTimeout(ctx, c.patience)
		defer cancel()
		var err error
		res, err = c.exchange(ctx, req, omit)
		return err
	})
	return res, err
}

// callBatch sends a batch and reads the answers of its statements.
func (c *conn) callBatch(ctx context.Context, req request, statements int) ([]response, error) {
	var answers []response
	err := c.sendingPrepared(req, func(omit map[uint64]bool) error {
		ctx, cancel := context.WithTimeout(ctx, c.patience)
		defer cancel()
		var err error
		answers, err = c.exchangeBatch(ctx, req, omit, statements)
		return err
	})
	return answers, err
}

// sendingPrepared runs one exchange of a request that may hold prepared
// statements: those the server keeps for the connection go as their
// number alone. If the server let one of them go meanwhile, it says so
// having run nothing, and the request is sent again with them whole.
func (c *conn) sendingPrepared(req request, exchange func(omit map[uint64]bool) error) error {
	held := c.holdBack(req)
	err := exchange(held)
	if len(held) > 0 && isCode(err, CodeNotPrepared) {
		for id := range held {
			delete(c.kept, id)
		}
		held = nil
		err = exchange(nil)
	}
	c.noteKept(req, held, err)
	return err
}

func isCode(err error, code ErrorCode) bool {
	got, isDb := CodeOf(err)
	return isDb && got == code
}

// holdBack is the prepared statements of a request that the server keeps
// for this connection: their numbers are enough. The database held in
// this process keeps none.
func (c *conn) holdBack(req request) map[uint64]bool {
	if c.near {
		return nil
	}
	var held map[uint64]bool
	for _, id := range req.prepared {
		if c.kept[id] {
			if held == nil {
				held = make(map[uint64]bool)
			}
			held[id] = true
		}
	}
	return held
}

// noteKept remembers which statements the server now keeps: those sent
// whole with a request that it took in. A request refused as it stood,
// before its statements were looked at, proves nothing; nor does one
// that never left. The database held in this process keeps nothing.
func (c *conn) noteKept(req request, held map[uint64]bool, err error) {
	if c.near {
		return
	}
	if err != nil {
		code, isDb := CodeOf(err)
		if !isDb || code == CodeConnection || code == CodeInvalidRequest || code == CodeNotPrepared || code == CodeUnavailable {
			return
		}
	}
	for _, id := range req.prepared {
		if held[id] {
			continue
		}
		if c.kept == nil || len(c.kept) >= rememberedStatements {
			c.kept = make(map[uint64]bool)
		}
		c.kept[id] = true
	}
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

	// conflicts is how often transactions have lately conflicted on
	// their first run: see contended.
	conflicts atomic.Uint32
	// begunContended counts the transactions begun while conflicts were
	// the rule: see firstRun.
	begunContended atomic.Uint32
	// sharded is whether a server has said the database is a sharded one.
	sharded atomic.Bool
}

// conflictsMost is where pool.conflicts stops rising, and conflictsMany
// where it counts as contention. While conflicts are the rule, one
// transaction in probeEvery is still run beside the others first.
const (
	conflictsMost = 16
	conflictsMany = 8
	probeEvery    = 8
)

// noteFirstRun notes how a transaction's first run beside other writers
// ended. A conflict counts for two commits, so that the count rises
// while more than a third of the transactions conflict. A commit counts
// for the transactions the run stood for: one, or those that went
// straight to the lock around it (firstRun).
func (p *pool) noteFirstRun(conflicted bool, stoodFor uint32) {
	for {
		n := p.conflicts.Load()
		next := min(n+2, conflictsMost)
		if !conflicted {
			next = n - min(n, stoodFor)
		}
		if p.conflicts.CompareAndSwap(n, next) {
			return
		}
	}
}

// contended is whether conflicts have lately been the rule. A
// transaction that conflicts then is not run beside the others a second
// time, where it would conflict again: it goes straight to the write lock.
func (p *pool) contended() bool { return p.conflicts.Load() >= conflictsMany }

// firstRun is whether a transaction that begins now is run beside the
// other writers first, and how many transactions that run then stands
// for: always, and for itself, unless conflicts have lately been the
// rule. Then one in probeEvery still is, so that the client goes on
// learning how such runs end and notices when the conflicts are over,
// and the others go straight to the write lock: a first run that
// conflicts costs its statements twice, once on the server at its
// commit, and that second time is spent holding the turn every other
// writer waits for.
func (p *pool) firstRun() (standsFor uint32, run bool) {
	if !p.contended() {
		return 1, true
	}
	if (p.begunContended.Add(1)-1)%probeEvery == 0 {
		return probeEvery, true
	}
	return 0, false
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
			if c.sharded {
				p.sharded.Store(true)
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
	if p.config.TLS == nil || p.config.Socket != "" || p.config.Connector != nil {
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
