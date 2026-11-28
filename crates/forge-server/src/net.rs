//! How the archiver accepts connections.
//!
//! - HTTP/1.1 only ([`serve_http1`]): with HTTP/2 a client could stall a response
//!   through flow control without any blocked socket write, out of reach of the
//!   write deadline.
//! - Writes may not stall forever ([`DeadlineListener`]): a client that stops
//!   reading would otherwise keep its response indefinitely. A write that makes
//!   no progress for the deadline fails; hyper then drops the connection and the
//!   response body with it.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::Listener;
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, Sleep};

/// A TCP listener whose connections fail any write that stays blocked for
/// longer than `write_timeout`. Reads are not limited (idle keep-alive is fine).
#[derive(Debug)]
pub struct DeadlineListener {
    inner: TcpListener,
    write_timeout: Duration,
}

impl DeadlineListener {
    /// Wrap `inner`.
    #[must_use]
    pub fn new(inner: TcpListener, write_timeout: Duration) -> Self {
        Self {
            inner,
            write_timeout,
        }
    }
}

impl Listener for DeadlineListener {
    type Io = DeadlineStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, addr) = Listener::accept(&mut self.inner).await;
        (DeadlineStream::new(io, self.write_timeout), addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A stream whose blocked writes time out (see [`DeadlineListener`]).
#[derive(Debug)]
pub struct DeadlineStream<S> {
    inner: S,
    timeout: Duration,
    /// Armed while a write is blocked; reset by any progress.
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<S> DeadlineStream<S> {
    /// Wrap `inner`: a write blocked for `timeout` fails with `TimedOut`.
    #[must_use]
    pub fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            stalled: None,
        }
    }

    fn guard<T>(&mut self, cx: &mut Context<'_>, res: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if res.is_ready() {
            self.stalled = None;
            return res;
        }
        let timeout = self.timeout;
        let timer = self.stalled.get_or_insert_with(|| Box::pin(sleep(timeout)));
        if timer.as_mut().poll(cx).is_ready() {
            self.stalled = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "write stalled: peer is not reading",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for DeadlineStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for DeadlineStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let res = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.guard(cx, res)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let res = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.guard(cx, res)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let res = Pin::new(&mut this.inner).poll_flush(cx);
        this.guard(cx, res)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let res = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.guard(cx, res)
    }
}

/// Serve `router` over HTTP/1.1 only (upgrades enabled, for WebSockets) on the
/// connections `listener` accepts, until `shutdown` resolves. In-flight
/// connections are not waited for.
///
/// # Errors
/// None today; the signature leaves room for listener errors.
pub async fn serve_http1(
    mut listener: DeadlineListener,
    router: Router,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => return Ok(()),
            (io, _addr) = Listener::accept(&mut listener) => {
                let service = TowerToHyperService::new(router.clone());
                tokio::spawn(async move {
                    let conn = http1::Builder::new()
                        .serve_connection(TokioIo::new(io), service)
                        .with_upgrades();
                    if let Err(e) = conn.await {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::DeadlineStream;

    /// A slow but steadily reading peer is never cut off (each bit of progress
    /// resets the timer); a peer that stops reading is, after the deadline.
    #[tokio::test]
    async fn progress_resets_the_write_deadline_and_a_stall_trips_it() {
        let (near, mut far) = tokio::io::duplex(1024);
        let mut stream = DeadlineStream::new(near, Duration::from_millis(400));
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let started = Instant::now();
            // Slow reader: 256 bytes every 100 ms for 1.5 s (> 3x the deadline).
            while started.elapsed() < Duration::from_millis(1500) {
                if far.read(&mut buf).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            far // then stop reading, keeping the pipe open
        });
        let chunk = [7u8; 512];
        let started = Instant::now();
        let mut failed_at = None;
        while started.elapsed() < Duration::from_secs(5) {
            if stream.write_all(&chunk).await.is_err() {
                failed_at = Some(started.elapsed());
                break;
            }
        }
        let _far = reader.await;
        let failed_at = failed_at.unwrap_or(Duration::MAX);
        assert!(
            failed_at >= Duration::from_millis(1500),
            "cut off while the peer was still reading: {failed_at:?}"
        );
        assert!(
            failed_at < Duration::from_millis(3000),
            "a stalled peer was not cut off: {failed_at:?}"
        );
    }
}
