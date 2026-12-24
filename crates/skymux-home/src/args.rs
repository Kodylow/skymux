//! The command line.

use anyhow::{bail, Context, Result};
use std::net::Ipv4Addr;

pub const HELP: &str = "\
Keep a home's internet quick for every device while someone uploads or downloads.
Runs on your router, or on a Linux computer that acts as one.

Usage: skymux-home <command> [options]

  on       Turn it on, now and after every restart
  off      Turn it off and remove what `on` set up
  status   Show what it does at the moment
  run      Run it in this window until you press Ctrl-C

Options for `on` and `run`
  --interface NAME   The network card that leads to the internet (default: found by itself)
  --ping A,B,C       Addresses to measure the delay to (default: 1.1.1.1, 8.8.8.8 and 9.9.9.9)
  --log              Also print every change of the speed limits

  -h, --help         Show this help
  -V, --version      Show the version
";

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub interface: Option<String>,
    pub ping: Vec<Ipv4Addr>,
    pub log: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            interface: None,
            // Cloudflare, Google and Quad9.
            ping: [[1; 4], [8; 4], [9; 4]].map(Ipv4Addr::from).to_vec(),
            log: false,
        }
    }
}

impl Options {
    /// The same options as arguments, for the service that starts after a restart.
    pub fn to_args(&self) -> String {
        let ping: Vec<_> = self.ping.iter().map(Ipv4Addr::to_string).collect();
        let mut args = format!("--ping {}", ping.join(","));
        if let Some(interface) = &self.interface {
            args += &format!(" --interface {interface}");
        }
        args
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    On(Options),
    Off,
    Status,
    Run(Options),
}

pub fn read(args: impl Iterator<Item = String>) -> Result<Command> {
    let mut command = None;
    let mut options = Options::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .with_context(|| format!("{arg} needs a value after it"))
        };
        match arg.as_str() {
            "-h" | "--help" | "help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--log" => options.log = true,
            "--interface" => options.interface = Some(interface_name(value()?)?),
            "--ping" => options.ping = addresses(&value()?)?,
            "on" | "off" | "status" | "run" if command.is_none() => command = Some(arg),
            _ => bail!("don't know `{arg}`. See `skymux-home --help`"),
        }
    }
    let command = match command.as_deref() {
        None => return Ok(Command::Help),
        Some("on") => Command::On(options),
        Some("run") => Command::Run(options),
        Some(other) => {
            if options != Options::default() {
                bail!("`{other}` takes no options");
            }
            if other == "off" {
                Command::Off
            } else {
                Command::Status
            }
        }
    };
    Ok(command)
}

/// The name ends up in a file path and in the service's start line.
fn interface_name(name: String) -> Result<String> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "-_.@".contains(c);
    if name.is_empty() || name.len() > 15 || name.starts_with(['.', '-']) || !name.chars().all(ok) {
        bail!("`{name}` isn't the name of a network card");
    }
    Ok(name)
}

fn addresses(list: &str) -> Result<Vec<Ipv4Addr>> {
    let list: Vec<Ipv4Addr> = list
        .split(',')
        .map(|a| {
            a.trim()
                .parse()
                .with_context(|| format!("`{a}` isn't an address like 1.1.1.1"))
        })
        .collect::<Result<_>>()?;
    if list.len() > 8 {
        bail!("8 addresses to ping are enough");
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Command> {
        read(line.split_whitespace().map(String::from))
    }

    #[test]
    fn the_service_starts_with_the_options_given_to_on() {
        let given = parse("on --interface eth0.2 --ping 192.0.2.1,192.0.2.2").unwrap();
        let Command::On(options) = &given else {
            panic!("{given:?}");
        };
        let line = format!("run {}", options.to_args());
        assert_eq!(parse(&line).unwrap(), Command::Run(options.clone()));
    }

    #[test]
    fn refuses_what_it_does_not_understand() {
        for line in [
            "on --interface ../../etc",
            "on --interface a;reboot",
            "on --interface",
            "run --ping one.example",
            "status --log",
            "on off",
            "--speed 5",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
        assert_eq!(parse("").unwrap(), Command::Help);
        assert_eq!(parse("off").unwrap(), Command::Off);
    }
}
