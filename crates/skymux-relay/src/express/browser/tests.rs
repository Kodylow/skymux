//! With a real browser: `SKYMUX_TEST_BROWSER=/path/to/chrome-headless-shell cargo test`. Without
//! that variable they pass without checking anything.

use super::*;
use crate::dns::{build_edge_tls_config, DnsCache};
use crate::edge::OriginFetcher;
use crate::express::build::{readable_page, Abilities};
use skymux_net::EgressPolicy;
use std::collections::HashMap;
use std::io::{PipeReader, PipeWriter, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{RwLock, RwLockReadGuard};

const SCRIPTS: Abilities = Abilities {
    has_player: false,
    may_run_scripts: true,
    has_reader: true,
};
/// Held alone by the test that fills the disk, which would end every other browser as well.
static DISK: RwLock<()> = RwLock::const_new(());

async fn program() -> Option<(PathBuf, RwLockReadGuard<'static, ()>)> {
    let program = std::env::var_os("SKYMUX_TEST_BROWSER")?;
    Some((program.into(), DISK.read().await))
}

/// Serves `files` by path, and records the requests.
async fn site(files: &[(&str, &str, &str)]) -> (Url, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let files: HashMap<_, _> = files
        .iter()
        .map(|(path, kind, body)| (path.to_string(), (kind.to_string(), body.to_string())))
        .collect();
    let log = Arc::new(Mutex::new(Vec::new()));
    let requests = log.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (files, log) = (files.clone(), log.clone());
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                let read = sock.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(request);
                let missing = ("text/plain".to_string(), "missing".to_string());
                let (kind, body) = files.get(&path).unwrap_or(&missing);
                let status = match &**kind {
                    "redirect" => format!("302 Found\r\nLocation: {body}"),
                    _ => "200 OK".to_string(),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nSet-Cookie: seen=1\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + body).as_bytes()).await;
            });
        }
    });
    (Url::parse(&address).unwrap(), requests)
}

/// May connect to this machine, where the test sites are.
fn loader(program: &Path) -> Loader {
    let config = RelayConfig {
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        express_browser: Some(program.to_path_buf()),
        ..RelayConfig::default()
    };
    Loader::for_tests(OriginFetcher {
        config: Arc::new(config),
        dns_cache: Arc::new(DnsCache::new(0, 16)),
        upstream: build_edge_tls_config(None).unwrap(),
        owner: None,
    })
}

async fn rendered(program: &Path, url: &Url) -> Result<Rendered> {
    let loader = loader(program);
    let (url, page) = loader.load(url.clone(), usize::MAX).await.unwrap();
    render(program, &url, page, &loader).await
}

#[tokio::test]
async fn a_page_made_by_scripts_becomes_plain_html() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let app = r#"
        import { word } from "/word.js";
        const sheet = new CSSStyleSheet();
        sheet.insertRule(".made { color: rgb(1, 2, 3) }");
        document.adoptedStyleSheets = [sheet];
        const answer = await fetch("/api", { method: "POST", body: "ask" });
        const box = document.createElement("div");
        box.attachShadow({ mode: "open" }).innerHTML = "<b>shadow <slot></slot></b>";
        box.textContent = "slotted";
        document.body.innerHTML = `<main class=made>${word} ${await answer.text()}
            <a href="next">more</a><img src="/photo.jpg?a=1&b=2">
            <p style="display:none">hidden</p></main>
            <div role=dialog style="position:fixed;inset:0">Accept cookies?</div>`;
        document.body.append(box);
        new IntersectionObserver((seen) => {
            if (seen[0].isIntersecting) document.body.append("scrolled");
        }).observe(document.body.appendChild(Object.assign(document.createElement("i"),
            { style: "position:absolute;top:3000px;width:9px;height:9px" })));"#;
    let (url, log) = site(&[
        (
            "/",
            "text/html",
            "<title>App</title><body><script type=module src=/app.js></script></body>",
        ),
        ("/app.js", "text/javascript", app),
        (
            "/word.js",
            "text/javascript",
            "export const word = 'imported'",
        ),
        ("/api", "text/plain", "answered"),
    ])
    .await;
    let page = rendered(&program, &url).await.unwrap();
    for part in [
        "imported answered",
        "rgb(1, 2, 3)",
        "<b>shadow slotted</b>",
        "photo.jpg?a=1&amp;b=2",
        "scrolled",
        &format!("{url}next"),
    ] {
        assert!(page.html.contains(part), "{part} in {}", page.html);
    }
    for part in ["<script", "hidden", "Accept cookies"] {
        assert!(!page.html.contains(part), "{part} in {}", page.html);
    }
    let log = log.lock().unwrap();
    assert!(log
        .iter()
        .any(|r| r.starts_with("POST /api") && r.ends_with("ask")));
    assert!(log.iter().all(|r| !r.to_lowercase().contains("\r\ncookie")));
    // Images are loaded later, by whoever asked for the page.
    assert!(!log.iter().any(|r| r.contains("photo")));
}

#[tokio::test]
async fn a_page_cannot_reach_what_the_relay_may_not() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let script = r#"
        const tried = async (name, attempt) => {
            let result = "reached";
            try { await attempt(); } catch { result = "blocked"; }
            document.body.append(`${name} ${result}. `);
        };
        await tried("private", () => fetch("http://10.0.0.1/"));
        await tried("metadata", () => fetch("http://169.254.169.254/latest/"));
        await tried("file", () => fetch("file:///etc/passwd"));
        await tried("socket", () => new Promise((yes, no) => {
            const socket = new WebSocket("ws://" + location.host);
            socket.onopen = yes; socket.onerror = no;
        }));"#;
    let page = format!("<body><script type=module>{script}</script></body>");
    let (url, _) = site(&[("/", "text/html", &page)]).await;
    let page = rendered(&program, &url).await.unwrap();
    for name in ["private", "metadata", "file", "socket"] {
        assert!(
            page.html.contains(&format!("{name} blocked")),
            "{}",
            page.html
        );
    }
}

#[tokio::test]
async fn scripts_get_no_private_answers_even_where_the_relay_may() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let script = r#"
        let result = "read it";
        try { await fetch("/secret"); } catch { result = "was refused"; }
        document.body.append(`This page asked its own private address, and it ${result}.`);"#;
    let page = format!("<body><script type=module>{script}</script></body>");
    let (url, log) = site(&[("/", "text/html", &page)]).await;
    let loader = loader(&program);
    let (url, page) = loader.load(url, usize::MAX).await.unwrap();
    let page = readable_page(url, page, "text/html".into(), &loader, SCRIPTS).await;
    let html = String::from_utf8(page.unwrap().html).unwrap();
    assert!(html.contains("and it was refused."), "{html}");
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn redirects_and_more_requests_than_run_at_once_are_followed() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let script = r#"
        const headers = { Authorization: "Bearer key" };
        const moved = await fetch("/moved", { headers });
        const many = await Promise.all([...Array(40).keys()].map((n) => fetch(`/part?${n}`)));
        const texts = await Promise.all(many.map((part) => part.text()));
        const all = texts.filter((text) => text === "missing").length;
        document.body.append(`${await moved.text()} at ${moved.url}, ${all} parts`);"#;
    let page = format!("<body><script type=module>{script}</script></body>");
    let (elsewhere, other_log) = site(&[("/new", "text/plain", "found")]).await;
    let target = format!("{elsewhere}new");
    let (url, _) = site(&[("/", "text/html", &page), ("/moved", "redirect", &target)]).await;
    let page = rendered(&program, &url).await.unwrap();
    let expected = format!("found at {target}, 40 parts");
    assert!(page.html.contains(&expected), "{}", page.html);
    let other_log = other_log.lock().unwrap();
    assert!(!other_log.iter().any(|r| r.contains("Bearer")));
}

#[tokio::test]
async fn a_page_that_starts_slowly_gets_its_time() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let script = "setTimeout(() => document.body.append('Here at last'), 3000);";
    let hidden = "word ".repeat(200);
    let page = format!("<body><p hidden>{hidden}</p><script>{script}</script></body>");
    let (url, _) = site(&[("/", "text/html", &page)]).await;
    let page = rendered(&program, &url).await.unwrap();
    assert!(page.html.contains("Here at last"), "{}", page.html);
}

#[tokio::test]
async fn a_page_that_never_finishes_is_ended() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let (url, _) = site(&[(
        "/",
        "text/html",
        "<body><script>for (;;) {}</script></body>",
    )])
    .await;
    let started = Instant::now();
    assert!(rendered(&program, &url).await.is_err());
    assert!(started.elapsed() < RENDER_TIME + Duration::from_secs(1));
}

#[tokio::test]
async fn a_relay_without_a_working_browser_goes_on() {
    let config = |program: PathBuf| RelayConfig {
        express_browser: Some(program),
        ..RelayConfig::default()
    };
    let broken = prepare(config("/no/such/browser".into())).await;
    assert_eq!(broken.express_browser, None);
    let Some((program, _disk)) = program().await else {
        return;
    };
    let working = prepare(config(program.clone())).await;
    assert_eq!(working.express_browser, Some(program));
}

const PYTHON: &str = "/usr/bin/python3";

/// Run a Python program in the jail in place of a browser. It writes what it finds to 4.
fn in_jail(
    script: &str,
    argument: &str,
    files: Files,
) -> (Jailed, PathBuf, PipeReader, PipeWriter) {
    let (their_commands, commands) = std::io::pipe().unwrap();
    let (answers, their_answers) = std::io::pipe().unwrap();
    let args = ["-I", "-c", script, argument].map(String::from);
    let folder = new_folder().unwrap();
    let program = Path::new(PYTHON);
    let jailed = Jailed::start(
        program,
        &args,
        folder.clone(),
        their_commands,
        their_answers,
        files,
    );
    (jailed.unwrap(), folder, answers, commands)
}

fn wait_until_gone(folder: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while folder.exists() {
        assert!(std::time::Instant::now() < deadline, "still there");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_browser_that_takes_too_much_is_ended() {
    if !Path::new(PYTHON).exists() {
        return;
    }
    let _disk = DISK.blocking_write();
    let many_processes = r#"
import os, time
for _ in range(1000):
    if os.fork() == 0:
        time.sleep(60)
time.sleep(60)"#;
    let much_memory = r#"
import os, time
for _ in range(3):
    if os.fork() == 0:
        break
held = b"x" * (200 << 20)
time.sleep(60)"#;
    let deleted_files = r#"
import os, time
for n in range(4):
    file = os.open(str(n), os.O_CREAT | os.O_RDWR)
    os.posix_fallocate(file, 0, 100 << 20)
    os.unlink(str(n))
time.sleep(60)"#;
    // Held by a file descriptor, or by a mapping it no longer looks at: not in the process's own count.
    let unmapped_memory = r#"
import os, time
files = [os.memfd_create("x") for _ in range(8)]
for file in files:
    for _ in range(100):
        os.write(file, b"x" * (1 << 20))
time.sleep(60)"#;
    let forgotten_memory = r#"
import mmap, time
for _ in range(8):
    held = mmap.mmap(-1, 100 << 20)
    held.write(b"x" * (100 << 20))
    held.madvise(mmap.MADV_DONTNEED)
    globals().setdefault("all", []).append(held)
time.sleep(60)"#;
    let scripts = [
        many_processes,
        much_memory,
        deleted_files,
        unmapped_memory,
        forgotten_memory,
    ];
    for script in scripts {
        let (_jailed, folder, mut answers, _commands) = in_jail(script, "", Files::Write);
        // Ends only once every process that could write to it has.
        answers.read_to_end(&mut Vec::new()).unwrap();
        wait_until_gone(&folder);
    }
}

/// What a program can do in the jail.
#[test]
fn the_jail_holds() {
    if !Path::new(PYTHON).exists() {
        return;
    }
    let _disk = DISK.blocking_read();
    let secret = std::env::temp_dir().join(format!("skymux-secret-{}", std::process::id()));
    std::fs::write(&secret, "secret").unwrap();
    let script = r#"
import os, signal, socket, sys, ctypes, fcntl
relay = os.getppid()
libc = ctypes.CDLL(None, use_errno=True)
def tried(name, attempt):
    try:
        result = "done" if attempt() != -1 else "refused"
    except OSError:
        result = "refused"
    os.write(4, f"{name} {result}\n".encode())
tried("own file", lambda: open("own", "w").write("x"))
tried("secret", lambda: open(sys.argv[1]).read())
tried("password file", lambda: open("/etc/passwd").read())
tried("relay environment", lambda: open(f"/proc/{relay}/environ").read())
tried("write elsewhere", lambda: open("/tmp/skymux-escape", "w"))
tried("internet socket", lambda: socket.socket())
tried("local socket", lambda: socket.socket(socket.AF_UNIX))
tried("signal", lambda: os.kill(relay, 0))
tried("new session", lambda: os.setsid())
tried("user namespace", lambda: libc.unshare(0x10000000))
tried("other number", lambda: libc.syscall(0x40000000 | 41, 2, 1, 0))
def signal_when_ready():
    ours, _ = os.pipe()
    fcntl.fcntl(ours, fcntl.F_SETOWN, relay)
tried("signal from a pipe", signal_when_ready)
tried("signal from a socket", lambda: fcntl.ioctl(socket.socketpair()[0], 0x8901, relay.to_bytes(4, "little")))
tried("datagrams", lambda: socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM))
tried("open the secret to all", lambda: os.chmod(sys.argv[1], 0o666))
tried("slow the relay", lambda: os.setpriority(os.PRIO_PROCESS, relay, 19))
tried("move the relay", lambda: os.sched_setaffinity(relay, {0}))
tried("lasting memory", lambda: libc.shmget(0, 4096, 0o600))
tried("give the relay a child", lambda: os._exit(0) if (p := libc.syscall(CLONE, 0x8000 | 17, 0, 0, 0, 0)) == 0 else p)
tried("hide", lambda: libc.prctl(4, 0, 0, 0, 0))
tried("dump memory", lambda: libc.setrlimit(4, bytes(16)))
tried("device", lambda: os.mknod("device", 0o60600, os.makedev(254, 0)))
"#;
    let script = script.replace("CLONE", &libc::SYS_clone.to_string());
    let (jailed, folder, mut answers, _commands) =
        in_jail(&script, secret.to_str().unwrap(), Files::Write);
    let mut told = String::new();
    answers.read_to_string(&mut told).unwrap();
    std::fs::remove_file(&secret).unwrap();
    let (first, rest) = told.split_once('\n').unwrap();
    assert_eq!(first, "own file done");
    assert_eq!(rest.lines().count(), 21, "{told}");
    assert!(rest.lines().all(|line| line.ends_with("refused")), "{told}");
    drop(jailed);
    wait_until_gone(&folder);
}

#[tokio::test]
async fn a_page_that_takes_all_memory_is_ended() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let script = "const all = []; for (;;) all.push(new Uint8Array(16 << 20).fill(1));";
    let page = format!(
        "<body>{}<script>{script}</script></body>",
        "text ".repeat(20)
    );
    let (url, _) = site(&[("/", "text/html", &page)]).await;
    let started = Instant::now();
    // Either the script fails and the text survives, or the browser is gone.
    let _ = rendered(&program, &url).await;
    assert!(started.elapsed() < RENDER_TIME + Duration::from_secs(1));
}

#[tokio::test]
async fn the_answer_to_a_search_waits_for_its_results() {
    let Some((program, _disk)) = program().await else {
        return;
    };
    let page = format!(
        "<body><nav>{}</nav><main></main><script>setTimeout(() => {{
            document.querySelector('main').innerHTML = '<p>An airplane'.repeat(5);
        }}, 900)</script>",
        "menu ".repeat(200)
    );
    let (url, _) = site(&[("/search?q=Airplane", "text/html", &page)]).await;
    let url = url.join("/search?q=Airplane").unwrap();
    let loader = loader(&program);
    let (url, answer) = loader.load(url, usize::MAX).await.unwrap();
    let page = readable_page(url, answer, "text/html".into(), &loader, SCRIPTS).await;
    let html = String::from_utf8(page.unwrap().html).unwrap();
    assert_eq!(html.matches("An airplane").count(), 5, "{html}");
}

#[test]
fn a_program_that_needs_no_files_can_make_none() {
    if std::env::var_os("SKYMUX_TEST_BROWSER").is_none() {
        return;
    }
    let script = "import os
def tries(what):
    try: what()
    except OSError: return 'refused'
    return 'done'
def in_memory():
    os.write(os.memfd_create('x'), b'1')
def shared():
    import mmap
    mmap.mmap(-1, 4096)
import signal
signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
os.write(4, ' '.join([tries(lambda: open('f', 'w')), tries(in_memory), tries(shared)]).encode())";
    let (_jailed, _folder, mut answers, _commands) = in_jail(script, "", Files::ReadOnly);
    let mut answer = String::new();
    answers.read_to_string(&mut answer).unwrap();
    assert_eq!(answer, "refused refused refused");
}
