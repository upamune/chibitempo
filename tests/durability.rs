//! Crash / restart durability: state committed through the API survives an
//! abrupt stop (dropped engine, or the real server killed with SIGKILL), and
//! leases that expired while the server was down are re-queued one lease
//! period after start-up (the grace period in which a live worker can
//! reconnect), or at once with `--no-lease-grace`.

mod common;

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

/// Identifiers of the state created before the "crash".
struct Seeded {
    pending: String,
    leased: String,
    completed: String,
    suspended: String,
    suspended_wake_at: Value,
    schedule_next_fire_at: Value,
}

/// Verifies the seeded state after a restart on the same database file,
/// opened at `restarted_at` (epoch ms) with the lease grace (the default).
async fn verify_after_restart(app: &TestApp, s: &Seeded, restarted_at: i64) {
    // Plain state survived.
    let pending = app.run(&s.pending).await;
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["input"], json!({"n": 1}));
    let completed = app.run(&s.completed).await;
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["output"], json!({"done": true}));
    let suspended = app.run(&s.suspended).await;
    assert_eq!(suspended["status"], "suspended");
    assert_eq!(suspended["wake_at"], s.suspended_wake_at);
    assert_eq!(
        step(&app.steps(&s.suspended).await, "nap")["status"],
        "waiting"
    );
    let sched = app.get("/v1/schedules/nightly").await;
    sched.assert_status(StatusCode::OK);
    assert_eq!(sched.json()["next_fire_at"], s.schedule_next_fire_at);
    // Idempotency keys are durable.
    let again = app
        .post(
            "/v1/runs",
            json!({ "workflow": "w", "idempotency_key": "seed-pending" }),
        )
        .await;
    again.assert_status(StatusCode::OK);
    assert_eq!(id_of(&again.json()["run"]), s.pending);

    // The run whose lease expired during the downtime keeps it for one more
    // lease period (1 s) from the restart: its worker may be alive and
    // reconnect. Then it is re-queued and resumes from its checkpoint.
    let leased = app.run(&s.leased).await;
    if leased["status"] == "running" {
        assert!(ms(&leased["lease_expires_at"]) >= restarted_at + 1000);
    }
    let t = app
        .poll_run("leased", &s.leased, Duration::from_secs(10))
        .await;
    assert_eq!(t["run"]["attempt"], 2);
    let steps = t["steps"].as_array().expect("steps");
    assert_eq!(steps.len(), 1);
    assert_eq!(step(steps, "charge")["output"], json!({"receipt": "r-1"}));
    let events = app.events(&s.leased).await;
    assert_eq!(count_events(&events, "run.lease_expired"), 1);
    let expired = event(&events, "run.lease_expired");
    assert_eq!(expired["data"]["worker_id"], "doomed");
    assert_eq!(expired["data"]["consecutive"], 1);
    assert!(
        ms(&expired["at"]) >= restarted_at + 1000,
        "expired {} ms after the restart",
        ms(&expired["at"]) - restarted_at
    );
    app.complete_run(&s.leased, &lease_of(&t), json!("recovered"))
        .await
        .assert_status(StatusCode::OK);

    // The buffered signal is still there.
    let t = app.poll_run("w", &s.pending, Duration::from_secs(5)).await;
    let st = app
        .post(
            &format!("/v1/runs/{}/steps/wait-signal", s.pending),
            json!({ "lease_id": lease_of(&t), "key": "sig", "signal": "hello" }),
        )
        .await
        .json();
    assert_eq!(st["status"], "completed");
    assert_eq!(st["output"], "buffered");

    // New work still flows.
    let id = app.start_simple("fresh").await;
    let t = app.poll_one("fresh").await.expect("task");
    app.complete_run(&id, &lease_of(&t), json!(1))
        .await
        .assert_status(StatusCode::OK);
    assert_invariants(&app.db_path);
}

/// Creates the seeded state through any "HTTP-ish" caller.
async fn seed<F, Fut>(call: F) -> Seeded
where
    F: Fn(&'static str, String, Option<Value>) -> Fut,
    Fut: std::future::Future<Output = (StatusCode, Value)>,
{
    let post = |path: String, body: Value| call("POST", path, Some(body));
    let (st, v) = post(
        "/v1/runs".into(),
        json!({ "workflow": "w", "input": {"n": 1}, "idempotency_key": "seed-pending" }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let pending = id_of(&v["run"]);
    let (st, _) = post(
        format!("/v1/runs/{pending}/signals"),
        json!({ "name": "hello", "payload": "buffered" }),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);

    // Leased with a 1 s lease; one step checkpointed; then the worker "dies".
    let (_, v) = post("/v1/runs".into(), json!({ "workflow": "leased" })).await;
    let leased = id_of(&v["run"]);
    let (st, v) = post(
        "/v1/worker/poll".into(),
        json!({ "worker_id": "doomed", "workflows": [{ "name": "leased" }], "wait_ms": 0, "lease_ms": 1000 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let lease = lease_of(&v["tasks"][0]);
    let (st, _) = post(
        format!("/v1/runs/{leased}/steps/complete"),
        json!({ "lease_id": lease, "key": "charge", "output": {"receipt": "r-1"} }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Completed.
    let (_, v) = post("/v1/runs".into(), json!({ "workflow": "quick" })).await;
    let completed = id_of(&v["run"]);
    let (_, v) = post(
        "/v1/worker/poll".into(),
        json!({ "worker_id": "ok", "workflows": [{ "name": "quick" }], "wait_ms": 0 }),
    )
    .await;
    let lease = lease_of(&v["tasks"][0]);
    let (st, _) = post(
        format!("/v1/runs/{completed}/complete"),
        json!({ "lease_id": lease, "output": {"done": true} }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Suspended on a long sleep.
    let (_, v) = post("/v1/runs".into(), json!({ "workflow": "sleepy" })).await;
    let suspended = id_of(&v["run"]);
    let (_, v) = post(
        "/v1/worker/poll".into(),
        json!({ "worker_id": "ok", "workflows": [{ "name": "sleepy" }], "wait_ms": 0 }),
    )
    .await;
    let lease = lease_of(&v["tasks"][0]);
    let (st, _) = post(
        format!("/v1/runs/{suspended}/steps/sleep"),
        json!({ "lease_id": lease, "key": "nap", "duration_ms": 3_600_000 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = post(
        format!("/v1/runs/{suspended}/suspend"),
        json!({ "lease_id": lease }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let suspended_wake_at = v["wake_at"].clone();

    let (st, v) = call(
        "PUT",
        "/v1/schedules/nightly".into(),
        Some(json!({ "cron": "0 3 * * *", "workflow": "backup" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    Seeded {
        pending,
        leased,
        completed,
        suspended,
        suspended_wake_at,
        schedule_next_fire_at: v["next_fire_at"].clone(),
    }
}

/// In-process crash: the engine is dropped together with its runtime without
/// `shutdown()`, then the same file is reopened.
#[test]
fn state_survives_an_engine_dropped_without_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("crash.db");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let seeded = rt.block_on(async {
        let app = TestApp::open_at(&db, AppOptions::default()).await;
        let seeded = seed(|method, path, body| {
            let app = &app;
            async move {
                let r = app.call(method.parse().expect("method"), &path, body).await;
                let v = if r.body.is_empty() {
                    Value::Null
                } else {
                    r.json()
                };
                (r.status, v)
            }
        })
        .await;
        drop(app);
        seeded
    });
    // Tear down every task of the first "process".
    rt.shutdown_timeout(Duration::from_secs(5));

    // Let the 1 s lease expire while "down".
    std::thread::sleep(Duration::from_millis(1200));

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let restarted_at = now_ms();
        let app = TestApp::open_at(&db, AppOptions::default()).await;
        verify_after_restart(&app, &seeded, restarted_at).await;
        app.engine.shutdown().await;
    });
}

/// With `--no-lease-grace` a lease that ran out during the downtime is
/// expired by the first timer pass after start-up, as before the grace
/// period existed.
#[test]
fn without_the_lease_grace_expired_leases_are_requeued_at_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("strict.db");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let id = rt.block_on(async {
        let app = TestApp::open_at(&db, AppOptions::default()).await;
        let id = app.start_simple("leased").await;
        app.poll_with(&["leased"], json!({ "lease_ms": 1000 }))
            .await
            .pop()
            .expect("task");
        drop(app);
        id
    });
    rt.shutdown_timeout(Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(1200));

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let restarted_at = now_ms();
        let opts = AppOptions {
            lease_grace: false,
            ..AppOptions::default()
        };
        let app = TestApp::open_at(&db, opts).await;
        let t = app.poll_run("leased", &id, Duration::from_secs(10)).await;
        assert_eq!(t["run"]["attempt"], 2);
        let events = app.events(&id).await;
        let expired = event(&events, "run.lease_expired");
        assert!(
            ms(&expired["at"]) < restarted_at + 1000,
            "expired {} ms after the restart",
            ms(&expired["at"]) - restarted_at
        );
        app.engine.shutdown().await;
    });
}

/// Schedules that came due while the server was down fire once on start-up
/// when within their catch-up window (DESIGN §4.5). Windows below one minute
/// act as one minute, so a short outage never loses an occurrence even with
/// `catchup_window_ms: 0`; skipping after longer downtime is covered with a
/// manual clock by the engine tests.
#[test]
fn missed_schedule_firings_are_caught_up_within_the_window() {
    use chrono::{Timelike as _, Utc};

    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("sched.db");
    // A daily occurrence ~2 s from now (whole second).
    let target = Utc::now() + chrono::Duration::milliseconds(2_500);
    let target = target.with_nanosecond(0).expect("valid time");
    let cron = format!(
        "{} {} {} * * *",
        target.second(),
        target.minute(),
        target.hour()
    );

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let app = TestApp::open_at(&db, AppOptions::default()).await;
        for (id, window) in [("catchup", 60_000), ("no-catchup", 0)] {
            let r = app
                .put(
                    &format!("/v1/schedules/{id}"),
                    json!({ "cron": cron, "workflow": id, "catchup_window_ms": window }),
                )
                .await;
            r.assert_status(StatusCode::CREATED);
            assert_eq!(ms(&r.json()["next_fire_at"]), target.timestamp_millis());
        }
    });
    // "Crash" before the occurrence.
    rt.shutdown_timeout(Duration::from_secs(5));
    let wait = target.timestamp_millis() + 1_600 - now_ms();
    std::thread::sleep(Duration::from_millis(u64::try_from(wait).unwrap_or(0)));

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let app = TestApp::open_at(&db, AppOptions::default()).await;
        // A worker re-declaring the unchanged schedule on start must not skip it.
        app.put(
            "/v1/schedules/catchup",
            json!({ "cron": cron, "workflow": "catchup", "catchup_window_ms": 60_000 }),
        )
        .await
        .assert_status(StatusCode::OK);
        let run = app
            .eventually(Duration::from_secs(10), "the caught-up firing", || async {
                let list = app.get("/v1/runs?schedule_id=catchup").await.json();
                list["items"].as_array().and_then(|a| a.first().cloned())
            })
            .await;
        let full = app.run(&id_of(&run)).await;
        assert_eq!(
            full["idempotency_key"],
            format!("schedule:catchup:{}", target.timestamp_millis())
        );
        let s = app.get("/v1/schedules/catchup").await.json();
        assert_eq!(ms(&s["last_fire_at"]), target.timestamp_millis());
        assert_eq!(
            ms(&s["next_fire_at"]),
            target.timestamp_millis() + 86_400_000
        );

        let fired = app
            .eventually(Duration::from_secs(10), "the late firing", || async {
                let s = app.get("/v1/schedules/no-catchup").await.json();
                (ms(&s["next_fire_at"]) > now_ms()).then_some(s)
            })
            .await;
        assert_eq!(ms(&fired["last_fire_at"]), target.timestamp_millis());
        assert_eq!(
            ms(&fired["next_fire_at"]),
            target.timestamp_millis() + 86_400_000
        );
        assert_eq!(app.metrics.schedule_skips.get(), 0);
        // Exactly one run per occurrence.
        for id in ["catchup", "no-catchup"] {
            let list = app.get(&format!("/v1/runs?schedule_id={id}")).await.json();
            assert_eq!(list["items"].as_array().expect("items").len(), 1, "{id}");
        }
        app.engine.shutdown().await;
    });
}

/// Retention deletes old terminal runs (with their history) on start-up and
/// leaves active runs alone (DESIGN §4.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_old_terminal_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("retention.db");
    let opts = || AppOptions {
        retention: Some(Duration::from_millis(500)),
        ..AppOptions::default()
    };
    let app = TestApp::open_at(&db, opts()).await;
    let active = app.start_simple("keep").await;
    let mut finished = Vec::new();
    for i in 0..5 {
        let id = app.start_simple("done").await;
        let t = app.poll_one("done").await.expect("task");
        app.complete_step(&id, &lease_of(&t), "s", json!(i))
            .await
            .assert_status(StatusCode::OK);
        app.complete_run(&id, &lease_of(&t), json!(i))
            .await
            .assert_status(StatusCode::OK);
        finished.push(id);
    }
    app.engine.shutdown().await;
    drop(app);
    tokio::time::sleep(Duration::from_millis(700)).await;

    // The first timer pass after start-up runs the retention sweep.
    let app = TestApp::open_at(&db, opts()).await;
    app.eventually(Duration::from_secs(5), "the retention sweep", || async {
        (app.metrics.runs_purged.get() == 5).then_some(())
    })
    .await;
    for id in &finished {
        app.get(&format!("/v1/runs/{id}"))
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
        app.get(&format!("/v1/runs/{id}/events"))
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
    }
    assert_eq!(app.run(&active).await["status"], "pending");
    let conn = rusqlite::Connection::open(&db).expect("open");
    let orphans: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM steps) + (SELECT COUNT(*) FROM events \
             WHERE run_id NOT IN (SELECT id FROM runs))",
            [],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(orphans, 0, "steps and events are deleted with their runs");
    assert_invariants(&db);
    app.engine.shutdown().await;
}

/// The invariant checker used throughout the tests is not vacuous.
#[tokio::test]
async fn invariant_checker_detects_a_corrupted_run() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    assert_invariants(&app.db_path);
    let conn = rusqlite::Connection::open(&app.db_path).expect("open");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    // A pending run that is not claimable breaks the runs table invariant.
    conn.execute("UPDATE runs SET wake_at = NULL WHERE id = ?1", [&id])
        .expect("corrupt");
    let db = app.db_path.clone();
    let result = std::panic::catch_unwind(move || assert_invariants(&db));
    assert!(result.is_err(), "the corruption was not detected");
}

/// Graceful shutdown followed by a reopen keeps everything, and the online
/// backup is a consistent, openable copy.
#[tokio::test]
async fn graceful_restart_and_backup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("graceful.db");
    let app = TestApp::open_at(&db, AppOptions::default()).await;
    let mut ids = Vec::new();
    for i in 0..20 {
        ids.push(id_of(
            &app.start(json!({ "workflow": "w", "input": i })).await,
        ));
    }
    let backup = dir.path().join("backup.db");
    chibitempo::server::backup(&db, &backup).expect("backup while running");
    assert!(
        chibitempo::server::backup(&db, &backup).is_err(),
        "never overwrites"
    );
    app.engine.shutdown().await;
    drop(app);

    for path in [&db, &backup] {
        let app = TestApp::open_at(path, AppOptions::default()).await;
        let list = app.get("/v1/runs?limit=500").await.json();
        let got: Vec<String> = list["items"]
            .as_array()
            .expect("items")
            .iter()
            .rev()
            .map(id_of)
            .collect();
        assert_eq!(got, ids, "{}", path.display());
        assert_eq!(app.run(&ids[7]).await["input"], 7);
        app.engine.shutdown().await;
    }
}

// ----- real process, SIGKILL -------------------------------------------------------------

struct Server {
    child: Child,
    addr: String,
}

impl Server {
    fn spawn(db: &Path) -> Server {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("addr").port()
        };
        let addr = format!("127.0.0.1:{port}");
        let child = Command::new(env!("CARGO_BIN_EXE_chibitempo"))
            .args(["serve", "--listen", &addr, "--log", "warn", "--db"])
            .arg(db)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn server");
        Server { child, addr }
    }

    async fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok((StatusCode::OK, _)) = self.http("GET", "/readyz", None).await {
                return;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("server exited early: {status}");
            }
            assert!(Instant::now() < deadline, "server did not become ready");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Minimal HTTP/1.1 client (one request per connection, blocking I/O on
    /// the blocking pool).
    async fn http(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> std::io::Result<(StatusCode, Vec<u8>)> {
        let addr = self.addr.clone();
        let payload = body.map(|b| serde_json::to_vec(b).expect("json"));
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(p) = &payload {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                p.len()
            ));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend(payload.unwrap_or_default());
        let buf = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut stream = std::net::TcpStream::connect(&addr)?;
            stream.set_read_timeout(Some(Duration::from_secs(30)))?;
            stream.write_all(&bytes)?;
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf)?;
            Ok(buf)
        })
        .await
        .map_err(std::io::Error::other)??;
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| std::io::Error::other("no header terminator"))?;
        let head = String::from_utf8_lossy(&buf[..split]).into_owned();
        assert!(
            !head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked"),
            "unexpected chunked response"
        );
        let code: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| std::io::Error::other("bad status line"))?;
        let status = StatusCode::from_u16(code).map_err(std::io::Error::other)?;
        Ok((status, buf[split + 4..].to_vec()))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_survives_sigkill_of_the_server_process() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("killed.db");
    let mut server = Server::spawn(&db);
    server.wait_ready().await;

    let seeded = seed(|method, path, body| {
        let server = &server;
        async move {
            let (status, bytes) = server
                .http(method, &path, body.as_ref())
                .await
                .expect("http request");
            let v = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).expect("json response")
            };
            (status, v)
        }
    })
    .await;

    // SIGKILL: no graceful shutdown, no checkpoint.
    server.child.kill().expect("kill");
    let status = server.child.wait().expect("wait");
    assert!(!status.success());
    drop(server);

    std::thread::sleep(Duration::from_millis(1200));
    let restarted_at = now_ms();
    let app = TestApp::open_at(&db, AppOptions::default()).await;
    verify_after_restart(&app, &seeded, restarted_at).await;
    app.engine.shutdown().await;

    // The real server also starts on the recovered file and shuts down
    // gracefully on SIGTERM, checkpointing the WAL away.
    let mut server = Server::spawn(&db);
    server.wait_ready().await;
    let (status, body) = server
        .http("GET", &format!("/v1/runs/{}", seeded.leased), None)
        .await
        .expect("get");
    assert_eq!(status, StatusCode::OK);
    let run: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(run["status"], "completed");
    let pid = server.child.id().to_string();
    let killed = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("kill -TERM");
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(20);
    let exit = loop {
        if let Some(s) = server.child.try_wait().expect("try_wait") {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "server did not exit after SIGTERM"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(exit.success(), "graceful exit: {exit}");
    let wal = dir.path().join("killed.db-wal");
    let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal_len, 0, "WAL checkpointed on graceful shutdown");
}

fn cli(args: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_chibitempo"))
        .args(args)
        .output()
        .expect("run chibitempo")
}

async fn start_runs(server: &Server, n: usize) {
    for _ in 0..n {
        let (status, _) = server
            .http("POST", "/v1/runs", Some(&json!({ "workflow": "w" })))
            .await
            .expect("start");
        assert_eq!(status, StatusCode::CREATED);
    }
}

async fn pending_runs(server: &Server) -> i64 {
    let (status, body) = server.http("GET", "/v1/stats", None).await.expect("stats");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let stats: Value = serde_json::from_slice(&body).expect("json");
    stats["runs"]["pending"].as_i64().expect("count")
}

/// Restoring after a crash: copying the backup over the database by hand
/// would let SQLite replay the stale WAL onto it (corruption); `restore`
/// removes it, and refuses to run while a server uses the database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_after_a_crash_ignores_the_stale_wal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("r.db");
    let backup = dir.path().join("r-backup.db");
    let mut server = Server::spawn(&db);
    server.wait_ready().await;
    start_runs(&server, 30).await;
    let out = cli(&[
        "backup".as_ref(),
        "--db".as_ref(),
        db.as_os_str(),
        backup.as_os_str(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    start_runs(&server, 30).await;

    // A second server, and a restore, refuse a database in use.
    let out = cli(&[
        "restore".as_ref(),
        "--db".as_ref(),
        db.as_os_str(),
        backup.as_os_str(),
    ]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("in use"),
        "{out:?}"
    );
    let mut second = Server::spawn(&db);
    let exit = second.child.wait().expect("wait");
    assert!(!exit.success(), "a second server must not start");

    server.child.kill().expect("kill");
    server.child.wait().expect("wait");
    drop(server);
    let wal = dir.path().join("r.db-wal");
    assert!(
        std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0),
        "stale WAL left behind"
    );

    let out = cli(&[
        "restore".as_ref(),
        "--db".as_ref(),
        db.as_os_str(),
        backup.as_os_str(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!wal.exists());

    let mut server = Server::spawn(&db);
    server.wait_ready().await;
    assert_eq!(pending_runs(&server).await, 30, "the backup's state");
    start_runs(&server, 1).await;
    drop(server);
    assert_invariants(&db);
    let conn = rusqlite::Connection::open(&db).expect("open");
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .expect("integrity check");
    assert_eq!(check, "ok");
    // The replaced database was kept, complete.
    let kept = rusqlite::Connection::open(dir.path().join("r.db.pre-restore")).expect("open");
    let n: i64 = kept
        .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
        .expect("count");
    assert_eq!(n, 60);

    // A damaged backup is refused before anything is touched.
    let garbage = dir.path().join("garbage.db");
    std::fs::write(&garbage, b"not a database").expect("write");
    let out = cli(&[
        "restore".as_ref(),
        "--db".as_ref(),
        db.as_os_str(),
        garbage.as_os_str(),
    ]);
    assert!(!out.status.success());
    assert!(db.exists());
}
