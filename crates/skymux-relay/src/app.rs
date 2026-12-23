//! What a relay may offer besides tunnels, such as a website and paid passes.

use crate::http::{HttpRequest, HttpResponse};
use futures_util::future::BoxFuture;
use std::net::IpAddr;

/// Answers for everything the relay itself doesn't handle. The relay keeps tunnels, pairing,
/// device and operator tokens, `/health` and `/debug/proxy` to itself.
pub trait App: Send + Sync + 'static {
    /// Whether a request needs the operator's token. The relay checks it before
    /// [`respond`](Self::respond) sees the request.
    fn operator_only(&self, _request: &HttpRequest) -> bool {
        false
    }

    /// `None` leaves the answer to the relay.
    fn respond<'a>(&'a self, request: &'a HttpRequest) -> BoxFuture<'a, Option<HttpResponse>>;

    /// Decide on a tunnel whose token is neither the operator's nor a paired device's.
    fn admit<'a>(&'a self, peer: IpAddr, token: &'a str) -> BoxFuture<'a, Admission>;
}

pub enum Admission {
    Admitted(Guest),
    Refused,
    /// Too many tries. Worth another one shortly.
    Throttled,
}

/// Someone the app let in.
pub struct Guest {
    /// The same for every tunnel of one guest, and never a secret. Pages the relay prepares for a
    /// guest are kept apart by it.
    pub id: String,
    /// Resolves when the tunnel must close. Dropped as soon as it closes for another reason.
    pub ended: BoxFuture<'static, ()>,
}

/// A relay that only carries tunnels.
pub struct NoApp;

impl App for NoApp {
    fn respond<'a>(&'a self, _request: &'a HttpRequest) -> BoxFuture<'a, Option<HttpResponse>> {
        Box::pin(async { None })
    }

    fn admit<'a>(&'a self, _peer: IpAddr, _token: &'a str) -> BoxFuture<'a, Admission> {
        Box::pin(async { Admission::Refused })
    }
}
