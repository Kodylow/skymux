use super::{is_non_loopback_listen_addr, resolve_secret_value};
use anyhow::{anyhow, Result};
use skymux_client::{ClientListenConfig, ProxyAuth};
use skymux_proto::build_https_server_tls_config;
use std::path::PathBuf;

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_client_listen_config(
    socks_listen: String,
    http_listen: String,
    accel_listen: Option<String>,
    control_listen: Option<String>,
    proxy_auth: Option<String>,
    proxy_auth_file: Option<PathBuf>,
    control_auth_token: Option<String>,
    control_auth_token_file: Option<PathBuf>,
    control_tls_cert: Option<PathBuf>,
    control_tls_key: Option<PathBuf>,
    allow_insecure_control_http: bool,
    lan_share: bool,
) -> Result<(ClientListenConfig, bool)> {
    let control_tls = match (control_tls_cert, control_tls_key) {
        (Some(cert), Some(key)) => Some(build_https_server_tls_config(&cert, &key)?),
        (Some(_), None) | (None, Some(_)) => {
            return Err(anyhow!(
                "--control-tls-cert and --control-tls-key must be provided together"
            ));
        }
        (None, None) => None,
    };
    let resolved_control_token = resolve_secret_value(
        control_auth_token,
        control_auth_token_file,
        "control-auth-token",
    )?;
    let resolved_proxy_auth_raw = resolve_secret_value(proxy_auth, proxy_auth_file, "proxy-auth")?;

    let rewrite_lan = |addr: String| -> String {
        if lan_share {
            addr.replacen("127.0.0.1:", "0.0.0.0:", 1)
        } else {
            addr
        }
    };
    let socks_listen = rewrite_lan(socks_listen);
    let http_listen = rewrite_lan(http_listen);
    let accel_listen = accel_listen.map(rewrite_lan);
    let ctrl = match control_listen {
        Some(c) => Some(rewrite_lan(c)),
        None if lan_share => Some("0.0.0.0:19840".to_string()),
        None => None,
    };

    let requires_proxy_auth = lan_share
        || is_non_loopback_listen_addr(&socks_listen)
        || is_non_loopback_listen_addr(&http_listen)
        || accel_listen
            .as_deref()
            .is_some_and(is_non_loopback_listen_addr);

    let (parsed_proxy_auth, generated_session_auth) = match resolved_proxy_auth_raw {
        Some(raw) => (Some(ProxyAuth::parse_colon_pair(&raw)?), false),
        None if requires_proxy_auth => (Some(ProxyAuth::generate_session()?), true),
        None => (None, false),
    };

    Ok((
        ClientListenConfig {
            socks_listen,
            http_listen,
            accel_listen,
            control_listen: ctrl,
            proxy_auth: parsed_proxy_auth,
            lan_share,
            control_auth_token: resolved_control_token,
            control_tls,
            allow_insecure_control_http,
            ..ClientListenConfig::default()
        },
        generated_session_auth,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Cmd};
    use clap::Parser;
    use skymux_proto::generate_mtls_pki;
    use std::fs;

    #[test]
    fn client_cli_parses_control_tls_flags_and_validates_cert_key_pair() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("skymux-cli-tls-{}-{unique}", std::process::id()));
        generate_mtls_pki(&dir, &["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
        let cert_path = dir.join("relay.crt");
        let key_path = dir.join("relay.key");

        let cli = Cli::try_parse_from([
            "skymux",
            "client",
            "--relay",
            "wss://relay.example.com/ws",
            "--lan-share",
            "--control-auth-token",
            "secret-token",
            "--control-tls-cert",
            cert_path.to_str().unwrap(),
            "--control-tls-key",
            key_path.to_str().unwrap(),
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Client {
                socks_listen,
                http_listen,
                accel_listen,
                control_listen,
                proxy_auth,
                proxy_auth_file,
                control_auth_token,
                control_auth_token_file,
                control_tls_cert,
                control_tls_key,
                allow_insecure_control_http,
                lan_share,
                ..
            } => {
                assert!(!allow_insecure_control_http);
                let (cfg, generated) = build_client_listen_config(
                    socks_listen,
                    http_listen,
                    accel_listen,
                    control_listen,
                    proxy_auth,
                    proxy_auth_file,
                    control_auth_token,
                    control_auth_token_file,
                    control_tls_cert,
                    control_tls_key,
                    allow_insecure_control_http,
                    lan_share,
                )
                .unwrap();
                if std::env::var_os("SKYMUX_PROXY_AUTH").is_none()
                    && std::env::var_os("SKYMUX_PROXY_AUTH_FILE").is_none()
                {
                    assert!(generated);
                }
                assert!(cfg.proxy_auth.is_some());
                assert_eq!(cfg.control_listen.as_deref(), Some("0.0.0.0:19840"));
                assert_eq!(cfg.control_auth_token.as_deref(), Some("secret-token"));
                assert!(cfg.control_tls.is_some());
                assert!(!cfg.allow_insecure_control_http);
            }
            _ => panic!("unexpected command"),
        }

        // Passing only --control-tls-cert without --control-tls-key must fail cleanly.
        let err = build_client_listen_config(
            "127.0.0.1:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            Some("0.0.0.0:19840".to_string()),
            None,
            None,
            Some("secret-token".to_string()),
            None,
            Some(cert_path),
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--control-tls-cert"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lan_share_and_non_loopback_proxies_auto_generate_or_load_proxy_auth() {
        // Loopback-only without --proxy-auth does not require proxy auth.
        let (cfg, generated) = build_client_listen_config(
            "127.0.0.1:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert!(!generated);
        assert!(!cfg.lan_share);
        assert!(cfg.proxy_auth.is_none());

        // --lan-share without --proxy-auth auto-generates a high-entropy per-session credential.
        let (cfg, generated) = build_client_listen_config(
            "127.0.0.1:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert!(generated);
        assert!(cfg.lan_share);
        let auth = cfg.proxy_auth.expect("expected generated ProxyAuth");
        assert_eq!(auth.username, "skymux");
        assert!(auth.password.len() >= 32);

        // Non-loopback SOCKS5 without --lan-share also auto-generates credentials.
        let (cfg2, generated2) = build_client_listen_config(
            "0.0.0.0:1080".to_string(),
            "127.0.0.1:8080".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert!(generated2);
        assert!(cfg2.proxy_auth.is_some());

        // Explicit --proxy-auth-file loads credentials cleanly without argv exposure.
        let dir = std::env::temp_dir().join(format!("skymux-cli-auth-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let auth_file = dir.join("proxy.auth");
        fs::write(&auth_file, "pilot:super-secret-cabin-pass\n").unwrap();

        let (cfg3, generated3) = build_client_listen_config(
            "0.0.0.0:1080".to_string(),
            "0.0.0.0:8080".to_string(),
            None,
            None,
            None,
            Some(auth_file.clone()),
            None,
            None,
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert!(!generated3);
        let auth3 = cfg3.proxy_auth.unwrap();
        assert_eq!(auth3.username, "pilot");
        assert_eq!(auth3.password, "super-secret-cabin-pass");

        // Specifying both inline and file secrets must fail cleanly.
        let err = resolve_secret_value(Some("inline".to_string()), Some(auth_file), "auth-token")
            .unwrap_err();
        assert!(err.to_string().contains("cannot specify both"));

        let _ = fs::remove_dir_all(&dir);
    }
}
