# The Rust client

A typed async client for the database server, on tokio. Without the
`tls` feature it depends on tokio and serde_json alone.

```toml
[dependencies]
hoie-database-client = "0.1"
# or, to connect under TLS:
hoie-database-client = { version = "0.1", features = ["tls"] }
```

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

`docs/CLIENT.md` in the repository describes what each piece means and
how the things usually said in SQL are said here. The bytes on the wire
are `docs/PROTOCOL.md`.
