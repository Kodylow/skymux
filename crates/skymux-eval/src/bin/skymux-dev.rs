//! Benchmarks, checks and the hosted preview. They drive the `skymux` program built next to this
//! one, so what they test is what ships.

use anyhow::Result;
use clap::{Parser, Subcommand};
use skymux_eval::fake_enclave::FakeEnclave;
use skymux_relay::{run_sealed, RelayConfig};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "skymux-dev", version, about = "SkyMux development tools")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Benchmark against a simulated 600 ms satellite link
    EvalGeo {
        /// Where to write the results
        #[arg(long, default_value = "generated-artifacts/geo_eval.json")]
        out: PathBuf,
    },
    /// Serve test files for benchmarks
    BenchOrigin {
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1:19999")]
        listen: String,
    },
    /// Generate load through a SOCKS5 proxy
    BenchLoad {
        #[arg(long)]
        socks: String,
        #[arg(long)]
        origin_host: String,
        #[arg(long)]
        origin_port: u16,
        #[arg(long, default_value = "/bulk8m")]
        path: String,
        #[arg(long, default_value_t = 8)]
        concurrency: usize,
        #[arg(long, default_value_t = 8)]
        requests: usize,
    },
    /// Run sealed Express without the hardware that protects it, to test and time it
    FakeSealedExpress {
        /// Address to listen on, for `skymux relay --sealed-express`
        #[arg(long, default_value = "127.0.0.1:8445")]
        listen: String,
        /// Where to write the file for `skymux connect --sealed-express`
        #[arg(long)]
        trust_out: PathBuf,
        /// Extra certificate authority for the websites
        #[arg(long)]
        edge_ca_cert: Option<PathBuf>,
        /// Load pages from private addresses
        #[arg(long)]
        allow_private: bool,
    },
    /// Run a program on the far side of a recorded connection (Linux, as root)
    #[cfg(target_os = "linux")]
    Link(skymux_eval::recorded::Options),
    /// Attack a running relay and client, and check the security rules in the source
    SecurityCheck,
    /// Check that no code uses a layer above its own, and draw the layers
    Layers {
        /// Web page to write the graph to
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Run the compiled C test against a temporary relay
    FfiCheck {
        /// Compiled test program
        #[arg(long, default_value = "/tmp/skymux_test_ffi")]
        harness: PathBuf,
    },
    /// Run the hosted preview, or the relay on Replit
    ReplitRun {
        /// Port to listen on, from 1 to 65535
        #[arg(long, env = "PORT", default_value = "5000", value_parser = parse_port)]
        port: NonZeroU16,
        /// geo-demo, demo or relay-ws
        #[arg(long, env = "SKYMUX_MODE")]
        mode: Option<String>,
    },
}

fn parse_port(raw: &str) -> Result<NonZeroU16, String> {
    raw.trim()
        .parse()
        .map_err(|_| "expected a whole number in 1..=65535".to_string())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cmd = Cli::parse().cmd;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    match cmd {
        Cmd::EvalGeo { out } => skymux_eval::bench::run_geo_eval(&out).await,
        Cmd::BenchOrigin { listen } => skymux_eval::load::run_bench_origin(&listen).await,
        Cmd::BenchLoad {
            socks,
            origin_host,
            origin_port,
            path,
            concurrency,
            requests,
        } => {
            skymux_eval::load::run_bench_load(
                &socks,
                &origin_host,
                origin_port,
                &path,
                concurrency,
                requests,
            )
            .await
        }
        Cmd::FakeSealedExpress {
            listen,
            trust_out,
            edge_ca_cert,
            allow_private,
        } => {
            let enclave = FakeEnclave::new([[1; 48]; 3])?;
            std::fs::write(trust_out, enclave.trust_file())?;
            let mut config = RelayConfig {
                listen_addr: listen,
                edge_ca_cert,
                ..RelayConfig::default()
            };
            config.egress_policy.allow_private = allow_private;
            config.egress_policy.allowed_ports = Some(vec![443]);
            run_sealed(config, Arc::new(enclave)).await
        }
        #[cfg(target_os = "linux")]
        Cmd::Link(options) => {
            let status = skymux_eval::recorded::run(options).await?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Cmd::SecurityCheck => skymux_eval::security_check::run_security_check().await,
        Cmd::Layers { out } => skymux_eval::layers::run(out.as_deref()),
        Cmd::FfiCheck { harness } => skymux_eval::ffi_check::run_ffi_check(&harness).await,
        Cmd::ReplitRun { port, mode } => {
            skymux_eval::preview::run_replit_supervisor(port.get(), mode).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_port;

    #[test]
    fn ports_are_whole_numbers_above_zero() {
        assert_eq!(parse_port("1").unwrap().get(), 1);
        assert_eq!(parse_port(" 65535 ").unwrap().get(), 65535);
        for bad in ["", "   ", "0", "000", "-1", "abc", "65536"] {
            assert!(parse_port(bad).is_err(), "{bad:?}");
        }
    }
}
