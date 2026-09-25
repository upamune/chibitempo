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
//! * at most [`ServeOptions::max_connections`] connections are served at once.
//!   A connection accepted beyond that waits for a slot (further ones wait in
//!   the listen backlog). While one waits, every response is sent with
//!   `Connection: close`, so slots are handed over as requests finish:
//!   otherwise keep-alive connections would keep them until they idle out
//!   while the clients' new connections queue. (Closing idle keep-alive
//!   connections instead would race with clients reusing them, failing
//!   requests that are not safe to retry.)
//! * shutdown stops accepting, lets in-flight requests finish (closing idle
//!   keep-alive connections) and gives up after a drain timeout.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderValue, Response, header};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

/// Connection limits.
#[derive(Debug, Clone, Copy)]
pub struct ServeOptions {
    pub max_connections: usize,
    pub header_read_timeout: Duration,
    /// How long shutdown waits for in-flight requests.
    pub drain_timeout: Duration,
}

/// Pause after a failed `accept` (e.g. `EMFILE`), so that the loop does not
/// spin while the process is out of file descriptors.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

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
        .keep_alive(true);
    let slots = Arc::new(Semaphore::new(options.max_connections.max(1)));
    // Accepted connections waiting for a slot.
    let waiting = Arc::new(AtomicUsize::new(0));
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
                waiting.fetch_add(1, Ordering::AcqRel);
                let slot = tokio::select! {
                    slot = Arc::clone(&slots).acquire_owned() => {
                        Some(slot.expect("the semaphore is never closed"))
                    }
                    () = &mut shutdown => None,
                };
                waiting.fetch_sub(1, Ordering::AcqRel);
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
            waiting: Arc::clone(&waiting),
        });
        let connection = builder.serve_connection(TokioIo::new(stream), service);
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

/// Sends responses with `Connection: close` while connections wait for a
/// slot, so that this connection's slot goes to one of them.
#[derive(Clone)]
struct CloseWhenBusy<S> {
    inner: S,
    waiting: Arc<AtomicUsize>,
}

impl<S, R, B> tower::Service<R> for CloseWhenBusy<S>
where
    S: tower::Service<R, Response = Response<B>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: R) -> Self::Future {
        let response = self.inner.call(request);
        let waiting = Arc::clone(&self.waiting);
        Box::pin(async move {
            let mut response = response.await?;
            // Checked when the response is ready: a long-poll that started
            // before the pressure hands its slot over too.
            if waiting.load(Ordering::Acquire) > 0 {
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

    #[tokio::test]
    async fn shutdown_drains_requests_in_flight() {
        let (addr, stop) = start(ServeOptions {
            max_connections: 4,
            header_read_timeout: Duration::from_secs(5),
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
            drain_timeout: Duration::from_secs(1),
        })
        .await;
        assert!(get(addr).await.starts_with("HTTP/1.1 200"));
        stop.send(()).expect("stop");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(TcpStream::connect(addr).await.is_err());
    }
}
