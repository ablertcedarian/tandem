//! tandem L2: frames, channels, credits and priorities over any ordered byte stream.

pub mod frame;
pub mod mux;

pub use frame::{Flags, Frame, FrameError, FrameType, MAX_PAYLOAD, OpenParams, Priority};
pub use mux::{
    CONTROL_CHANNEL, ChannelOptions, INITIAL_WINDOW, MAX_COMPRESSIBLE_CHUNK, Mux, MuxError,
    MuxEvent, RESERVED_CONTROL, RESERVED_EVENTS, Side,
};
