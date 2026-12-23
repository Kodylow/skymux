//! Experimental QUIC transport for SkyMux carriers (off by default, `quic` cargo feature).
//!
//! Every mux stream gets its own QUIC stream, so one lost packet only delays the stream it
//! belongs to. The SKM1 frame format is unchanged: each QUIC stream carries the protocol
//! magic followed by the frames of a single stream id, which lets the relay serve it with the
//! same carrier handler it uses for TCP. Stream id 0 (ping/pong) has a QUIC stream of its own.
//!
//! See `docs/quic-experiment.md` for measurements and for when this is worth enabling.

mod bridge;
mod gate;
mod priority;
mod satellite;
mod tuning;

pub use bridge::client_bridge;
pub use gate::{QuicGate, QuicSettings};
pub use priority::{PrioritySend, SendQueue};
pub use tuning::{client_config, server_config, CongestionControl, QuicTuning, ALPN};

pub use quinn;
