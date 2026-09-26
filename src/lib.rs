//! chibitempo — a tiny, single-node durable execution engine backed by SQLite.
//!
//! See `docs/DESIGN.md` for the architecture and execution semantics.

pub mod cli;
pub mod config;
pub mod db;
pub mod disk;
pub mod engine;
pub mod error;
pub mod http;
pub mod mcp;
pub mod metrics;
pub mod model;
pub mod server;
