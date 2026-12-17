// One connection to the database, and the pool that shares a few.

import Foundation

/// A pooled connection that sat idle this long is pinged before it is
/// trusted with a request: a server restart may have closed it.
private let idleCheckSeconds: Double = 20

/// A connection to the database that is not a socket to a server: the
/// database held in this process, as the `HoieDatabase` package gives
/// it. A request goes in as the bytes a client writes to a socket, its
/// frame after the frame's length, and the answer comes back as the bytes
/// a server writes back: one frame or several, each after its length.
public protocol Transport: AnyObject {
    /// Answers `frame`, or throws `TransportTimeout` once `timeout`
    /// seconds have passed without an answer (nil: no limit). The
    /// connection is then of no further use.
    func call(_ frame: [UInt8], timeout: Double?) throws -> [UInt8]

    /// Ends the connection: its transaction is rolled back and its named
    /// locks are let go of, as a server does when a socket closes.
    func close()

    /// Begins a serial transaction on the connection (see the client's
    /// `serial`), waiting up to `lockWait` seconds for the write lock: the
    /// frame that answers, as `call` gives it. Nil, as by default, if the
    /// connection has no such transactions; the client's `serial` is then
    /// `exclusive`.
    func beginSerial(lockWait: Double, timeout: Double?) throws -> [UInt8]?
}

extension Transport {
    public func beginSerial(lockWait: Double, timeout: Double?) throws -> [UInt8]? {
        return nil
    }
}

/// No answer came in time.
public struct TransportTimeout: Error {
    public init() {}
}

/// Opens a `Transport` for each connection a client makes, in place of a
/// socket to a server.
public typealias Connector = () throws -> any Transport

func lost(_ what: String) -> DbError {
    return DbError(.connection, "connection to the database lost: \(what)")
}

/// Seconds as whole milliseconds for the wire: refused when negative, not
/// a number, or past what 64 bits hold.
func millis(_ seconds: Double, _ what: String) throws -> UInt64 {
    let ms = seconds * 1000
    guard ms >= 0 && ms < 18_446_744_073_709_551_616.0 else {
        throw ValueError("\(what) of \(seconds) seconds is not a time the database can be given")
    }
    return UInt64(ms)
}

/// What a connection reads and writes: a socket, or a transport whose
/// answer is kept until it is read.
private enum Link {
    case socket(Socket)
    case transport(Answered)
}

/// A `Transport` as a stream: each frame sent is answered before the send
/// returns, and the answer is read from here.
private final class Answered {
    let transport: any Transport
    var answer: [UInt8] = []
    var at = 0

    init(_ transport: any Transport) {
        self.transport = transport
    }

    func send(_ frame: [UInt8], timeout: Double?) throws {
        take(try transport.call(frame, timeout: timeout))
    }

    /// Begins a serial transaction, its answer then read as a sent
    /// frame's is; false, having done nothing, if the transport has none.
    func beginSerial(lockWait: Double, timeout: Double?) throws -> Bool {
        guard let more = try transport.beginSerial(lockWait: lockWait, timeout: timeout) else {
            return false
        }
        take(more)
        return true
    }

    /// Puts `more` after what was not read yet, to be read next.
    private func take(_ more: [UInt8]) {
        if at >= answer.count {
            answer = more
            at = 0
        } else {
            answer += more
        }
    }

    func receive(_ count: Int) -> [UInt8] {
        let end = Swift.min(answer.count, at + count)
        let out = Array(answer[at..<end])
        at = end
        return out
    }
}

/// One connection: a socket, or a `Transport`, that carries one request
/// at a time.
final class Conn {
    let statementTimeoutMs: UInt64
    /// The server enforces the statement's deadline and answers with an
    /// error; this outer limit only catches a server gone silent.
    let patience: Double
    /// Set while the stream cannot be trusted to be between two requests:
    /// after an I/O error, a timeout, or a caller that went away before
    /// the answer was read.
    var broken = false
    /// Set when the server answered `.unavailable`: the database this
    /// connection was opened on was dropped, replaced or moved to another
    /// server, or takes no requests for now. The connection is not kept
    /// for another request: the next one opens its own, which finds the
    /// database where it now is.
    var gone = false
    var lastUsed: Double
    private var link: Link?

    init(_ config: Config, connector: Connector?) throws {
        _ = try millis(config.connectTimeout, "a connect timeout")
        statementTimeoutMs = try millis(config.statementTimeout, "a statement timeout")
        _ = try millis(config.lockWait, "a lock wait")
        patience = config.statementTimeout == 0 ? 86_400 : config.statementTimeout + config.lockWait + 10
        lastUsed = monotonicSeconds()
        let deadline = monotonicSeconds() + config.connectTimeout
        if let connector = connector {
            link = .transport(Answered(try connector()))
        } else {
            let where_ = "\(config.host):\(config.port)"
            if config.tls != nil {
                throw DbError(.connection, "TLS cannot be set up: this client has no TLS, and will not send the password in the clear to a server it was told to reach over TLS")
            }
            var host = config.host
            if host.hasPrefix("[") && host.hasSuffix("]") && host.count >= 2 {
                host = String(host.dropFirst().dropLast())
            }
            do {
                link = .socket(try Socket.open(host: host, port: config.port, deadline: deadline))
            } catch ConnectFailure.timedOut {
                throw DbError(.connection, "timed out connecting to the database at \(where_)")
            } catch ConnectFailure.failed(let why) {
                throw DbError(.connection, "cannot reach the database at \(where_): \(why)")
            }
        }
        do {
            let hello = Request.hello(version: protocolVersion, database: config.greetingDatabase, password: config.password, client: config.name)
            let answer = try exchange(hello, deadline: deadline)
            guard case .hello = answer else {
                throw lost("unexpected answer to the greeting")
            }
        } catch {
            close()
            throw error
        }
    }

    func close() {
        broken = true
        switch link {
        case .some(.socket(let socket)):
            socket.shutDown()
        case .some(.transport(let answered)):
            answered.transport.close()
        case .none:
            break
        }
        link = nil
    }

    private func read(_ count: Int, deadline: Double) throws -> [UInt8] {
        var out: [UInt8] = []
        while out.count < count {
            let want = Swift.min(count - out.count, 1 << 20)
            let chunk: [UInt8]
            switch link {
            case .some(.socket(let socket)):
                if deadline - monotonicSeconds() <= 0 {
                    throw lost("no answer in time")
                }
                do {
                    chunk = try socket.receive(want, deadline: deadline)
                } catch is TransportTimeout {
                    throw lost("no answer in time")
                } catch let failure as SocketError {
                    throw lost(failure.message)
                }
            case .some(.transport(let answered)):
                chunk = answered.receive(want)
            case .none:
                throw lost("the connection is closed")
            }
            if chunk.isEmpty {
                throw lost("the server closed the connection")
            }
            out += chunk
        }
        return out
    }

    func send(_ request: Request, deadline: Double? = nil) throws {
        let payload = try encodeRequest(request, timeoutMs: statementTimeoutMs)
        if payload.count > maxFrame {
            throw DbError(.invalidRequest, "a request of \(payload.count) bytes is larger than the \(maxFrame) allowed")
        }
        if broken {
            // An earlier call that was abandoned midway left its answer
            // unread: the next answer read would be that one.
            throw lost("an earlier request on this connection was abandoned before its answer was read")
        }
        broken = true
        let until = deadline ?? (monotonicSeconds() + patience)
        let length = UInt32(payload.count)
        var frame: [UInt8] = [UInt8(truncatingIfNeeded: length), UInt8(truncatingIfNeeded: length >> 8), UInt8(truncatingIfNeeded: length >> 16), UInt8(truncatingIfNeeded: length >> 24)]
        frame += payload
        switch link {
        case .some(.socket(let socket)):
            do {
                try socket.sendAll(frame, deadline: until)
            } catch is TransportTimeout {
                throw lost("the request could not be sent in time")
            } catch let failure as SocketError {
                throw lost(failure.message)
            }
        case .some(.transport(let answered)):
            do {
                try answered.send(frame, timeout: Swift.max(0.001, until - monotonicSeconds()))
            } catch is TransportTimeout {
                throw lost("the request could not be sent in time")
            } catch let failure as DbError {
                throw failure
            } catch {
                throw lost(String(describing: error))
            }
        case .none:
            throw lost("the connection is closed")
        }
    }

    /// Reads one frame. The connection stays marked broken until the
    /// caller has read the last frame of the answer and calls `settle`.
    func receive(deadline: Double? = nil) throws -> Response {
        let until = deadline ?? (monotonicSeconds() + patience)
        let head = try read(4, deadline: until)
        let length = UInt32(head[0]) | (UInt32(head[1]) << 8) | (UInt32(head[2]) << 16) | (UInt32(head[3]) << 24)
        if UInt64(length) > UInt64(maxFrame) {
            throw lost("the server sent a frame larger than allowed")
        }
        let body = try read(Int(length), deadline: until)
        do {
            return try decodeResponse(body)
        } catch let failure as DbError {
            throw lost(failure.message)
        }
    }

    func settle() {
        broken = false
        lastUsed = monotonicSeconds()
    }

    private func exchange(_ request: Request, deadline: Double) throws -> Response {
        try send(request, deadline: deadline)
        var merged: RowSet? = nil
        while true {
            let response = try receive(deadline: deadline)
            if case .rows(var rows, let more) = response {
                if var head = merged {
                    // A result in several frames: the first frame's head,
                    // every frame's rows.
                    head.rows += rows.rows
                    rows = head
                }
                if more {
                    merged = rows
                    continue
                }
                settle()
                return .rows(rows, more: false)
            }
            settle()
            if case .error(let failure) = response {
                if failure.code == .unavailable {
                    gone = true
                }
                throw failure
            }
            return response
        }
    }

    /// Sends a request and reads its whole answer. An error from the
    /// server is thrown and leaves the connection usable.
    func call(_ request: Request) throws -> Response {
        return try exchange(request, deadline: monotonicSeconds() + patience)
    }

    /// Begins a serial transaction, waiting up to `lockWait` seconds for
    /// the write lock, if the connection is a `Transport` that has them;
    /// false, having done nothing, if not. An error from the database is
    /// thrown and leaves the connection usable.
    func beginSerial(lockWait: Double) throws -> Bool {
        guard case .some(.transport(let answered)) = link else {
            return false
        }
        if broken {
            throw lost("an earlier request on this connection was abandoned before its answer was read")
        }
        broken = true
        let until = monotonicSeconds() + patience
        let begun: Bool
        do {
            begun = try answered.beginSerial(lockWait: lockWait, timeout: Swift.max(0.001, until - monotonicSeconds()))
        } catch is TransportTimeout {
            throw lost("no answer in time")
        } catch let failure as DbError {
            throw failure
        } catch {
            throw lost(String(describing: error))
        }
        guard begun else {
            broken = false
            return false
        }
        let response = try receive(deadline: until)
        settle()
        if case .error(let failure) = response {
            if failure.code == .unavailable {
                gone = true
            }
            throw failure
        }
        guard case .ok = response else {
            throw lost("unexpected answer to the beginning of a serial transaction")
        }
        return true
    }
}

/// A connection out of the pool. Released, it goes back, unless it is
/// broken or still holds a transaction or a lock, in which case it is
/// closed and the server undoes what it held. A lease that is simply
/// dropped releases itself.
final class Lease {
    private let pool: Pool
    private let generation: Int
    private(set) var conn: Conn?
    /// The server holds state for this connection: an open transaction or
    /// a named lock.
    var held = false

    init(_ pool: Pool, _ conn: Conn, _ generation: Int) {
        self.pool = pool
        self.conn = conn
        self.generation = generation
    }

    func release() {
        guard let conn = conn else {
            return
        }
        self.conn = nil
        pool.giveBack(conn, keep: !conn.broken && !conn.gone && !held, generation: generation)
    }

    deinit {
        release()
    }
}

final class Pool {
    let config: Config
    private let connector: Connector?
    private let lock = NSCondition()
    /// Connections waiting to be leased again; read by the tests.
    private(set) var idle: [Conn] = []
    /// Connections that may still be leased.
    private var free: Int
    /// Counts the calls of `clear`: a connection leased before one is
    /// closed when it comes back.
    private var generation = 0

    init(_ config: Config, connector: Connector?) {
        self.config = config
        self.connector = connector
        self.free = Swift.max(1, config.poolSize)
    }

    func acquire() throws -> Lease {
        lock.lock()
        while free == 0 {
            lock.wait()
        }
        free -= 1
        lock.unlock()
        do {
            while true {
                lock.lock()
                let conn: Conn? = idle.popLast()
                let current = generation
                lock.unlock()
                guard let found = conn else {
                    return Lease(self, try Conn(config, connector: connector), current)
                }
                if monotonicSeconds() - found.lastUsed > idleCheckSeconds {
                    do {
                        _ = try found.call(.ping)
                    } catch {
                        found.close()
                        continue
                    }
                }
                return Lease(self, found, current)
            }
        } catch {
            lock.lock()
            free += 1
            lock.signal()
            lock.unlock()
            throw error
        }
    }

    fileprivate func giveBack(_ conn: Conn, keep: Bool, generation: Int) {
        lock.lock()
        let kept = keep && generation == self.generation
        if kept {
            idle.append(conn)
        }
        free += 1
        lock.signal()
        lock.unlock()
        if !kept {
            conn.close()
        }
    }

    /// Closes the idle connections. Ones in use close when released.
    func clear() {
        lock.lock()
        generation += 1
        let closing = idle
        idle = []
        lock.unlock()
        for conn in closing {
            conn.close()
        }
    }
}
