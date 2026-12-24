//! End-to-end checks of what a paired device may do, over real sockets.

use crate::common::{free_addr, serve};
use skymux_proto::api::{tunnel_authorization, EARLY_HEADER};
use skymux_proto::{Frame, PROTO_MAGIC};
use skymux_relay::{run_ws_relay, NoApp, RelayConfig, SisterKey, TrustedProxies};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const OPERATOR_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";
const SISTER_KEY: &str = "7d1a9c3e5b8f2046a1c4e7092b6d8f35";

struct Relay {
    addr: SocketAddr,
}

impl Relay {
    /// A relay that trusts the proxy these tests stand in for.
    async fn start() -> Self {
        Self::start_trusting("127.0.0.1").await
    }

    async fn start_trusting(proxies: &str) -> Self {
        let addr = free_addr();
        let cfg = RelayConfig {
            listen_addr: addr.to_string(),
            auth_failure_threshold: 3,
            auth_backoff_base_ms: 60_000,
            sister_key: Some(SisterKey::new(SISTER_KEY.into(), OPERATOR_TOKEN).unwrap()),
            trusted_proxies: proxies.parse::<TrustedProxies>().unwrap(),
            ..RelayConfig::default()
        };
        serve(run_ws_relay(
            cfg,
            OPERATOR_TOKEN.to_string(),
            Arc::new(NoApp),
        ))
        .await;
        Self { addr }
    }

    /// Send one request and return the raw response. A WebSocket upgrade keeps the socket
    /// open, so reading stops at the end of the head in that case.
    async fn send(&self, request: String) -> String {
        let mut socket = TcpStream::connect(self.addr).await.unwrap();
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf))
                .await
                .expect("relay went quiet");
            match read {
                Ok(0) | Err(_) => break,
                Ok(n) => response.extend_from_slice(&buf[..n]),
            }
            if response.starts_with(b"HTTP/1.1 101") {
                break;
            }
        }
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn http(&self, line: &str, token: &str, client: &str, body: &str) -> String {
        self.send(format!(
            "{line} HTTP/1.1\r\nHost: relay\r\nAuthorization: Bearer {token}\r\n\
             X-Forwarded-For: {client}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await
    }

    async fn upgrade(&self, token: &str, client: &str) -> String {
        self.send(format!(
            "GET /mux HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             X-Forwarded-For: {client}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ))
        .await
    }

    async fn pair(&self, client: &str) -> String {
        let issued = self
            .http("POST /pair/issue", OPERATOR_TOKEN, client, "")
            .await;
        let code = json_body(&issued)["code"].as_str().unwrap().to_string();
        let claim = serde_json::json!({ "code": code }).to_string();
        let claimed = self.http("POST /pair/claim", "", client, &claim).await;
        json_body(&claimed)["auth_token"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

fn json_body(response: &str) -> serde_json::Value {
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn paired_device_can_connect_but_holds_no_operator_powers() {
    let relay = Relay::start().await;
    let device = relay.pair("203.0.113.1").await;
    assert_ne!(device, OPERATOR_TOKEN);

    let upgraded = relay.upgrade(&device, "203.0.113.1").await;
    assert!(upgraded.starts_with("HTTP/1.1 101"), "got: {upgraded}");

    for admin in ["POST /pair/issue", "GET /debug/proxy"] {
        let refused = relay.http(admin, &device, "203.0.113.1", "").await;
        assert!(refused.starts_with("HTTP/1.1 401"), "{admin}: {refused}");
    }
}

#[tokio::test]
async fn rejected_tunnel_sign_ins_never_block_pages_or_valid_clients_at_the_address() {
    const CABIN: &str = "203.0.113.5";
    const EXPIRED: [&str; 3] = [
        "SKYMUX-1234-5678-9ABC-DEF0-1234-5678-9ABC-0001",
        "SKYMUX-1234-5678-9ABC-DEF0-1234-5678-9ABC-0002",
        "SKYMUX-1234-5678-9ABC-DEF0-1234-5678-9ABC-0003",
    ];
    let relay = Relay::start().await;
    for _ in 0..40 {
        for expired in EXPIRED {
            let refused = relay.upgrade(expired, CABIN).await;
            assert!(refused.starts_with("HTTP/1.1 401"), "got: {refused}");
        }
        let page = relay.http("GET /health", "", CABIN, "").await;
        assert!(page.starts_with("HTTP/1.1 200"), "got: {page}");
    }
    let valid = relay.upgrade(OPERATOR_TOKEN, CABIN).await;
    assert!(valid.starts_with("HTTP/1.1 101"), "got: {valid}");
}

#[tokio::test]
async fn pairing_guesses_are_limited_per_client_and_leave_everything_else_open() {
    const GUESSER: &str = "198.51.100.66";
    let relay = Relay::start().await;
    let guess = r#"{"code":"000000"}"#;
    for _ in 0..3 {
        let refused = relay.http("POST /pair/claim", "", GUESSER, guess).await;
        assert!(refused.starts_with("HTTP/1.1 401"), "got: {refused}");
    }
    let limited = relay.http("POST /pair/claim", "", GUESSER, guess).await;
    assert!(limited.starts_with("HTTP/1.1 429"), "got: {limited}");

    let page = relay.http("GET /health", "", GUESSER, "").await;
    assert!(page.starts_with("HTTP/1.1 200"), "got: {page}");
    let operator = relay
        .http("POST /pair/issue", OPERATOR_TOKEN, GUESSER, "")
        .await;
    assert!(operator.starts_with("HTTP/1.1 200"), "got: {operator}");
    relay.pair("203.0.113.5").await;
}

/// An operator who has not listed their proxy leaves every user on one address. A client
/// retrying a wrong token must still not lock the others out.
#[tokio::test]
async fn one_bad_client_behind_an_unlisted_proxy_locks_nobody_out() {
    let relay = Relay::start_trusting("").await;
    for _ in 0..20 {
        let refused = relay.upgrade("wrong-token", "198.51.100.66").await;
        assert!(refused.starts_with("HTTP/1.1 401"), "got: {refused}");
        relay
            .http("POST /pair/issue", "wrong-token", "198.51.100.66", "")
            .await;
    }
    let health = relay.http("GET /health", "", "203.0.113.5", "").await;
    assert!(health.starts_with("HTTP/1.1 200"), "got: {health}");
    let device = relay.pair("203.0.113.5").await;
    let upgraded = relay.upgrade(&device, "203.0.113.5").await;
    assert!(upgraded.starts_with("HTTP/1.1 101"), "got: {upgraded}");
}

#[tokio::test]
async fn a_client_cannot_dodge_the_limit_by_inventing_forwarded_addresses() {
    let relay = Relay::start_trusting("").await;
    let guess = r#"{"code":"000000"}"#;
    let mut last = String::new();
    for n in 1..=4 {
        let invented = format!("198.51.100.{n}");
        last = relay.http("POST /pair/claim", "", &invented, guess).await;
    }
    assert!(last.starts_with("HTTP/1.1 429"), "got: {last}");
}

#[tokio::test]
async fn wrong_operator_tokens_are_limited() {
    const GUESSER: &str = "198.51.100.66";
    let relay = Relay::start().await;
    for _ in 0..3 {
        let refused = relay.http("POST /pair/issue", "wrong", GUESSER, "").await;
        assert!(refused.starts_with("HTTP/1.1 401"), "got: {refused}");
    }
    let limited = relay.http("POST /pair/issue", "wrong", GUESSER, "").await;
    assert!(limited.starts_with("HTTP/1.1 429"), "got: {limited}");
}

#[tokio::test]
async fn the_operator_can_see_how_their_request_arrived_and_what_to_trust() {
    let relay = Relay::start_trusting("").await;
    let chain = "198.51.100.7, 192.0.2.8";
    let shown = json_body(
        &relay
            .http("GET /debug/proxy", OPERATOR_TOKEN, chain, "")
            .await,
    );
    assert_eq!(shown["connected_from"], "127.0.0.1");
    assert_eq!(shown["limits_apply_to"], "127.0.0.1");
    let suggested = shown["suggested_trusted_proxies"].as_str().unwrap();

    let relay = Relay::start_trusting(suggested).await;
    let shown = json_body(
        &relay
            .http("GET /debug/proxy", OPERATOR_TOKEN, chain, "")
            .await,
    );
    assert_eq!(shown["limits_apply_to"], "198.51.100.7");
}

#[tokio::test]
async fn long_headers_are_read_whole_and_endless_ones_are_dropped() {
    let relay = Relay::start().await;
    let health = |padding: usize| {
        let cookie = "c".repeat(padding);
        format!("GET /health HTTP/1.1\r\nHost: relay\r\nCookie: {cookie}\r\n\r\n")
    };
    let answered = relay.send(health(10_000)).await;
    assert!(answered.starts_with("HTTP/1.1 200"), "got: {answered}");
    assert_eq!(relay.send(health(40_000)).await, "");
}

#[tokio::test]
async fn a_tunnels_first_bytes_are_used_only_with_a_good_token() {
    let relay = Relay::start().await;
    // The relay repeats what a ping carries.
    let mut early = PROTO_MAGIC.to_vec();
    early.extend_from_slice(&Frame::ping(0x5ee_1ab1e, 7).encode());
    for (token, is_answered) in [(OPERATOR_TOKEN, true), ("wrong-token", false)] {
        let authorization = tunnel_authorization(token, &early);
        let mut socket = TcpStream::connect(relay.addr).await.unwrap();
        let request = format!(
            "GET /mux HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Authorization: {authorization}\r\n\r\n"
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut got = Vec::new();
        let pong = 0x5ee_1ab1e_u64.to_be_bytes();
        let answered = async {
            let mut buf = [0; 4096];
            while !got.windows(8).any(|w| w == pong) {
                match socket.read(&mut buf).await {
                    Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                    _ => return false,
                }
            }
            true
        };
        let answered = tokio::time::timeout(Duration::from_secs(5), answered);
        assert_eq!(answered.await, Ok(is_answered), "{token}");
        let head = String::from_utf8_lossy(&got);
        assert!(head.contains(EARLY_HEADER), "{head}");
    }
}

/// Older devices hold the operator's token, so it must not be enough to name a relay, to which all
/// other devices would then move.
#[tokio::test]
async fn only_another_relay_can_name_a_relay() {
    let relay = Relay::start().await;
    let device = relay.pair("203.0.113.1").await;
    let sister = "wss://sister.invalid/mux";
    let naming = |token: &str| format!("{token}\r\nSkymux-From-Sister: {sister}");
    for token in [OPERATOR_TOKEN, &device] {
        let answer = relay.upgrade(&naming(token), "203.0.113.1").await;
        assert!(answer.starts_with("HTTP/1.1 101"), "{answer}");
        assert!(!answer.contains(sister), "{answer}");
    }
    relay.upgrade(&naming(SISTER_KEY), "203.0.113.2").await;
    let answer = relay.upgrade(&device, "203.0.113.1").await;
    assert!(answer.contains(sister), "{answer}");
    // It opens tunnels and nothing else.
    let issued = relay.http("POST /pair/issue", SISTER_KEY, "203.0.113.3", "");
    assert!(issued.await.starts_with("HTTP/1.1 401"));
}
