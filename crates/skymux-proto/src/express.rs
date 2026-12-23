//! Express pages: the relay loads a whole web page and sends one small document.
//!
//! The client sends an `ExpressReq` frame holding an [`ExpressRequest`]. The relay answers with
//! `Data` frames under the stream's credit and then `Fin`, or with one `EdgeResp` frame holding an
//! [`ExpressReply`] when there is no document to send.
//!
//! The document is one zstd stream of UTF-8 HTML. If the carrier dies, the client asks again on
//! another one with the same `page_id` and the number of bytes it already has. How the bytes are
//! spread over carriers is no concern of the document.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpressRequest {
    /// Random, so that nobody else can ask for the page while the relay still holds it.
    pub page_id: [u8; 16],
    /// Compressed bytes the client already has.
    pub offset: usize,
    pub url: String,
    pub user_agent: String,
    pub accept_language: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpressReply {
    /// This page has no useful simple version, so open `url` itself.
    OpenOriginal { url: String },
    /// The relay's operator has not turned Express pages on.
    TurnedOff,
    /// The page could not be loaded. `reason` is a sentence for the reader.
    Failed { reason: String },
}
