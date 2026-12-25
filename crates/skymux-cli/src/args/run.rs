//! The options of `skymux run`.

use std::ffi::OsString;

#[derive(clap::Args)]
pub(crate) struct RunArgs {
    /// Address of SkyMux's HTTP proxy, if `skymux connect` was given another one
    #[arg(long, env = "SKYMUX_HTTP_PROXY", default_value = "127.0.0.1:8080")]
    pub(crate) http_proxy: String,
    /// The program to run, and what to pass to it
    #[arg(
        value_name = "COMMAND",
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub(crate) command: Vec<OsString>,
}
