//! End-to-end tests of `chibitempo mcp`: the real binary speaking JSON-RPC
//! over stdio to a test client, against a real server.

mod cli_support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use cli_support::{BIN, Server, http_answer, threaded_fake_server};

/// A running `chibitempo mcp` and the client end of its stdio.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Mcp {
    fn spawn(s: &Server, extra: &[&str]) -> Mcp {
        Self::spawn_with(s, extra, s.token.as_deref(), |_| {})
    }

    fn spawn_with_token(s: &Server, extra: &[&str], token: Option<&str>) -> Mcp {
        Self::spawn_with(s, extra, token, |_| {})
    }

    /// Spawns `chibitempo mcp`; `configure` can add to the command (stderr
    /// goes nowhere unless it says otherwise).
    fn spawn_with(
        s: &Server,
        extra: &[&str],
        token: Option<&str>,
        configure: impl FnOnce(&mut Command),
    ) -> Mcp {
        Self::spawn_at(&s.url, extra, token, configure)
    }

    /// [`Mcp::spawn_with`] for the server at `url`.
    fn spawn_at(
        url: &str,
        extra: &[&str],
        token: Option<&str>,
        configure: impl FnOnce(&mut Command),
    ) -> Mcp {
        let mut cmd = Command::new(BIN);
        cmd.arg("mcp")
            .args(extra)
            .env("CHIBITEMPO_URL", url)
            .env_remove("CHIBITEMPO_AUTH_TOKEN")
            .env_remove("CHIBITEMPO_AUTH_TOKEN_FILE")
            .env_remove("CHIBITEMPO_ENV")
            .env_remove("CHIBITEMPO_COMMAND_TIMEOUT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(t) = token {
            cmd.env("CHIBITEMPO_AUTH_TOKEN", t);
        }
        configure(&mut cmd);
        let mut child = cmd.spawn().expect("spawn chibitempo mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Mcp {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 0,
        }
    }

    fn send(&mut self, msg: &Value) {
        self.send_raw(&msg.to_string());
    }

    fn send_raw(&mut self, line: &str) {
        self.send_bytes(format!("{line}\n").as_bytes());
    }

    fn send_bytes(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(bytes).expect("write");
        stdin.flush().expect("flush");
    }

    /// Sends a `tools/call` without waiting for its response.
    fn start_call(&mut self, id: Value, name: &str, arguments: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
                           "params": { "name": name, "arguments": arguments } }));
    }

    fn cancel(&mut self, id: Value) {
        self.send(
            &json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                           "params": { "requestId": id, "reason": "test" } }),
        );
    }

    /// Closes stdin and waits (at most 10 s) for the server to exit.
    fn close(&mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status;
            }
            assert!(Instant::now() < deadline, "the server did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The number of threads of the server process (Linux).
    #[cfg(target_os = "linux")]
    fn threads(&self) -> usize {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))
            .expect("proc status");
        status
            .lines()
            .find_map(|l| l.strip_prefix("Threads:"))
            .expect("Threads line")
            .trim()
            .parse()
            .expect("a number")
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read");
        assert!(!line.is_empty(), "the server closed stdout");
        assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
        serde_json::from_str(&line).expect("a JSON-RPC message")
    }

    /// Sends a request and returns its response.
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let resp = self.read();
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], id, "{resp}");
        resp
    }

    /// Calls a tool; returns the tool result.
    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = resp["result"].clone();
        assert!(result.is_object(), "{resp}");
        // The text content is the structured content as JSON (plus the
        // message for errors).
        let text = result["content"][0]["text"].as_str().expect("text content");
        assert_eq!(result["content"][0]["type"], "text");
        assert!(text.contains(&serde_json::to_string(&result["structuredContent"]).unwrap()));
        result
    }

    fn initialize(&mut self) -> Value {
        self.initialize_with("2025-06-18")
    }

    fn initialize_with(&mut self, version: &str) -> Value {
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        assert_eq!(resp["result"]["protocolVersion"], version);
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        resp
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_initialize_list_and_call_tools() {
    let s = Server::start();
    let mut mcp = Mcp::spawn(&s, &[]);

    let init = mcp.initialize();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "chibitempo");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("idempotency_key")
    );
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));

    // tools/list: schemas and hints.
    let tools = mcp.request("tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for n in [
        "list_runs",
        "get_run",
        "start_run",
        "wait_runs",
        "cancel_run",
        "retry_run",
        "delete_run",
        "send_signal",
        "list_steps",
        "list_events",
        "list_schedules",
        "get_schedule",
        "upsert_schedule",
        "pause_schedule",
        "resume_schedule",
        "trigger_schedule",
        "delete_schedule",
        "list_workers",
        "get_stats",
    ] {
        assert!(names.contains(&n), "missing {n}");
    }
    let tool = |n: &str| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == n)
            .unwrap()
            .clone()
    };
    let start = tool("start_run");
    assert_eq!(start["inputSchema"]["type"], "object");
    assert_eq!(start["inputSchema"]["required"], json!(["workflow"]));
    assert_eq!(start["inputSchema"]["additionalProperties"], false);
    assert!(start["inputSchema"]["properties"]["idempotency_key"].is_object());
    assert_eq!(tool("cancel_run")["annotations"]["destructiveHint"], true);
    assert_eq!(
        tool("delete_schedule")["annotations"]["destructiveHint"],
        true
    );
    assert_eq!(tool("get_run")["annotations"]["readOnlyHint"], true);
    assert_eq!(tool("start_run")["annotations"]["readOnlyHint"], false);
    assert!(
        tool("delete_run")["description"]
            .as_str()
            .unwrap()
            .contains("DESTRUCTIVE")
    );

    // start_run with wait: a worker completes it meanwhile.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let l = s.lease("mcp-demo");
            s.complete_step(&l, "work", json!(1));
            s.complete(&l, json!({ "answer": 42 }));
        });
        let r = mcp.call(
            "start_run",
            json!({ "workflow": "mcp-demo", "input": { "q": "life" }, "idempotency_key": "mcp:1",
                    "wait": true, "wait_timeout": "20s" }),
        );
        assert_eq!(r["isError"], false, "{r}");
        let v = &r["structuredContent"];
        assert_eq!(v["created"], true);
        assert_eq!(v["run"]["status"], "completed");
        assert_eq!(v["run"]["output"], json!({ "answer": 42 }));
        assert!(
            v["dashboard_url"]
                .as_str()
                .unwrap()
                .ends_with(v["run"]["id"].as_str().unwrap())
        );
    });

    // Idempotent start, list, get, steps, events, stats.
    let again = mcp.call(
        "start_run",
        json!({ "workflow": "mcp-demo", "idempotency_key": "mcp:1" }),
    );
    assert_eq!(again["structuredContent"]["created"], false);
    let id = again["structuredContent"]["run"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Integer arguments may be written with a zero fraction (JSON Schema's
    // "integer" allows 10.0).
    let list = mcp.call(
        "list_runs",
        json!({ "workflow": "mcp-demo", "limit": 10.0 }),
    );
    assert_eq!(list["isError"], false, "{list}");
    assert_eq!(list["structuredContent"]["items"][0]["id"], id.as_str());
    let run = mcp.call("get_run", json!({ "run_id": id }));
    assert_eq!(run["structuredContent"]["input"], json!({ "q": "life" }));
    let summary = mcp.call("get_run", json!({ "run_id": id, "summary": true }));
    assert!(summary["structuredContent"].get("input").is_none());
    let steps = mcp.call("list_steps", json!({ "run_id": id }));
    assert_eq!(steps["structuredContent"]["items"][0]["key"], "work");
    let events = mcp.call("list_events", json!({ "run_id": id, "limit": 2 }));
    assert_eq!(
        events["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(events["structuredContent"]["next_after"].is_i64());
    let stats = mcp.call("get_stats", json!({}));
    assert_eq!(stats["structuredContent"]["runs"]["completed"], 1);
    let workers = mcp.call("list_workers", json!({}));
    assert_eq!(
        workers["structuredContent"]["items"][0]["worker_id"],
        "test-worker"
    );

    // A duration without a unit is refused before anything is started, a
    // number as much as a string: 60 is not 60 ms.
    for timeout in [json!(60), json!(60.0), json!("60")] {
        let refused = mcp.call(
            "start_run",
            json!({ "workflow": "idle", "timeout": timeout }),
        );
        assert_eq!(refused["isError"], true, "{refused}");
        let message = refused["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap();
        assert!(
            message.contains("timeout: \"60\" has no unit; write e.g. 60s, 60ms or 60m"),
            "{message}"
        );
    }
    let none = mcp.call("list_runs", json!({ "workflow": "idle" }));
    assert_eq!(none["structuredContent"]["items"], json!([]));

    // wait_runs: a pending run times out, a missing one is reported.
    let pending = mcp.call(
        "start_run",
        json!({ "workflow": "idle", "delay": "1h", "timeout": "1h" }),
    );
    let pending_id = pending["structuredContent"]["run"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(pending["structuredContent"]["run"]["timeout_ms"], 3_600_000);
    // No worker executes "idle": the result says so.
    assert!(
        pending["structuredContent"]["hint"]
            .as_str()
            .unwrap()
            .contains("idle"),
        "{pending}"
    );
    let w = mcp.call(
        "wait_runs",
        json!({ "run_ids": [id, pending_id, "nope"], "timeout": "300ms" }),
    );
    assert_eq!(w["isError"], false, "{w}");
    assert_eq!(w["structuredContent"]["runs"][0]["id"], id.as_str());
    assert!(w["structuredContent"]["runs"][0].get("input").is_none());
    assert_eq!(
        w["structuredContent"]["runs"][0]["output"],
        json!({ "answer": 42 })
    );
    assert_eq!(w["structuredContent"]["missing"], json!(["nope"]));
    assert_eq!(w["structuredContent"]["pending"], json!([pending_id]));
    assert!(w["structuredContent"]["hint"].is_string(), "{w}");
    // It ended at its own timeout: no note about being cut short.
    assert!(w["structuredContent"].get("note").is_none(), "{w}");

    // list_runs: several statuses as an array; one string (also
    // comma-separated) works too.
    assert_eq!(
        tool("list_runs")["inputSchema"]["properties"]["status"]["type"],
        "array"
    );
    let mut listed = |status: Value| {
        let r = mcp.call("list_runs", json!({ "status": status }));
        assert_eq!(r["isError"], false, "{r}");
        let mut ids: Vec<String> = r["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    let mut both = vec![id.clone(), pending_id.clone()];
    both.sort();
    assert_eq!(
        listed(json!(["pending", "running", "suspended"])),
        [pending_id.as_str()]
    );
    assert_eq!(listed(json!(["completed", "pending"])), both);
    assert_eq!(listed(json!("completed")), [id.as_str()]);
    assert_eq!(listed(json!("completed, pending")), both);
    for bad in [json!(["done"]), json!([]), json!(3), json!("pending,")] {
        let r = mcp.call("list_runs", json!({ "status": bad }));
        assert_eq!(r["isError"], true, "{bad}: {r}");
        assert_eq!(r["structuredContent"]["error"]["code"], "usage", "{r}");
    }

    // Signals, cancel, retry, delete.
    let sig = mcp.call(
        "send_signal",
        json!({ "run_id": pending_id, "name": "go", "payload": [1, 2] }),
    );
    assert!(sig["structuredContent"]["delivered_to_step"].is_null());
    let cancelled = mcp.call(
        "cancel_run",
        json!({ "run_id": pending_id, "reason": "test" }),
    );
    assert_eq!(cancelled["structuredContent"]["status"], "cancelled");
    let retried = mcp.call("retry_run", json!({ "run_id": pending_id }));
    assert_eq!(retried["structuredContent"]["status"], "pending");
    mcp.call("cancel_run", json!({ "run_id": pending_id }));
    let deleted = mcp.call("delete_run", json!({ "run_id": pending_id }));
    assert_eq!(
        deleted["structuredContent"],
        json!({ "deleted": true, "run_id": pending_id })
    );

    // Errors are tool results with isError and the CLI's error object.
    let missing = mcp.call("get_run", json!({ "run_id": pending_id }));
    assert_eq!(missing["isError"], true);
    assert_eq!(missing["structuredContent"]["error"]["code"], "not_found");
    assert_eq!(missing["structuredContent"]["error"]["status"], 404);
    let conflict = mcp.call("cancel_run", json!({ "run_id": id }));
    assert_eq!(
        conflict["structuredContent"]["error"]["code"],
        "invalid_state"
    );
    let bad = mcp.call("start_run", json!({ "workflow": "x", "delay": "soon" }));
    assert_eq!(bad["isError"], true);
    assert_eq!(bad["structuredContent"]["error"]["code"], "usage");
    let bad = mcp.call("get_run", json!({}));
    assert!(
        bad["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("run_id")
    );
    let bad = mcp.call("list_runs", json!({ "colour": "red" }));
    assert!(
        bad["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("colour")
    );
    // Unknown tools and methods are JSON-RPC errors.
    let resp = mcp.request("tools/call", json!({ "name": "rm_rf", "arguments": {} }));
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("available tools: list_runs"),
        "{resp}"
    );
    let resp = mcp.request("tools/call", json!({ "name": 5, "arguments": {} }));
    assert_eq!(resp["error"]["code"], -32602);
    let resp = mcp.request(
        "tools/call",
        json!({ "name": "get_stats", "arguments": [] }),
    );
    assert_eq!(resp["error"]["code"], -32602);
    let resp = mcp.request("prompts/list", json!({}));
    assert_eq!(resp["error"]["code"], -32601);

    // Schedules.
    let up = mcp.call(
        "upsert_schedule",
        json!({ "schedule_id": "nightly", "cron": "0 3 * * *", "workflow": "backup",
                "timezone": "Asia/Tokyo", "overlap_policy": "allow", "catchup_window": "2h", "paused": true }),
    );
    assert_eq!(up["structuredContent"]["created"], true);
    assert_eq!(
        up["structuredContent"]["schedule"]["catchup_window_ms"],
        7_200_000
    );
    assert_eq!(up["structuredContent"]["schedule"]["paused"], true);
    let resumed = mcp.call("resume_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(resumed["structuredContent"]["paused"], false);
    // A reason is stored with the pause, kept by a pause without one.
    let paused = mcp.call(
        "pause_schedule",
        json!({ "schedule_id": "nightly", "reason": "disk migration" }),
    );
    assert_eq!(paused["structuredContent"]["paused"], true);
    assert_eq!(
        paused["structuredContent"]["paused_reason"],
        "disk migration"
    );
    let again = mcp.call("pause_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(
        again["structuredContent"]["paused_reason"],
        "disk migration"
    );
    let bad = mcp.call(
        "pause_schedule",
        json!({ "schedule_id": "nightly", "reason": "two\nlines" }),
    );
    assert_eq!(bad["isError"], true, "{bad}");
    let fired = mcp.call("trigger_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(fired["structuredContent"]["run"]["schedule_id"], "nightly");
    let got = mcp.call("get_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(
        got["structuredContent"]["last_run_id"],
        fired["structuredContent"]["run"]["id"]
    );
    assert_eq!(got["structuredContent"]["paused_reason"], "disk migration");
    let list = mcp.call("list_schedules", json!({}));
    assert_eq!(
        list["structuredContent"]["items"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        list["structuredContent"]["items"][0]["paused_reason"],
        "disk migration"
    );
    let resumed = mcp.call("resume_schedule", json!({ "schedule_id": "nightly" }));
    assert!(resumed["structuredContent"]["paused_reason"].is_null());
    let gone = mcp.call("delete_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(gone["structuredContent"]["deleted"], true);
    let bad = mcp.call(
        "upsert_schedule",
        json!({ "schedule_id": "x", "cron": "never", "workflow": "w" }),
    );
    assert_eq!(bad["structuredContent"]["error"]["code"], "invalid_request");
}

#[test]
fn mcp_protocol_edge_cases() {
    let s = Server::start();
    let mut mcp = Mcp::spawn(&s, &[]);
    // An unknown protocol version is answered with the newest known one.
    let init = mcp.request(
        "initialize",
        json!({ "protocolVersion": "2099-01-01", "capabilities": {} }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    // Malformed JSON and a non-object.
    mcp.send(&json!("not an object"));
    assert_eq!(mcp.read()["error"]["code"], -32600);
    mcp.send_raw("{nope");
    let resp = mcp.read();
    assert_eq!(
        (resp["error"]["code"].as_i64(), resp["id"].is_null()),
        (Some(-32700), true)
    );
    // Invalid requests without a usable id get -32600 with id null; a
    // response is never answered (the next message is the pong).
    mcp.send_raw(r#"{"jsonrpc":"2.0","method":1,"params":"bar"}"#);
    let resp = mcp.read();
    assert_eq!(
        (resp["error"]["code"].as_i64(), resp["id"].is_null()),
        (Some(-32600), true)
    );
    mcp.send_raw(r#"{"jsonrpc":"2.0","id":999,"result":{}}"#);
    mcp.send_raw(r#"{"jsonrpc":"2.0","id":18446744073709551616,"method":"ping"}"#);
    let mut line = String::new();
    mcp.stdout.read_line(&mut line).expect("read");
    assert_eq!(
        line.trim_end(),
        r#"{"jsonrpc":"2.0","id":18446744073709551616,"result":{}}"#
    );
    // 2025-11-25 has no batches: one error for the whole batch.
    let batch = json!([
        { "jsonrpc": "2.0", "id": "a", "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": "b", "method": "tools/call", "params": { "name": "get_stats", "arguments": {} } },
    ]);
    mcp.send(&batch);
    let resp = mcp.read();
    assert_eq!(resp["error"]["code"], -32600, "{resp}");
    // A batch of 2025-03-26 answers every request in one array.
    mcp.initialize_with("2025-03-26");
    mcp.send(&batch);
    let batch = mcp.read();
    let batch = batch.as_array().expect("array");
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[1]["result"]["isError"], false);
    // A request reusing the id of a call in progress is refused with id
    // null (not with that id, which the call's own answer will carry).
    let pending = s.start_run("idle");
    let wait = json!({ "jsonrpc": "2.0", "id": 99, "method": "tools/call",
                       "params": { "name": "wait_runs", "arguments": { "run_ids": [pending], "timeout": "3s" } } });
    mcp.send(&wait);
    for again in [
        wait.clone(),
        json!({ "jsonrpc": "2.0", "id": 99, "method": "ping" }),
    ] {
        mcp.send(&again);
        let resp = mcp.read();
        assert_eq!(resp["error"]["code"], -32600, "{resp}");
        assert!(resp["id"].is_null(), "{resp}");
        assert!(
            resp["error"]["message"]
                .as_str()
                .unwrap()
                .contains("already used by a call in progress"),
            "{resp}"
        );
    }
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 99 } }));
    // A long wait does not block other requests; a cancelled call gets no answer.
    mcp.send(&json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/call",
                      "params": { "name": "wait_runs", "arguments": { "run_ids": [pending], "timeout": "3s" } } }));
    std::thread::sleep(Duration::from_millis(200));
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 100, "reason": "test" } }));
    let pong = mcp.request("ping", json!({}));
    assert_eq!(pong["result"], json!({}));
    mcp.send(&json!({ "jsonrpc": "2.0", "id": 101, "method": "tools/call",
                      "params": { "name": "wait_runs", "arguments": { "run_ids": [pending], "timeout": "3s" } } }));
    let resp = mcp.read();
    assert_eq!(
        resp["id"], 101,
        "the cancelled call 100 was not answered: {resp}"
    );
    assert_eq!(
        resp["result"]["structuredContent"]["pending"],
        json!([pending])
    );
    // Closing stdin ends the server.
    drop(mcp.stdin.take());
    let status = mcp.child.wait().expect("wait");
    assert!(status.success(), "{status:?}");
}

#[test]
fn mcp_read_only_and_auth() {
    let s = Server::start_with(Some("mcp-token"));
    let mut mcp = Mcp::spawn(&s, &["--read-only"]);
    mcp.initialize();
    let tools = mcp.request("tools/list", json!({}))["result"]["tools"].clone();
    let tools = tools.as_array().unwrap();
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true)
    );
    assert!(tools.iter().any(|t| t["name"] == "list_runs"));
    let resp = mcp.request(
        "tools/call",
        json!({ "name": "cancel_run", "arguments": { "run_id": "x" } }),
    );
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("cancel_run is not available: the server was started with --read-only"),
        "{resp}"
    );
    // The token from the environment is used.
    let stats = mcp.call("get_stats", json!({}));
    assert_eq!(stats["isError"], false, "{stats}");

    // Without it: a tool error with the server's 401 problem.
    let mut anon = Mcp::spawn_with_token(&s, &[], None);
    anon.initialize();
    let denied = anon.call("list_runs", json!({}));
    assert_eq!(denied["isError"], true);
    assert_eq!(denied["structuredContent"]["error"]["code"], "unauthorized");
    assert_eq!(denied["structuredContent"]["error"]["status"], 401);
    assert!(!denied.to_string().contains("mcp-token"));
}

#[test]
fn mcp_command_timeout_bounds_each_call() {
    let s = Server::start();
    let pending = s.start_run("idle");
    // As an option and as the environment variable an agent may have set
    // for the CLI.
    let mut flag = Mcp::spawn(&s, &["--command-timeout", "2s"]);
    let mut env = Mcp::spawn_with(&s, &[], None, |cmd| {
        cmd.env("CHIBITEMPO_COMMAND_TIMEOUT", "2s");
    });
    for mcp in [&mut flag, &mut env] {
        mcp.initialize();
        assert_eq!(mcp.call("get_stats", json!({}))["isError"], false);
    }
    std::thread::sleep(Duration::from_millis(2500));
    for mcp in [&mut flag, &mut env] {
        // Past the timeout since the start: calls still work.
        let stats = mcp.call("get_stats", json!({}));
        assert_eq!(stats["isError"], false, "{stats}");
        // A longer wait ends before the call's own deadline.
        let started = Instant::now();
        let w = mcp.call(
            "wait_runs",
            json!({ "run_ids": [pending], "timeout": "10s" }),
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(w["isError"], false, "{w}");
        assert_eq!(w["structuredContent"]["pending"], json!([pending]));
        // The result says the wait was cut short, not that it timed out.
        let note = w["structuredContent"]["note"].as_str().expect("a note");
        assert!(note.contains("cut short by --command-timeout"), "{note}");
    }
    let r = flag.call(
        "start_run",
        json!({ "workflow": "idle", "wait": true, "wait_timeout": "10s" }),
    );
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["run"]["status"], "pending");
    assert!(
        r["structuredContent"]["note"]
            .as_str()
            .unwrap()
            .contains("--command-timeout"),
        "{r}"
    );

    // A --command-timeout at or below half a second still waits for most of
    // it (the margin before the deadline shrinks with it), then says why
    // the wait ended.
    for limit in ["400ms", "200ms"] {
        let mut short = Mcp::spawn(&s, &["--command-timeout", limit]);
        short.initialize();
        let started = Instant::now();
        let w = short.call(
            "wait_runs",
            json!({ "run_ids": [pending], "timeout": "5s" }),
        );
        let took = started.elapsed();
        assert_eq!(w["isError"], false, "{limit}: {w}");
        assert_eq!(w["structuredContent"]["pending"], json!([pending]));
        let note = w["structuredContent"]["note"].as_str().expect("a note");
        assert!(note.contains("cut short by --command-timeout"), "{note}");
        let limit_ms: u64 = limit.trim_end_matches("ms").parse().unwrap();
        assert!(
            took >= Duration::from_millis(limit_ms / 2) && took < Duration::from_secs(2),
            "{limit}: {took:?}"
        );
    }
}

#[test]
fn mcp_calls_queue_for_slots_and_cancelling_frees_them() {
    let s = Server::start();
    let pending = s.start_run("idle");
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    #[cfg(target_os = "linux")]
    let idle_threads = mcp.threads();
    // 16 calls run at once; more wait for a slot instead of failing.
    for i in 0..16 {
        mcp.start_call(
            json!(format!("w{i}")),
            "wait_runs",
            json!({ "run_ids": [pending], "timeout": "1h" }),
        );
    }
    mcp.start_call(
        json!("queued-start"),
        "start_run",
        json!({ "workflow": "never-started" }),
    );
    mcp.start_call(json!("queued-stats"), "get_stats", json!({}));
    // The reader still answers at once, and nothing else has been answered.
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    #[cfg(target_os = "linux")]
    assert!(mcp.threads() >= idle_threads + 16);
    // A queued call that is cancelled never runs; cancelling a running one
    // gives its slot to the next in the queue.
    mcp.cancel(json!("queued-start"));
    mcp.cancel(json!("w0"));
    let resp = mcp.read();
    assert_eq!(resp["id"], "queued-stats", "{resp}");
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    // Cancelling stops the others (their threads and long-polls end) and
    // sends no responses; cancelling unknown or finished ids is ignored.
    for i in 1..16 {
        mcp.cancel(json!(format!("w{i}")));
    }
    for i in 0..100 {
        mcp.cancel(json!(format!("unknown{i}")));
    }
    let runs = mcp.call("list_runs", json!({ "workflow": "never-started" }));
    assert_eq!(runs["structuredContent"]["items"], json!([]), "{runs}");
    #[cfg(target_os = "linux")]
    {
        let deadline = Instant::now() + Duration::from_secs(8);
        while mcp.threads() > idle_threads {
            assert!(Instant::now() < deadline, "threads left: {}", mcp.threads());
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // Nothing was answered for the cancelled calls: the next message is the
    // pong.
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
}

/// A burst of short calls beyond the 16 slots is queued and served, none
/// refused as busy.
#[test]
fn mcp_bursts_of_calls_are_queued_not_refused() {
    let s = Server::start();
    let id = s.start_run("burst");
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    let lines: String = (0..40)
        .map(|i| {
            let call = json!({ "jsonrpc": "2.0", "id": i, "method": "tools/call",
                               "params": { "name": "get_run", "arguments": { "run_id": id } } });
            format!("{call}\n")
        })
        .collect();
    mcp.send_bytes(lines.as_bytes());
    let mut answered = std::collections::HashSet::new();
    for _ in 0..40 {
        let resp = mcp.read();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        assert_eq!(resp["result"]["structuredContent"]["id"], id.as_str());
        answered.insert(resp["id"].as_i64().expect("an id"));
    }
    assert_eq!(answered.len(), 40);
}

/// A call cancelled while blocked in a request gives its slot back at once;
/// its thread finishes in the background.
#[test]
fn mcp_cancelled_calls_blocked_in_a_request_free_their_slot() {
    // Answers `GET /v1/workers` (no workers), and nothing else.
    let (url, _) = threaded_fake_server(|line| {
        line.starts_with("GET /v1/workers")
            .then(|| http_answer("200 OK", "", r#"{"items":[]}"#))
    });
    let mut mcp = Mcp::spawn_at(&url, &[], None, |_| {});
    mcp.initialize();
    for i in 0..16 {
        mcp.start_call(json!(format!("h{i}")), "get_stats", json!({}));
    }
    // Every slot is held by a call blocked in its request: this one waits.
    mcp.start_call(json!("workers"), "list_workers", json!({}));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    let started = Instant::now();
    mcp.cancel(json!("h0"));
    let resp = mcp.read();
    assert_eq!(resp["id"], "workers", "{resp}");
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    assert!(started.elapsed() < Duration::from_secs(3));
    // The same for the others; none of them is answered.
    for i in 1..16 {
        mcp.cancel(json!(format!("h{i}")));
    }
    let started = Instant::now();
    for _ in 0..20 {
        let w = mcp.call("list_workers", json!({}));
        assert_eq!(w["isError"], false, "{w}");
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
}

#[test]
fn mcp_batches_run_calls_off_the_reader() {
    let s = Server::start();
    let pending = s.start_run("idle");
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize_with("2025-03-26");
    mcp.send(&json!([
        { "jsonrpc": "2.0", "id": "b1", "method": "tools/call",
          "params": { "name": "wait_runs", "arguments": { "run_ids": [pending], "timeout": "4s" } } },
        { "jsonrpc": "2.0", "id": "b2", "method": "ping" },
    ]));
    // A ping sent after the batch is answered at once, not after the wait.
    let started = Instant::now();
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    assert!(started.elapsed() < Duration::from_secs(1));
    // A cancelled batch member is left out of the batch's answer.
    mcp.cancel(json!("b1"));
    let batch = mcp.read();
    assert_eq!(
        batch,
        json!([{ "jsonrpc": "2.0", "id": "b2", "result": {} }]),
        "{batch}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn mcp_survives_invalid_utf8() {
    let s = Server::start();
    let pending = s.start_run("idle");
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    mcp.start_call(
        json!(50),
        "wait_runs",
        json!({ "run_ids": [pending], "timeout": "2s" }),
    );
    mcp.send_bytes(
        b"{\"jsonrpc\":\"2.0\",\"id\":51,\"method\":\"ping\",\"params\":{\"x\":\"\xff\"}}\n",
    );
    let resp = mcp.read();
    assert_eq!(
        (resp["error"]["code"].as_i64(), resp["id"].is_null()),
        (Some(-32700), true),
        "{resp}"
    );
    mcp.send_bytes(b"\xff\xfe garbage\n");
    assert_eq!(mcp.read()["error"]["code"], -32700);
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    // The call in progress is still answered.
    let resp = mcp.read();
    assert_eq!(resp["id"], 50);
    assert_eq!(
        resp["result"]["structuredContent"]["pending"],
        json!([pending])
    );
}

#[test]
fn mcp_answers_calls_in_progress_when_stdin_closes() {
    let s = Server::start();
    // A one-shot pipeline: the call is answered before the server exits.
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.start_call(json!(1), "get_stats", json!({}));
    drop(mcp.stdin.take());
    let resp = mcp.read();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    assert!(mcp.close().success());

    // A start_run waiting when stdin closes ends its wait early and reports
    // the run it started.
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    mcp.start_call(
        json!(3),
        "start_run",
        json!({ "workflow": "eof-probe", "wait": true, "wait_timeout": "30s" }),
    );
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    drop(mcp.stdin.take());
    let resp = mcp.read();
    assert_eq!(resp["id"], 3);
    let v = &resp["result"]["structuredContent"];
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    assert_eq!(v["created"], true);
    assert_eq!(v["run"]["workflow"], "eof-probe");
    assert!(
        v["note"].as_str().unwrap().contains("closed stdin"),
        "{resp}"
    );
    assert!(mcp.close().success());
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn mcp_start_run_reports_the_run_when_waiting_fails() {
    let s = Server::start();
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    mcp.start_call(
        json!(7),
        "start_run",
        json!({ "workflow": "dup-probe", "wait": true, "wait_timeout": "60s" }),
    );
    std::thread::sleep(Duration::from_millis(500));
    drop(s); // the server goes away during the wait
    let gone = Instant::now();
    let resp = mcp.read();
    // Retried for a few seconds, not until wait_timeout.
    assert!(gone.elapsed() < Duration::from_secs(15), "{resp}");
    assert_eq!(resp["id"], 7);
    let v = &resp["result"]["structuredContent"];
    // The run exists: the result has its id, so a retry need not start another.
    assert!(!v["run"]["id"].as_str().unwrap().is_empty(), "{resp}");
    assert_eq!(v["created"], true);
    assert!(v["wait_error"]["code"].is_string(), "{resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("do not start it again"), "{text}");
}

#[test]
fn mcp_results_are_compact_and_hint_at_missing_workers() {
    let s = Server::start();
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    // start_run does not echo the input; with no worker on the queue the run
    // stays pending, and the result says why.
    let r = mcp.call(
        "start_run",
        json!({ "workflow": "greet", "queue": "nope-queue", "input": { "name": "x".repeat(1000) },
                "wait": true, "wait_timeout": "1s" }),
    );
    assert_eq!(r["isError"], false, "{r}");
    let v = &r["structuredContent"];
    assert_eq!(v["run"]["status"], "pending");
    assert!(v["run"].get("input").is_none(), "{r}");
    assert!(!r.to_string().contains(&"x".repeat(1000)), "{r}");
    let hint = v["hint"].as_str().expect("a hint");
    assert!(
        hint.contains("nope-queue") && hint.contains("greet"),
        "{hint}"
    );
    assert!(v["note"].as_str().unwrap().contains("wait_timeout"), "{r}");
    let id = v["run"]["id"].as_str().unwrap().to_owned();
    let got = mcp.call("get_run", json!({ "run_id": id }));
    assert!(got["structuredContent"]["hint"].is_string(), "{got}");
    assert!(got["structuredContent"]["input"].is_object());
    let w = mcp.call("wait_runs", json!({ "run_ids": [id], "timeout": "0s" }));
    assert_eq!(w["structuredContent"]["pending"], json!([id]));
    assert!(w["structuredContent"]["hint"].is_string(), "{w}");

    // With a worker serving the workflow on the queue: no hint.
    s.start_run("served");
    s.lease("served");
    let r = mcp.call("start_run", json!({ "workflow": "served" }));
    assert_eq!(r["structuredContent"]["run"]["status"], "pending");
    assert!(r["structuredContent"].get("hint").is_none(), "{r}");

    // Stack traces (also those of wrapped step errors, as the SDK reports
    // them) are left out of lists and summaries, not out of get_run.
    let failed = s.start_run("stacky");
    let l = s.lease("stacky");
    s.post(
        &format!("/v1/runs/{failed}/fail"),
        json!({ "lease_id": l.lease_id,
                "error": { "name": "StepFailedError", "message": "boom",
                           "stack": "StepFailedError: boom\n    at file:///run.js:1:1",
                           "data": { "step_key": "parse", "attempts": 2,
                                     "error": { "name": "TypeError", "message": "boom",
                                                "stack": "TypeError: boom\n    at file:///step.js:1:1" } } } }),
    );
    let list = mcp.call("list_runs", json!({ "status": "failed", "limit": 1 }));
    let item = &list["structuredContent"]["items"][0];
    assert_eq!(item["error"]["message"], "boom");
    assert_eq!(item["error"]["data"]["error"]["message"], "boom");
    assert!(!item.to_string().contains("file:///"), "{item}");
    let full = mcp.call("get_run", json!({ "run_id": failed }));
    assert!(full["structuredContent"]["error"]["stack"].is_string());
    assert!(full["structuredContent"]["error"]["data"]["error"]["stack"].is_string());
    let summary = mcp.call("get_run", json!({ "run_id": failed, "summary": true }));
    assert!(
        !summary["structuredContent"]
            .to_string()
            .contains("file:///")
    );
    let w = mcp.call("wait_runs", json!({ "run_ids": [failed] }));
    let run = &w["structuredContent"]["runs"][0];
    assert_eq!(run["status"], "failed");
    assert!(!run.to_string().contains("file:///") && run.get("input").is_none());
}

#[test]
fn mcp_waits_report_progress_when_asked() {
    let s = Server::start();
    let a = s.start_run("first");
    let b = s.start_run("second");
    let mut mcp = Mcp::spawn(&s, &[]);
    mcp.initialize();
    mcp.send(&json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                      "params": { "name": "wait_runs", "arguments": { "run_ids": [a, b], "timeout": "20s" },
                                  "_meta": { "progressToken": "tok-1" } } }));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for workflow in ["first", "second"] {
                std::thread::sleep(Duration::from_millis(1500));
                let l = s.lease(workflow);
                s.complete_step(&l, "work", json!(1));
                s.complete(&l, json!(workflow));
            }
        });
        let mut notes = Vec::new();
        let resp = loop {
            let msg = mcp.read();
            if msg["method"] == "notifications/progress" {
                notes.push(msg["params"].clone());
            } else {
                break msg;
            }
        };
        assert_eq!(resp["id"], 9);
        assert_eq!(
            resp["result"]["structuredContent"]["runs"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let first = notes
            .iter()
            .find(|n| n["message"].as_str().unwrap().starts_with("1 of 2"))
            .unwrap_or_else(|| panic!("no progress for the first run: {notes:?}"));
        assert_eq!(first["progressToken"], "tok-1");
        assert_eq!(first["total"], 20.0);
        let progress: Vec<f64> = notes
            .iter()
            .map(|n| n["progress"].as_f64().unwrap())
            .collect();
        assert!(progress.windows(2).all(|w| w[0] < w[1]), "{progress:?}");
    });
}

#[test]
fn mcp_closed_stderr_is_harmless() {
    let s = Server::start();
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let mut mcp = Mcp::spawn_with(&s, &[], None, |cmd| {
        cmd.stderr(writer);
    });
    mcp.initialize();
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    // A response sent to the server is logged (to the closed stderr).
    mcp.send_raw(r#"{"jsonrpc":"2.0","id":"r","result":{}}"#);
    assert_eq!(mcp.call("get_stats", json!({}))["isError"], false);
    assert!(mcp.close().success());
}
