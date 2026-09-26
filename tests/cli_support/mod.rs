//! Helpers for the end-to-end tests of the command line client and the MCP
//! server: a real server (the library's router behind the real HTTP server,
//! in-process on a random port with a temporary database), the real
//! `chibitempo` binary, and a curl-like worker that drives runs through the
//! worker protocol.

#![allow(dead_code)] // Not every test binary uses every helper.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use chibitempo::engine::{Engine, EngineConfig};
use chibitempo::http::{self, HttpConfig};
use chibitempo::metrics::Metrics;

pub const BIN: &str = env!("CARGO_BIN_EXE_chibitempo");

/// A server on 127.0.0.1:<random port>, stopped when dropped.
pub struct Server {
    pub url: String,
    pub token: Option<String>,
    pub dir: TempDir,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    pub fn start() -> Server {
        Self::start_with(None)
    }

    pub fn start_with(token: Option<&str>) -> Server {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("cli.db");
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<SocketAddr>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let auth_token = token.map(str::to_owned);
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async move {
                let metrics = Arc::new(Metrics::default());
                let mut cfg = EngineConfig::with_db_path(&db);
                cfg.cache_size_kib = 1024;
                let engine = Engine::open(cfg, metrics.clone()).await.expect("engine");
                let app = http::router(
                    engine.clone(),
                    metrics,
                    &HttpConfig {
                        auth_token,
                        max_body_bytes: 4 * 1024 * 1024,
                        enable_ui: true,
                        allowed_hosts: Vec::new(),
                        max_inflight_body_bytes: http::DEFAULT_MAX_INFLIGHT_BODY_BYTES,
                        body_deadline: Some(http::DEFAULT_BODY_DEADLINE),
                    },
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                addr_tx
                    .send(listener.local_addr().expect("addr"))
                    .expect("send addr");
                let options = http::serve::ServeOptions {
                    max_connections: 128,
                    header_read_timeout: Duration::from_secs(15),
                    write_timeout: Duration::from_secs(30),
                    drain_timeout: Duration::from_secs(2),
                };
                let shutdown_engine = engine.clone();
                http::serve::serve(listener, app, options, async move {
                    let _ = stop_rx.await;
                    shutdown_engine.initiate_shutdown();
                })
                .await;
                engine.shutdown().await;
            });
        });
        let addr = addr_rx.recv().expect("server address");
        Server {
            url: format!("http://{addr}"),
            token: token.map(str::to_owned),
            dir,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    /// A path in the server's temporary directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    // ----- the CLI ---------------------------------------------------------

    /// Runs the CLI against this server (no ambient `CHIBITEMPO_*`
    /// variables; the server's token, if any, via `CHIBITEMPO_AUTH_TOKEN`).
    pub fn cli(&self, args: &[&str]) -> Output {
        self.cli_with(args, None, &[])
    }

    /// Like [`Server::cli`] with standard input and extra environment.
    pub fn cli_with(&self, args: &[&str], stdin: Option<&str>, env: &[(&str, &str)]) -> Output {
        let mut all_env: Vec<(&str, &str)> = vec![("CHIBITEMPO_URL", &self.url)];
        if let Some(t) = &self.token {
            all_env.push(("CHIBITEMPO_AUTH_TOKEN", t));
        }
        all_env.extend_from_slice(env);
        run_cli(args, stdin, &all_env, &self.path("cli-config.json"))
    }

    /// The CLI as a [`Command`] set up like [`Server::cli`], to spawn and
    /// drive by hand.
    pub fn cli_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args);
        for k in CLEARED {
            cmd.env_remove(k);
        }
        cmd.env("CHIBITEMPO_CONFIG_FILE", self.path("cli-config.json"))
            .env("CHIBITEMPO_URL", &self.url);
        if let Some(t) = &self.token {
            cmd.env("CHIBITEMPO_AUTH_TOKEN", t);
        }
        cmd
    }

    /// Sends a request with a raw body; returns the status and the raw body
    /// (numbers exactly as the server wrote them).
    pub fn http_raw(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .build()
            .into();
        let url = format!("{}{path}", self.url);
        let result = match method {
            "GET" => agent.get(&url).call(),
            "PUT" => agent.put(&url).content_type("application/json").send(body),
            "POST" => agent.post(&url).content_type("application/json").send(body),
            other => panic!("unsupported {other}"),
        };
        let mut resp = result.expect("request");
        let status = resp.status().as_u16();
        (status, resp.body_mut().read_to_string().expect("body"))
    }

    // ----- a curl-like client and worker -------------------------------------

    /// Sends a request to the API; returns the status and the JSON body.
    pub fn http(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .build()
            .into();
        let url = format!("{}{path}", self.url);
        let auth = self.token.as_ref().map(|t| format!("Bearer {t}"));
        let result = match (method, body) {
            ("GET", _) => {
                let mut r = agent.get(&url);
                if let Some(a) = &auth {
                    r = r.header("authorization", a.as_str());
                }
                r.call()
            }
            ("POST", body) => {
                let mut r = agent.post(&url).content_type("application/json");
                if let Some(a) = &auth {
                    r = r.header("authorization", a.as_str());
                }
                r.send(body.unwrap_or(Value::Null).to_string())
            }
            ("PUT", body) => {
                let mut r = agent.put(&url).content_type("application/json");
                if let Some(a) = &auth {
                    r = r.header("authorization", a.as_str());
                }
                r.send(body.unwrap_or(Value::Null).to_string())
            }
            other => panic!("unsupported {other:?}"),
        };
        let mut resp = result.expect("request");
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().expect("body");
        let v = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        (status, v)
    }

    pub fn post(&self, path: &str, body: Value) -> Value {
        let (status, v) = self.http("POST", path, Some(body));
        assert!(status < 300, "POST {path}: {status} {v}");
        v
    }

    /// Starts a run over HTTP; returns its id.
    pub fn start_run(&self, workflow: &str) -> String {
        let (status, v) = self.http("POST", "/v1/runs", Some(json!({ "workflow": workflow })));
        assert_eq!(status, 201, "{v}");
        v["run"]["id"].as_str().expect("id").to_owned()
    }

    /// Polls for a run of `workflow` (waiting up to 10 s) and leases it.
    pub fn lease(&self, workflow: &str) -> Lease {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = self.post(
                "/v1/worker/poll",
                json!({
                    "worker_id": "test-worker",
                    "workflows": [{ "name": workflow }],
                    "wait_ms": 2000,
                }),
            );
            if let Some(task) = v["tasks"].as_array().and_then(|t| t.first()) {
                return Lease {
                    run_id: task["run"]["id"].as_str().expect("id").to_owned(),
                    lease_id: task["lease_id"].as_str().expect("lease").to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "no run of {workflow} to lease");
        }
    }

    pub fn complete_step(&self, l: &Lease, key: &str, output: Value) {
        self.post(
            &format!("/v1/runs/{}/steps/complete", l.run_id),
            json!({ "lease_id": l.lease_id, "key": key, "output": output }),
        );
    }

    pub fn fail_step(&self, l: &Lease, key: &str, message: &str) {
        self.post(
            &format!("/v1/runs/{}/steps/fail", l.run_id),
            json!({ "lease_id": l.lease_id, "key": key, "attempt": 1,
                    "error": { "name": "Error", "message": message } }),
        );
    }

    pub fn complete(&self, l: &Lease, output: Value) {
        self.post(
            &format!("/v1/runs/{}/complete", l.run_id),
            json!({ "lease_id": l.lease_id, "output": output }),
        );
    }

    pub fn fail(&self, l: &Lease, message: &str) {
        self.post(
            &format!("/v1/runs/{}/fail", l.run_id),
            json!({ "lease_id": l.lease_id, "error": { "name": "StepFailedError", "message": message } }),
        );
    }

    /// Starts a child run from a leased run; returns the child's id.
    pub fn invoke(&self, l: &Lease, key: &str, workflow: &str) -> String {
        let step = self.post(
            &format!("/v1/runs/{}/steps/invoke", l.run_id),
            json!({ "lease_id": l.lease_id, "key": key, "workflow": workflow }),
        );
        step["child_run_id"].as_str().expect("child").to_owned()
    }

    pub fn wait_signal(&self, l: &Lease, key: &str, signal: &str) {
        self.post(
            &format!("/v1/runs/{}/steps/wait-signal", l.run_id),
            json!({ "lease_id": l.lease_id, "key": key, "signal": signal }),
        );
    }

    pub fn suspend(&self, l: &Lease) {
        self.post(
            &format!("/v1/runs/{}/suspend", l.run_id),
            json!({ "lease_id": l.lease_id }),
        );
    }

    /// A run that completed with `output` (leased and finished over HTTP).
    pub fn completed_run(&self, workflow: &str, output: Value) -> String {
        self.start_run(workflow);
        let l = self.lease(workflow);
        self.complete_step(&l, "work", json!({ "ok": true }));
        self.complete(&l, output);
        l.run_id
    }

    /// A run that failed with `message`.
    pub fn failed_run(&self, workflow: &str, message: &str) -> String {
        self.start_run(workflow);
        let l = self.lease(workflow);
        self.fail_step(&l, "work", message);
        self.fail(&l, message);
        l.run_id
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A leased run.
#[derive(Debug, Clone)]
pub struct Lease {
    pub run_id: String,
    pub lease_id: String,
}

/// A request a [`fake_server`] received.
#[derive(Debug, Clone)]
pub struct Seen {
    /// `GET /v1/runs?limit=50`
    pub line: String,
    /// The `Authorization` header, if any.
    pub authorization: Option<String>,
}

/// An HTTP server on 127.0.0.1 that answers every request with
/// `answer(request line)` (a raw HTTP response) and records what it got.
pub fn fake_server(
    answer: impl Fn(&str) -> String + Send + 'static,
) -> (String, Arc<std::sync::Mutex<Vec<Seen>>>) {
    use std::io::{BufRead as _, BufReader, Read as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut reader = BufReader::new(conn.try_clone().expect("clone"));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let (mut len, mut authorization) = (0usize, None);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    match k.trim().to_ascii_lowercase().as_str() {
                        "content-length" => len = v.trim().parse().unwrap_or(0),
                        "authorization" => authorization = Some(v.trim().to_owned()),
                        _ => {}
                    }
                }
            }
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            let line = line.trim().to_owned();
            let response = answer(&line);
            log.lock().expect("lock").push(Seen {
                line,
                authorization,
            });
            let _ = conn.write_all(response.as_bytes());
        }
    });
    (url, seen)
}

/// An HTTP server on 127.0.0.1 that serves each connection on a thread of
/// its own: `answer(request line)` is the raw response, or `None` to keep
/// the connection open without ever answering (a server that hangs). The
/// request lines are recorded.
pub fn threaded_fake_server(
    answer: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead as _, BufReader, Read as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let (answer, log) = (Arc::clone(&answer), Arc::clone(&log));
            std::thread::spawn(move || {
                let mut reader = BufReader::new(conn.try_clone().expect("clone"));
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let line = line.trim().to_owned();
                log.lock().expect("lock").push(line.clone());
                match answer(&line) {
                    Some(response) => {
                        let _ = conn.write_all(response.as_bytes());
                    }
                    // Held open, never answered, until the process ends.
                    None => loop {
                        std::thread::sleep(Duration::from_secs(3600));
                    },
                }
            });
        }
    });
    (url, seen)
}

/// A raw HTTP response with a JSON content type.
pub fn http_answer(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// What a CLI invocation produced.
#[derive(Debug)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// Stdout as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {self:?}"))
    }

    /// Stdout as JSON lines.
    pub fn jsonl(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("line {l:?}: {e}")))
            .collect()
    }

    /// The `{"error": {...}}` object on stderr.
    pub fn error(&self) -> Value {
        let line = self.stderr.lines().last().unwrap_or_default();
        let v: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stderr is not a JSON error ({e}): {self:?}"));
        v["error"].clone()
    }

    #[track_caller]
    pub fn ok(&self) -> &Self {
        assert_eq!(self.code, 0, "{self:?}");
        self
    }

    #[track_caller]
    pub fn code(&self, code: i32) -> &Self {
        assert_eq!(self.code, code, "{self:?}");
        self
    }
}

/// Environment variables the CLI reads, cleared for every invocation.
const CLEARED: &[&str] = &[
    "CHIBITEMPO_URL",
    "CHIBITEMPO_AUTH_TOKEN",
    "CHIBITEMPO_AUTH_TOKEN_FILE",
    "CHIBITEMPO_ENV",
    "CHIBITEMPO_OUTPUT",
    "CHIBITEMPO_TIME_FORMAT",
    "CHIBITEMPO_COLOR",
    "CHIBITEMPO_COMMAND_TIMEOUT",
    "CHIBITEMPO_CONFIG_FILE",
    "NO_COLOR",
];

/// Runs the binary with a clean environment and `config` as its CLI config
/// file.
pub fn run_cli(args: &[&str], stdin: Option<&str>, env: &[(&str, &str)], config: &Path) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in CLEARED {
        cmd.env_remove(k);
    }
    cmd.env("CHIBITEMPO_CONFIG_FILE", config);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn chibitempo");
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait for chibitempo");
    Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}
