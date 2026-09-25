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
    let fd_limit = raise_fd_limit();
    let max_connections = effective_max_connections(args.max_connections as usize, fd_limit);
    if max_connections < args.max_connections as usize {
        warn!(
            requested = args.max_connections,
            max_connections,
            open_file_limit = fd_limit,
            "--max-connections exceeds what the open file limit allows; lowered"
        );
    }
    let options = http::serve::ServeOptions {
        max_connections,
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

/// File descriptors kept free for the database files, the listener and the
/// runtime when `--max-connections` is limited by the open file limit.
const RESERVED_FDS: u64 = 64;

/// Raises the soft open file limit (`RLIMIT_NOFILE`) to the hard limit, so
/// that the connection limit, not the often small default soft limit, bounds
/// the sockets. Returns the effective soft limit, `None` if it is unknown.
#[cfg(target_os = "linux")]
fn raise_fd_limit() -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` only writes to the valid `rlimit` it is given.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        warn!(error = %std::io::Error::last_os_error(), "reading the open file limit failed");
        return None;
    }
    if limit.rlim_cur < limit.rlim_max {
        let raised = libc::rlimit {
            rlim_cur: limit.rlim_max,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: `setrlimit` only reads the valid `rlimit` it is given.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            limit.rlim_cur = limit.rlim_max;
        } else {
            warn!(error = %std::io::Error::last_os_error(), "raising the open file limit failed");
        }
    }
    tracing::debug!(
        soft = limit.rlim_cur,
        hard = limit.rlim_max,
        "open file limit"
    );
    Some(limit.rlim_cur)
}

#[cfg(not(target_os = "linux"))]
fn raise_fd_limit() -> Option<u64> {
    None
}

/// `--max-connections`, lowered to leave [`RESERVED_FDS`] of the open file
/// limit for everything else (at least one connection).
fn effective_max_connections(requested: usize, fd_limit: Option<u64>) -> usize {
    match fd_limit {
        Some(limit) => {
            let cap = usize::try_from(limit.saturating_sub(RESERVED_FDS)).unwrap_or(usize::MAX);
            requested.min(cap.max(1))
        }
        None => requested,
    }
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

/// Replaces `db` with the backup file `backup` (see `chibitempo restore`).
/// Returns where the previous database was kept, if there was one.
///
/// Copying a backup over the database by hand is unsafe: after a crash the
/// old `-wal` file is still there and SQLite replays its frames onto the
/// restored file on the next open, corrupting it; and a file copied in by
/// root is not writable by the (dynamic or container) user the server runs
/// as.
pub fn restore(backup: &Path, db: &Path) -> anyhow::Result<Option<std::path::PathBuf>> {
    use std::os::unix::fs::MetadataExt as _;

    // 1. The backup must be a complete, known database.
    {
        let conn = rusqlite::Connection::open_with_flags(
            backup,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening backup {}", backup.display()))?;
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .with_context(|| format!("checking backup {}", backup.display()))?;
        anyhow::ensure!(
            check == "ok",
            "backup {} is damaged: {check}",
            backup.display()
        );
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            (1..=crate::db::SCHEMA_VERSION).contains(&version),
            "{} is not a chibitempo database of a supported version (schema {version})",
            backup.display()
        );
    }

    // 2. No server may be using the database; hold its lock until done.
    let existing = std::fs::metadata(db).ok();
    let _lock = crate::db::lock_database(db)
        .with_context(|| "stop the server before restoring".to_owned())?;
    let dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    // 3. Copy to a temporary file next to the database, durable before use.
    let mut tmp_name = db.as_os_str().to_owned();
    tmp_name.push(".restore-tmp");
    let tmp = std::path::PathBuf::from(tmp_name);
    std::fs::copy(backup, &tmp).with_context(|| format!("copying to {}", tmp.display()))?;
    let (uid, gid, mode) = match &existing {
        Some(m) if m.len() > 0 => (m.uid(), m.gid(), m.mode() & 0o7777),
        _ => {
            let d = std::fs::metadata(dir)?;
            (d.uid(), d.gid(), 0o600)
        }
    };
    let copied = std::fs::metadata(&tmp)?;
    if (copied.uid(), copied.gid()) != (uid, gid) {
        std::os::unix::fs::chown(&tmp, Some(uid), Some(gid)).with_context(|| {
            format!(
                "giving {} to uid {uid} / gid {gid} (the owner of the database; run as root)",
                tmp.display()
            )
        })?;
    }
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    std::fs::File::open(&tmp)?.sync_all()?;

    // 4. Keep the old database (after folding in its WAL, so the kept copy is
    //    complete), drop stale WAL / shared-memory files, swap in the copy.
    let mut kept = None;
    if existing.as_ref().is_some_and(|m| m.len() > 0) {
        let conn = rusqlite::Connection::open(db)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        // Best effort: a damaged database cannot be checkpointed.
        if let Err(e) = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())) {
            warn!(error = %e, "could not checkpoint the database being replaced");
        }
        drop(conn);
        let mut name = db.as_os_str().to_owned();
        name.push(".pre-restore");
        let dest = std::path::PathBuf::from(name);
        std::fs::rename(db, &dest)?;
        kept = Some(dest);
    }
    for suffix in ["-wal", "-shm"] {
        let mut name = db.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::remove_file(std::path::PathBuf::from(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    std::fs::rename(&tmp, db)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(kept)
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
    fn connections_fit_into_the_open_file_limit() {
        assert_eq!(effective_max_connections(256, None), 256);
        assert_eq!(effective_max_connections(256, Some(1024)), 256);
        assert_eq!(effective_max_connections(2048, Some(1024)), 960);
        assert_eq!(effective_max_connections(256, Some(64)), 1);
        assert_eq!(effective_max_connections(256, Some(u64::MAX)), 256);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raises_the_soft_open_file_limit_to_the_hard_limit() {
        let soft = raise_fd_limit().expect("limit");
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: as in `raise_fd_limit`.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        assert_eq!(soft, limit.rlim_cur);
        assert_eq!(limit.rlim_cur, limit.rlim_max);
    }

    #[test]
    fn colors_only_on_a_terminal() {
        assert!(use_ansi(true, None));
        assert!(!use_ansi(false, None));
        assert!(!use_ansi(true, Some(std::ffi::OsStr::new("1"))));
        assert!(use_ansi(true, Some(std::ffi::OsStr::new(""))));
    }
}
