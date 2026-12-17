// TLS on macOS, through Apple's Network framework: the system's own TLS,
// with nothing to install. The connection is the framework's, not a
// `Socket`; each wait on it keeps its deadline as a socket's does.

#if canImport(Network)
import CommonCrypto
import Foundation
import Network
import Security

/// A value set on the framework's queue and read on the caller's, under
/// its lock.
private final class Box<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T?

    /// Sets the value, unless one was set before.
    func set(_ new: T) {
        lock.lock()
        if value == nil {
            value = new
        }
        lock.unlock()
    }

    func get() -> T? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

private func until(_ deadline: Double) -> DispatchTime {
    return DispatchTime.now() + Swift.max(0, deadline - monotonicSeconds())
}

/// Why the server's certificate is refused, or nil if it is taken.
///
/// With the system's authorities, the system's own policy for a TLS
/// server verifies the chain, name included. With authorities of
/// `tls_ca`, the chain is verified to them as X.509 alone (signatures,
/// dates, constraints) and the name is read from the certificate as the
/// other clients read it: the system's policy for a TLS server adds rules
/// of its own, such as a certificate valid for no more than 825 days,
/// which a private authority's certificate need not follow. Either way
/// the chain verified is then held to the Rust client's rules that the
/// system does not hold (`chainRefusal`).
private func refusal(_ trust: SecTrust, name: String, anchors: [SecCertificate], exact: (der: Data, path: String)?) -> String? {
    guard SecTrustGetCertificateCount(trust) > 0, let leaf = SecTrustGetCertificateAtIndex(trust, 0) else {
        return "the server showed no certificate"
    }
    let shown = SecCertificateCopyData(leaf) as Data
    if let exact = exact {
        return shown == exact.der ? nil : "the server's certificate is not the one in \(exact.path)"
    }
    if anchors.isEmpty {
        _ = SecTrustSetPolicies(trust, SecPolicyCreateSSL(true, name as CFString))
    } else {
        // The server's own certificate, where the file holds it, is no
        // authority unless it issued itself: left among the anchors, the
        // system's TLS may end the chain at it rather than at the
        // authority of the file above it, and that chain is refused
        // below, where the Rust client takes the longer one.
        let authorities = anchors.filter { anchor in
            let der = SecCertificateCopyData(anchor) as Data
            return der != shown || issuedItself([UInt8](der))
        }
        if authorities.isEmpty {
            return notIssuedByTheFile
        }
        _ = SecTrustSetPolicies(trust, SecPolicyCreateBasicX509())
        _ = SecTrustSetAnchorCertificates(trust, authorities as CFArray)
        _ = SecTrustSetAnchorCertificatesOnly(trust, true)
    }
    var error: CFError? = nil
    if !SecTrustEvaluateWithError(trust, &error) {
        let why = error.map { CFErrorCopyDescription($0) as String } ?? "it is not trusted"
        return "the server's certificate was refused: \(why)"
    }
    // The chain as evaluated, the anchor it ends at included.
    var chain: [[UInt8]] = []
    for index in 0..<SecTrustGetCertificateCount(trust) {
        guard let certificate = SecTrustGetCertificateAtIndex(trust, index) else {
            return "the server's certificate was refused: the chain verified cannot be read"
        }
        chain.append([UInt8](SecCertificateCopyData(certificate) as Data))
    }
    if !anchors.isEmpty {
        // One that ends at the server's own certificate, the file holding
        // it, vouches for nothing. Taken out of the anchors above, it can
        // no longer end one; this is kept as the check of that, whatever
        // the system does.
        if !endsAtAnAuthority(chain, anchors.map { [UInt8](SecCertificateCopyData($0) as Data) }) {
            return notIssuedByTheFile
        }
        if let why = certificateRefusal([UInt8](shown), name: name) {
            return why
        }
    }
    // Neither policy holds every rule of the Rust client: the one for a
    // TLS server takes Server Gated Cryptography or any use for serving
    // TLS, the one for X.509 alone asks no certificate its uses, and
    // both take signatures and keys that client does not.
    if let why = chainRefusal(chain) {
        return "the server's certificate was refused: \(why)"
    }
    return nil
}

/// The algorithm of the Security framework that checks a signature of
/// `algorithm`.
private func secKeyAlgorithm(_ algorithm: SignatureAlgorithm) -> SecKeyAlgorithm {
    switch algorithm {
    case .ecdsaSha256:
        return .ecdsaSignatureMessageX962SHA256
    case .ecdsaSha384:
        return .ecdsaSignatureMessageX962SHA384
    case .ecdsaSha512:
        return .ecdsaSignatureMessageX962SHA512
    case .rsaSha256:
        return .rsaSignatureMessagePKCS1v15SHA256
    case .rsaSha384:
        return .rsaSignatureMessagePKCS1v15SHA384
    case .rsaSha512:
        return .rsaSignatureMessagePKCS1v15SHA512
    }
}

/// The SHA-256 of `bytes`, as CommonCrypto (part of the system's own
/// library) makes it.
func sha256(_ bytes: [UInt8]) -> [UInt8] {
    var digest = [UInt8](repeating: 0, count: Int(CC_SHA256_DIGEST_LENGTH))
    bytes.withUnsafeBytes { input in
        digest.withUnsafeMutableBufferPointer { output in
            _ = CC_SHA256(input.baseAddress, CC_LONG(input.count), output.baseAddress)
        }
    }
    return digest
}

/// Whether the certificate `der` is signed by its own key. The system's
/// TLS, trusting each certificate of `tls_ca` as itself, does not check
/// that signature, so it is checked here: with ECDSA or RSA (PKCS #1
/// v1.5) and SHA-256, SHA-384 or SHA-512. A certificate signed any other
/// way is taken as not signed by its key, refused rather than trusted.
func signedByItsOwnKey(_ der: [UInt8]) -> Bool {
    guard let parts = signedParts(der), let algorithm = parts.algorithm.map(secKeyAlgorithm),
          let certificate = SecCertificateCreateWithData(nil, Data(der) as CFData),
          let key = SecCertificateCopyKey(certificate),
          SecKeyIsAlgorithmSupported(key, .verify, algorithm) else {
        return false
    }
    return SecKeyVerifySignature(key, algorithm, Data(parts.signed) as CFData, Data(parts.signature) as CFData, nil)
}

/// A connection under TLS through the Network framework.
final class NetworkStream: ByteStream {
    private let connection: NWConnection

    private init(_ connection: NWConnection) {
        self.connection = connection
    }

    /// Connects to `host`, makes the handshake, and verifies the server as
    /// `tls` says, `name` being what its certificate must be for. Throws
    /// `.connection` if anything fails.
    static func open(host: String, port: Int, tls: Tls, name: String, address: String, deadline: Double) throws -> NetworkStream {
        // The files are read before anything is sent.
        var anchors: [SecCertificate] = []
        var exact: (der: Data, path: String)? = nil
        switch tls.trust {
        case .system:
            break
        case .authority(let path):
            for der in try pemCertificates(file: path) {
                guard let certificate = SecCertificateCreateWithData(nil, Data(der) as CFData) else {
                    throw tlsSetupError("\(path): a certificate in it cannot be read")
                }
                anchors.append(certificate)
            }
        case .certificate(let path):
            exact = (der: Data(try pemCertificates(file: path)[0]), path: path)
        }
        guard let portNumber = UInt16(exactly: port).flatMap({ NWEndpoint.Port(rawValue: $0) }) else {
            throw DbError(.connection, "cannot reach the database at \(address): no such port")
        }
        let queue = DispatchQueue(label: "hoie-database.tls")
        let refused = Box<String>()
        let options = NWProtocolTLS.Options()
        let security = options.securityProtocolOptions
        sec_protocol_options_set_min_tls_protocol_version(security, .TLSv13)
        if !isAddress(name) {
            sec_protocol_options_set_tls_server_name(security, name)
        }
        let anchorsTaken = anchors
        let exactly = exact
        sec_protocol_options_set_verify_block(security, { _, trust, complete in
            let secTrust = sec_trust_copy_ref(trust).takeRetainedValue()
            if let why = refusal(secTrust, name: name, anchors: anchorsTaken, exact: exactly) {
                refused.set(why)
                complete(false)
            } else {
                complete(true)
            }
        }, queue)
        let tcp = NWProtocolTCP.Options()
        // Requests are small and each waits for its answer: never delay
        // one to batch it with the next.
        tcp.noDelay = true
        var bare = host
        if bare.hasPrefix("[") && bare.hasSuffix("]") && bare.count >= 2 {
            bare = String(bare.dropFirst().dropLast())
        }
        let connection = NWConnection(host: NWEndpoint.Host(bare), port: portNumber, using: NWParameters(tls: options, tcp: tcp))
        let outcome = Box<NWError?>()
        let settled = DispatchSemaphore(value: 0)
        connection.stateUpdateHandler = { state in
            switch state {
            case .ready:
                outcome.set(nil)
                settled.signal()
            case .failed(let error), .waiting(let error):
                outcome.set(error)
                settled.signal()
            case .cancelled:
                outcome.set(NWError.posix(.ECANCELED))
                settled.signal()
            default:
                break
            }
        }
        connection.start(queue: queue)
        if settled.wait(timeout: until(deadline)) == .timedOut {
            connection.cancel()
            throw DbError(.connection, "timed out connecting to the database at \(address)")
        }
        guard case .some(let failed) = outcome.get(), let error = failed else {
            return NetworkStream(connection)
        }
        connection.cancel()
        if let why = refused.get() {
            throw tlsHandshakeError(address, why)
        }
        if case .tls(let status) = error {
            // A server that does not serve TLS ends the handshake.
            let closed = status == errSSLClosedAbort || status == errSSLClosedNoNotify || status == errSSLClosedGraceful
            throw tlsHandshakeError(address, closed ? "\(error): \(notServingTls)" : "\(error)")
        }
        if case .posix(let code) = error, code == .ECONNRESET || code == .ECONNABORTED || code == .EPIPE || code == .ENOTCONN || code == .ENODATA {
            // Made, then closed under the handshake.
            throw tlsHandshakeError(address, "\(error): \(notServingTls)")
        }
        throw DbError(.connection, "cannot reach the database at \(address): \(error)")
    }

    func sendAll(_ bytes: [UInt8], deadline: Double) throws {
        let failure = Box<String>()
        let done = DispatchSemaphore(value: 0)
        connection.send(content: Data(bytes), completion: .contentProcessed { error in
            if let error = error {
                failure.set("\(error)")
            }
            done.signal()
        })
        if done.wait(timeout: until(deadline)) == .timedOut {
            throw TransportTimeout()
        }
        if let why = failure.get() {
            throw SocketError(message: why)
        }
    }

    func receive(_ count: Int, deadline: Double) throws -> [UInt8] {
        let got = Box<Result<[UInt8], SocketError>>()
        let done = DispatchSemaphore(value: 0)
        connection.receive(minimumIncompleteLength: 1, maximumLength: Swift.max(1, count)) { data, _, _, error in
            if let data = data, !data.isEmpty {
                got.set(.success([UInt8](data)))
            } else if let error = error {
                got.set(.failure(SocketError(message: "\(error)")))
            } else {
                // Nothing, and no error: the server closed the connection.
                got.set(.success([]))
            }
            done.signal()
        }
        if done.wait(timeout: until(deadline)) == .timedOut {
            throw TransportTimeout()
        }
        switch got.get() {
        case .some(.success(let bytes)):
            return bytes
        case .some(.failure(let failure)):
            throw failure
        case .none:
            return []
        }
    }

    func shutDown() {
        connection.cancel()
    }

    deinit {
        connection.cancel()
    }
}
#endif
