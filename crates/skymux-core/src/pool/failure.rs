//! Why the pool is not connected, in terms an app can act on.

use std::error::Error;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rustls::AlertDescription;
use tokio_tungstenite::tungstenite;

use crate::metrics::{ConnectFailure, ConnectFailureReason};

/// The most recent failure, kept until the relay answers a ping.
#[derive(Default)]
pub(crate) struct LastFailure(Mutex<Option<ConnectFailure>>);

impl LastFailure {
    fn lock(&self) -> MutexGuard<'_, Option<ConnectFailure>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self) -> Option<ConnectFailure> {
        self.lock().clone()
    }

    pub(super) fn is_rejected(&self) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|f| f.reason == ConnectFailureReason::PassRejected)
    }

    pub(super) fn record(&self, error: &anyhow::Error) {
        let reason = classify(error);
        let mut last = self.lock();
        // A relay that blocks an address after rejections just closes the connection.
        // The rejection is still the reason, and the one the user can fix.
        if reason == ConnectFailureReason::RelayUnreachable
            && last
                .as_ref()
                .is_some_and(|f| f.reason == ConnectFailureReason::PassRejected)
        {
            return;
        }
        let at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        *last = Some(ConnectFailure { reason, at_unix_ms });
    }

    /// Forget the failure, returning whether there was one.
    pub(super) fn clear(&self) -> bool {
        self.lock().take().is_some()
    }
}

/// Whether the relay itself answered and refused this device.
pub(super) fn is_rejection(error: &anyhow::Error) -> bool {
    classify(error) == ConnectFailureReason::PassRejected
}

fn classify(error: &anyhow::Error) -> ConnectFailureReason {
    for cause in error.chain() {
        if let Some(e) = find::<tungstenite::Error>(cause) {
            match e {
                tungstenite::Error::Http(resp) if matches!(resp.status().as_u16(), 401..=403) => {
                    return ConnectFailureReason::PassRejected;
                }
                tungstenite::Error::Tls(tungstenite::error::TlsError::Rustls(e)) => {
                    return classify_tls(e);
                }
                tungstenite::Error::Tls(_) => return ConnectFailureReason::TlsFailed,
                _ => {}
            }
        }
        if let Some(e) = find::<rustls::Error>(cause) {
            return classify_tls(e);
        }
    }
    ConnectFailureReason::RelayUnreachable
}

/// `cause` as an `E`, also from inside an `io::Error`, which hides what it carries from `chain`.
pub(super) fn find<'a, E: Error + 'static>(cause: &'a (dyn Error + 'static)) -> Option<&'a E> {
    let inside = || {
        cause
            .downcast_ref::<std::io::Error>()?
            .get_ref()?
            .downcast_ref()
    };
    cause.downcast_ref().or_else(inside)
}

fn classify_tls(error: &rustls::Error) -> ConnectFailureReason {
    match error {
        // The relay refused this device's client certificate.
        rustls::Error::AlertReceived(
            AlertDescription::AccessDenied
            | AlertDescription::BadCertificate
            | AlertDescription::CertificateExpired
            | AlertDescription::CertificateRequired
            | AlertDescription::CertificateRevoked
            | AlertDescription::CertificateUnknown
            | AlertDescription::DecryptError
            | AlertDescription::UnknownCA
            | AlertDescription::UnsupportedCertificate,
        ) => ConnectFailureReason::PassRejected,
        _ => ConnectFailureReason::TlsFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, Context};
    use std::io;
    use tokio_tungstenite::tungstenite::http::Response;

    fn http(status: u16) -> anyhow::Error {
        let resp = Response::builder().status(status).body(None).unwrap();
        tungstenite::Error::Http(resp).into()
    }

    fn tls(e: rustls::Error) -> anyhow::Error {
        io::Error::new(io::ErrorKind::InvalidData, e).into()
    }

    #[test]
    fn failures_map_to_what_the_user_can_do() {
        use ConnectFailureReason::*;
        assert_eq!(classify(&http(401)), PassRejected);
        assert_eq!(classify(&http(502)), RelayUnreachable);
        // From a carrier that was already in use when the answer came.
        let late = http(401).downcast::<tungstenite::Error>().unwrap();
        assert_eq!(classify(&io::Error::other(late).into()), PassRejected);
        assert_eq!(
            classify(&anyhow!("relay connect timed out")),
            RelayUnreachable
        );
        assert_eq!(
            classify(&tls(rustls::Error::AlertReceived(
                AlertDescription::UnknownCA
            ))),
            PassRejected
        );
        let bad_cert = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        let wrapped = Err::<(), _>(tls(bad_cert))
            .context("handshake")
            .unwrap_err();
        assert_eq!(classify(&wrapped), TlsFailed);
    }

    #[test]
    fn a_rejection_outlives_the_address_block_that_follows_it() {
        let last = LastFailure::default();
        last.record(&http(401));
        last.record(&anyhow!("connection reset"));
        assert!(last.is_rejected());
        assert!(last.clear());
        last.record(&anyhow!("connection reset"));
        assert!(!last.is_rejected());
    }
}
