//! Joins the website, passes and problem reports into the relay's [`App`].

use crate::billing::{self, BillingService};
use crate::learning::{Learning, Rules};
use crate::passes::{PassGate, PassRefusal};
use crate::reports::Reports;
use crate::{db, downloads, web};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use skymux_proto::learning::Note;
use skymux_relay::{Admission, App, Guest, HttpRequest, HttpResponse};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::warn;

fn is_learning_on() -> bool {
    !std::env::var("SKYMUX_LEARNING").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
}

pub struct Service {
    billing: Arc<BillingService>,
    passes: PassGate,
    reports: Reports,
    learning: Option<Arc<Learning>>,
    has_visitors: bool,
}

impl Service {
    /// Reads `DATABASE_URL`, the Stripe keys and the support address from the environment. Works
    /// without any of them: pages load, reports stay in memory and checkout is closed.
    ///
    /// `secret` is known to the operator only. It signs what the relay learns from devices, unless
    /// `SKYMUX_LEARNING` is `off`.
    ///
    /// `has_visitors` says whether the relay lets anyone read pages on the website, at `/read`. The front
    /// page then offers that.
    ///
    /// Needs a Tokio runtime, and doesn't wait for the database, so a slow one can't keep the relay
    /// from starting. Whatever needs the database first waits for it.
    pub fn from_env(secret: &str, has_visitors: bool) -> Arc<Self> {
        let billing = BillingService::new_from_env();
        let preparing = billing.clone();
        tokio::spawn(async move {
            if let Err(e) = preparing.ensure_schema().await {
                warn!(error = %e, "billing database is not ready; checkout stays closed until it answers");
            }
        });
        Arc::new(Self {
            billing,
            passes: PassGate::default(),
            reports: Reports::new(db::url_from_env()),
            learning: is_learning_on()
                .then(|| Learning::start(secret, db::url_from_env(), Rules::default())),
            has_visitors,
        })
    }

    async fn page(&self, request: &HttpRequest) -> Option<HttpResponse> {
        if request.is_read() {
            if let Some((mime, bytes)) = web::artwork(&request.path) {
                let mut response = HttpResponse::uncached("200 OK", mime, bytes);
                response.headers = "Cache-Control: public, max-age=604800\r\n".into();
                return Some(response);
            }
        }
        let is_home = request.is_read() && request.path == "/" && web::wants_html(request);
        let path = if is_home {
            downloads::warm(request.header("user-agent"));
            "/landing"
        } else {
            request.path.as_str()
        };
        if !billing::is_billing_path(path) {
            return None;
        }
        let (status, content_type, mut body) = billing::handle_billing_request(
            &self.billing,
            request.peer,
            &request.method,
            path,
            &request.headers,
            &request.body,
        )
        .await;
        if status.starts_with("404") && !path.starts_with("/api/") {
            return None;
        }
        if path == "/landing" {
            body = web::offer_reading(body, self.has_visitors);
        }
        Some(
            web::public_page(path, request, content_type, &body)
                .unwrap_or_else(|| HttpResponse::uncached(status, content_type, body)),
        )
    }
}

impl App for Service {
    fn operator_only(&self, request: &HttpRequest) -> bool {
        Reports::operator_only(request) || Learning::operator_only(request)
    }

    fn respond<'a>(&'a self, request: &'a HttpRequest) -> BoxFuture<'a, Option<HttpResponse>> {
        Box::pin(async move {
            if let Some(answer) = downloads::respond(request).await {
                return Some(answer);
            }
            if let Some(answer) = self.page(request).await {
                return Some(answer);
            }
            if let Some(answer) = self.reports.respond(request).await {
                return Some(answer);
            }
            if let Some(learning) = &self.learning {
                if let Some(answer) = learning.respond(request) {
                    return Some(answer);
                }
            }
            // People get a page. Programs get the relay's own answer.
            web::wants_html(request).then(web::not_found)
        })
    }

    fn admit<'a>(&'a self, peer: IpAddr, token: &'a str) -> BoxFuture<'a, Admission> {
        Box::pin(async move {
            match self.passes.decide(&self.billing, peer, token).await {
                Ok(lease) => Admission::Admitted(Guest {
                    id: lease.pass_hash().to_string(),
                    ended: Box::pin(async move { lease.ended().await }),
                }),
                Err(PassRefusal::Rejected) => Admission::Refused,
                Err(PassRefusal::Throttled) => Admission::Throttled,
                Err(PassRefusal::Unchecked) => Admission::Unavailable,
            }
        })
    }

    fn lessons(&self) -> Option<watch::Receiver<Bytes>> {
        Some(self.learning.as_ref()?.lessons())
    }

    fn learn(&self, person: &str, note: Note) {
        if let Some(learning) = &self.learning {
            learning.learn(person, &note);
        }
    }
}
