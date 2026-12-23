//! Asking ahead: the relay finds out which files a site's front page needs, and starts encrypted
//! connections to the hosts that serve them, so that a browser on the device needs fewer round
//! trips. The relay never holds a key. It loads the front page as a stranger would, without cookies
//! or the address the person typed, and learns nothing but the site's name, which it sees anyway.
//!
//! Every request is an ordinary stream to [`AHEAD_HOST`]. It starts with an [`AheadRequest`] in JSON
//! after its length as a little-endian `u32`.
//!
//! [`AheadRequest::Files`] is answered with blocks as the relay finds files. A block is a length as
//! a little-endian `u32`, then a JSON list of [`AheadFile`] compressed with zstd.
//!
//! [`AheadRequest::Connect`] is followed by a TLS client hello for a host that does not exist. The
//! relay puts in the name of a host that the page needs and sends it there. It answers with that
//! name after its length as one byte, and from then on carries bytes both ways. The device made the
//! hello and alone has its key, so it finishes the handshake as if it had sent the hello itself, and
//! checks the certificate for the name it was told. The stream ends without an answer when the page
//! needs no more hosts.

use serde::{Deserialize, Serialize};

/// The destination that means the relay itself. No real host can have this name.
pub const AHEAD_HOST: &str = "ahead.invalid";
pub const AHEAD_PORT: u16 = 443;

/// Longest [`AheadRequest`] in JSON.
pub const MAX_AHEAD_REQUEST_BYTES: usize = 1024;
/// Longest TLS client hello that the relay sends on.
pub const MAX_HELLO_BYTES: usize = 4 * 1024;
/// Hosts of one page that the relay connects to.
pub const MAX_AHEAD_HOSTS: usize = 8;
/// Files of one page that are worth asking for ahead.
pub const MAX_AHEAD_FILES: usize = 150;
/// Longest block of files, before and after decompression.
pub const MAX_AHEAD_BLOCK_BYTES: usize = 256 * 1024;

/// All requests about one site in one session share what the relay finds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AheadRequest {
    Files {
        site: String,
        /// Whether to load the page as a phone does.
        mobile: bool,
    },
    Connect {
        site: String,
        mobile: bool,
        /// Which of the hosts, counted from 0.
        place: usize,
        hello_len: usize,
    },
}

/// What a file is for, the most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FileKind {
    /// Nothing shows before these have arrived.
    Style,
    /// Holds up the page where it stands.
    BlockingScript,
    Script,
    Font,
    Image,
    /// Runs whenever it arrives, such as a page counter.
    LateScript,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AheadFile {
    pub url: String,
    pub kind: FileKind,
    /// The page asks for it in a way that names the page's origin.
    pub cors: bool,
}
