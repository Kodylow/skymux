//! The local proxies that apps connect to. SOCKS5 and HTTP work the same in both modes; a
//! [`Route`] decides how traffic leaves the device.

mod accept;
mod body;
mod bridge;
pub(crate) mod edge;
pub(crate) mod express;
mod head;
pub(crate) mod http;
mod one_request;
mod request;
mod route;
pub(crate) mod socks5;

pub(crate) use accept::accept_loop;
pub(crate) use head::read_proxy_head;
pub(crate) use one_request::{another_follows, OneRequest};
pub(crate) use request::{HttpClient, PlainRequest};
pub(crate) use route::{dialer, Route};
