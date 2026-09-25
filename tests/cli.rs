//! End-to-end tests of the command line client: the real `chibitempo` binary
//! against a real server on a random port, in JSON and text mode, with every
//! exit code.

mod cli_support;

use std::time::Duration;

use serde_json::{Value, json};

use cli_support::{BIN, Server, run_cli};

fn ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|r| r["id"].as_str().expect("id").to_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// Help, guide, catalog
// ---------------------------------------------------------------------------

#[test]
fn guide_skill_and_command_catalog() {
    let s = Server::start();
    let guide = s.cli(&["guide"]);
    guide.ok();
    assert!(
        guide.stdout.starts_with("# chibitempo CLI guide"),
        "{}",
        guide.stdout
    );
    assert!(guide.stdout.contains("| 124 |"));

    let skill = s.cli(&["guide", "--skill"]);
    skill.ok();
    let file = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/skills/chibitempo/SKILL.md"
    ))
    .expect("SKILL.md");
    assert_eq!(skill.stdout, file);
    assert!(file.starts_with("---\nname: chibitempo\ndescription: "));

    let catalog = s.cli(&["commands", "--json"]);
    catalog.ok();
    let v = catalog.json();
    let commands = v["commands"].as_array().expect("commands");
    let leaves: Vec<&str> = commands
        .iter()
        .filter(|c| c["subcommands"].as_array().is_some_and(Vec::is_empty))
        .map(|c| c["command"].as_str().expect("path"))
        .collect();
    // Every client command is in the catalog and explained in the guide.
    for leaf in &leaves {
        let client = !["serve", "openapi", "healthcheck", "backup", "restore"]
            .iter()
            .any(|s| *leaf == format!("chibitempo {s}"));
        if client {
            assert!(
                guide.stdout.contains(leaf),
                "the guide does not mention {leaf}"
            );
        }
    }
    assert!(leaves.len() >= 35, "{leaves:?}");
    for c in commands {
        for a in c["options"]
            .as_array()
            .unwrap()
            .iter()
            .chain(c["arguments"].as_array().unwrap())
        {
            assert!(
                a["type"].is_string() && a["help"].is_string(),
                "{} {a}",
                c["command"]
            );
        }
    }
    assert_eq!(v["exit_codes"].as_array().unwrap().len(), 8);

    // Without --json: JSON when piped (auto), a table in text mode.
    s.cli(&["commands"]).ok().json();
    let text = s.cli(&["commands", "-o", "text"]);
    assert!(text.ok().stdout.contains("chibitempo run execute"));
    let jsonl = s.cli(&["commands", "-o", "jsonl"]);
    assert_eq!(jsonl.ok().jsonl().len(), commands.len());

    // Help is plain clap help with exit 0.
    let help = s.cli(&["run", "--help"]);
    assert!(help.ok().stdout.contains("execute"));
}

// ---------------------------------------------------------------------------
// Starting and inspecting runs
// ---------------------------------------------------------------------------

#[test]
fn start_describe_list_count() {
    let s = Server::start();

    // Inline input, text mode.
    let out = s.cli(&[
        "run",
        "start",
        "-w",
        "report",
        "-i",
        r#"{"user":"u-1","n":12345678901234567890123}"#,
        "-o",
        "text",
    ]);
    out.ok();
    assert!(out.stdout.contains("Started run"), "{}", out.stdout);
    assert!(
        out.stdout.contains(&format!("{}/#/runs/", s.url)),
        "{}",
        out.stdout
    );

    // Input from a file, metadata from stdin, idempotency key; JSON mode.
    let input = s.path("input.json");
    std::fs::write(&input, r#"{"from": "file"}"#).expect("write");
    let out = s.cli_with(
        &[
            "run",
            "start",
            "--workflow",
            "report",
            "--input",
            &format!("@{}", input.display()),
            "--metadata",
            "-",
            "--id",
            "report:1",
            "--queue",
            "reports",
            "--timeout",
            "1h",
        ],
        Some(r#"{"origin": "stdin"}"#),
        &[],
    );
    let started = out.ok().json();
    assert_eq!(started["created"], true);
    assert_eq!(started["run"]["input"], json!({"from": "file"}));
    assert_eq!(started["run"]["metadata"], json!({"origin": "stdin"}));
    assert_eq!(started["run"]["queue"], "reports");
    assert_eq!(started["run"]["timeout_ms"], 3_600_000);
    let id = started["run"]["id"].as_str().expect("id").to_owned();
    assert_eq!(started["dashboard_url"], format!("{}/#/runs/{id}", s.url));

    // The same key again returns the same run.
    let again = s.cli(&[
        "run",
        "start",
        "-w",
        "report",
        "--idempotency-key",
        "report:1",
    ]);
    assert_eq!(again.ok().json()["created"], false);
    assert_eq!(again.json()["run"]["id"], id.as_str());
    // ... and conflicts for another workflow (exit 4).
    let clash = s.cli(&[
        "run",
        "start",
        "-w",
        "other",
        "--idempotency-key",
        "report:1",
    ]);
    clash.code(4);
    assert_eq!(clash.error()["code"], "idempotency_conflict");
    assert_eq!(clash.error()["run_id"], id.as_str());

    // --input-file, --delay, --start-at.
    let out = s.cli(&[
        "run",
        "start",
        "-w",
        "later",
        "--input-file",
        input.to_str().unwrap(),
        "--delay",
        "10m",
    ]);
    let delayed = out.ok().json();
    assert_eq!(delayed["run"]["input"], json!({"from": "file"}));
    let out = s.cli(&[
        "run",
        "start",
        "-w",
        "later",
        "--start-at",
        "2099-01-01T09:00:00+09:00",
    ]);
    assert_eq!(
        out.ok().json()["run"]["wake_at"],
        "2099-01-01T00:00:00.000Z"
    );

    // Describe: JSON is the API's Run; text is a card; --raw; --summary.
    let run = s.cli(&["run", "describe", &id]).ok().json();
    assert_eq!(run["id"], id.as_str());
    assert_eq!(run["input"], json!({"from": "file"}));
    let keys: Vec<&String> = run.as_object().unwrap().keys().collect();
    assert_eq!(
        keys[..4],
        ["id", "workflow", "queue", "status"],
        "API key order"
    );
    let text = s.cli(&["run", "describe", &id, "-o", "text"]);
    for label in [
        "Run ID",
        "Workflow",
        "report",
        "Status",
        "pending",
        "Idem. key",
        "Timeout",
        "Dashboard",
    ] {
        assert!(text.ok().stdout.contains(label), "{label}: {}", text.stdout);
    }
    let raw = s.cli(&["run", "describe", &id, "--raw", "-o", "text"]);
    assert_eq!(raw.ok().json()["id"], id.as_str());
    let summary = s.cli(&["run", "get", &id, "--summary"]).ok().json();
    assert!(summary.get("input").is_none());
    let text = s.cli(&["run", "describe", &id, "--summary", "-o", "text"]);
    assert!(!text.ok().stdout.contains("Input"));
    assert_eq!(
        s.cli(&["run", "describe", &id, "-o", "jsonl"])
            .ok()
            .stdout
            .lines()
            .count(),
        1
    );

    // Unknown run: exit 3 with the server's problem.
    let missing = s.cli(&["run", "describe", "no-such-run"]);
    missing.code(3);
    let e = missing.error();
    assert_eq!(
        (e["code"].as_str(), e["status"].as_i64()),
        (Some("not_found"), Some(404))
    );
    assert_eq!(e["title"], "Not Found");
    let missing = s.cli(&["run", "describe", "no-such-run", "-o", "text"]);
    missing.code(3);
    assert!(
        missing
            .stderr
            .starts_with("error: run no-such-run not found (not_found, HTTP 404)")
    );

    // List with filters, in every format.
    let all = s.cli(&["run", "list"]).ok().json();
    assert_eq!(all["items"].as_array().unwrap().len(), 4);
    assert!(all["next_cursor"].is_null());
    let reports = s
        .cli(&["runs", "ls", "--workflow", "report", "--queue", "reports"])
        .ok()
        .json();
    assert_eq!(ids(&reports), vec![id.clone()]);
    let pending = s.cli(&["run", "list", "-s", "pending", "-o", "jsonl"]);
    assert_eq!(pending.ok().jsonl().len(), 4);
    let text = s.cli(&["run", "list", "-o", "text"]);
    assert!(text.ok().stdout.starts_with("RUN ID"), "{}", text.stdout);
    assert!(text.stdout.contains("wakes in"), "{}", text.stdout);
    let none = s.cli(&["run", "list", "--status", "failed", "-o", "text"]);
    assert_eq!(none.ok().stdout.trim(), "No runs.");
    assert_eq!(s.cli(&["run", "list", "-o", "none"]).ok().stdout, "");

    // Count.
    let count = s.cli(&["run", "count"]).ok().json();
    assert_eq!(count["total"], 4);
    assert_eq!(count["counts"]["pending"], 4);
    let by = s.cli(&["run", "count", "--by-workflow"]).ok().json();
    assert_eq!(by["workflows"].as_array().unwrap().len(), 2);
    let one = s.cli(&["run", "count", "-w", "later"]).ok().json();
    assert_eq!(
        (one["total"].as_i64(), one["workflow"].as_str()),
        (Some(2), Some("later"))
    );
    let text = s.cli(&["run", "count", "--by-workflow", "-o", "text"]);
    assert!(text.ok().stdout.contains("WORKFLOW"), "{}", text.stdout);
}

#[test]
fn invalid_input_is_a_usage_error() {
    let s = Server::start();
    for (args, needle) in [
        (
            &["run", "start", "-w", "x", "-i", "{oops"][..],
            "--input: invalid JSON",
        ),
        (
            &["run", "start", "-w", "x", "-i", "hello"][..],
            "double quotes",
        ),
        (
            &[
                "run",
                "start",
                "-w",
                "x",
                "--metadata",
                "@/nonexistent.json",
            ][..],
            "/nonexistent.json",
        ),
        (&["run", "start", "-w", "x", "--delay", "10"][..], "no unit"),
        (
            &["run", "start", "-w", "x", "--start-at", "tomorrow"][..],
            "RFC 3339",
        ),
        (
            &[
                "run",
                "start",
                "-w",
                "x",
                "--delay",
                "1m",
                "--start-at",
                "2030-01-01T00:00:00Z",
            ][..],
            "cannot be used with",
        ),
        (&["run", "describe"][..], "RUN_ID"),
        (&["run", "frobnicate"][..], "frobnicate"),
        (&["run", "list", "--limit", "0"][..], "--limit"),
        (&["schedule", "toggle", "x"][..], "--pause"),
    ] {
        let out = s.cli(args);
        out.code(2);
        let e = out.error();
        assert_eq!(e["code"], "usage", "{args:?}");
        assert!(e["status"].is_null());
        assert!(
            e["message"].as_str().unwrap().contains(needle)
                || e["hint"].as_str().unwrap_or_default().contains(needle),
            "{args:?}: {e}"
        );
    }
    // Both --input - and --metadata - cannot read stdin.
    let out = s.cli_with(
        &["run", "start", "-w", "x", "-i", "-", "--metadata", "-"],
        Some("{}"),
        &[],
    );
    out.code(2);
    assert!(
        out.error()["message"]
            .as_str()
            .unwrap()
            .contains("standard input")
    );
    // The server's own validation: 400 -> exit 2 with the problem.
    let long = "w".repeat(300);
    let out = s.cli(&["run", "start", "-w", &long]);
    out.code(2);
    assert_eq!(out.error()["code"], "invalid_request");
    assert_eq!(out.error()["status"], 400);
    // Usage errors in text mode are clap's.
    let out = s.cli(&["run", "describe", "-o", "text"]);
    out.code(2);
    assert!(out.stderr.starts_with("error:"), "{}", out.stderr);
    // Nothing was started.
    assert_eq!(s.cli(&["run", "count"]).ok().json()["total"], 0);
}

#[test]
fn list_follows_cursors_across_pages() {
    let s = Server::start();
    for _ in 0..512 {
        s.start_run("bulk");
    }
    let all = s.cli(&["run", "list", "--all", "-w", "bulk"]).ok().json();
    let all_ids = ids(&all);
    assert_eq!(all_ids.len(), 512);
    assert!(all["next_cursor"].is_null());
    let mut sorted = all_ids.clone();
    sorted.sort();
    sorted.reverse();
    assert_eq!(all_ids, sorted, "newest first, no duplicates");
    sorted.dedup();
    assert_eq!(sorted.len(), 512);

    // --limit beyond one page, then --cursor for the rest.
    let first = s.cli(&["run", "list", "--limit", "505"]).ok().json();
    assert_eq!(ids(&first), all_ids[..505]);
    let cursor = first["next_cursor"]
        .as_str()
        .expect("next_cursor")
        .to_owned();
    let rest = s
        .cli(&["run", "list", "--cursor", &cursor, "--limit", "100"])
        .ok()
        .json();
    assert_eq!(ids(&rest), all_ids[505..]);
    assert!(rest["next_cursor"].is_null());

    // jsonl streams items; text notes where to continue.
    assert_eq!(
        s.cli(&["run", "list", "--all", "-o", "jsonl"])
            .ok()
            .jsonl()
            .len(),
        512
    );
    let text = s.cli(&["run", "list", "--limit", "3", "-o", "text"]);
    assert_eq!(text.ok().stdout.lines().count(), 4);
    assert!(text.stderr.contains("--cursor"), "{}", text.stderr);
}

// ---------------------------------------------------------------------------
// Waiting and following: exit codes 0, 1, 124
// ---------------------------------------------------------------------------

#[test]
fn execute_follows_a_run_to_its_result() {
    let s = Server::start();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let l = s.lease("greet");
            s.complete_step(&l, "build", json!({ "rows": 3 }));
            std::thread::sleep(Duration::from_millis(300));
            s.complete_step(&l, "send", Value::Null);
            s.complete(&l, json!({ "sent": true }));
        });
        let out = s.cli(&[
            "run",
            "execute",
            "-w",
            "greet",
            "-i",
            r#"{"user":"u-1"}"#,
            "-o",
            "text",
        ]);
        out.ok();
        for needle in [
            "Running",
            "run.created",
            "run.started",
            "step.completed",
            "build",
            "send",
            "run.completed",
            "Result",
            "{\"sent\":true}",
        ] {
            assert!(out.stdout.contains(needle), "{needle}: {}", out.stdout);
        }
    });

    // JSON: the final run; jsonl: each event, then the final run; exit 1 on failure.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let l = s.lease("flaky");
            s.fail_step(&l, "call", "boom");
            s.fail(&l, "step call failed: boom");
        });
        let out = s.cli(&["run", "execute", "-w", "flaky", "-o", "jsonl"]);
        out.code(1);
        let lines = out.jsonl();
        let types: Vec<&str> = lines[..lines.len() - 1]
            .iter()
            .map(|e| e["type"].as_str().expect("event type"))
            .collect();
        assert_eq!(
            types,
            ["run.created", "run.started", "step.failed", "run.failed"]
        );
        assert_eq!(lines.last().unwrap()["status"], "failed");
        let e = out.error();
        assert_eq!(e["code"], "run_failed");
        assert_eq!(e["run_status"], "failed");
        assert_eq!(e["run_error"]["message"], "step call failed: boom");
    });
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let l = s.lease("quick");
            s.complete(&l, json!(42));
        });
        let out = s.cli(&["run", "execute", "-w", "quick"]);
        let run = out.ok().json();
        assert_eq!(
            (run["status"].as_str(), run["output"].as_i64()),
            (Some("completed"), Some(42))
        );
    });

    // Nobody works on it: --command-timeout ends the command with 124.
    let out = s.cli(&["run", "execute", "-w", "nobody", "--command-timeout", "1s"]);
    out.code(124);
    assert_eq!(out.error()["code"], "command_timeout");
}

#[test]
fn result_and_wait_exit_codes() {
    let s = Server::start();
    let done = s.completed_run("job", json!({ "answer": 42 }));
    let failed = s.failed_run("job", "boom");
    let cancelled = s.start_run("job");
    s.cli(&["run", "cancel", &cancelled, "--reason", "not needed"])
        .ok();
    let pending = s.start_run("idle");

    let out = s.cli(&["run", "result", &done]);
    assert_eq!(out.ok().json(), json!({ "answer": 42 }));
    let out = s.cli(&["run", "result", &done, "-o", "text"]);
    assert!(out.ok().stdout.contains("\"answer\": 42"));
    let out = s.cli(&["run", "result", &failed]);
    out.code(1);
    assert_eq!(out.stdout, "");
    assert_eq!(out.error()["code"], "run_failed");
    let out = s.cli(&["run", "result", &cancelled, "-o", "text"]);
    out.code(1);
    assert!(
        out.stderr.contains("cancelled") && out.stderr.contains("not needed"),
        "{}",
        out.stderr
    );
    let out = s.cli(&["run", "result", &pending, "--timeout", "500ms"]);
    out.code(124);
    assert_eq!(out.error()["code"], "wait_timeout");
    let out = s.cli(&["run", "result", "no-such-run"]);
    out.code(3);

    // wait: {runs, missing, pending}.
    let out = s.cli(&["run", "wait", &done]);
    let w = out.ok().json();
    assert_eq!(w["runs"][0]["output"], json!({ "answer": 42 }));
    assert_eq!(
        (
            w["missing"].as_array().unwrap().len(),
            w["pending"].as_array().unwrap().len()
        ),
        (0, 0)
    );
    let out = s.cli(&["run", "wait", &done, &failed]);
    out.code(1);
    assert_eq!(out.json()["runs"].as_array().unwrap().len(), 2);
    let out = s.cli(&["run", "wait", &done, &pending, "--timeout", "1s"]);
    out.code(124);
    assert_eq!(out.json()["pending"], json!([pending]));
    assert_eq!(out.error()["run_ids"], json!([pending]));
    let out = s.cli(&["run", "wait", &done, "no-such-run"]);
    out.code(3);
    assert_eq!(out.json()["missing"], json!(["no-such-run"]));
    let out = s.cli(&[
        "run",
        "wait",
        &done,
        &failed,
        &pending,
        "--timeout",
        "300ms",
        "-o",
        "text",
    ]);
    out.code(124);
    for needle in ["completed", "failed", "unfinished", "boom"] {
        assert!(out.stdout.contains(needle), "{needle}: {}", out.stdout);
    }

    // A run finishing while waited for.
    let later = s.start_run("later");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            let l = s.lease("later");
            s.complete(&l, json!("done"));
        });
        let out = s.cli(&["run", "wait", &later, "--timeout", "30s"]);
        assert_eq!(out.ok().json()["runs"][0]["output"], "done");
    });
}

// ---------------------------------------------------------------------------
// Control: cancel, retry, delete, batches, signals
// ---------------------------------------------------------------------------

#[test]
fn cancel_retry_delete_single_and_batch() {
    let s = Server::start();
    let done = s.completed_run("job", json!(1));
    let failed = s.failed_run("job", "boom");
    let a = s.start_run("stale");
    let b = s.start_run("stale");
    let c = s.start_run("stale");

    // Single run: the API's Run.
    let out = s.cli(&["run", "cancel", &a, "--reason", "obsolete"]);
    let run = out.ok().json();
    assert_eq!(run["status"], "cancelled");
    assert_eq!(run["error"]["message"], "obsolete");
    let out = s.cli(&["run", "cancel", &a, "-o", "text"]); // idempotent
    assert!(out.ok().stdout.contains("Cancelled run"), "{}", out.stdout);
    let out = s.cli(&["run", "cancel", &done]);
    out.code(4);
    assert_eq!(out.error()["code"], "invalid_state");
    let out = s.cli(&["run", "retry", &failed, "-o", "text"]);
    assert!(out.ok().stdout.contains("pending"), "{}", out.stdout);
    s.cli(&["run", "retry", &failed]).code(4); // already pending
    let out = s.cli(&["run", "delete", &failed]);
    out.code(4);
    let out = s.cli(&["run", "delete", &done]);
    assert_eq!(out.ok().json(), json!({ "deleted": true, "run_id": done }));
    s.cli(&["run", "describe", &done]).code(3);
    s.cli(&["run", "delete", &done, "-o", "text"]).code(3);

    // Batch mode: filters need --yes; --dry-run lists.
    let out = s.cli(&["run", "cancel", "--workflow", "stale"]);
    out.code(2);
    assert_eq!(out.error()["matched"], 2);
    let out = s.cli(&["run", "cancel", "--workflow", "stale", "--dry-run"]);
    let report = out.ok().json();
    assert_eq!(
        (report["dry_run"].as_bool(), report["matched"].as_i64()),
        (Some(true), Some(2))
    );
    let out = s.cli(&[
        "run",
        "cancel",
        "--workflow",
        "stale",
        "--dry-run",
        "-o",
        "text",
    ]);
    assert!(
        out.ok().stdout.contains("Would cancel 2 run(s)"),
        "{}",
        out.stdout
    );
    assert_eq!(
        s.cli(&["run", "count", "-w", "stale"]).ok().json()["counts"]["pending"],
        2
    );
    let out = s.cli(&[
        "run", "cancel", "-w", "stale", "--yes", "--reason", "cleanup",
    ]);
    let report = out.ok().json();
    assert_eq!(
        (report["succeeded"].as_i64(), report["failed"].as_i64()),
        (Some(2), Some(0))
    );
    assert!(
        report["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "cancelled")
    );

    // Several ids: a report, and the first failure's exit code.
    let out = s.cli(&["run", "retry", &b, &c, "-o", "text"]);
    assert!(
        out.ok().stdout.contains("2 succeeded, 0 failed"),
        "{}",
        out.stdout
    );
    let out = s.cli(&["run", "cancel", &b, "no-such-run"]);
    out.code(3);
    let report = out.json();
    assert_eq!(
        (report["succeeded"].as_i64(), report["failed"].as_i64()),
        (Some(1), Some(1))
    );
    assert_eq!(report["results"][1]["error"]["code"], "not_found");
    let out = s.cli(&["run", "retry", &b, &c, "--dry-run"]);
    assert_eq!(out.ok().json()["results"][0]["status"], "cancelled");

    // Batch delete of what is finished.
    let out = s.cli(&[
        "run",
        "delete",
        "--status",
        "cancelled",
        "--yes",
        "-o",
        "text",
    ]);
    assert!(out.ok().stdout.contains("2 succeeded"), "{}", out.stdout);
    assert_eq!(s.cli(&["run", "count"]).ok().json()["total"], 2);

    // Ids and filters together, or neither: usage errors.
    s.cli(&["run", "cancel", &c, "--workflow", "stale"]).code(2);
    s.cli(&["run", "delete"]).code(2);
}

#[test]
fn signals_steps_history_and_trace() {
    let s = Server::start();
    // A parent run that starts two children and waits for a signal.
    let parent_id = s.start_run("parent");
    let l = s.lease("parent");
    let child_a = s.invoke(&l, "resize", "child");
    let child_b = s.invoke(&l, "notify", "child");
    s.wait_signal(&l, "approval", "approve");
    s.suspend(&l);

    let out = s.cli(&[
        "run",
        "signal",
        &parent_id,
        "--name",
        "approve",
        "-i",
        r#"{"by":"alice"}"#,
        "--idempotency-key",
        "approve:1",
    ]);
    let sig = out.ok().json();
    assert_eq!(
        (
            sig["delivered_to_step"].as_str(),
            sig["duplicate"].as_bool()
        ),
        (Some("approval"), Some(false))
    );
    let out = s.cli(&[
        "run",
        "signal",
        &parent_id,
        "-n",
        "approve",
        "--idempotency-key",
        "approve:1",
        "-o",
        "text",
    ]);
    assert!(out.ok().stdout.contains("duplicate"), "{}", out.stdout);
    let payload = s.path("payload.json");
    std::fs::write(&payload, "[1,2]").expect("write");
    let out = s.cli(&[
        "run",
        "signal",
        &parent_id,
        "-n",
        "later",
        "--input-file",
        payload.to_str().unwrap(),
        "-o",
        "text",
    ]);
    assert!(out.ok().stdout.contains("buffered"), "{}", out.stdout);
    s.cli(&["run", "signal", "no-such-run", "-n", "x"]).code(3);

    // Steps.
    let steps = s.cli(&["run", "steps", &parent_id]).ok().json();
    let keys: Vec<&str> = steps["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["resize", "notify", "approval"]);
    let resolved = s
        .cli(&["run", "steps", &parent_id, "--after-seq", "0"])
        .ok()
        .json();
    assert_eq!(resolved["items"].as_array().unwrap().len(), 1);
    let text = s.cli(&["run", "steps", &parent_id, "-o", "text"]);
    for needle in [
        "SEQ",
        "resize",
        "invoke",
        "waiting",
        &child_a,
        "approval",
        "completed",
    ] {
        assert!(
            text.ok().stdout.contains(needle),
            "{needle}: {}",
            text.stdout
        );
    }
    assert_eq!(
        s.cli(&["run", "steps", &parent_id, "-o", "jsonl"])
            .ok()
            .jsonl()
            .len(),
        3
    );

    // Trace: the parent and its children.
    let tree = s.cli(&["run", "trace", &parent_id]).ok().json();
    assert_eq!(tree["run"]["id"], parent_id.as_str());
    let kids: Vec<&str> = tree["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["run"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(kids, [child_a.as_str(), child_b.as_str()]);
    let text = s.cli(&["run", "trace", &parent_id, "-o", "text"]);
    assert!(
        text.ok().stdout.contains("├── child  [resize]"),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.contains("└── child  [notify]"),
        "{}",
        text.stdout
    );
    assert_eq!(
        s.cli(&["run", "list", "--parent", &parent_id]).ok().json()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // History.
    let events = s.cli(&["run", "show", &parent_id]).ok().json();
    let types: Vec<&str> = events["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        &types[..3],
        ["run.created", "run.started", "step.child_started"]
    );
    assert!(types.contains(&"signal.received"));
    let limited = s
        .cli(&["run", "events", &parent_id, "--limit", "2"])
        .ok()
        .json();
    assert_eq!(limited["items"].as_array().unwrap().len(), 2);
    let after = limited["next_after"].as_i64().expect("next_after");
    let rest = s.cli(&[
        "run",
        "show",
        &parent_id,
        "--after",
        &after.to_string(),
        "-o",
        "jsonl",
    ]);
    assert_eq!(rest.ok().jsonl().len(), types.len() - 2);
    let text = s.cli(&["run", "show", &parent_id, "-o", "text"]);
    assert!(
        text.ok().stdout.contains("step.child_started"),
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("+0.000s"), "{}", text.stdout);

    // --follow ends when the run and --follow of trace when all runs finish.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..2 {
                let child = s.lease("child");
                s.complete(&child, json!("ok"));
            }
            std::thread::sleep(Duration::from_millis(300));
            let l = s.lease("parent");
            s.complete(&l, json!({ "done": true }));
        });
        let out = s.cli(&[
            "run",
            "show",
            &parent_id,
            "--follow",
            "-o",
            "jsonl",
            "--command-timeout",
            "30s",
        ]);
        let lines = out.ok().jsonl();
        assert_eq!(lines.last().unwrap()["type"], "run.completed");
    });
    let out = s.cli(&[
        "run",
        "trace",
        &parent_id,
        "--follow",
        "--command-timeout",
        "30s",
    ]);
    let tree = out.ok().json();
    assert!(
        tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["run"]["status"] == "completed")
    );
    let out = s.cli(&["run", "show", &parent_id, "--follow", "-o", "text"]);
    assert!(out.ok().stdout.contains("run.completed"));
    let out = s.cli(&["run", "show", &parent_id, "--follow"]);
    assert!(out.ok().json()["items"].as_array().unwrap().len() >= types.len());
}

// ---------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------

#[test]
fn schedules() {
    let s = Server::start();
    let out = s.cli(&[
        "schedule",
        "create",
        "nightly",
        "--cron",
        "30 3 * * *",
        "--tz",
        "Asia/Tokyo",
        "-w",
        "backup",
        "-i",
        r#"{"dir":"/srv"}"#,
        "--overlap",
        "allow",
        "--catchup-window",
        "2h",
    ]);
    let sched = out.ok().json();
    assert_eq!(sched["id"], "nightly");
    assert_eq!(sched["timezone"], "Asia/Tokyo");
    assert_eq!(sched["overlap_policy"], "allow");
    assert_eq!(sched["catchup_window_ms"], 7_200_000);
    assert_eq!(sched["input"], json!({"dir": "/srv"}));

    // create again: exit 4; update of a missing one: exit 3.
    let out = s.cli(&[
        "schedule",
        "create",
        "nightly",
        "--cron",
        "0 1 * * *",
        "-w",
        "backup",
    ]);
    out.code(4);
    assert_eq!(out.error()["code"], "already_exists");
    s.cli(&["schedule", "update", "missing", "--cron", "0 1 * * *"])
        .code(3);

    // update changes only what is given.
    let out = s.cli(&[
        "schedule",
        "update",
        "nightly",
        "--cron",
        "0 4 * * *",
        "--timeout",
        "2h",
        "-o",
        "text",
    ]);
    assert!(
        out.ok().stdout.contains("Updated schedule"),
        "{}",
        out.stdout
    );
    let sched = s.cli(&["schedule", "describe", "nightly"]).ok().json();
    assert_eq!(sched["cron"], "0 4 * * *");
    assert_eq!(sched["workflow"], "backup");
    assert_eq!(sched["input"], json!({"dir": "/srv"}));
    assert_eq!(sched["overlap_policy"], "allow");
    assert_eq!(sched["timeout_ms"], 7_200_000);
    let out = s.cli(&[
        "schedule",
        "update",
        "nightly",
        "--timeout",
        "0",
        "--input",
        "null",
    ]);
    let sched = out.ok().json();
    assert!(
        sched["timeout_ms"].is_null() && sched["input"].is_null(),
        "{sched}"
    );

    // upsert replaces and is idempotent.
    let out = s.cli(&[
        "schedule", "upsert", "hourly", "--cron", "@hourly", "-w", "ping", "--paused",
    ]);
    assert_eq!(out.ok().json()["paused"], true);
    let out = s.cli(&[
        "schedule", "upsert", "hourly", "--cron", "@hourly", "-w", "ping", "-o", "text",
    ]);
    assert!(
        out.ok().stdout.contains("Replaced schedule"),
        "{}",
        out.stdout
    );
    assert_eq!(
        s.cli(&["schedule", "get", "hourly"]).ok().json()["paused"],
        true,
        "paused is kept"
    );

    // list, describe (text).
    let list = s.cli(&["schedules", "list"]).ok().json();
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["hourly", "nightly"]);
    let text = s.cli(&["schedule", "ls", "-o", "text"]);
    for needle in [
        "SCHEDULE",
        "hourly",
        "paused",
        "nightly",
        "active",
        "Asia/Tokyo",
    ] {
        assert!(
            text.ok().stdout.contains(needle),
            "{needle}: {}",
            text.stdout
        );
    }
    let text = s.cli(&["schedule", "describe", "nightly", "-o", "text"]);
    assert!(
        text.ok().stdout.contains("0 4 * * *  (Asia/Tokyo)"),
        "{}",
        text.stdout
    );
    assert_eq!(
        s.cli(&["schedule", "list", "-o", "jsonl"])
            .ok()
            .jsonl()
            .len(),
        2
    );

    // toggle.
    let out = s.cli(&[
        "schedule",
        "toggle",
        "nightly",
        "--pause",
        "--reason",
        "migration",
        "-o",
        "text",
    ]);
    assert!(
        out.ok()
            .stdout
            .contains("Paused schedule (reason: migration)"),
        "{}",
        out.stdout
    );
    assert_eq!(
        s.cli(&["schedule", "describe", "nightly"]).ok().json()["paused"],
        true
    );
    let out = s.cli(&["schedule", "toggle", "nightly", "--unpause"]);
    let sched = out.ok().json();
    assert_eq!(sched["paused"], false);
    assert!(sched["next_fire_at"].is_string());

    // trigger: a run with the schedule's id.
    let out = s.cli(&["schedule", "trigger", "nightly"]);
    let started = out.ok().json();
    assert_eq!(started["run"]["schedule_id"], "nightly");
    assert_eq!(started["run"]["workflow"], "backup");
    assert!(
        started["dashboard_url"]
            .as_str()
            .unwrap()
            .contains("#/runs/")
    );
    let out = s.cli(&["schedule", "trigger", "nightly", "-o", "text"]);
    assert!(out.ok().stdout.contains("Started run"));
    assert_eq!(
        s.cli(&["run", "list", "--schedule", "nightly"]).ok().json()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Invalid definitions: the server's 400.
    let out = s.cli(&[
        "schedule",
        "upsert",
        "bad",
        "--cron",
        "not a cron",
        "-w",
        "x",
    ]);
    out.code(2);
    assert_eq!(out.error()["code"], "invalid_request");

    // delete.
    let out = s.cli(&[
        "schedule", "create", "weekly", "--cron", "@weekly", "-w", "report", "-o", "text",
    ]);
    assert!(
        out.ok().stdout.contains("Created schedule"),
        "{}",
        out.stdout
    );
    let out = s.cli(&["schedule", "delete", "weekly", "-o", "text"]);
    assert_eq!(out.ok().stdout.trim(), "Deleted schedule weekly");
    let out = s.cli(&["schedule", "delete", "hourly"]);
    assert_eq!(
        out.ok().json(),
        json!({ "deleted": true, "schedule_id": "hourly" })
    );
    let out = s.cli(&["schedule", "delete", "hourly", "-o", "text"]);
    out.code(3);
    s.cli(&["schedule", "describe", "hourly"]).code(3);
    s.cli(&["schedule", "trigger", "hourly"]).code(3);
}

// ---------------------------------------------------------------------------
// Workers, status, api
// ---------------------------------------------------------------------------

#[test]
fn workers_status_and_the_api_escape_hatch() {
    let s = Server::start();
    assert_eq!(
        s.cli(&["worker", "list"]).ok().json(),
        json!({ "items": [] })
    );
    let text = s.cli(&["workers", "ls", "-o", "text"]);
    assert!(text.ok().stdout.contains("No workers"));
    s.post("/v1/worker/poll", json!({ "worker_id": "w-1", "queue": "q1", "workflows": [{ "name": "a" }, { "name": "b" }], "wait_ms": 0 }));
    let workers = s.cli(&["worker", "list"]).ok().json();
    assert_eq!(workers["items"][0]["worker_id"], "w-1");
    let text = s.cli(&["worker", "list", "-o", "text"]);
    assert!(text.ok().stdout.contains("a,b"), "{}", text.stdout);

    let status = s.cli(&["server", "status"]).ok().json();
    assert_eq!(
        (status["reachable"].as_bool(), status["ready"].as_bool()),
        (Some(true), Some(true))
    );
    assert_eq!(status["auth"], "ok");
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["workers"], 1);
    // localhost resolves to loopback without a name lookup.
    let local = s.url.replace("127.0.0.1", "localhost");
    let status = s
        .cli(&["server", "status", "--address", &local])
        .ok()
        .json();
    assert_eq!(status["url"], local.as_str());
    let text = s.cli(&["server", "status", "-o", "text"]);
    assert!(
        text.ok().stdout.contains("no token needed"),
        "{}",
        text.stdout
    );

    // api: bodies as returned, errors as problems.
    let stats = s.cli(&["api", "GET", "/v1/stats"]).ok().json();
    assert_eq!(stats["workers"], 1);
    let out = s.cli(&["api", "post", "/v1/runs", "-d", r#"{"workflow":"via-api"}"#]);
    assert_eq!(out.ok().json()["created"], true);
    let body = s.path("body.json");
    std::fs::write(&body, r#"{"workflow":"via-file"}"#).expect("write");
    let out = s.cli(&[
        "api",
        "POST",
        "/v1/runs",
        "--data",
        &format!("@{}", body.display()),
        "--include",
    ]);
    let wrapped = out.ok().json();
    assert_eq!(wrapped["status"], 201);
    assert_eq!(wrapped["body"]["run"]["workflow"], "via-file");
    let out = s.cli_with(
        &["api", "POST", "/v1/runs", "-d", "-"],
        Some(r#"{"workflow":"via-stdin"}"#),
        &[],
    );
    out.ok();
    let listed = s
        .cli(&[
            "api",
            "GET",
            "/v1/runs?workflow=via-stdin&limit=1",
            "-o",
            "jsonl",
        ])
        .ok()
        .json();
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    let out = s.cli(&["api", "GET", "/healthz"]);
    assert_eq!(out.ok().stdout, "ok");
    let out = s.cli(&["api", "GET", "/v1/runs/nope"]);
    out.code(3);
    assert_eq!(out.error()["code"], "not_found");
    let out = s.cli(&["api", "DELETE", "/v1/stats"]);
    out.code(2);
    assert_eq!(out.error()["code"], "method_not_allowed");
    let out = s.cli(&["api", "GET", "/v1/runs/nope", "--include"]);
    out.code(3);
    assert_eq!(out.json()["status"], 404);
    s.cli(&["api", "FETCH", "/v1/stats"]).code(2);
    s.cli(&["api", "GET", "v1/stats"]).code(2);
    s.cli(&["api", "GET", "/v1/stats", "-d", "{}"]).code(2);
    let text = s.cli(&["api", "GET", "/v1/workers", "-o", "text"]);
    assert!(
        text.ok().stdout.contains("\"worker_id\": \"w-1\""),
        "{}",
        text.stdout
    );
}

#[test]
fn connection_failures_and_command_timeouts() {
    let config = std::env::temp_dir().join("chibitempo-cli-test-none.json");
    // Nothing listens on port 1.
    let out = run_cli(
        &["run", "list", "--address", "http://127.0.0.1:1"],
        None,
        &[],
        &config,
    );
    out.code(6);
    let e = out.error();
    assert_eq!(e["code"], "connection_failed");
    assert!(e["message"].as_str().unwrap().contains("server start-dev"));
    let out = run_cli(
        &["server", "status", "-o", "text"],
        None,
        &[("CHIBITEMPO_URL", "http://127.0.0.1:1")],
        &config,
    );
    out.code(6);
    assert!(out.stdout.contains("unreachable"), "{}", out.stdout);
    let out = run_cli(
        &["run", "list", "--url", "127.0.0.1:7777"],
        None,
        &[],
        &config,
    );
    out.code(2);
    assert!(out.error()["message"].as_str().unwrap().contains("http://"));
    if !cfg!(feature = "tls") {
        let out = run_cli(
            &["run", "list", "--url", "https://example.com"],
            None,
            &[],
            &config,
        );
        out.code(2);
        assert!(
            out.error()["message"]
                .as_str()
                .unwrap()
                .contains("--features tls")
        );
    }
    // --command-timeout bounds retries of an unreachable server too.
    let started = std::time::Instant::now();
    let out = run_cli(
        &[
            "run",
            "list",
            "--address",
            "http://127.0.0.1:1",
            "--command-timeout",
            "300ms",
        ],
        None,
        &[],
        &config,
    );
    assert!(matches!(out.code, 6 | 124), "{out:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    // -o none prints nothing but the exit code tells.
    let out = run_cli(
        &[
            "run",
            "list",
            "--address",
            "http://127.0.0.1:1",
            "-o",
            "none",
        ],
        None,
        &[],
        &config,
    );
    assert_eq!((out.code, out.stdout.as_str()), (6, ""));
}

// ---------------------------------------------------------------------------
// Authentication, token files, named environments
// ---------------------------------------------------------------------------

const TOKEN: &str = "s3cret-Token-4ee1b1";

#[test]
fn tokens_are_sent_and_never_printed() {
    let s = Server::start_with(Some(TOKEN));
    let url = s.url.clone();
    let config = s.path("cli-config.json");
    let no_token = [("CHIBITEMPO_URL", url.as_str())];

    // No token: exit 5.
    let out = run_cli(&["run", "list"], None, &no_token, &config);
    out.code(5);
    assert_eq!(out.error()["code"], "unauthorized");
    let out = run_cli(&["server", "status"], None, &no_token, &config);
    out.code(5);
    assert_eq!(out.json()["auth"], "unauthorized");
    let out = run_cli(
        &["server", "status", "-o", "text"],
        None,
        &no_token,
        &config,
    );
    assert!(out.stdout.contains("a token is required"), "{}", out.stdout);

    // A token file (flag or variable) and the variable itself.
    let token_file = s.path("token");
    std::fs::write(&token_file, format!("{TOKEN}\n")).expect("write");
    let tf = token_file.to_str().unwrap();
    run_cli(
        &["run", "list", "--token-file", tf],
        None,
        &no_token,
        &config,
    )
    .ok();
    run_cli(
        &["run", "list"],
        None,
        &[("CHIBITEMPO_URL", &url), ("CHIBITEMPO_AUTH_TOKEN_FILE", tf)],
        &config,
    )
    .ok();
    run_cli(
        &["run", "list"],
        None,
        &[("CHIBITEMPO_URL", &url), ("CHIBITEMPO_AUTH_TOKEN", TOKEN)],
        &config,
    )
    .ok();
    let status = run_cli(
        &["server", "status", "--token", TOKEN],
        None,
        &no_token,
        &config,
    );
    assert_eq!(status.ok().json()["token_sent"], true);

    // Wrong token: exit 5; empty or missing token file: exit 2.
    let out = run_cli(
        &["run", "list", "--token", "wrong"],
        None,
        &no_token,
        &config,
    );
    out.code(5);
    let empty = s.path("empty");
    std::fs::write(&empty, "\n").expect("write");
    let out = run_cli(
        &["run", "list", "--token-file", empty.to_str().unwrap()],
        None,
        &no_token,
        &config,
    );
    out.code(2);
    assert_eq!(out.error()["code"], "config");
    run_cli(
        &["run", "list", "--token-file", "/nonexistent/token"],
        None,
        &no_token,
        &config,
    )
    .code(2);
    run_cli(
        &["run", "list", "--token", TOKEN, "--token-file", tf],
        None,
        &no_token,
        &config,
    )
    .code(2);

    // The token appears in no output of any command, success or failure.
    let with_token = [
        ("CHIBITEMPO_URL", url.as_str()),
        ("CHIBITEMPO_AUTH_TOKEN", TOKEN),
    ];
    let run = run_cli(
        &["run", "start", "-w", "secretive"],
        None,
        &with_token,
        &config,
    );
    let id = run.ok().json()["run"]["id"].as_str().unwrap().to_owned();
    let mut outputs = vec![run];
    for args in [
        &["server", "status"][..],
        &["server", "status", "-o", "text"][..],
        &["run", "describe", &id, "-o", "text"][..],
        &["run", "describe", "nope"][..],
        &["run", "list", "-o", "text"][..],
        &["api", "GET", "/v1/stats", "--include"][..],
        &["run", "list", "--address", "http://127.0.0.1:1"][..],
        &["run", "start"][..],
        &["run", "start", "-w", "x", "--token", "wrong"][..],
        &["commands", "--json"][..],
        &["run", "--help"][..],
    ] {
        outputs.push(run_cli(args, None, &with_token, &config));
    }
    for out in &outputs {
        assert!(
            !out.stdout.contains(TOKEN) && !out.stderr.contains(TOKEN),
            "token leaked: {out:?}"
        );
    }

    // Named environments: URL and token file per name, file mode 0600.
    let out = run_cli(
        &["env", "set", "local", "--url", &url, "--token-file", tf],
        None,
        &[],
        &config,
    );
    assert_eq!(out.ok().json()["has_token"], false);
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(&config).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    run_cli(&["run", "list", "--env", "local"], None, &[], &config).ok();
    run_cli(
        &["run", "list"],
        None,
        &[("CHIBITEMPO_ENV", "local")],
        &config,
    )
    .ok();
    // --env replaces the ambient variables; explicit flags win over it.
    run_cli(
        &["run", "list", "--env", "local"],
        None,
        &[("CHIBITEMPO_URL", "http://127.0.0.1:1")],
        &config,
    )
    .ok();
    run_cli(
        &[
            "run",
            "list",
            "--env",
            "local",
            "--address",
            "http://127.0.0.1:1",
        ],
        None,
        &[],
        &config,
    )
    .code(6);
    let got = run_cli(&["env", "get", "local"], None, &[], &config)
        .ok()
        .json();
    assert_eq!(got["url"], url.as_str());
    assert_eq!(got["token_file"], tf);
    // A stored token is used but never shown.
    let out = run_cli(
        &["env", "set", "inline", "--url", &url, "--token", TOKEN],
        None,
        &[],
        &config,
    );
    out.ok();
    assert!(out.stderr.contains("plain text"), "{}", out.stderr);
    run_cli(&["run", "list", "--env", "inline"], None, &[], &config).ok();
    for args in [
        &["env", "get", "inline"][..],
        &["env", "list"][..],
        &["env", "list", "-o", "text"][..],
        &["env", "get", "inline", "-o", "text"][..],
    ] {
        let out = run_cli(args, None, &[], &config);
        out.ok();
        assert!(
            !out.stdout.contains(TOKEN) && !out.stderr.contains(TOKEN),
            "{out:?}"
        );
    }
    assert!(std::fs::read_to_string(&config).unwrap().contains(TOKEN));
    let list = run_cli(&["env", "list"], None, &[], &config).ok().json();
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    let out = run_cli(
        &["env", "delete", "inline", "--key", "token"],
        None,
        &[],
        &config,
    );
    assert_eq!(out.ok().json()["key"], "token");
    run_cli(&["run", "list", "--env", "inline"], None, &[], &config).code(5);
    let out = run_cli(
        &["env", "delete", "inline", "-o", "text"],
        None,
        &[],
        &config,
    );
    assert_eq!(out.ok().stdout.trim(), "Deleted environment inline");
    let out = run_cli(
        &["env", "set", "other", "--url", &url, "-o", "text"],
        None,
        &[],
        &config,
    );
    assert!(
        out.ok().stdout.starts_with("Saved environment other in "),
        "{}",
        out.stdout
    );
    run_cli(&["env", "get", "inline"], None, &[], &config).code(3);
    let out = run_cli(&["run", "list", "--env", "inline"], None, &[], &config);
    out.code(2);
    assert_eq!(out.error()["code"], "config");
    run_cli(
        &["env", "set", "bad name", "--url", &url],
        None,
        &[],
        &config,
    )
    .code(2);
    run_cli(&["env", "set", "empty"], None, &[], &config).code(2);
}

// ---------------------------------------------------------------------------
// The development server
// ---------------------------------------------------------------------------

#[test]
fn start_dev_serves_on_a_temporary_database() {
    use std::io::BufRead as _;
    let mut child = std::process::Command::new(BIN)
        .args(["server", "start-dev", "--port", "0"])
        .env_remove("CHIBITEMPO_AUTH_TOKEN")
        .env_remove("CHIBITEMPO_AUTH_TOKEN_FILE")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn");
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = std::io::BufReader::new(stdout).lines();
    let mut url = String::new();
    let mut db = String::new();
    for line in lines.by_ref() {
        let line = line.expect("line");
        if let Some(u) = line.trim().strip_prefix("API") {
            url = u.trim().to_owned();
        }
        if let Some(d) = line.trim().strip_prefix("Database") {
            db = d.trim().split(' ').next().unwrap().to_owned();
        }
        if line.starts_with("Press Ctrl+C") {
            break;
        }
    }
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    let config = std::env::temp_dir().join("chibitempo-cli-test-dev.json");
    let out = run_cli(
        &["run", "start", "-w", "hello"],
        None,
        &[("CHIBITEMPO_URL", &url)],
        &config,
    );
    out.ok();
    let status = run_cli(
        &["server", "status"],
        None,
        &[("CHIBITEMPO_URL", &url)],
        &config,
    );
    assert_eq!(status.ok().json()["runs"]["pending"], 1);
    assert!(std::path::Path::new(&db).exists(), "{db}");
    // SIGTERM stops it and removes the temporary database.
    // SAFETY: signalling a child process we own.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let status = child.wait().expect("wait");
    assert!(status.success(), "{status:?}");
    assert!(!std::path::Path::new(&db).exists(), "{db} was kept");
}
