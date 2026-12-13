// Where the server is and how to talk to it, from a `database://` URL or
// set field by field.

import Foundation

public let defaultPort = 5454

/// How a client that connects over TLS would know the server: kept so a
/// URL written for the other clients reads the same here. This client
/// has no TLS and refuses to connect with it set; see the README.
public struct Tls: Equatable {
    /// A file of PEM certificates: the authorities whose word is taken
    /// for the server's certificate, and no other. nil for the
    /// authorities the system trusts.
    public var ca: String?
    /// The name the certificate must be for. nil for the host the client
    /// connects to.
    public var name: String?

    public init(ca: String? = nil, name: String? = nil) {
        self.ca = ca
        self.name = name
    }
}

/// Where the server is and how to talk to it. Times are in seconds.
public struct Config: Equatable {
    public var host: String
    public var port: Int
    /// Empty for a connection that only administers the server.
    public var database: String
    public var password: String
    /// Connections kept at most. A transaction or a held lock occupies
    /// one until it ends.
    public var poolSize: Int = 8
    public var connectTimeout: Double = 10
    /// How long the server may spend on one statement. Zero for no limit
    /// beyond the server's own.
    public var statementTimeout: Double = 60
    /// How long a write waits for the database's write lock before it
    /// fails with `.lockTimeout`.
    public var lockWait: Double = 30
    /// Sent to the server in the greeting.
    public var name: String = ""
    /// The role of the database to connect as, if any: `password` is then
    /// the role's, and the client may do what the role was granted and
    /// nothing else. nil connects with the database's own password, which
    /// may do anything in it.
    public var role: String?
    /// Whether connections are to be encrypted. This client cannot do
    /// that, so a client whose config sets it fails to connect, rather
    /// than send the password in the clear to a server meant to be
    /// reached over TLS.
    public var tls: Tls?

    public init(host: String, port: Int = defaultPort, database: String = "", password: String = "") {
        self.host = host
        self.port = port
        self.database = database
        self.password = password
    }

    /// Reads `database://<database>:<password>@<host>[:<port>][/<database>]`
    /// with optional `?pool=8&connect_timeout=10&statement_timeout=60&lock_wait=30&name=app`
    /// (times in seconds), and `&role=reader` to connect as a role of the
    /// database, with the role's password in the password's place.
    /// `&tls=on`, `&tls_ca=<file>` and `&tls_name=<name>` are read as the
    /// other clients read them, and set `tls`. The database may be named
    /// before the password or as the path; an administrator's URL names
    /// none (`database://<password>@<host>`), and so can name no role.
    /// Percent-encoding is decoded in the database, the password and the
    /// settings.
    public init(url: String) throws {
        func bad(_ why: String) -> DbError {
            return DbError(.invalidRequest, "invalid database URL: \(why)")
        }

        let prefix = "database://"
        guard url.hasPrefix(prefix) else {
            throw bad("it must start with database://")
        }
        var rest = String(url.dropFirst(prefix.count))
        var query = ""
        if let mark = rest.firstIndex(of: "?") {
            query = String(rest[rest.index(after: mark)...])
            rest = String(rest[..<mark])
        }
        guard let at = rest.lastIndex(of: "@") else {
            throw bad("no password before the host")
        }
        let userinfo = String(rest[..<at])
        let address = String(rest[rest.index(after: at)...])
        var user = ""
        var password = userinfo
        if let colon = userinfo.firstIndex(of: ":") {
            user = String(userinfo[..<colon])
            password = String(userinfo[userinfo.index(after: colon)...])
        }
        var hostport = address
        var path = ""
        if let slash = address.firstIndex(of: "/") {
            hostport = String(address[..<slash])
            path = String(address[address.index(after: slash)...])
        }
        var host = hostport
        var port = defaultPort
        if let colon = hostport.lastIndex(of: ":") {
            host = String(hostport[..<colon])
            let portText = String(hostport[hostport.index(after: colon)...])
            guard isDigits(portText), let number = Int(portText), number <= 65535 else {
                throw bad("the port is not a number")
            }
            port = number
        }
        guard !host.isEmpty else {
            throw bad("no host")
        }
        self.init(host: host, port: port, database: try decodeURLText(path.isEmpty ? user : path), password: try decodeURLText(password))

        var on: Bool? = nil
        var how = Tls()
        for pair in query.split(separator: "&", omittingEmptySubsequences: true) {
            guard let eq = pair.firstIndex(of: "=") else {
                throw bad("a setting without a value")
            }
            let key = String(pair[..<eq])
            let value = try decodeURLText(String(pair[pair.index(after: eq)...]))

            func seconds() throws -> Double {
                // Not NaN, not negative, and no more than a duration holds.
                guard let s = Double(value), s >= 0, s < 18_446_744_073_709_551_616.0 else {
                    throw bad("a time that is not a number of seconds")
                }
                return s
            }

            switch key {
            case "pool":
                guard isDigits(value), let size = Int(value), size > 0 else {
                    throw bad("pool must be a positive number")
                }
                poolSize = size
            case "connect_timeout":
                connectTimeout = try seconds()
            case "statement_timeout":
                statementTimeout = try seconds()
            case "lock_wait":
                lockWait = try seconds()
            case "name":
                name = value
            case "tls":
                guard value == "on" || value == "off" else {
                    throw bad("tls must be on or off")
                }
                on = value == "on"
            case "tls_ca":
                guard !value.isEmpty else {
                    throw bad("tls_ca must be a path")
                }
                how.ca = value
            case "tls_name":
                guard !value.isEmpty else {
                    throw bad("tls_name must be a name")
                }
                how.name = value
            case "role":
                guard !value.isEmpty && !database.isEmpty else {
                    throw bad("role must be the name of a role, of a database the URL names")
                }
                role = value
            default:
                throw bad("an unknown setting")
            }
        }
        // A setting that says how to verify the server is not one to drop
        // quietly: with `tls=off` beside it, the URL contradicts itself.
        let verifies = how.ca != nil || how.name != nil
        if on == false && verifies {
            throw bad("tls=off beside a setting that only TLS uses")
        }
        if on == true || verifies {
            tls = how
        }
    }

    /// What the greeting names: the database, and the role after it if
    /// the connection is a role's.
    var greetingDatabase: String {
        if let role = role {
            return "\(database)/\(role)"
        }
        return database
    }
}

private func isDigits(_ text: String) -> Bool {
    return !text.isEmpty && text.utf8.allSatisfy { $0 >= 0x30 && $0 <= 0x39 }
}

private func hexDigit(_ b: UInt8) -> UInt8? {
    if b >= 0x30 && b <= 0x39 {
        return b - 0x30
    }
    if b >= 0x61 && b <= 0x66 {
        return b - 0x61 + 10
    }
    if b >= 0x41 && b <= 0x46 {
        return b - 0x41 + 10
    }
    return nil
}

/// Percent-decoding as the server's own client does it: every `%` starts
/// an escape of two hex digits, and the result must be UTF-8.
private func decodeURLText(_ text: String) throws -> String {
    let bytes = Array(text.utf8)
    var out: [UInt8] = []
    var i = 0
    while i < bytes.count {
        if bytes[i] == 0x25 {
            guard i + 2 < bytes.count, let high = hexDigit(bytes[i + 1]), let low = hexDigit(bytes[i + 2]) else {
                throw DbError(.invalidRequest, "invalid database URL: a bad % escape")
            }
            out.append(high * 16 + low)
            i += 3
        } else {
            out.append(bytes[i])
            i += 1
        }
    }
    let decoded = String(decoding: out, as: UTF8.self)
    guard decoded.utf8.elementsEqual(out) else {
        throw DbError(.invalidRequest, "invalid database URL: an escape that is not UTF-8")
    }
    return decoded
}
