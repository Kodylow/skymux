//! Steps out of the way of browsers where the internet is far away.
//!
//! Chrome loads a page more gently on a slow network, so that a clicked link needn't wait behind
//! the old page. It judges the network by its own connections to sites. Behind a proxy on this
//! device it has none, takes every network for a fast one, and fills the link. On recorded
//! satellite Wi-Fi that made clicked links a quarter slower. So the port in the automatic setup
//! file closes there, and browsers go straight to the sites, as the file tells them to.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use socket2::{Domain, SockRef, Socket, Type};
use tokio::net::TcpListener;
use tracing::warn;

use super::accelerator::DirectAccelerator;

/// How long to wait before trying to open the port again.
const RETRY: Duration = Duration::from_secs(5);
const BACKLOG: i32 = 1024;

impl DirectAccelerator {
    /// Runs `serve` on `listener`, except while the internet is far away. The port then refuses
    /// connections at once, and open ones carry on.
    pub(crate) async fn serve_while_near<F: Future<Output = ()>>(
        self: Arc<Self>,
        listener: TcpListener,
        at: SocketAddr,
        serve: impl Fn(TcpListener) -> F,
    ) {
        let mut is_far = self.is_far.subscribe();
        let mut listener = listener;
        loop {
            let ours = SockRef::from(&listener).try_clone();
            tokio::select! {
                () = serve(listener) => return,
                // The sender lives as long as `self`.
                _ = is_far.wait_for(|far| *far) => {}
            }
            // Otherwise another program could take the browsers' connections meanwhile.
            let mut held = ours.and_then(|socket| stop_listening(socket, at));
            self.lost_port.store(held.is_err(), Ordering::Relaxed);
            let _ = is_far.wait_for(|far| !*far).await;
            listener = loop {
                let opened = match &held {
                    Ok(socket) => listen(socket),
                    Err(e) => Err(e.kind().into()),
                };
                match opened {
                    Ok(listener) => break listener,
                    Err(e) => warn!(error = %e, "can't open the browsers' port again yet"),
                }
                self.lost_port.store(true, Ordering::Relaxed);
                tokio::time::sleep(RETRY).await;
                held = held.or_else(|_| bind(at));
            };
            self.lost_port.store(false, Ordering::Relaxed);
        }
    }
}

/// Keeps the port, but refuses connections to it.
fn stop_listening(socket: Socket, at: SocketAddr) -> io::Result<Socket> {
    // Only here can a socket stop listening without giving up its port for a moment.
    // It needs a port that was asked for by number.
    if cfg!(any(target_os = "linux", target_os = "android")) {
        // First, because two sockets that allow reuse can share a port on which neither listens.
        socket.set_reuse_address(false)?;
        socket.shutdown(std::net::Shutdown::Read)?;
        return Ok(socket);
    }
    drop(socket);
    bind(at)
}

/// A socket that has the port and doesn't listen on it.
fn bind(at: SocketAddr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(at), Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    // Browsers' open connections stay on the port. On Windows this would let others in.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&at.into())?;
    #[cfg(unix)]
    socket.set_reuse_address(false)?;
    Ok(socket)
}

/// Fails while browsers still have connections from before on the port. Allowing reuse here would
/// help, but then a program that bound the port before SkyMux started could listen first.
fn listen(socket: &Socket) -> io::Result<TcpListener> {
    socket.listen(BACKLOG)?;
    // New connections take this over, and must not keep SkyMux from starting again.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    TcpListener::from_std(socket.try_clone()?.into())
}

#[cfg(test)]
mod tests {
    use super::super::answers::ENOUGH_ANSWERS;
    use super::*;
    use skymux_eval::free_port;
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn the_port_refuses_browsers_only_while_the_internet_is_far() {
        let accel = Arc::new(DirectAccelerator::new());
        let at = SocketAddr::from(([127, 0, 0, 1], free_port().unwrap()));
        let listener = TcpListener::bind(at).await.unwrap();
        let (opened, mut listeners) = tokio::sync::mpsc::unbounded_channel();
        let serving = tokio::spawn(
            accel
                .clone()
                .serve_while_near(listener, at, move |listener| {
                    let (active, closed) = tokio::sync::oneshot::channel::<()>();
                    opened.send(closed).unwrap();
                    async move {
                        let _active = active;
                        loop {
                            let (browser, _) = listener.accept().await.unwrap();
                            let _ = browser.readable().await;
                        }
                    }
                }),
        );
        let reaches = |wanted: bool| async move {
            loop {
                // macOS with net.inet.tcp.blackhole=2 silently drops connects to
                // closed ports. We also verify the serving task let go of its listener.
                let Ok(browser) =
                    tokio::time::timeout(Duration::from_millis(250), TcpStream::connect(at)).await
                else {
                    if cfg!(target_os = "macos") && !wanted {
                        return;
                    }
                    continue;
                };
                if let Ok(browser) = &browser {
                    // It leaves nothing behind on the port, which would put off the next opening.
                    SockRef::from(browser)
                        .set_linger(Some(Duration::ZERO))
                        .unwrap();
                }
                if browser.is_ok() == wanted {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let within = |what| tokio::time::timeout(Duration::from_secs(5), what);
        within(reaches(true)).await.unwrap();
        let go_far = || {
            let generation = accel.network().generation;
            for site in 0..ENOUGH_ANSWERS {
                accel.learn_round_trip(&site.to_string(), Duration::from_millis(600), generation);
            }
        };
        for _ in 0..2 {
            let closed = listeners.recv().await.unwrap();
            go_far();
            tokio::time::timeout(Duration::from_secs(5), closed)
                .await
                .unwrap()
                .unwrap_err();
            within(reaches(false)).await.unwrap();
            assert!(TcpListener::bind(at).await.is_err(), "the port is free");
            accel.network_changed();
            within(reaches(true)).await.unwrap();
        }
        let closed = listeners.recv().await.unwrap();
        go_far();
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .unwrap()
            .unwrap_err();
        within(reaches(false)).await.unwrap();
        accel.extension_is_there();
        within(reaches(true)).await.unwrap();
        serving.abort();
    }

    /// Another account's program could otherwise pose as the proxy, now or for the rest of the day.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn no_other_program_gets_the_port_while_it_closes_and_opens() {
        for is_bound_first in [false, true] {
            let at = SocketAddr::from(([127, 0, 0, 1], free_port().unwrap()));
            let reusing = || {
                let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
                socket.set_reuse_address(true).unwrap();
                socket
            };
            let early = is_bound_first.then(reusing);
            if let Some(early) = &early {
                early.bind(&at.into()).unwrap();
            }
            let listener = TcpListener::bind(at).await.unwrap();
            let is_over = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ended = is_over.clone();
            let thief = std::thread::spawn(move || {
                while !ended.load(Ordering::Relaxed) {
                    let late = reusing();
                    let is_bound = late.bind(&at.into()).is_ok();
                    if is_bound && late.listen(1).is_ok()
                        || early.as_ref().is_some_and(|early| early.listen(1).is_ok())
                    {
                        return true;
                    }
                }
                false
            });
            let mut socket = SockRef::from(&listener).try_clone().unwrap();
            drop(listener);
            socket = stop_listening(socket, at).unwrap();
            for _ in 0..2_000 {
                let opened = listen(&socket);
                // The port stays closed as long as someone else could listen on it too.
                assert_eq!(opened.is_err(), is_bound_first, "{opened:?}");
                if opened.is_ok() {
                    drop(opened);
                    socket = stop_listening(socket, at).unwrap();
                }
            }
            is_over.store(true, Ordering::Relaxed);
            assert!(!thief.join().unwrap(), "another program has the port");
        }
    }
}
