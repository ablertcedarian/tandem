//! Child-process connections that speak one JSON value per line (SPEC §2, R3 §4.1).
//!
//! Layers, bottom up:
//! - [`process`]: spawn a harness in its own process group with a cleared, caller-built
//!   environment; [`ChildIo`] is the uniform view of its stdio, exit status and signals that
//!   both a direct child and a `tandem-shim` attachment provide.
//! - [`line`]: a [`LineReader`] with a maximum line length that never loses framing, and a
//!   single [`LineWriter`] task fed by a bounded queue so frames never interleave.
//! - [`stderr`]: an 8 KiB ring of the child's stderr with an "error line" heuristic.
//! - [`pending`]: request-id → waiter map, registered before the write so a fast reply never
//!   races the bookkeeping.
//! - [`rpc`]: JSON-RPC 2.0 (with or without the `"jsonrpc"` member, Codex omits it) with
//!   server-request handlers that always answer, an in-flight cap, and exit handling that fails
//!   every pending call with the exit status and a stderr excerpt.
//!
//! Design after T3 Code (MIT): `packages/effect-codex-app-server/src/protocol.ts` (framing,
//! 128 MiB cap, 250 ms exit grace) and `src/_internal/stdio.ts` (stderr tail).

pub mod line;
pub mod pending;
pub mod process;
pub mod rpc;
pub mod stderr;
pub mod sys;

pub use line::{Line, LineReader, LineSender, LineWriter, WriteError};
pub use pending::Pending;
pub use process::{
    AgentProcess, ChildIo, ChildSpec, ExitInfo, ExitWatch, Grace, ProcessControl, Signal,
    shutdown_gracefully, spawn,
};
pub use rpc::{ErrorObject, Id, RpcConn, RpcError, RpcOptions};
pub use stderr::StderrTail;

/// Default maximum line length (ACP agents, R3 §4.1).
pub const DEFAULT_MAX_LINE: usize = 16 * 1024 * 1024;
/// Codex app-server lines can be huge (T3 `MAX_INCOMING_MESSAGE_BYTES`).
pub const CODEX_MAX_LINE: usize = 128 * 1024 * 1024;
/// Claude tool results and `system/init` run to hundreds of KiB; R1 §1 says never cap below
/// ~64 MiB.
pub const CLAUDE_MAX_LINE: usize = 64 * 1024 * 1024;
