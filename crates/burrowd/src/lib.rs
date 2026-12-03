//! burrowd: the Burrow daemon (SPEC §3). See `core` for the thread manager,
//! `server` for the WebSocket API, `mcp` for the agent-facing tree tools,
//! `remote` for running on a host the desktop app reaches over SSH,
//! `uploads` for files sent by clients that don't share the daemon's disk,
//! `dictation` for the speech-to-text API behind the dictation button, `web`
//! and `html` for the phone client.

pub mod config;
pub mod core;
pub mod dictation;
pub mod html;
pub mod images;
pub mod launch;
pub mod mcp;
pub mod remote;
#[cfg(feature = "review")]
pub mod review;
pub mod server;
pub mod store;
pub mod uploads;
pub mod web;

pub use crate::core::{Daemon, DaemonConfig, Sandbox};
