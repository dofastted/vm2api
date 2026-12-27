//! HTTP/1 vectored writes retain each Bytes allocation until it leaves Hyper's queue.
//! Track only those allocations, never a connection-wide byte count or body poll.
use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::Instant;

pub struct GatewayListener(pub TcpListener);

struct Pending {
    written: usize,
    length: usize,
    deadline: Instant,
    receipt: oneshot::Sender<usize>,
}

#[derive(Clone)]
pub struct GatewayConnection {
    pub peer: SocketAddr,
    writes: Arc<Mutex<BTreeMap<usize, Pending>>>,
}

pub struct GatewaySocket {
    tcp: TcpStream,
    connection: GatewayConnection,
}

impl Listener for GatewayListener {
    type Io = GatewaySocket;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (tcp, peer) = Listener::accept(&mut self.0).await;
        let _ = tcp.set_nodelay(true);
        let connection = GatewayConnection {
            peer,
            writes: Default::default(),
        };
        (GatewaySocket { tcp, connection }, peer)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

impl Connected<IncomingStream<'_, GatewayListener>> for GatewayConnection {
    fn connect_info(stream: IncomingStream<'_, GatewayListener>) -> Self {
        stream.io().connection.clone()
    }
}

struct TrackedBytes {
    data: Vec<u8>,
    connection: GatewayConnection,
}

impl AsRef<[u8]> for TrackedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for TrackedBytes {
    fn drop(&mut self) {
        let start = self.data.as_ptr() as usize;
        if let Some(pending) = self.connection.writes.lock().remove(&start) {
            let _ = pending.receipt.send(pending.written);
        }
    }
}

impl GatewayConnection {
    pub(crate) fn track(
        &self,
        data: Vec<u8>,
        deadline: Instant,
    ) -> (Bytes, oneshot::Receiver<usize>) {
        let (receipt, rx) = oneshot::channel();
        self.writes.lock().insert(
            data.as_ptr() as usize,
            Pending {
                written: 0,
                length: data.len(),
                deadline,
                receipt,
            },
        );
        (
            Bytes::from_owner(TrackedBytes {
                data,
                connection: self.clone(),
            }),
            rx,
        )
    }
}

impl AsyncRead for GatewaySocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for GatewaySocket {
    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(data)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let socket = self.get_mut();
        let mut pending = socket.connection.writes.lock();
        if pending.values().any(|p| Instant::now() >= p.deadline) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        let result = Pin::new(&mut socket.tcp).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(mut remaining)) = result
            && !pending.is_empty()
        {
            for slice in bufs {
                if remaining == 0 {
                    break;
                }
                let count = remaining.min(slice.len());
                let ptr = slice.as_ptr() as usize;
                if let Some((&start, p)) = pending.range_mut(..=ptr).next_back()
                    && start + p.written == ptr
                    && count <= p.length - p.written
                {
                    p.written += count;
                }
                remaining -= count;
            }
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}
