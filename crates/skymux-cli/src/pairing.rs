use crate::config::resolve_secret_value;
use crate::private_file::write_private_file;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) fn write_pairing_bundle(path: &Path, bundle: &serde_json::Value) -> Result<()> {
    let json = serde_json::to_string(bundle)?;
    write_private_file(path, format!("{json}\n").as_bytes())
}

pub(crate) fn run_pair(
    relay: String,
    server_name: String,
    pki_dir: PathBuf,
    auth_token: Option<String>,
    auth_token_file: Option<PathBuf>,
    carriers: usize,
    out: Option<PathBuf>,
) -> Result<()> {
    let resolved_auth_token = resolve_secret_value(auth_token, auth_token_file, "auth-token")?;
    let bundle = if relay.starts_with("ws://") || relay.starts_with("wss://") {
        let tok = resolved_auth_token.ok_or_else(|| {
            anyhow!(
                "SKYMUX_AUTH_TOKEN, --auth-token-file, or --auth-token required for ws:// or wss:// pairing"
            )
        })?;
        serde_json::json!({
            "schema": "skymux-pair-v1",
            "relay": relay,
            "server_name": server_name,
            "carriers": carriers,
            "auth_token": tok,
        })
    } else {
        let ca_pem = std::fs::read_to_string(pki_dir.join("ca.crt"))?;
        let cert_pem = std::fs::read_to_string(pki_dir.join("client.crt"))?;
        let key_pem = std::fs::read_to_string(pki_dir.join("client.key"))?;
        serde_json::json!({
            "schema": "skymux-pair-v1",
            "relay": relay,
            "server_name": server_name,
            "carriers": carriers,
            "ca_cert_pem": ca_pem,
            "client_cert_pem": cert_pem,
            "client_key_pem": key_pem,
        })
    };
    if let Some(out_path) = out {
        write_pairing_bundle(&out_path, &bundle)?;
        println!(
            "Wrote SkyMux pairing bundle to {} (0600)",
            out_path.display()
        );
    } else {
        println!("{}", serde_json::to_string(&bundle)?);
    }
    Ok(())
}

pub(crate) async fn run_pair_code(relay_raw: &str, auth_token: &str) -> Result<()> {
    let trimmed = relay_raw.trim();
    let (use_tls, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("ws://") {
        (false, r)
    } else {
        (true, trimmed)
    };

    let authority = rest.split('/').next().unwrap_or(rest).trim();
    if authority.is_empty() {
        return Err(anyhow!("invalid relay host: {relay_raw:?}"));
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port_num) = p.parse::<u16>() {
            (h.to_string(), port_num)
        } else {
            (authority.to_string(), if use_tls { 443 } else { 80 })
        }
    } else {
        (authority.to_string(), if use_tls { 443 } else { 80 })
    };

    if !use_tls && host != "127.0.0.1" && host != "localhost" && host != "::1" {
        return Err(anyhow!(
            "refusing plaintext http:// pairing against non-loopback host {host:?}; use https://"
        ));
    }

    let req = format!(
        "POST /pair/issue HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {auth_token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );

    let tcp = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| anyhow!("timed out connecting to {authority}"))??;

    let mut raw_resp = Vec::new();
    if use_tls {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
        let server_name = rustls_pki_types::ServerName::try_from(host.clone())
            .map_err(|_| anyhow!("invalid TLS server name: {host:?}"))?;
        let mut stream =
            tokio::time::timeout(Duration::from_secs(10), connector.connect(server_name, tcp))
                .await
                .map_err(|_| anyhow!("TLS handshake timed out for {authority}"))??;
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw_resp))
            .await?;
    } else {
        let mut stream = tcp;
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw_resp))
            .await?;
    }

    let resp_str = String::from_utf8_lossy(&raw_resp);
    let (head, body) = resp_str
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from {authority}"))?;
    let status_line = head.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") {
        return Err(anyhow!(
            "relay rejected /pair/issue ({status_line}): {}",
            body.trim()
        ));
    }

    let parsed: serde_json::Value = serde_json::from_str(body.trim())?;
    let formatted = parsed
        .get("code")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing code in /pair/issue response"))?;
    let raw_code = parsed
        .get("raw_code")
        .and_then(|v| v.as_str())
        .unwrap_or(formatted);
    let ttl = parsed
        .get("expires_in_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(300);

    println!(
        "SkyMux One-Time Pairing Code (valid for {} min):\n",
        ttl / 60
    );
    println!("  Code:        {formatted}");
    println!("  Magic Link:  skymux://pair?relay={authority}&code={raw_code}");
    Ok(())
}
