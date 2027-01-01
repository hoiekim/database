# Upgrading

Every package has the same version and is released with the others
(`docs/RELEASING.md`). Two things hold for every release:

- **Upgrade the server first, then its clients.** A client greets with
  the protocol version of its own release and does not fall back: a
  server that does not speak it refuses the client with
  `ProtocolMismatch`. A server answers every older client as before.
- **Stop a server in good order (`SIGTERM`) before going back to an
  earlier one.** What an earlier one cannot read is in `OPERATIONS.md`
  ("Files").

| Protocol version | The first release whose server speaks it |
|---:|---|
| 11, 12 | 0.3.0 |
| 10 | 0.1.7 |
| 9 | 0.1.5 |
| 2 to 8 | 0.1.0 |

Every client greets with the newest version its release's server speaks.
Before 0.1.8, those for TypeScript and Python greeted with version 2,
which every server speaks.

What else the releases since 0.2.0 ask of an application or a server is
below. One that is not listed asks for nothing more.

## 0.3.0

- **Two new error codes, `WrongShard` and `SeveralShards`,** both of
  sharded databases. Code that has to name every `ErrorCode` (a Rust
  `match`, a Swift `switch` or a Java `switch` expression without a
  default) does not compile until it names them. A client of 0.2.0 reads
  both as `Internal`.
- **A cluster begins anew:** the data of an earlier release's cluster is
  not supported. The data files of a server on its own, and of a
  database held in the application's process, open as they are.

## 0.2.0

- **A query, an update and a delete name how they reach their rows**
  (`key`, `range`, `index`, `search`, `ancestors`, `descendants`,
  `whole` or `planned`), in every client: one that does not is refused
  by the compiler or the type checker, and in Python when it runs.
  `planned()` is what one that named nothing did (`CLIENT.md`,
  "Preventing accidental full-table scans").
