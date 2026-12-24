//! burrowd: the Burrow daemon (SPEC §3). See `core` for the thread manager,
//! `server` for the WebSocket API, `mcp` for the agent-facing tree tools,
//! `remote` for running on a host the desktop app reaches over SSH,
//! `uploads` for files sent by clients that don't share the daemon's disk,
//! `dictation` for the speech-to-text API behind the dictation button, `web`
//! and `html` for the phone client.

pub mod access;
pub mod config;
pub mod core;
pub mod dictation;
pub mod filing;
pub mod gist;
pub mod handover;
pub mod html;
pub mod images;
pub mod mcp;
pub mod navigator;
pub mod remote;
pub mod server;
pub mod status;
pub mod store;
pub mod uploads;
pub mod usage;
pub mod waiting;
pub mod web;
pub mod workspace;

pub use crate::core::{Daemon, DaemonConfig};
