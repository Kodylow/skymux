//! `skymux doctor`: checks each step between this computer and a working SkyMux, in order.

use crate::args::DoctorArgs;
use crate::listen_error::{running_status, DEFAULT_CONTROL_LISTEN};
use crate::relay_http::{
    check_token, is_relay_health, send, validate_token, HttpError, RelayUrl, TokenVerdict,
};
use crate::saved;
use anyhow::{anyhow, Context, Result};
use rustls_pki_types::ServerName;
use serde::Serialize;
use skymux_net::{build_client_tls_config, parse_server_name, tune_tcp_stream};
use skymux_proto::api::HEALTH_PATH;
use skymux_proto::{read_frame, write_frame, Frame, FrameType, PROTO_MAGIC};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// Answers 204 with no body, so anything else means the network stepped in.
const PORTAL_CHECK_HOST: &str = "http://connectivitycheck.gstatic.com";
const PORTAL_CHECK_PATH: &str = "/generate_204";
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const RELAY: &str = "Relay";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Ok,
    /// Worth knowing, but not a fault.
    Note,
    Problem,
}

#[derive(Debug, Serialize)]
struct Check {
    name: &'static str,
    outcome: Outcome,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            outcome: Outcome::Ok,
            detail: detail.into(),
            fix: None,
        }
    }

    fn note(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Note,
            ..Self::ok(name, detail)
        }
    }

    fn problem(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            name,
            outcome: Outcome::Problem,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
}

/// How to reach the relay, and what to show it.
enum Target {
    None,
    Token(RelayUrl, Option<String>),
    Certs {
        relay: String,
        server_name: ServerName<'static>,
        tls: Arc<rustls::ClientConfig>,
    },
}

fn choose_target(args: &DoctorArgs) -> Result<Target> {
    if let Some(certs) = args.certs.get() {
        return Ok(Target::Certs {
            relay: args
                .relay
                .clone()
                .context("certificates need --relay host:port to say which relay they are for")?,
            server_name: parse_server_name(&args.server_name)?,
            tls: build_client_tls_config(certs.ca_cert, certs.cert, certs.key)?,
        });
    }
    let saved = saved::load()?;
    let Some(raw) = &args.relay else {
        return Ok(match saved {
            Some(s) => Target::Token(RelayUrl::parse(&s.relay)?, Some(s.auth_token)),
            None => Target::None,
        });
    };
    let url = RelayUrl::parse(raw)?;
    let token = args.token.resolve()?.or_else(|| {
        saved
            .filter(|s| RelayUrl::parse(&s.relay).is_ok_and(|u| u.ws_url() == url.ws_url()))
            .map(|s| s.auth_token)
    });
    Ok(Target::Token(url, token))
}

/// Runs every check and prints the results. Fails if any check found a problem.
pub(crate) async fn run_doctor(args: &DoctorArgs) -> Result<()> {
    let target = choose_target(args)?;
    let json = args.json;

    // Independent, and each can take seconds on a satellite link.
    let (internet, relay, local) = tokio::join!(
        check_internet(PORTAL_CHECK_HOST),
        check_relay(target),
        check_this_computer()
    );
    let checks: Vec<Check> = std::iter::once(internet)
        .chain(relay)
        .chain(local)
        .collect();
    let problems = checks
        .iter()
        .filter(|c| c.outcome == Outcome::Problem)
        .count();

    if json {
        let report = serde_json::json!({ "ok": problems == 0, "checks": checks });
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        for c in &checks {
            let mark = match c.outcome {
                Outcome::Ok => "✓",
                Outcome::Note => "•",
                Outcome::Problem => "✗",
            };
            println!("{mark} {:<14} {}", c.name, c.detail);
            if let Some(fix) = &c.fix {
                println!("  {:<14} → {fix}", "");
            }
        }
        println!();
    }
    match problems {
        0 => {
            if !json {
                println!("No problems found.");
            }
            Ok(())
        }
        1 => Err(anyhow!("found 1 problem")),
        n => Err(anyhow!("found {n} problems")),
    }
}

async fn check_internet(probe: &str) -> Check {
    const NAME: &str = "Internet";
    let Ok(url) = RelayUrl::parse(probe) else {
        return Check::note(NAME, "not checked");
    };
    match send(&url, "GET", PORTAL_CHECK_PATH, &[], "").await {
        Ok(r) if r.status == 204 => Check::ok(NAME, "working"),
        Ok(_) => Check::problem(
            NAME,
            "this network answers with its own page",
            "Sign in to the Wi-Fi: open http://neverssl.com in a browser",
        ),
        Err(e) => Check::problem(
            NAME,
            match e {
                HttpError::Lookup { .. } => "can't look up websites",
                _ => "no answer from the internet",
            },
            "Check that Wi-Fi is on and signed in. Open http://neverssl.com in a browser",
        ),
    }
}

async fn check_relay(target: Target) -> Vec<Check> {
    match target {
        Target::None => vec![Check::note(RELAY, "none saved. SkyMux works without one")],
        Target::Token(url, token) => check_token_relay(url, token).await,
        Target::Certs {
            relay,
            server_name,
            tls,
        } => check_cert_relay(&relay, server_name, tls).await,
    }
}

async fn check_cert_relay(
    relay: &str,
    server_name: ServerName<'static>,
    tls: Arc<rustls::ClientConfig>,
) -> Vec<Check> {
    const CERTS: &str = "Certificates";
    let started = Instant::now();
    let tcp = match timeout(STEP_TIMEOUT, TcpStream::connect(relay)).await {
        Ok(Ok(tcp)) => tcp,
        failed => {
            let detail = match failed {
                Ok(Err(e)) => format!("can't reach {relay}: {e}"),
                _ => format!("{relay} took too long to answer"),
            };
            return vec![Check::problem(
                RELAY,
                detail,
                "Check the address, and that the relay is running",
            )];
        }
    };
    let took = started.elapsed().as_millis();
    let reached = Check::ok(RELAY, format!("{relay} answered in {took} ms"));
    let tuning = tune_tcp_stream(&tcp);

    // In TLS 1.3 a refused client certificate only shows once the relay fails to answer.
    let ping = async {
        let mut stream = TlsConnector::from(tls).connect(server_name, tcp).await?;
        stream.write_all(PROTO_MAGIC).await?;
        let sent = Instant::now();
        write_frame(&mut stream, &Frame::ping(1, 0)).await?;
        stream.flush().await?;
        let answer = read_frame(&mut stream).await?;
        anyhow::Ok((answer.frame_type, sent.elapsed()))
    };
    let certs = match timeout(STEP_TIMEOUT, ping).await {
        Ok(Ok((FrameType::WrongVersion, _))) => Check::problem(
            "Version",
            "the relay runs another version of SkyMux",
            "Update SkyMux here and on the relay to the same version",
        ),
        Ok(Ok((FrameType::Pong, delay))) => Check::ok(
            CERTS,
            format!(
                "accepted, {} ms delay, {} congestion control",
                delay.as_millis(),
                tuning.congestion_control
            ),
        ),
        Ok(Ok(_)) => Check::problem(
            RELAY,
            format!("{relay} didn't answer like a SkyMux relay"),
            "Check the address, and that `skymux relay` is what runs there",
        ),
        Ok(Err(e)) => Check::problem(
            CERTS,
            format!("not accepted: {e:#}"),
            "Use files from the same `skymux keygen` run as the relay, and --server-name for its name",
        ),
        Err(_) => Check::problem(
            CERTS,
            "the relay stopped answering",
            "Run `skymux doctor` again",
        ),
    };
    vec![reached, certs]
}

async fn check_token_relay(url: RelayUrl, token: Option<String>) -> Vec<Check> {
    const TOKEN: &str = "Relay token";
    let at = url.authority();
    let started = Instant::now();
    let health = send(&url, "GET", HEALTH_PATH, &[], "").await;
    let took = started.elapsed().as_millis();
    let reached = match health {
        Ok(r) if is_relay_health(&r) => Check::ok(RELAY, format!("{at} answered in {took} ms")),
        Ok(r) => {
            return vec![Check::problem(
                RELAY,
                format!(
                    "{at} answered, but not as a SkyMux relay (HTTP {})",
                    r.status
                ),
                "Check the address, and that `skymux relay` is what runs there",
            )]
        }
        Err(e) => {
            let fix = match e {
                HttpError::Certificate { .. } => {
                    "Sign in to the Wi-Fi first. If that isn't it, renew the relay's certificate"
                }
                HttpError::Lookup { .. } => "Check the address after --relay",
                HttpError::Closed { .. } => {
                    "A relay hangs up for a while after wrong tokens. Wait a minute, then try again"
                }
                _ => "Check that the relay is running, or use `skymux connect --direct`",
            };
            return vec![Check::problem(RELAY, e.to_string(), fix)];
        }
    };

    let Some(token) = token else {
        return vec![reached, Check::note(TOKEN, "none given, so not checked")];
    };
    if let Err(e) = validate_token(&token).and_then(|()| url.require_private()) {
        return vec![
            reached,
            Check::problem(
                TOKEN,
                e.to_string(),
                "Fix the token or address, then try again",
            ),
        ];
    }
    let get_new = "Run `skymux pair` on the relay, then `skymux connect` with the new code";
    let verdict = match check_token(&url, &token).await {
        Ok(TokenVerdict::Accepted) => Check::ok(TOKEN, "accepted"),
        Ok(TokenVerdict::Rejected) => {
            Check::problem(TOKEN, "not accepted, or your pass has ended", get_new)
        }
        Ok(TokenVerdict::Later(status)) => Check::problem(
            TOKEN,
            format!("the relay can't check it right now (HTTP {status})"),
            "Run `skymux doctor` again in a minute",
        ),
        Ok(TokenVerdict::Unexpected(status)) => Check::problem(
            TOKEN,
            format!("the relay refused a WebSocket (HTTP {status})"),
            "If a proxy sits in front of the relay, let it pass WebSocket upgrades",
        ),
        Err(HttpError::Closed { .. }) => Check::problem(
            TOKEN,
            "the relay hung up, which it does for a while after wrong tokens",
            get_new,
        ),
        Err(e) => Check::problem(TOKEN, e.to_string(), "Run `skymux doctor` again"),
    };
    vec![reached, verdict]
}

async fn check_this_computer() -> Vec<Check> {
    const APP: &str = "SkyMux";
    const PORTS: &str = "Local ports";
    const PROXY: &str = "System proxy";

    if let Some(status) = running_status(DEFAULT_CONTROL_LISTEN).await {
        // Direct Mode always reports one; a relay pool reports what is really up.
        let live = status["healthy_carriers"].as_u64().unwrap_or(0);
        return vec![if live > 0 {
            Check::ok(APP, "on")
        } else {
            let why = match status["last_failure"]["reason"].as_str() {
                Some("pass_rejected") => ": it refused the token or pass",
                Some("relay_unreachable") => ": it can't be reached",
                Some("tls_failed") => ": no secure connection could be made",
                _ => "",
            };
            Check::problem(
                APP,
                format!("on, but not connected to its relay{why}"),
                "See the relay check above, or restart with `skymux connect --direct`",
            )
        }];
    }

    let mut checks = vec![Check::note(APP, "off. Turn it on with `skymux connect`")];
    let mut busy = Vec::new();
    for (flag, addr) in [
        ("--socks-listen", "127.0.0.1:1080"),
        ("--http-listen", "127.0.0.1:8080"),
        ("--control-listen", DEFAULT_CONTROL_LISTEN),
    ] {
        if TcpListener::bind(addr).await.is_err() {
            busy.push((flag, addr));
        }
    }
    if busy.is_empty() {
        checks.push(Check::ok(PORTS, "free"));
        // With the ports free, nothing can be answering a proxy setting that points at them.
        if let Some(leftover) = leftover_proxy().await {
            checks.push(leftover);
        } else {
            checks.push(Check::ok(PROXY, "not pointing at SkyMux"));
        }
    } else {
        for (flag, addr) in busy {
            checks.push(Check::problem(
                PORTS,
                format!("another app, or SkyMux itself, is using {addr}"),
                format!("Quit it, or choose another port with {flag}"),
            ));
        }
    }
    checks
}

/// Finds a proxy setting still aimed at SkyMux while SkyMux is off, which breaks all browsing.
async fn leftover_proxy() -> Option<Check> {
    const NAME: &str = "System proxy";
    const DETAIL: &str = "still points at SkyMux, which is off, so pages can't load";
    if cfg!(target_os = "macos") {
        let out = tokio::process::Command::new("scutil")
            .arg("--proxy")
            .output()
            .await
            .ok()?;
        if scutil_points_at_skymux(&String::from_utf8_lossy(&out.stdout)) {
            return Some(Check::problem(NAME, DETAIL, "Run `skymux macos-proxy off`"));
        }
    }
    let name = [
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "all_proxy",
        "ALL_PROXY",
    ]
    .into_iter()
    .find(|n| std::env::var(n).is_ok_and(|v| is_skymux_proxy(&v)))?;
    Some(Check::problem(
        NAME,
        format!("{name} {DETAIL}"),
        format!("Run `unset {name}`, or turn SkyMux on"),
    ))
}

fn is_skymux_proxy(value: &str) -> bool {
    let addr = value.rsplit_once("://").map_or(value, |(_, rest)| rest);
    let addr = addr.trim_end_matches('/');
    [
        "127.0.0.1:1080",
        "127.0.0.1:8080",
        "localhost:1080",
        "localhost:8080",
    ]
    .contains(&addr)
}

/// Reads `scutil --proxy`, whose lines look like `  HTTPSPort : 8080`.
///
/// An auto-config script is not a leftover: when it can't be fetched, browsers go direct.
fn scutil_points_at_skymux(out: &str) -> bool {
    let get = |key: &str| {
        out.lines()
            .filter_map(|l| l.split_once(" : "))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim())
    };
    ["HTTP", "HTTPS", "SOCKS"].iter().any(|kind| {
        get(&format!("{kind}Enable")) == Some("1")
            && is_skymux_proxy(&format!(
                "{}:{}",
                get(&format!("{kind}Proxy")).unwrap_or_default(),
                get(&format!("{kind}Port")).unwrap_or_default()
            ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// Answers every connection with the same bytes.
    async fn server(answer: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let _ = s.read(&mut [0u8; 2048]).await;
                let _ = s.write_all(answer.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_sign_in_page_is_told_apart_from_working_internet() {
        let good = server("HTTP/1.1 204 No Content\r\n\r\n").await;
        assert_eq!(check_internet(&good).await.outcome, Outcome::Ok);
        let portal =
            server("HTTP/1.1 302 Found\r\nLocation: http://wifi/\r\nContent-Length: 0\r\n\r\n")
                .await;
        let check = check_internet(&portal).await;
        assert_eq!(check.outcome, Outcome::Problem);
        assert!(check.fix.unwrap().contains("Sign in"));
    }

    #[tokio::test]
    async fn a_web_server_is_not_mistaken_for_a_relay() {
        let web = server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi").await;
        let checks = check_relay(Target::Token(RelayUrl::parse(&web).unwrap(), None)).await;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].outcome, Outcome::Problem);
    }

    #[test]
    fn leftover_mac_proxy_is_found_only_when_it_is_ours_and_enabled() {
        let ours =
            "<dictionary> {\n  HTTPSEnable : 1\n  HTTPSPort : 8080\n  HTTPSProxy : 127.0.0.1\n}";
        assert!(scutil_points_at_skymux(ours));
        assert!(!scutil_points_at_skymux(
            &ours.replace("Enable : 1", "Enable : 0")
        ));
        assert!(!scutil_points_at_skymux(
            &ours.replace("127.0.0.1", "proxy.corp")
        ));
        assert!(!scutil_points_at_skymux(""));
    }

    #[test]
    fn proxy_variables_match_only_skymux_addresses() {
        for ours in [
            "http://127.0.0.1:8080",
            "socks5h://localhost:1080/",
            "127.0.0.1:1080",
        ] {
            assert!(is_skymux_proxy(ours), "{ours}");
        }
        for other in ["http://127.0.0.1:3128", "http://proxy.corp:8080", ""] {
            assert!(!is_skymux_proxy(other), "{other}");
        }
    }
}
