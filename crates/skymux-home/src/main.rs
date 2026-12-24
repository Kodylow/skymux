//! Keeps a home's internet quick for every device while someone uploads or downloads.
//!
//! Runs on the router, or on a Linux computer that the home's traffic passes through. It finds the
//! line's speed from the traffic itself and keeps the queue out of the modem, where one backup or
//! game download would hold up everyone.

#[cfg(target_os = "linux")]
mod args;
#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod delay;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod ping;
#[cfg(target_os = "linux")]
mod rate;
#[cfg(target_os = "linux")]
mod run;
#[cfg(target_os = "linux")]
mod service;
#[cfg(target_os = "linux")]
mod shaper;
#[cfg(target_os = "linux")]
mod state;

use std::process::ExitCode;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let done = match args::read(std::env::args().skip(1)) {
        Ok(args::Command::Help) => {
            print!("{}", args::HELP);
            Ok(())
        }
        Ok(args::Command::Version) => {
            println!("skymux-home {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Ok(args::Command::On(options)) => service::on(&options),
        Ok(args::Command::Off) => service::off(),
        Ok(args::Command::Status) => state::print(),
        Ok(args::Command::Run(options)) => run::run(&options),
        Err(e) => Err(e),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("error: skymux-home runs on your router, or on a Linux computer that acts as one");
    ExitCode::FAILURE
}
