//! Questions: asked on the local page, answered by a stand-in for the AI company, and kept while
//! the device is away.

use crate::common::{free_addr, http_get_raw, loopback_egress_policy, start_test_pool_with_relay};
use serde_json::{json, Value};
use skymux_client::{ClientListenConfig, Engine, SavedPages};
use skymux_core::CarrierPool;
use skymux_relay::{AnswersConfig, RelayConfig};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};

const LIMIT: Duration = Duration::from_secs(20);

/// Stands in for the AI company. It holds every answer until the test lets one go.
struct Provider {
    url: String,
    asked: mpsc::UnboundedReceiver<(String, Value)>,
    answers: Arc<Semaphore>,
}

impl Provider {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let (tell, asked) = mpsc::unbounded_channel();
        let answers = Arc::new(Semaphore::new(0));
        let allowed = answers.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (tell, allowed) = (tell.clone(), allowed.clone());
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let (head, body) = loop {
                        if sock.read_buf(&mut raw).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let text = String::from_utf8_lossy(&raw);
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            if let Ok(body) = serde_json::from_str(body) {
                                break (head.to_string(), body);
                            }
                        }
                    };
                    tell.send((head, body)).unwrap();
                    allowed.acquire().await.unwrap().forget();
                    let reply = json!({
                        "stop_reason": "end_turn",
                        "content": [
                            {"type": "server_tool_use", "name": "web_search"},
                            {"type": "web_search_tool_result", "content": []},
                            {"type": "text", "text": "Gate <b>B4</b>", "citations": [{
                                "type": "web_search_result_location",
                                "url": "https://airport.example/gates",
                                "title": "Gates",
                                "cited_text": "B4 from 9:00",
                            }]},
                        ],
                    });
                    let reply = reply.to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                        reply.len()
                    );
                    let _ = sock.write_all((head + &reply).as_bytes()).await;
                });
            }
        });
        Self {
            url,
            asked,
            answers,
        }
    }

    async fn next_question(&mut self) -> (String, Value) {
        let asked = tokio::time::timeout(LIMIT, self.asked.recv()).await;
        asked.expect("nobody asked").unwrap()
    }

    fn config(&self) -> AnswersConfig {
        let (key, model) = ("sk-stand-in".to_string(), "a-model".to_string());
        AnswersConfig::new(key, model, 100, Some(self.url.clone())).unwrap()
    }
}

fn folder(tag: &str) -> PathBuf {
    let dir = format!("skymux-questions-{tag}-{}", std::process::id());
    let dir = std::env::temp_dir().join(dir);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

struct Device {
    http: SocketAddr,
    /// Dropping it stops the device.
    _engine: Engine,
}

impl Device {
    async fn start(pool: Arc<CarrierPool>, dir: &Path, is_listed: bool) -> Self {
        let http = free_addr().await;
        let saved = SavedPages::new(dir);
        let config = ClientListenConfig {
            socks_listen: free_addr().await.to_string(),
            http_listen: http.to_string(),
            accel_listen: None,
            control_listen: None,
            saved_pages: Some(if is_listed { saved } else { saved.unlisted() }),
            ..ClientListenConfig::default()
        };
        let engine = Engine::start(pool, config).await.unwrap();
        Self {
            http,
            _engine: engine,
        }
    }

    async fn get(&self, path: &str) -> String {
        let host = self.http;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nSec-Fetch-Dest: document\r\n\r\n");
        let reply = tokio::time::timeout(LIMIT * 2, http_get_raw(host, &request)).await;
        String::from_utf8(reply.unwrap()).unwrap()
    }

    async fn post(&self, path: &str, form: &str, origin: &str) -> String {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Length: {}\r\n\r\n{form}",
            self.http,
            form.len()
        );
        String::from_utf8(http_get_raw(self.http, &request).await).unwrap()
    }

    async fn press(&self, path: &str, form: &str) -> String {
        self.post(path, form, &format!("http://{}", self.http))
            .await
    }

    /// Returns the address of the page about the question.
    async fn ask(&self, question: &str) -> String {
        let reply = self.press("/ask", &format!("question={question}")).await;
        let to = reply.split("Location: ").nth(1).expect(&reply);
        to.lines().next().unwrap().to_string()
    }

    /// Follow the page as a browser does, until it stops refreshing itself.
    async fn wait_for_end(&self, address: &str) -> String {
        let mut address = address.to_string();
        let followed = async {
            loop {
                let page = self.get(&address).await;
                let Some(next) = page.split("Refresh: 1; url=").nth(1) else {
                    return page;
                };
                address = next.lines().next().unwrap().to_string();
            }
        };
        tokio::time::timeout(LIMIT, followed).await.expect("no end")
    }
}

fn relay(answers: Option<AnswersConfig>) -> RelayConfig {
    RelayConfig {
        egress_policy: loopback_egress_policy(),
        answers,
        ..RelayConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_comes_back_though_the_device_was_gone_in_between() {
    let mut provider = Provider::start().await;
    let config = relay(Some(provider.config()));
    let (_tmp, _, pool) = start_test_pool_with_relay("questions", config).await;
    let dir = folder("answer");
    let device = Device::start(pool.clone(), &dir, true).await;

    let address = device.ask("Which+gate+%3Cb%3E").await;
    let (head, request) = provider.next_question().await;
    assert!(head.contains("x-api-key: sk-stand-in"), "{head}");
    assert_eq!(request["model"], "a-model");
    assert_eq!(request["messages"][0]["content"], "Which gate <b>");
    let waiting = device.get(&address).await;
    assert!(waiting.contains("Finding the answer"), "{waiting}");

    drop(device);
    provider.answers.add_permits(1);
    let device = Device::start(pool, &dir, true).await;
    let page = device.wait_for_end(&address).await;
    assert!(page.contains("Gate &lt;b>B4&lt;/b>"), "{page}");
    let source = "/page?url=https%3A%2F%2Fairport.example%2Fgates";
    assert!(page.contains(source), "{page}");
    assert!(provider.asked.try_recv().is_err(), "asked and paid twice");

    let list = device.get("/ask").await;
    assert!(list.contains("Which gate &lt;b>"), "{list}");
    let id = address.split_once("id=").unwrap().1;
    device.press("/unask", &format!("id={id}")).await;
    let list = device.get("/ask").await;
    assert!(!list.contains("Which gate"), "{list}");
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_are_off_until_the_owner_of_the_relay_turns_them_on() {
    let (_tmp, _, pool) = start_test_pool_with_relay("questions-off", relay(None)).await;
    let device = Device::start(pool, &folder("off"), false).await;
    let address = device.ask("Why").await;
    let page = device.wait_for_end(&address).await;
    assert!(page.contains("Answers are off"), "{page}");
    let list = device.get("/ask").await;
    assert!(!list.contains("Earlier questions"), "other apps read this");
}

#[tokio::test(flavor = "multi_thread")]
async fn private_words_and_other_sites_send_nothing() {
    let mut provider = Provider::start().await;
    let config = relay(Some(provider.config()));
    let (_tmp, _, pool) = start_test_pool_with_relay("questions-private", config).await;
    let device = Device::start(pool, &folder("private"), true).await;
    let page = device
        .press("/ask", "question=mail+me%40mine.example")
        .await;
    assert!(page.contains("was not sent"), "{page}");
    let evil = device
        .post("/ask", "question=x", "http://evil.example")
        .await;
    assert!(evil.starts_with("HTTP/1.1 403"), "{evil}");
    assert!(!device.get("/ask").await.contains("Earlier questions"));
    assert!(provider.asked.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_never_goes_to_a_relay_it_was_not_meant_for() {
    let mut first = Provider::start().await;
    let mut second = Provider::start().await;
    let config = relay(Some(first.config()));
    let (_tmp, _, pool) = start_test_pool_with_relay("questions-first", config).await;
    let config = relay(Some(second.config()));
    let (_tmp, _, other) = start_test_pool_with_relay("questions-second", config).await;
    let dir = folder("other");
    let device = Device::start(pool, &dir, true).await;
    let address = device.ask("Where").await;
    first.next_question().await;
    // The first relay has it, and holds on to the answer.
    drop(device);
    let device = Device::start(other, &dir, true).await;
    let page = device.wait_for_end(&address).await;
    assert!(page.contains("another SkyMux server"), "{page}");
    device.ask("Here").await;
    let (_, request) = second.next_question().await;
    assert_eq!(request["messages"][0]["content"], "Here");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_few_questions_wait_at_once() {
    let provider = Provider::start().await;
    let config = relay(Some(provider.config()));
    let (_tmp, _, pool) = start_test_pool_with_relay("questions-many", config).await;
    let device = Device::start(pool, &folder("many"), true).await;
    for _ in 0..5 {
        device.ask("Why").await;
    }
    let page = device.press("/ask", "question=Why").await;
    assert!(page.contains("Five questions are waiting"), "{page}");
}
