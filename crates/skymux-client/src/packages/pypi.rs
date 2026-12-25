//! The Python package index on this device. pip asks for one thing after another and waits for each.
//! SkyMux works out what those will be, asks for many at the same time, and pip then finds them here. What pip gets is what the real index sent, apart from the addresses of the files.

use super::ahead::{Ahead as Plan, Load, Machine, PipRequest, Release};
use super::answers::{answer_with, header, pass_on, RUN_HEADER};
use super::origin::{unpack, Dial, Origin};
use anyhow::{ensure, Context, Result};
use rustls::ClientConfig;
use sha2::{Digest, Sha224};
use skymux_net::Head;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{watch, OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

pub(super) const PREFIX: &str = "/pypi/";
pub(super) const FILES_HOST: &str = "https://files.pythonhosted.org/";
const LIST_TYPE: &str = "application/vnd.pypi.simple.v1+json";
/// The longest lists have tens of thousands of files.
const MAX_LIST_BYTES: usize = 64 * 1024 * 1024;
/// Long lists take many times their size in memory while they are read.
const UNPACKED_AT_ONCE: usize = 4;
/// Lists are kept packed, so that the next install only asks whether they changed.
const MAX_KEPT_LISTS_BYTES: usize = 32 * 1024 * 1024;
/// Larger files don't gain from being asked for ahead, and would fill the memory.
const MAX_AHEAD_BYTES: usize = 8 * 1024 * 1024;
/// A larger file than this waits until it is clear that no other release is needed.
const SMALL_BYTES: usize = 1024 * 1024;
/// How much is loaded ahead, or waits for pip, at once.
const ROOM: usize = 64 * 1024 * 1024;
/// pip may never ask for some of them.
const MAX_KEPT_NAMES: usize = 10_000;
/// pip may have ended without asking for a file.
const KEEP: Duration = Duration::from_secs(15 * 60);

/// What the index said about a package.
struct List {
    status: u16,
    etag: Option<String>,
    is_packed: bool,
    body: Vec<u8>,
}

impl List {
    fn unpack(&self) -> Result<Vec<u8>> {
        unpack(
            self.is_packed.then_some("gzip"),
            self.body.clone(),
            MAX_LIST_BYTES,
        )
    }
}

/// A list that one install uses, however often it asks.
struct Page {
    install: String,
    since: Instant,
    before: Option<Arc<List>>,
    list: OnceCell<Arc<List>>,
}

impl Page {
    fn len(&self) -> usize {
        self.list
            .get()
            .or(self.before.as_ref())
            .map_or(0, |list| list.body.len())
    }
}

struct File {
    content_type: String,
    cache_control: String,
    body: Vec<u8>,
    _room: Option<OwnedSemaphorePermit>,
}

/// A file that is asked for before pip wants it.
struct Ahead {
    is_started: AtomicBool,
    file: watch::Sender<Loaded>,
}

#[derive(Clone, Default)]
enum Loaded {
    #[default]
    NotYet,
    Failed,
    Done(Arc<File>),
}

impl Ahead {
    async fn wait(&self) -> Option<Arc<File>> {
        let mut loaded = self.file.subscribe();
        let loaded = loaded
            .wait_for(|loaded| !matches!(loaded, Loaded::NotYet))
            .await
            .ok()?;
        match &*loaded {
            Loaded::Done(file) => Some(file.clone()),
            _ => None,
        }
    }
}

pub(super) struct Pypi {
    index: Origin,
    files: Origin,
    pages: Mutex<HashMap<String, Arc<Page>>>,
    ahead: Mutex<HashMap<String, Arc<Ahead>>>,
    /// Files that pip kept from an earlier install without SkyMux, under their own address.
    kept: Mutex<HashSet<String>>,
    room: Arc<Semaphore>,
    unpacking: Semaphore,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Nothing but letters, digits and marks that mean nothing in an address.
fn is_plain(path: &str) -> bool {
    let is_known = |b: u8| b.is_ascii_alphanumeric() || b"-_.+!/%~".contains(&b);
    !path.is_empty() && path.bytes().all(is_known) && !path.split('/').any(|part| part == "..")
}

fn is_file(path: &str) -> bool {
    path.starts_with("packages/") && is_plain(path)
}

/// A website can't call itself pip without asking first, and nobody agrees.
fn is_pip(headers: &[String]) -> bool {
    header(headers, "user-agent").is_some_and(|agent| agent.starts_with("pip/"))
}

/// Points the addresses of all files here.
fn with_local_files(json: &str, host: &str) -> String {
    json.replace(
        &format!("\"{FILES_HOST}packages/"),
        &format!("\"http://{host}{PREFIX}files/packages/"),
    )
}

impl Pypi {
    pub(super) fn new(dial: Dial, tls: Arc<ClientConfig>) -> Self {
        Self {
            index: Origin::new("pypi.org", dial.clone(), tls.clone()),
            files: Origin::new("files.pythonhosted.org", dial, tls),
            pages: Mutex::default(),
            ahead: Mutex::default(),
            kept: Mutex::default(),
            room: Arc::new(Semaphore::new(ROOM)),
            unpacking: Semaphore::new(UNPACKED_AT_ONCE),
        }
    }

    pub(super) async fn serve(
        self: &Arc<Self>,
        writer: &mut (impl AsyncWrite + Unpin),
        head: &Head,
        headers: &[String],
        path: &str,
        body: &[u8],
    ) -> Result<()> {
        let (method, _) = head.request().context("malformed request")?;
        if (method, path) == ("POST", "prepare") && header(headers, RUN_HEADER).is_some() {
            let install = self.look_ahead(serde_json::from_slice(body)?)?;
            return answer_with(writer, "200 OK", install.as_bytes()).await;
        }
        if !is_pip(headers) {
            return answer_with(writer, "403 Forbidden", b"{}").await;
        }
        ensure!(method == "GET", "pip asked for something new");
        if let Some(path) = path.strip_prefix("files/").filter(|path| is_file(path)) {
            return self.serve_file(writer, head, headers, path).await;
        }
        // `<install>/simple/<name>/`
        let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
        let [install, "simple", name] = parts[..] else {
            return answer_with(writer, "404 Not Found", b"{}").await;
        };
        if !is_plain(name) {
            return answer_with(writer, "404 Not Found", b"{}").await;
        }
        let list = match self.list(install, name).await {
            Ok(list) => list,
            Err(e) => {
                answer_with(writer, "502 Bad Gateway", b"{}").await?;
                return Err(e);
            }
        };
        if list.status != 200 {
            return answer_with(writer, &format!("{} From the index", list.status), b"{}").await;
        }
        let host = header(headers, "host").unwrap_or_default().to_string();
        let _turn = self.unpacking.acquire().await?;
        let json = tokio::task::spawn_blocking(move || {
            let json = String::from_utf8(list.unpack()?)?;
            anyhow::Ok(with_local_files(&json, &host))
        });
        let json = json.await??;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {LIST_TYPE}\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nConnection: close\r\n\r\n",
            json.len()
        );
        writer.write_all(head.as_bytes()).await?;
        Ok(writer.write_all(json.as_bytes()).await?)
    }

    async fn list(&self, install: &str, name: &str) -> Result<Arc<List>> {
        let page = {
            let mut pages = lock(&self.pages);
            let known = pages.get(name).cloned();
            match known {
                Some(page) if page.install == install => page,
                old => {
                    let before =
                        old.and_then(|p| p.list.get().cloned().or_else(|| p.before.clone()));
                    let page = Arc::new(Page {
                        install: install.to_string(),
                        since: Instant::now(),
                        before,
                        list: OnceCell::new(),
                    });
                    while pages.values().map(|p| p.len()).sum::<usize>() > MAX_KEPT_LISTS_BYTES {
                        let oldest = pages.iter().min_by_key(|(_, p)| p.since);
                        let Some(oldest) = oldest.map(|(name, _)| name.clone()) else {
                            break;
                        };
                        pages.remove(&oldest);
                    }
                    pages.insert(name.to_string(), page.clone());
                    page
                }
            }
        };
        let list = page
            .list
            .get_or_try_init(|| self.load_list(name, page.before.as_ref()));
        list.await.cloned()
    }

    async fn load_list(&self, name: &str, before: Option<&Arc<List>>) -> Result<Arc<List>> {
        let mut request = format!(
            "GET /simple/{name}/ HTTP/1.1\r\nAccept: {LIST_TYPE}\r\nAccept-Encoding: gzip\r\n\
             User-Agent: skymux\r\n"
        );
        let before = before.filter(|list| list.status == 200);
        if let Some(etag) = before.and_then(|list| list.etag.as_ref()) {
            request.push_str(&format!("If-None-Match: {etag}\r\n"));
        }
        let opened = self.index.open(&request, b"").await?;
        let status = opened.head.status().unwrap_or(0);
        let etag = opened.head.header("etag").map(str::to_string);
        let encoding = opened.head.header("content-encoding");
        ensure!(
            matches!(encoding, None | Some("gzip")),
            "packed in an unknown way"
        );
        let is_packed = encoding.is_some();
        let body = opened.read(MAX_KEPT_LISTS_BYTES).await?;
        if let (304, Some(before)) = (status, before) {
            return Ok(before.clone());
        }
        ensure!(
            matches!(status, 200 | 404),
            "the index answered {status} for {name}"
        );
        Ok(Arc::new(List {
            status,
            etag,
            is_packed,
            body,
        }))
    }

    async fn serve_file(
        self: &Arc<Self>,
        writer: &mut (impl AsyncWrite + Unpin),
        head: &Head,
        headers: &[String],
        path: &str,
    ) -> Result<()> {
        if lock(&self.kept).remove(path) {
            // pip looks into its own files first, and has this one.
            let head = format!(
                "HTTP/1.1 302 Found\r\nLocation: {FILES_HOST}{path}\r\nContent-Length: 0\r\n\
                 Cache-Control: no-store\r\nConnection: close\r\n\r\n"
            );
            return Ok(writer.write_all(head.as_bytes()).await?);
        }
        // A file that still waits for room would wait for this one.
        let ahead = lock(&self.ahead)
            .remove(path)
            .filter(|ahead| ahead.is_started.swap(true, Ordering::Relaxed))
            .filter(|_| header(headers, "range").is_none());
        if let Some(ahead) = ahead {
            if let Some(file) = ahead.wait().await {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
                     Cache-Control: {}\r\nConnection: close\r\n\r\n",
                    file.content_type,
                    file.body.len(),
                    file.cache_control
                );
                writer.write_all(head.as_bytes()).await?;
                return Ok(writer.write_all(&file.body).await?);
            }
        }
        pass_on(&self.files, writer, head, path, b"").await
    }

    /// Loads a file unless that has begun. With a size, it waits until there is room for it.
    fn start(self: &Arc<Self>, path: &str, size: Option<usize>) -> Arc<Ahead> {
        let ahead = {
            let mut all = lock(&self.ahead);
            if let Some(known) = all.get(path) {
                return known.clone();
            }
            let ahead = Arc::new(Ahead {
                is_started: AtomicBool::new(size.is_none()),
                file: watch::Sender::default(),
            });
            all.insert(path.to_string(), ahead.clone());
            ahead
        };
        let (this, path, entry) = (self.clone(), path.to_string(), ahead.clone());
        tokio::spawn(async move {
            let mut room = None;
            if let Some(size) = size {
                let size = u32::try_from(size).unwrap_or(u32::MAX);
                room = this.room.clone().acquire_many_owned(size).await.ok();
                if entry.is_started.swap(true, Ordering::Relaxed) {
                    // pip came first, and gets it from the real server.
                    return;
                }
            }
            let file = this
                .load_file(&path, size.unwrap_or(MAX_AHEAD_BYTES), room)
                .await;
            entry
                .file
                .send_replace(file.map_or(Loaded::Failed, |file| Loaded::Done(Arc::new(file))));
            // From here on, pip taking the file frees its room.
            let entry = Arc::downgrade(&entry);
            tokio::time::sleep(KEEP).await;
            let mut all = lock(&this.ahead);
            if all
                .get(&path)
                .is_some_and(|now| Weak::as_ptr(&entry) == Arc::as_ptr(now))
            {
                all.remove(&path);
            }
        });
        ahead
    }

    async fn load_file(
        &self,
        path: &str,
        max: usize,
        room: Option<OwnedSemaphorePermit>,
    ) -> Result<File> {
        let request = format!("GET /{path} HTTP/1.1\r\nUser-Agent: skymux\r\n");
        let opened = self.files.open(&request, b"").await?;
        ensure!(opened.head.status() == Some(200), "there is no such file");
        ensure!(
            opened.head.header("content-encoding").is_none(),
            "packed twice"
        );
        let value = |name: &str, or: &str| opened.head.header(name).unwrap_or(or).to_string();
        Ok(File {
            content_type: value("content-type", "application/octet-stream"),
            cache_control: value("cache-control", "no-store"),
            body: opened.read(max).await?,
            _room: room,
        })
    }

    /// Starts to load what pip will ask for, and returns the name of this install.
    fn look_ahead(self: &Arc<Self>, request: PipRequest) -> Result<String> {
        let install = super::random_name()?;
        let cache = request.cache.clone().map(PathBuf::from);
        let plan = Plan::new(request);
        let walk = self.clone().walk(install.clone(), plan, cache);
        tokio::spawn(tokio::time::timeout(KEEP, walk));
        Ok(install)
    }

    async fn walk(self: Arc<Self>, install: String, mut plan: Plan, cache: Option<PathBuf>) {
        let mut loading = JoinSet::new();
        let mut sent = HashSet::new();
        loop {
            for load in plan.take_loads() {
                let (this, machine, install) =
                    (self.clone(), plan.machine.clone(), install.clone());
                loading.spawn(async move {
                    let loaded = match &load {
                        Load::List(name) => this.releases(&install, name, machine).await,
                        Load::Needs(_, path) => this.metadata(path).await,
                    };
                    (load, loaded)
                });
            }
            let next = loading.join_next().await;
            match next {
                Some(Ok((Load::List(name), Ok(Found::Releases(releases))))) => {
                    plan.list_is_here(&name, releases);
                }
                Some(Ok((Load::Needs(name, path), Ok(Found::Metadata(text))))) => {
                    plan.needs_are_here(&name, &path, &text);
                }
                // pip asks for it again, and says what is wrong.
                Some(_) | None => {}
            }
            let is_settled = loading.is_empty();
            let up_to = if is_settled {
                MAX_AHEAD_BYTES
            } else {
                SMALL_BYTES
            };
            for release in plan
                .chosen()
                .filter(|release| (1..=up_to).contains(&release.size))
            {
                if is_file(&release.path) && sent.insert(release.path.clone()) {
                    if cache
                        .as_deref()
                        .is_some_and(|cache| is_in(cache, &release.path))
                    {
                        let mut kept = lock(&self.kept);
                        if kept.len() == MAX_KEPT_NAMES {
                            kept.clear();
                        }
                        kept.insert(release.path.clone());
                    } else {
                        self.start(&release.path, Some(release.size));
                    }
                }
            }
            if is_settled && !plan.has_loads() {
                return;
            }
        }
    }

    async fn releases(&self, install: &str, name: &str, machine: Arc<Machine>) -> Result<Found> {
        ensure!(is_plain(name), "not a name");
        let list = self.list(install, name).await?;
        let _turn = self.unpacking.acquire().await?;
        let releases = tokio::task::spawn_blocking(move || {
            anyhow::Ok(machine.releases(serde_json::from_slice(&list.unpack()?)?))
        });
        Ok(Found::Releases(releases.await??))
    }

    async fn metadata(self: &Arc<Self>, path: &str) -> Result<Found> {
        ensure!(is_file(path), "not a file");
        let file = self.start(&format!("{path}.metadata"), None).wait().await;
        let file = file.context("it couldn't be loaded")?;
        Ok(Found::Metadata(
            String::from_utf8_lossy(&file.body).into_owned(),
        ))
    }
}

/// Whether pip has the file from an install without SkyMux.
fn is_in(cache: &Path, path: &str) -> bool {
    let name = Sha224::digest(format!("{FILES_HOST}{path}"));
    let name: String = name.iter().map(|byte| format!("{byte:02x}")).collect();
    let folders = name[..5].chars().map(String::from).collect::<PathBuf>();
    let file = folders.join(&name);
    ["http-v2", "http"]
        .iter()
        .any(|kind| cache.join(kind).join(&file).exists())
}

enum Found {
    Releases(Vec<Release>),
    Metadata(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_of_files_are_passed_on() {
        assert!(is_file(
            "packages/a5/38/f0/pydantic_core-2.50.5-cp313-manylinux_2_28_x86_64.whl"
        ));
        assert!(is_file("packages/a5/38/f0/torch-2.9.0%2Bcpu.whl.metadata"));
        for path in [
            "",
            "other/a.whl",
            "packages/../a",
            "packages/a b",
            "packages/a\r\nX: 1",
            "packages/a?b",
        ] {
            assert!(!is_file(path), "{path}");
        }
    }

    #[test]
    fn a_website_is_not_pip() {
        let headers = |agent: &str| vec![format!("User-Agent: {agent}\r\n")];
        assert!(is_pip(&headers("pip/24.0 {}")));
        assert!(!is_pip(&headers("Mozilla/5.0 (X11) pip/24.0")));
        assert!(!is_pip(&[]));
    }

    #[test]
    fn only_the_addresses_of_files_change() {
        let json = r#"{"url": "https://files.pythonhosted.org/packages/a.whl", "sha256": "ab"}"#;
        let ours = r#"{"url": "http://127.0.0.1:8080/pypi/files/packages/a.whl", "sha256": "ab"}"#;
        assert_eq!(with_local_files(json, "127.0.0.1:8080"), ours);
        assert_eq!(with_local_files(ours, "127.0.0.1:8080"), ours);
    }
}
