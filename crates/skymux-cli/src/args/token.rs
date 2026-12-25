//! The options for a relay's token.

use std::path::PathBuf;

/// The relay's shared secret.
#[derive(clap::Args)]
pub(crate) struct TokenArgs {
    /// The relay's token, or a pass code (the variable or the file keep it out of your shell history)
    #[arg(long, env = "SKYMUX_AUTH_TOKEN", hide_env_values = true)]
    pub(crate) auth_token: Option<String>,
    /// Read the token from a file
    #[arg(long, env = "SKYMUX_AUTH_TOKEN_FILE")]
    pub(crate) auth_token_file: Option<PathBuf>,
}
