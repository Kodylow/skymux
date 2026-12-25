//! A device and its relay learn together, over real sockets.

use bytes::Bytes;
use futures_util::future::BoxFuture;
use skymux_client::{share_checkup, ClientListenConfig, Engine, LearningConfig, Pace};
use skymux_core::{CarrierPool, PoolConfig, StreamEvent};
use skymux_net::{EgressPolicy, Signer};
use skymux_proto::checkup::{Cause, Checkup};
use skymux_proto::learning::{Lesson, Note, Reach, Trial, LESSON_PURPOSE};
use skymux_proto::tuning::{Changes, Setting};
use skymux_relay::{run_ws_relay, Admission, App, HttpRequest, HttpResponse, RelayConfig};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

struct Teacher {
    lesson: watch::Sender<Bytes>,
    notes: mpsc::UnboundedSender<Note>,
}

impl App for Teacher {
    fn respond<'a>(&'a self, _: &'a HttpRequest) -> BoxFuture<'a, Option<HttpResponse>> {
        Box::pin(async { None })
    }

    fn admit<'a>(&'a self, _: IpAddr, _: &'a str) -> BoxFuture<'a, Admission> {
        Box::pin(async { Admission::Refused })
    }

    fn lessons(&self) -> Option<watch::Receiver<Bytes>> {
        Some(self.lesson.subscribe())
    }

    fn learn(&self, _person: &str, note: Note) {
        let _ = self.notes.send(note);
    }
}

fn lesson() -> Bytes {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let trials = Reach::ALL.map(|reach| Trial {
        id: 7,
        reach,
        old: Changes::default(),
        new: Changes::default().with(Setting::PageShare, 1.5).unwrap(),
        share: 1.0,
    });
    let lesson = Lesson {
        number: 1,
        good_until: now.as_secs() + 60,
        best: Default::default(),
        trials: trials.into(),
    };
    let json = serde_json::to_vec(&lesson).unwrap();
    Signer::new(b"relay", LESSON_PURPOSE).sign(&json).into()
}

/// Answers every byte with one byte.
async fn echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let byte = conn.read_u8().await?;
                conn.write_u8(byte).await?;
                conn.shutdown().await
            });
        }
    });
    addr
}

async fn relay(app: Teacher) -> SocketAddr {
    // Reserved by binding, then released for the relay.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let config = RelayConfig {
        listen_addr: addr.to_string(),
        egress_policy: EgressPolicy {
            allow_loopback: true,
            allow_private: false,
            allowed_ports: None,
        },
        ..RelayConfig::default()
    };
    tokio::spawn(run_ws_relay(config, TOKEN.to_string(), Arc::new(app)));
    while TcpStream::connect(addr).await.is_err() {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_reports_only_while_its_owner_shares() {
    let (notes, mut noted) = mpsc::unbounded_channel();
    let app = Teacher {
        lesson: watch::Sender::new(lesson()),
        notes,
    };
    let (relay, origin) = (relay(app).await, echo().await);

    let mut config = PoolConfig::default();
    config.relay_addr = format!("ws://{relay}/mux");
    config.num_carriers = 2;
    config.optimistic_open = true;
    config.auth_token = Some(TOKEN.to_string());
    config.allow_insecure_ws = true;
    let pool = CarrierPool::start_ws(config).unwrap();
    let dir = std::env::temp_dir().join(format!("skymux-learning-e2e-{}", std::process::id()));
    let lesson_file = dir.join("lesson");
    let listen = ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: "127.0.0.1:0".to_string(),
        accel_listen: None,
        control_listen: None,
        learning: LearningConfig {
            pace: Pace {
                settle: Duration::ZERO,
                turn: Duration::from_millis(20),
                answers: 3,
                longest_turn: Duration::from_secs(20),
                rest: Duration::from_millis(5),
            },
            file: Some(lesson_file.clone()),
            ..LearningConfig::default()
        },
        ..ClientListenConfig::default()
    };
    let mut engine = Engine::start(pool.clone(), listen).await.unwrap();
    let browsing = tokio::spawn(async move {
        loop {
            let mut stream = pool.open_stream("127.0.0.1", origin.port()).await.unwrap();
            stream.send_data(b"x").await.unwrap();
            while let Some(StreamEvent::Data(_)) = stream.recv().await {}
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });

    let quiet = tokio::time::timeout(Duration::from_millis(500), noted.recv()).await;
    assert!(quiet.is_err(), "sent something without a yes");

    engine.share_learning(true);
    let note = tokio::time::timeout(Duration::from_secs(20), noted.recv()).await;
    let Some(Note::Trial(result)) = note.expect("no result arrived") else {
        panic!("the relay is gone");
    };
    assert_eq!(result.trial, 7);

    engine.share_learning(false);
    // One may be on its way.
    let _ = tokio::time::timeout(Duration::from_millis(200), async {
        while noted.recv().await.is_some() {}
    })
    .await;
    let quiet = tokio::time::timeout(Duration::from_millis(300), noted.recv()).await;
    assert!(quiet.is_err(), "went on after a no");

    // On a computer the choice is made in another program, while this one runs.
    engine.follow_sharing(|| true);
    let note = tokio::time::timeout(Duration::from_secs(20), noted.recv()).await;
    assert!(note.is_ok_and(|note| note.is_some()), "missed a later yes");

    let checkup = Checkup::new(Some(Cause::SlowLine), None, 8.0);
    share_checkup(&lesson_file, &checkup).unwrap();
    let arrives = async { while noted.recv().await != Some(Note::Checkup(checkup)) {} };
    let arrived = tokio::time::timeout(Duration::from_secs(20), arrives).await;
    arrived.expect("the checkup never arrived");
    std::fs::remove_dir_all(&dir).unwrap();
    browsing.abort();
}
