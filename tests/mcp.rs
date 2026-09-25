//! End-to-end tests of `chibitempo mcp`: the real binary speaking JSON-RPC
//! over stdio to a test client, against a real server.

mod cli_support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use cli_support::{BIN, Server};

/// A running `chibitempo mcp` and the client end of its stdio.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Mcp {
    fn spawn(s: &Server, extra: &[&str]) -> Mcp {
        Self::spawn_with_token(s, extra, s.token.as_deref())
    }

    fn spawn_with_token(s: &Server, extra: &[&str], token: Option<&str>) -> Mcp {
        let mut cmd = Command::new(BIN);
        cmd.arg("mcp")
            .args(extra)
            .env("CHIBITEMPO_URL", &s.url)
            .env_remove("CHIBITEMPO_AUTH_TOKEN")
            .env_remove("CHIBITEMPO_AUTH_TOKEN_FILE")
            .env_remove("CHIBITEMPO_ENV")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(t) = token {
            cmd.env("CHIBITEMPO_AUTH_TOKEN", t);
        }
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
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{line}").expect("write");
        stdin.flush().expect("flush");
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
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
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
    let list = mcp.call("list_runs", json!({ "workflow": "mcp-demo", "limit": 10 }));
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

    // wait_runs: a pending run times out, a missing one is reported.
    let pending = mcp.call(
        "start_run",
        json!({ "workflow": "idle", "delay": "1h", "timeout": 3_600_000 }),
    );
    let pending_id = pending["structuredContent"]["run"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(pending["structuredContent"]["run"]["timeout_ms"], 3_600_000);
    let w = mcp.call(
        "wait_runs",
        json!({ "run_ids": [id, pending_id, "nope"], "timeout": 300 }),
    );
    assert_eq!(w["isError"], false);
    assert_eq!(w["structuredContent"]["runs"][0]["id"], id.as_str());
    assert_eq!(w["structuredContent"]["missing"], json!(["nope"]));
    assert_eq!(w["structuredContent"]["pending"], json!([pending_id]));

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
    let paused = mcp.call("pause_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(paused["structuredContent"]["paused"], true);
    let fired = mcp.call("trigger_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(fired["structuredContent"]["run"]["schedule_id"], "nightly");
    let got = mcp.call("get_schedule", json!({ "schedule_id": "nightly" }));
    assert_eq!(
        got["structuredContent"]["last_run_id"],
        fired["structuredContent"]["run"]["id"]
    );
    let list = mcp.call("list_schedules", json!({}));
    assert_eq!(
        list["structuredContent"]["items"].as_array().unwrap().len(),
        1
    );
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
    // A batch (2025-03-26) answers every request in one array.
    mcp.send(&json!([
        { "jsonrpc": "2.0", "id": "a", "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": "b", "method": "tools/call", "params": { "name": "get_stats", "arguments": {} } },
    ]));
    let batch = mcp.read();
    let batch = batch.as_array().expect("array");
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[1]["result"]["isError"], false);
    // A long wait does not block other requests; a cancelled call gets no answer.
    let pending = s.start_run("idle");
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
