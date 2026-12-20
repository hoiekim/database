# hoie-database

A small database with a typed client and no SQL. A table, a query and a
write are values the application builds, and a query names the index it
reads.

This crate holds the database in the application's own process, where
it would otherwise embed SQLite, and gives it the same client a server
is connected with: the same statements, transactions and batches, and a
commit on disk before it is answered.

```toml
[dependencies]
hoie-database = "0.1"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

```rust
use hoie_database::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let here = Embedded::open("./data").await?;
    let db = here.database("shop").await?;

    db.create_table_if_not_exists(
        TableDef::new("items")
            .column(ColumnDef::new("id", Type::Int))
            .column(ColumnDef::new("name", Type::Text))
            .primary_key(["id"]),
    )
    .await?;
    db.insert(Insert::into("items").set("id", 1).set("name", "nut").on_conflict_do_nothing()).await?;
    let rows = db.query(Query::table("items").whole()).await?;
    println!("{} rows", rows.len());

    drop(db);
    here.close().await?;
    Ok(())
}
```

One process holds a directory at a time. The same directory can be
served over TCP afterwards by the `database` command this crate also
installs (`cargo install hoie-database`), and an application on another host
then connects with [`hoie-database-client`](https://crates.io/crates/hoie-database-client).

The process's allocator stays the application's. The server's, which
keeps database pages apart from everything else, is made its own with:

```rust
#[global_allocator]
static ALLOCATOR: hoie_database::memory::Allocator = hoie_database::memory::Allocator;
```

The client's contract, and how what is usually said in SQL is said
here: [docs/CLIENT.md](https://github.com/hoiekim/database/blob/main/docs/CLIENT.md).
