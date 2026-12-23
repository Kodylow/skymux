//! TLS connections whose first message goes out before anyone knows which server it is for.
//!
//! The first message, the client hello, holds a random number, the public half of a key made for
//! this connection, and the server's name. The device makes it for a name that does not exist. The
//! relay puts in the name of a host that the page needs and sends it there. Once the device learns
//! that name it repeats the same steps with the same random numbers and the same key, so it arrives
//! at the message that the relay sent, and carries on from there. The private half of the key never
//! leaves this module, and TLS still fails unless both ends agree on every byte.
//!
//! Each hello is good for one connection.

use anyhow::{anyhow, ensure, Context as _, Result};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::{SecureRandom as _, SystemRandom};
use rustls::client::{ClientConnection, Resumption};
use rustls::crypto::ring::{default_provider, kx_group};
use rustls::crypto::{
    ActiveKeyExchange, CryptoProvider, GetRandomFailed, SecureRandom, SharedSecret,
    SupportedKxGroup,
};
use rustls::{ClientConfig, NamedGroup, PeerMisbehaved, RootCertStore};
use skymux_net::parse_server_name;
use std::cell::RefCell;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::{client::TlsStream, TlsConnector};

/// Never reaches a server, because the relay replaces it.
const NOBODY: &str = "nobody.invalid";

/// How to speak to websites, the best first.
pub(super) fn protocols() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

/// Everything random in a hello.
struct Tape {
    random: Mutex<Vec<Vec<u8>>>,
    public_key: Vec<u8>,
    private_key: Mutex<Option<EphemeralPrivateKey>>,
}

/// Whether the hello under construction on this thread is the first or a repetition.
enum Head {
    Recording(Arc<Tape>),
    Playing(Arc<Tape>, usize),
}

thread_local! {
    static HEAD: RefCell<Option<Head>> = const { RefCell::new(None) };
}

/// Runs `work`, which must construct one connection, with `head` in place.
fn with_head<T>(head: Head, work: impl FnOnce() -> T) -> T {
    /// Also when `work` panics.
    struct Remove;
    impl Drop for Remove {
        fn drop(&mut self) {
            HEAD.take();
        }
    }
    HEAD.set(Some(head));
    let _remove = Remove;
    work()
}

fn system_random(buf: &mut [u8]) -> Result<(), GetRandomFailed> {
    SystemRandom::new().fill(buf).map_err(|_| GetRandomFailed)
}

#[derive(Debug)]
struct TapedRandom;

impl SecureRandom for TapedRandom {
    fn fill(&self, buf: &mut [u8]) -> Result<(), GetRandomFailed> {
        HEAD.with_borrow_mut(|head| match head {
            None => system_random(buf),
            Some(Head::Recording(tape)) => {
                system_random(buf)?;
                let mut random = tape.random.lock().unwrap_or_else(PoisonError::into_inner);
                random.push(buf.to_vec());
                Ok(())
            }
            Some(Head::Playing(tape, at)) => {
                let random = tape.random.lock().unwrap_or_else(PoisonError::into_inner);
                let same = random.get(*at).filter(|r| r.len() == buf.len());
                buf.copy_from_slice(same.ok_or(GetRandomFailed)?);
                *at += 1;
                Ok(())
            }
        })
    }
}

#[derive(Debug)]
struct TapedX25519;

impl SupportedKxGroup for TapedX25519 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let taped = HEAD.with_borrow(|head| match head {
            Some(Head::Recording(tape) | Head::Playing(tape, _)) => Some(tape.clone()),
            None => None,
        });
        match taped {
            Some(tape) => Ok(Box::new(TapedExchange(tape))),
            None => kx_group::X25519.start(),
        }
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

struct TapedExchange(Arc<Tape>);

impl ActiveKeyExchange for TapedExchange {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let key = self.0.private_key.lock();
        let key = key.unwrap_or_else(PoisonError::into_inner).take();
        let key = key.ok_or(rustls::Error::General("this hello was used".to_string()))?;
        agree_ephemeral(key, &UnparsedPublicKey::new(&X25519, peer), |secret| {
            SharedSecret::from(secret)
        })
        .map_err(|_| PeerMisbehaved::InvalidKeyShare.into())
    }

    fn pub_key(&self) -> &[u8] {
        &self.0.public_key
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

pub(super) struct EarlyHello {
    tape: Arc<Tape>,
    /// What to give the relay.
    pub(super) bytes: Vec<u8>,
}

/// Makes such hellos and finishes their connections.
pub(super) struct EarlyTls(Arc<ClientConfig>);

impl EarlyTls {
    pub(super) fn new(roots: Arc<RootCertStore>) -> Result<Self> {
        let provider = CryptoProvider {
            secure_random: &TapedRandom,
            kx_groups: vec![&TapedX25519, kx_group::SECP256R1, kx_group::SECP384R1],
            ..default_provider()
        };
        // Older versions send the certificate where the relay can read it.
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // What a ticket adds to a hello depends on the server.
        config.resumption = Resumption::disabled();
        config.alpn_protocols = protocols();
        Ok(Self(Arc::new(config)))
    }

    pub(super) fn hello(&self) -> Result<EarlyHello> {
        let private_key = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
            .map_err(|_| anyhow!("cannot make a key"))?;
        let public_key = private_key
            .compute_public_key()
            .map_err(|_| anyhow!("cannot make a key"))?;
        let tape = Arc::new(Tape {
            random: Mutex::default(),
            public_key: public_key.as_ref().to_vec(),
            private_key: Mutex::new(Some(private_key)),
        });
        let bytes = self.write_hello(Head::Recording(tape.clone()), NOBODY)?;
        Ok(EarlyHello { tape, bytes })
    }

    fn write_hello(&self, head: Head, host: &str) -> Result<Vec<u8>> {
        let name = parse_server_name(host)?;
        let mut connection = with_head(head, || ClientConnection::new(self.0.clone(), name))?;
        let mut bytes = Vec::new();
        connection.write_tls(&mut bytes)?;
        ensure!(!connection.wants_write(), "the hello has several parts");
        Ok(bytes)
    }

    /// The hello as the relay sends it to `host`.
    pub(super) fn renamed(&self, hello: &EarlyHello, host: &str) -> Result<Vec<u8>> {
        self.write_hello(Head::Playing(hello.tape.clone(), 0), host)
    }

    /// Finishes the connection to `host`. `io` starts with that server's answer to `hello`.
    pub(super) async fn finish<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        hello: EarlyHello,
        host: &str,
        io: S,
    ) -> Result<TlsStream<AlreadySent<S>>> {
        let sent = self.renamed(&hello, host)?;
        let io = AlreadySent { io, sent, at: 0 };
        let name = parse_server_name(host)?;
        let connector = TlsConnector::from(self.0.clone());
        // Constructs the connection at once, not when it is first waited for.
        let connecting = with_head(Head::Playing(hello.tape, 0), || connector.connect(name, io));
        connecting.await.context("the server did not accept")
    }
}

/// Leaves out the first bytes written, because the relay has sent them.
pub(super) struct AlreadySent<S> {
    io: S,
    sent: Vec<u8>,
    at: usize,
}

impl<S: AsyncRead + Unpin> AsyncRead for AlreadySent<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for AlreadySent<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let due = &self.sent[self.at..];
        if due.is_empty() {
            return Pin::new(&mut self.io).poll_write(cx, buf);
        }
        let len = due.len().min(buf.len());
        if due[..len] != buf[..len] {
            return Poll::Ready(Err(io::Error::other("this is not the hello that was sent")));
        }
        self.at += len;
        Poll::Ready(Ok(len))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(Pin::new(&mut self.io).poll_flush(cx))?;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
