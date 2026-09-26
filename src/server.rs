//! Process entry points: `serve`, `server start-dev`, `healthcheck`, `backup`
//! and `restore`.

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

/// Time a response may make no progress because the client does not read
/// it; then the connection is closed (it would hold its slot forever).
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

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
    serve_with(args, |_| {}).await
}

/// Runs the server until SIGINT / SIGTERM; `ready` is called with the
/// address the server listens on once it accepts connections.
pub async fn serve_with(args: ServeArgs, ready: impl FnOnce(SocketAddr)) -> anyhow::Result<()> {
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
    let local = listener.local_addr().unwrap_or(args.listen);
    info!(
        listen = %local,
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
    ready(local);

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
        write_timeout: WRITE_TIMEOUT,
        drain_timeout: HTTP_DRAIN_TIMEOUT,
    };
    if !http::serve::serve(listener, app, options, shutdown).await {
        warn!("in-flight requests did not finish in time; closing anyway");
    }

    engine.shutdown().await;
    info!("shutdown complete");
    Ok(())
}

/// `chibitempo server start-dev`: a server for development on loopback with
/// the dashboard, on a temporary database (deleted on exit) unless `--db` is
/// given. Every other setting comes from `serve`'s defaults and `CHIBITEMPO_*`
/// variables (so `CHIBITEMPO_AUTH_TOKEN` still enables authentication).
pub fn start_dev(dev: &crate::cli::StartDevArgs) -> anyhow::Result<()> {
    use clap::{Args as _, FromArgMatches as _};
    use std::os::unix::fs::DirBuilderExt as _;

    let (db, temp_dir) = match &dev.db {
        Some(path) => (path.clone(), None),
        None => {
            let dir = std::env::temp_dir()
                .join(format!("chibitempo-dev-{}", uuid::Uuid::new_v4().simple()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("creating {}", dir.display()))?;
            (dir.join("dev.db"), Some(dir))
        }
    };
    let mut argv = vec![
        "serve".to_owned(),
        "--listen".to_owned(),
        SocketAddr::new(dev.ip, dev.port).to_string(),
        "--db".to_owned(),
        db.display().to_string(),
        "--log".to_owned(),
        dev.log.clone(),
    ];
    if dev.headless {
        argv.push("--no-ui".to_owned());
    }
    let result = (|| {
        let matches =
            ServeArgs::augment_args(clap::Command::new("serve")).try_get_matches_from(argv)?;
        let args = ServeArgs::from_arg_matches(&matches)?;
        init_logging(args.log_format, args.log.as_deref())?;
        let has_token = args.auth_token.is_some() || args.auth_token_file.is_some();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(args.threads as usize)
            .thread_name("chibitempo")
            .enable_all()
            .build()?;
        let db_note = if temp_dir.is_some() {
            format!(
                "{} (temporary, deleted on exit; keep data with --db)",
                db.display()
            )
        } else {
            db.display().to_string()
        };
        let headless = dev.headless;
        runtime.block_on(serve_with(args, move |addr| {
            print!("{}", dev_banner(addr, headless, &db_note, has_token));
            let _ = std::io::stdout().flush();
        }))
    })();
    if let Some(dir) = temp_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

/// What `server start-dev` prints once it listens.
fn dev_banner(addr: SocketAddr, headless: bool, db: &str, has_token: bool) -> String {
    let url = format!("http://{addr}");
    let mut s = format!(
        "chibitempo {} development server\n  API        {url}\n",
        env!("CARGO_PKG_VERSION")
    );
    if !headless {
        s.push_str(&format!("  Dashboard  {url}/\n"));
    }
    s.push_str(&format!("  Database   {db}\n"));
    s.push_str(&format!(
        "  Auth       {}\n\n",
        if has_token {
            "token required (CHIBITEMPO_AUTH_TOKEN / CHIBITEMPO_AUTH_TOKEN_FILE)"
        } else if addr.ip().is_loopback() {
            "none (loopback only)"
        } else {
            // Only with --insecure-no-auth (see `check_exposure`).
            "none (NOT loopback: anyone who can reach this port controls the server)"
        }
    ));
    if url != crate::cli::client::DEFAULT_URL {
        s.push_str(&format!("  export CHIBITEMPO_URL={url}\n"));
    }
    s.push_str("  chibitempo run start -w hello -i '{\"name\":\"world\"}'\n");
    s.push_str("  chibitempo guide\n\nPress Ctrl+C to stop.\n");
    s
}

/// File descriptors kept free for the database files, the listener and the
/// runtime when `--max-connections` is limited by the open file limit.
const RESERVED_FDS: u64 = 64;

/// Raises the soft open file limit (`RLIMIT_NOFILE`) to the hard limit, so
/// that the connection limit, not the often small default soft limit, bounds
/// the sockets. Returns the effective soft limit, `None` if it is unknown.
#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "getrlimit/setrlimit have no safe std wrapper")]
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
///
/// The copy holds every payload of the database, so it is created
/// readable by its owner only (whatever the umask), and never through an
/// existing file or symbolic link.
pub fn backup(db: &Path, dest: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;

    anyhow::ensure!(db.exists(), "database {} does not exist", db.display());
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(30))?;
    let dest_str = dest
        .to_str()
        .context("destination path must be valid UTF-8")?;
    // `VACUUM INTO` accepts an existing empty file and keeps its mode.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                anyhow::anyhow!("destination {} already exists", dest.display())
            }
            _ => anyhow::Error::new(e).context(format!("creating {}", dest.display())),
        })?;
    if let Err(e) = conn.execute("VACUUM INTO ?1", [dest_str]) {
        let _ = std::fs::remove_file(dest);
        return Err(anyhow::Error::new(e).context(format!("writing backup to {}", dest.display())));
    }
    Ok(())
}

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

/// Whether anything (a symbolic link included) exists at `path`.
fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Removes the file or symbolic link at `path`, if any (never what a link
/// points to).
fn remove_if_present(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("removing {}", path.display()))),
    }
}

/// How long `restore` waits for other connections before giving up.
const RESTORE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Replaces `db` with the backup file `backup` (see `chibitempo restore`).
/// Returns where the previous database was kept, if there was one.
///
/// Copying a backup over the database by hand is unsafe: after a crash the
/// old `-wal` file is still there and SQLite replays its frames onto the
/// restored file on the next open, corrupting it; and a file copied in by
/// root is not writable by the (dynamic or container) user the server runs
/// as.
///
/// Restore typically runs as root in a directory the service user can
/// write to, so it never follows a symbolic link there: `db` must not be
/// one, the temporary copy is created exclusively (`O_EXCL`), and owner and
/// mode are set on the open file.
pub fn restore(backup: &Path, db: &Path) -> anyhow::Result<Option<std::path::PathBuf>> {
    restore_with(backup, db, RESTORE_BUSY_TIMEOUT)
}

fn restore_with(
    backup: &Path,
    db: &Path,
    busy_timeout: Duration,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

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

    // 2. No server may be using the database; hold its lock until done. The
    //    database is opened without following a symbolic link.
    let existing = match std::fs::symlink_metadata(db) {
        Ok(m) if m.file_type().is_symlink() => anyhow::bail!(
            "{} is a symbolic link; pass the path of the database file itself",
            db.display()
        ),
        Ok(m) => {
            anyhow::ensure!(m.is_file(), "{} is not a regular file", db.display());
            Some(m)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow::Error::new(e).context(format!("inspecting {}", db.display()))),
    };
    let dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(existing.is_none())
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(db)
        .with_context(|| format!("opening {}", db.display()))?;
    let _lock = crate::db::lock_file(lock_file, db)
        .with_context(|| "stop the server before restoring".to_owned())?;

    let keep = existing.as_ref().is_some_and(|m| m.len() > 0);
    let kept = with_suffix(db, ".pre-restore");
    let kept_wal = with_suffix(db, ".pre-restore-wal");
    let wal = with_suffix(db, "-wal");
    if keep {
        // Never replace an earlier kept copy: after a mistaken restore it
        // is the only copy of the original data.
        for path in [&kept, &kept_wal, &with_suffix(db, ".pre-restore-shm")] {
            anyhow::ensure!(
                !occupied(path),
                "{} already exists (kept by an earlier restore); move it away first",
                path.display()
            );
        }

        // 3. Fold the WAL into the database so the kept copy is complete. A
        //    connection of another process (a `sqlite3` shell, a running
        //    `chibitempo backup`) blocks that; it could also still write.
        let conn = rusqlite::Connection::open_with_flags(
            db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(busy_timeout)?;
        match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            r.get::<_, i64>(0)
        }) {
            Ok(0) => {}
            Ok(_) => anyhow::bail!(
                "{} is open in another process (a sqlite3 shell or a running backup?); \
                 close it and retry",
                db.display()
            ),
            // A damaged database cannot be checkpointed; its WAL is kept
            // next to it below.
            Err(e) => warn!(error = %e, "could not checkpoint the database being replaced"),
        }
    }

    // 4. Copy the backup to a new temporary file next to the database,
    //    durable before use.
    let tmp = with_suffix(db, ".restore-tmp");
    remove_if_present(&tmp)?; // left by an interrupted restore
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let copied = (|| -> anyhow::Result<()> {
        std::io::copy(&mut std::fs::File::open(backup)?, &mut out)?;
        let (uid, gid, mode) = match &existing {
            Some(m) if m.len() > 0 => (m.uid(), m.gid(), m.mode() & 0o7777),
            _ => {
                let d = std::fs::metadata(dir)?;
                (d.uid(), d.gid(), 0o600)
            }
        };
        let created = out.metadata()?;
        if (created.uid(), created.gid()) != (uid, gid) {
            std::os::unix::fs::fchown(&out, Some(uid), Some(gid)).with_context(|| {
                format!(
                    "giving {} to uid {uid} / gid {gid} (the owner of the database; run as root)",
                    tmp.display()
                )
            })?;
        }
        out.set_permissions(std::fs::Permissions::from_mode(mode))?;
        out.sync_all()?;
        Ok(())
    })();
    drop(out);
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.context(format!("copying {} to {}", backup.display(), tmp.display())));
    }

    // 5. Keep the old database (with what is left of its WAL, under the name
    //    SQLite looks for), drop stale WAL / shared-memory files, swap in the
    //    copy.
    if keep {
        std::fs::rename(db, &kept)?;
        if std::fs::symlink_metadata(&wal).is_ok_and(|m| m.is_file() && m.len() > 0) {
            std::fs::rename(&wal, &kept_wal)?;
        }
    }
    remove_if_present(&wal)?;
    remove_if_present(&with_suffix(db, "-shm"))?;
    std::fs::rename(&tmp, db)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(keep.then_some(kept))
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
    fn the_dev_banner_tells_who_can_reach_an_unauthenticated_server() {
        let auth = |addr: &str, has_token: bool| {
            let banner = dev_banner(addr.parse().expect("addr"), true, "dev.db", has_token);
            let line = banner
                .lines()
                .find(|l| l.contains("Auth"))
                .expect("auth line");
            line.to_owned()
        };
        for addr in ["127.0.0.1:7777", "[::1]:7777"] {
            assert!(
                auth(addr, false).ends_with("none (loopback only)"),
                "{addr}"
            );
        }
        for addr in ["0.0.0.0:7777", "[::]:7777", "192.168.1.5:7777"] {
            let line = auth(addr, false);
            assert!(!line.contains("loopback only"), "{addr}: {line}");
            assert!(line.contains("NOT loopback"), "{addr}: {line}");
        }
        assert!(auth("0.0.0.0:7777", true).contains("token required"));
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
    #[expect(unsafe_code, reason = "reads the limit back with getrlimit")]
    fn raises_the_soft_open_file_limit_to_the_hard_limit() {
        let soft = raise_fd_limit().expect("limit");
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: as in `raise_fd_limit`.
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert_eq!(rc, 0);
        assert_eq!(soft, limit.rlim_cur);
        assert_eq!(limit.rlim_cur, limit.rlim_max);
    }

    /// A small database that passes restore's checks, holding `rows` rows.
    fn database(path: &Path, rows: i64) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(path).expect("open");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; \
             PRAGMA user_version = 1; CREATE TABLE t (n INTEGER);",
        )
        .expect("schema");
        for n in 0..rows {
            conn.execute("INSERT INTO t VALUES (?1)", [n])
                .expect("insert");
        }
        conn
    }

    fn rows(path: &Path) -> i64 {
        rusqlite::Connection::open(path)
            .expect("open")
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .expect("count")
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn restore_never_follows_a_planted_temporary_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (db, bk) = (dir.path().join("live.db"), dir.path().join("bk.db"));
        drop(database(&db, 3));
        drop(database(&bk, 1));
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"precious").expect("write");
        std::os::unix::fs::symlink(&victim, dir.path().join("live.db.restore-tmp"))
            .expect("symlink");

        restore(&bk, &db).expect("restore");
        assert_eq!(std::fs::read(&victim).expect("read"), b"precious");
        assert!(!std::fs::symlink_metadata(&db).expect("db").is_symlink());
        assert_eq!(rows(&db), 1);
        assert_eq!(rows(&dir.path().join("live.db.pre-restore")), 3);
    }

    #[test]
    fn restore_refuses_a_symlinked_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (db, bk) = (dir.path().join("live.db"), dir.path().join("bk.db"));
        let real = dir.path().join("real.db");
        drop(database(&real, 3));
        drop(database(&bk, 1));
        std::os::unix::fs::symlink(&real, &db).expect("symlink");
        let err = restore(&bk, &db).expect_err("refused");
        assert!(err.to_string().contains("symbolic link"), "{err:#}");
        assert_eq!(rows(&real), 3);
    }

    #[test]
    fn a_second_restore_never_replaces_the_kept_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("live.db");
        let (a, b) = (dir.path().join("a.db"), dir.path().join("b.db"));
        drop(database(&db, 3));
        drop(database(&a, 1));
        drop(database(&b, 2));
        let kept = restore(&a, &db).expect("restore a").expect("kept");
        let err = restore(&b, &db).expect_err("refused");
        assert!(err.to_string().contains("move it away"), "{err:#}");
        assert_eq!(rows(&kept), 3, "the original data");
        assert_eq!(rows(&db), 1);
        std::fs::remove_file(&kept).expect("move away");
        restore(&b, &db).expect("restore b");
        assert_eq!(rows(&db), 2);
    }

    #[test]
    fn restore_refuses_while_another_connection_blocks_the_checkpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (db, bk) = (dir.path().join("live.db"), dir.path().join("bk.db"));
        drop(database(&bk, 1));
        let writer = database(&db, 3);
        let reader = rusqlite::Connection::open(&db).expect("open");
        reader.execute_batch("BEGIN").expect("begin");
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .expect("read");
        writer
            .execute("INSERT INTO t VALUES (99)", [])
            .expect("insert");

        let err = restore_with(&bk, &db, Duration::from_millis(50)).expect_err("refused");
        assert!(err.to_string().contains("another process"), "{err:#}");
        assert!(with_suffix(&db, "-wal").exists(), "the WAL is untouched");
        assert!(!with_suffix(&db, ".pre-restore").exists());
        drop(reader);
        drop(writer);
        assert_eq!(rows(&db), 4);
        restore(&bk, &db).expect("restore once closed");
        assert_eq!(rows(&with_suffix(&db, ".pre-restore")), 4, "complete copy");
    }

    #[test]
    fn backups_are_private_and_never_written_through_a_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("live.db");
        drop(database(&db, 3));
        let dest = dir.path().join("bk.db");
        backup(&db, &dest).expect("backup");
        assert_eq!(mode(&dest), 0o600);
        assert_eq!(rows(&dest), 3);

        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"").expect("write");
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        let err = backup(&db, &link).expect_err("refused");
        assert!(err.to_string().contains("already exists"), "{err:#}");
        assert_eq!(std::fs::read(&victim).expect("read"), b"");
    }

    #[test]
    fn colors_only_on_a_terminal() {
        assert!(use_ansi(true, None));
        assert!(!use_ansi(false, None));
        assert!(!use_ansi(true, Some(std::ffi::OsStr::new("1"))));
        assert!(use_ansi(true, Some(std::ffi::OsStr::new(""))));
    }
}
