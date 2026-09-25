//! chibitempo — a tiny, single-node durable execution engine backed by SQLite.
//!
//! See `docs/DESIGN.md` for the architecture and execution semantics.

pub mod config;
pub mod db;
pub mod engine;
pub mod error;
pub mod http;
pub mod metrics;
pub mod model;
pub mod server;
