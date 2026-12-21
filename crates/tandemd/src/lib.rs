//! tandem daemon. Module map:
//! - [`accounts`] — accounts, shadow homes, sign-in flows, usage meters (SPEC §6)
//! - [`actor`] — ThreadActor: pure `decide`, the task that commits and publishes, the live ring
//! - [`hub`] — per-subscriber outboxes and the shell (sidebar) stream
//! - [`daemon`] — the daemon value: actor registry and RPC routing behind `authorize`
//! - [`conn`] / [`link`] — one connection: handshake, mux, outbox draining
//! - [`client`] — Rust client and thread view (CLI, tests, benches)
//! - [`serve`] — `tandemd serve`: lock, store, listeners
//! - [`outbox`] — side effects executed after commit
//! - [`auth`] — `authorize` choke point and peer → principal mapping
//! - [`mcp`] — MCP gateway: registry, importer, OAuth, loopback endpoints, tandem tools (SPEC §7)
//! - [`harness`] — `Harness` trait, `AdapterEvent`, fake and replay harnesses
//! - [`pty`] — `PtyService`
//! - [`settings`] — settings schema and resolution (repo `tandem.json` layer)
//! - [`power`] — sleep inhibitor while turns run (`power.keep_awake`)
//! - [`transport`] — paths, instance lock, `attach --stdio`
//! - [`rpc`] — how each RPC is routed
//! - [`cli`] — command line
//! - [`doctor`] — `tandemd doctor` checks
//! - [`git`] — worktrees, checkpoints, diffs, revert (SPEC §8)
//! - [`trust`] — pairing, devices, invites, members, caps, audit (SPEC §10.2-10.5; M5 trust)
//! - [`projection`] — per-principal redaction in the hub (SPEC §10.5; M5 trust)
//! - [`sandbox`] — spawn registry, harness-tree downgrade, OS sandbox policy (SPEC §10.6)
//! - [`relay`] — outbound relay link, push, OAuth redirect (SPEC §10.1; M5 relay)

pub mod accounts;
pub mod actor;
pub mod auth;
pub mod cli;
pub mod client;
pub mod conn;
pub mod daemon;
pub mod direct;
pub mod doctor;
pub mod files;
pub mod git;
pub mod harness;
pub mod hub;
pub mod link;
pub mod logring;
pub mod mcp;
pub mod noise_accept;
pub mod outbox;
pub mod power;
pub mod pr;
pub mod projection;
pub mod pty;
pub mod relay;
pub mod rpc;
pub mod sandbox;
pub mod serve;
pub mod settings;
pub mod transport;
pub mod trust;
pub mod upload;
pub mod user_path;

pub use daemon::{Daemon, DaemonConfig};
