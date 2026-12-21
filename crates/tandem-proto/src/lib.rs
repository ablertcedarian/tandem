#![doc = include_str!("../README.md")]
// Messages are built once and moved straight into a serializer or out of a deserializer;
// boxing the large variants would add an allocation per message to save stack bytes nobody
// keeps around.
#![allow(clippy::large_enum_variant)]

pub mod channels;
pub mod codec;
pub mod enums;
pub mod event;
pub mod id;
pub mod model;
pub mod msg;
pub mod principal;
pub mod pty_wire;
pub mod relay;
pub mod rpc;
pub mod ts;

pub use enums::*;
pub use event::{Event, EventEnvelope};
pub use id::*;
pub use model::*;
pub use msg::*;
pub use principal::*;
pub use rpc::{ErrorCode, Rpc, RpcError, RpcOk};
