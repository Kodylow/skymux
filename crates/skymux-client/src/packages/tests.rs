use super::*;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

const WHEEL: &str = "/packages/ab/six-1-py3-none-any.whl";
const LIST: &str = r#"{"files": [{"filename": "six-1-py3-none-any.whl", "size": 9, "core-metadata": true,
    "url": "https://files.pythonhosted.org/packages/ab/six-1-py3-none-any.whl"}]}"#;

/// What the registries on the ground have.
fn on_the_ground(path: &str) -> Option<(&'static str, String)> {
    Some(match path {
        "/left/latest" | "/left/2.0.0" => ("x", r#"{"name": "left", "version": "2.0.0"}"#.into()),
        "/left/1.1.0" => ("x", r#"{"name": "left", "version": "1.1.0"}"#.into()),
        "/left/-/left-2.0.0.tgz" => ("x", "the package".into()),
        "/simple/six/" => ("ETag: \"1\"", LIST.into()),
        WHEEL => ("Cache-Control: immutable", "the wheel".into()),
        "/packages/ab/six-1-py3-none-any.whl.metadata" => ("x", "Name: six\n".into()),
        _ => return None,
    })
}

struct Ground {
    packages: Packages,
    asked: Arc<Mutex<Vec<String>>>,
    address: String,
}

impl Ground {
    /// A device whose relay answers every look-up with `reply`.
    async fn start(tag: &str, reply: PackagesReply) -> Self {
        let dir =
            std::env::temp_dir().join(format!("skymux-packages-{tag}-{}", std::process::id()));
        let names = ["registry.npmjs.org", "pypi.org", "files.pythonhosted.org"];
        skymux_net::generate_mtls_pki(&dir, &names.map(str::to_string)).unwrap();
        let file = |name: &str| dir.join(name);
        let (ca, cert, key) = (file("ca.crt"), file("relay.crt"), file("relay.key"));
        let mut trusted = RootCertStore::empty();
        trusted
            .add(CertificateDer::from_pem_file(&ca).unwrap())
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_file(cert).unwrap()],
                PemObject::from_pem_file(key).unwrap(),
            )
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let dial: Dial = Arc::new(move |_| {
            let (device, ground) = tokio::io::duplex(64 * 1024);
            let (acceptor, log) = (acceptor.clone(), log.clone());
            tokio::spawn(async move {
                let mut stream = BufReader::new(acceptor.accept(ground).await.unwrap());
                while let Ok(head) = origin::read_head(&mut stream).await {
                    let path = head.request().unwrap().1.to_string();
                    let is_known = head.header("if-none-match") == Some("\"1\"");
                    let answer = match on_the_ground(&path) {
                        Some(_) if is_known => "HTTP/1.1 304 Same\r\n\r\n".to_string(),
                        Some((extra, body)) => {
                            let len = body.len();
                            let extra = extra.replace('x', "X-Nothing: 1");
                            format!(
                                "HTTP/1.1 200 OK\r\n{extra}\r\nContent-Length: {len}\r\n\r\n{body}"
                            )
                        }
                        None => "HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n".to_string(),
                    };
                    log.lock()
                        .unwrap()
                        .push(if is_known { path + " again" } else { path });
                    stream.get_mut().write_all(answer.as_bytes()).await.unwrap();
                    stream.get_mut().flush().await.unwrap();
                }
            });
            Box::pin(async move { Ok(device) })
        });
        let json = serde_json::to_vec(&reply).unwrap();
        let reply = [&[PACKAGES], &zstd::bulk::compress(&json, 3).unwrap()[..]].concat();
        let ask: AskRelay = Arc::new(move |_| {
            let reply = reply.clone();
            Box::pin(async move { Ok(reply) })
        });
        let packages = Packages::new(dial, ask, Some(trusted)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let ours = packages.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let ours = ours.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::with_capacity(1, &mut stream);
                    let head = origin::read_head(&mut reader).await.unwrap();
                    let (method, target) = head.request().unwrap();
                    let headers: Vec<_> = head
                        .headers()
                        .map(|(k, v)| format!("{k}: {v}\r\n"))
                        .collect();
                    let _ = ours
                        .serve(stream, method, target, &headers, Vec::new())
                        .await;
                });
            }
        });
        Self {
            packages,
            asked,
            address,
        }
    }

    async fn ask(&self, first: &str, headers: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(&self.address).await.unwrap();
        let (address, len) = (&self.address, body.len());
        let request = format!(
            "{first} HTTP/1.1\r\nHost: {address}\r\n{headers}\r\nContent-Length: {len}\r\n\r\n{body}"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

fn found(versions: &[&str]) -> PackagesReply {
    PackagesReply::Versions(vec![skymux_proto::packages::PackageVersions {
        name: "left".to_string(),
        starts_with_latest: false,
        versions: versions.iter().map(|v| v.to_string()).collect(),
    }])
}

fn wants_left() -> PackagesRequest {
    PackagesRequest {
        wanted: vec![Need {
            name: "left".to_string(),
            range: "^1".to_string(),
        }],
        if_needed: Vec::new(),
        node: "v22.0.0".to_string(),
    }
}

#[tokio::test]
async fn npm_gets_the_registrys_own_words_about_the_versions_it_needs() {
    let ground = Ground::start("npm", found(&["1.1.0"])).await;
    let prepared = ground.packages.prepare(wants_left()).await.unwrap();
    assert!(prepared.missing.is_empty());

    let list = ground
        .ask(&format!("GET {}left", prepared.path), "Accept: a/b", "")
        .await;
    let (_, json) = list.split_once("\r\n\r\n").unwrap();
    let list: serde_json::Value = serde_json::from_str(json).unwrap();
    // The relay named only 1.1.0. The newest is there too, or a relay could hide it.
    assert_eq!(list["dist-tags"]["latest"], "2.0.0");
    let versions: Vec<_> = list["versions"].as_object().unwrap().keys().collect();
    assert_eq!(versions, ["1.1.0", "2.0.0"]);

    let package = format!("GET {}left/-/left-2.0.0.tgz", prepared.path);
    let package = ground.ask(&package, "Accept: a/b", "").await;
    assert!(
        package.starts_with("HTTP/1.1 200") && package.ends_with("the package"),
        "{package}"
    );
}

#[tokio::test]
async fn a_version_that_the_registry_does_not_have_ends_the_lookup() {
    let ground = Ground::start("npm-wrong", found(&["6.6.6"])).await;
    assert!(ground.packages.prepare(wants_left()).await.is_err());
}

#[tokio::test]
async fn pip_finds_here_what_was_loaded_ahead() {
    let ground = Ground::start("pip", found(&[])).await;
    let pip = "User-Agent: pip/24.0 {}";
    let site = ground
        .ask("GET /pypi/1/simple/six/", "User-Agent: Mozilla/5.0", "")
        .await;
    assert!(site.starts_with("HTTP/1.1 403"), "{site}");
    assert!(ground.asked().is_empty());

    let request = r#"{"needs": ["Six>=1"], "limits": [], "environment": {}, "installed": [],
        "tags": ["py3-none-any"], "is_upgrade": false, "allows_pre_releases": false,
        "without_dependencies": false, "cache": null}"#;
    let prepare = |headers| ground.ask("POST /pypi/prepare", headers, request);
    assert!(prepare(pip).await.starts_with("HTTP/1.1 4") || ground.asked().is_empty());
    let answer = prepare("x-skymux-run: 1").await;
    let (_, install) = answer.split_once("\r\n\r\n").unwrap();
    let everything = async {
        while ground.asked.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), everything)
        .await
        .expect("not loaded ahead");
    let mut asked = ground.asked();
    asked.sort();
    assert_eq!(asked, [WHEEL, &format!("{WHEEL}.metadata"), "/simple/six/"]);

    // The next install only asks whether the list is still right.
    for install in [install, "2"] {
        let list = ground
            .ask(&format!("GET /pypi/{install}/simple/six/"), pip, "")
            .await;
        let ours = format!("http://{}/pypi/files{WHEEL}", ground.address);
        assert!(list.contains(&ours), "{list}");
    }
    let wheel = ground
        .ask(&format!("GET /pypi/files{WHEEL}"), pip, "")
        .await;
    assert!(
        wheel.contains("Cache-Control: immutable") && wheel.ends_with("the wheel"),
        "{wheel}"
    );
    assert_eq!(ground.asked(), ["/simple/six/ again"]);
}
