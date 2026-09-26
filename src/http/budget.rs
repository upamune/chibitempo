//! Server-wide budget for request bodies (`--max-inflight-body-bytes`).
//!
//! A request body is buffered whole before it is parsed (up to
//! `--max-body-bytes`, 4 MiB by default), and the request keeps it, its
//! parsed copy, the write job and the response until the handler returns:
//! measured, a large `start_run` costs about four times its body in RSS.
//! Without a bound, 32 clients sending 4 MiB bodies at once took the server
//! past a 256 MiB memory limit (the systemd unit's `MemoryMax`) and got it
//! OOM-killed, and every worker's leases with it.
//!
//! So a request whose body may be large (a `Content-Length` of at least
//! [`MIN_BUDGETED_BODY`], or a body of unknown length, which is reserved at
//! `--max-body-bytes`) first reserves that many bytes from one semaphore
//! (in KiB permits) and keeps the reservation until its handler returns.
//! One that finds no room within [`MAX_WAIT`] is answered `503 unavailable`
//! with `Retry-After: 1` and the connection is closed. Its body is read and
//! discarded first (up to `--max-body-bytes`, for at most [`DRAIN_TIME`]),
//! never buffered: a client that writes its whole body before it reads the
//! response (as simple HTTP clients do) would otherwise see the connection
//! reset instead of the `503`, since closing a socket with unread data
//! resets it. Small requests (heartbeats, polls, most step results) never
//! wait, so lease traffic is never held up by large payloads. A body larger
//! than the whole budget (possible only when `--max-body-bytes` exceeds it)
//! reserves the whole budget, so it proceeds alone.
//!
//! The middleware runs after authentication: unauthenticated requests are
//! answered `401` without reserving anything.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use hyper::body::Body as _;
use tokio::sync::Semaphore;

use super::error::ApiError;
use crate::model::ErrorCode;

/// Bodies shorter than this are never counted (nor held up).
pub const MIN_BUDGETED_BODY: u64 = 64 * 1024;

/// How long a request waits for room before it is answered `503`.
pub const MAX_WAIT: Duration = Duration::from_secs(10);

/// `Retry-After` of the `503` (seconds).
const RETRY_AFTER_SECS: u64 = 1;

/// How long the body of a request answered `503` is read (and discarded)
/// at most before the answer, so that the client gets to read it.
pub const DRAIN_TIME: Duration = Duration::from_secs(5);

/// The budget shared by all requests (cheap to clone).
#[derive(Debug, Clone)]
pub struct BodyBudget {
    /// KiB permits.
    permits: Arc<Semaphore>,
    total_kib: u32,
    max_body_bytes: u64,
    wait: Duration,
    /// [`DRAIN_TIME`].
    drain_time: Duration,
}

impl BodyBudget {
    /// A budget of `budget_bytes` for bodies of at most `max_body_bytes`.
    pub fn new(budget_bytes: usize, max_body_bytes: usize) -> Self {
        Self::with_wait(budget_bytes, max_body_bytes, MAX_WAIT)
    }

    /// Like [`BodyBudget::new`], waiting at most `wait` for room.
    pub fn with_wait(budget_bytes: usize, max_body_bytes: usize, wait: Duration) -> Self {
        let total_kib = kib(budget_bytes as u64).clamp(1, u64::from(u32::MAX)) as u32;
        BodyBudget {
            permits: Arc::new(Semaphore::new(total_kib as usize)),
            total_kib,
            max_body_bytes: max_body_bytes as u64,
            wait,
            drain_time: DRAIN_TIME,
        }
    }

    /// Reads the body of a request answered `503` for at most `drain_time`.
    #[cfg(test)]
    fn draining_for(mut self, drain_time: Duration) -> Self {
        self.drain_time = drain_time;
        self
    }

    /// KiB to reserve for a body of `length` bytes (`None`: unknown); `None`
    /// for a body that is not counted.
    fn reservation(&self, length: Option<u64>) -> Option<u32> {
        // Unknown: as much as the extractors accept.
        let bytes = length.unwrap_or(u64::MAX).min(self.max_body_bytes);
        (bytes >= MIN_BUDGETED_BODY).then(|| kib(bytes).min(u64::from(self.total_kib)) as u32)
    }

    /// Bytes not reserved right now.
    pub fn available_bytes(&self) -> u64 {
        self.permits.available_permits() as u64 * 1024
    }
}

/// Whole KiB needed for `bytes`.
fn kib(bytes: u64) -> u64 {
    bytes.div_ceil(1024)
}

/// The length of a request's body from its framing headers (RFC 9112
/// §6.3), `None` when it is unknown (`Transfer-Encoding: chunked`). A
/// request with neither `Transfer-Encoding` nor `Content-Length` has no
/// body. (The body's own size hint is of no use here: the body timeout
/// layers in front of the router do not pass it on.) hyper has already
/// refused requests with an invalid `Content-Length`.
fn body_length(headers: &HeaderMap) -> Option<u64> {
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return None;
    }
    match headers.get(header::CONTENT_LENGTH) {
        Some(value) => value.to_str().ok().and_then(|v| v.trim().parse().ok()),
        None => Some(0),
    }
}

/// The middleware (see the module documentation).
pub async fn limit_bodies(State(budget): State<BodyBudget>, req: Request, next: Next) -> Response {
    let Some(kib) = budget.reservation(body_length(req.headers())) else {
        return next.run(req).await;
    };
    let acquire = Arc::clone(&budget.permits).acquire_many_owned(kib);
    let permit = match tokio::time::timeout(budget.wait, acquire).await {
        Ok(Ok(permit)) => permit,
        // `Err` inside: the semaphore is never closed.
        Ok(Err(_)) | Err(_) => {
            tracing::debug!(
                kib,
                "no room in the request body budget; answered 503 unavailable"
            );
            discard(req.into_body(), budget.max_body_bytes, budget.drain_time).await;
            return busy();
        }
    };
    let response = next.run(req).await;
    drop(permit);
    response
}

/// Reads and discards `body` (one frame at a time, nothing is kept) until
/// it ends, more than `limit` bytes were read, or `time` has passed.
async fn discard(mut body: Body, limit: u64, time: Duration) {
    let drain = async {
        let mut read = 0_u64;
        while let Some(Ok(frame)) =
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            read += frame.data_ref().map_or(0, |data| data.len() as u64);
            if read > limit {
                return;
            }
        }
    };
    let _ = tokio::time::timeout(time, drain).await;
}

/// `503 unavailable` with `Retry-After`. The connection is closed: the
/// body may not have been read to its end (the rest must not be taken for
/// the next request).
fn busy() -> Response {
    let mut response = ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Unavailable,
        "the server is busy receiving other large request bodies \
         (--max-inflight-body-bytes); the request was not processed, retry it shortly",
    )
    .retry_after(RETRY_AFTER_SECS)
    .into_response();
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::Instant;

    use axum::Router;
    use axum::body::{Body, Bytes};
    use axum::middleware;
    use axum::routing::post;
    use http_body_util::BodyExt as _;
    use hyper::body::Frame;
    use tower::ServiceExt as _;

    use super::*;

    const KIB: usize = 1024;

    /// Handlers of `/hold` read the body, count themselves in `entered`,
    /// then wait for a permit of `gate` (none at first); `/` reads the body
    /// and answers at once.
    struct Harness {
        app: Router,
        budget: BodyBudget,
        gate: Arc<Semaphore>,
        entered: Arc<AtomicUsize>,
    }

    fn harness(budget: BodyBudget) -> Harness {
        let gate = Arc::new(Semaphore::new(0));
        let entered = Arc::new(AtomicUsize::new(0));
        let (g, e) = (Arc::clone(&gate), Arc::clone(&entered));
        let app = Router::new()
            .route(
                "/hold",
                post(move |body: Bytes| {
                    let (gate, entered) = (Arc::clone(&g), Arc::clone(&e));
                    async move {
                        entered.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.expect("open").forget();
                        body.len().to_string()
                    }
                }),
            )
            .route(
                "/",
                post(|body: Bytes| async move { body.len().to_string() }),
            )
            .route_layer(middleware::from_fn_with_state(budget.clone(), limit_bodies));
        Harness {
            app,
            budget,
            gate,
            entered,
        }
    }

    impl Harness {
        fn send(&self, req: Request) -> tokio::task::JoinHandle<Response> {
            let app = self.app.clone();
            tokio::spawn(async move { app.oneshot(req).await.expect("infallible") })
        }

        async fn entered(&self, n: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.entered.load(Ordering::SeqCst) != n {
                assert!(Instant::now() < deadline, "{:?} entered", self.entered);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    /// With `Content-Length`, like every real client's body of known size.
    fn request(path: &str, len: usize) -> Request {
        Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_LENGTH, len)
            .body(Body::from(vec![b'x'; len]))
            .expect("request")
    }

    /// A body without a known length (`Transfer-Encoding: chunked`).
    struct Unsized(Option<Bytes>);

    impl hyper::body::Body for Unsized {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            Poll::Ready(self.0.take().map(|data| Ok(Frame::data(data))))
        }
    }

    fn chunked(path: &str, len: usize) -> Request {
        Request::builder()
            .method("POST")
            .uri(path)
            .header(header::TRANSFER_ENCODING, "chunked")
            .body(Body::new(Unsized(Some(Bytes::from(vec![b'x'; len])))))
            .expect("request")
    }

    async fn text(response: Response) -> String {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("utf-8")
    }

    #[test]
    fn reservations() {
        let b = BodyBudget::new(32 * 1024 * KIB, 4 * 1024 * KIB);
        assert_eq!(b.reservation(Some(0)), None);
        assert_eq!(b.reservation(Some(64 * 1024 - 1)), None);
        assert_eq!(b.reservation(Some(64 * 1024)), Some(64));
        assert_eq!(b.reservation(Some(64 * 1024 + 1)), Some(65));
        // Beyond the body limit: no more than the limit is ever read.
        assert_eq!(b.reservation(Some(1 << 40)), Some(4096));
        // Unknown length: the body limit.
        assert_eq!(b.reservation(None), Some(4096));
        // A body larger than the whole budget takes all of it.
        let b = BodyBudget::new(256 * KIB, 4 * 1024 * KIB);
        assert_eq!(b.reservation(Some(1024 * 1024)), Some(256));
        assert_eq!(b.available_bytes(), 256 * 1024);
    }

    #[test]
    fn body_lengths_come_from_the_framing_headers() {
        let headers = |pairs: &[(header::HeaderName, &str)]| {
            let mut h = HeaderMap::new();
            for (name, value) in pairs {
                h.append(name, HeaderValue::from_str(value).expect("value"));
            }
            h
        };
        assert_eq!(body_length(&headers(&[])), Some(0));
        assert_eq!(
            body_length(&headers(&[(header::CONTENT_LENGTH, "70000")])),
            Some(70_000)
        );
        assert_eq!(
            body_length(&headers(&[(header::TRANSFER_ENCODING, "chunked")])),
            None
        );
        // Transfer-Encoding wins over Content-Length (RFC 9112 §6.3).
        assert_eq!(
            body_length(&headers(&[
                (header::TRANSFER_ENCODING, "chunked"),
                (header::CONTENT_LENGTH, "10"),
            ])),
            None
        );
    }

    #[tokio::test]
    async fn large_bodies_wait_for_room_and_small_ones_never_do() {
        // Room for two 100 KiB bodies.
        let h = harness(BodyBudget::new(250 * KIB, 4 * 1024 * KIB));
        let first = h.send(request("/hold", 100 * KIB));
        let second = h.send(request("/hold", 100 * KIB));
        h.entered(2).await;
        assert_eq!(h.budget.available_bytes(), 50 * 1024);

        // A third waits: its handler does not run yet.
        let third = h.send(request("/hold", 100 * KIB));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(h.entered.load(Ordering::SeqCst), 2);

        // Small bodies pass meanwhile.
        let started = Instant::now();
        let small = h.send(request("/", 60 * KIB)).await.expect("join");
        assert_eq!(small.status(), StatusCode::OK);
        assert_eq!(text(small).await, (60 * KIB).to_string());
        assert!(started.elapsed() < Duration::from_secs(1));

        // A reservation is kept until its handler returns, then passed on.
        h.gate.add_permits(1);
        h.entered(3).await;
        h.gate.add_permits(2);
        for task in [first, second, third] {
            let response = task.await.expect("join");
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(text(response).await, (100 * KIB).to_string());
        }
        assert_eq!(h.budget.available_bytes(), 250 * 1024);
    }

    #[tokio::test]
    async fn a_request_that_finds_no_room_in_time_is_answered_503() {
        let budget = BodyBudget::with_wait(128 * KIB, 4 * 1024 * KIB, Duration::from_millis(200));
        let h = harness(budget);
        let first = h.send(request("/hold", 100 * KIB));
        h.entered(1).await;

        let started = Instant::now();
        let response = h.send(request("/hold", 100 * KIB)).await.expect("join");
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        assert_eq!(response.headers()[header::CONNECTION], "close");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let problem: serde_json::Value =
            serde_json::from_str(&text(response).await).expect("problem");
        assert_eq!(problem["code"], "unavailable");
        assert_eq!(problem["status"], 503);
        assert_eq!(h.entered.load(Ordering::SeqCst), 1, "its handler never ran");

        // An unknown length reserves the body limit (here more than the
        // whole budget, so it waits for all of it).
        let response = h.send(chunked("/", 10)).await.expect("join");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        h.gate.add_permits(1);
        assert_eq!(first.await.expect("join").status(), StatusCode::OK);
        let response = h.send(chunked("/", 10)).await.expect("join");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(text(response).await, "10");
        assert_eq!(h.budget.available_bytes(), 128 * 1024);
    }

    /// A body of `left` bytes in 16 KiB frames that counts the bytes read;
    /// with `stall`, it never ends after them.
    struct Counted {
        left: usize,
        read: Arc<AtomicUsize>,
        stall: bool,
    }

    impl hyper::body::Body for Counted {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            if self.left == 0 {
                return if self.stall {
                    Poll::Pending
                } else {
                    Poll::Ready(None)
                };
            }
            let n = self.left.min(16 * KIB);
            self.left -= n;
            self.read.fetch_add(n, Ordering::SeqCst);
            Poll::Ready(Some(Ok(Frame::data(Bytes::from(vec![b'x'; n])))))
        }
    }

    fn counted(len: usize, stall: bool) -> (Request, Arc<AtomicUsize>) {
        let read = Arc::new(AtomicUsize::new(0));
        let body = Counted {
            left: len,
            read: Arc::clone(&read),
            stall,
        };
        let req = Request::builder()
            .method("POST")
            .uri("/hold")
            .header(header::CONTENT_LENGTH, len)
            .body(Body::new(body))
            .expect("request");
        (req, read)
    }

    /// Closing a connection with unread data resets it: a client that
    /// writes its whole body before it reads the answer (measured: 60 of 74
    /// such requests) saw a reset instead of the `503`. So the body is read
    /// and discarded first, up to `--max-body-bytes` and for a bounded time.
    #[tokio::test]
    async fn the_body_of_a_request_answered_503_is_read_first() {
        let budget = BodyBudget::with_wait(128 * KIB, 1024 * KIB, Duration::from_millis(100))
            .draining_for(Duration::from_millis(300));
        let h = harness(budget);
        let first = h.send(request("/hold", 100 * KIB));
        h.entered(1).await;

        // Read to its end.
        let (req, read) = counted(1000 * KIB, false);
        let response = h.send(req).await.expect("join");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::CONNECTION], "close");
        assert_eq!(read.load(Ordering::SeqCst), 1000 * KIB);
        // Not beyond --max-body-bytes (and a frame).
        let (req, read) = counted(3000 * KIB, false);
        let response = h.send(req).await.expect("join");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(read.load(Ordering::SeqCst), 1024 * KIB + 16 * KIB);
        // A body that stops arriving is read for a bounded time only.
        let started = Instant::now();
        let (req, read) = counted(100 * KIB, true);
        let response = h.send(req).await.expect("join");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(read.load(Ordering::SeqCst), 100 * KIB);
        assert!(started.elapsed() >= Duration::from_millis(400));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(h.entered.load(Ordering::SeqCst), 1, "no handler ran");

        h.gate.add_permits(1);
        assert_eq!(first.await.expect("join").status(), StatusCode::OK);
        assert_eq!(h.budget.available_bytes(), 128 * 1024);
    }

    #[tokio::test]
    async fn an_abandoned_request_gives_its_reservation_back() {
        let h = harness(BodyBudget::new(128 * KIB, 4 * 1024 * KIB));
        let task = h.send(request("/hold", 100 * KIB));
        h.entered(1).await;
        assert_eq!(h.budget.available_bytes(), 28 * 1024);
        // The client went away: hyper drops the request's future.
        task.abort();
        let _ = task.await;
        assert_eq!(h.budget.available_bytes(), 128 * 1024);
    }
}
