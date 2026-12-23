//! The control address: the dashboard, and the JSON the apps read.

pub mod routes;
pub mod security;
mod server;
mod state;

pub(crate) use server::run_control_server;
pub(crate) use state::ControlServerState;
