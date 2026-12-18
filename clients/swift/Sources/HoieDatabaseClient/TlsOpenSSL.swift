// TLS on Linux, through the system's OpenSSL (the `CHoieOpenSSL` module
// of this package, which `libssl-dev` gives the headers of).
//
// OpenSSL reads and writes through two memory buffers, not the socket:
// the bytes it writes are sent, and the bytes received are handed to it,
// by `Socket`, whose waits keep their deadlines and whose writes never
// raise SIGPIPE.

#if !canImport(Network) && canImport(CHoieOpenSSL)
import CHoieOpenSSL
import Foundation

/// What OpenSSL says went wrong, its queue of errors emptied.
private func openSSLErrors() -> String {
    var reasons: [String] = []
    while true {
        let code = ERR_get_error()
        if code == 0 {
            break
        }
        let size = 256
        var buffer = [CChar](repeating: 0, count: size)
        ERR_error_string_n(code, &buffer, size)
        reasons.append(String(cString: buffer))
    }
    return reasons.joined(separator: "; ")
}

/// Whether the certificate `der` is signed by its own key, as OpenSSL
/// checks a signature.
func signedByItsOwnKey(_ der: [UInt8]) -> Bool {
    return der.withUnsafeBufferPointer { buffer in
        hoie_signs_itself(buffer.baseAddress, buffer.count) == 1
    }
}

/// The SHA-256 of `bytes`, as OpenSSL makes it; empty if it cannot.
func sha256(_ bytes: [UInt8]) -> [UInt8] {
    var digest = [UInt8](repeating: 0, count: 32)
    let made = bytes.withUnsafeBufferPointer { input in
        digest.withUnsafeMutableBufferPointer { output in
            hoie_sha256(input.baseAddress, input.count, output.baseAddress)
        }
    }
    return made == 1 ? digest : []
}

/// A connection under TLS, over a socket.
final class OpenSSLStream: ByteStream {
    private let socket: Socket
    private var ssl: OpaquePointer?
    /// What is received, for OpenSSL to read: owned by `ssl`.
    private let input: OpaquePointer
    /// What OpenSSL wrote, to be sent: owned by `ssl`.
    private let output: OpaquePointer
    /// For `tls_cert`: the certificate the server's must be, and its file.
    private let exact: (der: [UInt8], path: String)?

    /// Makes the handshake over `socket`, and verifies the server as `tls`
    /// says, `name` being what its certificate must be for. Throws
    /// `.connection` if anything fails; the socket is then the caller's
    /// to close.
    init(_ socket: Socket, _ tls: Tls, name: String, address: String, deadline: Double) throws {
        self.socket = socket
        guard let method = TLS_client_method(), let context = SSL_CTX_new(method) else {
            throw tlsSetupError("OpenSSL cannot be started: \(openSSLErrors())")
        }
        // Each connection holds a reference of its own to the context.
        defer {
            SSL_CTX_free(context)
        }
        guard hoie_tls13_only(context) == 1 else {
            throw tlsSetupError("this OpenSSL has no TLS 1.3: \(openSSLErrors())")
        }
        var exact: (der: [UInt8], path: String)? = nil
        var authorities: [[UInt8]] = []
        switch tls.trust {
        case .system:
            let bundle = try systemBundle()
            guard SSL_CTX_load_verify_locations(context, bundle, nil) == 1 else {
                throw tlsSetupError("\(bundle) holds no usable certificate authority: \(openSSLErrors())")
            }
            SSL_CTX_set_verify(context, SSL_VERIFY_PEER, nil)
        case .authority(let path):
            // The file's own faults, worded as the other clients word them.
            authorities = try pemCertificates(file: path)
            guard SSL_CTX_load_verify_locations(context, path, nil) == 1 else {
                throw tlsSetupError("\(path): \(openSSLErrors())")
            }
            // An intermediate authority of the file is trusted as itself,
            // without the root it was issued by.
            guard hoie_trust_each_authority(context) == 1 else {
                throw tlsSetupError("OpenSSL cannot be set up: \(openSSLErrors())")
            }
            SSL_CTX_set_verify(context, SSL_VERIFY_PEER, nil)
        case .certificate(let path):
            // No authority and no name: the certificate is compared, byte
            // for byte, once the handshake has proved that the server
            // holds its key.
            exact = (der: try pemCertificates(file: path)[0], path: path)
            SSL_CTX_set_verify(context, SSL_VERIFY_NONE, nil)
        }
        guard let ssl = SSL_new(context) else {
            throw tlsSetupError("OpenSSL made no connection: \(openSSLErrors())")
        }
        guard let input = BIO_new(BIO_s_mem()) else {
            SSL_free(ssl)
            throw tlsSetupError("OpenSSL made no buffer: \(openSSLErrors())")
        }
        guard let output = BIO_new(BIO_s_mem()) else {
            BIO_free(input)
            SSL_free(ssl)
            throw tlsSetupError("OpenSSL made no buffer: \(openSSLErrors())")
        }
        SSL_set_bio(ssl, input, output)
        self.ssl = ssl
        self.input = input
        self.output = output
        self.exact = exact

        let address_ = isAddress(name)
        if exact == nil {
            let named: Int32 = address_ ? X509_VERIFY_PARAM_set1_ip_asc(SSL_get0_param(ssl), name) : SSL_set1_host(ssl, name)
            guard named == 1 else {
                throw tlsSetupError("\(String(reflecting: name)) is not a name a certificate can be for")
            }
            hoie_names_as_the_others(ssl)
        }
        // An address is sent in no handshake; a name is, for a server
        // that answers for several.
        if !address_ {
            _ = hoie_set_server_name(ssl, name)
        }
        try handshake(address: address, deadline: deadline)
        if exact == nil {
            let chain = verifiedChain()
            // OpenSSL, trusting each certificate of the file as itself,
            // also takes the server's own for an authority when the file
            // holds it, whatever key signed it and whatever names it
            // constrains.
            if case .authority = tls.trust, !endsAtAnAuthority(chain, authorities) {
                throw tlsHandshakeError(address, notIssuedByTheFile)
            }
            // And with either authorities, what the Rust client refuses
            // and OpenSSL takes: Server Gated Cryptography for serving
            // TLS, a server's certificate that is an authority's, other
            // signatures and keys, critical extensions it does not read.
            if let why = chainRefusal(chain) {
                throw tlsHandshakeError(address, "the server's certificate was refused: \(why)")
            }
        }
        if let exact = exact, !hasExactly(exact.der) {
            throw tlsHandshakeError(address, "the server's certificate is not the one in \(exact.path)")
        }
    }

    private func handshake(address: String, deadline: Double) throws {
        guard let ssl = ssl else {
            throw tlsHandshakeError(address, "the connection is closed")
        }
        while true {
            ERR_clear_error()
            let result = SSL_connect(ssl)
            let reason = SSL_get_error(ssl, result)
            let refused = result != 1 && reason != SSL_ERROR_WANT_READ && reason != SSL_ERROR_WANT_WRITE ? failure(ssl) : nil
            do {
                // What OpenSSL wrote goes out, an alert included.
                try flush(deadline)
                if result == 1 {
                    return
                }
                if let refused = refused {
                    throw tlsHandshakeError(address, refused)
                }
                if reason == SSL_ERROR_WANT_READ, try !fill(deadline) {
                    throw tlsHandshakeError(address, notServingTls)
                }
            } catch is TransportTimeout {
                throw tlsHandshakeError(address, "no answer in time")
            } catch let failure as SocketError {
                // Reset, or written to after it closed: the same as a
                // close, for a server that took the handshake for a frame.
                throw tlsHandshakeError(address, "\(failure.message): \(notServingTls)")
            }
        }
    }

    /// Why the handshake failed: the server's certificate, or what else
    /// OpenSSL says.
    private func failure(_ ssl: OpaquePointer) -> String {
        let queued = openSSLErrors()
        if exact == nil {
            let verified = SSL_get_verify_result(ssl)
            if verified != Int(X509_V_OK) {
                return "the server's certificate was refused: \(String(cString: X509_verify_cert_error_string(verified)))"
            }
        }
        return queued.isEmpty ? "OpenSSL gave no reason" : queued
    }

    /// Whether the server's certificate is, byte for byte, `der`.
    private func hasExactly(_ der: [UInt8]) -> Bool {
        guard let ssl = ssl, let peer = hoie_peer_certificate(ssl) else {
            return false
        }
        defer {
            X509_free(peer)
        }
        return derOf(peer) == der
    }

    /// The chain OpenSSL verified, the server's certificate first, each as
    /// DER; empty if it cannot be read.
    private func verifiedChain() -> [[UInt8]] {
        guard let ssl = ssl else {
            return []
        }
        var chain: [[UInt8]] = []
        for index in 0..<hoie_verified_chain_length(ssl) {
            guard let certificate = hoie_verified_chain_at(ssl, index), let der = derOf(certificate) else {
                return []
            }
            chain.append(der)
        }
        return chain
    }

    /// `certificate` as DER; nil if OpenSSL cannot write it.
    private func derOf(_ certificate: OpaquePointer) -> [UInt8]? {
        let length = i2d_X509(certificate, nil)
        guard length > 0 else {
            return nil
        }
        var bytes = [UInt8](repeating: 0, count: Int(length))
        let written: Int32 = bytes.withUnsafeMutableBufferPointer { buffer -> Int32 in
            var cursor = buffer.baseAddress
            return i2d_X509(certificate, &cursor)
        }
        return written == length ? bytes : nil
    }

    /// Sends what OpenSSL has written.
    private func flush(_ deadline: Double) throws {
        var buffer = [UInt8](repeating: 0, count: 16 * 1024)
        while BIO_ctrl_pending(output) > 0 {
            let n: Int32 = buffer.withUnsafeMutableBytes { raw -> Int32 in
                return BIO_read(output, raw.baseAddress, Int32(raw.count))
            }
            if n <= 0 {
                break
            }
            try socket.sendAll(Array(buffer[0..<Int(n)]), deadline: deadline)
        }
    }

    /// Hands OpenSSL what the server sent next. False when the server has
    /// closed the connection.
    private func fill(_ deadline: Double) throws -> Bool {
        let bytes = try socket.receive(17 * 1024, deadline: deadline)
        if bytes.isEmpty {
            return false
        }
        let n: Int32 = bytes.withUnsafeBytes { raw -> Int32 in
            return BIO_write(input, raw.baseAddress, Int32(raw.count))
        }
        if n != Int32(bytes.count) {
            throw SocketError(message: "OpenSSL took \(n) of \(bytes.count) bytes")
        }
        return true
    }

    func sendAll(_ bytes: [UInt8], deadline: Double) throws {
        guard let ssl = ssl else {
            throw SocketError(message: "the connection is closed")
        }
        var at = 0
        while at < bytes.count {
            ERR_clear_error()
            let piece = Swift.min(bytes.count - at, 1 << 30)
            let n: Int32 = bytes.withUnsafeBytes { raw -> Int32 in
                return SSL_write(ssl, raw.baseAddress!.advanced(by: at), Int32(piece))
            }
            if n > 0 {
                at += Int(n)
                try flush(deadline)
                continue
            }
            let reason = SSL_get_error(ssl, n)
            if reason == SSL_ERROR_WANT_WRITE {
                try flush(deadline)
                continue
            }
            if reason == SSL_ERROR_WANT_READ {
                try flush(deadline)
                if try !fill(deadline) {
                    throw SocketError(message: "the server closed the connection")
                }
                continue
            }
            throw SocketError(message: "TLS: \(failure(ssl))")
        }
        try flush(deadline)
    }

    func receive(_ count: Int, deadline: Double) throws -> [UInt8] {
        guard let ssl = ssl else {
            throw SocketError(message: "the connection is closed")
        }
        var buffer = [UInt8](repeating: 0, count: Swift.max(1, Swift.min(count, 1 << 30)))
        while true {
            ERR_clear_error()
            let n: Int32 = buffer.withUnsafeMutableBytes { raw -> Int32 in
                return SSL_read(ssl, raw.baseAddress, Int32(raw.count))
            }
            if n > 0 {
                return Array(buffer[0..<Int(n)])
            }
            let reason = SSL_get_error(ssl, n)
            if reason == SSL_ERROR_WANT_READ {
                // A message of the protocol itself (a key update) may want
                // an answer before more comes.
                try flush(deadline)
                if try !fill(deadline) {
                    return []
                }
                continue
            }
            if reason == SSL_ERROR_WANT_WRITE {
                try flush(deadline)
                continue
            }
            if reason == SSL_ERROR_ZERO_RETURN {
                return []
            }
            throw SocketError(message: "TLS: \(failure(ssl))")
        }
    }

    func shutDown() {
        socket.shutDown()
        if let ssl = ssl {
            SSL_free(ssl)
            self.ssl = nil
        }
    }

    deinit {
        shutDown()
    }
}
#endif
