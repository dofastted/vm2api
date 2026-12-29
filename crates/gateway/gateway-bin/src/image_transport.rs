//! HTTP/1 vectored writes retain each Bytes allocation until it leaves Hyper's queue.
//! Track only those allocations, never a connection-wide byte count or body poll.
use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use bytes::Bytes;
use futures_util::FutureExt;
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
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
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
    http1: Arc<Http1>,
}

#[derive(Default)]
struct Http1 {
    phase: AtomicU8,
    reader: futures_util::task::AtomicWaker,
}

const AUTHENTICATING: u8 = 1;
const WAITING: u8 = 2;

pub(crate) struct ResponseWatch(Arc<Http1>);

impl Drop for ResponseWatch {
    fn drop(&mut self) {
        self.0.phase.store(0, Ordering::Release);
        self.0.reader.wake();
    }
}

impl ResponseWatch {
    pub(crate) fn watch_disconnect(&self) {
        self.0.phase.store(WAITING, Ordering::Release);
    }
}

pub struct GatewaySocket {
    tcp: TcpStream,
    connection: GatewayConnection,
    deferred_eof: bool,
    probe: &'static [u8],
    checked_fin: bool,
    recheck: Option<Pin<Box<tokio::time::Sleep>>>,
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
            http1: Default::default(),
        };
        #[cfg(unix)]
        OPEN.lock().insert(tcp.as_raw_fd());
        (
            GatewaySocket {
                tcp,
                connection,
                deferred_eof: false,
                probe: &[],
                checked_fin: false,
                recheck: None,
            },
            peer,
        )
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
    /// HTTP/1 runs one handler at a time. Never install a connection-wide
    /// watch for a multiplexed HTTP/2 request.
    pub(crate) fn defer_eof(
        version: http::Version,
        extensions: &http::Extensions,
    ) -> Option<ResponseWatch> {
        if version != http::Version::HTTP_11 {
            return None;
        }
        let info = extensions.get::<axum::extract::ConnectInfo<Self>>()?;
        let http1 = &info.0.http1;
        http1.phase.store(AUTHENTICATING, Ordering::Release);
        Some(ResponseWatch(http1.clone()))
    }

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
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.tcp).poll_read(cx, buf))?;
        if buf.filled().len() != before || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // Hyper can deliver the last body frame and check EOF in the same
        // poll, before the service has even run. Give it a turn to claim EOF.
        if !self.deferred_eof {
            self.deferred_eof = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let http1 = &self.connection.http1;
        if self.checked_fin || http1.phase.load(Ordering::Acquire) != 0 {
            http1.reader.register(cx.waker());
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }
}

impl GatewaySocket {
    fn check_peer(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if let Some(timer) = &mut self.recheck
            && timer.as_mut().poll(cx).is_pending()
        {
            return Ok(());
        }
        if !self.checked_fin {
            let mut byte = [0];
            let Poll::Ready(peek) = self.tcp.poll_peek(cx, &mut ReadBuf::new(&mut byte)) else {
                return Ok(());
            };
            // READ_CLOSED can arrive behind a pipelined request still in the kernel.
            if peek? == 0
                || self
                    .tcp
                    .ready(Interest::READABLE)
                    .now_or_never()
                    .transpose()?
                    .is_some_and(|r| r.is_read_closed())
            {
                // FIN alone also means shutdown(SHUT_WR). A single informational
                // response elicits a reset from a closed peer without committing
                // a final status or interrupting a client still reading.
                self.probe = b"HTTP/1.1 102 Processing\r\n\r\n";
                self.checked_fin = true;
            }
        }
        if let Some(err) = self.tcp.take_error()? {
            return Err(err);
        }
        if self
            .tcp
            .ready(Interest::WRITABLE)
            .now_or_never()
            .transpose()?
            .is_some_and(|r| r.is_write_closed())
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // Unread data and EOF both stay readable. Avoid spinning on readiness.
        let next = Instant::now() + Duration::from_millis(50);
        let timer = self
            .recheck
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(next)));
        timer.as_mut().reset(next);
        let _ = timer.as_mut().poll(cx);
        Ok(())
    }

    fn flush_probe(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.probe.is_empty() {
            let n = std::task::ready!(Pin::new(&mut self.tcp).poll_write(cx, self.probe))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.probe = &self.probe[n..];
        }
        Poll::Ready(Ok(()))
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
        std::task::ready!(socket.flush_probe(cx))?;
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
        // Hyper polls flush even while the service is pending, including when
        // its read buffer is nonempty and it stops checking for EOF. An I/O
        // error here drops the handler and its normal cancellation guards.
        if self.connection.http1.phase.load(Ordering::Acquire) == WAITING {
            self.check_peer(cx)?;
            std::task::ready!(self.flush_probe(cx))?;
        } else if self.checked_fin {
            // The service returning doesn't mean Hyper has written the reply.
            // Exposing EOF earlier truncates large responses under backpressure.
            self.checked_fin = false;
            self.deferred_eof = false;
            self.connection.http1.reader.wake();
        }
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn half_closed_reader_gets_the_entire_backpressured_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        const SIZE: usize = 8 << 20;
        let app =
            axum::Router::new().fallback(|parts: http::request::Parts, _: Bytes| async move {
                let watch = GatewayConnection::defer_eof(parts.version, &parts.extensions).unwrap();
                watch.watch_disconnect();
                tokio::time::sleep(Duration::from_millis(50)).await;
                vec![b'x'; SIZE]
            });
        let server = tokio::spawn(async move {
            axum::serve(
                GatewayListener(listener),
                app.into_make_service_with_connect_info::<GatewayConnection>(),
            )
            .await
            .unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        server.abort();
        let final_reply = reply
            .strip_prefix(b"HTTP/1.1 102 Processing\r\n\r\n")
            .unwrap_or(&reply);
        assert!(final_reply.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let body = final_reply
            .windows(4)
            .position(|s| s == b"\r\n\r\n")
            .unwrap()
            + 4;
        assert_eq!(final_reply.len() - body, SIZE);
    }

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
