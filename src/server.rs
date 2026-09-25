//! Process entry points: `serve` and `backup`.

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::config::{LogFormat, ServeArgs};
use crate::engine::Engine;
use crate::http;
use crate::metrics::Metrics;

/// How long in-flight HTTP requests may take to finish after SIGTERM.
const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Time a connection has to send a request head, counted from when it is
/// ready for one (so it also bounds idle keep-alive connections).
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Chooses the log filter. An explicit `--log` / `CHIBITEMPO_LOG` wins over
/// an ambient `RUST_LOG` and must be valid; an invalid `RUST_LOG` falls back
/// to `info` with a warning (the second value).
fn log_filter(
    explicit: Option<&str>,
    rust_log: Option<&str>,
) -> anyhow::Result<(tracing_subscriber::EnvFilter, Option<String>)> {
    use tracing_subscriber::EnvFilter;
    let parse = |s: &str| EnvFilter::builder().parse(s);
    if let Some(filter) = explicit {
        let parsed = parse(filter).with_context(|| format!("invalid log filter {filter:?}"))?;
        return Ok((parsed, None));
    }
    Ok(match rust_log.filter(|s| !s.trim().is_empty()) {
        None => (EnvFilter::new("info"), None),
        Some(filter) => match parse(filter) {
            Ok(parsed) => (parsed, None),
            Err(e) => (
                EnvFilter::new("info"),
                Some(format!("ignoring invalid RUST_LOG {filter:?}: {e}")),
            ),
        },
    })
}

/// Whether text logs should be colored: only on a terminal, and never with
/// `NO_COLOR` set (<https://no-color.org>).
fn use_ansi(stdout_is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    stdout_is_terminal && no_color.is_none_or(|v| v.is_empty())
}

pub fn init_logging(format: LogFormat, explicit: Option<&str>) -> anyhow::Result<()> {
    let rust_log = std::env::var("RUST_LOG").ok();
    let (filter, warning) = log_filter(explicit, rust_log.as_deref())?;
    let ansi = use_ansi(
        std::io::stdout().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
    );
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(ansi);
    match format {
        LogFormat::Text => builder.init(),
        LogFormat::Json => builder.json().flatten_event(true).init(),
    }
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    Ok(())
}

/// Runs the server until SIGINT / SIGTERM.
pub async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    let http_cfg = args.http_config()?;
    check_exposure(
        args.listen,
        http_cfg.auth_token.is_some(),
        args.insecure_no_auth,
    )?;
    let engine_cfg = args.engine_config();
    let metrics = Arc::new(Metrics::default());

    let engine = Engine::open(engine_cfg.clone(), metrics.clone())
        .await
        .with_context(|| format!("opening database {}", engine_cfg.db_path.display()))?;
    let app = http::router(engine.clone(), metrics, &http_cfg);

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    info!(
        listen = %args.listen,
        db = %engine_cfg.db_path.display(),
        auth = http_cfg.auth_token.is_some(),
        version = env!("CARGO_PKG_VERSION"),
        "chibitempo listening"
    );
    if http_cfg.auth_token.is_none() && !args.listen.ip().is_loopback() {
        warn!(
            "listening on a non-loopback address without an auth token (--insecure-no-auth); anyone who can reach this port controls the server"
        );
    }

    let shutdown_engine = engine.clone();
    let shutdown = async move {
        shutdown_signal().await;
        info!("shutting down: draining in-flight requests");
        // Release long-polls so graceful shutdown does not wait for them.
        shutdown_engine.initiate_shutdown();
    };
    let options = http::serve::ServeOptions {
        max_connections: args.max_connections as usize,
        header_read_timeout: HEADER_READ_TIMEOUT,
        drain_timeout: HTTP_DRAIN_TIMEOUT,
    };
    if !http::serve::serve(listener, app, options, shutdown).await {
        warn!("in-flight requests did not finish in time; closing anyway");
    }

    engine.shutdown().await;
    info!("shutdown complete");
    Ok(())
}

/// Refuses to expose an unauthenticated server beyond loopback unless the
/// operator explicitly accepts it.
fn check_exposure(
    listen: SocketAddr,
    has_token: bool,
    insecure_no_auth: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        has_token || insecure_no_auth || listen.ip().is_loopback(),
        "refusing to listen on {listen} without an auth token: anyone who can reach this port \
         would control the server. Set --auth-token / --auth-token-file \
         (CHIBITEMPO_AUTH_TOKEN / CHIBITEMPO_AUTH_TOKEN_FILE), listen on 127.0.0.1, or pass \
         --insecure-no-auth (CHIBITEMPO_INSECURE_NO_AUTH=true) to accept the risk"
    );
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// Writes a consistent snapshot of `db` to `dest` using `VACUUM INTO`.
/// Safe to run while the server is running (WAL readers never block writers).
pub fn backup(db: &Path, dest: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(db.exists(), "database {} does not exist", db.display());
    anyhow::ensure!(
        !dest.exists(),
        "destination {} already exists",
        dest.display()
    );
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(30))?;
    let dest_str = dest
        .to_str()
        .context("destination path must be valid UTF-8")?;
    conn.execute("VACUUM INTO ?1", [dest_str])
        .with_context(|| format!("writing backup to {}", dest.display()))?;
    Ok(())
}

/// Performs `GET /readyz` against a running server with a tiny blocking
/// HTTP/1.1 client (keeps the binary free of an HTTP client dependency).
pub fn healthcheck(mut addr: SocketAddr, timeout: Duration) -> anyhow::Result<()> {
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .with_context(|| format!("connecting to {addr}"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status_line = response.lines().next().unwrap_or_default();
    let ok = status_line
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code == "200");
    anyhow::ensure!(ok, "server not ready: {status_line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthenticated_servers_stay_on_loopback_unless_told_otherwise() {
        let public: SocketAddr = "0.0.0.0:7777".parse().expect("addr");
        let lan: SocketAddr = "192.168.1.5:7777".parse().expect("addr");
        let local: SocketAddr = "127.0.0.1:7777".parse().expect("addr");
        let local6: SocketAddr = "[::1]:7777".parse().expect("addr");
        for addr in [public, lan] {
            let err = check_exposure(addr, false, false).expect_err("refused");
            assert!(err.to_string().contains("--insecure-no-auth"), "{err}");
            check_exposure(addr, true, false).expect("token");
            check_exposure(addr, false, true).expect("explicitly insecure");
        }
        check_exposure(local, false, false).expect("loopback");
        check_exposure(local6, false, false).expect("loopback v6");
    }

    #[test]
    fn explicit_log_filters_win_and_must_be_valid() {
        let (filter, warning) = log_filter(Some("chibitempo=debug"), Some("warn")).expect("valid");
        assert_eq!(filter.to_string(), "chibitempo=debug");
        assert_eq!(warning, None);
        let err = log_filter(Some("chibitempo=verbose"), None).expect_err("typo");
        assert!(err.to_string().contains("chibitempo=verbose"), "{err}");
        // RUST_LOG applies only without an explicit filter.
        let (filter, _) = log_filter(None, Some("warn")).expect("valid");
        assert_eq!(filter.to_string(), "warn");
        let (filter, warning) = log_filter(None, Some("x=verbose")).expect("fallback");
        assert_eq!(filter.to_string(), "info");
        assert!(warning.is_some_and(|w| w.contains("RUST_LOG")));
        let (filter, _) = log_filter(None, None).expect("default");
        assert_eq!(filter.to_string(), "info");
    }

    #[test]
    fn colors_only_on_a_terminal() {
        assert!(use_ansi(true, None));
        assert!(!use_ansi(false, None));
        assert!(!use_ansi(true, Some(std::ffi::OsStr::new("1"))));
        assert!(use_ansi(true, Some(std::ffi::OsStr::new(""))));
    }
}
