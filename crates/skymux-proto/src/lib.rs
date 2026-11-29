use anyhow::{anyhow, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::pem::PemObject;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::BufReader;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub const PROTO_MAGIC: &[u8; 4] = b"SKM1";
pub const HEADER_LEN: usize = 9; // 1B frame_type + 4B stream_id + 4B payload_len
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
pub const MAX_CHUNK_LEN: usize = 64 * 1024;
pub const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Open = 1,
    OpenOk = 2,
    Data = 3,
    Fin = 4,
    Rst = 5,
    Ping = 6,
    Pong = 7,
    WindowUpdate = 8,
    EdgeReq = 9,
    EdgeResp = 10,
    EdgeRespZstd = 11,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Open),
            2 => Ok(Self::OpenOk),
            3 => Ok(Self::Data),
            4 => Ok(Self::Fin),
            5 => Ok(Self::Rst),
            6 => Ok(Self::Ping),
            7 => Ok(Self::Pong),
            8 => Ok(Self::WindowUpdate),
            9 => Ok(Self::EdgeReq),
            10 => Ok(Self::EdgeResp),
            11 => Ok(Self::EdgeRespZstd),
            other => Err(anyhow!("unknown frame type: {other}")),
        }
    }
}

/// 1-RTT Ground-Side Accelerated HTTP/HTTPS Edge Request (sent in a single satellite flight).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub frame_type: FrameType,
    pub stream_id: u32,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(frame_type: FrameType, stream_id: u32, payload: impl Into<Bytes>) -> Self {
        Self {
            frame_type,
            stream_id,
            payload: payload.into(),
        }
    }

    pub fn open(stream_id: u32, host: &str, port: u16) -> Self {
        let mut buf = BytesMut::with_capacity(host.len() + 3);
        buf.put_slice(host.as_bytes());
        buf.put_u8(0);
        buf.put_u16(port);
        Self::new(FrameType::Open, stream_id, buf.freeze())
    }

    pub fn parse_open(payload: &[u8]) -> Result<(String, u16)> {
        let nul = payload
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| anyhow!("malformed OPEN payload: missing NUL"))?;
        if payload.len() < nul + 3 {
            return Err(anyhow!("malformed OPEN payload: truncated port"));
        }
        let host = std::str::from_utf8(&payload[..nul])
            .context("invalid UTF-8 host in OPEN")?
            .to_string();
        let port = u16::from_be_bytes([payload[nul + 1], payload[nul + 2]]);
        if host.is_empty() || host.len() > 255 || port == 0 {
            return Err(anyhow!("invalid target in OPEN: {host}:{port}"));
        }
        Ok((host, port))
    }

    pub fn ping(seq: u64, ts_ms: u64) -> Self {
        let mut buf = BytesMut::with_capacity(16);
        buf.put_u64(seq);
        buf.put_u64(ts_ms);
        Self::new(FrameType::Ping, 0, buf.freeze())
    }

    pub fn pong(payload: Bytes) -> Self {
        Self::new(FrameType::Pong, 0, payload)
    }

    pub fn window_update(stream_id: u32, delta: u32) -> Self {
        let mut buf = BytesMut::with_capacity(4);
        buf.put_u32(delta);
        Self::new(FrameType::WindowUpdate, stream_id, buf.freeze())
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(HEADER_LEN + self.payload.len());
        buf.put_u8(self.frame_type as u8);
        buf.put_u32(self.stream_id);
        buf.put_u32(self.payload.len() as u32);
        buf.put_slice(&self.payload);
        buf.freeze()
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &Frame) -> Result<()> {
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = frame.frame_type as u8;
    hdr[1..5].copy_from_slice(&frame.stream_id.to_be_bytes());
    hdr[5..9].copy_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await?;
    if !frame.payload.is_empty() {
        w.write_all(&frame.payload).await?;
    }
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr).await?;
    let frame_type = FrameType::from_u8(hdr[0])?;
    let stream_id = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    let len = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(anyhow!("frame payload too large: {len} > {MAX_FRAME_LEN}"));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Frame {
        frame_type,
        stream_id,
        payload: Bytes::from(payload),
    })
}

/// Destination egress policy to prevent SSRF against private/metadata networks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EgressPolicy {
    pub allow_loopback: bool,
    pub allow_private: bool,
    pub allowed_ports: Option<Vec<u16>>,
}

impl EgressPolicy {
    pub fn check_addr(&self, addr: SocketAddr) -> Result<()> {
        if let Some(ref ports) = self.allowed_ports {
            if !ports.contains(&addr.port()) {
                return Err(anyhow!(
                    "destination port {} blocked by egress policy",
                    addr.port()
                ));
            }
        }
        let ip = addr.ip();
        if is_loopback(ip) {
            if self.allow_loopback {
                return Ok(());
            }
            return Err(anyhow!(
                "loopback destination {ip} blocked by egress policy"
            ));
        }
        if is_private_or_special(ip) && !self.allow_private {
            return Err(anyhow!(
                "private/special destination {ip} blocked by egress policy"
            ));
        }
        Ok(())
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn is_private_or_special(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || is_cgnat(v4)
                || is_ipv4_benchmarking(v4)
                || is_ipv4_this_network(v4)
                || is_ipv4_ietf_protocol(v4)
                || is_ipv4_reserved_future(v4)
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_ula(v6)
                || is_ipv6_link_local(v6)
                || is_ipv6_nat64(v6)
                || is_ipv6_benchmarking(v6)
                || is_ipv6_documentation(v6)
                || is_ipv6_discard(v6)
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_private_or_special(IpAddr::V4(v4)) || v4.is_loopback())
                    .unwrap_or(false)
                || v6
                    .to_ipv4()
                    .map(|v4| is_private_or_special(IpAddr::V4(v4)) || v4.is_loopback())
                    .unwrap_or(false)
        }
    }
}

fn is_cgnat(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

/// RFC 2544 benchmarking range: 198.18.0.0/15.
fn is_ipv4_benchmarking(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 198 && (o[1] & 0xfe) == 18
}

/// RFC 1122 "this network": 0.0.0.0/8.
fn is_ipv4_this_network(v4: Ipv4Addr) -> bool {
    v4.octets()[0] == 0
}

/// RFC 6890 IETF protocol assignments: 192.0.0.0/24.
fn is_ipv4_ietf_protocol(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 192 && o[1] == 0 && o[2] == 0
}

/// RFC 1112 reserved for future use: 240.0.0.0/4.
fn is_ipv4_reserved_future(v4: Ipv4Addr) -> bool {
    v4.octets()[0] >= 240
}

fn is_ipv6_ula(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// RFC 6052 Well-Known Prefix (64:ff9b::/96) and RFC 8215 Local-Use Prefix (64:ff9b:1::/48).
fn is_ipv6_nat64(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
}

/// RFC 5180 IPv6 benchmarking range: 2001:2::/48.
fn is_ipv6_benchmarking(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0
}

/// RFC 3849 IPv6 documentation range: 2001:db8::/32.
fn is_ipv6_documentation(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x2001 && s[1] == 0x0db8
}

/// RFC 6666 IPv6 discard-only prefix: 100::/64.
fn is_ipv6_discard(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0
}

/// Socket tuning report: honestly reports what the OS kernel actually accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocketTuneReport {
    pub nodelay: bool,
    pub keepalive: bool,
    pub congestion_control: String,
    pub mss_applied: bool,
}

pub fn tune_tcp_stream(stream: &TcpStream, mss: Option<u32>) -> SocketTuneReport {
    let nodelay = stream.set_nodelay(true).is_ok();
    let sock_ref = socket2::SockRef::from(stream);
    let keepalive = sock_ref.set_keepalive(true).is_ok();
    let _ = sock_ref.set_recv_buffer_size(2 * 1024 * 1024);
    let _ = sock_ref.set_send_buffer_size(2 * 1024 * 1024);

    let mut congestion_control = "os-default".to_string();
    let mut mss_applied = false;

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = stream.as_raw_fd();
        if let Some(m) = mss {
            let val = m as LibcCInt;
            unsafe {
                let rc =
                    setsockopt_raw(fd, IPPROTO_TCP, TCP_MAXSEG, &val as *const _ as *const _, 4);
                mss_applied = rc == 0;
            }
        }
        // Try BBR; then query what the kernel actually selected.
        let bbr = b"bbr\0";
        unsafe {
            let _ = setsockopt_raw(
                fd,
                IPPROTO_TCP,
                TCP_CONGESTION,
                bbr.as_ptr() as *const _,
                bbr.len() as u32,
            );
            let mut buf = [0u8; 32];
            let mut len: u32 = buf.len() as u32;
            if getsockopt_raw(
                fd,
                IPPROTO_TCP,
                TCP_CONGESTION,
                buf.as_mut_ptr() as *mut _,
                &mut len,
            ) == 0
            {
                let nul = buf.iter().position(|&b| b == 0).unwrap_or(len as usize);
                congestion_control = String::from_utf8_lossy(&buf[..nul]).to_string();
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    let _ = mss;

    SocketTuneReport {
        nodelay,
        keepalive,
        congestion_control,
        mss_applied,
    }
}

#[cfg(target_os = "linux")]
type LibcCInt = i32;
#[cfg(target_os = "linux")]
const IPPROTO_TCP: i32 = 6;
#[cfg(target_os = "linux")]
const TCP_MAXSEG: i32 = 2;
#[cfg(target_os = "linux")]
const TCP_CONGESTION: i32 = 13;

#[cfg(target_os = "linux")]
extern "C" {
    #[link_name = "setsockopt"]
    fn setsockopt_raw(
        socket: i32,
        level: i32,
        name: i32,
        value: *const std::ffi::c_void,
        option_len: u32,
    ) -> i32;
    #[link_name = "getsockopt"]
    fn getsockopt_raw(
        socket: i32,
        level: i32,
        name: i32,
        value: *mut std::ffi::c_void,
        option_len: *mut u32,
    ) -> i32;
}

/// Generate a self-contained mTLS PKI (CA + Relay cert + Client cert) using ECDSA P-256.
pub fn generate_mtls_pki(out_dir: &Path, sans: &[String]) -> Result<()> {
    fs::create_dir_all(out_dir)?;

    // 1. CA
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "SkyMux Private CA");
    ca_params.distinguished_name = ca_dn;
    let ca_key = KeyPair::generate()?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    // 2. Relay Server cert
    let mut srv_params = CertificateParams::new(Vec::<String>::new())?;
    let mut srv_dn = DistinguishedName::new();
    srv_dn.push(DnType::CommonName, "SkyMux Relay");
    srv_params.distinguished_name = srv_dn;
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    for san in sans {
        if let Ok(ip) = san.parse::<IpAddr>() {
            srv_params.subject_alt_names.push(SanType::IpAddress(ip));
        } else {
            srv_params
                .subject_alt_names
                .push(SanType::DnsName(san.clone().try_into()?));
        }
    }
    if srv_params.subject_alt_names.is_empty() {
        srv_params
            .subject_alt_names
            .push(SanType::DnsName("localhost".to_string().try_into()?));
        srv_params
            .subject_alt_names
            .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }
    let srv_key = KeyPair::generate()?;
    let srv_cert = srv_params.signed_by(&srv_key, &ca_cert, &ca_key)?;

    // 3. Client cert
    let mut cli_params = CertificateParams::new(Vec::<String>::new())?;
    let mut cli_dn = DistinguishedName::new();
    cli_dn.push(DnType::CommonName, "SkyMux Client");
    cli_params.distinguished_name = cli_dn;
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli_key = KeyPair::generate()?;
    let cli_cert = cli_params.signed_by(&cli_key, &ca_cert, &ca_key)?;

    write_file_mode(out_dir.join("ca.crt"), ca_cert.pem().as_bytes(), 0o644)?;
    write_file_mode(
        out_dir.join("ca.key"),
        ca_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    write_file_mode(out_dir.join("relay.crt"), srv_cert.pem().as_bytes(), 0o644)?;
    write_file_mode(
        out_dir.join("relay.key"),
        srv_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    write_file_mode(out_dir.join("client.crt"), cli_cert.pem().as_bytes(), 0o644)?;
    write_file_mode(
        out_dir.join("client.key"),
        cli_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    Ok(())
}

fn write_file_mode(path: impl AsRef<Path>, data: &[u8], mode: u32) -> Result<()> {
    fs::write(&path, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let f = fs::File::open(path).with_context(|| format!("open cert {}", path.display()))?;
    let mut reader = BufReader::new(f);
    let certs: Vec<_> = CertificateDer::pem_reader_iter(&mut reader)
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("parse cert {}", path.display()))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificates found in {}", path.display()));
    }
    Ok(certs)
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let f = fs::File::open(path).with_context(|| format!("open key {}", path.display()))?;
    let mut reader = BufReader::new(f);
    match PrivateKeyDer::from_pem_reader(&mut reader) {
        Err(rustls_pki_types::pem::Error::NoItemsFound) => {
            Err(anyhow!("no private key found in {}", path.display()))
        }
        result => result.with_context(|| format!("parse key {}", path.display())),
    }
}

pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn build_server_tls_config(
    ca_cert: &Path,
    cert: &Path,
    key: &Path,
) -> Result<Arc<ServerConfig>> {
    install_crypto_provider();
    let mut roots = RootCertStore::empty();
    for c in load_certs(ca_cert)? {
        roots.add(c)?;
    }
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .context("build mTLS client verifier")?;
    let mut cfg = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(load_certs(cert)?, load_key(key)?)?;
    cfg.alpn_protocols = vec![b"skymux/1".to_vec()];
    Ok(Arc::new(cfg))
}

pub fn build_client_tls_config(
    ca_cert: &Path,
    cert: &Path,
    key: &Path,
) -> Result<Arc<ClientConfig>> {
    install_crypto_provider();
    let mut roots = RootCertStore::empty();
    for c in load_certs(ca_cert)? {
        roots.add(c)?;
    }
    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(load_certs(cert)?, load_key(key)?)?;
    cfg.alpn_protocols = vec![b"skymux/1".to_vec()];
    cfg.enable_early_data = false;
    Ok(Arc::new(cfg))
}

/// Build a TLS 1.2/1.3 server configuration for HTTPS listeners (such as the native
/// control server) using a PEM certificate chain and private key, without requiring
/// client certificates.
pub fn build_https_server_tls_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    install_crypto_provider();
    let mut cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(load_certs(cert)?, load_key(key)?)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Build a TLS 1.2/1.3 client configuration trusting a custom PEM CA certificate for
/// HTTPS connections (such as connecting to a TLS-enabled control server).
pub fn build_https_client_tls_config(ca_cert: &Path) -> Result<Arc<ClientConfig>> {
    install_crypto_provider();
    let mut roots = RootCertStore::empty();
    for c in load_certs(ca_cert)? {
        roots.add(c)?;
    }
    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg.enable_early_data = false;
    Ok(Arc::new(cfg))
}

pub fn parse_server_name(name: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(name.to_string()).map_err(|_| anyhow!("invalid TLS server name: {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn pem_loading_preserves_chains_key_formats_and_errors() -> Result<()> {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("skymux-pem-{}-{unique}", std::process::id()));
        let result = (|| -> Result<()> {
            generate_mtls_pki(&dir, &["localhost".to_string()])?;
            let ca = dir.join("ca.crt");
            let cert = dir.join("relay.crt");
            let key = dir.join("relay.key");
            build_server_tls_config(&ca, &cert, &key)?;
            build_client_tls_config(&ca, &dir.join("client.crt"), &dir.join("client.key"))?;
            build_https_server_tls_config(&cert, &key)?;
            build_https_client_tls_config(&ca)?;

            let bundle = dir.join("bundle.pem");
            fs::write(&bundle, [fs::read(&cert)?, fs::read(&ca)?].concat())?;
            assert_eq!(load_certs(&bundle)?.len(), 2);
            assert!(matches!(load_key(&key)?, PrivateKeyDer::Pkcs8(_)));

            // PEM decoding identifies all supported key labels; TLS configuration
            // separately validates the DER contents (as for the old parser).
            for (label, expected) in [
                ("RSA PRIVATE KEY", "pkcs1"),
                ("EC PRIVATE KEY", "sec1"),
                ("PRIVATE KEY", "pkcs8"),
            ] {
                fs::write(
                    &bundle,
                    format!("-----BEGIN {label}-----\nAQID\n-----END {label}-----\n"),
                )?;
                let parsed = load_key(&bundle)?;
                assert!(matches!(
                    (expected, parsed),
                    ("pkcs1", PrivateKeyDer::Pkcs1(_))
                        | ("sec1", PrivateKeyDer::Sec1(_))
                        | ("pkcs8", PrivateKeyDer::Pkcs8(_))
                ));
            }

            for invalid in [
                "",
                "not PEM data",
                "-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
                "-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----\n",
            ] {
                fs::write(&bundle, invalid)?;
                assert!(load_certs(&bundle).is_err());
                assert!(load_key(&bundle).is_err());
            }
            assert!(load_key(&ca).is_err());
            assert!(load_certs(&key).is_err());
            assert!(load_key(&dir.join("missing")).is_err());
            assert!(load_certs(&dir.join("missing")).is_err());
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&dir);
        result?;
        cleanup?;
        Ok(())
    }

    #[test]
    fn frame_roundtrip_and_egress_policy() {
        let f = Frame::open(42, "example.com", 443);
        let (h, p) = Frame::parse_open(&f.payload).unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 443);

        let policy = EgressPolicy::default();
        // Loopback, RFC1918, CGNAT, cloud metadata, benchmark, NAT64, IPv6 loopback/ULA/link-local, IPv4-mapped IPv6
        for blocked in [
            "127.0.0.1:443",
            "0.1.2.3:80",
            "10.0.0.1:443",
            "172.16.0.5:443",
            "192.168.1.1:80",
            "192.0.0.1:443",
            "100.64.0.1:443",
            "169.254.169.254:80",
            "198.18.0.1:443",
            "198.19.255.254:80",
            "240.0.0.1:443",
            "[::1]:443",
            "[fc00::1]:443",
            "[fe80::1]:443",
            "[64:ff9b::127.0.0.1]:443",
            "[64:ff9b::10.0.0.1]:443",
            "[64:ff9b::169.254.169.254]:80",
            "[64:ff9b:1::1]:443",
            "[2001:2::1]:443",
            "[2001:db8::1]:443",
            "[100::1]:443",
            "[::ffff:127.0.0.1]:443",
            "[::ffff:10.0.0.1]:443",
            "[::ffff:169.254.169.254]:80",
            "[::ffff:198.18.0.1]:443",
        ] {
            assert!(
                policy.check_addr(blocked.parse().unwrap()).is_err(),
                "expected {blocked} to be blocked by default SSRF policy"
            );
        }
        assert!(policy
            .check_addr("93.184.216.34:443".parse().unwrap())
            .is_ok());
        assert!(policy.check_addr("1.1.1.1:443".parse().unwrap()).is_ok());
        assert!(policy
            .check_addr("[2606:4700:4700::1111]:443".parse().unwrap())
            .is_ok());
    }

    #[tokio::test]
    async fn codec_roundtrip_and_invalid_frames() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let frames = vec![
            Frame::open(7, "api.example.com", 443),
            Frame::new(FrameType::Data, 7, Bytes::from_static(b"hello satellite")),
            Frame::new(
                FrameType::EdgeReq,
                9,
                Bytes::from_static(b"{\"method\":\"GET\"}"),
            ),
            Frame::new(
                FrameType::EdgeRespZstd,
                9,
                Bytes::from_static(b"\x28\xb5\x2f\xfd"),
            ),
            Frame::ping(1, 123456),
            Frame::new(FrameType::Fin, 7, Bytes::new()),
        ];
        for f in &frames {
            write_frame(&mut a, f).await.unwrap();
        }
        drop(a);
        for expected in &frames {
            let got = read_frame(&mut b).await.unwrap();
            assert_eq!(got.frame_type, expected.frame_type);
            assert_eq!(got.stream_id, expected.stream_id);
            assert_eq!(got.payload, expected.payload);
        }
        assert!(read_frame(&mut b).await.is_err());

        // Invalid frame type must error cleanly
        let (mut c, mut d) = tokio::io::duplex(64);
        c.write_all(&[0xFF, 0, 0, 0, 1, 0, 0, 0, 0]).await.unwrap();
        drop(c);
        assert!(read_frame(&mut d).await.is_err());

        // Truncated payload must error cleanly
        let (mut e, mut f) = tokio::io::duplex(64);
        e.write_all(&[FrameType::Data as u8, 0, 0, 0, 1, 0, 0, 0, 10, 1, 2])
            .await
            .unwrap();
        drop(e);
        assert!(read_frame(&mut f).await.is_err());
    }
}
