//! burrowd: the Burrow daemon (SPEC §3). See `core` for the thread manager,
//! `server` for the WebSocket API, `mcp` for the agent-facing tree tools.

pub mod config;
pub mod core;
pub mod mcp;
pub mod server;
pub mod store;

pub use crate::core::{Daemon, DaemonConfig};
