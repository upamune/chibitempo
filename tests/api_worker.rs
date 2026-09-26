//! Conformance tests for the worker protocol (DESIGN §3, §4.2, §4.3, §4.4).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

fn err(name: &str, message: &str) -> Value {
    json!({ "name": name, "message": message })
}

// ----- poll ------------------------------------------------------------------------

#[tokio::test]
async fn poll_leases_a_run() {
    let app = TestApp::new().await;
    let id = app
        .start(json!({ "workflow": "w", "input": {"x": 1}, "metadata": "m" }))
        .await["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let before = now_ms();
    let tasks = app
        .poll_with(&["w"], json!({ "worker_id": "worker-a", "lease_ms": 5000 }))
        .await;
    let after = now_ms();
    assert_eq!(tasks.len(), 1);
    let t = &tasks[0];
    let lease = lease_of(t);
    assert!(!lease.is_empty());
    let run = &t["run"];
    assert_eq!(id_of(run), id);
    assert_eq!(run["status"], "running");
    assert_eq!(run["attempt"], 1);
    assert_eq!(run["wake_at"], Value::Null);
    assert_eq!(run["worker_id"], "worker-a");
    assert_eq!(run["input"], json!({"x": 1}));
    assert_eq!(run["metadata"], "m");
    assert_between(ms(&run["started_at"]), before, after);
    let expires = ms(&t["lease_expires_at"]);
    assert_between(expires, before + 5000, after + 5000);
    assert_eq!(ms(&run["lease_expires_at"]), expires);
    assert_between(ms(&t["server_time"]), before, after);
    assert_eq!(expires - ms(&t["server_time"]), 5000);
    assert_eq!(t["steps"], json!([]));

    // The stored run agrees.
    let stored = app.run(&id).await;
    assert_eq!(stored["status"], "running");
    assert_eq!(ms(&stored["lease_expires_at"]), expires);

    // Not handed out twice.
    assert!(app.poll_one("w").await.is_none());

    let events = app.events(&id).await;
    let started = event(&events, "run.started");
    assert_eq!(started["data"]["attempt"], 1);
    assert_eq!(started["data"]["worker_id"], "worker-a");
    assert_eq!(app.metrics.runs_leased.get(), 1);
    assert!(app.metrics.polls.get() >= 2);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn poll_uses_the_default_lease() {
    let app = TestApp::build(AppOptions {
        default_lease: Duration::from_secs(7),
        ..AppOptions::default()
    })
    .await;
    app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    assert_eq!(ms(&t["lease_expires_at"]) - ms(&t["server_time"]), 7000);
}

#[tokio::test]
async fn poll_validation() {
    let app = TestApp::new().await;
    let base = || json!({ "worker_id": "w1", "workflows": [{ "name": "w" }], "wait_ms": 0 });
    let with = |extra: Value| {
        let mut b = base();
        merge(&mut b, extra);
        b
    };
    let cases = vec![
        ("no workflows", with(json!({ "workflows": [] }))),
        (
            "duplicate workflows",
            with(json!({ "workflows": [{ "name": "a" }, { "name": "a" }] })),
        ),
        (
            "empty workflow name",
            with(json!({ "workflows": [{ "name": "" }] })),
        ),
        (
            "long workflow name",
            with(json!({ "workflows": [{ "name": "x".repeat(257) }] })),
        ),
        (
            "per-workflow max_tasks 0",
            with(json!({ "workflows": [{ "name": "a", "max_tasks": 0 }] })),
        ),
        (
            "default_timeout_ms 0",
            with(json!({ "workflows": [{ "name": "a", "default_timeout_ms": 0 }] })),
        ),
        (
            "unknown workflow field",
            with(json!({ "workflows": [{ "name": "a", "priority": 1 }] })),
        ),
        ("max_tasks 0", with(json!({ "max_tasks": 0 }))),
        ("max_tasks 101", with(json!({ "max_tasks": 101 }))),
        ("wait_ms too long", with(json!({ "wait_ms": 60_001 }))),
        ("wait_ms negative", with(json!({ "wait_ms": -1 }))),
        ("lease too short", with(json!({ "lease_ms": 999 }))),
        ("lease too long", with(json!({ "lease_ms": 3_600_001 }))),
        ("empty worker id", with(json!({ "worker_id": "" }))),
        (
            "long worker id",
            with(json!({ "worker_id": "x".repeat(257) })),
        ),
        ("empty queue", with(json!({ "queue": "" }))),
        ("unknown field", with(json!({ "priority": 1 }))),
        ("missing workflows", json!({ "worker_id": "w1" })),
        ("missing worker", json!({ "workflows": [{ "name": "w" }] })),
    ];
    for (what, body) in cases {
        let r = app.post("/v1/worker/poll", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: {}", r.text());
        r.assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    // Boundaries that are valid.
    for extra in [
        json!({ "max_tasks": 1 }),
        json!({ "max_tasks": 100 }),
        json!({ "lease_ms": 1000 }),
        json!({ "lease_ms": 3_600_000 }),
        json!({ "worker_id": "x".repeat(256) }),
        json!({ "workflows": [{ "name": "a", "default_timeout_ms": 1 }] }),
    ] {
        app.post("/v1/worker/poll", with(extra))
            .await
            .assert_status(StatusCode::OK);
    }
}

#[tokio::test]
async fn poll_respects_order_limits_queues_and_workflows() {
    let app = TestApp::new().await;
    let a1 = app.start_simple("a").await;
    let b1 = app.start_simple("b").await;
    let a2 = app.start_simple("a").await;
    let a3 = app.start_simple("a").await;
    let other_queue = app.start(json!({ "workflow": "a", "queue": "q2" })).await;
    let _later = app
        .start(json!({ "workflow": "a", "delay_ms": 60_000 }))
        .await;
    let _unknown = app.start_simple("c").await;

    // Oldest first, capped by the per-workflow limit.
    let tasks = app
        .poll_with(
            &[],
            json!({ "workflows": [{ "name": "a", "max_tasks": 2 }, { "name": "b" }], "max_tasks": 10 }),
        )
        .await;
    let ids: Vec<String> = tasks.iter().map(task_run_id).collect();
    assert_eq!(ids, [a1.clone(), b1.clone(), a2.clone()]);

    // max_tasks caps the total.
    let tasks = app.poll_with(&["a", "b"], json!({ "max_tasks": 1 })).await;
    assert_eq!(tasks.iter().map(task_run_id).collect::<Vec<_>>(), [a3]);

    // Nothing left on the default queue for a/b: the delayed run is not due.
    assert!(
        app.poll_with(&["a", "b"], json!({ "max_tasks": 100 }))
            .await
            .is_empty()
    );

    // Queues are isolated.
    let tasks = app
        .poll_with(&["a"], json!({ "queue": "q2", "max_tasks": 100 }))
        .await;
    assert_eq!(
        tasks.iter().map(task_run_id).collect::<Vec<_>>(),
        [id_of(&other_queue)]
    );

    // Workflow "c" is only handed to pollers that ask for it.
    let tasks = app.poll_with(&["c"], json!({ "max_tasks": 100 })).await;
    assert_eq!(tasks.len(), 1);
}

/// A poll's `default_timeout_ms` (the workflow definition's timeout) is
/// given to the runs it hands out that have none; their own timeout wins.
#[tokio::test]
async fn poll_applies_a_default_timeout_to_runs_without_one() {
    let app = TestApp::new().await;
    let plain = app.start(json!({ "workflow": "w" })).await;
    let own = app
        .start(json!({ "workflow": "w", "timeout_ms": 600_000 }))
        .await;
    let tasks = app
        .poll_with(
            &[],
            json!({ "workflows": [{ "name": "w", "default_timeout_ms": 60_000 }], "max_tasks": 10 }),
        )
        .await;
    assert_eq!(tasks.len(), 2);
    let task = |id: &Value| {
        tasks
            .iter()
            .find(|t| t["run"]["id"] == *id)
            .expect("task")
            .clone()
    };
    let t = task(&plain["id"]);
    assert_eq!(t["run"]["timeout_ms"], 60_000);
    assert_eq!(
        ms(&t["run"]["deadline_at"]),
        ms(&plain["created_at"]) + 60_000
    );
    assert_eq!(app.run(&id_of(&plain)).await["timeout_ms"], 60_000);
    let t = task(&own["id"]);
    assert_eq!(t["run"]["timeout_ms"], 600_000);
    assert_eq!(t["run"]["deadline_at"], own["deadline_at"]);
}

#[tokio::test]
async fn poll_returns_runs_ordered_by_wake_time() {
    let app = TestApp::new().await;
    // Created first but due later.
    let late = app.start(json!({ "workflow": "w", "delay_ms": 150 })).await;
    let early = app.start_simple("w").await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let tasks = app.poll_with(&["w"], json!({ "max_tasks": 10 })).await;
    assert_eq!(
        tasks.iter().map(task_run_id).collect::<Vec<_>>(),
        [early, id_of(&late)]
    );
}

#[tokio::test]
async fn long_poll_is_woken_by_a_new_run() {
    let app = Arc::new(TestApp::new().await);
    let poller = {
        let app = app.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let tasks = app.poll_with(&["w"], json!({ "wait_ms": 10_000 })).await;
            (tasks, started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Runs of other workflows / queues do not satisfy it.
    app.start_simple("other").await;
    app.start(json!({ "workflow": "w", "queue": "elsewhere" }))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!poller.is_finished());
    let id = app.start_simple("w").await;
    let (tasks, elapsed) = tokio::time::timeout(Duration::from_secs(5), poller)
        .await
        .expect("poll woken")
        .expect("task");
    assert_eq!(tasks.len(), 1);
    assert_eq!(task_run_id(&tasks[0]), id);
    assert!(elapsed < Duration::from_secs(5));
}

#[tokio::test]
async fn long_poll_is_woken_when_a_delayed_run_becomes_due() {
    let app = TestApp::new().await;
    let id = id_of(&app.start(json!({ "workflow": "w", "delay_ms": 400 })).await);
    let started = Instant::now();
    let tasks = app.poll_with(&["w"], json!({ "wait_ms": 10_000 })).await;
    let elapsed = started.elapsed();
    assert_eq!(tasks.len(), 1);
    assert_eq!(task_run_id(&tasks[0]), id);
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[tokio::test]
async fn long_poll_times_out_empty() {
    let app = TestApp::new().await;
    let started = Instant::now();
    let tasks = app.poll_with(&["w"], json!({ "wait_ms": 300 })).await;
    let elapsed = started.elapsed();
    assert!(tasks.is_empty());
    assert!(elapsed >= Duration::from_millis(280), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[tokio::test]
async fn many_long_polls_share_new_runs_without_duplicates() {
    let app = Arc::new(TestApp::new().await);
    let mut pollers = Vec::new();
    for i in 0..20 {
        let app = app.clone();
        pollers.push(tokio::spawn(async move {
            app.poll_with(
                &["w"],
                json!({ "worker_id": format!("w{i}"), "wait_ms": 3_000, "max_tasks": 3 }),
            )
            .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut ids = std::collections::HashSet::new();
    for _ in 0..10 {
        ids.insert(app.start_simple("w").await);
    }
    let mut got = Vec::new();
    for p in pollers {
        got.extend(p.await.expect("poller").iter().map(task_run_id));
    }
    let unique: std::collections::HashSet<_> = got.iter().cloned().collect();
    assert_eq!(got.len(), unique.len(), "a run was leased twice: {got:?}");
    assert_eq!(unique, ids);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn aborted_polls_never_leak_leases() {
    let app = Arc::new(TestApp::new().await);
    for round in 0..30u64 {
        let id = app.start_simple("w").await;
        // Drop the poll at some arbitrary point (possibly after the claim).
        let fut = app.poll_with(&["w"], json!({ "wait_ms": 1_000 }));
        let t = match tokio::time::timeout(Duration::from_micros(50 * round), fut).await {
            // The response arrived: we hold the lease.
            Ok(mut tasks) => tasks.pop().expect("task"),
            // Dropped mid-flight: the run was either never claimed or is
            // released because the response was lost. Either way it becomes
            // available again quickly.
            Err(_) => app.poll_run("w", &id, Duration::from_secs(5)).await,
        };
        assert_eq!(task_run_id(&t), id);
        app.complete_run(&id, &lease_of(&t), json!(round))
            .await
            .assert_status(StatusCode::OK);
    }
    // No run is left leased.
    let running = app.get("/v1/runs?status=running").await.json();
    assert_eq!(running["items"], json!([]));
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn aborted_poll_releases_with_event() {
    // A poll that is dropped while waiting, right when a run arrives: the run
    // must either stay pending or be released with `run.released`.
    let app = Arc::new(TestApp::new().await);
    let poller = {
        let app = app.clone();
        tokio::spawn(async move { app.poll_with(&["w"], json!({ "wait_ms": 10_000 })).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id = app.start_simple("w").await;
    poller.abort();
    let _ = poller.await;
    let run = app
        .eventually(Duration::from_secs(5), "run available", || {
            let app = app.clone();
            let id = id.clone();
            async move {
                let run = app.run(&id).await;
                (run["status"] != "running").then_some(run)
            }
        })
        .await;
    let events = app.event_types(&id).await;
    if run["status"] == "pending" && events.contains(&"run.started".to_owned()) {
        let all = app.events(&id).await;
        assert_eq!(
            event(&all, "run.released")["data"]["reason"],
            "poll aborted"
        );
    }
}

// ----- lease checks & heartbeat -------------------------------------------------------

#[tokio::test]
async fn lease_checks() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let missing = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";

    // Pending run: not leased.
    app.complete_step(&id, "nope", "s", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");
    let t = app.poll_one("w").await.expect("task");
    let lease = lease_of(&t);

    let calls: Vec<(&str, Value)> = vec![
        ("steps/complete", json!({ "key": "k" })),
        (
            "steps/fail",
            json!({ "key": "k", "attempt": 1, "error": err("E", "m") }),
        ),
        ("steps/sleep", json!({ "key": "k", "duration_ms": 10 })),
        ("steps/wait-signal", json!({ "key": "k", "signal": "s" })),
        ("steps/invoke", json!({ "key": "k", "workflow": "child" })),
        ("suspend", json!({})),
        ("complete", json!({})),
        ("fail", json!({ "error": err("E", "m") })),
        ("release", json!({})),
    ];
    for (path, body) in &calls {
        // Wrong lease id.
        let mut b = body.clone();
        merge(&mut b, json!({ "lease_id": "wrong" }));
        app.post(&format!("/v1/runs/{id}/{path}"), b.clone())
            .await
            .assert_problem(StatusCode::CONFLICT, "lease_lost");
        // Unknown run.
        let mut b2 = body.clone();
        merge(&mut b2, json!({ "lease_id": lease }));
        app.post(&format!("/v1/runs/{missing}/{path}"), b2)
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
        // Missing lease id.
        app.post(&format!("/v1/runs/{id}/{path}"), body.clone())
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    // None of that changed the run.
    assert!(app.steps(&id).await.is_empty());
    let run = app.run(&id).await;
    assert_eq!(run["status"], "running");
    assert_eq!(app.children(&id).await.len(), 0);
}

#[tokio::test]
async fn lease_authenticated_calls_extend_the_lease() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app
        .poll_with(&["w"], json!({ "lease_ms": 2000 }))
        .await
        .pop()
        .expect("task");
    let lease = lease_of(&t);
    let first = ms(&t["lease_expires_at"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    app.complete_step(&id, &lease, "s", json!(1))
        .await
        .assert_status(StatusCode::OK);
    let extended = ms(&app.run(&id).await["lease_expires_at"]);
    assert!(
        extended >= first + 250,
        "extended to now + lease_ms: {first} -> {extended}"
    );
    // Never shortened.
    let hb = app
        .post(
            "/v1/worker/heartbeat",
            json!({ "worker_id": "w1", "leases": [{ "run_id": id, "lease_id": lease }] }),
        )
        .await
        .json();
    assert!(ms(&hb["leases"][0]["lease_expires_at"]) >= extended);
}

#[tokio::test]
async fn heartbeat_reports_every_lease() {
    let app = TestApp::new().await;
    let a = app.start_simple("w").await;
    let b = app.start_simple("w").await;
    let tasks = app
        .poll_with(&["w"], json!({ "max_tasks": 2, "lease_ms": 10_000 }))
        .await;
    assert_eq!(tasks.len(), 2);
    let lease_a = tasks
        .iter()
        .find(|t| task_run_id(t) == a)
        .map(lease_of)
        .expect("a");
    let lease_b = tasks
        .iter()
        .find(|t| task_run_id(t) == b)
        .map(lease_of)
        .expect("b");
    let completed = app.start_simple("w").await;
    let tc = app.poll_one("w").await.expect("task");
    app.complete_run(&completed, &lease_of(&tc), json!(1))
        .await
        .assert_status(StatusCode::OK);

    let before = now_ms();
    let r = app
        .post(
            "/v1/worker/heartbeat",
            json!({
                "worker_id": "w1",
                "leases": [
                    { "run_id": a, "lease_id": lease_a },
                    { "run_id": b, "lease_id": "wrong" },
                    { "run_id": "missing", "lease_id": lease_b },
                    { "run_id": completed, "lease_id": lease_of(&tc) },
                ],
            }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let leases = r.json()["leases"].as_array().expect("leases").clone();
    assert_eq!(leases.len(), 4);
    assert_eq!(leases[0]["run_id"], a.as_str());
    assert_eq!(leases[0]["ok"], true);
    assert_eq!(leases[0]["run_status"], "running");
    // Extended to at least now + the run's lease_ms (10 s).
    assert!(ms(&leases[0]["lease_expires_at"]) >= before + 10_000);
    assert_eq!(
        leases[1],
        json!({ "run_id": b, "ok": false, "lease_expires_at": null, "run_status": "running" })
    );
    assert_eq!(
        leases[2],
        json!({ "run_id": "missing", "ok": false, "lease_expires_at": null, "run_status": null })
    );
    assert_eq!(leases[3]["ok"], false);
    assert_eq!(leases[3]["run_status"], "completed");

    // Empty heartbeat is a liveness signal.
    let r = app
        .post("/v1/worker/heartbeat", json!({ "worker_id": "w1" }))
        .await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json(), json!({ "leases": [] }));

    for body in [
        json!({ "worker_id": "" }),
        json!({ "worker_id": "x".repeat(257) }),
        json!({ "leases": [] }),
        json!({ "worker_id": "w", "leases": [{ "run_id": "a" }] }),
        json!({ "worker_id": "w", "extra": true }),
    ] {
        app.post("/v1/worker/heartbeat", body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_invariants(&app.db_path);
}

// ----- deregister ----------------------------------------------------------------------

#[tokio::test]
async fn deregister_releases_the_runs_of_a_worker() {
    let app = TestApp::new().await;
    let a = app.start_simple("w").await;
    let b = app.start_simple("w").await;
    let tasks = app
        .poll_with(&["w"], json!({ "worker_id": "leaving", "max_tasks": 1 }))
        .await;
    assert_eq!(task_run_id(&tasks[0]), a);
    let other = app
        .poll_with(&["w"], json!({ "worker_id": "staying", "max_tasks": 1 }))
        .await;
    assert_eq!(task_run_id(&other[0]), b);

    let r = app
        .post("/v1/worker/deregister", json!({ "worker_id": "leaving" }))
        .await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json(), json!({ "released": [a] }));
    let run = app.run(&a).await;
    assert_eq!(run["status"], "pending");
    assert_eq!(run["worker_id"], "leaving");
    assert_eq!(run["lease_expires_at"], Value::Null);
    let events = app.events(&a).await;
    let last = events.last().expect("event");
    assert_eq!(last["type"], "run.released");
    assert_eq!(last["data"], json!({ "reason": "worker deregistered" }));
    assert_eq!(app.run(&b).await["status"], "running");
    let workers = app.get("/v1/workers").await.json();
    let ids: Vec<&str> = workers["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|w| w["worker_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["staying"]);
    // The released run is handed out again right away.
    let again = app.poll_one("w").await.expect("task");
    assert_eq!(task_run_id(&again), a);

    // Idempotent for unknown workers.
    let r = app
        .post("/v1/worker/deregister", json!({ "worker_id": "leaving" }))
        .await;
    assert_eq!(r.json(), json!({ "released": [] }));
    for body in [
        json!({}),
        json!({ "worker_id": "" }),
        json!({ "worker_id": "x".repeat(257) }),
        json!({ "worker_id": "w", "extra": true }),
    ] {
        app.post("/v1/worker/deregister", body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_invariants(&app.db_path);
}

// ----- complete_step -----------------------------------------------------------------

#[tokio::test]
async fn complete_step_records_once() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    let lease = lease_of(&t);
    let before = now_ms();
    let r = app
        .complete_step(&id, &lease, "fetch", json!({"rows": 3}))
        .await;
    r.assert_status(StatusCode::OK);
    let step = r.json();
    assert_eq!(step["key"], "fetch");
    assert_eq!(step["kind"], "run");
    assert_eq!(step["status"], "completed");
    assert_eq!(step["attempts"], 1);
    assert_eq!(step["output"], json!({"rows": 3}));
    assert_eq!(step["error"], Value::Null);
    assert_eq!(step["wake_at"], Value::Null);
    assert_eq!(step["signal"], Value::Null);
    assert_eq!(step["child_run_id"], Value::Null);
    assert!(ms(&step["completed_at"]) >= before);
    assert_eq!(step["seq"], 1, "the first step resolved in the run");
    assert!(ms(&step["created_at"]) >= before);

    // A second completion returns the stored result (first wins).
    let again = app
        .complete_step(&id, &lease, "fetch", json!("other"))
        .await;
    again.assert_status(StatusCode::OK);
    assert_eq!(again.json(), step);

    // Output may be omitted (null).
    let r = app
        .post(
            &format!("/v1/runs/{id}/steps/complete"),
            json!({ "lease_id": lease, "key": "void" }),
        )
        .await;
    assert_eq!(r.json()["output"], Value::Null);

    let steps = app.steps(&id).await;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0], step);
    let events = app.events(&id).await;
    assert_eq!(count_events(&events, "step.completed"), 2);
    assert_eq!(event(&events, "step.completed")["step_key"], "fetch");
    assert_eq!(app.metrics.steps_completed.get(), 2);

    // Key validation.
    for key in [
        json!(""),
        json!("k".repeat(513)),
        json!("a\u{1b}b"),
        json!(null),
    ] {
        app.post(
            &format!("/v1/runs/{id}/steps/complete"),
            json!({ "lease_id": lease, "key": key }),
        )
        .await
        .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    app.complete_step(&id, &lease, &"k".repeat(512), json!(1))
        .await
        .assert_status(StatusCode::OK);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn step_kind_conflicts() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let url = |p: &str| format!("/v1/runs/{id}/steps/{p}");
    app.post(
        &url("sleep"),
        json!({ "lease_id": lease, "key": "nap", "duration_ms": 60_000 }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        &url("wait-signal"),
        json!({ "lease_id": lease, "key": "sig", "signal": "s" }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        &url("invoke"),
        json!({ "lease_id": lease, "key": "kid", "workflow": "c" }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.complete_step(&id, &lease, "run", json!(1))
        .await
        .assert_status(StatusCode::OK);

    let attempts: Vec<(&str, Value)> = vec![
        ("complete", json!({ "lease_id": lease, "key": "nap" })),
        (
            "fail",
            json!({ "lease_id": lease, "key": "sig", "attempt": 1, "error": err("E", "m") }),
        ),
        (
            "sleep",
            json!({ "lease_id": lease, "key": "run", "duration_ms": 1 }),
        ),
        (
            "wait-signal",
            json!({ "lease_id": lease, "key": "kid", "signal": "s" }),
        ),
        (
            "invoke",
            json!({ "lease_id": lease, "key": "nap", "workflow": "c" }),
        ),
        (
            "sleep",
            json!({ "lease_id": lease, "key": "sig", "duration_ms": 1 }),
        ),
        ("complete", json!({ "lease_id": lease, "key": "kid" })),
    ];
    for (path, body) in attempts {
        app.post(&url(path), body)
            .await
            .assert_problem(StatusCode::CONFLICT, "step_conflict");
    }
    assert_eq!(app.steps(&id).await.len(), 4);
    assert_invariants(&app.db_path);
}

// ----- fail_step ---------------------------------------------------------------------

#[tokio::test]
async fn fail_step_retry_then_complete() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    let lease = lease_of(&t);
    let url = format!("/v1/runs/{id}/steps/fail");

    let before = now_ms();
    let r = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "flaky", "attempt": 1, "error": err("TypeError", "nope"), "retry_delay_ms": 200 }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let step = r.json();
    assert_eq!(step["status"], "retrying");
    assert_eq!(step["kind"], "run");
    assert_eq!(step["attempts"], 1);
    assert_eq!(step["error"], err("TypeError", "nope"));
    assert_eq!(step["completed_at"], Value::Null);
    assert_eq!(step["seq"], Value::Null, "an open step has no seq");
    // 200 ms is raised to the server's --min-retry-delay (default 1 s).
    let wake = ms(&step["wake_at"]);
    assert_between(wake, before + 1000, now_ms() + 1000);

    // Duplicate report of attempt 1: unchanged.
    let dup = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "flaky", "attempt": 1, "error": err("Other", "x"), "retry_delay_ms": 5000 }),
        )
        .await;
    dup.assert_status(StatusCode::OK);
    assert_eq!(dup.json(), step);

    let events = app.events(&id).await;
    let e = event(&events, "step.retry_scheduled");
    assert_eq!(e["step_key"], "flaky");
    assert_eq!(e["data"]["attempt"], 1);
    assert_eq!(e["data"]["error"]["message"], "nope");
    assert!(!e["data"]["wake_at"].is_null());
    assert_eq!(count_events(&events, "step.retry_scheduled"), 1);
    assert_eq!(app.metrics.steps_retried.get(), 1);

    // Suspend: the run wakes at the retry time.
    let r = app.suspend(&id, &lease).await;
    r.assert_status(StatusCode::OK);
    let run = r.json();
    assert_eq!(run["status"], "suspended");
    assert_eq!(ms(&run["wake_at"]), wake);
    assert!(run.get("input").is_none(), "suspend returns a summary");
    assert!(
        app.poll_one("w").await.is_none(),
        "not claimable before the retry time"
    );

    let t = app.poll_run("w", &id, Duration::from_secs(5)).await;
    assert!(ms(&t["server_time"]) >= wake);
    assert_eq!(t["run"]["attempt"], 2);
    let s = step_of(&t, "flaky");
    assert_eq!(s["status"], "retrying");
    let lease = lease_of(&t);

    // Attempt 2 succeeds.
    let done = app
        .complete_step(&id, &lease, "flaky", json!("ok"))
        .await
        .json();
    assert_eq!(done["status"], "completed");
    assert_eq!(done["attempts"], 2);
    assert_eq!(done["output"], "ok");
    assert_eq!(done["error"], Value::Null);
    assert_eq!(done["wake_at"], Value::Null);
    assert_eq!(done["seq"], 1);

    // Now that it completed, failing it again is invalid.
    app.post(
        &url,
        json!({ "lease_id": lease, "key": "flaky", "attempt": 3, "error": err("E", "m") }),
    )
    .await
    .assert_problem(StatusCode::CONFLICT, "invalid_state");
    app.complete_run(&id, &lease, json!(null))
        .await
        .assert_status(StatusCode::OK);
    assert_invariants(&app.db_path);
}

fn step_of<'a>(task: &'a Value, key: &str) -> &'a Value {
    step(task["steps"].as_array().expect("steps"), key)
}

#[tokio::test]
async fn fail_step_permanently() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let url = format!("/v1/runs/{id}/steps/fail");

    let full_error = json!({ "name": "E", "message": "bad", "stack": "at x", "data": {"code": 7} });
    let r = app
        .post(&url, json!({ "lease_id": lease, "key": "s", "attempt": 1, "error": err("E", "first"), "retry_delay_ms": 0 }))
        .await;
    assert_eq!(r.json()["status"], "retrying");
    let before = now_ms();
    let r = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "s", "attempt": 2, "error": full_error }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let step = r.json();
    assert_eq!(step["status"], "failed");
    assert_eq!(step["attempts"], 2);
    assert_eq!(step["error"], full_error);
    assert_eq!(step["wake_at"], Value::Null);
    assert!(ms(&step["completed_at"]) >= before);
    let events = app.events(&id).await;
    let e = event(&events, "step.failed");
    assert_eq!(e["data"]["attempt"], 2);
    assert_eq!(e["data"]["error"]["message"], "bad");
    assert_eq!(app.metrics.steps_failed.get(), 1);

    // Completing or failing (a new attempt) a failed step is invalid.
    app.complete_step(&id, &lease, "s", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
    app.post(
        &url,
        json!({ "lease_id": lease, "key": "s", "attempt": 3, "error": err("E", "m") }),
    )
    .await
    .assert_problem(StatusCode::CONFLICT, "invalid_state");

    // First attempt of a new step failing permanently.
    let r = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "s2", "attempt": 1, "error": err("E", "m") }),
        )
        .await;
    assert_eq!(r.json()["status"], "failed");
    assert_eq!(r.json()["attempts"], 1);

    // Validation.
    for body in [
        json!({ "lease_id": lease, "key": "v", "attempt": 0, "error": err("E", "m") }),
        json!({ "lease_id": lease, "key": "v", "attempt": -1, "error": err("E", "m") }),
        json!({ "lease_id": lease, "key": "v", "attempt": 1 }),
        json!({ "lease_id": lease, "key": "v", "attempt": 1, "error": { "name": "E" } }),
        json!({ "lease_id": lease, "key": "v", "attempt": 1, "error": err("E", "m"), "retry_delay_ms": -5 }),
        json!({ "lease_id": lease, "key": "", "attempt": 1, "error": err("E", "m") }),
    ] {
        app.post(&url, body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_invariants(&app.db_path);
}

// ----- sleep_step ----------------------------------------------------------------------

#[tokio::test]
async fn sleep_step_variants() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let url = format!("/v1/runs/{id}/steps/sleep");

    // Zero duration completes immediately.
    let s = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "zero", "duration_ms": 0 }),
        )
        .await
        .json();
    assert_eq!(s["kind"], "sleep");
    assert_eq!(s["status"], "completed");
    assert_eq!(s["output"], Value::Null);
    assert!(!s["completed_at"].is_null());

    // A past `until` completes immediately.
    let s = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "past", "until": "2000-01-01T00:00:00Z" }),
        )
        .await
        .json();
    assert_eq!(s["status"], "completed");

    // A future sleep waits.
    let before = now_ms();
    let s = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "nap", "duration_ms": 60_000 }),
        )
        .await
        .json();
    assert_eq!(s["status"], "waiting");
    assert_eq!(s["completed_at"], Value::Null);
    let wake = ms(&s["wake_at"]);
    assert_between(wake, before + 60_000, now_ms() + 60_000);
    // Repeating returns it unchanged (even with other parameters).
    let again = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "nap", "duration_ms": 1 }),
        )
        .await
        .json();
    assert_eq!(again, s);

    let s = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "until", "until": "2999-01-01T00:00:00Z" }),
        )
        .await
        .json();
    assert_eq!(s["wake_at"], "2999-01-01T00:00:00.000Z");

    let events = app.events(&id).await;
    let e = events
        .iter()
        .find(|e| e["type"] == "step.sleeping" && e["step_key"] == "nap")
        .expect("step.sleeping");
    assert_eq!(ms(&e["data"]["wake_at"]), wake);
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "step.completed" && e["step_key"] == "zero"),
        "immediate sleep emits step.completed"
    );

    for body in [
        json!({ "lease_id": lease, "key": "x" }),
        json!({ "lease_id": lease, "key": "x", "duration_ms": 5, "until": "2999-01-01T00:00:00Z" }),
        json!({ "lease_id": lease, "key": "x", "duration_ms": -5 }),
        json!({ "lease_id": lease, "key": "x", "until": "soon" }),
    ] {
        app.post(&url, body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn durable_sleep_lifecycle() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    app.complete_step(&id, &lease, "before", json!(1))
        .await
        .assert_status(StatusCode::OK);
    let s = app
        .post(
            &format!("/v1/runs/{id}/steps/sleep"),
            json!({ "lease_id": lease, "key": "nap", "duration_ms": 300 }),
        )
        .await
        .json();
    let wake = ms(&s["wake_at"]);
    let run = app.suspend(&id, &lease).await.json();
    assert_eq!(run["status"], "suspended");
    assert_eq!(ms(&run["wake_at"]), wake);
    assert_eq!(run["lease_expires_at"], Value::Null);
    let e = event(&app.events(&id).await, "run.suspended").clone();
    assert_eq!(ms(&e["data"]["wake_at"]), wake);

    // The old lease is gone.
    app.complete_step(&id, &lease, "x", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");

    let t = app.poll_run("w", &id, Duration::from_secs(5)).await;
    assert!(ms(&t["server_time"]) >= wake);
    let nap = step_of(&t, "nap");
    assert_eq!(nap["status"], "completed", "due sleep resolved at claim");
    assert!(!nap["completed_at"].is_null());
    assert_eq!(step_of(&t, "before")["output"], 1);
    assert_eq!(t["run"]["attempt"], 2);
    let events = app.events(&id).await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "step.completed" && e["step_key"] == "nap")
    );
    app.complete_run(&id, &lease_of(&t), json!("rested"))
        .await
        .assert_status(StatusCode::OK);
    let types = app.event_types(&id).await;
    assert_eq!(
        types,
        [
            "run.created",
            "run.started",
            "step.completed",
            "step.sleeping",
            "run.suspended",
            "run.started",
            "step.completed",
            "run.completed"
        ]
    );
    assert_invariants(&app.db_path);
}

// ----- suspend -----------------------------------------------------------------------

#[tokio::test]
async fn suspend_requires_something_to_wait_for() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    app.suspend(&id, &lease)
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
    // A completed step is not something to wait for either.
    app.complete_step(&id, &lease, "done", json!(1))
        .await
        .assert_status(StatusCode::OK);
    app.suspend(&id, &lease)
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
    // The lease is still valid after the rejected suspend.
    assert_eq!(app.run(&id).await["status"], "running");
    app.complete_run(&id, &lease, json!(1))
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn suspend_picks_the_earliest_timer() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let s1 = app
        .post(
            &format!("/v1/runs/{id}/steps/sleep"),
            json!({ "lease_id": lease, "key": "long", "duration_ms": 600_000 }),
        )
        .await
        .json();
    let s2 = app
        .post(
            &format!("/v1/runs/{id}/steps/wait-signal"),
            json!({ "lease_id": lease, "key": "sig", "signal": "s", "timeout_ms": 300_000 }),
        )
        .await
        .json();
    app.post(
        &format!("/v1/runs/{id}/steps/invoke"),
        json!({ "lease_id": lease, "key": "kid", "workflow": "c" }),
    )
    .await
    .assert_status(StatusCode::OK);
    let run = app.suspend(&id, &lease).await.json();
    assert_eq!(ms(&run["wake_at"]), ms(&s2["wake_at"]));
    assert!(ms(&s1["wake_at"]) > ms(&s2["wake_at"]));
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn suspend_waiting_forever_for_signal() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let s = app
        .post(
            &format!("/v1/runs/{id}/steps/wait-signal"),
            json!({ "lease_id": lease, "key": "approval", "signal": "approve" }),
        )
        .await
        .json();
    assert_eq!(s["kind"], "signal");
    assert_eq!(s["status"], "waiting");
    assert_eq!(s["signal"], "approve");
    assert_eq!(s["wake_at"], Value::Null);
    let e = event(&app.events(&id).await, "step.waiting_signal").clone();
    assert_eq!(e["data"]["signal"], "approve");
    assert_eq!(e["data"]["timeout_at"], Value::Null);

    let run = app.suspend(&id, &lease).await.json();
    assert_eq!(run["status"], "suspended");
    assert_eq!(run["wake_at"], Value::Null);
    assert!(app.poll_one("w").await.is_none());

    // Signal delivery wakes it.
    let r = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "approve", "payload": {"ok": true} }),
        )
        .await;
    r.assert_status(StatusCode::ACCEPTED);
    let res = r.json();
    assert_eq!(res["delivered_to_step"], "approval");
    assert_eq!(res["duplicate"], false);
    let run = app.run(&id).await;
    assert_eq!(run["status"], "suspended");
    assert!(!run["wake_at"].is_null(), "claimable now");
    let events = app.events(&id).await;
    let recv = events
        .iter()
        .rev()
        .find(|e| e["type"] == "signal.received")
        .expect("received");
    assert_eq!(recv["data"]["name"], "approve");
    assert_eq!(recv["data"]["delivered_to_step"], "approval");
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "step.completed" && e["step_key"] == "approval")
    );

    let t = app.poll_one("w").await.expect("woken run is claimable");
    let s = step_of(&t, "approval");
    assert_eq!(s["status"], "completed");
    assert_eq!(s["output"], json!({"ok": true}));

    // Once consumed, a new signal of the same name is buffered.
    let r = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "approve" }),
        )
        .await
        .json();
    assert_eq!(r["delivered_to_step"], Value::Null);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn signal_waits_are_served_oldest_first() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let url = format!("/v1/runs/{id}/steps/wait-signal");
    for key in ["first", "second"] {
        app.post(
            &url,
            json!({ "lease_id": lease, "key": key, "signal": "s" }),
        )
        .await
        .assert_status(StatusCode::OK);
    }
    let r1 = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "s", "payload": 1 }),
        )
        .await
        .json();
    let r2 = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "s", "payload": 2 }),
        )
        .await
        .json();
    assert_eq!(r1["delivered_to_step"], "first");
    assert_eq!(r2["delivered_to_step"], "second");
    // Buffered signals are also consumed oldest first.
    for p in [10, 20] {
        app.post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "b", "payload": p }),
        )
        .await
        .assert_status(StatusCode::ACCEPTED);
    }
    let a = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "ba", "signal": "b" }),
        )
        .await
        .json();
    let b = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "bb", "signal": "b" }),
        )
        .await
        .json();
    let c = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "bc", "signal": "b" }),
        )
        .await
        .json();
    assert_eq!(a["output"], 10);
    assert_eq!(b["output"], 20);
    assert_eq!(c["status"], "waiting");
    // Repeating a completed wait returns it unchanged.
    let a2 = app
        .post(
            &url,
            json!({ "lease_id": lease, "key": "ba", "signal": "b" }),
        )
        .await
        .json();
    assert_eq!(a2, a);

    for body in [
        json!({ "lease_id": lease, "key": "x", "signal": "" }),
        json!({ "lease_id": lease, "key": "x" }),
        json!({ "lease_id": lease, "key": "x", "signal": "s", "timeout_ms": -1 }),
    ] {
        app.post(&url, body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn signal_wait_times_out() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let before = now_ms();
    let s = app
        .post(
            &format!("/v1/runs/{id}/steps/wait-signal"),
            json!({ "lease_id": lease, "key": "sig", "signal": "s", "timeout_ms": 300 }),
        )
        .await
        .json();
    let timeout_at = ms(&s["wake_at"]);
    assert_between(timeout_at, before + 300, now_ms() + 300);
    let e = event(&app.events(&id).await, "step.waiting_signal").clone();
    assert_eq!(ms(&e["data"]["timeout_at"]), timeout_at);
    let run = app.suspend(&id, &lease).await.json();
    assert_eq!(ms(&run["wake_at"]), timeout_at);

    let t = app.poll_run("w", &id, Duration::from_secs(5)).await;
    let s = step_of(&t, "sig");
    assert_eq!(s["status"], "timed_out");
    assert_eq!(s["output"], Value::Null);
    let events = app.events(&id).await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "step.timed_out" && e["step_key"] == "sig")
    );

    // A late signal is buffered, not delivered to the timed out step.
    let r = app
        .post(&format!("/v1/runs/{id}/signals"), json!({ "name": "s" }))
        .await
        .json();
    assert_eq!(r["delivered_to_step"], Value::Null);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn signal_while_running_sets_wake_pending() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    app.post(
        &format!("/v1/runs/{id}/steps/wait-signal"),
        json!({ "lease_id": lease, "key": "sig", "signal": "go" }),
    )
    .await
    .assert_status(StatusCode::OK);
    // Delivered while the worker still holds the lease.
    let r = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "go", "payload": "p" }),
        )
        .await
        .json();
    assert_eq!(r["delivered_to_step"], "sig");
    assert_eq!(app.run(&id).await["status"], "running");

    // The worker (which has not seen the delivery) suspends: it wakes immediately.
    let before = now_ms();
    let run = app.suspend(&id, &lease).await.json();
    assert_eq!(run["status"], "suspended");
    assert!(ms(&run["wake_at"]) <= now_ms());
    assert!(ms(&run["wake_at"]) >= before - 1);
    let t = app.poll_one("w").await.expect("claimable immediately");
    assert_eq!(step_of(&t, "sig")["output"], "p");

    // wake_pending was consumed by that suspend: a new suspend with a timer
    // waits for the timer.
    let lease = lease_of(&t);
    let s = app
        .post(
            &format!("/v1/runs/{id}/steps/sleep"),
            json!({ "lease_id": lease, "key": "nap", "duration_ms": 60_000 }),
        )
        .await
        .json();
    let run = app.suspend(&id, &lease).await.json();
    assert_eq!(run["wake_at"], s["wake_at"]);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn release_run_returns_the_run_to_the_queue() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    app.complete_step(&id, &lease, "a", json!(1))
        .await
        .assert_status(StatusCode::OK);
    let before = now_ms();
    let r = app
        .post(
            &format!("/v1/runs/{id}/release"),
            json!({ "lease_id": lease, "delay_ms": 60_000 }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let run = r.json();
    assert_eq!(run["status"], "pending");
    assert_between(ms(&run["wake_at"]), before + 60_000, now_ms() + 60_000);
    assert_eq!(run["lease_expires_at"], Value::Null);
    assert_eq!(run["worker_id"], "w1");
    assert!(app.poll_one("w").await.is_none());
    assert!(
        app.event_types(&id)
            .await
            .contains(&"run.released".to_owned())
    );
    app.complete_step(&id, &lease, "b", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");

    // Without a delay it is immediately claimable again.
    let id2 = app.start_simple("w2").await;
    let lease2 = lease_of(&app.poll_one("w2").await.expect("task"));
    app.post(
        &format!("/v1/runs/{id2}/release"),
        json!({ "lease_id": lease2 }),
    )
    .await
    .assert_status(StatusCode::OK);
    let t = app.poll_one("w2").await.expect("task");
    assert_eq!(t["run"]["attempt"], 2);
    app.post(
        &format!("/v1/runs/{id2}/release"),
        json!({ "lease_id": lease_of(&t), "delay_ms": -1 }),
    )
    .await
    .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    assert_invariants(&app.db_path);
}

// ----- complete / fail run -----------------------------------------------------------

#[tokio::test]
async fn complete_and_fail_run() {
    let app = TestApp::new().await;
    let run = app
        .start(json!({ "workflow": "w", "timeout_ms": 60_000 }))
        .await;
    let id = id_of(&run);
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let before = now_ms();
    let r = app.complete_run(&id, &lease, json!({"total": 3})).await;
    r.assert_status(StatusCode::OK);
    let summary = r.json();
    assert_eq!(summary["status"], "completed");
    assert!(summary.get("output").is_none(), "summary");
    assert!(ms(&summary["completed_at"]) >= before);
    assert_eq!(summary["deadline_at"], Value::Null);
    assert_eq!(summary["wake_at"], Value::Null);
    assert_eq!(summary["lease_expires_at"], Value::Null);
    let full = app.run(&id).await;
    assert_eq!(full["output"], json!({"total": 3}));
    assert_eq!(full["error"], Value::Null);
    assert_eq!(
        event(&app.events(&id).await, "run.completed")["run_id"],
        id.as_str()
    );
    assert_eq!(app.metrics.runs_completed.get(), 1);
    // Terminal: the lease is gone.
    app.complete_run(&id, &lease, json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");

    let id = app.start_simple("w").await;
    let lease = lease_of(&app.poll_one("w").await.expect("task"));
    let error = json!({ "name": "Error", "message": "kaput", "stack": "Error: kaput\n  at x", "data": [1] });
    let r = app
        .post(
            &format!("/v1/runs/{id}/fail"),
            json!({ "lease_id": lease, "error": error }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let summary = r.json();
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["error"], error);
    let e = event(&app.events(&id).await, "run.failed").clone();
    assert_eq!(e["data"]["error"]["message"], "kaput");
    assert_eq!(app.metrics.runs_failed.get(), 1);
    app.post(
        &format!("/v1/runs/{id}/fail"),
        json!({ "lease_id": lease, "error": error }),
    )
    .await
    .assert_problem(StatusCode::CONFLICT, "lease_lost");
    app.post(&format!("/v1/runs/{id}/fail"), json!({ "lease_id": lease }))
        .await
        .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    assert_invariants(&app.db_path);
}

// ----- children ----------------------------------------------------------------------

#[tokio::test]
async fn child_run_lifecycle() {
    let app = TestApp::new().await;
    let parent = app.start_simple("parent").await;
    let pl = lease_of(&app.poll_one("parent").await.expect("task"));
    let r = app
        .post(
            &format!("/v1/runs/{parent}/steps/invoke"),
            json!({ "lease_id": pl, "key": "child", "workflow": "kid", "queue": "kids", "input": {"n": 1}, "timeout_ms": 60_000, "metadata": "meta" }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let s = r.json();
    assert_eq!(s["kind"], "invoke");
    assert_eq!(s["status"], "waiting");
    assert_eq!(s["wake_at"], Value::Null);
    let child = s["child_run_id"].as_str().expect("child id").to_owned();

    // Invoking again returns the same step (no second child).
    let again = app
        .post(
            &format!("/v1/runs/{parent}/steps/invoke"),
            json!({ "lease_id": pl, "key": "child", "workflow": "kid", "queue": "kids" }),
        )
        .await
        .json();
    assert_eq!(again, s);
    assert_eq!(app.children(&parent).await.len(), 1);

    let c = app.run(&child).await;
    assert_eq!(c["workflow"], "kid");
    assert_eq!(c["queue"], "kids");
    assert_eq!(c["status"], "pending");
    assert_eq!(c["parent_run_id"], parent.as_str());
    assert_eq!(c["parent_step_key"], "child");
    assert_eq!(c["input"], json!({"n": 1}));
    assert_eq!(c["metadata"], "meta");
    assert_eq!(c["timeout_ms"], 60_000);
    assert_eq!(c["idempotency_key"], Value::Null);
    assert_eq!(app.event_types(&child).await, ["run.created"]);
    let pe = event(&app.events(&parent).await, "step.child_started").clone();
    assert_eq!(pe["step_key"], "child");
    assert_eq!(pe["data"]["child_run_id"], child.as_str());
    assert_eq!(pe["data"]["workflow"], "kid");

    let run = app.suspend(&parent, &pl).await.json();
    assert_eq!(run["wake_at"], Value::Null);

    // Execute the child.
    let ct = app
        .poll_with(&["kid"], json!({ "queue": "kids" }))
        .await
        .pop()
        .expect("child task");
    app.complete_run(&child, &lease_of(&ct), json!({"child": "result"}))
        .await
        .assert_status(StatusCode::OK);

    // Parent step completed and the parent was woken.
    let steps = app.steps(&parent).await;
    let st = step(&steps, "child");
    assert_eq!(st["status"], "completed");
    assert_eq!(st["output"], json!({"child": "result"}));
    let p = app.run(&parent).await;
    assert_eq!(p["status"], "suspended");
    assert!(!p["wake_at"].is_null());
    let t = app.poll_one("parent").await.expect("parent task");
    assert_eq!(step_of(&t, "child")["output"], json!({"child": "result"}));
    app.complete_run(&parent, &lease_of(&t), json!("all done"))
        .await
        .assert_status(StatusCode::OK);

    // Invoke validation.
    let p2 = app.start_simple("parent").await;
    let l2 = lease_of(&app.poll_one("parent").await.expect("task"));
    for body in [
        json!({ "lease_id": l2, "key": "c", "workflow": "" }),
        json!({ "lease_id": l2, "key": "c", "workflow": "k", "queue": "" }),
        json!({ "lease_id": l2, "key": "c", "workflow": "k", "timeout_ms": 0 }),
        json!({ "lease_id": l2, "key": "c" }),
    ] {
        app.post(&format!("/v1/runs/{p2}/steps/invoke"), body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    // Default queue for the child.
    let s = app
        .post(
            &format!("/v1/runs/{p2}/steps/invoke"),
            json!({ "lease_id": l2, "key": "c", "workflow": "k" }),
        )
        .await
        .json();
    let c = app.run(s["child_run_id"].as_str().expect("child")).await;
    assert_eq!(c["queue"], "default");
    assert_eq!(c["input"], Value::Null);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn child_completes_while_parent_is_running() {
    let app = TestApp::new().await;
    let parent = app.start_simple("parent").await;
    let lease = lease_of(&app.poll_one("parent").await.expect("task"));
    let s = app
        .post(
            &format!("/v1/runs/{parent}/steps/invoke"),
            json!({ "lease_id": lease, "key": "c", "workflow": "kid" }),
        )
        .await
        .json();
    let child = s["child_run_id"].as_str().expect("child").to_owned();
    let ct = app.poll_one("kid").await.expect("child task");
    app.complete_run(&child, &lease_of(&ct), json!(5))
        .await
        .assert_status(StatusCode::OK);
    assert_eq!(app.run(&parent).await["status"], "running");
    // The parent's next suspend returns immediately (wake pending).
    let run = app.suspend(&parent, &lease).await.json();
    assert!(!run["wake_at"].is_null());
    let t = app.poll_one("parent").await.expect("claimable");
    assert_eq!(step_of(&t, "c")["output"], 5);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn child_failure_and_cancellation_fail_the_parent_step() {
    let app = TestApp::new().await;
    let parent = app.start_simple("parent").await;
    let lease = lease_of(&app.poll_one("parent").await.expect("task"));
    let invoke = |key: &str| {
        let url = format!("/v1/runs/{parent}/steps/invoke");
        let body = json!({ "lease_id": lease, "key": key, "workflow": "kid" });
        let app = &app;
        async move {
            app.post(&url, body).await.json()["child_run_id"]
                .as_str()
                .expect("child")
                .to_owned()
        }
    };
    let failing = invoke("failing").await;
    let cancelled = invoke("cancelled").await;
    app.suspend(&parent, &lease)
        .await
        .assert_status(StatusCode::OK);

    let ct = app.poll_run("kid", &failing, Duration::from_secs(5)).await;
    let child_err = json!({ "name": "TypeError", "message": "bad input" });
    app.post(
        &format!("/v1/runs/{failing}/fail"),
        json!({ "lease_id": lease_of(&ct), "error": child_err }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{cancelled}/cancel"),
        json!({ "reason": "nope" }),
    )
    .await
    .assert_status(StatusCode::OK);

    let steps = app.steps(&parent).await;
    let f = step(&steps, "failing");
    assert_eq!(f["status"], "failed");
    assert_eq!(f["error"]["name"], "ChildRunFailed");
    assert_eq!(f["error"]["data"]["child_run_id"], failing.as_str());
    assert_eq!(f["error"]["data"]["error"], child_err);
    assert!(!f["completed_at"].is_null());
    let c = step(&steps, "cancelled");
    assert_eq!(c["status"], "failed");
    assert_eq!(c["error"]["name"], "ChildRunCancelled");
    assert_eq!(c["error"]["data"]["child_run_id"], cancelled.as_str());
    assert_eq!(c["error"]["data"]["error"]["name"], "RunCancelled");
    let events = app.events(&parent).await;
    assert_eq!(count_events(&events, "step.failed"), 2);

    let t = app.poll_one("parent").await.expect("parent woken");
    assert_eq!(step_of(&t, "failing")["status"], "failed");
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn cancel_cascades_to_descendants() {
    let app = TestApp::new().await;
    let root = app.start_simple("root").await;
    let rl = lease_of(&app.poll_one("root").await.expect("task"));
    let child = app
        .post(
            &format!("/v1/runs/{root}/steps/invoke"),
            json!({ "lease_id": rl, "key": "c", "workflow": "mid" }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("child")
        .to_owned();
    let cl = lease_of(&app.poll_one("mid").await.expect("task"));
    let grandchild = app
        .post(
            &format!("/v1/runs/{child}/steps/invoke"),
            json!({ "lease_id": cl, "key": "g", "workflow": "leaf" }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("grandchild")
        .to_owned();
    // A finished sibling is left alone.
    let done = app
        .post(
            &format!("/v1/runs/{root}/steps/invoke"),
            json!({ "lease_id": rl, "key": "d", "workflow": "leaf2" }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("done child")
        .to_owned();
    let dl = lease_of(&app.poll_one("leaf2").await.expect("task"));
    app.complete_run(&done, &dl, json!("ok"))
        .await
        .assert_status(StatusCode::OK);

    let r = app
        .post(
            &format!("/v1/runs/{root}/cancel"),
            json!({ "reason": "stop" }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json()["error"]["message"], "stop");
    for id in [&child, &grandchild] {
        let run = app.run(id).await;
        assert_eq!(run["status"], "cancelled", "{id}");
        assert_eq!(
            run["error"],
            json!({ "name": "RunCancelled", "message": "parent run cancelled" })
        );
        let e = event(&app.events(id).await, "run.cancelled").clone();
        assert_eq!(e["data"]["reason"], "parent run cancelled");
    }
    assert_eq!(app.run(&done).await["status"], "completed");
    // The mid-level worker lost its lease.
    app.complete_step(&child, &cl, "x", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");
    // Parent propagation updated the (terminal) parents' steps.
    assert_eq!(
        step(&app.steps(&root).await, "c")["error"]["name"],
        "ChildRunCancelled"
    );
    assert_eq!(step(&app.steps(&root).await, "d")["status"], "completed");
    assert_eq!(
        step(&app.steps(&child).await, "g")["error"]["name"],
        "ChildRunCancelled"
    );
    assert_eq!(app.metrics.runs_cancelled.get(), 3);
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn finishing_a_parent_cancels_its_children_and_retry_reinvokes() {
    let app = TestApp::new().await;
    let parent = app.start_simple("p").await;
    let lease = lease_of(&app.poll_one("p").await.expect("task"));
    let child = app
        .post(
            &format!("/v1/runs/{parent}/steps/invoke"),
            json!({ "lease_id": lease, "key": "c", "workflow": "k" }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("child")
        .to_owned();
    app.post(
        &format!("/v1/runs/{parent}/fail"),
        json!({ "lease_id": lease, "error": { "name": "E", "message": "m" } }),
    )
    .await
    .assert_status(StatusCode::OK);
    let c = app.run(&child).await;
    assert_eq!(c["status"], "cancelled");
    assert_eq!(c["error"]["message"], "parent run finished");
    // The parent is terminal, but its step was still updated.
    let st = step(&app.steps(&parent).await, "c").clone();
    assert_eq!(st["status"], "failed");
    assert_eq!(st["error"]["name"], "ChildRunCancelled");
    // Parent stays failed (not woken).
    assert_eq!(app.run(&parent).await["status"], "failed");

    // Retrying the parent deletes the failed invoke step so it re-invokes.
    app.post_empty(&format!("/v1/runs/{parent}/retry"))
        .await
        .assert_status(StatusCode::OK);
    let t = app.poll_one("p").await.expect("task");
    assert!(t["steps"].as_array().expect("steps").is_empty());
    let new_child = app
        .post(
            &format!("/v1/runs/{parent}/steps/invoke"),
            json!({ "lease_id": lease_of(&t), "key": "c", "workflow": "k" }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("child")
        .to_owned();
    assert_ne!(new_child, child);
    assert_eq!(app.children(&parent).await.len(), 2);
    assert_invariants(&app.db_path);
}

// ----- timeouts & lease expiry ---------------------------------------------------------

#[tokio::test]
async fn run_timeout_fails_the_run() {
    let app = Arc::new(TestApp::new().await);
    let parent = app.start_simple("p").await;
    let pl = lease_of(&app.poll_one("p").await.expect("task"));
    let child = app
        .post(
            &format!("/v1/runs/{parent}/steps/invoke"),
            json!({ "lease_id": pl, "key": "c", "workflow": "slow", "timeout_ms": 400 }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("child")
        .to_owned();
    app.suspend(&parent, &pl)
        .await
        .assert_status(StatusCode::OK);
    let grandchild_lease = {
        let t = app.poll_one("slow").await.expect("task");
        lease_of(&t)
    };
    let gc = app
        .post(
            &format!("/v1/runs/{child}/steps/invoke"),
            json!({ "lease_id": grandchild_lease, "key": "g", "workflow": "leaf" }),
        )
        .await
        .json()["child_run_id"]
        .as_str()
        .expect("gc")
        .to_owned();

    let run = app.wait_terminal(&child, Duration::from_secs(10)).await;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["error"]["name"], "RunTimedOut");
    assert_eq!(
        run["error"]["message"],
        "run exceeded its timeout of 400 ms"
    );
    assert_eq!(run["deadline_at"], Value::Null);
    assert_eq!(run["lease_expires_at"], Value::Null);
    let events = app.events(&child).await;
    assert_eq!(count_events(&events, "run.timed_out"), 1);
    assert_eq!(app.metrics.runs_timed_out.get(), 1);
    assert!(app.metrics.runs_failed.get() >= 1);

    // Worker notices.
    app.complete_step(&child, &grandchild_lease, "x", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");
    let hb = app
        .post(
            "/v1/worker/heartbeat",
            json!({ "worker_id": "w1", "leases": [{ "run_id": child, "lease_id": grandchild_lease }] }),
        )
        .await
        .json();
    assert_eq!(hb["leases"][0]["ok"], false);
    assert_eq!(hb["leases"][0]["run_status"], "failed");
    // Descendants cancelled, parent step failed and parent woken.
    assert_eq!(app.run(&gc).await["status"], "cancelled");
    let st = step(&app.steps(&parent).await, "c").clone();
    assert_eq!(st["status"], "failed");
    assert_eq!(st["error"]["name"], "ChildRunFailed");
    assert_eq!(st["error"]["data"]["error"]["name"], "RunTimedOut");
    assert!(!app.run(&parent).await["wake_at"].is_null());
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn pending_run_timeout_counts_from_the_scheduled_start() {
    let app = TestApp::new().await;
    let id = id_of(
        &app.start(json!({ "workflow": "w", "timeout_ms": 300 }))
            .await,
    );
    let run = app.wait_terminal(&id, Duration::from_secs(10)).await;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["error"]["name"], "RunTimedOut");
    assert!(app.poll_one("w").await.is_none());
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn expired_leases_are_requeued() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app
        .poll_with(&["w"], json!({ "lease_ms": 1000, "worker_id": "crashy" }))
        .await
        .pop()
        .expect("task");
    let old = lease_of(&t);
    app.complete_step(&id, &old, "a", json!("A"))
        .await
        .assert_status(StatusCode::OK);

    // Simulated crash: nobody heartbeats. The timer loop re-queues it.
    let started = Instant::now();
    let t2 = app.poll_run("w", &id, Duration::from_secs(10)).await;
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert_eq!(t2["run"]["attempt"], 2);
    assert_ne!(lease_of(&t2), old);
    assert_eq!(step_of(&t2, "a")["output"], "A");
    let events = app.events(&id).await;
    let e = event(&events, "run.lease_expired");
    assert_eq!(e["data"]["worker_id"], "crashy");
    assert_eq!(e["data"]["consecutive"], 1);
    assert_eq!(e["data"]["wake_at"], e["at"], "claimable at once");
    assert_eq!(t2["run"]["lease_expiries"], 1);
    assert_eq!(app.metrics.leases_expired.get(), 1);

    // The stale lease is fenced off.
    app.complete_step(&id, &old, "b", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");
    app.complete_run(&id, &lease_of(&t2), json!(1))
        .await
        .assert_status(StatusCode::OK);
    assert_eq!(
        app.run(&id).await["lease_expiries"],
        0,
        "progress resets it"
    );
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn heartbeats_keep_a_lease_alive() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app
        .poll_with(&["w"], json!({ "lease_ms": 1000 }))
        .await
        .pop()
        .expect("task");
    let lease = lease_of(&t);
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let hb = app
            .post(
                "/v1/worker/heartbeat",
                json!({ "worker_id": "w1", "leases": [{ "run_id": id, "lease_id": lease }] }),
            )
            .await
            .json();
        assert_eq!(hb["leases"][0]["ok"], true);
    }
    assert_eq!(app.run(&id).await["status"], "running");
    app.complete_run(&id, &lease, json!(1))
        .await
        .assert_status(StatusCode::OK);
    assert_eq!(app.metrics.leases_expired.get(), 0);
}

#[tokio::test]
async fn an_expired_but_unreaped_lease_is_still_valid() {
    // DESIGN §4.2: an expired lease that has not been reaped yet is still valid
    // (and gets extended). The reaper may win the race, so accept either
    // outcome but never a half state.
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app
        .poll_with(&["w"], json!({ "lease_ms": 1000 }))
        .await
        .pop()
        .expect("task");
    tokio::time::sleep(Duration::from_millis(1010)).await;
    let r = app
        .complete_step(&id, &lease_of(&t), "late", json!(1))
        .await;
    match r.status {
        StatusCode::OK => assert_eq!(app.run(&id).await["status"], "running"),
        StatusCode::CONFLICT => {
            r.assert_problem(StatusCode::CONFLICT, "lease_lost");
            assert_eq!(app.run(&id).await["status"], "pending");
        }
        other => panic!("unexpected {other}"),
    }
}

// ----- shutdown ------------------------------------------------------------------------

#[tokio::test]
async fn shutdown_releases_long_polls_and_then_rejects_calls() {
    let app = Arc::new(TestApp::new().await);
    let id = app.start_simple("other").await;
    let poller = {
        let app = app.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let tasks = app.poll_with(&["w"], json!({ "wait_ms": 30_000 })).await;
            (tasks, started.elapsed())
        })
    };
    let waiter = {
        let app = app.clone();
        let id = id.clone();
        tokio::spawn(async move {
            app.get(&format!("/v1/runs/{id}/wait?timeout_ms=30000"))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    app.engine.initiate_shutdown();
    let (tasks, elapsed) = tokio::time::timeout(Duration::from_secs(3), poller)
        .await
        .expect("poll released")
        .expect("task");
    assert!(tasks.is_empty());
    assert!(elapsed < Duration::from_secs(3));
    let r = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .expect("wait released")
        .expect("task");
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json()["status"], "pending");

    // New polls return empty immediately, even when work is available.
    let started = Instant::now();
    assert!(
        app.poll_with(&["other"], json!({ "wait_ms": 10_000 }))
            .await
            .is_empty()
    );
    assert!(started.elapsed() < Duration::from_secs(1));

    app.engine.shutdown().await;
    app.get(&format!("/v1/runs/{id}"))
        .await
        .assert_problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    app.post("/v1/runs", json!({ "workflow": "w" }))
        .await
        .assert_problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    app.post(
        "/v1/worker/poll",
        json!({ "worker_id": "w", "workflows": [{ "name": "w" }] }),
    )
    .await
    .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    let r = app.get("/readyz").await;
    r.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    app.get("/healthz").await.assert_status(StatusCode::OK);
    // Idempotent.
    app.engine.shutdown().await;
}
