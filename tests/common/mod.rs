//! Shared helpers for the black-box HTTP conformance tests.
//!
//! Every test drives the real axum router (`chibitempo::http::router`) through
//! `tower::ServiceExt::oneshot`, backed by a real engine on a temporary SQLite
//! database, and only looks at HTTP status codes, headers and JSON bodies.

#![allow(dead_code)] // Not every test binary uses every helper.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt as _;

use chibitempo::engine::{Engine, EngineConfig, SyncMode};
use chibitempo::http::{self, HttpConfig};
use chibitempo::metrics::Metrics;

/// Default body limit used by the test router (the server default).
pub const DEFAULT_MAX_BODY: usize = 4 * 1024 * 1024;

/// A running engine plus the router in front of it.
pub struct TestApp {
    pub router: Router,
    pub engine: Arc<Engine>,
    pub metrics: Arc<Metrics>,
    pub db_path: PathBuf,
    token: Option<String>,
    // Keeps the database directory alive for the lifetime of the app.
    _dir: Option<TempDir>,
}

/// Knobs for [`TestApp::build`].
pub struct AppOptions {
    pub auth_token: Option<String>,
    pub max_body_bytes: usize,
    pub enable_ui: bool,
    pub default_lease: Duration,
    pub retention: Option<Duration>,
    pub synchronous: SyncMode,
    pub allowed_hosts: Vec<String>,
    /// `EngineConfig::lease_grace` (`--no-lease-grace` when false).
    pub lease_grace: bool,
    /// `--max-inflight-body-bytes` (`0`: no budget).
    pub max_inflight_body_bytes: usize,
    /// `--body-deadline`.
    pub body_deadline: Option<Duration>,
    /// `--min-free-disk` (`0`: never refuse; the tests' default).
    pub min_free_disk_bytes: u64,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            auth_token: None,
            max_body_bytes: DEFAULT_MAX_BODY,
            enable_ui: true,
            default_lease: Duration::from_secs(30),
            retention: None,
            synchronous: SyncMode::Full,
            allowed_hosts: Vec::new(),
            lease_grace: true,
            max_inflight_body_bytes: http::DEFAULT_MAX_INFLIGHT_BODY_BYTES,
            body_deadline: Some(http::DEFAULT_BODY_DEADLINE),
            min_free_disk_bytes: 0,
        }
    }
}

impl TestApp {
    /// A fresh app with default options on a new temporary database.
    pub async fn new() -> Self {
        Self::build(AppOptions::default()).await
    }

    /// A fresh app on a new temporary database.
    pub async fn build(opts: AppOptions) -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let db_path = dir.path().join("test.db");
        let mut app = Self::open_at(&db_path, opts).await;
        app._dir = Some(dir);
        app
    }

    /// Opens (or reopens) the database at `db_path`. The caller owns the directory.
    pub async fn open_at(db_path: &Path, opts: AppOptions) -> Self {
        let mut cfg = EngineConfig::with_db_path(db_path);
        cfg.default_lease = opts.default_lease;
        cfg.retention = opts.retention;
        cfg.synchronous = opts.synchronous;
        cfg.lease_grace = opts.lease_grace;
        cfg.min_free_disk_bytes = opts.min_free_disk_bytes;
        cfg.cache_size_kib = 1024;
        let metrics = Arc::new(Metrics::default());
        let engine = Engine::open(cfg, metrics.clone())
            .await
            .expect("open engine");
        let router = http::router(
            engine.clone(),
            metrics.clone(),
            &HttpConfig {
                auth_token: opts.auth_token.clone(),
                max_body_bytes: opts.max_body_bytes,
                enable_ui: opts.enable_ui,
                allowed_hosts: opts.allowed_hosts.clone(),
                max_inflight_body_bytes: opts.max_inflight_body_bytes,
                body_deadline: opts.body_deadline,
            },
        );
        TestApp {
            router,
            engine,
            metrics,
            db_path: db_path.to_owned(),
            token: opts.auth_token,
            _dir: None,
        }
    }

    /// Sends a request. `body` is serialized as JSON when given. The app's auth
    /// token (if any) is attached automatically.
    pub async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> Resp {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = &self.token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req = match body {
            Some(v) => {
                let bytes = serde_json::to_vec(&v).expect("serialize body");
                req.header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, bytes.len())
                    .body(Body::from(bytes))
            }
            None => req.body(Body::empty()),
        }
        .expect("build request");
        self.send(req).await
    }

    /// Sends a fully built request as is.
    pub async fn send(&self, req: Request<Body>) -> Resp {
        let res = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("infallible router");
        let status = res.status();
        let headers = res.headers().clone();
        let body = res
            .into_body()
            .collect()
            .await
            .expect("read response body")
            .to_bytes()
            .to_vec();
        Resp {
            status,
            headers,
            body,
        }
    }

    pub async fn get(&self, uri: &str) -> Resp {
        self.call(Method::GET, uri, None).await
    }

    pub async fn post(&self, uri: &str, body: Value) -> Resp {
        self.call(Method::POST, uri, Some(body)).await
    }

    pub async fn post_empty(&self, uri: &str) -> Resp {
        self.call(Method::POST, uri, None).await
    }

    pub async fn put(&self, uri: &str, body: Value) -> Resp {
        self.call(Method::PUT, uri, Some(body)).await
    }

    pub async fn delete(&self, uri: &str) -> Resp {
        self.call(Method::DELETE, uri, None).await
    }

    // ----- convenience wrappers ------------------------------------------------

    /// Starts a run and returns the `run` object (asserts 201).
    pub async fn start(&self, body: Value) -> Value {
        let r = self.post("/v1/runs", body).await;
        r.assert_status(StatusCode::CREATED);
        r.json()["run"].clone()
    }

    /// Starts a run of `workflow` with no other options and returns its id.
    pub async fn start_simple(&self, workflow: &str) -> String {
        id_of(&self.start(json!({ "workflow": workflow })).await)
    }

    pub async fn run(&self, id: &str) -> Value {
        let r = self.get(&format!("/v1/runs/{id}")).await;
        r.assert_status(StatusCode::OK);
        r.json()
    }

    pub async fn steps(&self, id: &str) -> Vec<Value> {
        let r = self.get(&format!("/v1/runs/{id}/steps")).await;
        r.assert_status(StatusCode::OK);
        r.json()["items"].as_array().expect("items").clone()
    }

    /// Child runs of `id` (newest first).
    pub async fn children(&self, id: &str) -> Vec<Value> {
        let r = self.get(&format!("/v1/runs?parent_run_id={id}")).await;
        r.assert_status(StatusCode::OK);
        r.json()["items"].as_array().expect("items").clone()
    }

    /// All events of a run (follows pagination).
    pub async fn events(&self, id: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let mut after: Option<i64> = None;
        loop {
            let uri = match after {
                Some(a) => format!("/v1/runs/{id}/events?limit=1000&after={a}"),
                None => format!("/v1/runs/{id}/events?limit=1000"),
            };
            let r = self.get(&uri).await;
            r.assert_status(StatusCode::OK);
            let v = r.json();
            out.extend(v["items"].as_array().expect("items").iter().cloned());
            match v["next_after"].as_i64() {
                Some(a) => after = Some(a),
                None => return out,
            }
        }
    }

    /// Event types of a run in order.
    pub async fn event_types(&self, id: &str) -> Vec<String> {
        self.events(id)
            .await
            .iter()
            .map(|e| e["type"].as_str().expect("type").to_owned())
            .collect()
    }

    /// Polls with the given extra fields merged into a default request
    /// (`worker_id: "w1"`, `wait_ms: 0`). Returns the tasks.
    pub async fn poll_with(&self, workflows: &[&str], extra: Value) -> Vec<Value> {
        let mut body = json!({
            "worker_id": "w1",
            "workflows": workflows.iter().map(|w| json!({ "name": w })).collect::<Vec<_>>(),
            "wait_ms": 0,
        });
        merge(&mut body, extra);
        let r = self.post("/v1/worker/poll", body).await;
        r.assert_status(StatusCode::OK);
        r.json()["tasks"].as_array().expect("tasks").clone()
    }

    /// Non-blocking poll for one task of `workflow`.
    pub async fn poll_one(&self, workflow: &str) -> Option<Value> {
        self.poll_with(&[workflow], json!({}))
            .await
            .into_iter()
            .next()
    }

    /// Polls (long-polling up to `wait`) until a task for `run_id` shows up.
    pub async fn poll_run(&self, workflow: &str, run_id: &str, wait: Duration) -> Value {
        let deadline = Instant::now() + wait;
        loop {
            let tasks = self
                .poll_with(&[workflow], json!({ "wait_ms": 200, "max_tasks": 100 }))
                .await;
            let mut found = None;
            for t in tasks {
                if t["run"]["id"] == run_id {
                    found = Some(t);
                } else {
                    // Not ours: give it back immediately.
                    let other = t["run"]["id"].as_str().expect("id").to_owned();
                    let lease = lease_of(&t);
                    self.post(
                        &format!("/v1/runs/{other}/release"),
                        json!({ "lease_id": lease }),
                    )
                    .await
                    .assert_status(StatusCode::OK);
                }
            }
            if let Some(t) = found {
                return t;
            }
            assert!(
                Instant::now() < deadline,
                "run {run_id} was not handed out within {wait:?}"
            );
        }
    }

    /// Records a completed `run` step.
    pub async fn complete_step(&self, run_id: &str, lease: &str, key: &str, output: Value) -> Resp {
        self.post(
            &format!("/v1/runs/{run_id}/steps/complete"),
            json!({ "lease_id": lease, "key": key, "output": output }),
        )
        .await
    }

    pub async fn complete_run(&self, run_id: &str, lease: &str, output: Value) -> Resp {
        self.post(
            &format!("/v1/runs/{run_id}/complete"),
            json!({ "lease_id": lease, "output": output }),
        )
        .await
    }

    pub async fn suspend(&self, run_id: &str, lease: &str) -> Resp {
        self.post(
            &format!("/v1/runs/{run_id}/suspend"),
            json!({ "lease_id": lease }),
        )
        .await
    }

    /// Waits (via `/wait`) until the run is terminal and returns it.
    pub async fn wait_terminal(&self, run_id: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let r = self
                .get(&format!("/v1/runs/{run_id}/wait?timeout_ms=500"))
                .await;
            r.assert_status(StatusCode::OK);
            let run = r.json();
            if is_terminal(&run) {
                return run;
            }
            assert!(
                Instant::now() < deadline,
                "run {run_id} did not finish within {timeout:?}: {run}"
            );
        }
    }

    /// Repeatedly evaluates `f` until it returns `Some`, failing after `timeout`.
    pub async fn eventually<T, F, Fut>(&self, timeout: Duration, what: &str, mut f: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        eventually(timeout, what, &mut f).await
    }
}

/// Repeatedly evaluates `f` until it returns `Some`, failing after `timeout`.
pub async fn eventually<T, F, Fut>(timeout: Duration, what: &str, f: &mut F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A buffered HTTP response.
#[derive(Debug)]
pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "response ({}) is not JSON: {e}: {}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn content_type(&self) -> &str {
        self.headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    #[track_caller]
    pub fn assert_status(&self, expected: StatusCode) -> &Self {
        assert_eq!(
            self.status,
            expected,
            "unexpected status; body: {}",
            String::from_utf8_lossy(&self.body)
        );
        self
    }

    /// Asserts an RFC 9457 problem response with the given status and code.
    #[track_caller]
    pub fn assert_problem(&self, status: StatusCode, code: &str) -> Value {
        self.assert_status(status);
        assert_eq!(
            self.content_type(),
            "application/problem+json",
            "problem content type"
        );
        let p = self.json();
        assert_eq!(p["code"], code, "problem code in {p}");
        assert_eq!(p["status"], status.as_u16(), "problem status in {p}");
        assert!(
            p["type"].as_str().is_some_and(|t| t.ends_with(code)),
            "type in {p}"
        );
        assert!(p["title"].is_string(), "title in {p}");
        assert!(p["detail"].is_string(), "detail in {p}");
        p
    }
}

// ----- JSON helpers -------------------------------------------------------------

/// Shallow-merges the fields of `extra` into `base`.
pub fn merge(base: &mut Value, extra: Value) {
    if let (Some(b), Value::Object(e)) = (base.as_object_mut(), extra) {
        for (k, v) in e {
            b.insert(k, v);
        }
    }
}

pub fn id_of(run: &Value) -> String {
    run["id"].as_str().expect("run id").to_owned()
}

pub fn lease_of(task: &Value) -> String {
    task["lease_id"].as_str().expect("lease id").to_owned()
}

pub fn task_run_id(task: &Value) -> String {
    task["run"]["id"].as_str().expect("run id").to_owned()
}

pub fn is_terminal(run: &Value) -> bool {
    matches!(
        run["status"].as_str(),
        Some("completed" | "failed" | "cancelled")
    )
}

/// Parses an RFC 3339 timestamp field.
#[track_caller]
pub fn ts(v: &Value) -> DateTime<Utc> {
    let s = v
        .as_str()
        .unwrap_or_else(|| panic!("expected a timestamp, got {v}"));
    assert!(s.ends_with('Z'), "timestamps are UTC with a Z suffix: {s}");
    DateTime::parse_from_rfc3339(s)
        .unwrap_or_else(|e| panic!("bad timestamp {s}: {e}"))
        .with_timezone(&Utc)
}

/// Milliseconds since the epoch of a timestamp field.
#[track_caller]
pub fn ms(v: &Value) -> i64 {
    ts(v).timestamp_millis()
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Asserts `actual` lies within `[lo, hi]` (milliseconds).
#[track_caller]
pub fn assert_between(actual: i64, lo: i64, hi: i64) {
    assert!(
        (lo..=hi).contains(&actual),
        "{actual} not within [{lo}, {hi}] (off by {} / {})",
        actual - lo,
        actual - hi
    );
}

/// Finds the step with `key` in a list of steps.
#[track_caller]
pub fn step<'a>(steps: &'a [Value], key: &str) -> &'a Value {
    steps
        .iter()
        .find(|s| s["key"] == key)
        .unwrap_or_else(|| panic!("no step {key} in {steps:?}"))
}

/// Finds the first event of type `ty`.
#[track_caller]
pub fn event<'a>(events: &'a [Value], ty: &str) -> &'a Value {
    events
        .iter()
        .find(|e| e["type"] == ty)
        .unwrap_or_else(|| panic!("no {ty} event in {events:?}"))
}

pub fn count_events(events: &[Value], ty: &str) -> usize {
    events.iter().filter(|e| e["type"] == ty).count()
}

// ----- database invariants ------------------------------------------------------

/// Invariants of DESIGN §2 as queries returning the violating rows.
const INVARIANTS: &[(&str, &str)] = &[
    (
        "pending runs are claimable and not leased",
        "SELECT id FROM runs WHERE status = 'pending' AND (wake_at IS NULL \
         OR lease_id IS NOT NULL OR lease_ms IS NOT NULL OR lease_expires_at IS NOT NULL \
         OR completed_at IS NOT NULL)",
    ),
    (
        "running runs hold a lease and are not claimable",
        "SELECT id FROM runs WHERE status = 'running' AND (wake_at IS NOT NULL \
         OR lease_id IS NULL OR lease_ms IS NULL OR lease_expires_at IS NULL \
         OR worker_id IS NULL OR started_at IS NULL OR completed_at IS NOT NULL OR attempt < 1)",
    ),
    (
        "suspended runs are not leased",
        "SELECT id FROM runs WHERE status = 'suspended' AND (lease_id IS NOT NULL \
         OR lease_ms IS NOT NULL OR lease_expires_at IS NOT NULL OR completed_at IS NOT NULL)",
    ),
    (
        "terminal runs have no timers or leases",
        "SELECT id FROM runs WHERE status IN ('completed', 'failed', 'cancelled') AND \
         (wake_at IS NOT NULL OR lease_id IS NOT NULL OR lease_expires_at IS NOT NULL \
         OR completed_at IS NULL OR deadline_at IS NOT NULL OR wake_pending <> 0)",
    ),
    (
        "failed and cancelled runs carry an error, completed ones do not",
        "SELECT id FROM runs WHERE (status IN ('failed', 'cancelled') AND error IS NULL) \
         OR (status = 'completed' AND error IS NOT NULL)",
    ),
    (
        "only running runs have a pending wake-up",
        "SELECT id FROM runs WHERE wake_pending <> 0 AND status <> 'running'",
    ),
    (
        "known statuses only",
        "SELECT id FROM runs WHERE status NOT IN \
         ('pending', 'running', 'suspended', 'completed', 'failed', 'cancelled')",
    ),
    (
        "a deadline exists only with a timeout",
        "SELECT id FROM runs WHERE deadline_at IS NOT NULL AND timeout_ms IS NULL",
    ),
    (
        "steps have a valid kind / status combination",
        "SELECT run_id || '/' || key FROM steps WHERE NOT ( \
           (kind = 'run' AND status IN ('completed', 'failed', 'retrying')) OR \
           (kind = 'sleep' AND status IN ('waiting', 'completed') AND wake_at IS NOT NULL) OR \
           (kind = 'signal' AND status IN ('waiting', 'completed', 'timed_out') \
              AND signal IS NOT NULL) OR \
           (kind = 'invoke' AND status IN ('waiting', 'completed', 'failed') \
              AND child_run_id IS NOT NULL))",
    ),
    (
        "finished steps have completed_at, open ones do not",
        "SELECT run_id || '/' || key FROM steps WHERE \
         (status IN ('completed', 'failed', 'timed_out') AND completed_at IS NULL) OR \
         (status IN ('waiting', 'retrying') AND completed_at IS NOT NULL) OR \
         (status = 'retrying' AND wake_at IS NULL)",
    ),
    (
        "failed and retrying steps carry an error",
        "SELECT run_id || '/' || key FROM steps \
         WHERE status IN ('failed', 'retrying') AND error IS NULL",
    ),
    (
        "invoke steps point at a child of their run",
        "SELECT s.run_id || '/' || s.key FROM steps s JOIN runs c ON c.id = s.child_run_id \
         WHERE s.kind = 'invoke' \
         AND (c.parent_run_id IS NOT s.run_id OR c.parent_step_key IS NOT s.key)",
    ),
    (
        "waiting invoke steps wait for a non-terminal child",
        "SELECT s.run_id || '/' || s.key FROM steps s JOIN runs c ON c.id = s.child_run_id \
         WHERE s.kind = 'invoke' AND s.status = 'waiting' \
         AND c.status IN ('completed', 'failed', 'cancelled')",
    ),
    (
        "consumed signals belong to a completed signal step of the same name",
        "SELECT CAST(g.id AS TEXT) FROM signals g WHERE g.consumed_by_step IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM steps s WHERE s.run_id = g.run_id \
           AND s.key = g.consumed_by_step AND s.kind = 'signal' AND s.status = 'completed' \
           AND s.signal = g.name)",
    ),
    (
        "active runs have no terminal parent",
        "SELECT c.id FROM runs c JOIN runs p ON p.id = c.parent_run_id \
         WHERE c.status IN ('pending', 'running', 'suspended') \
         AND p.status IN ('completed', 'failed', 'cancelled')",
    ),
    (
        "run_counts matches the runs table",
        "SELECT workflow || '/' || status FROM ( \
           SELECT workflow, status, n FROM run_counts WHERE n <> 0 \
           EXCEPT SELECT workflow, status, COUNT(*) FROM runs GROUP BY 1, 2) \
         UNION ALL SELECT workflow || '/' || status FROM ( \
           SELECT workflow, status, COUNT(*) FROM runs GROUP BY 1, 2 \
           EXCEPT SELECT workflow, status, n FROM run_counts WHERE n <> 0)",
    ),
    (
        "history_bytes matches the steps of the run",
        "SELECT r.id FROM runs r WHERE r.history_bytes <> COALESCE((SELECT SUM(256 \
           + octet_length(key) + COALESCE(octet_length(output), 0) \
           + COALESCE(octet_length(error), 0)) FROM steps WHERE run_id = r.id), 0)",
    ),
    (
        "resolved steps have a seq, open ones do not",
        "SELECT run_id || '/' || key FROM steps WHERE \
         (status IN ('completed', 'failed', 'timed_out')) <> (seq IS NOT NULL)",
    ),
    (
        "the seqs of a run's steps are exactly 1..step_seq",
        "SELECT r.id FROM runs r LEFT JOIN (SELECT run_id, COUNT(seq) AS n, \
           COUNT(DISTINCT seq) AS distinct_n, MIN(seq) AS lo, MAX(seq) AS hi \
           FROM steps GROUP BY run_id) s ON s.run_id = r.id \
         WHERE r.step_seq <> COALESCE(s.n, 0) OR r.step_seq <> COALESCE(s.distinct_n, 0) \
         OR r.step_seq <> COALESCE(s.hi, 0) OR COALESCE(s.lo, 1) < 1",
    ),
    (
        "inputs belong to existing runs",
        "SELECT run_id FROM run_inputs WHERE run_id NOT IN (SELECT id FROM runs)",
    ),
    (
        "outputs belong to terminal runs",
        "SELECT o.run_id FROM run_outputs o LEFT JOIN runs r ON r.id = o.run_id \
         WHERE r.id IS NULL OR r.status NOT IN ('completed', 'failed', 'cancelled')",
    ),
];

/// Checks the invariants of DESIGN §2 directly in the database file through a
/// separate read-only connection (WAL gives it a consistent snapshot).
#[track_caller]
pub fn assert_invariants(db_path: &Path) {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open the database read-only");
    let mut violations = Vec::new();
    for (what, sql) in INVARIANTS {
        let bad: Vec<String> = conn
            .prepare(sql)
            .expect("prepare invariant check")
            .query_map([], |row| row.get(0))
            .expect("run invariant check")
            .collect::<Result<_, _>>()
            .expect("read invariant check");
        if !bad.is_empty() {
            violations.push(format!("{what}: {bad:?}"));
        }
    }
    assert!(
        violations.is_empty(),
        "invariant violations:\n{}",
        violations.join("\n")
    );
}
