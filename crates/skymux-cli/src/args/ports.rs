//! The options for a relay on more than one port.

use clap::Args;

#[derive(Args, Debug)]
pub(crate) struct PortArgs {
    /// Also listen here, separated by commas. Some networks block or break one port, and devices
    /// then use the other
    #[arg(
        long,
        env = "SKYMUX_ALSO_LISTEN",
        value_name = "ADDRESSES",
        value_delimiter = ','
    )]
    pub(crate) also_listen: Vec<String>,
    /// Every port devices can reach this relay on, separated by commas, if a front end such as
    /// Caddy listens for it
    #[arg(
        long,
        env = "SKYMUX_PUBLIC_PORTS",
        value_name = "PORTS",
        value_delimiter = ','
    )]
    pub(crate) public_ports: Vec<u16>,
}
