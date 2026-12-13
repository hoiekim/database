// A TCP connection over the C socket calls, with a deadline on every
// wait. The socket is non-blocking and each wait is a `poll`, so a wait
// ends when its deadline passes, whatever the network does.

import Foundation

#if canImport(Glibc)
import Glibc
#elseif canImport(Darwin)
import Darwin
#endif

#if os(Linux)
private let streamSocket = Int32(SOCK_STREAM.rawValue)
#else
private let streamSocket = SOCK_STREAM
#endif

// The protocol numbers of TCP and of its option that sends each write at
// once; both are the same on every system this builds for.
private let tcpProtocol: Int32 = 6
private let tcpNoDelay: Int32 = 1

/// The longest one `poll` is set to wait, in milliseconds: a day. A
/// longer wait is taken in pieces.
private let longestPollMillis: Double = 86_400_000

/// Seconds on a clock that only moves forward.
func monotonicSeconds() -> Double {
    return ProcessInfo.processInfo.systemUptime
}

private func systemError() -> String {
    return String(cString: strerror(errno))
}

private func closeDescriptor(_ fd: Int32) {
    _ = close(fd)
}

private func setNonBlocking(_ fd: Int32) -> Bool {
    let flags = fcntl(fd, F_GETFL, 0)
    if flags < 0 {
        return false
    }
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0
}

/// Waits until the socket is ready for `events`, or `deadline` passes.
/// Returns false on the deadline.
private func waitFor(_ fd: Int32, _ events: Int32, deadline: Double) throws -> Bool {
    while true {
        let left = (deadline - monotonicSeconds()) * 1000
        if left <= 0 {
            return false
        }
        let millis = Int32(min(left.rounded(.up), longestPollMillis))
        var entry = pollfd(fd: fd, events: Int16(events), revents: 0)
        let ready = poll(&entry, 1, millis)
        if ready > 0 {
            return true
        }
        if ready < 0 && errno != EINTR {
            throw SocketError(message: systemError())
        }
    }
}

/// A failure of the socket itself; `Conn` words it for the caller.
struct SocketError: Error {
    let message: String
}

/// What `Socket.open` gives back when the server cannot be reached.
enum ConnectFailure: Error {
    case timedOut
    case failed(String)
}

final class Socket {
    private var fd: Int32

    private init(fd: Int32) {
        self.fd = fd
    }

    /// A connection to `host`, trying each of its addresses in turn until
    /// `deadline`.
    static func open(host: String, port: Int, deadline: Double) throws -> Socket {
        var hints = addrinfo()
        hints.ai_family = AF_UNSPEC
        hints.ai_socktype = streamSocket
        var found: UnsafeMutablePointer<addrinfo>? = nil
        let status = getaddrinfo(host, String(port), &hints, &found)
        if status != 0 {
            throw ConnectFailure.failed(String(cString: gai_strerror(status)))
        }
        defer {
            freeaddrinfo(found)
        }
        var lastError = "no address"
        var timedOut = false
        var cursor = found
        while let info = cursor {
            cursor = info.pointee.ai_next
            let fd = socket(info.pointee.ai_family, info.pointee.ai_socktype, info.pointee.ai_protocol)
            if fd < 0 {
                lastError = systemError()
                continue
            }
            guard setNonBlocking(fd) else {
                lastError = systemError()
                closeDescriptor(fd)
                continue
            }
            #if canImport(Darwin)
            var noSignal: Int32 = 1
            _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSignal, socklen_t(MemoryLayout<Int32>.size))
            #endif
            if connect(fd, info.pointee.ai_addr, info.pointee.ai_addrlen) != 0 {
                if errno != EINPROGRESS {
                    lastError = systemError()
                    closeDescriptor(fd)
                    continue
                }
                let ready: Bool
                do {
                    ready = try waitFor(fd, Int32(POLLOUT), deadline: deadline)
                } catch let failure as SocketError {
                    lastError = failure.message
                    closeDescriptor(fd)
                    continue
                }
                if !ready {
                    timedOut = true
                    closeDescriptor(fd)
                    break
                }
                var problem: Int32 = 0
                var size = socklen_t(MemoryLayout<Int32>.size)
                if getsockopt(fd, SOL_SOCKET, SO_ERROR, &problem, &size) != 0 || problem != 0 {
                    lastError = problem != 0 ? String(cString: strerror(problem)) : systemError()
                    closeDescriptor(fd)
                    continue
                }
            }
            // Requests are small and each waits for its answer: never
            // delay one to batch it with the next.
            var one: Int32 = 1
            _ = setsockopt(fd, tcpProtocol, tcpNoDelay, &one, socklen_t(MemoryLayout<Int32>.size))
            return Socket(fd: fd)
        }
        if timedOut {
            throw ConnectFailure.timedOut
        }
        throw ConnectFailure.failed(lastError)
    }

    /// Writes every byte, or throws: `SocketError`, or `TransportTimeout`
    /// when `deadline` passes first.
    func sendAll(_ bytes: [UInt8], deadline: Double) throws {
        var sent = 0
        while sent < bytes.count {
            let n: Int = bytes.withUnsafeBytes { buffer -> Int in
                let start = buffer.baseAddress!.advanced(by: sent)
                #if os(Linux)
                return send(fd, start, bytes.count - sent, Int32(MSG_NOSIGNAL))
                #else
                return send(fd, start, bytes.count - sent, 0)
                #endif
            }
            if n > 0 {
                sent += n
                continue
            }
            if n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) {
                if try !waitFor(fd, Int32(POLLOUT), deadline: deadline) {
                    throw TransportTimeout()
                }
                continue
            }
            if n < 0 && errno == EINTR {
                continue
            }
            throw SocketError(message: systemError())
        }
    }

    /// Up to `count` bytes; none when the server has closed the
    /// connection. Throws `TransportTimeout` when `deadline` passes first.
    func receive(_ count: Int, deadline: Double) throws -> [UInt8] {
        var buffer = [UInt8](repeating: 0, count: count)
        while true {
            let n: Int = buffer.withUnsafeMutableBytes { raw -> Int in
                return recv(fd, raw.baseAddress, count, 0)
            }
            if n >= 0 {
                return Array(buffer[0..<n])
            }
            if errno == EAGAIN || errno == EWOULDBLOCK {
                if try !waitFor(fd, Int32(POLLIN), deadline: deadline) {
                    throw TransportTimeout()
                }
                continue
            }
            if errno == EINTR {
                continue
            }
            throw SocketError(message: systemError())
        }
    }

    func shutDown() {
        if fd >= 0 {
            closeDescriptor(fd)
            fd = -1
        }
    }

    deinit {
        shutDown()
    }
}
