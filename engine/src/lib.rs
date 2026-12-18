//! The storage engine.

// Built for WebAssembly, which has no threads, what the merging thread
// uses to give way to the others is unused: `Engine::tend` merges there.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

#[cfg(feature = "cluster")]
pub mod aside;
pub mod archive;
pub mod blob;
pub mod btree;
pub mod cache;
pub mod catalog;
pub mod db;
pub mod dump;
pub mod engine;
pub mod error;
pub mod eval;
pub mod exec;
pub mod fts;
pub mod keys;
mod near;
pub mod pack;
pub mod page;
pub mod plan;
pub mod row;
pub mod store;
pub mod summary;
pub mod text;
pub mod vfs;
pub mod wal;
pub mod write;
