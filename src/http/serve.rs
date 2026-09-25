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
//! * at most [`ServeOptions::max_connections`] connections are served at once;
//!   further ones wait in the listen backlog until a slot frees up;
//! * shutdown stops accepting, lets in-flight requests finish (closing idle
//!   keep-alive connections) and gives up after a drain timeout.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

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
/// timeout (their connections are left to be dropped with the runtime).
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
    let graceful = GracefulShutdown::new();
    let slots = Arc::new(Semaphore::new(options.max_connections.max(1)));
    tokio::pin!(shutdown);
    loop {
        let slot = tokio::select! {
            slot = Arc::clone(&slots).acquire_owned() => slot.expect("the semaphore is never closed"),
            () = &mut shutdown => break,
        };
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
        if let Err(e) = stream.set_nodelay(true) {
            tracing::debug!(%peer, error = %e, "setting TCP_NODELAY failed");
        }
        let connection =
            builder.serve_connection(TokioIo::new(stream), TowerToHyperService::new(app.clone()));
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                // Timeouts, resets and malformed requests: routine.
                tracing::debug!(%peer, error = %e, "connection closed with an error");
            }
            drop(slot);
        });
    }
    drop(listener);
    tokio::time::timeout(options.drain_timeout, graceful.shutdown())
        .await
        .is_ok()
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
        let app = Router::new().route("/", axum::routing::get(|| async { "ok" }));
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
