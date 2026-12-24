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
/// Unlike a server, it keeps no prepared statement for the connection:
/// the client sends each with every run.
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

/// A transport that keeps the prepared statements sent through it, as a
/// server keeps them for a connection: the scripted servers of this
/// client's tests. The database held in this process keeps none, so a
/// connection through any other transport sends each prepared statement
/// whole every time, and never holds one back.
protocol KeepsStatements: Transport {}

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

/// What a connection reads and writes: a socket, TLS over one, or a
/// transport whose answer is kept until it is read.
private enum Link {
    case stream(any ByteStream)
    case transport(Answered)
}

/// How many statements a connection remembers having sent the server to
/// keep before it forgets them all and sends each again when next used.
/// The server keeps fewer (256), and says so when asked for one it let
/// go of.
let rememberedStatements = 4 * 256

/// A TCP connection to the server of `config`, or one through its Unix
/// domain socket.
func openSocket(_ config: Config, host: String, deadline: Double) throws -> Socket {
    let address = config.address
    do {
        if let path = config.socket {
            return try Socket.open(path: path, deadline: deadline)
        }
        return try Socket.open(host: host, port: config.port, deadline: deadline)
    } catch ConnectFailure.timedOut {
        throw DbError(.connection, "timed out connecting to the database at \(address)")
    } catch ConnectFailure.failed(let why) {
        throw DbError(.connection, "cannot reach the database at \(address): \(why)")
    }
}

/// Calls `change` with each prepared statement a request holds (itself, a
/// transaction's first statement, the statements of a batch, what is
/// explained) and puts back the statement it returns.
private func preparedIn(_ request: Request, _ change: (UInt64, Request?) -> Request?) -> Request {
    switch request {
    case .prepared(let id, let statement, let params):
        return .prepared(id: id, statement: change(id, statement), params: params)
    case .beginWith(let kind, let lockWaitMs, let statement):
        return .beginWith(kind, lockWaitMs: lockWaitMs, statement: preparedIn(statement, change))
    case .explain(let statement):
        return .explain(preparedIn(statement, change))
    case .shard(.beginWith(let at, .some(let statement))):
        return .shard(.beginWith(at: at, statement: preparedIn(statement, change)))
    case .batch(let items):
        return .batch(items.map { BatchItemSpec(statement: preparedIn($0.statement, change), expect: $0.expect) })
    default:
        return request
    }
}

/// The numbers of the prepared statements a request sends with their
/// statement.
private func sentWithStatement(_ request: Request) -> [UInt64] {
    var ids: [UInt64] = []
    _ = preparedIn(request) { id, statement in
        if statement != nil {
            ids.append(id)
        }
        return statement
    }
    return ids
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
    /// The prepared statements the server keeps for this connection, as
    /// far as it knows: those it sent and the server took in.
    private var kept = Set<UInt64>()
    /// Whether the other end keeps prepared statements at all: a server
    /// does, the database held in this process does not.
    private var keepsStatements = true
    /// Whether the server's answer to the greeting said the database is a
    /// sharded one.
    private(set) var sharded = false
    /// Set while a request has not left: from the moment it is asked for
    /// until its first byte is written. A request refused here (too
    /// large to send) leaves it set, and the server has seen nothing.
    private(set) var unsent = false

    init(_ config: Config, connector: Connector?) throws {
        _ = try millis(config.connectTimeout, "a connect timeout")
        statementTimeoutMs = try millis(config.statementTimeout, "a statement timeout")
        _ = try millis(config.lockWait, "a lock wait")
        patience = config.statementTimeout == 0 ? 86_400 : config.statementTimeout + config.lockWait + 10
        lastUsed = monotonicSeconds()
        let deadline = monotonicSeconds() + config.connectTimeout
        if let connector = connector {
            let transport = try connector()
            keepsStatements = transport is KeepsStatements
            link = .transport(Answered(transport))
        } else {
            if config.socket != nil && config.tls != nil {
                throw DbError(.invalidRequest, "a Unix domain socket is not encrypted: configure a socket or TLS, not both")
            }
            var host = config.host
            if host.hasPrefix("[") && host.hasSuffix("]") && host.count >= 2 {
                host = String(host.dropFirst().dropLast())
            }
            if let tls = config.tls {
                // The server is verified here, before the greeting and its
                // password are sent.
                link = .stream(try openTls(config, tls, host: host, deadline: deadline))
            } else {
                link = .stream(try openSocket(config, host: host, deadline: deadline))
            }
        }
        do {
            let hello = Request.hello(version: protocolVersion, database: config.greetingDatabase, password: config.password, client: config.name)
            let answer = try exchange(hello, deadline: deadline)
            guard case .hello(_, let server) = answer else {
                throw lost("unexpected answer to the greeting")
            }
            sharded = server.hasSuffix(shardedSuffix)
        } catch {
            close()
            throw error
        }
    }

    func close() {
        broken = true
        switch link {
        case .some(.stream(let stream)):
            stream.shutDown()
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
            case .some(.stream(let stream)):
                if deadline - monotonicSeconds() <= 0 {
                    throw lost("no answer in time")
                }
                do {
                    chunk = try stream.receive(want, deadline: deadline)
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
        unsent = true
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
        unsent = false
        let until = deadline ?? (monotonicSeconds() + patience)
        let length = UInt32(payload.count)
        var frame: [UInt8] = [UInt8(truncatingIfNeeded: length), UInt8(truncatingIfNeeded: length >> 8), UInt8(truncatingIfNeeded: length >> 16), UInt8(truncatingIfNeeded: length >> 24)]
        frame += payload
        switch link {
        case .some(.stream(let stream)):
            do {
                try stream.sendAll(frame, deadline: until)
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

    /// Reads the answer to a batch of `statements`: one result for each,
    /// or one error.
    private func exchangeBatch(_ request: Request, statements: Int, deadline: Double) throws -> [Response] {
        try send(request, deadline: deadline)
        var answers: [Response] = []
        var merged: RowSet? = nil
        while answers.count < statements {
            let response = try receive(deadline: deadline)
            switch response {
            case .rows(var rows, let more):
                if var head = merged {
                    head.rows += rows.rows
                    rows = head
                }
                if more {
                    merged = rows
                    continue
                }
                merged = nil
                answers.append(.rows(rows, more: false))
            case .error(let failure):
                // A batch that failed is answered with its error and
                // nothing else.
                settle()
                if failure.code == .unavailable {
                    gone = true
                }
                throw failure
            case .time where answers.isEmpty && Conn.beginsShard(request), .chunk where answers.count == 1 && Conn.beginsShard(request):
                // A shard's beginning: the time and the ticket come first.
                answers.append(response)
            default:
                // Not an answer a batch has: what comes after it cannot
                // be told apart, and the connection stays broken.
                throw lost("the server answered a batch with something else")
            }
        }
        settle()
        return answers
    }

    /// Whether `request` begins a transaction on a shard with its first
    /// statement.
    private static func beginsShard(_ request: Request) -> Bool {
        if case .shard(.beginWith) = request {
            return true
        }
        return false
    }

    /// Sends a request and reads its whole answer. An error from the
    /// server is thrown and leaves the connection usable.
    func call(_ request: Request) throws -> Response {
        return try withStatements(request) { sent in
            try exchange(sent, deadline: monotonicSeconds() + patience)
        }
    }

    /// Sends a batch of `statements` and reads the answer of each.
    func callBatch(_ request: Request, statements: Int) throws -> [Response] {
        return try withStatements(request) { sent in
            try exchangeBatch(sent, statements: statements, deadline: monotonicSeconds() + patience)
        }
    }

    /// Sends `request` through `exchange` without the prepared statements
    /// the server keeps for this connection, their numbers being enough;
    /// and again with them, if the server keeps fewer than it was
    /// thought to. Then notes what the server now keeps.
    private func withStatements<T>(_ request: Request, _ exchange: (Request) throws -> T) throws -> T {
        var sent = request
        var heldBack = false
        if !kept.isEmpty {
            sent = preparedIn(request) { id, statement in
                if statement != nil && kept.contains(id) {
                    heldBack = true
                    return nil
                }
                return statement
            }
        }
        do {
            do {
                let answer = try exchange(sent)
                noteKept(sent)
                return answer
            } catch let failure as DbError where heldBack && failure.code == .notPrepared {
                // The server let go of one: each statement held back is
                // sent again.
                _ = preparedIn(request) { id, statement in
                    kept.remove(id)
                    return statement
                }
                sent = request
                let answer = try exchange(sent)
                noteKept(sent)
                return answer
            }
        } catch let failure as DbError {
            // A request refused as it stood, before its statements were
            // looked at, proves nothing about what the server keeps.
            switch failure.code {
            case .connection, .invalidRequest, .notPrepared, .unavailable:
                break
            default:
                noteKept(sent)
            }
            throw failure
        }
    }

    private func noteKept(_ sent: Request) {
        guard keepsStatements else {
            return
        }
        for id in sentWithStatement(sent) {
            if kept.count >= rememberedStatements {
                kept.removeAll()
            }
            kept.insert(id)
        }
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
    /// Whether a server has said that the database is a sharded one.
    private var sharded = false
    /// What the client keeps of the sharded database, once read: see
    /// `shards`.
    private var kept: Shards?
    /// One reading of the shard map at a time.
    private let reading = NSLock()

    init(_ config: Config, connector: Connector?) {
        self.config = config
        self.connector = connector
        self.free = Swift.max(1, config.poolSize)
    }

    /// The connections to another database, as this pool's are made: the
    /// same address, password, role, options and TLS, or the same
    /// connector.
    func of(_ database: String) -> Pool {
        var config = self.config
        config.database = database
        return Pool(config, connector: connector)
    }

    /// What the client keeps of the sharded database this pool is
    /// connected to (Shards.swift), read from the server the first time it
    /// is asked for: nil if no server has said that the database is one.
    func shards() throws -> Shards? {
        lock.lock()
        let known = sharded
        let found = kept
        lock.unlock()
        guard known else {
            return nil
        }
        if let found = found {
            return found
        }
        reading.lock()
        defer {
            reading.unlock()
        }
        lock.lock()
        let meanwhile = kept
        lock.unlock()
        if let meanwhile = meanwhile {
            return meanwhile
        }
        let read = try Shards.read(self)
        lock.lock()
        kept = read
        lock.unlock()
        return read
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
                    let made = try Conn(config, connector: connector)
                    if made.sharded {
                        lock.lock()
                        sharded = true
                        lock.unlock()
                    }
                    return Lease(self, made, current)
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

    /// Closes the idle connections, and those of the shards. Ones in use
    /// close when released.
    func clear() {
        lock.lock()
        generation += 1
        let closing = idle
        idle = []
        let shards = kept
        lock.unlock()
        for conn in closing {
            conn.close()
        }
        shards?.clear()
    }
}
