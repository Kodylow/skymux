use anyhow::{anyhow, Result};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

fn random_temp_suffix() -> Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow!("failed to generate random temp-file suffix"))?;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn write_private_file_with_suffix_gen(
    path: &Path,
    contents: &[u8],
    mut next_suffix: impl FnMut() -> Result<String>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skymux");

    const MAX_ATTEMPTS: usize = 16;
    let mut opened: Option<(PathBuf, fs::File)> = None;
    for _ in 0..MAX_ATTEMPTS {
        let suffix = next_suffix()?;
        let candidate = path.with_file_name(format!(".{file_name}.tmp.{suffix}"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }

    let (tmp_path, mut file) = opened.ok_or_else(|| {
        anyhow!(
            "failed to create exclusive temporary file for {} after {} attempts",
            path.display(),
            MAX_ATTEMPTS
        )
    })?;

    let write_res: Result<()> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

pub(crate) fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    write_private_file_with_suffix_gen(path, contents, random_temp_suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos_proxy::{write_macos_proxy_snapshot, MacosProxySnapshot, ProxyEndpointState};
    use crate::pairing::write_pairing_bundle;

    #[test]
    fn snapshot_and_pairing_files_enforce_0600_permissions() {
        let dir = std::env::temp_dir().join(format!("skymux-cli-perms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let snap_path = dir.join("nested/proxy-snapshot.json");
        let pair_path = dir.join("nested/pair.json");

        let snap = MacosProxySnapshot {
            service: "Wi-Fi".to_string(),
            socks: ProxyEndpointState {
                enabled: false,
                server: String::new(),
                port: 0,
            },
            web: ProxyEndpointState {
                enabled: false,
                server: String::new(),
                port: 0,
            },
            secure_web: ProxyEndpointState {
                enabled: false,
                server: String::new(),
                port: 0,
            },
            bypass_domains: vec!["*.local".to_string()],
        };
        write_macos_proxy_snapshot(&snap_path, &snap).unwrap();

        let bundle = serde_json::json!({
            "schema": "skymux-pair-v1",
            "relay": "wss://relay.example.com/mux",
            "auth_token": "secret-token-value",
        });
        write_pairing_bundle(&pair_path, &bundle).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let snap_mode = fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777;
            let pair_mode = fs::metadata(&pair_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(snap_mode, 0o600, "snapshot must be 0600, got {snap_mode:o}");
            assert_eq!(
                pair_mode, 0o600,
                "pairing file must be 0600, got {pair_mode:o}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_skips_preexisting_temp_symlink_without_truncating_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("skymux-cli-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let victim = dir.join("victim.txt");
        fs::write(&victim, b"ORIGINAL-VICTIM-CONTENT").unwrap();

        let dest = dir.join("pair.json");
        let colliding_tmp = dir.join(".pair.json.tmp.colliding");
        symlink(&victim, &colliding_tmp).unwrap();

        let mut suffixes = ["colliding", "fresh9999"].into_iter();
        write_private_file_with_suffix_gen(&dest, b"{\"ok\":true}", || {
            Ok(suffixes.next().unwrap().to_string())
        })
        .unwrap();

        assert_eq!(
            fs::read(&victim).unwrap(),
            b"ORIGINAL-VICTIM-CONTENT",
            "preexisting temp symlink target must never be truncated or modified"
        );
        assert_eq!(fs::read(&dest).unwrap(), b"{\"ok\":true}");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // If every candidate collides with a symlink, write must fail without touching victim.
        let err = write_private_file_with_suffix_gen(&dest, b"{\"overwrite\":true}", || {
            Ok("colliding".to_string())
        })
        .unwrap_err();
        assert!(err.to_string().contains("exclusive temporary file"));
        assert_eq!(fs::read(&victim).unwrap(), b"ORIGINAL-VICTIM-CONTENT");

        let _ = fs::remove_dir_all(&dir);
    }
}
