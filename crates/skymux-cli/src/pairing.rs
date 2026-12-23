use crate::args::PairArgs;
use crate::private_file::write_private_file;
use crate::relay_http::{is_relay_health, send, validate_token, RelayUrl};
use anyhow::{anyhow, Context, Result};
use std::path::Path;

/// The hosted relay that phones use when no other is given.
pub(crate) const DEFAULT_RELAY: &str = "https://skymux.replit.app";

pub(crate) fn write_pairing_bundle(path: &Path, bundle: &serde_json::Value) -> Result<()> {
    let json = serde_json::to_string(bundle)?;
    write_private_file(path, format!("{json}\n").as_bytes())
}

pub(crate) async fn run_pair(args: PairArgs) -> Result<()> {
    let token = args.token.resolve()?;
    match &args.relay {
        Some(relay) if args.bundle => print_bundle(&args, relay, token),
        relay => {
            let token = token.ok_or_else(|| {
                anyhow!(
                    "this needs the token the relay was started with. Set SKYMUX_AUTH_TOKEN, \
                     or use --auth-token-file"
                )
            })?;
            print_code(relay.as_deref(), args.address.as_deref(), &token).await
        }
    }
}

/// Writes the relay's address and credentials as one JSON file for the phone apps.
fn print_bundle(args: &PairArgs, relay: &str, token: Option<String>) -> Result<()> {
    let mut bundle = serde_json::json!({
        "schema": "skymux-pair-v1",
        "server_name": args.server_name,
        "carriers": args.carriers,
    });
    if relay.contains("://") {
        let token = token.ok_or_else(|| {
            anyhow!("{relay} needs its token. Set SKYMUX_AUTH_TOKEN, or use --auth-token-file")
        })?;
        bundle["relay"] = RelayUrl::parse(relay)?.ws_url().into();
        bundle["auth_token"] = token.into();
    } else {
        let read_pki = |name: &str| {
            let path = args.pki_dir.join(name);
            std::fs::read_to_string(&path).with_context(|| {
                format!(
                    "can't read {}. Create certificates with `skymux keygen`, point to them with \
                     --pki-dir, or give an https:// relay",
                    path.display()
                )
            })
        };
        bundle["relay"] = relay.into();
        bundle["ca_cert_pem"] = read_pki("ca.crt")?.into();
        bundle["client_cert_pem"] = read_pki("client.crt")?.into();
        bundle["client_key_pem"] = read_pki("client.key")?.into();
    }
    if let Some(path) = &args.out {
        write_pairing_bundle(path, &bundle)?;
        println!(
            "Wrote {}. It holds a secret, so delete it once used.",
            path.display()
        );
    } else {
        println!("{bundle}");
    }
    Ok(())
}

/// Issues a 6-digit code on `relay`, or on the relay running on this computer.
///
/// `address` is how devices reach the relay, when that differs from where the code is issued.
async fn print_code(relay: Option<&str>, address: Option<&str>, auth_token: &str) -> Result<()> {
    validate_token(auth_token)?;
    let url = match relay {
        Some(raw) => RelayUrl::parse(raw)?,
        None => find_local_relay().await.ok_or_else(|| {
            anyhow!(
                "no relay is running on this computer. Say which one: \
                 skymux pair --relay https://relay.example.com"
            )
        })?,
    };
    url.require_private()?;
    let public = match address {
        Some(raw) => Some(RelayUrl::parse(raw)?),
        None if url.is_loopback() => None,
        None => Some(url.clone()),
    };
    let at = url.authority();
    let bearer = format!("Bearer {auth_token}");
    let resp = send(
        &url,
        "POST",
        "/pair/issue",
        &[("Authorization", &bearer)],
        "",
    )
    .await?;
    match resp.status {
        200 => {}
        401 => {
            return Err(anyhow!(
            "{at} didn't accept this token. Use the SKYMUX_AUTH_TOKEN the relay was started with"
        ))
        }
        status => return Err(anyhow!("{at} didn't issue a code (HTTP {status})")),
    }
    let parsed = resp
        .json()
        .ok_or_else(|| anyhow!("{at} didn't answer like a SkyMux relay"))?;
    let formatted = parsed["code"]
        .as_str()
        .ok_or_else(|| anyhow!("{at} answered without a code"))?;
    let raw_code = parsed["raw_code"].as_str().unwrap_or(formatted);
    let ttl = parsed["expires_in_secs"].as_u64().unwrap_or(300);

    println!("This code works once, for {} minutes:\n", ttl / 60);
    println!("  Code   {formatted}");
    let Some(public) = public else {
        println!(
            "\nEnter it in the SkyMux app with this relay's public address. On a laptop, run:"
        );
        println!("  skymux connect {formatted} --relay https://YOUR-RELAY-ADDRESS");
        println!("\nFor a link and a QR code, add --address YOUR-RELAY-ADDRESS.");
        return Ok(());
    };
    let public = public.authority();
    let link = format!("skymux://pair?relay={public}&code={raw_code}");
    println!("  Link   {link}");
    println!("\nPhone: scan this, or enter the code in the SkyMux app.\n");
    println!("{}", qr_square(&link)?);
    println!("\nLaptop: skymux connect {formatted} --relay https://{public}");
    Ok(())
}

/// Draws `text` as a QR code, black on white whatever the terminal's own colours are.
fn qr_square(text: &str) -> Result<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::new(text).map_err(|e| anyhow!("can't draw the QR code: {e}"))?;
    let square = code.render::<Dense1x2>().build();
    let rows: Vec<_> = square
        .lines()
        .map(|row| format!("\x1b[30;107m{row}\x1b[0m"))
        .collect();
    Ok(rows.join("\n"))
}

/// Looks for a relay on this computer, on the ports `relay` and the guides use.
async fn find_local_relay() -> Option<RelayUrl> {
    let from_listen = std::env::var("SKYMUX_LISTEN")
        .ok()
        .and_then(|l| l.rsplit_once(':').and_then(|(_, p)| p.parse().ok()));
    let from_port = std::env::var("PORT").ok().and_then(|p| p.parse().ok());
    let ports = from_listen
        .into_iter()
        .chain(from_port)
        .chain([8080u16, 5000, 443]);
    for port in ports {
        let Ok(url) = RelayUrl::parse(&format!("http://127.0.0.1:{port}")) else {
            continue;
        };
        // Identify the relay before the caller sends it the token.
        if matches!(send(&url, "GET", "/health", &[], "").await, Ok(r) if is_relay_health(&r)) {
            return Some(url);
        }
    }
    None
}

/// Whether `text` is a 6-digit code as people type it, such as `482-917`.
pub(crate) fn is_pair_code(text: &str) -> bool {
    let digits: Vec<char> = text.chars().filter(|c| !matches!(c, '-' | ' ')).collect();
    digits.len() == 6 && digits.iter().all(char::is_ascii_digit)
}

/// Reads a `skymux://pair?relay=…&code=…` link. `None` means the text isn't such a link.
pub(crate) fn parse_pair_link(text: &str) -> Result<Option<(RelayUrl, String)>> {
    let Some(query) = text.trim().strip_prefix("skymux://pair?") else {
        return Ok(None);
    };
    let field = |name: &str| {
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| {
                v.replace("%3A", ":")
                    .replace("%3a", ":")
                    .replace("%2F", "/")
                    .replace("%2f", "/")
            })
    };
    match (field("relay"), field("code")) {
        (Some(relay), Some(code)) if is_pair_code(&code) => {
            Ok(Some((RelayUrl::parse(&relay)?, code)))
        }
        // An unquoted & ends the command in a shell, which drops the code.
        _ => Err(anyhow!(
            "that link is incomplete. Put it in quotes: skymux connect 'skymux://pair?relay=…&code=…'"
        )),
    }
}

fn claim_refused(relay: &str, reason: Option<&str>) -> anyhow::Error {
    let problem = match reason {
        Some("unknown") => {
            return anyhow!(
                "{relay} doesn't know that code. Check the digits and the relay address"
            )
        }
        Some("expired") => "that code has expired",
        Some("used") => "that code was already used",
        Some("cancelled") => "that code was cancelled",
        _ => "that code didn't work. Codes last 5 minutes and work once",
    };
    anyhow!("{problem}. Get a new one with `skymux pair` on the relay")
}

/// Trades a 6-digit code for the relay's token.
pub(crate) async fn claim_code(url: RelayUrl, code: &str) -> Result<(RelayUrl, String)> {
    url.require_private()?;
    let at = url.authority();
    let body = serde_json::json!({ "code": code }).to_string();
    let json = [("Content-Type", "application/json")];
    let resp = send(&url, "POST", "/pair/claim", &json, &body).await?;
    match resp.status {
        200 => {}
        401 => {
            let reason = resp
                .json()
                .and_then(|r| r["reason"].as_str().map(String::from));
            return Err(claim_refused(&at, reason.as_deref()));
        }
        429 => {
            return Err(anyhow!(
                "too many tries at {at}. Wait a minute, then try again"
            ))
        }
        status => {
            return Err(anyhow!(
                "{at} answered, but not as a SkyMux relay (HTTP {status}). Check the address"
            ))
        }
    }
    let parsed = resp
        .json()
        .ok_or_else(|| anyhow!("{at} didn't answer like a SkyMux relay"))?;
    let token = parsed["auth_token"]
        .as_str()
        .ok_or_else(|| anyhow!("{at} accepted the code but sent no token"))?;
    validate_token(token)?;
    let url = match parsed["ws_path"].as_str() {
        Some(path) => url.with_ws_path(path)?,
        None => url,
    };
    Ok((url, token.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_links_are_recognised_as_people_paste_them() {
        for code in ["482-917", "482917", "482 917"] {
            assert!(is_pair_code(code), "{code}");
        }
        for other in ["48291", "4829170", "relay.example.com", "482-91a"] {
            assert!(!is_pair_code(other), "{other}");
        }
        let link = "skymux://pair?relay=r.example%3A8443&code=482917";
        let (url, code) = parse_pair_link(link).unwrap().unwrap();
        assert_eq!(url.ws_url(), "wss://r.example:8443/mux");
        assert_eq!(code, "482917");
        assert!(parse_pair_link("relay.example.com").unwrap().is_none());
        // What the shell leaves when the link isn't quoted.
        let err = parse_pair_link("skymux://pair?relay=r.example").unwrap_err();
        assert!(err.to_string().contains("quotes"), "{err}");
    }
}
