//! The whole window in memory: a browser on one side, websites on the other, and no relay.

use super::ahead::tests::file;
use super::origins::{Body, BoxError};
use super::*;
use http_body_util::{BodyExt, Empty, Full};
use hyper::client::conn::http2 as browser_http2;
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{CertificateParams, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use skymux_core::PoolConfig;
use skymux_proto::ahead::FileKind;
use std::convert::Infallible;
use std::sync::Mutex;
use tokio::io::DuplexStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const SITE: &str = "www.site.example";

struct Net {
    window: Arc<Window>,
    ca: (rcgen::Certificate, KeyPair),
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Requests that a site got, as `path cookie`.
type Seen = Arc<Mutex<Vec<String>>>;

impl Net {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let certificate = params.self_signed(&key).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certificate.der().clone()).unwrap();
        // Nothing listens there, so whatever is not in this test fails to connect.
        let mut config = PoolConfig::default();
        config.relay_addr = "127.0.0.1:1".to_string();
        let tls = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let pool = CarrierPool::start(config, Arc::new(tls)).unwrap();
        Self {
            window: Arc::new(Window::trusting(pool, roots).unwrap()),
            ca: (certificate, key),
        }
    }

    fn site_tls(&self, name: &str, protocol: &str) -> TlsAcceptor {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec![name.to_string()]).unwrap();
        let certificate = params.signed_by(&key, &self.ca.0, &self.ca.1).unwrap();
        let mut tls = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        tls.alpn_protocols = vec![protocol.as_bytes().to_vec()];
        TlsAcceptor::from(Arc::new(tls))
    }

    /// Connects the window to a site called `host`, as the relay would after naming it. The site
    /// shows a certificate for `certified`.
    fn add_site(&self, host: &str, certified: &str, protocol: &'static str) -> Seen {
        let hello = self.window.sites.origins.early.hello().unwrap();
        let (near, far) = tokio::io::duplex(1 << 16);
        let tls = self.site_tls(certified, protocol);
        let seen = Seen::default();
        let site = tokio::spawn(serve_site(
            tls,
            Whole::<DuplexStream> {
                unread: self
                    .window
                    .sites
                    .origins
                    .early
                    .renamed(&hello, host)
                    .unwrap(),
                ..whole(far)
            },
            protocol,
            seen.clone(),
        ));
        drop(site);
        self.window.sites.origins.adopt(host, hello, near);
        seen
    }

    /// A browser's connection to `host` through the window's proxy.
    async fn visit(&self, host: &str) -> Browser {
        let (near, far) = tokio::io::duplex(1 << 16);
        let window = self.window.clone();
        let to = host.to_string();
        tokio::spawn(async move { window.tunnel(far, Vec::new(), None, &to, HTTPS).await });
        let mut tls = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(OnlyThisKey))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec()];
        let name = ServerName::try_from(host.to_string()).unwrap();
        let tls = TlsConnector::from(Arc::new(tls)).connect(name, near).await;
        let (requests, connection) = browser_http2::handshake(
            TokioExecutor::new(),
            TokioIo::new(tls.expect("the window answers for the site")),
        )
        .await
        .unwrap();
        tokio::spawn(connection);
        Browser {
            requests,
            host: host.to_string(),
        }
    }
}

fn whole(io: DuplexStream) -> Whole<DuplexStream> {
    let (reader, writer) = io.into_halves();
    Whole {
        unread: Vec::new(),
        reader,
        writer,
    }
}

async fn serve_site(tls: TlsAcceptor, io: Whole<DuplexStream>, protocol: &str, seen: Seen) {
    let Ok(tls) = tls.accept(io).await else {
        return;
    };
    let answer = service_fn(move |request: Request<hyper::body::Incoming>| {
        let cookies = request.headers().get_all("cookie").iter();
        let cookies: Vec<_> = cookies.map(|c| c.to_str().unwrap().to_string()).collect();
        let path = request.uri().path().to_string();
        seen.lock()
            .unwrap()
            .push(format!("{path} {}", cookies.join("|")));
        async move {
            let mut response = Response::builder().header("cache-control", "max-age=60");
            if path == "/robots-only" {
                response = response.header("cf-mitigated", "challenge").status(403);
            }
            let body = Full::new(bytes::Bytes::from(format!("this is {path}")));
            Ok::<_, Infallible>(response.body(body).unwrap())
        }
    });
    let io = TokioIo::new(tls);
    let _ = if protocol == "h2" {
        let server = http2::Builder::new(TokioExecutor::new());
        server.serve_connection(io, answer).await
    } else {
        http1::Builder::new().serve_connection(io, answer).await
    };
}

#[derive(Clone)]
struct Browser {
    requests: browser_http2::SendRequest<Body>,
    host: String,
}

fn nothing() -> Body {
    let empty = Empty::new();
    empty
        .map_err(|e: Infallible| -> BoxError { match e {} })
        .boxed_unsync()
}

impl Browser {
    async fn get(&mut self, path: &str, headers: &[(&str, &str)]) -> (Response<()>, String) {
        let mut request = Request::get(format!("https://{}{path}", self.host));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(nothing()).unwrap();
        let answer = self.requests.send_request(request).await.unwrap();
        let (head, body) = answer.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        (Response::from_parts(head, ()), text)
    }
}

const PAGE: [(&str, &str); 2] = [
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
];

/// Stands in for the browser's check of the window's key, which Chrome does.
#[derive(Debug)]
struct OnlyThisKey;

impl ServerCertVerifier for OnlyThisKey {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "the window speaks TLS 1.3".to_string(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = provider().signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, &algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[tokio::test]
async fn a_page_loads_over_a_connection_the_relay_started() {
    for protocol in ["h2", "http/1.1"] {
        let net = Net::new();
        let seen = net.add_site(SITE, SITE, protocol);
        let mut browser = net.visit(SITE).await;
        let cookies = [("cookie", "a=1"), ("cookie", "b=2")];
        let (answer, text) = browser.get("/page", &cookies).await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(text, "this is /page");
        // HTTP/1.1 allows a single header.
        let joined = if protocol == "h2" {
            "a=1|b=2"
        } else {
            "a=1; b=2"
        };
        assert_eq!(*seen.lock().unwrap(), [format!("/page {joined}")]);
        // The same connection serves the next request.
        assert_eq!(browser.get("/next", &[]).await.1, "this is /next");
    }
}

// Asks for the host again in vain, and waits for the relay that is not there.
#[tokio::test(start_paused = true)]
async fn a_host_that_the_relay_misnamed_gets_nothing() {
    let net = Net::new();
    let seen = net.add_site(SITE, "evil.example", "h2");
    let mut browser = net.visit(SITE).await;
    let (answer, _) = browser.get("/secret", &[]).await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_file_asked_for_ahead_is_sent_once() {
    let net = Net::new();
    let seen = net.add_site(SITE, SITE, "h2");
    let url = |path: &str| format!("https://{SITE}{path}");
    let headers = hyper::HeaderMap::new();
    for path in ["/a.css", "/b.css"] {
        let file = file(&url(path), FileKind::Style);
        net.window
            .sites
            .ahead
            .ask_now(file, SITE, &headers, &net.window.sites.origins);
    }
    let mut browser = net.visit(SITE).await;
    let referer = format!("https://{SITE}/");
    let style = [
        ("referer", &*referer),
        ("sec-fetch-mode", "no-cors"),
        ("sec-fetch-dest", "style"),
    ];
    let with = |more| [&style[..], &[more]].concat();
    let (_, text) = browser.get("/a.css", &with(("cookie", "who=me"))).await;
    assert_eq!(text, "this is /a.css");
    // Asks for a part, so the whole file is no answer.
    browser.get("/b.css", &with(("range", "bytes=1-2"))).await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.iter().filter(|s| *s == "/a.css ").count(), 1);
    assert_eq!(seen.iter().filter(|s| s.starts_with("/a.css")).count(), 1);
    assert_eq!(seen.iter().filter(|s| s.starts_with("/b.css")).count(), 2);
}

#[tokio::test]
async fn a_site_that_checks_browsers_is_left_to_the_browser() {
    let net = Net::new();
    net.add_site(SITE, SITE, "h2");
    let mut browser = net.visit(SITE).await;
    let (answer, _) = browser.get("/robots-only", &PAGE).await;
    assert_eq!(answer.status(), StatusCode::TEMPORARY_REDIRECT);
    let expected = format!("https://{SITE}/robots-only");
    assert_eq!(answer.headers()["location"], expected.as_str());
    assert!(net.window.sites.left_alone().contains(SITE));
}

#[tokio::test]
async fn only_connections_for_http2_are_opened() {
    let hello = |protocols: &[&str]| {
        let mut tls = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        tls.alpn_protocols = protocols.iter().map(|p| p.as_bytes().to_vec()).collect();
        let name = SITE.try_into().unwrap();
        let mut connection = rustls::ClientConnection::new(Arc::new(tls), name).unwrap();
        let mut hello = Vec::new();
        connection.write_tls(&mut hello).unwrap();
        hello
    };
    for (sent, expected) in [
        (hello(&["h2", "http/1.1"]), true),
        // A WebSocket.
        (hello(&["http/1.1"]), false),
        (hello(&[]), false),
        (b"GET / HTTP/1.1\r\n\r\n".to_vec(), false),
        (Vec::new(), false),
    ] {
        // Whatever was read has to be passed on if the browser is left alone.
        let mut read = sent[..sent.len().min(7)].to_vec();
        let mut rest = &sent[read.len()..];
        assert_eq!(read_hello(&mut rest, &mut read).await, expected);
        assert_eq!([&read[..], rest].concat(), sent);
    }
}

#[tokio::test]
async fn only_the_page_itself_gets_what_was_asked_for_ahead() {
    let own = format!("https://{SITE}/");
    for (referer, dest, expected) in [
        (Some(&*own), "script", 1),
        // Would show another website that this one was opened.
        (Some("https://evil.example/"), "script", 2),
        (None, "script", 2),
        // A script's own request.
        (Some(&*own), "empty", 2),
    ] {
        let net = Net::new();
        let seen = net.add_site(SITE, SITE, "h2");
        let file = file(&format!("https://{SITE}/x"), FileKind::Script);
        let (ahead, origins) = (&net.window.sites.ahead, &net.window.sites.origins);
        ahead.ask_now(file, SITE, &hyper::HeaderMap::new(), origins);
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut headers = vec![("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", dest)];
        headers.extend(referer.map(|r| ("referer", r)));
        net.visit(SITE).await.get("/x", &headers).await;
        assert_eq!(seen.lock().unwrap().len(), expected, "{referer:?} {dest}");
    }
}
