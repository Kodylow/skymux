//! Hours pass at once here, on Tokio's paused clock. A second TCP stack stands in for the phone's
//! kernel, with an interface of its own for each app.

mod model;

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SITE: SocketAddrV4 = SocketAddrV4::new(std::net::Ipv4Addr::new(93, 184, 216, 34), 443);
const PHONE: Ipv4Address = Ipv4Address::new(10, 88, 0, 2);
const FIRST_PORT: u16 = 10_000;
const MINUTE: Duration = Duration::from_secs(60);

struct App {
    interface: Interface,
    queues: Queues,
    sockets: SocketSet<'static>,
    handle: SocketHandle,
    /// Gone without a word: its packets lead nowhere.
    vanished: bool,
}

struct Phone {
    stack: Arc<TcpStack>,
    apps: Vec<App>,
}

impl App {
    fn new(port: u16, now: SmolInstant) -> Self {
        let mut queues = Queues {
            incoming: None,
            outgoing: VecDeque::new(),
            mtu: 1500,
        };
        let config = Config::new(HardwareAddress::Ip);
        let mut interface = Interface::new(config, &mut queues, now);
        interface.update_ip_addrs(|addrs| {
            addrs.push(IpCidr::new(IpAddress::Ipv4(PHONE), 32)).unwrap();
        });
        interface
            .routes_mut()
            .add_default_ipv4_route(PHONE)
            .unwrap();
        let buffer = || SocketBuffer::new(vec![0; 4096]);
        let mut socket = Socket::new(buffer(), buffer());
        socket.set_ack_delay(None);
        socket
            .connect(interface.context(), endpoint(SITE), port)
            .unwrap();
        let mut sockets = SocketSet::new(Vec::new());
        let handle = sockets.add(socket);
        Self {
            interface,
            queues,
            sockets,
            handle,
            vanished: false,
        }
    }

    fn socket(&mut self) -> &mut Socket<'static> {
        self.sockets.get_mut(self.handle)
    }

    fn read(&mut self) -> Vec<u8> {
        let socket = self.socket();
        let mut data = vec![0; socket.recv_queue()];
        let len = socket.recv_slice(&mut data).unwrap_or(0);
        data.truncate(len);
        data
    }
}

impl Phone {
    fn new() -> Self {
        Self {
            stack: TcpStack::new(1500),
            apps: Vec::new(),
        }
    }

    /// Open a connection. `None` if it was refused.
    fn connect(&mut self) -> Option<TunStream> {
        let port = FIRST_PORT + self.apps.len() as u16;
        let now = self.stack.lock().now();
        self.apps.push(App::new(port, now));
        self.run_app(self.apps.len() - 1)
    }

    /// Let one app and the stack talk until neither has more to say now.
    fn run_app(&mut self, index: usize) -> Option<TunStream> {
        let mut opened = None;
        loop {
            let now = self.stack.lock().now();
            let app = &mut self.apps[index];
            app.interface.poll(now, &mut app.queues, &mut app.sockets);
            let sent = std::mem::take(&mut app.queues.outgoing);
            if !app.vanished {
                for packet in sent {
                    opened = opened.or(self.stack.receive(packet, true));
                }
            }
            if !self.deliver() {
                return opened.map(|connection| connection.stream);
            }
        }
    }

    /// Give apps what the stack has for them. Says whether there was anything.
    fn deliver(&mut self) -> bool {
        let mut out = VecDeque::new();
        self.stack.poll(&mut out);
        let any = !out.is_empty();
        for packet in out {
            let port = u16::from_be_bytes([packet[22], packet[23]]);
            let app = &mut self.apps[usize::from(port - FIRST_PORT)];
            if app.vanished {
                continue;
            }
            let now = self.stack.lock().now();
            app.queues.incoming = Some(packet);
            app.interface.poll(now, &mut app.queues, &mut app.sockets);
        }
        any
    }

    /// Let time pass for the first app, a second at a time.
    async fn wait(&mut self, time: Duration) {
        for _ in 0..time.as_secs() {
            tokio::time::advance(Duration::from_secs(1)).await;
            self.run_app(0);
        }
    }

    fn state(&mut self, index: usize) -> State {
        self.apps[index].socket().state()
    }
}

/// Write until the app's side is full.
async fn fill(stream: &mut TunWriter) -> usize {
    let mut written = 0;
    let write = async {
        loop {
            written += stream.write(&[7; 4096]).await.unwrap();
        }
    };
    let _ = tokio::time::timeout(Duration::ZERO, write).await;
    written
}

#[tokio::test(start_paused = true)]
async fn a_quiet_connection_stays_open_and_costs_no_wakeups() {
    let mut phone = Phone::new();
    let (_reader, mut writer) = phone.connect().unwrap().into_halves();
    assert_eq!(phone.stack.poll(&mut VecDeque::new()), None);
    phone.wait(10 * MINUTE).await;
    writer.write_all(b"news").await.unwrap();
    phone.run_app(0);
    assert_eq!(phone.apps[0].read(), b"news");

    phone.wait(10 * MINUTE).await;
    writer.shutdown().await.unwrap();
    phone.run_app(0);
    assert_eq!(phone.state(0), State::CloseWait, "no orderly end");
}

#[tokio::test(start_paused = true)]
async fn an_app_may_stop_reading_a_download_for_minutes() {
    let mut phone = Phone::new();
    let (_reader, mut writer) = phone.connect().unwrap().into_halves();
    let written = fill(&mut writer).await;
    phone.wait(30 * MINUTE).await;
    let mut read = 0;
    while read < written {
        let data = phone.apps[0].read();
        assert!(!data.is_empty(), "cut off after {read} of {written} bytes");
        read += data.len();
        phone.wait(Duration::from_secs(1)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_app_that_vanished_is_given_up_on_once_it_owes_an_answer() {
    let mut phone = Phone::new();
    let (mut reader, mut writer) = phone.connect().unwrap().into_halves();
    phone.apps[0].vanished = true;
    phone.wait(10 * MINUTE).await;
    writer.write_all(b"anyone there?").await.unwrap();
    phone.wait(2 * MINUTE).await;
    writer.write_all(b"hello?").await.unwrap();
    phone.wait(2 * MINUTE).await;
    let read = reader.read(&mut [0; 16]).await;
    assert_eq!(read.unwrap_err().kind(), ErrorKind::ConnectionReset);
    assert!(writer.write_all(b"hello?").await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_connection_whose_app_vanished_before_the_end_is_forgotten() {
    let mut phone = Phone::new();
    let (reader, mut writer) = phone.connect().unwrap().into_halves();
    phone.apps[0].vanished = true;
    writer.shutdown().await.unwrap();
    drop((reader, writer));
    phone.wait(4 * MINUTE).await;
    assert!(phone.stack.lock().entries.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_only_the_server_ended_is_given_up_on() {
    let mut phone = Phone::new();
    let (mut reader, mut writer) = phone.connect().unwrap().into_halves();
    writer.shutdown().await.unwrap();
    phone.wait(MINUTE / 2).await;
    phone.apps[0].socket().send_slice(b"more").unwrap();
    phone.run_app(0);
    assert_eq!(reader.read(&mut [0; 16]).await.unwrap(), 4);
    phone.wait(2 * MINUTE).await;
    assert!(reader.read(&mut [0; 16]).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_waited_while_the_engine_was_stopped_still_counts() {
    let mut phone = Phone::new();
    let (_reader, mut writer) = phone.connect().unwrap().into_halves();
    writer.write_all(b"news").await.unwrap();
    phone.deliver();
    tokio::time::advance(5 * MINUTE).await;
    // On waking, the engine looks at its timers before it reads the interface.
    phone.deliver();
    phone.run_app(0);
    assert_eq!(phone.apps[0].read(), b"news");
    assert_eq!(phone.state(0), State::Established);
}

#[tokio::test(start_paused = true)]
async fn a_new_connection_takes_the_place_of_the_quietest_idle_one() {
    let mut phone = Phone::new();
    let (_reader, mut writer) = phone.connect().unwrap().into_halves();
    // The first app is still being sent something, so the second is the quietest idle one.
    fill(&mut writer).await;
    phone.run_app(0);
    let mut streams = vec![phone.connect().unwrap()];
    tokio::time::advance(Duration::from_secs(1)).await;
    streams.extend(std::iter::from_fn(|| phone.connect()));
    assert_eq!(streams.len() + 1, MAX_CONNECTIONS, "closed one in use");

    tokio::time::advance(MINUTE - Duration::from_secs(1)).await;
    let _new = phone.connect().expect("refused a new one");
    phone.deliver();
    assert_eq!(phone.state(1), State::Closed, "the quietest was kept");
    assert_eq!(phone.state(0), State::Established);
    assert_eq!(phone.state(2), State::Established);
    let mut quietest = streams.remove(0).into_halves().0;
    assert!(quietest.read(&mut [0; 16]).await.is_err(), "never told");

    // Places are lent only until the quiet ones have left.
    tokio::time::advance(MINUTE).await;
    let more = Vec::from_iter(std::iter::from_fn(|| phone.connect()));
    assert_eq!(more.len(), LEAVING - 1, "one was taken before");
    streams.clear();
    phone.deliver();
    assert!(phone.connect().is_some());
}
