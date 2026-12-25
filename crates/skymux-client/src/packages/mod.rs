//! A package registry on this device, for `skymux run`. It answers from what SkyMux worked out ahead,
//! and passes everything else on to the real registry, over this device's own encrypted connection.

mod npm;
mod origin;
mod pypi;

use anyhow::{anyhow, ensure, Context, Result};
pub(crate) use origin::Dial;
use origin::{copy_body, Length, Limited, Origin};
use pypi::Pypi;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use skymux_net::Head;
use skymux_proto::packages::{
    Need, PackagesReply, PackagesRequest, MAX_REPLY_BYTES, PACKAGES, WANTED,
};
use std::collections::HashSet;
use std::future::Future;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Asks the relay something, and returns the whole answer.
pub(crate) type AskRelay =
    Arc<dyn Fn(Vec<u8>) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send>> + Send + Sync>;

const NPM: &str = "/npm/";
/// A website can't make a browser send this without asking first, and this never agrees.
pub const RUN_HEADER: &str = "x-skymux-run";
/// Installs whose answers are kept.
const MAX_PLANS: usize = 8;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// What npm and pip send that the registry needs. A sign-in is for the real registry only, and never comes
/// here.
const PASSED_ON: [&str; 8] = [
    "accept",
    "accept-encoding",
    "content-type",
    "content-encoding",
    "user-agent",
    "npm-command",
    "npm-session",
    "range",
];

/// Whether a request to the proxy itself is for this registry.
pub(crate) fn is_for_packages(target: &str) -> bool {
    target.starts_with(NPM) || target.starts_with(pypi::PREFIX)
}

/// What `skymux run` hears about an install.
#[derive(Debug, Serialize, Deserialize)]
pub struct Prepared {
    /// Where npm finds this install's registry, on the same address.
    pub path: String,
    pub packages: usize,
    /// Wanted packages that the registry doesn't show to everyone. npm needs its sign-in for those.
    pub missing: Vec<String>,
}

struct Plan {
    id: String,
    lists: npm::Lists,
}

#[derive(Clone)]
pub(crate) struct Packages {
    npm: Arc<Origin>,
    pypi: Arc<Pypi>,
    ask: AskRelay,
    plans: Arc<Mutex<Vec<Arc<Plan>>>>,
}

/// Trusts the public certificate authorities, and `also` for tests.
fn tls(also: Option<RootCertStore>) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
        .roots
        .extend(also.into_iter().flat_map(|store| store.roots));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn header<'a>(headers: &'a [String], name: &str) -> Option<&'a str> {
    let mut pairs = headers.iter().filter_map(|h| h.split_once(':'));
    pairs
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

/// Whether npm would look this up as a word instead of a range.
fn is_tag(range: &str) -> bool {
    range != "latest" && range.starts_with(|c: char| c.is_ascii_alphabetic() && !"xXv".contains(c))
}

impl Packages {
    pub(crate) fn new(dial: Dial, ask: AskRelay, trusted: Option<RootCertStore>) -> Result<Self> {
        let tls = tls(trusted)?;
        Ok(Self {
            npm: Arc::new(Origin::new(npm::HOST, dial.clone(), tls.clone())),
            pypi: Arc::new(Pypi::new(dial, tls)),
            ask,
            plans: Arc::default(),
        })
    }

    async fn prepare(&self, request: PackagesRequest) -> Result<Prepared> {
        let json = serde_json::to_vec(&request)?;
        let packed = zstd::bulk::compress(&json, 12)?;
        let reply = (self.ask)([&[WANTED], &packed[..]].concat()).await?;
        let (kind, packed) = reply.split_first().context("no answer")?;
        ensure!(
            *kind == PACKAGES,
            "This SkyMux server can't look up packages."
        );
        let json = zstd::bulk::decompress(packed, MAX_REPLY_BYTES)?;
        let found = npm::read_reply(serde_json::from_slice::<PackagesReply>(&json)?)?;
        let is_found = |need: &&Need| {
            !need.range.starts_with("npm:") && !found.iter().any(|p| p.name == need.name)
        };
        let missing = request.wanted.iter().filter(is_found);
        let missing: Vec<_> = missing.map(|need| need.name.clone()).collect();
        let mut id = [0; 8];
        SystemRandom::new()
            .fill(&mut id)
            .map_err(|_| anyhow!("no random numbers"))?;
        let id = id.map(|b| format!("{b:02x}")).concat();
        let mut lists = npm::Lists::new();
        if missing.is_empty() {
            let tagged = request.wanted.iter().filter(|need| is_tag(&need.range));
            let tagged: HashSet<_> = tagged.map(|need| &*need.name).collect();
            lists = npm::load(&self.npm, &found, &tagged).await?;
        }
        let prepared = Prepared {
            path: format!("{NPM}{id}/"),
            packages: lists.len(),
            missing,
        };
        let mut plans = self.plans.lock().unwrap_or_else(PoisonError::into_inner);
        if plans.len() == MAX_PLANS {
            plans.remove(0);
        }
        plans.push(Arc::new(Plan { id, lists }));
        Ok(prepared)
    }

    /// Answers a request for one of the addresses that [`is_for_packages`] knows.
    pub(crate) async fn serve(
        &self,
        local: TcpStream,
        method: &str,
        target: &str,
        headers: &[String],
        early: Vec<u8>,
    ) -> Result<()> {
        let (reader, mut writer) = local.into_split();
        let mut reader = BufReader::new(Cursor::new(early).chain(reader));
        let head = format!("{method} {target} HTTP/1.1\r\n{}\r\n", headers.concat());
        let head = Head::parse(head.as_bytes()).context("malformed request")?;
        let mut body = Limited {
            bytes: Vec::new(),
            max: MAX_REQUEST_BYTES,
        };
        copy_body(&mut reader, &mut body, Length::of_request(&head)?).await?;

        if let Some(path) = target.strip_prefix(pypi::PREFIX) {
            let pypi = &self.pypi;
            return pypi
                .serve(&mut writer, &head, headers, path, &body.bytes)
                .await;
        }
        let path = target.strip_prefix(NPM).unwrap_or_default();
        if (method, path) == ("POST", "prepare") {
            let answer = if header(headers, RUN_HEADER).is_none() {
                Err(anyhow!("only `skymux run` can ask for this"))
            } else {
                match serde_json::from_slice(&body.bytes) {
                    Ok(request) => self.prepare(request).await,
                    Err(e) => Err(e.into()),
                }
            };
            let (status, json) = match answer {
                Ok(prepared) => ("200 OK", serde_json::to_vec(&prepared)?),
                Err(e) => ("502 Bad Gateway", format!("{e:#}").into_bytes()),
            };
            return answer_with(&mut writer, status, &json).await;
        }
        let (id, path) = path.split_once('/').unwrap_or_default();
        let plan = {
            let plans = self.plans.lock().unwrap_or_else(PoisonError::into_inner);
            plans.iter().find(|plan| plan.id == id).cloned()
        };
        let Some(plan) = plan else {
            return answer_with(&mut writer, "404 Not Found", b"{}").await;
        };
        let name = path.replace("%2f", "/").replace("%2F", "/");
        if let Some(list) = plan.lists.get(&name).filter(|_| method == "GET") {
            return answer_with(&mut writer, "200 OK", list).await;
        }
        pass_on(&self.npm, &mut writer, &head, path, &body.bytes).await
    }
}

/// Sends what a tool asks for to the registry, and its answer back as it arrives.
async fn pass_on(
    origin: &Origin,
    writer: &mut (impl AsyncWrite + Unpin),
    head: &Head,
    path: &str,
    body: &[u8],
) -> Result<()> {
    let (method, _) = head.request().context("malformed request")?;
    ensure!(
        matches!(method, "GET" | "POST"),
        "a tool asked for something new"
    );
    let mut request = format!("{method} /{path} HTTP/1.1\r\n");
    for (name, value) in head.headers() {
        if PASSED_ON
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if method == "POST" {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    let opened = match origin.open(&request, body).await {
        Ok(opened) => opened,
        Err(e) => {
            answer_with(writer, "502 Bad Gateway", b"{}").await?;
            return Err(e);
        }
    };
    let status = opened.head.status().unwrap_or(502);
    let mut head = format!("HTTP/1.1 {status} From the registry\r\nConnection: close\r\n");
    for (name, value) in opened.head.headers() {
        let is_ours = [
            "connection",
            "transfer-encoding",
            "keep-alive",
            "content-length",
        ];
        if !is_ours.iter().any(|ours| name.eq_ignore_ascii_case(ours)) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if let Length::Known(len) = opened.length {
        head.push_str(&format!("Content-Length: {len}\r\n"));
    }
    // npm and pip check the hash of a package, so they notice one that was cut short.
    writer.write_all(format!("{head}\r\n").as_bytes()).await?;
    opened.copy_to(writer).await
}

async fn answer_with(
    writer: &mut (impl AsyncWriteExt + Unpin),
    status: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    Ok(writer.write_all(body).await?)
}
