//! The storage engine.

// Built for WebAssembly, which has no threads, what the merging thread
// uses to give way to the others is unused: `Engine::tend` merges there.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

#[cfg(feature = "cluster")]
pub mod aside;
#[cfg(feature = "cluster")]
pub mod asleep;
pub mod archive;
pub mod blob;
pub mod btree;
pub mod cache;
#[cfg(feature = "cluster")]
pub mod cached;
pub mod catalog;
pub mod db;
pub mod dump;
pub mod engine;
pub mod error;
pub mod eval;
pub mod exec;
#[cfg(feature = "cluster")]
pub mod columns;
#[cfg(feature = "cluster")]
pub mod fast;
pub mod fts;
#[cfg(feature = "cluster")]
pub mod given;
pub mod keys;
#[cfg(feature = "cluster")]
pub mod layer;
mod near;
pub mod pack;
#[cfg(feature = "cluster")]
mod packed;
pub mod page;
pub mod plan;
pub mod row;
pub mod store;
pub mod summary;
pub mod text;
pub mod vfs;
pub mod wal;
pub mod write;
