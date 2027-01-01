# The Rust client

A typed async client for the database server, on tokio. Without the
`tls` feature it depends on tokio and `zmij`, which gives a float's
shortest digits for JSON's text.

```sh
cargo add hoie-database-client
# or, to connect under TLS:
cargo add hoie-database-client --features tls
```

It needs a server that speaks its protocol version, so the server is
upgraded first (`docs/UPGRADING.md`).

```rust
use hoie_database_client::*;

let db = Client::connect_url("database://shop:secret@database:5454").await?;

db.create_table_if_not_exists(
    TableDef::new("mails")
        .column(ColumnDef::new("mail_id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(ColumnDef::new("subject", Type::Text).default(""))
        .primary_key(["mail_id"])
        .index(IndexDef::new("mails_user").on(["user_id"]).on(["mail_id"])),
).await?;

// The first 50 mails of a user: 50 index entries read, 50 rows fetched.
let page = db.query(
    Query::table("mails").index("mails_user", KeyRange::eq([user_id])).limit(50),
).await?;
```

A JSON column's value is `Json` (`JsonMap`, `JsonNumber`), with the
`json!` macro to build one: the protocol's own JSON, not
`serde_json::Value`, though it has the same shape and most of the same
methods. An object's keys are in the order the database stores them,
by length and then by bytes, and `"…".parse::<Json>()` fails with a
`DbError`.

An application that keeps its JSON in `serde_json` asks for the
`serde_json` feature:

```sh
cargo add hoie-database-client --features serde_json
```

A `serde_json::Value` can then be written where a value is
(`.set("meta", serde_json::json!({"a": 1}))`), a JSON column read as one
(`row.get::<serde_json::Value>("meta")`), and either kind turned into the
other with `From` and `.into()`. Each conversion copies the value once.
A value read as a `serde_json::Value` has its keys in `serde_json`'s
order, which is sorted unless its `preserve_order` feature is on. Where
`serde_json`'s `arbitrary_precision` feature is on, an integer outside
`i64` and `u64` is written as the nearest `f64`, and a number too large
for an `f64` as `null`.

`Query::table`, `Update::table` and `Delete::from` return a
`TableQuery`, `TableUpdate` or `TableDelete` that will not compile
until an access method (`key`, `range`, `index`, `search`, `ancestors`,
`descendants`, `whole`, or `planned`) is chosen. When adding this
client to an application, also add the recommended review rule in
`docs/CLIENT.md` ("Preventing accidental full-table scans") to flag
`.whole()`, `.planned()`, and unbounded `KeyRange::all()` on large
tables.

`docs/CLIENT.md` in the repository describes what each piece means and
how the things usually said in SQL are said here. The bytes on the wire
are `docs/PROTOCOL.md`.
