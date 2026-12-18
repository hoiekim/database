// Package database is the client of hoie-database: it speaks the
// database's protocol over TCP, or over TLS, to a server, or to a
// database opened in the application's own process (see the module
// github.com/hoiekim/database/bindings/go).
//
// There is no SQL. A request is built from values (QueryTable("users").
// Key(7), InsertInto("users").Set("name", "ann")), sent as the bytes the
// server reads, and answered with rows. Version is the client's version;
// it speaks version ProtocolVersion of the protocol (docs/PROTOCOL.md).
package database

// Version is this client's version, which it gives the server in its
// greeting.
const Version = "0.1.10"

// ProtocolVersion is the version of the protocol this client speaks.
const ProtocolVersion = 10

// MaxFrame is the largest frame either side accepts, in bytes.
const MaxFrame = 256 * 1024 * 1024

// MaxDepth is how deep expressions, queries, lists and list types may
// nest, counted together.
const MaxDepth = 100

// DefaultPort is the port a server listens on unless told otherwise.
const DefaultPort = 5454
