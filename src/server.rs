//! Process entry points: `serve` and `backup`.

use std::io::{Read as _, Write as _};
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

pub fn init_logging(format: LogFormat, filter: &str) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(filter))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    match format {
        LogFormat::Text => builder.init(),
        LogFormat::Json => builder.json().flatten_event(true).init(),
    }
}

/// Runs the server until SIGINT / SIGTERM.
pub async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    let http_cfg = args.http_config()?;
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
            "listening on a non-loopback address without --auth-token; anyone who can reach this port controls the server"
        );
    }

    let (drain_tx, drain_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_engine = engine.clone();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown_signal().await;
        info!("shutting down: draining in-flight requests");
        // Release long-polls so graceful shutdown does not wait for them.
        shutdown_engine.initiate_shutdown();
        let _ = drain_tx.send(());
    });

    let server = tokio::spawn(async move { server.await });
    let mut server = server;
    tokio::select! {
        res = &mut server => { res??; }
        _ = drain_rx => {
            match tokio::time::timeout(HTTP_DRAIN_TIMEOUT, &mut server).await {
                Ok(res) => { res??; }
                Err(_) => { warn!("in-flight requests did not finish in time; closing anyway"); server.abort(); }
            }
        }
    }

    engine.shutdown().await;
    info!("shutdown complete");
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
