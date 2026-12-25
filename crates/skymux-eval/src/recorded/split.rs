//! Equipment on a plane that splits TCP: it accepts every connection itself, and carries the data to
//! its other half on the ground, which connects to the server.

use super::schedule::{Direction, Item, Piece};
use anyhow::{Context, Result};
use bytes::Bytes;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::Semaphore;

const PIECE_BYTES: usize = 1400;

/// Where the pieces that arrive on one side go, by connection.
#[derive(Default)]
pub struct Arrivals(Mutex<HashMap<u32, UnboundedSender<Piece>>>);

impl Arrivals {
    fn open(&self, conn: u32) -> UnboundedReceiver<Piece> {
        let (tx, rx) = unbounded_channel();
        self.lock().insert(conn, tx);
        rx
    }

    pub fn take(&self, conn: u32, piece: Piece) {
        let end = piece == Piece::End;
        let mut all = self.lock();
        if let Some(tx) = all.get(&conn) {
            // The connection may have ended early.
            let _ = tx.send(piece);
        }
        if end {
            all.remove(&conn);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, UnboundedSender<Piece>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Splitter {
    pub up: Arc<Direction>,
    pub down: Arc<Direction>,
    pub on_plane: Arc<Arrivals>,
    pub on_ground: Arc<Arrivals>,
    /// What may be on its way in each direction of a connection.
    pub up_room: usize,
    pub down_room: usize,
    pub open_delay: Duration,
}

impl Splitter {
    /// `listener` belongs to the plane, where all TCP is redirected to it. Connections to servers
    /// are made from the calling program's own network.
    pub async fn run(self: Arc<Self>, listener: TcpListener) {
        for conn in 1.. {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let me = self.clone();
            tokio::spawn(async move {
                if let Err(e) = me.carry(conn, stream).await {
                    tracing::debug!("connection {conn}: {e:#}");
                }
            });
        }
    }

    async fn carry(&self, conn: u32, plane: TcpStream) -> Result<()> {
        let to = original_destination(&plane)?;
        plane.set_nodelay(true)?;
        let mut to_ground = self.on_ground.open(conn);
        let to_plane = self.on_plane.open(conn);
        for way in [&self.up, &self.down] {
            if way
                .detour
                .is_some_and(|(relay, _)| to.ip().octets() == relay)
            {
                way.goes_far(conn.into());
            }
        }
        let (up_room, down_room) = (room(self.up_room), room(self.down_room));
        self.up
            .push(conn.into(), Item::Piece(conn, Piece::Open(to)));

        let (plane_read, plane_write) = plane.into_split();
        let up = read(conn, plane_read, self.up.clone(), up_room.clone());
        let down = write(plane_write, to_plane, down_room.clone());
        let ground = async {
            to_ground.recv().await;
            tokio::time::sleep(self.open_delay).await;
            let Ok(server) = TcpStream::connect(to).await else {
                self.down.push(conn.into(), Item::Piece(conn, Piece::End));
                return;
            };
            let _ = server.set_nodelay(true);
            let (server_read, server_write) = server.into_split();
            tokio::join!(
                read(conn, server_read, self.down.clone(), down_room),
                write(server_write, to_ground, up_room),
            );
        };
        tokio::join!(up, down, ground);
        Ok(())
    }
}

fn room(bytes: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(bytes))
}

async fn read(conn: u32, mut from: OwnedReadHalf, link: Arc<Direction>, room: Arc<Semaphore>) {
    let mut buf = vec![0u8; PIECE_BYTES];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        let Ok(permit) = room.acquire_many(n as u32).await else {
            break;
        };
        // The other side gives it back once it has passed the data on.
        permit.forget();
        let data = Bytes::copy_from_slice(&buf[..n]);
        link.push(conn.into(), Item::Piece(conn, Piece::Data(data)));
    }
    link.push(conn.into(), Item::Piece(conn, Piece::End));
}

async fn write(mut to: OwnedWriteHalf, mut from: UnboundedReceiver<Piece>, room: Arc<Semaphore>) {
    while let Some(piece) = from.recv().await {
        match piece {
            Piece::Data(data) => {
                if to.write_all(&data).await.is_err() {
                    // Nobody reads any more: end the sender's wait for room.
                    room.close();
                    return;
                }
                room.add_permits(data.len());
            }
            Piece::End => break,
            Piece::Open(_) => {}
        }
    }
    let _ = to.shutdown().await;
}

/// Where a redirected connection was going.
fn original_destination(stream: &TcpStream) -> Result<SocketAddrV4> {
    // SAFETY: all-zero bytes are a valid `sockaddr_in`.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `addr` and `len` outlive the call, and `len` is the size of `addr`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_IP,
            libc::SO_ORIGINAL_DST,
            (&raw mut addr).cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("read where a connection was going");
    }
    Ok(SocketAddrV4::new(
        Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
        u16::from_be(addr.sin_port),
    ))
}
