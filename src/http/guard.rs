//! Protection of a server without an auth token against web pages.
//!
//! Without a token, whoever can send requests controls the server. For a
//! loopback-only server that is the operator alone, except for two ways a web
//! page open in the operator's browser can reach it:
//!
//! * **Cross-site requests.** A "simple" POST (an HTML form, or
//!   `fetch(url, {method: 'POST', mode: 'no-cors'})`) is sent without a CORS
//!   preflight. The page cannot read the response, but the side effect
//!   (cancelling a run, triggering or pausing a schedule) happens.
//! * **DNS rebinding.** A page on an attacker's domain re-resolves that domain
//!   to `127.0.0.1` and then talks to the server as if it were same-origin,
//!   reading and changing everything.
//!
//! So without a token, [`guard`] refuses (403 `forbidden`)
//!
//! * requests whose `Host` is a DNS name other than `localhost` / `*.localhost`
//!   or one allowed with `--allowed-hosts` (rebinding needs a name the
//!   attacker controls; IP literals are always accepted), and
//! * state-changing requests that the browser marks as coming from another
//!   site (`Sec-Fetch-Site: cross-site` / `same-site`), or, for browsers that
//!   do not send that header, whose `Origin` differs from `Host`.
//!
//! With a token neither check is needed: browsers never attach the token to
//! cross-site requests, and a rebinding page does not know it.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, header};
use axum::middleware::Next;
use axum::response::Response;

use super::error::ApiError;

/// Host names accepted in addition to IP literals and `localhost`.
#[derive(Debug, Clone, Default)]
pub struct AllowedHosts(Arc<[String]>);

impl AllowedHosts {
    /// Names are matched case-insensitively and without a port.
    pub fn new(names: &[String]) -> Self {
        AllowedHosts(
            names
                .iter()
                .map(|n| n.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|n| !n.is_empty())
                .collect(),
        )
    }

    fn allows(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        host == "localhost"
            || host.ends_with(".localhost")
            || host.parse::<IpAddr>().is_ok()
            || self.0.contains(&host)
    }
}

/// The host part of a `Host` header value (`name`, `name:port`, `1.2.3.4:80`,
/// `[::1]:80`). `None` if it is malformed.
fn host_of(authority: &str) -> Option<&str> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (v6, after) = rest.split_once(']')?;
        v6.parse::<Ipv6Addr>().ok()?;
        return (after.is_empty() || after.strip_prefix(':').is_some_and(is_port)).then_some(v6);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if is_port(port) => Some(host),
        Some(_) => None,
        None => Some(authority),
    }
    .filter(|h| !h.is_empty())
}

fn is_port(s: &str) -> bool {
    !s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit())
}

fn header(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Why a request is refused, if it is.
fn check(allowed: &AllowedHosts, method: &Method, headers: &HeaderMap) -> Option<String> {
    let host = header(headers, header::HOST);
    if let Some(host) = host {
        match host_of(host) {
            Some(name) if allowed.allows(name) => {}
            _ => {
                return Some(format!(
                    "host {host:?} is not allowed: without an auth token only IP addresses, \
                     localhost and --allowed-hosts are accepted (DNS rebinding protection)"
                ));
            }
        }
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    let cross_site = match header(headers, header::HeaderName::from_static("sec-fetch-site")) {
        Some(site) => {
            site.eq_ignore_ascii_case("cross-site") || site.eq_ignore_ascii_case("same-site")
        }
        None => match header(headers, header::ORIGIN) {
            None => false,
            Some(origin) => {
                let authority = origin.split_once("://").map(|(_, a)| a);
                !matches!((authority, host), (Some(a), Some(h)) if a.eq_ignore_ascii_case(h))
            }
        },
    };
    cross_site
        .then(|| "cross-site requests are not allowed on a server without an auth token".to_owned())
}

/// Middleware installed when the server has no auth token (see the module
/// documentation).
pub async fn guard(
    State(allowed): State<AllowedHosts>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if let Some(reason) = check(&allowed, req.method(), req.headers()) {
        tracing::warn!(method = %req.method(), uri = %req.uri(), %reason, "request refused");
        return Err(ApiError::forbidden(reason));
    }
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn host_names() {
        assert_eq!(host_of("localhost:7777"), Some("localhost"));
        assert_eq!(host_of("example.com"), Some("example.com"));
        assert_eq!(host_of("[::1]:7777"), Some("::1"));
        assert_eq!(host_of("[::1]"), Some("::1"));
        assert_eq!(host_of("10.0.0.2:80"), Some("10.0.0.2"));
        assert_eq!(host_of("[nope]:1"), None);
        assert_eq!(host_of("a:b"), None);
        assert_eq!(host_of(":80"), None);
    }

    #[test]
    fn hosts_without_a_token() {
        let allowed = AllowedHosts::new(&["Jobs.Internal".to_owned()]);
        let get = Method::GET;
        for ok in [
            "127.0.0.1:7777",
            "localhost:7777",
            "LOCALHOST",
            "app.localhost:1",
            "[::1]:7777",
            "192.168.1.20:7777",
            "jobs.internal:7777",
            "jobs.internal.",
        ] {
            let h = HeaderMap::from_iter([(header::HOST, HeaderValue::from_str(ok).unwrap())]);
            assert_eq!(check(&allowed, &get, &h), None, "{ok}");
        }
        for bad in [
            "evil.example:7777",
            "localhost.evil.example",
            "a:b",
            "127.0.0.1.nip.io",
        ] {
            let h = HeaderMap::from_iter([(header::HOST, HeaderValue::from_str(bad).unwrap())]);
            assert!(check(&allowed, &get, &h).is_some(), "{bad}");
        }
        // Clients that send no Host at all (HTTP/1.0) are not browsers.
        assert_eq!(check(&allowed, &get, &HeaderMap::new()), None);
    }

    #[test]
    fn cross_site_writes() {
        let allowed = AllowedHosts::default();
        let post = Method::POST;
        let host = ("host", "127.0.0.1:7777");
        // Non-browser clients and same-origin pages.
        assert_eq!(check(&allowed, &post, &headers(&[host])), None);
        let same = headers(&[
            host,
            ("origin", "http://127.0.0.1:7777"),
            ("sec-fetch-site", "same-origin"),
        ]);
        assert_eq!(check(&allowed, &post, &same), None);
        let same_legacy = headers(&[host, ("origin", "http://127.0.0.1:7777")]);
        assert_eq!(check(&allowed, &post, &same_legacy), None);
        // Other sites, also on another port of the same machine.
        for h in [
            headers(&[
                host,
                ("origin", "https://evil.example"),
                ("sec-fetch-site", "cross-site"),
            ]),
            headers(&[
                host,
                ("origin", "http://127.0.0.1:3000"),
                ("sec-fetch-site", "same-site"),
            ]),
            headers(&[host, ("origin", "https://evil.example")]),
            headers(&[host, ("origin", "null")]),
        ] {
            assert!(check(&allowed, &post, &h).is_some(), "{h:?}");
            assert!(check(&allowed, &Method::DELETE, &h).is_some(), "{h:?}");
            // Reads (e.g. following a link to the dashboard) are fine.
            assert_eq!(check(&allowed, &Method::GET, &h), None, "{h:?}");
        }
    }
}
