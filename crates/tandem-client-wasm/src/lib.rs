//! tandem's relay transport for browsers (guest web): relay `open` with the invite's route
//! grant, Noise_IKpsk2 end to end with the daemon, and the L2 mux, exposed to the page as a
//! wasm-bindgen `RelaySession` (`docs/M5-INTERFACES.md` §10). Owner: M5 relay track.
//!
//! [`core`] is the whole protocol without I/O (built and tested natively too); `web` (wasm32
//! only) binds it to a browser `WebSocket`, timers and the page's callbacks.

pub mod core;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
pub use web::RelaySession;
