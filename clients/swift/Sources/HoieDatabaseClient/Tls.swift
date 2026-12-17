// TLS: what every system's TLS shares. The handshake itself is in
// `TlsNetwork.swift` (macOS, Apple's Network framework) and
// `TlsOpenSSL.swift` (Linux, the system's OpenSSL).
//
// The rules are the other clients': the server is verified before the
// greeting, which carries the password, is sent; TLS 1.3 and nothing
// older; and a connection that cannot be verified fails with
// `.connection`, never going on in the clear.

import Foundation

#if canImport(Glibc)
import Glibc
#elseif canImport(Darwin)
import Darwin
#endif

/// A configuration that TLS cannot be set up with, or a file it names
/// that cannot be read.
func tlsSetupError(_ what: String) -> DbError {
    return DbError(.connection, "TLS cannot be set up: \(what)")
}

/// A handshake that failed, after the connection was made.
func tlsHandshakeError(_ address: String, _ why: String) -> DbError {
    return DbError(.connection, "the TLS handshake with the database at \(address) failed: \(why)")
}

/// What a handshake that the server ended adds: a server that does not
/// serve TLS takes the handshake for a frame too large to be a greeting,
/// and closes.
let notServingTls = "the server closed the connection, as one that does not serve TLS does"

/// Where systems keep the certificate authorities they trust, as one file
/// of PEM certificates: Debian and Ubuntu, Fedora and RHEL, openSUSE,
/// Alpine and macOS, FreeBSD. The Rust client's list.
let systemBundles = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
    "/usr/local/share/certs/ca-root-nss.crt",
]

/// The file of the authorities the system trusts: `SSL_CERT_FILE` if that
/// is set, else the first of `systemBundles` there is.
func systemBundle() throws -> String {
    if let named = ProcessInfo.processInfo.environment["SSL_CERT_FILE"], !named.isEmpty {
        return named
    }
    for path in systemBundles {
        var directory: ObjCBool = false
        if FileManager.default.fileExists(atPath: path, isDirectory: &directory) && !directory.boolValue {
            return path
        }
    }
    throw tlsSetupError("this system keeps its certificate authorities in none of the usual files: name the file in SSL_CERT_FILE, or give the server's authority with tls_ca")
}

/// The certificates of a PEM text, each as its DER bytes, in the order
/// they come. Whatever else the text holds (a key, comments) is passed
/// over.
func pemCertificates(in text: String) -> [[UInt8]]? {
    let begin = "-----BEGIN CERTIFICATE-----"
    let end = "-----END CERTIFICATE-----"
    var found: [[UInt8]] = []
    var rest = Substring(text)
    while let start = rest.range(of: begin) {
        let after = rest[start.upperBound...]
        guard let stop = after.range(of: end) else {
            return nil
        }
        let body = String(after[..<stop.lowerBound])
        guard let der = Data(base64Encoded: body, options: .ignoreUnknownCharacters), !der.isEmpty else {
            return nil
        }
        found.append([UInt8](der))
        rest = after[stop.upperBound...]
    }
    return found
}

/// The certificates of a PEM file: at least one, or an error that names
/// the file.
func pemCertificates(file path: String) throws -> [[UInt8]] {
    let data: Data
    do {
        data = try Data(contentsOf: URL(fileURLWithPath: path))
    } catch {
        throw tlsSetupError("\(path): \(error.localizedDescription)")
    }
    guard let found = pemCertificates(in: String(decoding: data, as: UTF8.self)) else {
        throw tlsSetupError("\(path): a certificate in it is not PEM")
    }
    if found.isEmpty {
        throw tlsSetupError("\(path) holds no certificate")
    }
    return found
}

/// The name the server's certificate must be for: `tls.name`, or the
/// host connected to, without the brackets of an IPv6 address.
func certificateName(_ tls: Tls, host: String) throws -> String {
    var name = tls.name ?? host
    if name.hasPrefix("[") && name.hasSuffix("]") && name.count >= 2 {
        name = String(name.dropFirst().dropLast())
    }
    if name.isEmpty || name.utf8.contains(0) {
        throw tlsSetupError("\(String(reflecting: name)) is not a name a certificate can be for")
    }
    return name
}

/// Whether `name` is an IPv4 or IPv6 address, which a certificate names
/// apart from host names and which is sent in no handshake.
func isAddress(_ name: String) -> Bool {
    var buffer = [UInt8](repeating: 0, count: 16)
    return inet_pton(AF_INET, name, &buffer) == 1 || inet_pton(AF_INET6, name, &buffer) == 1
}

/// A stream under TLS to the server of `config`, verified as `tls` says:
/// the greeting may go once this returns.
func openTls(_ config: Config, _ tls: Tls, host: String, deadline: Double) throws -> any ByteStream {
    let name = try certificateName(tls, host: host)
    #if canImport(Network)
    return try NetworkStream.open(host: host, port: config.port, tls: tls, name: name, address: config.address, deadline: deadline)
    #elseif canImport(CHoieOpenSSL)
    // The files are read before anything is sent, so that a fault in one
    // is told as that, whether or not the server can be reached.
    switch tls.trust {
    case .system:
        _ = try systemBundle()
    case .authority(let path), .certificate(let path):
        _ = try pemCertificates(file: path)
    }
    let socket = try openSocket(config, host: host, deadline: deadline)
    do {
        return try OpenSSLStream(socket, tls, name: name, address: config.address, deadline: deadline)
    } catch {
        socket.shutDown()
        throw error
    }
    #else
    throw tlsSetupError("this client has no TLS on this system")
    #endif
}
