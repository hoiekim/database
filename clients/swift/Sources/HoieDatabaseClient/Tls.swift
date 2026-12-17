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

/// The bytes of `name` if it is an IPv4 address (4) or an IPv6 address
/// (16), as a certificate holds them; nil if it is a host name.
func addressBytes(_ name: String) -> [UInt8]? {
    var buffer = [UInt8](repeating: 0, count: 16)
    if inet_pton(AF_INET, name, &buffer) == 1 {
        return Array(buffer[0..<4])
    }
    if inet_pton(AF_INET6, name, &buffer) == 1 {
        return buffer
    }
    return nil
}

/// Whether `name` is an IPv4 or IPv6 address, which a certificate names
/// apart from host names and which is sent in no handshake.
func isAddress(_ name: String) -> Bool {
    return addressBytes(name) != nil
}

// The server's own certificate, read as the Rust client's verifier
// (webpki) reads it where the system's TLS does not: for the names it is
// for and what it may be used for. Only these few parts of DER are read.

/// One element of DER: its tag and its contents.
struct DerElement {
    let tag: UInt8
    let content: ArraySlice<UInt8>
}

/// The elements of `bytes`, one after another; nil if they are not DER.
/// Tags are of one byte, as every tag read here is.
func derElements(_ bytes: ArraySlice<UInt8>) -> [DerElement]? {
    var found: [DerElement] = []
    var at = bytes.startIndex
    while at < bytes.endIndex {
        let tag = bytes[at]
        at += 1
        guard at < bytes.endIndex else {
            return nil
        }
        var length = Int(bytes[at])
        at += 1
        if length >= 0x80 {
            let count = length & 0x7f
            guard count >= 1 && count <= 4 && bytes.endIndex - at >= count else {
                return nil
            }
            length = 0
            for _ in 0..<count {
                length = length << 8 | Int(bytes[at])
                at += 1
            }
        }
        guard length <= bytes.endIndex - at else {
            return nil
        }
        found.append(DerElement(tag: tag, content: bytes[at..<(at + length)]))
        at += length
    }
    return found
}

/// The one SEQUENCE that `bytes` holds, as its elements.
private func derSequence(_ bytes: ArraySlice<UInt8>) -> [DerElement]? {
    guard let outer = derElements(bytes), outer.count == 1, outer[0].tag == 0x30 else {
        return nil
    }
    return derElements(outer[0].content)
}

/// The identifiers (OIDs, their bytes) of the extensions read here.
private let subjectAltNameId: [UInt8] = [0x55, 0x1d, 0x11]
private let extendedKeyUsageId: [UInt8] = [0x55, 0x1d, 0x25]
private let serverAuthId: [UInt8] = [0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]
private let nameConstraintsId: [UInt8] = [0x55, 0x1d, 0x1e]

/// The extensions of a certificate, each as its identifier and the
/// contents of its value; nil if the certificate cannot be read.
private func certificateExtensions(_ der: [UInt8]) -> [(id: ArraySlice<UInt8>, value: ArraySlice<UInt8>)]? {
    guard let certificate = derSequence(der[...]), let tbs = certificate.first, tbs.tag == 0x30,
          let fields = derElements(tbs.content) else {
        return nil
    }
    // [3], after every other field of the certificate, and optional.
    guard let wrapped = fields.first(where: { $0.tag == 0xa3 }) else {
        return []
    }
    guard let list = derSequence(wrapped.content) else {
        return nil
    }
    var found: [(id: ArraySlice<UInt8>, value: ArraySlice<UInt8>)] = []
    for item in list {
        // The identifier, whether it is critical, and the value.
        guard item.tag == 0x30, let parts = derElements(item.content), parts.count >= 2,
              parts[0].tag == 0x06, let value = parts.last, value.tag == 0x04 else {
            return nil
        }
        found.append((id: parts[0].content, value: value.content))
    }
    return found
}

/// Whether a certificate with `extensions` may serve TLS by what it says
/// it may be used for, as the Rust client reads it: it says nothing of
/// that, or it lists serving TLS among its uses (a list of none, or of
/// any use alone, does not); nil if that cannot be read.
private func mayServeTls(_ extensions: [(id: ArraySlice<UInt8>, value: ArraySlice<UInt8>)]) -> Bool? {
    guard let usage = extensions.first(where: { $0.id.elementsEqual(extendedKeyUsageId) }) else {
        return true
    }
    guard let purposes = derSequence(usage.value) else {
        return nil
    }
    return purposes.contains(where: { $0.tag == 0x06 && $0.content.elementsEqual(serverAuthId) })
}

/// Why a chain verified to the authorities of `tls_ca` (each certificate
/// as DER, the server's first, the authority of the file it ends at
/// last) is refused for what an authority between those two may be used
/// for, or nil: each that says what it may be used for must list serving
/// TLS, as the Rust client reads them. The server's own is read by
/// `certificateRefusal`; the file's own, as by the Rust client, is not
/// read.
func authoritiesRefusal(_ chain: [[UInt8]]) -> String? {
    guard chain.count > 2 else {
        return nil
    }
    for der in chain[1..<(chain.count - 1)] {
        guard let extensions = certificateExtensions(der), let usable = mayServeTls(extensions) else {
            return "an authority the server's certificate was issued by cannot be read"
        }
        if !usable {
            return "an authority the server's certificate was issued by is not one for serving TLS"
        }
    }
    return nil
}

/// Whether the DNS name `pattern` of a certificate covers `name`, both
/// already in lower case: the same name, or `*.` and a name of at least
/// two labels standing for the leftmost label of `name`.
private func dnsNameCovers(_ pattern: String, _ name: String) -> Bool {
    if pattern == name {
        return true
    }
    guard pattern.hasPrefix("*.") else {
        return false
    }
    let parent = pattern.dropFirst(2)
    guard parent.contains("."), !parent.contains("*"), let dot = name.firstIndex(of: ".") else {
        return false
    }
    return dot > name.startIndex && name[name.index(after: dot)...] == parent
}

/// Why the server's certificate `der` is not one to serve TLS for `name`
/// with, or nil if it is: it must be for that name (a host name among its
/// DNS names, an address among its IP addresses; the subject's common
/// name is not read), and if it says what it may be used for, serving
/// TLS must be among those uses. The authority and the dates are
/// checked apart.
func certificateRefusal(_ der: [UInt8], name: String) -> String? {
    let unreadable = "the server's certificate cannot be read"
    guard let extensions = certificateExtensions(der), let usable = mayServeTls(extensions) else {
        return unreadable
    }
    if !usable {
        return "the server's certificate is not one for serving TLS"
    }
    var names: [DerElement] = []
    if let alternative = extensions.first(where: { $0.id.elementsEqual(subjectAltNameId) }) {
        guard let general = derSequence(alternative.value) else {
            return unreadable
        }
        names = general
    }
    let covered: Bool
    if let address = addressBytes(name) {
        // [7], an IP address: 4 bytes or 16.
        covered = names.contains { $0.tag == 0x87 && $0.content.elementsEqual(address) }
    } else {
        // [2], a DNS name, in ASCII; neither side's final dot counts.
        func plain(_ text: String) -> String {
            let lower = text.lowercased()
            return lower.hasSuffix(".") ? String(lower.dropLast()) : lower
        }
        let wanted = plain(name)
        covered = names.contains { $0.tag == 0x82 && dnsNameCovers(plain(String(decoding: $0.content, as: UTF8.self)), wanted) }
    }
    return covered ? nil : "the server's certificate is not for \(name)"
}

/// Why a chain that does not end at an authority of `tls_ca` is refused.
let notIssuedByTheFile = "the server's certificate was refused: no authority of the tls_ca file issued it"

/// Whether a chain the system's TLS verified to the authorities of
/// `tls_ca` (each certificate as DER, the server's first) ends as the
/// Rust client's chains do: at a certificate of the file that issued the
/// one below it, or at the server's own where the file holds it and it
/// issued itself. The system's TLS, trusting each certificate of the file
/// as itself, also ends a chain at the server's certificate when the file
/// holds it though another key signed it, and that vouches for nothing.
/// Nor does it hold the server's certificate to the names its own
/// constraints permit, as the Rust client does where that certificate is
/// its own authority: one that carries constraints on names is refused
/// so.
func endsAtAnAuthority(_ chain: [[UInt8]], _ authorities: [[UInt8]]) -> Bool {
    guard let end = chain.last, authorities.contains(end) else {
        return false
    }
    return chain.count > 1 || (issuedItself(end) && carriesNoNameConstraints(end))
}

/// Whether the certificate `der` issued itself, as the Rust client takes
/// a certificate of `tls_ca` to: it names itself as its issuer, and its
/// own key signed it.
func issuedItself(_ der: [UInt8]) -> Bool {
    return namesItselfAsIssuer(der) && signedByItsOwnKey(der)
}

/// Whether the certificate `der` can be read and has no extension of
/// constraints on names.
func carriesNoNameConstraints(_ der: [UInt8]) -> Bool {
    guard let extensions = certificateExtensions(der) else {
        return false
    }
    return !extensions.contains { $0.id.elementsEqual(nameConstraintsId) }
}

#if !canImport(Network) && !canImport(CHoieOpenSSL)
/// With no TLS on this system, no signature is checked.
func signedByItsOwnKey(_ der: [UInt8]) -> Bool {
    return false
}
#endif

/// The algorithms of the signatures this client checks itself, on macOS:
/// ECDSA and RSA (PKCS #1 v1.5), with SHA-256, SHA-384 or SHA-512.
enum SignatureAlgorithm: Equatable {
    case ecdsaSha256, ecdsaSha384, ecdsaSha512
    case rsaSha256, rsaSha384, rsaSha512
}

/// The algorithm of the identifier (an AlgorithmIdentifier's contents),
/// nil if it is none of `SignatureAlgorithm`'s or has parameters it
/// should not.
private func signatureAlgorithm(_ identifier: ArraySlice<UInt8>) -> SignatureAlgorithm? {
    guard let parts = derElements(identifier), let oid = parts.first, oid.tag == 0x06 else {
        return nil
    }
    let id = Array(oid.content)
    // ecdsa-with-SHA256, -SHA384, -SHA512: 1.2.840.10045.4.3.2 to .4,
    // with no parameters.
    let ecdsa: [UInt8] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03]
    if id.count == 8 && id.starts(with: ecdsa) && parts.count == 1 {
        switch id[7] {
        case 2:
            return .ecdsaSha256
        case 3:
            return .ecdsaSha384
        case 4:
            return .ecdsaSha512
        default:
            return nil
        }
    }
    // sha256WithRSAEncryption, sha384-, sha512-: 1.2.840.113549.1.1.11 to
    // .13, with parameters of NULL or none.
    let rsa: [UInt8] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01]
    let noParameters = parts.count == 1 || (parts.count == 2 && parts[1].tag == 0x05 && parts[1].content.isEmpty)
    if id.count == 9 && id.starts(with: rsa) && noParameters {
        switch id[8] {
        case 11:
            return .rsaSha256
        case 12:
            return .rsaSha384
        case 13:
            return .rsaSha512
        default:
            return nil
        }
    }
    return nil
}

/// The parts of the certificate `der` that its signature is checked by:
/// what is signed, whole as DER (its tag and length too); the algorithm,
/// nil where it is none of `SignatureAlgorithm`'s; and the signature's
/// bytes. Nil if the certificate cannot be read, or names one algorithm
/// inside what is signed and another outside it.
func signedParts(_ der: [UInt8]) -> (signed: ArraySlice<UInt8>, algorithm: SignatureAlgorithm?, signature: ArraySlice<UInt8>)? {
    guard let outer = derElements(der[...]), outer.count == 1, outer[0].tag == 0x30,
          let parts = derElements(outer[0].content), parts.count == 3,
          parts[0].tag == 0x30, parts[1].tag == 0x30, parts[2].tag == 0x03,
          parts[2].content.first == 0, let fields = derElements(parts[0].content) else {
        return nil
    }
    // Inside: the version, [0], is optional; then the serial number and
    // the algorithm again.
    let inside = fields.first?.tag == 0xa0 ? Array(fields.dropFirst()) : fields
    guard inside.count >= 2, inside[1].tag == 0x30, inside[1].content.elementsEqual(parts[1].content) else {
        return nil
    }
    // The elements are slices of `der`, at its own indices: what is
    // signed starts where the certificate's contents do.
    let signed = der[outer[0].content.startIndex..<parts[0].content.endIndex]
    return (signed: signed, algorithm: signatureAlgorithm(parts[1].content), signature: parts[2].content.dropFirst())
}

/// Whether the certificate `der` names itself as its issuer: its issuer
/// and its subject are the same, byte for byte.
func namesItselfAsIssuer(_ der: [UInt8]) -> Bool {
    guard let certificate = derSequence(der[...]), let tbs = certificate.first, tbs.tag == 0x30,
          let all = derElements(tbs.content) else {
        return false
    }
    // The version, [0], is optional; then the serial number, the
    // signature's algorithm, the issuer, the dates and the subject.
    let fields = all.first?.tag == 0xa0 ? Array(all.dropFirst()) : all
    guard fields.count >= 5, fields[2].tag == 0x30, fields[4].tag == 0x30 else {
        return false
    }
    return fields[2].content.elementsEqual(fields[4].content)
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
