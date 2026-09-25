//! A small blocking HTTP client for the chibitempo API (ureq).
//!
//! * Connect timeout 5 s; a request may take 30 s plus the time the server is
//!   allowed to hold it (long-polls); `--command-timeout` bounds everything.
//! * Transient failures are retried with jittered exponential back-off (up to
//!   5 attempts): for [`Retry::Safe`] requests (reads, waits, idempotent
//!   writes) on connection errors, timeouts, 408, 429, 502, 503 and 504; for
//!   [`Retry::Unsafe`] requests (writes that must not happen twice) only when
//!   the request cannot have reached the server (the connection was refused).
//! * The bearer token is sent only to the configured base URL and never
//!   appears in output, errors or `Debug`.
//! * Proxy environment variables are ignored (like the SDK): the client
//!   connects to the server directly.
//! * `localhost` and `*.localhost` resolve to the loopback addresses without
//!   a lookup (RFC 6761), so they work in the static build where there are no
//!   NSS modules to look names up with (the container image).

use std::net::{Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use super::error::{CliError, CliResult, Exit};

/// Server URL used when neither `--address` nor `CHIBITEMPO_URL` is set.
pub const DEFAULT_URL: &str = "http://127.0.0.1:7777";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: u32 = 5;
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
/// Responses larger than this are refused (the server's largest are a few
/// tens of MiB of step history).
const MAX_RESPONSE_BYTES: u64 = 1 << 30;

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
    /// answering (long-polls); added to the request timeout.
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
}

/// A response with its complete body.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl Response {
    /// The body as JSON; an empty body is `null`.
    pub fn json(&self) -> CliResult<Value> {
        if self.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.body).map_err(|e| {
            CliError::transport(
                "invalid_response",
                format!(
                    "the server answered HTTP {} with a body that is not JSON: {e}",
                    self.status
                ),
            )
        })
    }
}

/// Where and how to connect.
pub struct Client {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
    deadline: Option<Instant>,
    command_timeout: Option<Duration>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("deadline", &self.deadline)
            .finish()
    }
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
            agent,
            deadline: command_timeout
                .filter(|d| !d.is_zero())
                .map(|d| Instant::now() + d),
            command_timeout: command_timeout.filter(|d| !d.is_zero()),
        })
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

    /// Time left before `--command-timeout`, if one is set.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// The error reported when `--command-timeout` has elapsed.
    pub fn deadline_error(&self) -> CliError {
        let t = self
            .command_timeout
            .map(|d| humantime::format_duration(d).to_string())
            .unwrap_or_default();
        CliError::new(
            Exit::Timeout,
            "command_timeout",
            format!("--command-timeout {t} elapsed"),
        )
    }

    /// Sends a request and returns the response, whatever its status.
    pub fn send(&self, req: &Request) -> CliResult<Response> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let timeout = REQUEST_TIMEOUT + req.hold;
            let timeout = match self.remaining() {
                Some(left) if left.is_zero() => return Err(self.deadline_error()),
                Some(left) => timeout.min(left),
                None => timeout,
            };
            let may_retry = attempt < MAX_ATTEMPTS;
            match self.attempt(req, timeout) {
                Ok(resp) => {
                    if may_retry
                        && req.retry == Retry::Safe
                        && matches!(resp.status, 408 | 429 | 502 | 503 | 504)
                        && self.back_off(attempt)
                    {
                        continue;
                    }
                    return Ok(resp);
                }
                Err(failure) => {
                    let retry = failure.transient
                        && match req.retry {
                            Retry::Safe => true,
                            Retry::Unsafe => !failure.maybe_sent,
                            Retry::Never => false,
                        };
                    if retry && may_retry && self.back_off(attempt) {
                        continue;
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
        if resp.status >= 400 {
            return Err(CliError::from_response(resp.status, &resp.body));
        }
        resp.json()
    }

    pub fn get(&self, path: impl Into<String>) -> CliResult<Value> {
        self.call(&Request::get(path))
    }

    /// Sleeps before the next attempt; `false` if that would pass the
    /// deadline.
    fn back_off(&self, attempt: u32) -> bool {
        let base = FIRST_BACKOFF
            .saturating_mul(1 << (attempt - 1).min(8))
            .min(MAX_BACKOFF);
        let delay = jitter(base);
        if self.remaining().is_some_and(|left| left <= delay) {
            return false;
        }
        std::thread::sleep(delay);
        true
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
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = if req.method == Method::Head {
            Vec::new()
        } else {
            resp.body_mut()
                .with_config()
                .limit(MAX_RESPONSE_BYTES)
                .read_to_vec()
                .map_err(|e| {
                    let mut f = Failure::from(e);
                    f.maybe_sent = true;
                    f
                })?
        };
        Ok(Response {
            status,
            content_type,
            body,
        })
    }

    fn describe(&self, req: &Request, failure: Failure) -> CliError {
        if failure.timeout && self.remaining().is_some_and(|l| l.is_zero()) {
            return self.deadline_error();
        }
        let what = format!("{} {}{}", req.method.as_str(), self.base, req.path);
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
                "{url}: this build has no TLS support (rebuild with `--features tls`)"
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
    if rest.contains(['?', '#', ' ']) {
        return Err(CliError::usage(format!(
            "invalid server URL {raw:?}: no query, fragment or spaces allowed"
        )));
    }
    Ok(url.to_owned())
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

// ---- BEGIN MCP CONTRACT STUB (replaced at integration) ----
impl Client {
    /// A copy of this client (same URL, token, HTTP agent) with a fresh overall deadline
    /// `timeout` from now (None: no deadline). The MCP server uses it per tool call.
    pub fn with_deadline(&self, timeout: Option<std::time::Duration>) -> Client {
        let timeout = timeout.filter(|d| !d.is_zero());
        Client {
            base: self.base.clone(),
            token: self.token.clone(),
            agent: self.agent.clone(),
            deadline: timeout.map(|d| Instant::now() + d),
            command_timeout: timeout,
        }
    }

    /// A copy that gives up promptly once `flag` is true: requests, retries and waits check it and
    /// fail with a CliError whose code is "cancelled". While a flag is attached, long-polls are
    /// issued in slices of at most 5 s so cancellation takes effect within about 5 s.
    /// (Stub: the flag is not checked.)
    pub fn with_cancel(&self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Client {
        let _ = flag;
        Client {
            base: self.base.clone(),
            token: self.token.clone(),
            agent: self.agent.clone(),
            deadline: self.deadline,
            command_timeout: self.command_timeout,
        }
    }
}
// ---- END MCP CONTRACT STUB ----

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            normalize_base_url("https://host").is_ok(),
            cfg!(feature = "tls")
        );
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
}
