//! Guards on the public web pages, which people often open on slow plane Wi-Fi.

use skymux_service::billing::{handle_billing_request, BillingService};
use std::net::{IpAddr, Ipv4Addr};

/// Ten 1,460-byte TCP segments (14,600 bytes) arrive in the first round trip. This leaves
/// 600 bytes for response headers, so a page never needs a second 600 ms satellite trip.
const MAX_PAGE_BYTES: usize = 14_000;
/// TLS and HTTP/2 use some of that trip too. Measured behind an HTTP/2 front, 12,870 bytes took a
/// second trip and 12,620 did not. The other pages still need compression to fit.
const MAX_LANDING_BYTES: usize = 12_620;

async fn page(path: &str) -> String {
    let billing = BillingService::new_from_env();
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let (status, content_type, body) =
        handle_billing_request(&billing, peer, "GET", path, &[], &[]).await;
    assert_eq!(status, "200 OK", "{path}");
    assert!(content_type.starts_with("text/html"), "{path}");
    String::from_utf8(body).expect("pages are UTF-8")
}

#[tokio::test]
async fn pages_fit_in_the_first_round_trip_with_only_local_visual_enhancements() {
    for path in ["/landing", "/pricing", "/checkout/success"] {
        let html = page(path).await;
        let budget = if path == "/landing" {
            MAX_LANDING_BYTES
        } else {
            MAX_PAGE_BYTES
        };
        assert!(
            html.len() <= budget,
            "{path} is {} bytes, over the {budget} budget",
            html.len()
        );
        // Only the optional poster and non-blocking styles may load separately.
        // Keep scripts inline so downloads never wait for a second request.
        let style = if path == "/landing" {
            "/alpine.css"
        } else {
            "/ticket.css"
        };
        let mut rest = html
            .replace(&format!(r#"<link rel="stylesheet" href="{style}" media="print" onload="this.media='all'">"#), "")
            .replace(&format!(r#"<noscript><link rel="stylesheet" href="{style}"></noscript>"#), "");
        if path == "/landing" {
            rest = rest.replacen(r#"<img src="/alpine.webp""#, "", 1);
        }
        for loads_a_file in [
            "<script src",
            "<img",
            "rel=\"stylesheet\"",
            "@import",
            "url(",
        ] {
            assert!(!rest.contains(loads_a_file), "{path} has {loads_a_file}");
        }
    }
}

#[tokio::test]
async fn pages_make_no_unmeasured_speed_claim() {
    for path in ["/landing", "/pricing", "/checkout/success"] {
        let html = page(path).await.to_lowercase();
        for claim in ["8×", "8x", "× faster", "x faster"] {
            assert!(!html.contains(claim), "{path} claims {claim}");
        }
    }
}
