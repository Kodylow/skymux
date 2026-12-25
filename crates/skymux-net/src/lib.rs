//! Networking that knows nothing about tunnels: which destinations are allowed, which
//! addresses may hold a secret, rate limits, TLS, certificate pinning, checking sealed servers,
//! socket tuning, the limit on open files and reading HTTP headers.

mod addresses;
mod attestation;
mod crowd;
mod device_network;
mod egress;
mod http;
mod lookup;
mod open_files;
mod pin;
mod radio;
mod security;
mod signed;
mod socket;
mod tls;
mod wifi;

pub use addresses::{looks_private, read_address, read_search, relay_address, Address};
pub use attestation::{
    AttestationError, EnclaveImage, EnclaveTrust, Measurement, MAX_ATTESTATION_BYTES,
};
pub use crowd::{CrowdStream, CrowdWatch};
pub use device_network::DeviceNetwork;
pub use egress::{EgressPolicy, SMTP_RELAY_PORT};
pub use http::Head;
pub use lookup::lookup;
pub use open_files::raise_open_file_limit;
pub use pin::{build_wss_pinned_tls_config, parse_spki_pin_sha256};
pub use radio::Radio;
pub use security::{
    constant_time_eq, normalize_peer_ip, rate_limit_key, PerIpRateLimiter, DEFAULT_MAX_TRACKED_IPS,
};
pub use signed::{open_signed, AuthorKey, Signer};
pub use socket::{
    connect, connect_holding_back, min_round_trip, set_receive_buffer, tcp_counters,
    tune_tcp_stream, HostCongestionControl, PacketSize, ReceiveBuffer, SendQueue, SocketTuneReport,
    TcpCounters,
};
pub use tls::{
    build_client_tls_config, build_https_client_tls_config, build_https_server_tls_config,
    build_server_tls_config, generate_mtls_pki, install_crypto_provider, parse_server_name,
};
pub use wifi::RadioNudge;
