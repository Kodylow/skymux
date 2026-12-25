//! Loads the parts of a page through the relay's egress policy.

use crate::cores::CpuShare;
use crate::edge::OriginFetcher;
use crate::owner::Owner;
use crate::places::Place;
use bytes::Bytes;
use skymux_net::{EgressPolicy, Head};
use skymux_proto::EdgeRequest;
use std::io::Read;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::debug;
use url::Url;

const PART_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REDIRECTS: usize = 5;
/// For anything that came compressed. The relay's own limit holds for what is sent, and the home
/// pages of large news sites are over 4 MiB.
const MAX_UNPACKED_BYTES: usize = 8 * 1024 * 1024;
/// The same for a page's scripts, which some sites send as one file of about 10 MB. The relay holds
/// one file above the usual limit at a time.
const MAX_LARGE_BYTES: usize = 16 * 1024 * 1024;
static LARGE_FILE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// What to do with an answer that came compressed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unpacking {
    AtOnce,
    /// It may be a large file, when no other large one is held.
    ForScript,
    /// It waits for a core as it came, which can be a thousandth of its size.
    InWork,
}

#[derive(Clone)]
pub(super) struct Response {
    pub(super) status: u16,
    pub(super) head: Head,
    pub(super) body: Bytes,
    is_packed: bool,
    /// Held for as long as the relay holds a large file.
    _large: Option<Arc<OwnedSemaphorePermit>>,
}

impl Response {
    /// `None` when it is not a response, or its body unpacks to more than `max_bytes`.
    async fn parse(
        raw: &Bytes,
        max_bytes: usize,
        unpacking: Unpacking,
        cpu: &CpuShare,
    ) -> Option<Self> {
        let mut large = None;
        let mut is_packed = false;
        let head = Head::parse(raw)?;
        let packed = raw.slice(head.body_start()..);
        let packing = head.header("content-encoding").unwrap_or("identity");
        let body = match &*packing.to_ascii_lowercase() {
            _ if packed.is_empty() => packed,
            "identity" | "" => packed,
            "gzip" | "x-gzip" if unpacking == Unpacking::InWork => {
                is_packed = true;
                packed
            }
            "gzip" | "x-gzip" => {
                let again = packed.clone();
                match cpu.run(move || unpack(&packed, max_bytes)).await? {
                    None if unpacking == Unpacking::ForScript => {
                        large = Some(LARGE_FILE.clone().acquire_owned().await.ok()?);
                        cpu.run(move || unpack(&again, MAX_LARGE_BYTES)).await??
                    }
                    body => body?,
                }
            }
            _ => return None,
        };
        Some(Self {
            status: head.status()?,
            head,
            body,
            is_packed,
            _large: large.map(Arc::new),
        })
    }

    /// The body of a picture. Takes long, so call it on a core of its own.
    pub(super) fn into_picture(self) -> Option<Bytes> {
        if self.is_packed {
            unpack(&self.body, MAX_UNPACKED_BYTES)
        } else {
            Some(self.body)
        }
    }

    pub(super) fn header(&self, name: &str) -> &str {
        self.head.header(name).unwrap_or("")
    }
}

fn unpack(gzip: &[u8], max_bytes: usize) -> Option<Bytes> {
    let mut body = Vec::new();
    let limit = max_bytes as u64 + 1;
    let mut unpacked = flate2::read::MultiGzDecoder::new(gzip).take(limit);
    unpacked.read_to_end(&mut body).ok()?;
    (body.len() <= max_bytes).then(|| body.into())
}

/// Ask for the `https` version when the relay may not connect to port 80, as most may not. Nearly
/// every site has one, and the only other choice is no page.
fn prefer_allowed_port(url: &mut Url, policy: &EgressPolicy) {
    let ports = policy.allowed_ports.as_ref();
    let blocked = ports.is_some_and(|ports| !ports.contains(&80));
    if blocked && url.scheme() == "http" && url.port().is_none() {
        // Both are web schemes, so this cannot fail.
        let _ = url.set_scheme("https");
    }
}

/// Something a page's script asked for.
#[cfg(target_os = "linux")]
pub(super) struct BrowserRequest {
    pub(super) method: String,
    pub(super) url: Url,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

/// Loads the parts of one page. It sends no cookies and nothing else about the reader except what
/// the request names.
#[derive(Clone)]
pub(super) struct Loader {
    pub(super) origin: OriginFetcher,
    pub(super) headers: Vec<(String, String)>,
    pub(super) cpu: CpuShare,
    /// Lent to others while an answer is overdue.
    place: Option<Arc<Place>>,
}

impl Loader {
    /// Of all that the browser said, a site hears its name and its languages.
    pub(super) fn new(
        origin: OriginFetcher,
        owner: &Owner,
        user_agent: String,
        accept_language: String,
        accept: &str,
    ) -> Self {
        let headers = [
            ("User-Agent", user_agent),
            ("Accept-Language", accept_language),
            // Some sites turn away requests without it.
            ("Accept", accept.to_string()),
        ];
        let headers = headers.into_iter().filter(|(_, v)| !v.is_empty());
        let headers = headers.map(|(k, v)| (k.to_string(), v)).collect();
        Self {
            origin,
            headers,
            cpu: CpuShare::of(owner),
            place: None,
        }
    }

    #[cfg(test)]
    pub(super) fn for_tests(origin: OriginFetcher) -> Self {
        let headers = vec![("User-Agent".to_string(), "Test Mobi".to_string())];
        Self {
            origin,
            headers,
            cpu: CpuShare::of(&Owner::Session(0)),
            place: None,
        }
    }

    /// Load `url`, following redirects. Returns the final URL, or a sentence for the reader.
    pub(super) async fn load(&self, url: Url, max_bytes: usize) -> Result<(Url, Response), String> {
        self.follow(url, max_bytes, Unpacking::AtOnce).await
    }

    async fn follow(
        &self,
        mut url: Url,
        max_bytes: usize,
        unpacking: Unpacking,
    ) -> Result<(Url, Response), String> {
        for _ in 0..=MAX_REDIRECTS {
            let headers = self.headers.clone();
            let resp = self.request("GET", &mut url, headers, Vec::new(), max_bytes, unpacking);
            let resp = resp.await?;
            let to = resp.header("location");
            if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) || to.is_empty() {
                return Ok((url, resp));
            }
            url = url
                .join(to)
                .map_err(|_| "The site redirected to an invalid address.")?;
        }
        Err("The site redirected too many times.".to_string())
    }

    /// One request and its answer, which may be a redirect.
    async fn request(
        &self,
        method: &str,
        url: &mut Url,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        max_bytes: usize,
        unpacking: Unpacking,
    ) -> Result<Response, String> {
        url.set_fragment(None);
        prefer_allowed_port(url, &self.origin.config.egress_policy);
        if self.origin.config.https_only && url.scheme() != "https" {
            return Err("The site is not encrypted, so SkyMux does not load it here.".to_string());
        }
        let req = EdgeRequest {
            method: method.to_string(),
            url: url.to_string(),
            headers,
            body,
        };
        let fetch = self.origin.fetch_gzip(&req, max_bytes, self.place.clone());
        let raw = match &self.place {
            Some(place) => place.during(fetch).await,
            None => fetch.await,
        };
        // Here and below, reasons go without the address, which is the reader's business.
        let raw = raw.map_err(|(status, problem)| {
            debug!("part of a page did not load: {problem}");
            match status {
                403 => "The SkyMux server does not connect to that address.",
                504 => "The site took too long to answer.",
                _ => "The site could not be reached.",
            }
            .to_string()
        })?;
        let max_bytes = max_bytes.min(MAX_UNPACKED_BYTES);
        let resp = Response::parse(&raw, max_bytes, unpacking, &self.cpu).await;
        resp.ok_or("The site sent an unreadable answer.".to_string())
    }

    /// The same loader, limited to public addresses whatever the relay's settings allow. A page's
    /// scripts choose the address, read the answer and can send it on, so on a relay that may reach
    /// a private network, any website could otherwise read what is there.
    pub(super) fn for_scripts(&self) -> Self {
        let mut config = (*self.origin.config).clone();
        config.egress_policy = EgressPolicy {
            allow_loopback: false,
            allow_private: false,
            allowed_ports: config.egress_policy.allowed_ports,
        };
        let mut public = self.clone();
        public.origin.config = Arc::new(config);
        public
    }

    /// Load a picture, which has a `place` and is unpacked by [`Response::into_picture`].
    pub(super) async fn load_picture(mut self, url: Url, place: Arc<Place>) -> Option<Response> {
        self.place = Some(place);
        let load = self.follow(url, usize::MAX, Unpacking::InWork);
        let (_, resp) = tokio::time::timeout(PART_TIMEOUT, load).await.ok()?.ok()?;
        (resp.status == 200).then_some(resp)
    }

    /// Load something the page can do without.
    pub(super) async fn load_part(self, url: Url, max_bytes: usize) -> Option<Response> {
        let loaded = tokio::time::timeout(PART_TIMEOUT, self.load(url, max_bytes)).await;
        let (_, resp) = loaded.ok()?.ok()?;
        (resp.status == 200).then_some(resp)
    }
}

/// For the browser that runs a page's scripts.
#[cfg(target_os = "linux")]
impl Loader {
    /// Load something for a page's script. The relay adds nothing about the reader to it, and
    /// passes on no cookie, even one that the site itself has just set. A redirect goes to the
    /// browser, which asks again and knows what to leave out for another site.
    pub(super) async fn load_for_browser(self, wanted: BrowserRequest) -> Option<Response> {
        // What a script wants is often not a page, and some sites check.
        let is_accept = |name: &str| name.eq_ignore_ascii_case("accept");
        let mut headers = self.headers.clone();
        headers.retain(|(name, _)| !is_accept(name));
        if !wanted.headers.iter().any(|(name, _)| is_accept(name)) {
            headers.push(("Accept".to_string(), "*/*".to_string()));
        }
        headers.extend(wanted.headers.into_iter().filter(|(name, _)| {
            let name = name.to_ascii_lowercase();
            let ours = ["cookie", "user-agent", "accept-language", "accept-encoding"];
            let prefixes = ["x-skymux-", "sec-"];
            !ours.contains(&&*name) && !prefixes.iter().any(|p| name.starts_with(p))
        }));
        let mut url = wanted.url;
        let load = self.request(
            &wanted.method,
            &mut url,
            headers,
            wanted.body,
            usize::MAX,
            Unpacking::ForScript,
        );
        tokio::time::timeout(PART_TIMEOUT, load).await.ok()?.ok()
    }

    fn header(&self, name: &str) -> &str {
        let found = self.headers.iter().find(|(k, _)| k == name);
        found.map_or("", |(_, v)| v)
    }

    pub(super) fn user_agent(&self) -> &str {
        self.header("User-Agent")
    }

    pub(super) fn accept_language(&self) -> &str {
        self.header("Accept-Language")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn gzip_is_unpacked_up_to_a_limit() {
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(&[b'a'; 1000]).unwrap();
        let packed = packed.finish().unwrap();
        assert_eq!(unpack(&packed, 1000).unwrap(), [b'a'; 1000][..]);
        assert_eq!(unpack(&packed, 999), None);
        assert_eq!(unpack(b"not gzip", 1000), None);
        assert_eq!(unpack(&packed[..packed.len() / 2], 1000), None);
    }

    #[test]
    fn plain_http_is_upgraded_only_where_port_80_is_closed() {
        let asked = |url: &str, allowed_ports: Option<Vec<u16>>| {
            let mut url = Url::parse(url).unwrap();
            let policy = EgressPolicy {
                allowed_ports,
                ..EgressPolicy::default()
            };
            prefer_allowed_port(&mut url, &policy);
            url.to_string()
        };
        assert_eq!(asked("http://a.b/c", Some(vec![443])), "https://a.b/c");
        assert_eq!(asked("http://a.b/c", Some(vec![80, 443])), "http://a.b/c");
        assert_eq!(asked("http://a.b/c", None), "http://a.b/c");
        assert_eq!(asked("http://a.b:81/c", Some(vec![443])), "http://a.b:81/c");
    }
}
