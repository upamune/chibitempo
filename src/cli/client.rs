//! A small blocking HTTP client for the chibitempo API (ureq).
//!
//! * Connect timeout 5 s; a request may take 30 s, a long-poll attempt the
//!   time the server may hold it plus 5 s; `--command-timeout` bounds
//!   everything.
//! * Transient failures are retried with jittered exponential back-off (up to
//!   5 attempts): for [`Retry::Safe`] requests (reads, waits, idempotent
//!   writes) on connection errors, timeouts, 408, 429, 502, 503 and 504; for
//!   [`Retry::Unsafe`] requests (writes that must not happen twice) only when
//!   the request cannot have reached the server (the connection was refused).
//!   A long-poll ([`Client::long_poll`]) asks the server on every attempt for
//!   the time left then, and never backs off past its own deadline.
//!   [`Client::once`] makes a copy that never retries (advisory lookups).
//! * Only 2xx answers are successes. Redirects are not followed (the token
//!   must not follow them) but reported with their target.
//! * Responses larger than [`MAX_RESPONSE_BYTES`] are refused.
//! * The bearer token is sent only to the configured base URL and never
//!   appears in output, errors or `Debug`.
//! * Proxy environment variables are ignored (like the SDK): the client
//!   connects to the server directly.
//! * `localhost` and `*.localhost` resolve to the loopback addresses without
//!   a lookup (RFC 6761), so they work in the static build where there are no
//!   NSS modules to look names up with (the container image).
//! * Copies of a client share its connections but can have their own
//!   deadline ([`Client::with_deadline`]) and cancel flag
//!   ([`Client::with_cancel`]); the MCP server makes one per tool call. The
//!   flag is checked before every attempt and during back-offs and waits: a
//!   request already sent is not interrupted, it ends by its own timeout.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use super::error::{CliError, CliResult, Exit};
use super::input::format_duration;

/// Server URL used when neither `--address` nor `CHIBITEMPO_URL` is set.
pub const DEFAULT_URL: &str = "http://127.0.0.1:7777";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a long-poll attempt may take beyond the time the server may hold
/// it: a stalled server costs a wait at most this much past its deadline.
pub const POLL_GRACE: Duration = Duration::from_secs(5);
const MAX_ATTEMPTS: u32 = 5;
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
/// Responses larger than this are refused. The server's largest legitimate
/// answers are a run's steps, bounded by its step history (32 MiB by
/// default); parsing a response takes many times its size in memory.
pub const MAX_RESPONSE_BYTES: u64 = 64 << 20;
/// Longest long-poll while a cancel flag is attached, so that cancelling
/// takes effect within about this long.
const CANCEL_SLICE: Duration = Duration::from_secs(5);

/// HTTP methods the client sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_uppercase().as_str() {
            "GET" => Method::Get,
            "HEAD" => Method::Head,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            "DELETE" => Method::Delete,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }
}

/// When a failed request may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    /// Repeating the request is harmless (reads, waits, idempotent writes).
    Safe,
    /// Only if the request cannot have reached the server.
    Unsafe,
    /// Never (probes that report failures as they are).
    Never,
}

/// One API request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    /// Path and query string, percent-encoded, starting with `/`.
    pub path: String,
    /// JSON body.
    pub body: Option<String>,
    pub retry: Retry,
    /// How long the server may legitimately hold the request before
    /// answering (long-polls); added to the request timeout (for
    /// [`Client::long_poll`] attempts: [`POLL_GRACE`] instead).
    pub hold: Duration,
}

impl Request {
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        let retry = match method {
            Method::Get | Method::Head | Method::Put => Retry::Safe,
            _ => Retry::Unsafe,
        };
        Request {
            method,
            path: path.into(),
            body: None,
            retry,
            hold: Duration::ZERO,
        }
    }

    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::Get, path)
    }

    pub fn post(path: impl Into<String>, body: Option<String>) -> Self {
        let mut r = Self::new(Method::Post, path);
        r.body = body;
        r
    }

    pub fn put(path: impl Into<String>, body: String) -> Self {
        let mut r = Self::new(Method::Put, path);
        r.body = Some(body);
        r
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self::new(Method::Delete, path)
    }

    pub fn retry(mut self, retry: Retry) -> Self {
        self.retry = retry;
        self
    }

    pub fn hold(mut self, hold: Duration) -> Self {
        self.hold = hold;
        self
    }

    /// Whether the request changes something on the server
    /// (`POST /v1/runs/wait` only waits).
    pub fn is_write(&self) -> bool {
        !matches!(self.method, Method::Get | Method::Head)
            && !self.path.starts_with("/v1/runs/wait")
    }
}

/// A response with its complete body.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub content_type: Option<String>,
    /// The `Location` header (redirects).
    pub location: Option<String>,
    pub body: Vec<u8>,
}

impl Response {
    /// The body as JSON; an empty body is `null`.
    pub fn json(&self) -> CliResult<Value> {
        self.parse().map_err(|e| {
            CliError::transport(
                "invalid_response",
                format!(
                    "the server answered HTTP {} with a body this client cannot read as JSON: {e}",
                    self.status
                ),
            )
        })
    }

    fn parse(&self) -> Result<Value, serde_json::Error> {
        if self.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.body)
    }
}

/// Where and how to connect.
#[derive(Clone)]
pub struct Client {
    base: String,
    token: Option<String>,
    /// Why no token is sent although one is configured; the hint of a 401.
    token_note: Option<String>,
    agent: ureq::Agent,
    deadline: Option<Instant>,
    command_timeout: Option<Duration>,
    cancel: Option<Arc<AtomicBool>>,
    /// Attempts per request: [`MAX_ATTEMPTS`], 1 for [`Client::once`].
    max_attempts: u32,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("deadline", &self.deadline)
            .field("cancel", &self.cancel.is_some())
            .finish()
    }
}

/// Where the requests of one retry loop come from.
enum Source<'a> {
    /// The same request on every attempt.
    Fixed(&'a Request),
    /// A long-poll, rebuilt for the time left before each attempt.
    Poll(&'a Poll<'a>),
}

struct Poll<'a> {
    path: &'a str,
    until: Option<Instant>,
    max_hold: Duration,
    body: &'a dyn Fn(Duration) -> String,
}

impl Client {
    /// A client for the server at `base_url` (`http://host:port`, optionally
    /// with a path prefix; `https://` needs the `tls` feature).
    pub fn new(
        base_url: &str,
        token: Option<String>,
        command_timeout: Option<Duration>,
    ) -> CliResult<Self> {
        let base = normalize_base_url(base_url)?;
        if let Some(t) = &token {
            check_token(t)?;
        }
        let command_timeout = command_timeout.filter(|d| !d.is_zero());
        let deadline = match command_timeout {
            Some(d) => Some(Instant::now().checked_add(d).ok_or_else(|| {
                CliError::usage(format!(
                    "--command-timeout {}: too large",
                    format_duration(d)
                ))
            })?),
            None => None,
        };
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .user_agent(concat!("chibitempo-cli/", env!("CARGO_PKG_VERSION")))
            // Below the server's 15 s idle timeout, so a pooled connection is
            // never one the server is closing.
            .max_idle_age(Duration::from_secs(5))
            .build();
        let agent =
            ureq::Agent::with_parts(config, DefaultConnector::new(), LoopbackResolver::default());
        Ok(Client {
            base,
            token,
            token_note: None,
            agent,
            deadline,
            command_timeout,
            cancel: None,
            max_attempts: MAX_ATTEMPTS,
        })
    }

    /// A copy of this client (same URL, token, HTTP agent) with a fresh
    /// overall deadline `timeout` from now (None: no deadline). The MCP
    /// server uses it per tool call. A zero timeout, or one too large to
    /// represent, means no deadline, as for `--command-timeout`.
    pub fn with_deadline(&self, timeout: Option<Duration>) -> Client {
        let timeout = timeout.filter(|d| !d.is_zero());
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
        Client {
            deadline,
            command_timeout: timeout.filter(|_| deadline.is_some()),
            ..self.clone()
        }
    }

    /// A copy that gives up promptly once `flag` is true: requests, retries
    /// and waits check it and fail with a CliError whose code is
    /// "cancelled". While a flag is attached, long-polls are issued in
    /// slices of at most 5 s so cancellation takes effect within about 5 s.
    pub fn with_cancel(&self, flag: Arc<AtomicBool>) -> Client {
        Client {
            cancel: Some(flag),
            ..self.clone()
        }
    }

    /// A copy that sends every request once: no retries of transient
    /// failures (advisory lookups, which are skipped when they fail).
    pub fn once(&self) -> Client {
        Client {
            max_attempts: 1,
            ..self.clone()
        }
    }

    /// Explains, on a 401, why the configured token was not sent.
    pub fn with_token_note(mut self, note: impl Into<String>) -> Client {
        self.token_note = Some(note.into());
        self
    }

    /// The base URL without a trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// The dashboard's address.
    pub fn dashboard_url(&self) -> String {
        format!("{}/", self.base)
    }

    /// The dashboard page of a run.
    pub fn run_url(&self, run_id: &str) -> String {
        format!("{}/#/runs/{}", self.base, encode(run_id))
    }

    /// A warning when the token would cross the network in clear text: it
    /// is sent over `http://` to a host that is not a loopback address.
    pub fn plain_http_warning(&self) -> Option<String> {
        self.token.as_ref()?;
        let host = host_of(self.base.strip_prefix("http://")?);
        if is_loopback_host(host) {
            return None;
        }
        Some(format!(
            "the auth token is sent unencrypted (http://) to {host}; use https:// (a build \
             with --features tls) or reach the server over loopback, e.g. an SSH tunnel"
        ))
    }

    /// When `--command-timeout` ends, if one is set.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Time left before `--command-timeout`, if one is set.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// The error reported when `--command-timeout` has elapsed.
    pub fn deadline_error(&self) -> CliError {
        let t = self
            .command_timeout
            .map(format_duration)
            .unwrap_or_default();
        CliError::new(
            Exit::Timeout,
            "command_timeout",
            format!("--command-timeout {t} elapsed"),
        )
    }

    /// Fails with the code `cancelled` once the cancel flag is set.
    pub fn check_cancel(&self) -> CliResult<()> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            return Err(CliError::new(
                Exit::Timeout,
                "cancelled",
                "cancelled before the operation finished",
            ));
        }
        Ok(())
    }

    /// Sleeps for `d`, waking early to fail when the cancel flag is set.
    pub fn sleep(&self, d: Duration) -> CliResult<()> {
        let Some(_) = &self.cancel else {
            std::thread::sleep(d);
            return Ok(());
        };
        let end = Instant::now() + d;
        loop {
            self.check_cancel()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    /// How long a long-poll sent now may be held by the server: until
    /// `until` if given, at most `max`, at most 5 s while a cancel flag is
    /// attached, and within `--command-timeout`.
    pub fn poll_hold(&self, until: Option<Instant>, max: Duration) -> Duration {
        let mut hold = max;
        if let Some(u) = until {
            hold = hold.min(u.saturating_duration_since(Instant::now()));
        }
        if self.cancel.is_some() {
            hold = hold.min(CANCEL_SLICE);
        }
        if let Some(left) = self.remaining() {
            hold = hold.min(left);
        }
        hold
    }

    /// Sends a request and returns the response, whatever its status.
    pub fn send(&self, req: &Request) -> CliResult<Response> {
        self.attempts(Source::Fixed(req))
            .map(|r| r.expect("a fixed request has no deadline of its own"))
    }

    /// Sends a long-poll: `POST path` with the body `body(hold)`, where
    /// `hold` is how long the server may hold it ([`Client::poll_hold`]),
    /// recomputed for every attempt. Transient failures are retried, but
    /// never past `until` or `--command-timeout`: the answer is then `None`
    /// (nothing arrived in time).
    pub fn long_poll(
        &self,
        path: &str,
        until: Option<Instant>,
        max_hold: Duration,
        body: &dyn Fn(Duration) -> String,
    ) -> CliResult<Option<Value>> {
        let poll = Poll {
            path,
            until,
            max_hold,
            body,
        };
        let Some(resp) = self.attempts(Source::Poll(&poll))? else {
            return Ok(None);
        };
        self.body(&Request::post(path, None), &resp).map(Some)
    }

    /// The retry loop of [`Client::send`] and [`Client::long_poll`]; `None`
    /// when a long-poll ran out of time.
    fn attempts(&self, source: Source<'_>) -> CliResult<Option<Response>> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.check_cancel()?;
            let polled;
            let (req, limit) = match &source {
                Source::Fixed(req) => (*req, self.deadline),
                Source::Poll(p) => {
                    if attempt > 1 && p.until.is_some_and(|u| Instant::now() >= u) {
                        return Ok(None);
                    }
                    let hold = self.poll_hold(p.until, p.max_hold);
                    polled = Request::post(p.path, Some((p.body)(hold)))
                        .retry(Retry::Safe)
                        .hold(hold);
                    let limit = match (p.until, self.deadline) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    (&polled, limit)
                }
            };
            let poll = matches!(source, Source::Poll(_));
            let timeout = attempt_timeout(req.hold, poll);
            let timeout = match self.remaining() {
                Some(left) if left.is_zero() => return Err(self.deadline_error()),
                Some(left) => timeout.min(left),
                None => timeout,
            };
            let may_retry = attempt < self.max_attempts;
            match self.attempt(req, timeout) {
                Ok(resp) => {
                    if may_retry
                        && req.retry == Retry::Safe
                        && matches!(resp.status, 408 | 429 | 502 | 503 | 504)
                    {
                        if self.back_off(attempt, limit, poll)? {
                            continue;
                        }
                        if poll {
                            return Ok(None);
                        }
                    }
                    return Ok(Some(resp));
                }
                Err(failure) => {
                    let retry = failure.transient
                        && match req.retry {
                            Retry::Safe => true,
                            Retry::Unsafe => !failure.maybe_sent,
                            Retry::Never => false,
                        };
                    if retry && may_retry {
                        if self.back_off(attempt, limit, poll)? {
                            continue;
                        }
                        if poll {
                            return Ok(None);
                        }
                    }
                    return Err(self.describe(req, failure));
                }
            }
        }
    }

    /// Sends a request and returns its JSON body (`null` when empty). Error
    /// statuses become errors (the server's problem passed through).
    pub fn call(&self, req: &Request) -> CliResult<Value> {
        let resp = self.send(req)?;
        self.body(req, &resp)
    }

    pub fn get(&self, path: impl Into<String>) -> CliResult<Value> {
        self.call(&Request::get(path))
    }

    /// The JSON body of a successful (2xx) response to `req`; any other
    /// status is an error. A write whose answer cannot be parsed did happen:
    /// that is reported as `response_unreadable`, not as a failure to retry.
    pub fn body(&self, req: &Request, resp: &Response) -> CliResult<Value> {
        if let Some(e) = self.status_error(req, resp) {
            return Err(e);
        }
        match resp.parse() {
            Ok(v) => Ok(v),
            Err(e) if req.is_write() => Err(unreadable_success(req, resp, &e)),
            Err(_) => resp.json(),
        }
    }

    /// The error for a response that is not a success (2xx), if any.
    pub fn status_error(&self, req: &Request, resp: &Response) -> Option<CliError> {
        match resp.status {
            200..=299 => None,
            300..=399 => Some(self.redirect_error(req, resp)),
            status => {
                let e = CliError::from_response(status, &resp.body);
                Some(match &self.token_note {
                    Some(note) if status == 401 => e.with("hint", note.as_str()),
                    _ => e,
                })
            }
        }
    }

    fn redirect_error(&self, req: &Request, resp: &Response) -> CliError {
        let what = format!("{} {}{}", req.method.as_str(), self.base, req.path);
        let message = match resp.location.as_deref() {
            Some(location) => {
                let target = if location.starts_with('/') {
                    format!("{}{location}", origin(&self.base))
                } else {
                    location.to_owned()
                };
                let base = target
                    .strip_suffix(req.path.as_str())
                    .filter(|b| b.starts_with("http://") || b.starts_with("https://"));
                match base {
                    Some(base) => {
                        format!("the server redirected {what} to {target}; use {base} as --address")
                    }
                    None => format!(
                        "the server redirected {what} to {target}; use that server's base URL \
                         as --address"
                    ),
                }
            }
            None => format!(
                "the server answered {what} with a redirect (HTTP {}) without a Location",
                resp.status
            ),
        };
        let mut e = CliError::transport("redirect", message);
        e.status = Some(resp.status);
        match &resp.location {
            Some(location) => e.with("location", location.as_str()),
            None => e,
        }
    }

    /// Waits before the next attempt: `Ok(true)` to try again, `Ok(false)`
    /// when that would pass `limit`. A long-poll (`poll`) then waits out the
    /// time left instead, so that its caller finds its wait over.
    fn back_off(&self, attempt: u32, limit: Option<Instant>, poll: bool) -> CliResult<bool> {
        let base = FIRST_BACKOFF
            .saturating_mul(1 << (attempt - 1).min(8))
            .min(MAX_BACKOFF);
        let delay = jitter(base);
        if let Some(limit) = limit {
            let left = limit.saturating_duration_since(Instant::now());
            if left <= delay {
                if poll {
                    self.sleep(left)?;
                }
                return Ok(false);
            }
        }
        self.sleep(delay)?;
        Ok(true)
    }

    fn attempt(&self, req: &Request, timeout: Duration) -> Result<Response, Failure> {
        let url = format!("{}{}", self.base, req.path);
        let auth = self.token.as_ref().map(|t| format!("Bearer {t}"));
        macro_rules! prepare {
            ($builder:expr) => {{
                let mut b = $builder
                    .config()
                    .timeout_global(Some(timeout))
                    .timeout_connect(Some(CONNECT_TIMEOUT.min(timeout)))
                    .build()
                    .header("accept", "application/json");
                if let Some(a) = &auth {
                    b = b.header("authorization", a.as_str());
                }
                b
            }};
        }
        macro_rules! with_body {
            ($builder:expr) => {{
                let b = prepare!($builder);
                match &req.body {
                    Some(body) => b.content_type("application/json").send(body.as_bytes()),
                    None => b.send_empty(),
                }
            }};
        }
        let result = match req.method {
            Method::Get => prepare!(self.agent.get(&url)).call(),
            Method::Head => prepare!(self.agent.head(&url)).call(),
            Method::Delete => prepare!(self.agent.delete(&url)).call(),
            Method::Post => with_body!(self.agent.post(&url)),
            Method::Put => with_body!(self.agent.put(&url)),
            Method::Patch => with_body!(self.agent.patch(&url)),
        };
        let mut resp = result.map_err(Failure::from)?;
        let status = resp.status().as_u16();
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let content_type = header("content-type");
        let location = header("location");
        let body = if req.method == Method::Head {
            Vec::new()
        } else {
            resp.body_mut()
                .with_config()
                .limit(MAX_RESPONSE_BYTES)
                .read_to_vec()
                .map_err(|e| match e {
                    ureq::Error::BodyExceedsLimit(_) => Failure {
                        message: format!(
                            "the answer (HTTP {status}) is larger than {} MiB, the most this \
                             client reads",
                            MAX_RESPONSE_BYTES >> 20
                        ),
                        maybe_sent: true,
                        transient: false,
                        timeout: false,
                        too_large: true,
                    },
                    e => {
                        let mut f = Failure::from(e);
                        f.maybe_sent = true;
                        f
                    }
                })?
        };
        Ok(Response {
            status,
            content_type,
            location,
            body,
        })
    }

    fn describe(&self, req: &Request, failure: Failure) -> CliError {
        if failure.timeout && self.remaining().is_some_and(|l| l.is_zero()) {
            return self.deadline_error();
        }
        let what = format!("{} {}{}", req.method.as_str(), self.base, req.path);
        if failure.too_large {
            return CliError::transport(
                "response_too_large",
                format!(
                    "{what}: {}; ask for less (e.g. `run describe --summary`, a smaller --limit)",
                    failure.message
                ),
            );
        }
        if failure.timeout {
            return CliError::transport("timeout", format!("{what}: {}", failure.message));
        }
        if !failure.maybe_sent && failure.message.contains("lookup address") {
            return CliError::transport(
                "connection_failed",
                format!(
                    "cannot resolve the host name of {} ({}); a static build needs the \
                     system's name service, use an IP address instead",
                    self.base, failure.message
                ),
            );
        }
        if !failure.maybe_sent {
            return CliError::transport(
                "connection_failed",
                format!(
                    "cannot connect to {} ({}); is the server running? Start one with \
                     `chibitempo server start-dev` or set --address / CHIBITEMPO_URL",
                    self.base, failure.message
                ),
            );
        }
        CliError::transport("transport_error", format!("{what}: {}", failure.message))
    }
}

/// How long one attempt may take: a request 30 s plus the time the server
/// may hold it; a long-poll attempt ([`Client::long_poll`], whose hold never
/// passes its deadline) that hold plus [`POLL_GRACE`], so that a stalled
/// server delays a wait by at most the grace, not by 30 s.
fn attempt_timeout(hold: Duration, poll: bool) -> Duration {
    if poll {
        hold + POLL_GRACE
    } else {
        REQUEST_TIMEOUT + hold
    }
}

/// The error for a write that succeeded but whose answer cannot be parsed
/// (a number beyond a 64-bit float, nesting deeper than serde_json reads):
/// what happened must not look like a failure worth repeating.
fn unreadable_success(req: &Request, resp: &Response, e: &serde_json::Error) -> CliError {
    let id = first_id(&resp.body);
    let what = match (&resp.location, &id) {
        (Some(location), _) => format!(" (created {location})"),
        (None, Some(id)) => format!(" (id {id})"),
        (None, None) => String::new(),
    };
    let mut err = CliError::transport(
        "response_unreadable",
        format!(
            "{} {} succeeded{what}, but this client cannot read the answer ({e}); do not send \
             it again",
            req.method.as_str(),
            req.path
        ),
    );
    err.status = Some(resp.status);
    if let Some(id) = id {
        err = err.with("id", id);
    }
    err
}

/// The value of the first `"id"` member of a JSON body (the API puts it
/// first in its objects), if it is a plain identifier.
fn first_id(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let start = text.find(r#""id":""#)? + r#""id":""#.len();
    let id = &text[start..start + text[start..].find('"')?];
    let plain = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b':'));
    plain.then(|| id.to_owned())
}

/// `scheme://authority` of a base URL.
fn origin(base: &str) -> &str {
    let after_scheme = base.find("://").map_or(0, |i| i + 3);
    match base[after_scheme..].find('/') {
        Some(i) => &base[..after_scheme + i],
        None => base,
    }
}

/// The host of `authority[/path]` (brackets of an IPv6 address removed).
fn host_of(rest: &str) -> &str {
    let authority = rest.split('/').next().unwrap_or_default();
    match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    }
}

/// Whether `host` is a loopback address or name.
fn is_loopback_host(host: &str) -> bool {
    is_localhost(host) || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Resolves `localhost` and `*.localhost` to 127.0.0.1 (the server's default
/// address) and then ::1 (only if the host has IPv6: connecting to it would
/// fail the whole request, not just that address) without a lookup; other
/// names go to the system resolver.
#[derive(Debug, Default)]
struct LoopbackResolver(DefaultResolver);

/// Whether this host has an IPv6 loopback address (checked once).
fn ipv6_loopback() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok())
}

/// Whether `host` is a loopback name (RFC 6761 §6.3).
fn is_localhost(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
}

impl Resolver for LoopbackResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        match uri.host() {
            Some(host) if is_localhost(host) => {
                let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
                    Some("https") => 443,
                    _ => 80,
                });
                let mut addrs = self.empty();
                addrs.push(SocketAddr::from(([127, 0, 0, 1], port)));
                if ipv6_loopback() {
                    addrs.push(SocketAddr::from((Ipv6Addr::LOCALHOST, port)));
                }
                Ok(addrs)
            }
            _ => self.0.resolve(uri, config, timeout),
        }
    }
}

/// Why an attempt failed.
#[derive(Debug)]
struct Failure {
    message: String,
    /// The request may have reached the server.
    maybe_sent: bool,
    /// Worth another attempt.
    transient: bool,
    timeout: bool,
    /// The answer exceeded [`MAX_RESPONSE_BYTES`].
    too_large: bool,
}

impl From<ureq::Error> for Failure {
    fn from(e: ureq::Error) -> Self {
        use std::io::ErrorKind;
        use ureq::{Error, Timeout};
        let message = e.to_string();
        let (maybe_sent, transient, timeout) = match &e {
            Error::ConnectionFailed => (false, true, false),
            Error::Timeout(Timeout::Connect | Timeout::Resolve) => (false, true, true),
            Error::Timeout(_) => (true, true, true),
            // A failed name lookup (getaddrinfo) happens before connecting.
            Error::Io(io) if io.to_string().contains("lookup address") => (false, false, false),
            // No connection could be made: the request was not sent.
            #[cfg(unix)]
            Error::Io(io) if io.raw_os_error() == Some(libc::EAFNOSUPPORT) => (false, true, false),
            Error::Io(io) => match io.kind() {
                ErrorKind::ConnectionRefused
                | ErrorKind::AddrNotAvailable
                | ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable => (false, true, false),
                ErrorKind::TimedOut | ErrorKind::WouldBlock => (true, true, true),
                ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
                | ErrorKind::Interrupted => (true, true, false),
                _ => (true, false, false),
            },
            Error::HostNotFound => (false, false, false),
            Error::Protocol(_) => (true, true, false),
            _ => (true, false, false),
        };
        Failure {
            message,
            maybe_sent,
            transient,
            timeout,
            too_large: false,
        }
    }
}

/// `d` ± 20 %, from the standard library's random hash keys.
fn jitter(d: Duration) -> Duration {
    use std::hash::{BuildHasher as _, Hasher as _};
    let r = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let factor = 0.8 + (r % 1000) as f64 / 2500.0; // 0.8 ..= 1.2
    d.mul_f64(factor)
}

/// Validates and normalizes a base URL.
pub fn normalize_base_url(raw: &str) -> CliResult<String> {
    let url = raw.trim().trim_end_matches('/');
    let rest = if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else if let Some(rest) = url.strip_prefix("https://") {
        if !cfg!(feature = "tls") {
            return Err(CliError::usage(format!(
                "{url}: this build has no TLS support (rebuild with `--features tls`, or use \
                 http:// through a loopback address or SSH tunnel)"
            )));
        }
        rest
    } else {
        return Err(CliError::usage(format!(
            "invalid server URL {raw:?}: expected http://host:port or https://host[/prefix], \
             e.g. {DEFAULT_URL}"
        )));
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err(CliError::usage(format!(
            "invalid server URL {raw:?}: no host"
        )));
    }
    if authority.contains('@') {
        return Err(CliError::usage(
            "the server URL must not contain credentials; pass the token with --token-file \
             or CHIBITEMPO_AUTH_TOKEN_FILE",
        ));
    }
    if rest.contains(['?', '#', ' ']) || rest.chars().any(char::is_control) {
        return Err(CliError::usage(format!(
            "invalid server URL {raw:?}: no query, fragment, spaces or control characters \
             allowed"
        )));
    }
    Ok(url.to_owned())
}

/// Whether two server URLs name the same server: equal after
/// normalization, with the scheme and host compared case-insensitively.
pub fn same_server(a: &str, b: &str) -> bool {
    fn key(url: &str) -> Option<String> {
        let url = normalize_base_url(url).ok()?;
        let origin = origin(&url);
        Some(format!(
            "{}{}",
            origin.to_ascii_lowercase(),
            &url[origin.len()..]
        ))
    }
    matches!((key(a), key(b)), (Some(a), Some(b)) if a == b)
}

fn check_token(token: &str) -> CliResult<()> {
    if token.is_empty() {
        return Err(CliError::config("the auth token is empty"));
    }
    if token.bytes().any(|b| b.is_ascii_control() || b == b' ') || !token.is_ascii() {
        return Err(CliError::config(
            "the auth token contains spaces, control or non-ASCII characters",
        ));
    }
    Ok(())
}

/// Percent-encodes a path segment or query value (everything but
/// `A-Za-z0-9-._~`).
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `path?k=v&...` with the pairs whose value is present.
pub fn with_query(path: &str, pairs: &[(&str, Option<String>)]) -> String {
    let query: Vec<String> = pairs
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={}", encode(v))))
        .collect();
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", query.join("&"))
    }
}

/// A scripted HTTP server for unit tests of the client and the operations.
#[cfg(test)]
pub(crate) mod testing {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A request the fake server received: request line, headers (lower
    /// case names), body.
    #[derive(Debug, Clone)]
    pub struct Seen {
        pub line: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    /// A one-thread HTTP server on 127.0.0.1 that answers each connection
    /// with the next of `answers` (raw HTTP responses; the last is repeated)
    /// and records what it received.
    pub fn fake_server(answers: Vec<String>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        fake_server_with(move |i, _| answers[i.min(answers.len() - 1)].clone())
    }

    /// Like [`fake_server`], answering the `i`-th request with `answer(i,
    /// request)`.
    pub fn fake_server_with(
        answer: impl Fn(usize, &Seen) -> String + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for (i, conn) in listener.incoming().enumerate() {
                let Ok(mut conn) = conn else { return };
                let mut reader = BufReader::new(conn.try_clone().expect("clone"));
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let mut headers = Vec::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                }
                let len = headers
                    .iter()
                    .find(|(k, _)| k == "content-length")
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let request = Seen {
                    line: line.trim().to_owned(),
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                log.lock().expect("lock").push(request.clone());
                let _ = conn.write_all(answer(i, &request).as_bytes());
            }
        });
        (url, seen)
    }

    /// A raw HTTP response; `extra` are further header lines.
    pub fn answer(status: &str, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{answer, fake_server, fake_server_with};
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    #[test]
    fn base_urls() {
        assert_eq!(
            normalize_base_url("http://127.0.0.1:7777/").expect("ok"),
            "http://127.0.0.1:7777"
        );
        assert_eq!(
            normalize_base_url(" http://example.com/chibi// ").expect("ok"),
            "http://example.com/chibi"
        );
        assert!(normalize_base_url("127.0.0.1:7777").is_err());
        assert!(normalize_base_url("http://").is_err());
        assert!(normalize_base_url("http://user:pw@host").is_err());
        assert!(normalize_base_url("http://host/?x=1").is_err());
        assert!(normalize_base_url("http://host/\x1b[2J").is_err());
        assert_eq!(
            normalize_base_url("https://host").is_ok(),
            cfg!(feature = "tls")
        );
        assert!(same_server(
            "http://127.0.0.1:7777/",
            "http://127.0.0.1:7777"
        ));
        assert!(same_server("http://Host:1/p", "http://host:1/p/"));
        assert!(!same_server("http://host:1/P", "http://host:1/p"));
        assert!(!same_server(
            "http://localhost:7777",
            "http://127.0.0.1:7777"
        ));
        assert!(!same_server("http://a:1", "not a url"));
    }

    #[test]
    fn encoding() {
        assert_eq!(encode("abc-1.2_~"), "abc-1.2_~");
        assert_eq!(encode("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(encode("日"), "%E6%97%A5");
        assert_eq!(
            with_query(
                "/v1/runs",
                &[
                    ("status", Some("failed".into())),
                    ("workflow", None),
                    ("cursor", Some("a/b".into()))
                ]
            ),
            "/v1/runs?status=failed&cursor=a%2Fb"
        );
        assert_eq!(with_query("/v1/runs", &[("x", None)]), "/v1/runs");
    }

    #[test]
    fn tokens_are_checked_and_never_debug_printed() {
        assert!(check_token("").is_err());
        assert!(check_token("a b").is_err());
        assert!(check_token("a\nb").is_err());
        let c = Client::new("http://127.0.0.1:1", Some("s3cret-token".into()), None).expect("ok");
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("s3cret"), "{dbg}");
        assert!(dbg.contains("redacted"), "{dbg}");
    }

    #[test]
    fn plain_http_tokens_to_other_hosts_are_warned_about() {
        let warn = |url: &str, token: bool| {
            Client::new(url, token.then(|| "t".to_owned()), None)
                .expect("client")
                .plain_http_warning()
        };
        let w = warn("http://10.0.0.5:7777", true).expect("warning");
        assert!(w.contains("10.0.0.5") && w.contains("unencrypted"), "{w}");
        assert!(warn("http://jobs.example.com/prefix", true).is_some());
        assert!(warn("http://10.0.0.5:7777", false).is_none());
        for local in [
            "http://127.0.0.1:7777",
            "http://127.1.2.3",
            "http://[::1]:7777",
            "http://localhost:7777",
            "http://api.localhost",
        ] {
            assert!(warn(local, true).is_none(), "{local}");
        }
    }

    #[test]
    fn dashboard_links() {
        let c = Client::new("http://127.0.0.1:7777/", None, None).expect("ok");
        assert_eq!(c.dashboard_url(), "http://127.0.0.1:7777/");
        assert_eq!(c.run_url("0199-a"), "http://127.0.0.1:7777/#/runs/0199-a");
    }

    #[test]
    fn jitter_stays_within_bounds() {
        for _ in 0..100 {
            let d = jitter(Duration::from_millis(1000));
            assert!(
                d >= Duration::from_millis(800) && d <= Duration::from_millis(1200),
                "{d:?}"
            );
        }
    }

    #[test]
    fn requests_default_to_safe_retries_only_for_idempotent_methods() {
        assert_eq!(Request::get("/x").retry, Retry::Safe);
        assert_eq!(Request::put("/x", "{}".into()).retry, Retry::Safe);
        assert_eq!(Request::post("/x", None).retry, Retry::Unsafe);
        assert_eq!(Request::delete("/x").retry, Retry::Unsafe);
        assert!(Request::post("/v1/runs", None).is_write());
        assert!(!Request::post("/v1/runs/wait", None).is_write());
        assert!(!Request::get("/v1/runs").is_write());
    }

    #[test]
    fn localhost_names_are_loopback() {
        assert!(is_localhost("localhost"));
        assert!(is_localhost("LocalHost."));
        assert!(is_localhost("api.localhost"));
        assert!(!is_localhost("localhost.example.com"));
        assert!(!is_localhost("mylocalhost"));
        // Resolved without a lookup: refused by the loopback interface.
        let c = Client::new("http://localhost:1", None, None).expect("ok");
        let err = c
            .call(&Request::get("/v1/stats").retry(Retry::Never))
            .expect_err("refused");
        assert_eq!(err.code, "connection_failed", "{err}");
    }

    #[test]
    fn refused_connections_fail_fast_with_a_hint() {
        // Port 1 on loopback refuses connections.
        let c = Client::new("http://127.0.0.1:1", None, Some(Duration::from_secs(3))).expect("ok");
        let err = c
            .call(&Request::get("/v1/stats").retry(Retry::Never))
            .expect_err("refused");
        assert_eq!(err.exit, Exit::Server);
        assert_eq!(err.code, "connection_failed");
        assert!(err.message.contains("server start-dev"), "{}", err.message);
    }

    #[test]
    fn huge_command_timeouts_are_usage_errors_not_panics() {
        let err = Client::new("http://127.0.0.1:1", None, Some(Duration::MAX)).expect_err("huge");
        assert_eq!(err.exit, Exit::Usage);
        assert!(err.message.contains("too large"), "{}", err.message);
    }

    #[test]
    fn copies_get_their_own_deadline() {
        let c = Client::new("http://127.0.0.1:1", Some("t".into()), None).expect("ok");
        assert!(c.remaining().is_none());
        let d = c.with_deadline(Some(Duration::from_secs(10)));
        let left = d.remaining().expect("deadline");
        assert!(
            left <= Duration::from_secs(10) && left > Duration::from_secs(9),
            "{left:?}"
        );
        assert!(d.has_token() && d.base_url() == c.base_url());
        assert!(d.deadline_error().message.contains("10s"));
        assert!(d.with_deadline(None).remaining().is_none());
        assert!(c.with_deadline(Some(Duration::ZERO)).remaining().is_none());
        assert!(c.with_deadline(Some(Duration::MAX)).remaining().is_none());
    }

    #[test]
    fn cancelled_clients_stop_promptly() {
        // Like the real server: an empty answer once the poll's time is up.
        let (url, seen) = fake_server_with(|_, req| {
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let ms = v["timeout_ms"].as_u64().unwrap_or(0);
            std::thread::sleep(Duration::from_millis(ms));
            answer("200 OK", "", r#"{"runs":[],"missing":[]}"#)
        });
        let flag = Arc::new(AtomicBool::new(false));
        let c = Client::new(&url, None, None)
            .expect("ok")
            .with_cancel(Arc::clone(&flag));
        assert_eq!(
            c.poll_hold(None, Duration::from_secs(60)),
            CANCEL_SLICE,
            "long-polls are sliced"
        );
        let started = Instant::now();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let body = |hold: Duration| format!(r#"{{"timeout_ms":{}}}"#, hold.as_millis());
        let err = loop {
            match c.long_poll("/v1/runs/wait", None, Duration::from_secs(60), &body) {
                Ok(_) => assert!(started.elapsed() < Duration::from_secs(20)),
                Err(e) => break e,
            }
        };
        setter.join().expect("setter");
        assert_eq!(err.code, "cancelled", "{err}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(8), "{took:?}");
        let asked = seen.lock().unwrap()[0].body.clone();
        assert_eq!(asked, r#"{"timeout_ms":5000}"#);
        // Nothing more is sent once the flag is set.
        let err = c.call(&Request::get("/v1/stats")).expect_err("cancelled");
        assert_eq!(err.code, "cancelled");
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(c.sleep(Duration::from_secs(5)).is_err());
        // Other copies of the client are not affected.
        let other = Client::new(&url, None, None).expect("ok");
        assert!(other.check_cancel().is_ok());
    }

    #[test]
    fn redirects_are_errors_that_name_the_target() {
        let (url, seen) = fake_server(vec![answer(
            "308 Permanent Redirect",
            "location: https://jobs.example.com/api/v1/runs/r1\r\n",
            "",
        )]);
        let c = Client::new(&url, Some("t0ken".into()), None).expect("ok");
        let err = c
            .call(&Request::delete("/v1/runs/r1"))
            .expect_err("redirect");
        assert_eq!((err.exit, err.code.as_str()), (Exit::Server, "redirect"));
        assert_eq!(err.status, Some(308));
        assert!(
            err.message
                .contains("use https://jobs.example.com/api as --address"),
            "{}",
            err.message
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "not followed");
        assert!(
            seen[0]
                .headers
                .contains(&("authorization".to_owned(), "Bearer t0ken".to_owned()))
        );
        // A relative Location and a 302 without one.
        let (url, _) = fake_server(vec![
            answer("302 Found", "location: /prefix/v1/stats\r\n", ""),
            answer("301 Moved Permanently", "", ""),
        ]);
        let c = Client::new(&url, None, None).expect("ok");
        let err = c.get("/v1/stats").expect_err("redirect");
        assert!(
            err.message
                .contains(&format!("use {url}/prefix as --address")),
            "{}",
            err.message
        );
        let err = c.get("/v1/stats").expect_err("redirect");
        assert!(
            err.message.contains("without a Location"),
            "{}",
            err.message
        );
    }

    #[test]
    fn unreadable_answers_to_writes_say_that_the_write_happened() {
        let body = r#"{"run":{"id":"0199-abc","input":{"x":1e400}},"created":true}"#;
        let (url, _) = fake_server(vec![answer("201 Created", "", body)]);
        let c = Client::new(&url, None, None).expect("ok");
        let err = c
            .call(&Request::post("/v1/runs", Some("{}".into())))
            .expect_err("unreadable");
        assert_eq!(err.code, "response_unreadable");
        assert_eq!(err.status, Some(201));
        assert!(
            err.message.contains("succeeded (id 0199-abc)") && err.message.contains("do not send"),
            "{}",
            err.message
        );
        assert_eq!(err.to_json()["error"]["id"], "0199-abc");
        // A read is simply an invalid response.
        let err = c.get("/v1/runs/0199-abc").expect_err("unreadable");
        assert_eq!(err.code, "invalid_response");
        assert_eq!(first_id(br#"{"id":"a b"}"#), None);
        assert_eq!(first_id(br#"{"x":1}"#), None);
    }

    #[test]
    fn an_unauthorized_answer_explains_a_withheld_token() {
        let problem = r#"{"code":"unauthorized","detail":"missing bearer token"}"#;
        let (url, _) = fake_server(vec![answer("401 Unauthorized", "", problem)]);
        let c = Client::new(&url, None, None)
            .expect("ok")
            .with_token_note("the token of environment prod is only sent to its URL");
        let err = c.get("/v1/stats").expect_err("401");
        assert_eq!(err.exit, Exit::Auth);
        assert_eq!(
            err.to_json()["error"]["hint"],
            "the token of environment prod is only sent to its URL"
        );
    }

    #[test]
    fn oversized_answers_are_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            if let Some(Ok(mut conn)) = listener.incoming().next() {
                let mut buf = [0u8; 4096];
                let _ = conn.read(&mut buf);
                let len = MAX_RESPONSE_BYTES + 1;
                let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\n\r\n");
                let _ = conn.write_all(head.as_bytes());
                let chunk = vec![b' '; 1 << 20];
                let mut sent = 0;
                while sent < len {
                    let n = chunk.len().min((len - sent) as usize);
                    if conn.write_all(&chunk[..n]).is_err() {
                        return;
                    }
                    sent += n as u64;
                }
            }
        });
        let c = Client::new(&url, None, None).expect("ok");
        let err = c.get("/v1/runs/x/steps").expect_err("too large");
        assert_eq!(
            (err.exit, err.code.as_str()),
            (Exit::Server, "response_too_large")
        );
        assert!(err.message.contains("64 MiB"), "{}", err.message);
    }

    /// Every attempt of a long-poll asks for the time left then, and retries
    /// stop at the poll's own deadline.
    #[test]
    fn long_polls_recompute_their_timeout_when_retried() {
        let unavailable = answer("503 Service Unavailable", "", "");
        let empty = answer("200 OK", "", r#"{"runs":[],"missing":[]}"#);
        let (url, seen) = fake_server(vec![unavailable.clone(), unavailable, empty]);
        let c = Client::new(&url, None, None).expect("ok");
        let until = Instant::now() + Duration::from_secs(20);
        let body = |hold: Duration| format!(r#"{{"timeout_ms":{}}}"#, hold.as_millis());
        let v = c
            .long_poll("/v1/runs/wait", Some(until), Duration::from_secs(60), &body)
            .expect("answer")
            .expect("in time");
        assert_eq!(v["runs"], serde_json::json!([]));
        let asked: Vec<u64> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| {
                let v: Value = serde_json::from_str(&s.body).expect("json");
                v["timeout_ms"].as_u64().expect("timeout")
            })
            .collect();
        assert_eq!(asked.len(), 3, "{asked:?}");
        assert!(asked[0] <= 20_000 && asked[0] > 19_000, "{asked:?}");
        assert!(asked[1] < asked[0] && asked[2] < asked[1], "{asked:?}");

        // A server that keeps failing: the poll gives up at its deadline
        // with no answer instead of retrying past it.
        let (url, seen) = fake_server(vec![answer("503 Service Unavailable", "", "")]);
        let c = Client::new(&url, None, None).expect("ok");
        let started = Instant::now();
        let until = started + Duration::from_millis(600);
        let got = c
            .long_poll("/v1/runs/wait", Some(until), Duration::from_secs(60), &body)
            .expect("no error");
        assert!(got.is_none());
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(550) && took < Duration::from_secs(2),
            "{took:?}"
        );
        assert!(
            seen.lock().unwrap()[0]
                .line
                .starts_with("POST /v1/runs/wait")
        );
    }

    /// A server that takes the connection but never answers costs a
    /// long-poll its hold plus the grace, not 30 s more.
    #[test]
    fn stalled_long_polls_end_soon_after_their_deadline() {
        let hold = Duration::from_secs(1);
        assert_eq!(attempt_timeout(hold, true), hold + POLL_GRACE);
        assert_eq!(attempt_timeout(hold, false), REQUEST_TIMEOUT + hold);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                held.push(conn); // kept open, never answered
            }
        });
        let c = Client::new(&url, None, None).expect("ok");
        let body = |hold: Duration| format!(r#"{{"timeout_ms":{}}}"#, hold.as_millis());
        let started = Instant::now();
        let until = started + Duration::from_millis(300);
        let got = c
            .long_poll("/v1/runs/wait", Some(until), Duration::from_secs(60), &body)
            .expect("no error");
        assert!(got.is_none(), "nothing arrived in time");
        let took = started.elapsed();
        assert!(
            took >= POLL_GRACE && took < POLL_GRACE + Duration::from_secs(2),
            "{took:?}"
        );
    }

    /// `once` copies send each request a single time.
    #[test]
    fn once_does_not_retry() {
        let unavailable = answer("503 Service Unavailable", "", "");
        let ok = answer("200 OK", "", r#"{"items":[]}"#);
        let (url, seen) = fake_server(vec![unavailable, ok]);
        let c = Client::new(&url, None, None).expect("ok");
        let err = c.once().get("/v1/workers").expect_err("503");
        assert_eq!(err.status, Some(503));
        assert_eq!(seen.lock().unwrap().len(), 1);
        // The original still retries.
        assert_eq!(
            c.get("/v1/workers").expect("retried")["items"],
            serde_json::json!([])
        );
    }

    #[test]
    fn deadline_errors_name_the_timeout_compactly() {
        for (ms, text) in [(3500, "3500ms"), (90_000, "1m30s"), (2000, "2s")] {
            let c = Client::new("http://127.0.0.1:1", None, Some(Duration::from_millis(ms)))
                .expect("ok");
            assert_eq!(
                c.deadline_error().message,
                format!("--command-timeout {text} elapsed")
            );
        }
    }
}
