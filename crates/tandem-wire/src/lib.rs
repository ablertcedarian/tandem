//! tandem L0/L1: byte-stream transports, streaming zstd contexts and Noise sessions.
//! Layering per connection: transport → (Noise, relay only) → mux frames whose payloads may go
//! through the zstd context (never on secret channels).
//!
//! [`framed`] joins the layers: it reads and writes [`tandem_mux::Frame`]s on any transport and
//! applies the connection's zstd contexts in wire order.

pub mod framed;
pub mod noise;
pub mod pacing;
pub mod transport;
pub mod zstd_ctx;

pub use framed::{FrameReader, FrameWriter};
pub use noise::{
    NoiseHandshake, NoiseKeys, NoiseSession, NoiseStream, PskRef, derive_psk, sas_code,
};
pub use transport::{
    DevWsListener, Joined, PeerInfo, Transport, UnixListener, UnixTransport, WsTransport,
    dev_ws_connect,
};
pub use zstd_ctx::{ZstdDecoder, ZstdEncoder};

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("noise: {0}")]
    Noise(String),
    #[error(transparent)]
    Frame(#[from] tandem_mux::FrameError),
    #[error("websocket: {0}")]
    WebSocket(String),
    #[error("dev websocket refused: {0}")]
    Refused(&'static str),
}

impl From<snow::Error> for WireError {
    fn from(e: snow::Error) -> Self {
        Self::Noise(e.to_string())
    }
}

impl From<tokio_tungstenite::tungstenite::Error> for WireError {
    fn from(e: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::WebSocket(e.to_string())
    }
}
