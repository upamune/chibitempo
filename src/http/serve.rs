//! Accepting HTTP/1.1 connections with limits that `axum::serve` lacks.
//!
//! `axum::serve` sets no timer on hyper, which silently disables hyper's
//! header read timeout, and has no connection limit: a client that opens
//! connections and never finishes a request head holds a socket, a task and
//! buffers forever, before authentication runs. Enough of them exhaust the
//! file descriptor limit and lock every worker out. Here
//!
//! * a connection must deliver each request head within
//!   [`ServeOptions::header_read_timeout`], counted from the moment the
//!   connection is ready for it. That covers the first request and the idle
//!   time between keep-alive requests (not the time a handler takes, so
//!   long-polls are unaffected);
//! * a connection whose peer stops reading (a response cannot be written for
//!   [`ServeOptions::write_timeout`]) is closed: otherwise a client that sends
//!   requests (even unauthenticated ones, answered with `401`) and never
//!   reads the responses would hold its slot forever;
//! * a connection buffers at most [`MAX_BUF_SIZE`] of a request head, so an
//!   unauthenticated client cannot pin hyper's default (about 400 KiB) per
//!   connection;
//! * at most [`ServeOptions::max_connections`] connections are served at once.
//!   A connection accepted beyond that waits for a slot (further ones wait in
//!   the listen backlog). While one waits, every response is sent with
//!   `Connection: close`, so slots are handed over as requests finish:
//!   otherwise keep-alive connections would keep them until they idle out
//!   while the clients' new connections queue. (Closing idle keep-alive
//!   connections instead would race with clients reusing them, failing
//!   requests that are not safe to retry.) A long-poll would only finish at
//!   its timeout, so one of them is asked to answer at once ([`YieldSignal`])
//!   for each connection that has to wait: a heartbeat must not queue behind
//!   long-polls holding every slot.
//! * shutdown stops accepting, lets in-flight requests finish (closing idle
//!   keep-alive connections) and gives up after a drain timeout.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderValue, Request, Response, header};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Sleep;

/// Connection limits.
#[derive(Debug, Clone, Copy)]
pub struct ServeOptions {
    pub max_connections: usize,
    pub header_read_timeout: Duration,
    /// How long a response may make no progress because the peer does not
    /// read it before the connection is closed.
    pub write_timeout: Duration,
    /// How long shutdown waits for in-flight requests.
    pub drain_timeout: Duration,
}

/// Largest request head (request line and headers) a connection buffers;
/// larger ones are answered with `431`. Also the read chunk size for bodies.
pub const MAX_BUF_SIZE: usize = 32 * 1024;

/// Pause after a failed `accept` (e.g. `EMFILE`), so that the loop does not
/// spin while the process is out of file descriptors.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// Connections waiting for a slot, shared by the accept loop, the responses
/// ([`CloseWhenBusy`]) and the long-polls ([`YieldSignal`]).
#[derive(Debug, Default)]
struct Pressure {
    /// Accepted connections waiting for a slot.
    waiting: AtomicUsize,
    /// Requests for a long-poll to answer at once (one per waiting
    /// connection, withdrawn once it got its slot).
    tickets: AtomicUsize,
    notify: Notify,
}

impl Pressure {
    fn take_ticket(&self) -> bool {
        self.tickets
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
    }
}

/// Request extension (set by [`serve`]) that tells a long-poll handler to
/// answer now because a new connection waits for its slot.
#[derive(Debug, Clone)]
pub struct YieldSignal(Arc<Pressure>);

impl YieldSignal {
    /// Completes when this request should answer at once. Each waiting
    /// connection asks one request, so only one of the long-polls in
    /// progress yields for it.
    pub async fn requested(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.take_ticket() {
                return;
            }
            notified.await;
        }
    }
}

/// Completes when `signal` (a [`YieldSignal`] request extension, absent
/// outside [`serve`]) asks the request to answer at once; never without one.
pub async fn yield_requested(signal: Option<YieldSignal>) {
    match signal {
        Some(signal) => signal.requested().await,
        None => std::future::pending().await,
    }
}

/// Serves `app` on `listener` until `shutdown` completes, then drains.
/// Returns `false` if in-flight requests did not finish within the drain
/// timeout (their connections are then closed).
pub async fn serve(
    listener: TcpListener,
    app: Router,
    options: ServeOptions,
    shutdown: impl Future<Output = ()>,
) -> bool {
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(options.header_read_timeout)
        .max_buf_size(MAX_BUF_SIZE)
        .keep_alive(true);
    let slots = Arc::new(Semaphore::new(options.max_connections.max(1)));
    let pressure = Arc::new(Pressure::default());
    let (stop, stopping) = watch::channel(false);
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!(error = %e, "accepting a connection failed");
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let slot = match Arc::clone(&slots).try_acquire_owned() {
            Ok(slot) => slot,
            Err(_) => {
                pressure.waiting.fetch_add(1, Ordering::AcqRel);
                pressure.tickets.fetch_add(1, Ordering::AcqRel);
                pressure.notify.notify_waiters();
                let slot = tokio::select! {
                    slot = Arc::clone(&slots).acquire_owned() => {
                        Some(slot.expect("the semaphore is never closed"))
                    }
                    () = &mut shutdown => None,
                };
                // Unless a long-poll took it already.
                pressure.take_ticket();
                pressure.waiting.fetch_sub(1, Ordering::AcqRel);
                match slot {
                    Some(slot) => slot,
                    None => break,
                }
            }
        };
        if let Err(e) = stream.set_nodelay(true) {
            tracing::debug!(%peer, error = %e, "setting TCP_NODELAY failed");
        }
        let service = TowerToHyperService::new(CloseWhenBusy {
            inner: app.clone(),
            pressure: Arc::clone(&pressure),
        });
        let io = WriteTimeout::new(stream, options.write_timeout);
        let connection = builder.serve_connection(TokioIo::new(io), service);
        let mut stopping = stopping.clone();
        connections.spawn(async move {
            tokio::pin!(connection);
            let finished = tokio::select! {
                result = connection.as_mut() => Some(result),
                _ = stopping.wait_for(|stop| *stop) => None,
            };
            let result = match finished {
                Some(result) => result,
                None => {
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(e) = result {
                // Timeouts, resets and malformed requests: routine.
                tracing::debug!(%peer, error = %e, "connection closed with an error");
            }
            drop(slot);
        });
        // Forget finished connections.
        while connections.try_join_next().is_some() {}
    }
    drop(listener);
    stop.send_replace(true);
    tokio::time::timeout(options.drain_timeout, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_ok()
}

/// Fails writes that make no progress for `timeout` (the peer stopped
/// reading), so that hyper closes the connection and frees its slot.
/// Waiting for a request or for a handler is not affected: only a write
/// or flush that returned `Pending` arms the timer, and any progress
/// disarms it.
struct WriteTimeout<T> {
    io: T,
    timeout: Duration,
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<T> WriteTimeout<T> {
    fn new(io: T, timeout: Duration) -> Self {
        WriteTimeout {
            io,
            timeout,
            stalled: None,
        }
    }

    fn watch<R>(&mut self, cx: &mut Context<'_>, poll: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        if poll.is_ready() {
            self.stalled = None;
            return poll;
        }
        let timeout = self.timeout;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        match stalled.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client stopped reading the response",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteTimeout<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteTimeout<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.io).poll_write(cx, buf);
        self.watch(cx, poll)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.watch(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        // Keeps hyper queueing body chunks instead of copying them.
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.io).poll_flush(cx);
        self.watch(cx, poll)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.io).poll_shutdown(cx);
        self.watch(cx, poll)
    }
}

/// Sends responses with `Connection: close` while connections wait for a
/// slot, so that this connection's slot goes to one of them, and hands the
/// long-polls their [`YieldSignal`].
#[derive(Clone)]
struct CloseWhenBusy<S> {
    inner: S,
    pressure: Arc<Pressure>,
}

impl<S, B, RB> tower::Service<Request<RB>> for CloseWhenBusy<S>
where
    S: tower::Service<Request<RB>, Response = Response<B>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<RB>) -> Self::Future {
        request
            .extensions_mut()
            .insert(YieldSignal(Arc::clone(&self.pressure)));
        let response = self.inner.call(request);
        let pressure = Arc::clone(&self.pressure);
        Box::pin(async move {
            let mut response = response.await?;
            // Checked when the response is ready: a long-poll that started
            // before the pressure hands its slot over too.
            if pressure.waiting.load(Ordering::Acquire) > 0 {
                response
                    .headers_mut()
                    .insert(header::CONNECTION, HeaderValue::from_static("close"));
            }
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    async fn start(
        options: ServeOptions,
    ) -> (std::net::SocketAddr, tokio::sync::oneshot::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    "ok"
                }),
            )
            .route(
                "/big",
                axum::routing::get(|| async { "x".repeat(1024 * 1024) }),
            )
            .route(
                "/long",
                axum::routing::get(|signal: Option<axum::Extension<YieldSignal>>| async move {
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(30)) => "timeout",
                        () = yield_requested(signal.map(|axum::Extension(s)| s)) => "yielded",
                    }
                }),
            );
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve(listener, app, options, async {
            let _ = stopped.await;
        }));
        (addr, stop)
    }

    async fn get(addr: std::net::SocketAddr) -> String {
        let mut s = TcpStream::connect(addr).await.expect("connect");
        s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut out = String::new();
        s.read_to_string(&mut out).await.expect("read");
        out
    }

    /// Sends `GET <path>` on a keep-alive connection and reads the response
    /// (whose body is `ok`), leaving the connection open.
    async fn keep_alive_get(s: &mut TcpStream, path: &str) -> String {
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .expect("write");
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        while !out.ends_with(b"\r\n\r\nok") {
            let n = s.read(&mut buf).await.expect("read");
            assert!(n > 0, "closed early: {}", String::from_utf8_lossy(&out));
            out.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(out).expect("utf-8")
    }

    #[tokio::test]
    async fn slow_and_idle_connections_are_closed_and_limited() {
        let (addr, _stop) = start(ServeOptions {
            max_connections: 2,
            header_read_timeout: Duration::from_millis(500),
            write_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(1),
        })
        .await;
        // Two clients that never finish their request heads take both slots.
        let mut slow = Vec::new();
        for _ in 0..2 {
            let mut s = TcpStream::connect(addr).await.expect("connect");
            s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n")
                .await
                .expect("write");
            slow.push(s);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        // A well-behaved client is served once the slow ones timed out.
        let started = Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(5), get(addr))
            .await
            .expect("served eventually");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        // The slow connections were closed by the server.
        for mut s in slow {
            let mut buf = Vec::new();
            let read = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf))
                .await
                .expect("closed by the server");
            assert!(read.is_err() || buf.is_empty() || buf.starts_with(b"HTTP/1.1 408"));
        }
    }

    #[tokio::test]
    async fn busy_connections_hand_their_slots_over_to_waiting_ones() {
        let (addr, _stop) = start(ServeOptions {
            max_connections: 1,
            header_read_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(1),
        })
        .await;
        // Without pressure, connections are kept alive.
        let mut first = TcpStream::connect(addr).await.expect("connect");
        let response = keep_alive_get(&mut first, "/").await;
        assert!(!response.contains("connection: close"), "{response}");

        // A second client waits for the only slot while a request is in
        // flight on the first connection...
        let slow = tokio::spawn(async move {
            let response = keep_alive_get(&mut first, "/slow").await;
            (response, first)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        let waiting = tokio::spawn(get(addr));
        // ... so that response closes the connection, and the second client
        // is served right after it (not after the 30 s idle timeout).
        let (response, mut first) = slow.await.expect("slow request");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("connection: close"), "{response}");
        let mut rest = Vec::new();
        first.read_to_end(&mut rest).await.expect("closed");
        assert!(rest.is_empty());
        let response = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("served")
            .expect("join");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    fn options(max_connections: usize) -> ServeOptions {
        ServeOptions {
            max_connections,
            header_read_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_millis(300),
            drain_timeout: Duration::from_secs(1),
        }
    }

    /// Reads one response (whose body is `yielded` or `timeout`).
    async fn read_long_poll(s: &mut TcpStream) -> String {
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        while !(out.ends_with(b"yielded") || out.ends_with(b"timeout")) {
            let n = s.read(&mut buf).await.expect("read");
            assert!(n > 0, "closed early: {}", String::from_utf8_lossy(&out));
            out.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(out).expect("utf-8")
    }

    #[tokio::test]
    async fn clients_that_stop_reading_lose_their_slot() {
        let (addr, _stop) = start(options(1)).await;
        // Pipelines requests for large responses and never reads them (the
        // requests need no authentication to be answered).
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket.set_recv_buffer_size(4096).expect("rcvbuf");
        let mut stuck = socket.connect(addr).await.expect("connect");
        for _ in 0..32 {
            stuck
                .write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .expect("write");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(5), get(addr))
            .await
            .expect("the stuck connection gave its slot up");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(stuck);
    }

    #[tokio::test]
    async fn long_polls_give_their_slot_to_waiting_connections() {
        let (addr, _stop) = start(options(2)).await;
        let mut polls = Vec::new();
        for _ in 0..2 {
            let mut s = TcpStream::connect(addr).await.expect("connect");
            s.write_all(b"GET /long HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .expect("write");
            polls.push(s);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        // A short request waits for a slot: one long-poll (not both)
        // answers at once and closes its connection.
        let started = Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(5), get(addr))
            .await
            .expect("served before the long-polls time out");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let mut second = polls.pop().expect("poll");
        let mut first = polls.pop().expect("poll");
        let (yielded, mut other) = tokio::select! {
            r = read_long_poll(&mut first) => (r, second),
            r = read_long_poll(&mut second) => (r, first),
        };
        assert!(yielded.ends_with("yielded"), "{yielded}");
        assert!(yielded.contains("connection: close"), "{yielded}");
        let mut buf = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(300), other.read(&mut buf))
                .await
                .is_err(),
            "the other long-poll keeps waiting"
        );
        // Without pressure, long-polls are left alone.
        other.write_all(b"").await.expect("still open");
    }

    #[tokio::test]
    async fn request_heads_are_bounded() {
        let (addr, _stop) = start(options(4)).await;
        async fn with_header(addr: std::net::SocketAddr, len: usize) -> String {
            let mut s = TcpStream::connect(addr).await.expect("connect");
            let head = format!(
                "GET / HTTP/1.1\r\nHost: x\r\nX-Big: {}\r\nConnection: close\r\n\r\n",
                "a".repeat(len)
            );
            let _ = s.write_all(head.as_bytes()).await;
            let mut out = Vec::new();
            let _ = s.read_to_end(&mut out).await;
            String::from_utf8_lossy(&out).into_owned()
        }
        let ok = with_header(addr, 20 * 1024).await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        // hyper checks the limit while a head is incomplete (a buffer may
        // overshoot it a little); hyper's default is about 400 KiB.
        let refused = with_header(addr, 4 * MAX_BUF_SIZE).await;
        assert!(refused.starts_with("HTTP/1.1 431"), "{refused}");
    }

    #[tokio::test]
    async fn shutdown_drains_requests_in_flight() {
        let (addr, stop) = start(ServeOptions {
            max_connections: 4,
            header_read_timeout: Duration::from_secs(5),
            write_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(5),
        })
        .await;
        let mut idle = TcpStream::connect(addr).await.expect("connect");
        let mut busy = TcpStream::connect(addr).await.expect("connect");
        busy.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .expect("write");
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(()).expect("stop");
        // The request in flight completes, then its connection is closed;
        // so is the idle one.
        let mut response = String::new();
        busy.read_to_string(&mut response).await.expect("read");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("ok"), "{response}");
        let mut rest = Vec::new();
        let _ = idle.read_to_end(&mut rest).await;
        assert!(rest.is_empty());
    }

    #[tokio::test]
    async fn shutdown_stops_accepting() {
        let (addr, stop) = start(ServeOptions {
            max_connections: 8,
            header_read_timeout: Duration::from_secs(5),
            write_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(1),
        })
        .await;
        assert!(get(addr).await.starts_with("HTTP/1.1 200"));
        stop.send(()).expect("stop");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(TcpStream::connect(addr).await.is_err());
    }
}
