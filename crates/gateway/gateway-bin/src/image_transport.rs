//! HTTP/1 vectored writes retain each Bytes allocation until it leaves Hyper's queue.
//! Track only those allocations, never a connection-wide byte count or body poll.
use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::Instant;

pub struct GatewayListener(pub TcpListener);

/// Every client connection of this process, upgraded ones included.
#[cfg(unix)]
static OPEN: Mutex<BTreeSet<RawFd>> = Mutex::new(BTreeSet::new());

/// Ends every client connection. To the requests on them it looks like their clients left, so
/// each route settles by its own rule for that. Returns how many connections were open.
pub(crate) fn disconnect_clients() -> usize {
    #[cfg(unix)]
    {
        let open = OPEN.lock();
        for fd in open.iter() {
            // SAFETY: a socket leaves OPEN, under this lock, before its descriptor is closed.
            unsafe { libc::shutdown(*fd, libc::SHUT_RDWR) };
        }
        open.len()
    }
    #[cfg(not(unix))]
    0
}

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

#[cfg(unix)]
impl Drop for GatewaySocket {
    fn drop(&mut self) {
        OPEN.lock().remove(&self.tcp.as_raw_fd());
    }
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
        #[cfg(unix)]
        OPEN.lock().insert(tcp.as_raw_fd());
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

    /// Bytes written so far of the tracked data at address `start`, until it is
    /// dropped. Final once its deadline has passed: nothing is written after that.
    pub(crate) fn written(&self, start: usize) -> Option<usize> {
        self.writes.lock().get(&start).map(|p| p.written)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_stalled_write_reports_a_final_count_after_its_deadline() {
        let mut listener = GatewayListener(TcpListener::bind("127.0.0.1:0").await.unwrap());
        // It never reads, so the socket buffers fill up.
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut socket, _) = listener.accept().await;
        let connection = socket.connection.clone();
        let deadline = Instant::now() + Duration::from_millis(500);
        let data = vec![0_u8; 64 << 20];
        let start = data.as_ptr() as usize;
        let (bytes, mut receipt) = connection.track(data, deadline);
        let write = tokio::time::timeout_at(deadline, socket.write_all(&bytes)).await;
        assert!(!matches!(write, Ok(Ok(()))));

        let written = connection.written(start).unwrap();
        assert!(written > 0 && written < bytes.len(), "{written}");
        assert!(receipt.try_recv().is_err());
        assert!(socket.write(&bytes[written..]).await.is_err());
        assert_eq!(connection.written(start), Some(written));

        drop(bytes);
        assert_eq!(connection.written(start), None);
        assert_eq!(receipt.try_recv(), Ok(written));
    }
}
