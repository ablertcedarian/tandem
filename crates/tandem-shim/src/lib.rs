//! `tandem-shim`: a tiny per-session supervisor (SPEC §4.4). Every harness runs under one. The
//! shim holds the child's stdio and serves it on a per-session unix socket with a replay
//! buffer, so a daemon restart or upgrade re-attaches to a running agent with its prompt cache
//! warm instead of killing it.
//!
//! - [`server`]: the shim process itself (`tandem-shim --socket … -- program args…`).
//! - [`client`]: the daemon side — [`ShimLaunch`] starts a shim, [`attach`] returns a
//!   [`jsonl_rpc::ChildIo`] that drivers use exactly like a direct child.
//! - [`wire`]: the framing between them.
//! - [`sandbox`]: the OS sandbox spec the shim applies to its child (M5).
//! - [`connect_guard`]: the landlock trampoline's `connect(2)` supervisor (M5).

pub mod cli;
pub mod client;
pub mod connect_guard;
pub mod ring;
pub mod sandbox;
pub mod server;
pub mod wire;

pub use client::{Attached, ShimLaunch, attach};
pub use server::{ShimConfig, run};
