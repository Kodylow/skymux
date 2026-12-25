use super::is_non_loopback_listen_addr;
use crate::args::ConnectArgs;
use crate::saved;
use crate::secret::resolve_secret_value;
use anyhow::{anyhow, Context, Result};
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use skymux_client::{ClientListenConfig, ExpressLoader, ProxyAuth, Registries};
use skymux_net::{build_https_server_tls_config, EnclaveTrust};
use std::path::Path;

/// Builds the listener settings. The flag says whether a proxy login was created for this session.
pub(crate) fn build_client_listen_config(args: &ConnectArgs) -> Result<(ClientListenConfig, bool)> {
    let sharing = &args.sharing;
    let control_tls = match (&sharing.control_tls_cert, &sharing.control_tls_key) {
        (Some(cert), Some(key)) => Some(build_https_server_tls_config(cert, key)?),
        (None, None) => None,
        _ => {
            return Err(anyhow!(
                "--control-tls-cert and --control-tls-key must be provided together"
            ))
        }
    };
    let control_auth_token = resolve_secret_value(
        sharing.control_auth_token.clone(),
        sharing.control_auth_token_file.clone(),
        "control-auth-token",
    )?;
    let given_login = resolve_secret_value(
        sharing.proxy_auth.clone(),
        sharing.proxy_auth_file.clone(),
        "proxy-auth",
    )?;

    let shared = |addr: &str| {
        if sharing.lan_share {
            addr.replacen("127.0.0.1:", "0.0.0.0:", 1)
        } else {
            addr.to_string()
        }
    };
    let socks_listen = shared(&args.socks_listen);
    let http_listen = shared(&args.http_listen);
    let accel_listen = args.accel_listen.as_deref().map(shared);

    let needs_login = sharing.lan_share
        || [
            Some(&socks_listen),
            Some(&http_listen),
            accel_listen.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|addr| is_non_loopback_listen_addr(addr));
    let (proxy_auth, is_generated) = match given_login {
        Some(raw) => (Some(ProxyAuth::parse_colon_pair(&raw)?), false),
        None if needs_login => (Some(ProxyAuth::generate_session()?), true),
        None => (None, false),
    };

    let express_loader = match &args.sealed_express {
        Some(path) => ExpressLoader::Sealed(read_trust(path)?),
        None => ExpressLoader::default(),
    };

    Ok((
        ClientListenConfig {
            socks_listen,
            http_listen,
            accel_listen,
            control_listen: Some(shared(&args.control_listen)),
            direct_sites: args.without_relay.clone(),
            always_relay: args.always_relay,
            saved_pages: saved::pages(),
            learning: saved::learning(),
            express_loader,
            packages: Some(Registries::new(
                args.packages_ca_cert
                    .as_deref()
                    .map(read_roots)
                    .transpose()?,
            )),
            proxy_auth,
            lan_share: sharing.lan_share,
            control_auth_token,
            control_tls,
            allow_insecure_control_http: sharing.allow_insecure_control_http,
            ..ClientListenConfig::default()
        },
        is_generated,
    ))
}

fn read_roots(path: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path)? {
        roots.add(cert?)?;
    }
    Ok(roots)
}

/// Which sealed services to believe. The hashes are the ones that `nitro-cli build-enclave` prints.
fn read_trust(path: &Path) -> Result<EnclaveTrust> {
    let file = std::fs::read(path).with_context(|| format!("can't read {}", path.display()))?;
    let trust: EnclaveTrust =
        serde_json::from_slice(&file).with_context(|| format!("can't use {}", path.display()))?;
    if !trust.is_aws() {
        eprintln!(
            "Warning: {} replaces Amazon's root certificate. Whoever made that file can read your \
             Express pages. Use it only for testing.",
            path.display()
        );
    }
    Ok(trust)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Cmd};
    use crate::test_env::ENV_LOCK;
    use clap::Parser;
    use skymux_net::generate_mtls_pki;

    fn build(flags: &[&str]) -> Result<(ClientListenConfig, bool)> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let line = ["skymux", "connect"].iter().chain(flags);
        match Cli::try_parse_from(line)?.cmd {
            Cmd::Connect(args) => build_client_listen_config(&args),
            _ => panic!("unexpected command"),
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("skymux-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sites_see_this_device_unless_it_always_uses_the_relay() {
        assert!(!build(&[]).unwrap().0.always_relay);
        assert!(build(&["--always-relay"]).unwrap().0.always_relay);
    }

    #[test]
    fn sharing_opens_every_listener_and_serves_the_dashboard_over_tls() {
        let dir = temp_dir("tls");
        generate_mtls_pki(&dir, &["localhost".to_string()]).unwrap();
        let cert = dir.join("relay.crt").to_string_lossy().into_owned();
        let key = dir.join("relay.key").to_string_lossy().into_owned();

        let (cfg, generated) = build(&[
            "--lan-share",
            "--control-auth-token",
            "secret-token",
            "--control-tls-cert",
            &cert,
            "--control-tls-key",
            &key,
        ])
        .unwrap();
        assert!(generated && cfg.proxy_auth.is_some());
        assert_eq!(cfg.socks_listen, "0.0.0.0:1080");
        assert_eq!(cfg.control_listen.as_deref(), Some("0.0.0.0:19840"));
        assert_eq!(cfg.control_auth_token.as_deref(), Some("secret-token"));
        assert!(cfg.control_tls.is_some());
        assert!(!cfg.allow_insecure_control_http);

        assert!(build(&["--control-tls-cert", &cert]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listening_beyond_this_computer_always_has_a_login() {
        let (local, generated) = build(&[]).unwrap();
        assert!(!generated && !local.lan_share && local.proxy_auth.is_none());

        for flags in [&["--lan-share"][..], &["--socks-listen", "0.0.0.0:1080"]] {
            let (cfg, generated) = build(flags).unwrap();
            assert!(generated, "{flags:?}");
            let auth = cfg.proxy_auth.unwrap();
            assert_eq!(auth.username, "skymux");
            assert!(auth.password.len() >= 32);
        }
    }

    #[test]
    fn a_login_file_is_used_and_two_sources_are_refused() {
        let dir = temp_dir("auth");
        let file = dir.join("proxy.auth");
        std::fs::write(&file, "pilot:super-secret-cabin-pass\n").unwrap();
        let file = file.to_string_lossy();

        let (cfg, generated) = build(&["--lan-share", "--proxy-auth-file", &file]).unwrap();
        assert!(!generated);
        let auth = cfg.proxy_auth.unwrap();
        assert_eq!(auth.username, "pilot");
        assert_eq!(auth.password, "super-secret-cabin-pass");

        let both = build(&["--proxy-auth", "a:b", "--proxy-auth-file", &file]);
        assert!(both
            .unwrap_err()
            .to_string()
            .contains("cannot specify both"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
