//! The options of `skymux fix`.

use super::certs::CertArgs;
use super::token::TokenArgs;

/// Options of `skymux fix`.
#[derive(clap::Args)]
pub(crate) struct FixArgs {
    /// A website that is slow, such as example.com
    pub(crate) website: Option<String>,
    /// Try Boost with this relay instead of the saved one
    #[arg(long)]
    pub(crate) relay: Option<String>,
    #[command(flatten)]
    pub(crate) token: TokenArgs,
    /// Only look for the cause, and try nothing
    #[arg(long)]
    pub(crate) check_only: bool,
    /// Only check SkyMux itself: the relay, how it lets you in, and this computer's ports and proxy
    #[arg(long)]
    pub(crate) setup_only: bool,
    #[command(flatten)]
    pub(crate) certs: CertArgs,
    /// Name in the relay's certificate
    #[arg(long, default_value = "localhost", hide_short_help = true)]
    pub(crate) server_name: String,
    /// What the Wi-Fi radio says, from the Mac app: the command can't ask it there
    #[arg(long, hide = true, allow_negative_numbers = true)]
    pub(crate) signal_dbm: Option<i32>,
    /// The frequency of the Wi-Fi channel, from the Mac app as well
    #[arg(long, hide = true)]
    pub(crate) frequency_mhz: Option<u32>,
    /// Rich Wi-Fi radio info as JSON, from the Mac app
    #[arg(long, hide = true)]
    pub(crate) radio_json: Option<String>,
    /// Print the results as JSON
    #[arg(long)]
    pub(crate) json: bool,
}
