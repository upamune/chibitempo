//! End-to-end tests of the command line client: the real `chibitempo` binary
//! against a real server on a random port, in JSON and text mode, with every
//! exit code.

mod cli_support;

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use cli_support::{BIN, Server, http_answer, run_cli, threaded_fake_server};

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
    // Cancelling again changes nothing (idempotent), and text says so.
    let out = s.cli(&["run", "cancel", &a, "-o", "text"]);
    assert_eq!(
        out.ok().stdout.trim_end(),
        format!("Run {a} was already cancelled; nothing changed")
    );
    let out = s.cli(&["run", "cancel", &a, "--reason", "again", "-o", "text"]);
    assert_eq!(
        out.ok().stdout.trim_end(),
        format!("Run {a} was already cancelled; nothing changed (the reason it has is kept)")
    );
    let out = s.cli(&["run", "cancel", &a, "--reason", "again"]);
    assert_eq!(out.ok().json()["error"]["message"], "obsolete");
    let solo = s.start_run("solo");
    let out = s.cli(&["run", "cancel", &solo, "-o", "text"]);
    assert!(
        out.ok()
            .stdout
            .contains(&format!("Cancelled run {solo}: now cancelled")),
        "{}",
        out.stdout
    );
    s.cli(&["run", "delete", &solo]).ok();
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

/// `--status` takes several statuses (repeated or comma-separated) and
/// `--unfinished` / `--finished` name the two groups, in `run list` and in
/// the batch selections.
#[test]
fn several_statuses_select_runs() {
    let s = Server::start();
    let done = s.completed_run("job", json!(1));
    let failed = s.failed_run("job", "boom");
    let pending = s.start_run("job");
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let listed = |args: &[&str]| {
        let mut all = vec!["run", "list"];
        all.extend_from_slice(args);
        sorted(ids(&s.cli(&all).ok().json()))
    };
    let pending_or_failed = sorted(vec![pending.clone(), failed.clone()]);
    assert_eq!(listed(&["-s", "pending,failed"]), pending_or_failed);
    assert_eq!(
        listed(&["--status", "pending", "-s", "failed"]),
        pending_or_failed
    );
    assert_eq!(listed(&["-s", "failed,failed"]), vec![failed.clone()]);
    assert_eq!(listed(&["--unfinished"]), vec![pending.clone()]);
    assert_eq!(
        listed(&["--finished"]),
        sorted(vec![done.clone(), failed.clone()])
    );
    assert_eq!(listed(&["--finished", "-w", "other"]), Vec::<String>::new());
    // Unknown statuses and contradicting options are usage errors.
    for bad in [
        &["-s", "pending,bogus"][..],
        &["--unfinished", "--finished"],
        &["--unfinished", "-s", "failed"],
    ] {
        let mut args = vec!["run", "list"];
        args.extend_from_slice(bad);
        s.cli(&args).code(2);
    }

    // Batches: the selection is narrowed to the runs the action applies to.
    let report = s
        .cli(&["run", "retry", "--finished", "--dry-run"])
        .ok()
        .json();
    assert_eq!(report["matched"], 1, "{report}");
    assert_eq!(report["results"][0]["run_id"], failed.as_str());
    let out = s.cli(&["run", "cancel", "-s", "completed,failed", "--yes"]);
    out.code(2);
    let message = out.error()["message"].as_str().unwrap().to_owned();
    assert!(
        message.contains("applies only to pending, running or suspended runs"),
        "{message}"
    );
    let report = s
        .cli(&["run", "cancel", "--unfinished", "--yes"])
        .ok()
        .json();
    assert_eq!(
        (report["matched"].as_i64(), report["succeeded"].as_i64()),
        (Some(1), Some(1)),
        "{report}"
    );
    assert_eq!(listed(&["--unfinished"]), Vec::<String>::new());
    assert_eq!(
        listed(&["-s", "cancelled"]),
        vec![pending],
        "the pending run was cancelled"
    );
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

    // toggle: the reason of a pause is stored, shown and cleared on unpause.
    let out = s.cli(&[
        "schedule",
        "toggle",
        "nightly",
        "--pause",
        "--reason",
        "disk migration",
        "-o",
        "text",
    ]);
    let text = out.ok().stdout.clone();
    assert!(text.starts_with("Paused schedule"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("Paused reason") && l.ends_with("disk migration")),
        "{text}"
    );
    let sched = s.cli(&["schedule", "describe", "nightly"]).ok().json();
    assert_eq!(
        (&sched["paused"], &sched["paused_reason"]),
        (&json!(true), &json!("disk migration"))
    );
    let list = s.cli(&["schedule", "list", "-o", "text"]);
    let header = list
        .ok()
        .stdout
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(header.ends_with("PAUSED REASON"), "{}", list.stdout);
    assert!(list.stdout.contains("disk migration"), "{}", list.stdout);
    // JSON output is the stored schedule, reason included.
    let out = s.cli(&["schedule", "pause", "nightly", "--reason", "new disks"]);
    assert_eq!(out.ok().json()["paused_reason"], "new disks");
    // Pausing again without a reason keeps it.
    let out = s.cli(&["schedule", "toggle", "nightly", "--pause"]);
    assert_eq!(out.ok().json()["paused_reason"], "new disks");
    // A reason is refused before anything is sent when unpausing.
    let out = s.cli(&[
        "schedule",
        "toggle",
        "nightly",
        "--unpause",
        "--reason",
        "done",
    ]);
    out.code(2);
    assert!(
        out.error()["message"].as_str().unwrap().contains("--pause"),
        "{}",
        out.stderr
    );
    assert_eq!(
        s.cli(&["schedule", "describe", "nightly"]).ok().json()["paused"],
        true
    );
    let out = s.cli(&["schedule", "toggle", "nightly", "--unpause"]);
    let sched = out.ok().json();
    assert_eq!(sched["paused"], false);
    assert!(sched["paused_reason"].is_null(), "{sched}");
    assert!(sched["next_fire_at"].is_string());
    let list = s.cli(&["schedule", "list", "-o", "text"]);
    assert!(
        !list.ok().stdout.contains("PAUSED REASON"),
        "{}",
        list.stdout
    );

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
#[expect(unsafe_code, reason = "sends SIGTERM with libc::kill")]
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

// ---------------------------------------------------------------------------
// Regressions: options, errors, waits, output safety
// ---------------------------------------------------------------------------

/// Client options before the noun work (they are moved after it); before a
/// server command they stay an error. Top-level mistakes are one JSON line
/// with advice when stdout is not a terminal.
#[test]
fn options_before_the_noun_and_top_level_usage_errors() {
    let s = Server::start();
    s.start_run("greet");
    let v = s.cli(&["-o", "json", "run", "list"]).ok().json();
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let out = s.cli(&["-o", "jsonl", "--address", &s.url, "run", "list"]);
    assert_eq!(out.ok().jsonl().len(), 1);
    let out = s.cli(&["--output=text", "--color=never", "runs", "ls"]);
    assert!(out.ok().stdout.starts_with("RUN ID"), "{}", out.stdout);
    let out = s.cli(&["-otext", "server", "status"]);
    assert!(out.ok().stdout.contains("Server"), "{}", out.stdout);
    let out = s.cli(&["--token", "x", "serve"]);
    out.code(2);
    assert!(out.stderr.contains("--token"), "{}", out.stderr);

    for (args, needle) in [
        (&["stats"][..], "chibitempo server status"),
        (&["status"][..], "chibitempo server status"),
        (&["run", "list", "-o", "yaml"][..], "possible values"),
        (&["--bogus", "run", "list"][..], "--bogus"),
        (&["api", "/v1/stats"][..], "chibitempo api GET /v1/stats"),
        (&["run"][..], "start, execute"),
        (&["schedule", "resum", "x"][..], "resume"),
        (
            &["run", "start", "-w", "x", "--delay", "15"][..],
            "ms, s, m, h, d",
        ),
        (
            &["run", "start", "-w", "x", "--delay", "5M"][..],
            "ms, s, m, h or d",
        ),
        (&["run", "start", "-i", "{}"][..], "--workflow"),
    ] {
        let out = s.cli(args);
        out.code(2);
        assert_eq!(out.stderr.lines().count(), 1, "{args:?}: {}", out.stderr);
        let e = out.error();
        assert_eq!(e["code"], "usage", "{args:?}");
        let message = e["message"].as_str().unwrap();
        let hint = e["hint"].as_str().expect("a hint");
        assert!(!hint.is_empty(), "{e}");
        assert!(
            format!("{message} {hint}").contains(needle),
            "{args:?}: {e}"
        );
        assert!(!message.contains("For more information"), "{e}");
        // CHIBITEMPO_URL is set, which is no reason to show --address.
        assert!(!hint.contains("--address"), "{args:?}: {e}");
    }
    let out = s.cli(&["run", "start", "-i", "{}", "-o", "text"]);
    out.code(2);
    assert!(
        out.stderr
            .contains("Usage: chibitempo run start [OPTIONS] --workflow <NAME>"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("--address <URL>"), "{}", out.stderr);
    // Help shows unset variables without a value.
    let help = s.cli(&["run", "retry", "--help"]);
    let help = &help.ok().stdout;
    assert!(help.contains("[env: CHIBITEMPO_ENV]"), "{help}");
    assert!(!help.contains("CHIBITEMPO_ENV=]"), "{help}");
    assert!(
        help.contains(&format!("[env: CHIBITEMPO_URL={}]", s.url)),
        "{help}"
    );
}

/// Arguments the client could not read back are refused before anything
/// is sent, and so are durations with units other than ms, s, m, h, d.
#[test]
fn arguments_are_checked_before_sending() {
    let s = Server::start();
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec!["run", "start", "-w", "x", "-i", r#"{"x":1e400}"#],
            "64-bit float",
        ),
        (
            vec!["run", "start", "-w", "x", "--metadata", &deep],
            "nested 200 levels",
        ),
        (
            vec![
                "api",
                "POST",
                "/v1/runs",
                "-d",
                r#"{"workflow":"x","input":-1e999}"#,
            ],
            "64-bit float",
        ),
        (
            vec!["run", "start", "-w", "x", "--timeout", "1y"],
            "ms, s, m, h or d",
        ),
        (
            vec!["run", "start", "-w", "x", "--delay", "1.5h"],
            "ms, s, m, h or d",
        ),
        (
            vec!["run", "list", "--command-timeout", "99999999999999999999d"],
            "too large",
        ),
        (vec!["run", "show", "r1", "--limit", "0"], "--limit"),
    ];
    for (args, needle) in &cases {
        let out = s.cli(args);
        out.code(2);
        let e = out.error();
        assert_eq!(e["code"], "usage", "{args:?}");
        assert!(
            e["message"].as_str().unwrap().contains(needle),
            "{args:?}: {e}"
        );
    }
    assert_eq!(s.cli(&["run", "count"]).ok().json()["total"], 0);
}

/// `schedule update` sends the stored input and metadata back byte for
/// byte; `api` prints bodies without touching their numbers.
#[test]
fn payloads_survive_update_and_api_verbatim() {
    let s = Server::start();
    let input = r#"{"account":12345678901234567890123,"ratio":0.1000000000000000055511151231257827,"n":18446744073709551616}"#;
    let meta = r#"{"trace":99999999999999999999}"#;
    s.cli(&[
        "schedule",
        "create",
        "big",
        "--cron",
        "0 3 * * *",
        "-w",
        "greet",
        "-i",
        input,
        "--metadata",
        meta,
    ])
    .ok();
    s.cli(&["schedule", "update", "big", "--cron", "0 4 * * *"])
        .ok();
    let (status, raw) = s.http_raw("GET", "/v1/schedules/big", "");
    assert_eq!(status, 200);
    assert!(raw.contains(&format!(r#""input":{input}"#)), "{raw}");
    assert!(raw.contains(&format!(r#""metadata":{meta}"#)), "{raw}");
    assert!(raw.contains(r#""cron":"0 4 * * *""#), "{raw}");
    // --paused / --unpaused on update; everything else is kept.
    let paused = s
        .cli(&["schedule", "update", "big", "--paused"])
        .ok()
        .json();
    assert_eq!(paused["paused"], true);
    let active = s
        .cli(&["schedule", "update", "big", "--unpaused"])
        .ok()
        .json();
    assert_eq!(active["paused"], false);
    let (_, raw) = s.http_raw("GET", "/v1/schedules/big", "");
    assert!(raw.contains(&format!(r#""input":{input}"#)), "{raw}");
    for format in ["json", "jsonl", "text"] {
        let out = s.cli(&["api", "GET", "/v1/schedules/big", "-o", format]);
        let stdout = &out.ok().stdout;
        for number in [
            "12345678901234567890123",
            "0.1000000000000000055511151231257827",
            "18446744073709551616",
            "99999999999999999999",
        ] {
            assert!(stdout.contains(number), "{format}: {stdout}");
        }
    }
    assert_eq!(
        s.cli(&["api", "GET", "/v1/schedules/big", "-o", "jsonl"])
            .stdout
            .lines()
            .count(),
        1
    );
    let out = s.cli(&["api", "GET", "/v1/schedules/big", "--include"]);
    let wrapped = &out.ok().stdout;
    assert!(wrapped.contains("\"status\": 200"), "{wrapped}");
    assert!(wrapped.contains("12345678901234567890123"), "{wrapped}");
}

/// A redirect is an error naming its target (exit 6), never a success.
#[test]
fn redirects_are_errors() {
    use cli_support::{fake_server, http_answer};
    let (url, seen) = fake_server(|_| {
        http_answer(
            "308 Permanent Redirect",
            "location: https://jobs.example.com/v1/runs/abc\r\n",
            "",
        )
    });
    let config = std::env::temp_dir().join("chibitempo-cli-test-redirect.json");
    for args in [
        &["run", "delete", "abc"][..],
        &["run", "list"][..],
        &["run", "start", "-w", "x"][..],
        &["run", "result", "abc", "--timeout", "2s"][..],
        &["schedule", "delete", "s1"][..],
        &["schedule", "create", "s1", "--cron", "@daily", "-w", "x"][..],
        &["api", "DELETE", "/v1/runs/abc"][..],
    ] {
        let out = run_cli(args, None, &[("CHIBITEMPO_URL", &url)], &config);
        out.code(6);
        let e = out.error();
        assert_eq!(
            (e["code"].as_str(), e["status"].as_i64()),
            (Some("redirect"), Some(308)),
            "{args:?}: {e}"
        );
        assert!(
            e["message"]
                .as_str()
                .unwrap()
                .contains("https://jobs.example.com"),
            "{e}"
        );
        assert_eq!(out.stdout, "", "{args:?}");
    }
    let out = run_cli(
        &["run", "delete", "abc"],
        None,
        &[("CHIBITEMPO_URL", &url)],
        &config,
    );
    assert!(
        out.error()["message"]
            .as_str()
            .unwrap()
            .contains("use https://jobs.example.com as --address"),
        "{:?}",
        out.error()
    );
    assert!(seen.lock().unwrap().len() >= 7);
}

/// A token belongs to the URL it was configured with: `--address` to
/// another server does not take it along unless given on the command line.
#[test]
fn tokens_stay_with_their_server() {
    use cli_support::{fake_server, http_answer};
    let empty = || http_answer("200 OK", "", r#"{"items":[],"next_cursor":null}"#);
    let (a, a_seen) = fake_server(move |_| empty());
    let (b, b_seen) = fake_server(move |_| empty());
    let dir = tempfile::tempdir().expect("dir");
    let config = dir.path().join("cli.json");
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "FILETOKEN\n").expect("write");
    let tf = token_file.to_str().unwrap();
    run_cli(
        &["env", "set", "prod", "--url", &a, "--token", "PRODTOKEN"],
        None,
        &[],
        &config,
    )
    .ok();
    let auth = |seen: &std::sync::Mutex<Vec<cli_support::Seen>>| {
        seen.lock()
            .unwrap()
            .last()
            .expect("a request")
            .authorization
            .clone()
    };
    // Not sent to another server...
    for (args, env) in [
        (
            &["run", "list", "--env", "prod", "--address", &b][..],
            &[][..],
        ),
        (
            &["run", "list", "--address", &b][..],
            &[("CHIBITEMPO_ENV", "prod")][..],
        ),
        (
            &["run", "list", "--address", &b][..],
            &[
                ("CHIBITEMPO_URL", a.as_str()),
                ("CHIBITEMPO_AUTH_TOKEN", "EXPORTED"),
            ][..],
        ),
        (
            &["run", "list", "--address", &b][..],
            &[("CHIBITEMPO_AUTH_TOKEN", "EXPORTED")][..],
        ),
        (
            &["api", "GET", "/v1/runs", "--address", &b][..],
            &[
                ("CHIBITEMPO_URL", a.as_str()),
                ("CHIBITEMPO_AUTH_TOKEN_FILE", tf),
            ][..],
        ),
        // A withheld token's file is not even read.
        (
            &["run", "list", "--address", &b][..],
            &[("CHIBITEMPO_AUTH_TOKEN_FILE", "/nonexistent/token")][..],
        ),
    ] {
        run_cli(args, None, env, &config).ok();
        assert_eq!(auth(&b_seen), None, "{args:?} {env:?}");
    }
    // ...unless given on the command line.
    run_cli(
        &["run", "list", "--address", &b, "--token", "FLAG"],
        None,
        &[],
        &config,
    )
    .ok();
    assert_eq!(auth(&b_seen).as_deref(), Some("Bearer FLAG"));
    run_cli(
        &[
            "run",
            "list",
            "--env",
            "prod",
            "--address",
            &b,
            "--token-file",
            tf,
        ],
        None,
        &[],
        &config,
    )
    .ok();
    assert_eq!(auth(&b_seen).as_deref(), Some("Bearer FILETOKEN"));
    // The token's own server, however spelled, gets it.
    run_cli(&["run", "list", "--env", "prod"], None, &[], &config).ok();
    assert_eq!(auth(&a_seen).as_deref(), Some("Bearer PRODTOKEN"));
    run_cli(
        &[
            "run",
            "list",
            "--env",
            "prod",
            "--address",
            &format!("{a}/"),
        ],
        None,
        &[],
        &config,
    )
    .ok();
    assert_eq!(auth(&a_seen).as_deref(), Some("Bearer PRODTOKEN"));
    let exported = [
        ("CHIBITEMPO_URL", a.as_str()),
        ("CHIBITEMPO_AUTH_TOKEN", "EXPORTED"),
    ];
    run_cli(&["run", "list"], None, &exported, &config).ok();
    assert_eq!(auth(&a_seen).as_deref(), Some("Bearer EXPORTED"));
    run_cli(&["run", "list", "--address", &a], None, &exported, &config).ok();
    assert_eq!(auth(&a_seen).as_deref(), Some("Bearer EXPORTED"));

    // A 401 from a server the token was withheld from says why.
    let s = Server::start_with(Some(TOKEN));
    run_cli(
        &["env", "set", "local", "--url", &s.url, "--token", TOKEN],
        None,
        &[],
        &config,
    )
    .ok();
    let other_spelling = s.url.replace("127.0.0.1", "localhost");
    let out = run_cli(
        &[
            "run",
            "list",
            "--env",
            "local",
            "--address",
            &other_spelling,
        ],
        None,
        &[],
        &config,
    );
    out.code(5);
    let hint = out.error()["hint"].as_str().expect("hint").to_owned();
    assert!(
        hint.contains("environment \"local\"") && hint.contains("--token-file"),
        "{hint}"
    );
    let out = run_cli(
        &["run", "list", "--address", &other_spelling, "-o", "text"],
        None,
        &[
            ("CHIBITEMPO_URL", s.url.as_str()),
            ("CHIBITEMPO_AUTH_TOKEN", TOKEN),
        ],
        &config,
    );
    out.code(5);
    assert!(
        out.stderr
            .contains("hint: the token from CHIBITEMPO_AUTH_TOKEN"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains(TOKEN), "{}", out.stderr);
}

/// A token sent in clear text to a host that is not loopback is warned
/// about, once, on stderr.
#[test]
fn plain_http_tokens_are_warned_about() {
    let config = std::env::temp_dir().join("chibitempo-cli-test-plain.json");
    let out = run_cli(
        &[
            "server",
            "status",
            "--address",
            "http://192.0.2.1:9",
            "--token",
            "x",
            "--command-timeout",
            "300ms",
        ],
        None,
        &[],
        &config,
    );
    assert_eq!(
        out.stderr.matches("unencrypted").count(),
        1,
        "{}",
        out.stderr
    );
    let out = run_cli(
        &[
            "run",
            "list",
            "--address",
            "http://127.0.0.1:1",
            "--token",
            "x",
        ],
        None,
        &[],
        &config,
    );
    assert!(!out.stderr.contains("unencrypted"), "{}", out.stderr);
}

/// Escape sequences in server strings (error messages, worker ids) are
/// shown escaped in text output, never sent to the terminal.
#[test]
fn control_characters_do_not_reach_the_terminal() {
    let s = Server::start();
    let evil = "boom\u{1b}]0;PWNED\u{7}\u{1b}[2J\u{9b}31m";
    let id = s.start_run("escdemo");
    let l = s.lease("escdemo");
    s.fail_step(&l, "work", evil);
    s.fail(&l, evil);
    let (status, _) = s.http(
        "POST",
        "/v1/worker/poll",
        Some(json!({
            "worker_id": format!("w{evil}"), "workflows": [{ "name": "other" }], "wait_ms": 0,
        })),
    );
    let mut commands = vec![
        vec!["run", "describe", &id, "-o", "text"],
        vec!["run", "list", "-o", "text"],
        vec!["run", "result", &id, "-o", "text"],
        vec!["run", "show", &id, "-o", "text"],
        vec!["run", "steps", &id, "-o", "text"],
        vec!["run", "wait", &id, "-o", "text"],
        vec!["run", "trace", &id, "-o", "text"],
    ];
    if status == 200 {
        commands.push(vec!["worker", "list", "-o", "text"]);
    }
    for args in &commands {
        let out = s.cli(args);
        for c in ['\u{1b}', '\u{7}', '\u{9b}'] {
            assert!(
                !out.stdout.contains(c) && !out.stderr.contains(c),
                "{args:?}: {out:?}"
            );
        }
        if args[1] != "trace" {
            assert!(
                out.stdout.contains("\\u{1b}") || out.stderr.contains("\\u{1b}"),
                "{args:?}: {out:?}"
            );
        }
    }
}

/// A reader that goes away ends the command quietly with exit 0; other
/// write errors are reported with exit 6, never a panic.
#[test]
fn closed_stdout_ends_quietly() {
    use std::io::BufRead as _;
    use std::process::Stdio;
    let s = Server::start();
    for _ in 0..400 {
        s.start_run("bulk");
    }
    for format in ["jsonl", "text", "json"] {
        let mut child = s
            .cli_command(&["run", "list", "--all", "-o", format])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stdout = child.stdout.take().expect("stdout");
        let mut first = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut first)
            .expect("first line");
        assert!(!first.is_empty());
        let out = child.wait_with_output().expect("wait");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{format}: {stderr}");
        assert!(!stderr.contains("panicked"), "{format}: {stderr}");
    }
    if std::path::Path::new("/dev/full").exists() {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full");
        let out = s
            .cli_command(&["run", "list", "-o", "json"])
            .stdout(full)
            .stderr(Stdio::piped())
            .output()
            .expect("run");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(6), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
        let e: Value = serde_json::from_str(stderr.lines().last().unwrap()).expect("JSON error");
        assert_eq!(e["error"]["code"], "io");
    }
}

/// A pending run that no worker serves is pointed out: after start, in
/// describe and list, and when a wait for it ends.
#[test]
fn pending_runs_without_a_worker_are_flagged() {
    let s = Server::start();
    let note = r#"no worker has polled queue "gpu" for workflow "transcode" recently"#;
    let out = s.cli(&["run", "start", "-w", "transcode", "-q", "gpu"]);
    let id = out.ok().json()["run"]["id"].as_str().unwrap().to_owned();
    assert!(out.stderr.contains(note), "{}", out.stderr);
    let text = s.cli(&["run", "describe", &id, "-o", "text"]);
    assert!(
        text.ok().stdout.contains(note) && text.stdout.contains("for a worker"),
        "{}",
        text.stdout
    );
    let out = s.cli(&["run", "describe", &id]);
    assert_eq!(out.ok().json()["id"], id.as_str());
    assert!(out.stderr.contains(note), "{}", out.stderr);
    let list = s.cli(&["run", "list", "-o", "text"]);
    assert!(list.ok().stdout.contains("no worker"), "{}", list.stdout);
    for args in [
        &["run", "result", &id, "--timeout", "300ms"][..],
        &["run", "wait", &id, "--timeout", "300ms"][..],
    ] {
        let out = s.cli(args);
        out.code(124);
        assert_eq!(out.error()["code"], "wait_timeout");
        assert!(out.stderr.contains(note), "{args:?}: {}", out.stderr);
        assert!(
            !out.error()["message"]
                .as_str()
                .unwrap()
                .contains("keep running")
        );
    }
    // Only --command-timeout: command_timeout, with the run ids.
    let out = s.cli(&["run", "result", &id, "--command-timeout", "500ms"]);
    out.code(124);
    assert_eq!(out.error()["code"], "command_timeout");
    assert_eq!(out.error()["run_ids"], json!([id]));
    assert!(out.stderr.contains(note), "{}", out.stderr);
    let out = s.cli(&[
        "run",
        "execute",
        "-w",
        "transcode",
        "-q",
        "gpu",
        "--command-timeout",
        "1s",
    ]);
    out.code(124);
    assert_eq!(out.error()["code"], "command_timeout");
    assert!(out.error()["run_id"].is_string(), "{:?}", out.error());
    assert!(out.stderr.contains(note), "{}", out.stderr);
    // With a worker for it: no note.
    s.post(
        "/v1/worker/poll",
        json!({ "worker_id": "w1", "queue": "gpu", "workflows": [{ "name": "resize" }], "wait_ms": 0 }),
    );
    let out = s.cli(&["run", "start", "-w", "resize", "-q", "gpu"]);
    assert!(!out.ok().stderr.contains("no worker"), "{}", out.stderr);
}

/// Signals sent under a name the run is not waiting for, reused
/// idempotency keys with other input, and what a suspended run waits for.
#[test]
fn signals_keys_and_waits_are_explained() {
    let s = Server::start();
    let id = s.start_run("approval");
    let l = s.lease("approval");
    s.wait_signal(&l, "gate", "decision");
    s.suspend(&l);
    let text = s.cli(&["run", "describe", &id, "-o", "text"]);
    assert!(
        text.ok().stdout.contains("Waiting for") && text.stdout.contains("signal \"decision\""),
        "{}",
        text.stdout
    );
    let out = s.cli(&["run", "signal", &id, "--name", "decison"]);
    assert!(out.ok().json()["delivered_to_step"].is_null());
    assert!(
        out.stderr
            .contains(r#"is waiting for signal "decision", not "decison""#),
        "{}",
        out.stderr
    );
    let out = s.cli(&["run", "signal", &id, "--name", "decision"]);
    assert_eq!(out.ok().json()["delivered_to_step"], "gate");
    assert_eq!(out.stderr, "");

    let start = |input: &str, format: &str| {
        s.cli(&[
            "run",
            "start",
            "-w",
            "greet",
            "-i",
            input,
            "--idempotency-key",
            "greet:Ada",
            "-o",
            format,
        ])
    };
    start(r#"{"name":"Ada"}"#, "json").ok();
    let out = start(r#"{"name":"Bob"}"#, "json");
    assert_eq!(out.ok().json()["created"], false);
    assert!(out.stderr.contains("another input"), "{}", out.stderr);
    // The same input written differently: no such note. Text mode: the note
    // is on stderr, the card on stdout.
    let out = start(r#"{ "name": "Ada" }"#, "text");
    assert!(!out.ok().stderr.contains("another input"), "{}", out.stderr);
    assert!(out.stderr.contains("existing run"), "{}", out.stderr);
    assert!(out.stdout.starts_with("Existing run"), "{}", out.stdout);
    assert!(!out.stdout.contains("idempotency"), "{}", out.stdout);
}

/// Finished runs, paging in jsonl, trace JSON, ISO times, batch reports,
/// schedule pause / unpause.
#[test]
fn output_details() {
    let s = Server::start();
    // A run cancelled while sleeping: its open step is abandoned.
    let id = s.start_run("napper");
    let l = s.lease("napper");
    s.post(
        &format!("/v1/runs/{id}/steps/sleep"),
        json!({ "lease_id": l.lease_id, "key": "nap", "duration_ms": 3_600_000 }),
    );
    s.suspend(&l);
    s.cli(&["run", "cancel", &id]).ok();
    let steps = s.cli(&["run", "steps", &id, "-o", "text"]);
    assert!(
        steps.ok().stdout.contains("abandoned") && steps.stdout.contains("run cancelled"),
        "{}",
        steps.stdout
    );
    assert!(!steps.stdout.contains("until in"), "{}", steps.stdout);
    assert_eq!(
        s.cli(&["run", "steps", &id]).ok().json()["items"][0]["status"],
        "waiting",
        "JSON unchanged"
    );
    // trace JSON: no truncated member unless cut.
    let tree = s.cli(&["run", "trace", &id]).ok().json();
    assert!(tree.get("truncated").is_none(), "{tree}");
    // ISO times keep milliseconds.
    let show = s.cli(&["run", "show", &id, "-o", "text", "--time-format", "iso"]);
    let first = show
        .ok()
        .stdout
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(
        first
            .split_whitespace()
            .next()
            .is_some_and(|t| t.len() > 20 && t.contains('.')),
        "{first}"
    );
    // jsonl paging: the cursor as one JSON line on stderr.
    s.start_run("more");
    s.start_run("more");
    let out = s.cli(&["run", "list", "--limit", "1", "-o", "jsonl"]);
    assert_eq!(out.ok().jsonl().len(), 1);
    let cursor: Value = serde_json::from_str(out.stderr.trim()).expect("JSON line");
    assert!(cursor["next_cursor"].is_string(), "{cursor}");
    let out = s.cli(&["run", "show", &id, "--limit", "1", "-o", "jsonl"]);
    let after: Value = serde_json::from_str(out.ok().stderr.trim()).expect("JSON line");
    assert!(after["next_after"].is_i64(), "{after}");
    // Batch reports: dry runs say ok; several ids show their workflow.
    let a = s.start_run("stale");
    let b = s.start_run("stale");
    let report = s.cli(&["run", "cancel", &a, &b, "--dry-run"]).ok().json();
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    let out = s.cli(&["run", "cancel", &a, &b, "-o", "text"]);
    assert_eq!(
        out.ok().stdout.matches("stale").count(),
        2,
        "{}",
        out.stdout
    );
    // `run terminate` is cancel.
    let c = s.start_run("stale");
    assert_eq!(
        s.cli(&["run", "terminate", &c]).ok().json()["status"],
        "cancelled"
    );
    // schedule pause / unpause / resume.
    s.cli(&[
        "schedule", "create", "nightly", "--cron", "@daily", "-w", "x",
    ])
    .ok();
    assert_eq!(
        s.cli(&["schedule", "pause", "nightly"]).ok().json()["paused"],
        true
    );
    assert_eq!(
        s.cli(&["schedule", "unpause", "nightly"]).ok().json()["paused"],
        false
    );
    s.cli(&["schedule", "pause", "nightly", "--reason", "migration"])
        .ok();
    let out = s.cli(&["schedule", "resume", "nightly", "-o", "text"]);
    assert!(
        out.ok().stdout.contains("Unpaused schedule"),
        "{}",
        out.stdout
    );
    // --reason of run cancel is not a batch option.
    let help = s.cli(&["run", "cancel", "--help"]);
    let help = &help.ok().stdout;
    let batch = help.find("Batch selection").expect("heading");
    let reason = help.find("--reason").expect("--reason");
    assert!(reason < batch, "{help}");
}

// ---------------------------------------------------------------------------
// Cheap and bounded lookups, precise messages
// ---------------------------------------------------------------------------

/// A pending run as the API describes it, for fake servers.
fn pending_run(id: &str, status: &str) -> String {
    json!({
        "id": id, "workflow": "transcode", "queue": "gpu", "status": status,
        "attempt": 1, "created_at": "2026-09-25T12:00:00.000Z",
        "updated_at": "2026-09-25T12:00:00.000Z", "wake_at": null,
        "input": null, "output": null, "error": null, "metadata": null,
    })
    .to_string()
}

/// What a suspended run waits for, and the note after a signal sent under
/// another name, read only the open steps (`status=...`), not the whole
/// step history with its outputs.
#[test]
fn notes_read_only_the_open_steps() {
    let (url, seen) = threaded_fake_server(|line| {
        let body = if line.starts_with("GET /v1/runs/r1/steps") {
            json!({ "items": [{
                "key": "gate", "kind": "signal", "status": "waiting", "signal": "decision",
                "attempts": 0, "output": null, "error": null, "wake_at": null,
                "child_run_id": null, "created_at": "2026-09-25T12:00:00.000Z",
                "updated_at": "2026-09-25T12:00:00.000Z", "completed_at": null, "seq": null,
            }] })
            .to_string()
        } else if line.starts_with("POST /v1/runs/r1/signals") {
            r#"{"signal_id":1,"delivered_to_step":null,"duplicate":false}"#.to_owned()
        } else {
            pending_run("r1", "suspended")
        };
        let status = if line.starts_with("POST") {
            "202 Accepted"
        } else {
            "200 OK"
        };
        Some(http_answer(status, "", &body))
    });
    let config = std::env::temp_dir().join("chibitempo-cli-test-open-steps.json");
    let env = [("CHIBITEMPO_URL", url.as_str())];
    let out = run_cli(
        &["run", "describe", "r1", "-o", "text"],
        None,
        &env,
        &config,
    );
    assert!(
        out.ok().stdout.contains("signal \"decision\""),
        "{}",
        out.stdout
    );
    let out = run_cli(
        &["run", "signal", "r1", "--name", "decison"],
        None,
        &env,
        &config,
    );
    assert!(
        out.ok()
            .stderr
            .contains(r#"is waiting for signal "decision", not "decison""#),
        "{}",
        out.stderr
    );
    let steps: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("/steps"))
        .cloned()
        .collect();
    assert_eq!(
        steps,
        [
            "GET /v1/runs/r1/steps?status=waiting%2Cretrying HTTP/1.1",
            "GET /v1/runs/r1/steps?status=waiting HTTP/1.1",
        ]
    );
}

/// The no-worker note is advisory: when `GET /v1/workers` hangs (or
/// fails), commands end about as soon as without it, with no note, and a
/// wait never runs past its --timeout for it.
#[test]
fn advisory_lookups_do_not_delay_commands() {
    let note = "no worker has polled";
    for hang in [true, false] {
        let (url, seen) = threaded_fake_server(move |line| {
            if line.starts_with("GET /v1/workers") {
                return (!hang).then(|| http_answer("503 Service Unavailable", "", ""));
            }
            if line.starts_with("POST /v1/runs/wait") {
                // Nothing finished.
                std::thread::sleep(Duration::from_millis(100));
                return Some(http_answer("200 OK", "", r#"{"runs":[],"missing":[]}"#));
            }
            if line.starts_with("POST /v1/runs") {
                let body = format!(
                    r#"{{"run":{},"created":true}}"#,
                    pending_run("r1", "pending")
                );
                return Some(http_answer("201 Created", "", &body));
            }
            Some(http_answer("200 OK", "", &pending_run("r1", "pending")))
        });
        let config = std::env::temp_dir().join("chibitempo-cli-test-advisory.json");
        let env = [("CHIBITEMPO_URL", url.as_str())];
        for args in [
            &["run", "describe", "r1"][..],
            &["run", "describe", "r1", "-o", "text"][..],
            &["run", "start", "-w", "transcode", "-q", "gpu"][..],
            &["run", "list", "-o", "text"][..],
        ] {
            let started = Instant::now();
            let out = run_cli(args, None, &env, &config);
            let took = started.elapsed();
            out.ok();
            assert!(!out.stderr.contains(note), "{args:?}: {}", out.stderr);
            assert!(
                !out.stdout.contains("no worker"),
                "{args:?}: {}",
                out.stdout
            );
            assert!(
                took < Duration::from_secs(4),
                "{args:?} (hang {hang}): {took:?}"
            );
        }
        for args in [
            &["run", "result", "r1", "--timeout", "1s"][..],
            &["run", "wait", "r1", "--timeout", "1s"][..],
            &["run", "result", "r1", "--command-timeout", "1s"][..],
        ] {
            let started = Instant::now();
            let out = run_cli(args, None, &env, &config);
            let took = started.elapsed();
            out.code(124);
            assert!(!out.stderr.contains(note), "{args:?}: {}", out.stderr);
            assert!(
                took < Duration::from_millis(1800),
                "{args:?} (hang {hang}): {took:?}"
            );
        }
        // Each lookup was sent once: no retries.
        let workers = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("GET /v1/workers"))
            .count();
        assert!(workers <= 7, "{workers} worker lookups");
    }
}

/// A long-poll the server never answers costs a wait its slice plus a few
/// seconds of grace, not 30 s more.
#[test]
fn stalled_long_polls_end_soon_after_the_timeout() {
    let (url, _) = threaded_fake_server(|line| {
        (!line.starts_with("POST /v1/runs/wait"))
            .then(|| http_answer("200 OK", "", &pending_run("r1", "running")))
    });
    let config = std::env::temp_dir().join("chibitempo-cli-test-stalled.json");
    let env = [("CHIBITEMPO_URL", url.as_str())];
    let started = Instant::now();
    let out = run_cli(
        &["run", "result", "r1", "--timeout", "1s"],
        None,
        &env,
        &config,
    );
    let took = started.elapsed();
    out.code(124);
    assert_eq!(out.error()["code"], "wait_timeout");
    assert!(took < Duration::from_secs(8), "{took:?}");
}

/// Durations take each unit once, largest first; timeouts are reported as
/// given (compactly); `run trace --follow` names its run on a timeout.
#[test]
fn durations_and_timeout_errors_are_precise() {
    let s = Server::start();
    for bad in ["1h1h", "30m1h", "1s1s"] {
        let out = s.cli(&["run", "start", "-w", "x", "--delay", bad]);
        out.code(2);
        let message = out.error()["message"].as_str().unwrap().to_owned();
        assert!(message.contains("at most once, largest first"), "{message}");
    }
    let id = s.start_run("never");
    let out = s.cli(&[
        "run",
        "trace",
        &id,
        "--follow",
        "--command-timeout",
        "1500ms",
    ]);
    out.code(124);
    let e = out.error();
    assert_eq!(e["code"], "command_timeout");
    assert_eq!(e["run_id"], id.as_str());
    assert_eq!(e["message"], "--command-timeout 1500ms elapsed");
    let out = s.cli(&[
        "run",
        "wait",
        &id,
        "--command-timeout",
        "1m30s500ms",
        "--timeout",
        "1s",
    ]);
    out.code(124);
    assert_eq!(out.error()["code"], "wait_timeout");
}

/// `run steps --status` lists only those steps.
#[test]
fn steps_by_status() {
    let s = Server::start();
    let id = s.start_run("gated");
    let l = s.lease("gated");
    s.complete_step(&l, "fetch", json!({ "rows": 3 }));
    s.wait_signal(&l, "gate", "decision");
    s.suspend(&l);
    let keys = |args: &[&str]| -> Vec<String> {
        let mut all = vec!["run", "steps", id.as_str()];
        all.extend_from_slice(args);
        s.cli(&all).ok().json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["key"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(keys(&[]), ["fetch", "gate"]);
    assert_eq!(keys(&["-s", "waiting,retrying"]), ["gate"]);
    assert_eq!(
        keys(&["--status", "completed", "--status", "timed_out"]),
        ["fetch"]
    );
    let out = s.cli(&["run", "steps", &id, "-s", "pending"]);
    out.code(2);
}

/// `schedule upsert` replaces the definition but keeps the paused state
/// (and its reason) unless --paused is given, as documented.
#[test]
fn schedule_upsert_keeps_the_paused_state() {
    let s = Server::start();
    s.cli(&[
        "schedule", "create", "nightly", "--cron", "@daily", "-w", "backup", "-q", "slow",
    ])
    .ok();
    s.cli(&["schedule", "pause", "nightly", "--reason", "disk migration"])
        .ok();
    let out = s.cli(&[
        "schedule", "upsert", "nightly", "--cron", "@hourly", "-w", "backup",
    ]);
    let sched = out.ok().json();
    assert_eq!(sched["cron"], "@hourly");
    assert_eq!(
        sched["queue"], "default",
        "unset options get their defaults"
    );
    assert_eq!(sched["paused"], true);
    assert_eq!(sched["paused_reason"], "disk migration");
    let help = s.cli(&["schedule", "upsert", "--help"]);
    let help = help
        .ok()
        .stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        help.contains("the paused state is kept unless --paused is given"),
        "{help}"
    );
    assert!(
        help.contains("keeps its paused state and paused_reason"),
        "{help}"
    );
}

/// `chibitempo mcp --help` describes --command-timeout as the limit of a
/// tool call, not of the command.
#[test]
fn mcp_help_describes_the_per_call_timeout() {
    let out = run_cli(
        &["mcp", "--help"],
        None,
        &[],
        &std::env::temp_dir().join("chibitempo-cli-test-none.json"),
    );
    let help = out
        .ok()
        .stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        help.contains("--command-timeout <DURATION> Bound each tool call"),
        "{help}"
    );
    assert!(!help.contains("exit 124"), "{help}");
    let out = run_cli(
        &["run", "--help"],
        None,
        &[],
        &std::env::temp_dir().join("chibitempo-cli-test-none.json"),
    );
    assert!(out.ok().stdout.contains("exit 124"), "{}", out.stdout);
}

// ---------------------------------------------------------------------------
// worker deregister, lease expiries, a degraded server
// ---------------------------------------------------------------------------

/// `worker deregister` hands the runs of a worker that died over at once.
#[test]
fn worker_deregister_releases_the_runs_of_a_dead_worker() {
    let s = Server::start();
    let id = s.start_run("job");
    let lease = s.lease("job");
    assert_eq!(lease.run_id, id);
    assert_eq!(
        s.cli(&["run", "describe", &id]).ok().json()["status"],
        "running"
    );
    let out = s.cli(&["worker", "deregister", "test-worker"]);
    assert_eq!(out.ok().json(), json!({ "released": [id] }));
    assert_eq!(
        s.cli(&["run", "describe", &id]).ok().json()["status"],
        "pending"
    );
    // Again (or an unknown worker): nothing to release, still exit 0.
    let out = s.cli(&["workers", "deregister", "test-worker", "-o", "text"]);
    assert!(
        out.ok().stdout.contains("Worker test-worker held no runs"),
        "{}",
        out.stdout
    );
    let out = s.cli(&["worker", "deregister", "nobody"]);
    assert_eq!(out.ok().json(), json!({ "released": [] }));
    // Text output names the released runs.
    s.lease("job");
    let out = s.cli(&["worker", "deregister", "test-worker", "-o", "text"]);
    assert!(
        out.ok()
            .stdout
            .contains("Released 1 run of worker test-worker; it is pending again:"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains(&format!("  {id}")), "{}", out.stdout);
    // An invalid worker id is rejected by the server: exit 2.
    let out = s.cli(&["worker", "deregister", &"x".repeat(300)]);
    assert_eq!(out.code(2).error()["code"], "invalid_request");
    // Missing argument: usage.
    s.cli(&["worker", "deregister"]).code(2);
}

/// `run describe` shows consecutive lease expiries when the server reports
/// them (the field is optional: older servers do not send it).
#[test]
fn run_describe_shows_consecutive_lease_expiries() {
    for expiries in [None, Some(0), Some(3)] {
        let (url, _) = threaded_fake_server(move |line| {
            if line.starts_with("GET /v1/runs/r1") {
                let mut run: Value = serde_json::from_str(&pending_run("r1", "running")).unwrap();
                if let Some(n) = expiries {
                    run["lease_expiries"] = json!(n);
                }
                return Some(http_answer("200 OK", "", &run.to_string()));
            }
            Some(http_answer("200 OK", "", r#"{"items":[]}"#))
        });
        let config = std::env::temp_dir().join("chibitempo-cli-test-expiries.json");
        let out = run_cli(
            &["run", "describe", "r1", "-o", "text"],
            None,
            &[("CHIBITEMPO_URL", url.as_str())],
            &config,
        );
        let shown = out.ok().stdout.contains("Lease expiries");
        assert_eq!(shown, expiries == Some(3), "{}", out.stdout);
        if shown {
            assert!(
                out.stdout.contains("3 in a row without progress"),
                "{}",
                out.stdout
            );
        }
    }
}

/// A server whose free disk space is low is ready but refuses new work:
/// `server status` says why (exit 0), and refused writes are exit 6.
#[test]
fn server_status_reports_a_degraded_server() {
    let reason = "not enough free disk space: 10.0 MiB free on the database's file system, \
                  below --min-free-disk (256.0 MiB)";
    let (url, _) = threaded_fake_server(move |line| {
        if line.starts_with("GET /readyz") {
            return Some(http_answer("200 OK", "", &format!("degraded: {reason}")));
        }
        if line.starts_with("GET /v1/stats") {
            let stats = json!({
                "version": "0.1.0", "server_time": "2026-09-25T12:00:00.000Z",
                "uptime_ms": 1000, "workflows": [], "schedules": 0, "workers": 0,
                "runs": { "pending": 0, "running": 0, "suspended": 0, "completed": 0,
                          "failed": 0, "cancelled": 0 },
            });
            return Some(http_answer("200 OK", "", &stats.to_string()));
        }
        let problem = json!({
            "type": "https://chibitempo.dev/problems/insufficient_storage",
            "title": "Insufficient Storage", "status": 507, "detail": reason,
            "code": "insufficient_storage",
        });
        Some(http_answer(
            "507 Insufficient Storage",
            "retry-after: 10\r\n",
            &problem.to_string(),
        ))
    });
    let config = std::env::temp_dir().join("chibitempo-cli-test-degraded.json");
    let env = [("CHIBITEMPO_URL", url.as_str())];
    let status = run_cli(&["server", "status"], None, &env, &config);
    let v = status.ok().json();
    assert_eq!(v["ready"], true);
    assert_eq!(v["degraded"], reason);
    let text = run_cli(&["server", "status", "-o", "text"], None, &env, &config);
    assert!(text.ok().stdout.contains("degraded"), "{}", text.stdout);
    assert!(text.stdout.contains("--min-free-disk"), "{}", text.stdout);
    let out = run_cli(&["run", "start", "-w", "job"], None, &env, &config);
    let error = out.code(6).error();
    assert_eq!(error["code"], "insufficient_storage");
    assert_eq!(error["status"], 507);
}
