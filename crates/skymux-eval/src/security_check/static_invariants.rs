//! Static repository invariants for Android, iOS, deployment hardening, zero-Python,
//! and architectural hygiene (SEC 15–19).

use anyhow::{ensure, Result};
use std::path::{Path, PathBuf};

const MAX_SRC_FILE_LINES: usize = 750;
const CANONICAL_SECURITY_PATH: &str = "crates/skymux-net/src/security.rs";
const CANONICAL_EGRESS_PATH: &str = "crates/skymux-net/src/egress.rs";

fn collect_files_with_ext(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_with_ext(&path, ext, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    Ok(())
}

fn check_static_android_invariants(root: &Path) -> Result<()> {
    let manifest_path = root.join("mobile/android/app/src/main/AndroidManifest.xml");
    let manifest = std::fs::read_to_string(&manifest_path)?;
    ensure!(
        manifest.contains(r#"android:allowBackup="false""#),
        "AndroidManifest.xml must disable allowBackup"
    );
    ensure!(
        manifest.contains(r#"android:usesCleartextTraffic="false""#),
        "AndroidManifest.xml must disable cleartext traffic"
    );
    ensure!(
        manifest.contains(r#"android:name=".background.SkyMuxVpnService""#)
            && manifest.contains(r#"android:exported="false""#)
            && manifest.contains(r#"android:permission="android.permission.BIND_VPN_SERVICE""#),
        "SkyMuxVpnService must be non-exported and require BIND_VPN_SERVICE"
    );

    let gradle_path = root.join("mobile/android/app/build.gradle.kts");
    let gradle = std::fs::read_to_string(&gradle_path)?;
    ensure!(
        gradle.contains("isMinifyEnabled = true"),
        "Android release build must enable R8/ProGuard minification"
    );
    ensure!(
        gradle.contains("ANDROID_KEYSTORE_PASSWORD") && !gradle.contains("storePassword = \""),
        "Android build.gradle.kts must load keystore password from env, never hardcoded"
    );
    Ok(())
}

fn check_static_ios_invariants(root: &Path) -> Result<()> {
    let provider_path = root.join("mobile/ios/Sources/PacketTunnel/PacketTunnelProvider.swift");
    let provider = std::fs::read_to_string(&provider_path)?;
    ensure!(
        provider.contains("skymux_stop()"),
        "PacketTunnelProvider.swift must call skymux_stop() on tunnel setup failure/stop"
    );
    ensure!(
        provider.contains("validateProviderConfiguration"),
        "PacketTunnelProvider.swift must validate providerConfiguration against plaintext secrets"
    );

    let store_path = root.join("mobile/ios/Sources/Engine/SkyMuxCredentialStore.swift");
    let store = std::fs::read_to_string(&store_path)?;
    ensure!(
        store.contains("edgeEnabled") && store.contains("accel_listen"),
        "iOS credential store must gate accel_listen behind explicit edgeEnabled opt-in"
    );
    Ok(())
}

fn check_static_deploy_invariants(root: &Path) -> Result<()> {
    let dockerfile = std::fs::read_to_string(root.join("deploy/Dockerfile"))?;
    ensure!(
        dockerfile.contains("USER 65532:65532"),
        "deploy/Dockerfile must run as a non-root UID:GID"
    );
    let service = std::fs::read_to_string(root.join("deploy/skymux-relay.service"))?;
    for required in [
        "DynamicUser=yes",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "UMask=0077",
    ] {
        ensure!(
            service.contains(required),
            "deploy/skymux-relay.service missing hardening directive: {required}"
        );
    }
    for (name, text) in [
        ("Dockerfile", &dockerfile),
        ("skymux-relay.service", &service),
    ] {
        ensure!(
            !text.contains("--allow-edge-tls") && !text.contains("SKYMUX_ALLOW_EDGE_TLS"),
            "deploy/{name} must leave the relay blind to traffic"
        );
    }
    Ok(())
}

fn check_static_zero_python_invariant(root: &Path) -> Result<()> {
    let mut py_files = Vec::new();
    for dir in ["crates", "scripts", "deploy"] {
        collect_files_with_ext(&root.join(dir), "py", &mut py_files)?;
    }
    ensure!(
        py_files.is_empty(),
        "FAIL: unexpected Python files found in pure-Rust runtime dirs: {py_files:?}"
    );
    Ok(())
}

fn is_inside_string_literal(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && in_string {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = !in_string;
        }
        i += 1;
    }
    in_string
}

fn line_defines_item(
    line: &str,
    keyword: &str,
    name: &str,
    is_valid_next: impl Fn(Option<char>) -> bool,
) -> bool {
    let code = line.split("//").next().unwrap_or("");
    let kw_len = keyword.len();
    let mut search_from = 0;
    while let Some(rel_idx) = code[search_from..].find(keyword) {
        let abs_idx = search_from + rel_idx;
        let boundary_before = abs_idx == 0
            || (!code.as_bytes()[abs_idx - 1].is_ascii_alphanumeric()
                && code.as_bytes()[abs_idx - 1] != b'_');
        if boundary_before && !is_inside_string_literal(&code[..abs_idx]) {
            let after_kw = code[abs_idx + kw_len..].trim_start();
            if let Some(after_name) = after_kw.strip_prefix(name) {
                if is_valid_next(after_name.chars().next()) {
                    return true;
                }
            }
        }
        search_from = abs_idx + kw_len;
    }
    false
}

fn line_defines_fn(line: &str, name: &str) -> bool {
    line_defines_item(line, "fn ", name, |next_ch| {
        matches!(next_ch, Some('(' | '<')) || next_ch.is_some_and(char::is_whitespace)
    })
}

fn line_defines_struct(line: &str, name: &str) -> bool {
    line_defines_item(line, "struct ", name, |next_ch| {
        next_ch.is_none()
            || matches!(next_ch, Some('{' | '(' | '<' | ';'))
            || next_ch.is_some_and(char::is_whitespace)
    })
}

fn line_defines_constant_time_eq(line: &str) -> bool {
    line_defines_fn(line, "constant_time_eq")
}

fn line_defines_per_ip_rate_limiter(line: &str) -> bool {
    line_defines_struct(line, "PerIpRateLimiter")
}

fn line_defines_normalize_peer_ip(line: &str) -> bool {
    line_defines_fn(line, "normalize_peer_ip")
}

fn line_defines_egress_policy(line: &str) -> bool {
    line_defines_struct(line, "EgressPolicy")
}

struct CanonicalItem {
    kind: &'static str,
    name: &'static str,
    canonical_path: &'static str,
    matcher: fn(&str) -> bool,
}

const CANONICAL_ITEMS: &[CanonicalItem] = &[
    CanonicalItem {
        kind: "fn",
        name: "constant_time_eq",
        canonical_path: CANONICAL_SECURITY_PATH,
        matcher: line_defines_constant_time_eq,
    },
    CanonicalItem {
        kind: "struct",
        name: "PerIpRateLimiter",
        canonical_path: CANONICAL_SECURITY_PATH,
        matcher: line_defines_per_ip_rate_limiter,
    },
    CanonicalItem {
        kind: "fn",
        name: "normalize_peer_ip",
        canonical_path: CANONICAL_SECURITY_PATH,
        matcher: line_defines_normalize_peer_ip,
    },
    CanonicalItem {
        kind: "struct",
        name: "EgressPolicy",
        canonical_path: CANONICAL_EGRESS_PATH,
        matcher: line_defines_egress_policy,
    },
];

pub(super) fn check_static_architectural_hygiene(root: &Path) -> Result<()> {
    let crates_dir = root.join("crates");
    ensure!(
        crates_dir.is_dir(),
        "FAIL: crates/ directory not found under {}",
        root.display()
    );

    // 1. Every .rs file under crates/*/src/ must be at most MAX_SRC_FILE_LINES lines.
    let mut src_rs_files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)? {
        let entry = entry?;
        let crate_src = entry.path().join("src");
        if crate_src.is_dir() {
            collect_files_with_ext(&crate_src, "rs", &mut src_rs_files)?;
        }
    }
    src_rs_files.sort();

    let mut oversized = Vec::new();
    for file in &src_rs_files {
        let content = std::fs::read_to_string(file)?;
        let line_count = content.lines().count();
        if line_count > MAX_SRC_FILE_LINES {
            let rel = file.strip_prefix(root).unwrap_or(file);
            oversized.push(format!(
                "  {} ({line_count} lines > {MAX_SRC_FILE_LINES})",
                rel.display()
            ));
        }
    }
    ensure!(
        oversized.is_empty(),
        "FAIL: Rust source files under crates/*/src/ exceed {MAX_SRC_FILE_LINES} lines:\n{}",
        oversized.join("\n")
    );

    // 2. Only one canonical definition of each core security primitive may exist across crates/.
    let mut all_crate_rs = Vec::new();
    collect_files_with_ext(&crates_dir, "rs", &mut all_crate_rs)?;
    all_crate_rs.sort();

    let mut defs: Vec<Vec<(String, usize)>> = vec![Vec::new(); CANONICAL_ITEMS.len()];
    for file in &all_crate_rs {
        let content = std::fs::read_to_string(file)?;
        let rel = file.strip_prefix(root).unwrap_or(file);
        let rel_norm = rel.to_string_lossy().replace('\\', "/");
        for (idx, line) in content.lines().enumerate() {
            for (item, item_defs) in CANONICAL_ITEMS.iter().zip(defs.iter_mut()) {
                if (item.matcher)(line) {
                    item_defs.push((rel_norm.clone(), idx + 1));
                }
            }
        }
    }
    for (item, item_defs) in CANONICAL_ITEMS.iter().zip(defs.iter()) {
        ensure!(
            item_defs.len() == 1 && item_defs[0].0 == item.canonical_path,
            "FAIL: expected exactly one canonical `{} {}` in {}, found: {item_defs:?}",
            item.kind,
            item.name,
            item.canonical_path,
        );
    }

    Ok(())
}

pub(super) fn run_static_invariants(root: &Path) -> Result<()> {
    check_static_android_invariants(root)?;
    println!("SEC 15 (static Android manifest & Gradle security invariants): PASS");

    check_static_ios_invariants(root)?;
    println!("SEC 16 (static iOS PacketTunnel & Keychain invariants): PASS");

    check_static_deploy_invariants(root)?;
    println!("SEC 17 (static Dockerfile & systemd hardening invariants): PASS");

    check_static_zero_python_invariant(root)?;
    println!("SEC 18 (static zero-Python runtime invariant): PASS");

    check_static_architectural_hygiene(root)?;
    println!(
        "SEC 19 (static architectural hygiene: <= {MAX_SRC_FILE_LINES} LOC, single canonical constant_time_eq, PerIpRateLimiter, normalize_peer_ip & EgressPolicy): PASS"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDir;

    #[test]
    fn architectural_hygiene_passes_on_valid_layout_and_rejects_violations() {
        let td = TempDir::new("skymux-hygiene-", None).unwrap();
        let net_security = td.path().join(CANONICAL_SECURITY_PATH);
        let net_egress = td.path().join(CANONICAL_EGRESS_PATH);
        std::fs::create_dir_all(net_security.parent().unwrap()).unwrap();
        let valid_security = concat!(
            "pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool { a == b }\n",
            "pub struct PerIpRateLimiter;\n",
            "pub fn normalize_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr { ip }\n",
        );
        let valid_egress = "pub struct EgressPolicy;\n";
        std::fs::write(&net_security, valid_security).unwrap();
        std::fs::write(&net_egress, valid_egress).unwrap();

        // Valid minimal workspace passes.
        assert!(check_static_architectural_hygiene(td.path()).is_ok());

        // Oversized file under crates/*/src/ fails.
        let big_file = td.path().join("crates/skymux-eval/src/big.rs");
        std::fs::create_dir_all(big_file.parent().unwrap()).unwrap();
        std::fs::write(&big_file, "// line\n".repeat(MAX_SRC_FILE_LINES + 1)).unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string().contains("exceed 750 lines"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&big_file).unwrap();

        // Duplicate `constant_time_eq` fails.
        let dup_file = td.path().join("crates/skymux-eval/src/dup.rs");
        std::fs::write(
            &dup_file,
            "fn constant_time_eq(a: &[u8], b: &[u8]) -> bool { a == b }\n",
        )
        .unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string().contains("canonical `fn constant_time_eq`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_file).unwrap();

        // Duplicate `PerIpRateLimiter` fails.
        let dup_rl = td.path().join("crates/skymux-eval/src/dup_rl.rs");
        std::fs::write(&dup_rl, "pub struct PerIpRateLimiter { cap: usize }\n").unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string()
                .contains("canonical `struct PerIpRateLimiter`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_rl).unwrap();

        // Duplicate `normalize_peer_ip` fails.
        let dup_norm = td.path().join("crates/skymux-eval/src/dup_norm.rs");
        std::fs::write(
            &dup_norm,
            "fn normalize_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr { ip }\n",
        )
        .unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string().contains("canonical `fn normalize_peer_ip`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_norm).unwrap();

        // Duplicate `EgressPolicy` fails.
        let dup_egress = td.path().join("crates/skymux-eval/src/dup_egress.rs");
        std::fs::write(
            &dup_egress,
            "pub struct EgressPolicy { pub allow_loopback: bool }\n",
        )
        .unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string().contains("canonical `struct EgressPolicy`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_egress).unwrap();

        // Misplaced `PerIpRateLimiter` (defined only outside crates/skymux-net/src/security.rs) fails.
        std::fs::write(
            &net_security,
            concat!(
                "pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool { a == b }\n",
                "pub fn normalize_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr { ip }\n",
            ),
        )
        .unwrap();
        std::fs::write(&dup_rl, "pub struct PerIpRateLimiter;\n").unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string()
                .contains("canonical `struct PerIpRateLimiter`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_rl).unwrap();
        std::fs::write(&net_security, valid_security).unwrap();

        // Misplaced `normalize_peer_ip` (defined only outside crates/skymux-net/src/security.rs) fails.
        std::fs::write(
            &net_security,
            concat!(
                "pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool { a == b }\n",
                "pub struct PerIpRateLimiter;\n",
            ),
        )
        .unwrap();
        std::fs::write(
            &dup_norm,
            "pub fn normalize_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr { ip }\n",
        )
        .unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string().contains("canonical `fn normalize_peer_ip`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_norm).unwrap();
        std::fs::write(&net_security, valid_security).unwrap();

        // Misplaced `EgressPolicy` (defined only outside crates/skymux-net/src/egress.rs) fails.
        std::fs::write(&net_egress, "// no egress policy here\n").unwrap();
        std::fs::write(&dup_egress, "pub struct EgressPolicy;\n").unwrap();
        let err = check_static_architectural_hygiene(td.path()).unwrap_err();
        assert!(
            err.to_string().contains("canonical `struct EgressPolicy`"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&dup_egress).unwrap();
        std::fs::write(&net_egress, valid_egress).unwrap();

        // Restoring the valid layout passes again.
        assert!(check_static_architectural_hygiene(td.path()).is_ok());
    }

    #[test]
    fn constant_time_eq_detector_ignores_comments_and_prefixed_test_names() {
        assert!(line_defines_constant_time_eq(
            "pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {"
        ));
        assert!(line_defines_constant_time_eq(
            "    fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {"
        ));
        assert!(!line_defines_constant_time_eq(
            "    fn constant_time_eq_handles_equal() {"
        ));
        assert!(!line_defines_constant_time_eq(
            "    // fn constant_time_eq(a: &[u8], b: &[u8]) -> bool"
        ));
        assert!(!line_defines_constant_time_eq(
            "    if constant_time_eq(a, b) {"
        ));
    }

    #[test]
    fn per_ip_rate_limiter_detector_ignores_comments_usages_and_prefixed_names() {
        assert!(line_defines_per_ip_rate_limiter(
            "pub struct PerIpRateLimiter {"
        ));
        assert!(line_defines_per_ip_rate_limiter(
            "pub(crate) struct PerIpRateLimiter {"
        ));
        assert!(line_defines_per_ip_rate_limiter(
            "    struct PerIpRateLimiter;"
        ));
        assert!(line_defines_per_ip_rate_limiter(
            "pub struct PerIpRateLimiter(usize);"
        ));
        assert!(line_defines_per_ip_rate_limiter(
            "pub struct PerIpRateLimiter<T> {"
        ));
        assert!(line_defines_per_ip_rate_limiter(
            "pub struct PerIpRateLimiter"
        ));
        assert!(!line_defines_per_ip_rate_limiter(
            "pub struct PerIpRateLimiterConfig {"
        ));
        assert!(!line_defines_per_ip_rate_limiter(
            "    // pub struct PerIpRateLimiter {"
        ));
        assert!(!line_defines_per_ip_rate_limiter("impl PerIpRateLimiter {"));
        assert!(!line_defines_per_ip_rate_limiter(
            "use skymux_net::PerIpRateLimiter;"
        ));
        assert!(!line_defines_per_ip_rate_limiter(
            "    rate_limiter: PerIpRateLimiter,"
        ));
        assert!(!line_defines_per_ip_rate_limiter(
            "    let s = \"struct PerIpRateLimiter {\";"
        ));
    }

    #[test]
    fn normalize_peer_ip_detector_ignores_comments_usages_and_prefixed_names() {
        assert!(line_defines_normalize_peer_ip(
            "pub fn normalize_peer_ip(ip: IpAddr) -> IpAddr {"
        ));
        assert!(line_defines_normalize_peer_ip(
            "    fn normalize_peer_ip(ip: IpAddr) -> IpAddr {"
        ));
        assert!(line_defines_normalize_peer_ip(
            "pub fn normalize_peer_ip<T>(ip: T) -> T {"
        ));
        assert!(!line_defines_normalize_peer_ip(
            "    fn normalize_peer_ip_unwraps_ipv4_mapped_ipv6() {"
        ));
        assert!(!line_defines_normalize_peer_ip(
            "    // fn normalize_peer_ip(ip: IpAddr) -> IpAddr"
        ));
        assert!(!line_defines_normalize_peer_ip(
            "    let ip = normalize_peer_ip(peer);"
        ));
        assert!(!line_defines_normalize_peer_ip(
            "    let s = \"fn normalize_peer_ip(ip: IpAddr)\";"
        ));
    }

    #[test]
    fn egress_policy_detector_ignores_comments_usages_and_prefixed_names() {
        assert!(line_defines_egress_policy("pub struct EgressPolicy {"));
        assert!(line_defines_egress_policy(
            "pub(crate) struct EgressPolicy {"
        ));
        assert!(line_defines_egress_policy("    struct EgressPolicy;"));
        assert!(line_defines_egress_policy("pub struct EgressPolicy(bool);"));
        assert!(line_defines_egress_policy("pub struct EgressPolicy<T> {"));
        assert!(line_defines_egress_policy("pub struct EgressPolicy"));
        assert!(!line_defines_egress_policy(
            "pub struct EgressPolicyBuilder {"
        ));
        assert!(!line_defines_egress_policy(
            "    // pub struct EgressPolicy {"
        ));
        assert!(!line_defines_egress_policy("impl EgressPolicy {"));
        assert!(!line_defines_egress_policy("use skymux_net::EgressPolicy;"));
        assert!(!line_defines_egress_policy("    policy: EgressPolicy,"));
        assert!(!line_defines_egress_policy(
            "    let s = \"struct EgressPolicy {\";"
        ));
    }
}
