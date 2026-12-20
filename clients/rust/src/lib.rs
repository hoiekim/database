//! The client for the database server.
//!
//! ```ignore
//! use hoie_database_client::*;
//!
//! let db = Client::connect_url("database://shop:secret@database:5454").await?;
//! db.create_table_if_not_exists(
//!     TableDef::new("users")
//!         .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
//!         .column(ColumnDef::new("username", Type::Text))
//!         .column(ColumnDef::new("created", Type::Timestamp).default_now())
//!         .primary_key(["id"])
//!         .unique("users_username_key", ["username"]),
//! ).await?;
//!
//! let id: Uuid = db
//!     .insert(Insert::into("users").set("username", "ann").returning(["id"]))
//!     .await?
//!     .one()?
//!     .get("id")?;
//! let ann = db.query_opt(Query::table("users").index("users_username_key", KeyRange::eq(["ann"]))).await?;
//! ```
//!
//! There is no SQL: a query says which key or index to read and in what
//! range, and the server does exactly that. A query that says neither is
//! given a range by the server where its filter is one, and answers the
//! same either way. See `docs/CLIENT.md` in the repository for the
//! common patterns.

// Built for WebAssembly, which has no sockets, the parts for a server's
// network address are unused: the database is held in the process there
// (bindings/wasm).
#![cfg_attr(target_family = "wasm", allow(dead_code, unused_imports))]

mod client;
mod config;
mod conn;
#[cfg(feature = "tls")]
mod connector;
#[cfg(feature = "tls")]
#[doc(hidden)]
pub use connector::authorities;
mod local;
mod row;
#[cfg(feature = "cluster")]
mod shards;
mod tls;

pub use client::{Admin, Batch, Client, Db, Explained, LockGuard, Prepared, RoleRights, Roles, Statement, Transaction};
#[cfg(feature = "cluster")]
pub use client::{move_database, Held, Kept};
pub use config::{Config, DEFAULT_PORT};
pub use local::{Answer, Local, LocalConn};
pub use row::{FromRow, Row, Rows};
#[cfg(feature = "cluster")]
#[doc(hidden)]
pub use shards::shard_of;
pub use tls::{Tls, Trust};

pub use database_protocol::decimal::Decimal;
pub use database_protocol::error::{DbError, DbResult, ErrorCode};
pub use database_protocol::expr::{self, *};
pub use database_protocol::message::Moment;
pub use database_protocol::rights::Rights;
pub use database_protocol::query::{Access, Assign, Bound, Delete, Direction, Insert, InsertSource, Join, JoinKind, KeyRange, OnConflict, Order, Query, Select, TableDelete, TableQuery, TableUpdate, Update, ALL};
pub use database_protocol::schema::{Check, ColumnDef, ForeignKey, IndexDef, IndexKey, IndexKind, OnDelete, TableDef, TextConfig, TextField, PRIMARY};
pub use database_protocol::json;
pub use database_protocol::value::{Date, FromValue, Json, JsonMap, JsonNumber, Timestamp, Type, Uuid, Value};
