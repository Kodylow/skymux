//! Which versions of npm packages an install needs, worked out by the relay on the ground.
//!
//! npm asks the registry for every version of every package that it might install. For a small web
//! project those lists take tens of megabytes, and it reads a few lines of each. The relay reads the
//! lists instead, follows the dependencies, and names the versions that npm would choose from. The
//! device then gets the description of each one from the registry itself, over its own encrypted
//! connection. So a relay can name a wrong version, but it can't change what is in one.
//!
//! The client opens a stream with an `ExpressReq` frame that holds a [`PackagesRequest`], packed with
//! zstd. The relay answers with [`PACKAGES`] and a [`PackagesReply`] in JSON, packed the same way.

use serde::{Deserialize, Serialize};

/// First byte of a [`PackagesRequest`]. A page request starts with `{`.
pub const WANTED: u8 = 5;
/// First byte of the answer.
pub const PACKAGES: u8 = 5;
/// Longest request, unpacked.
pub const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// Longest reply, unpacked.
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
/// Most releases in a reply.
pub const MAX_RELEASES: usize = 20_000;

/// A package and the versions of it that will do, in npm's notation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Need {
    pub name: String,
    pub range: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackagesRequest {
    pub wanted: Vec<Need>,
    /// What packages that are installed already ask for. It counts only for packages that are needed
    /// anyway, because npm may have to choose again for those.
    pub if_needed: Vec<Need>,
    /// The version of Node.js, because npm avoids versions that don't support it.
    pub node: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackagesReply {
    Versions(Vec<PackageVersions>),
    /// Holds a sentence for whoever runs the install.
    Failed(String),
    TurnedOff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageVersions {
    pub name: String,
    /// Whether the first of `versions` is the latest release. The device asks the registry too.
    pub starts_with_latest: bool,
    pub versions: Vec<String>,
}
