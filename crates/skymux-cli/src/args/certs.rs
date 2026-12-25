//! The options for certificates.

use std::path::{Path, PathBuf};

/// Certificates from `skymux keygen`, for relays that use them instead of a token.
#[derive(clap::Args)]
#[command(next_help_heading = "Certificates instead of a token")]
pub(crate) struct CertArgs {
    /// Certificate authority file, ca.crt
    #[arg(long, requires_all = ["cert", "key"], hide_short_help = true)]
    ca_cert: Option<PathBuf>,
    /// This side's certificate: relay.crt on the relay, client.crt on a device
    #[arg(long, requires_all = ["ca_cert", "key"], hide_short_help = true)]
    cert: Option<PathBuf>,
    /// This side's key: relay.key on the relay, client.key on a device
    #[arg(long, requires_all = ["ca_cert", "cert"], hide_short_help = true)]
    key: Option<PathBuf>,
}

pub(crate) struct Certs<'a> {
    pub(crate) ca_cert: &'a Path,
    pub(crate) cert: &'a Path,
    pub(crate) key: &'a Path,
}

impl CertArgs {
    pub(crate) fn get(&self) -> Option<Certs<'_>> {
        Some(Certs {
            ca_cert: self.ca_cert.as_deref()?,
            cert: self.cert.as_deref()?,
            key: self.key.as_deref()?,
        })
    }
}
