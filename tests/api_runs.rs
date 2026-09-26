//! Conformance tests for the client-facing run endpoints (DESIGN §4.1).

mod common;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

// ----- start_run -------------------------------------------------------------------

#[tokio::test]
async fn start_run_creates_a_pending_run() {
    let app = TestApp::new().await;
    let before = now_ms();
    let r = app
        .post(
            "/v1/runs",
            json!({
                "workflow": "send-report",
                "input": {"to": "a@b.c", "n": [1, 2.5, null]},
                "metadata": {"team": "ops"},
            }),
        )
        .await;
    let after = now_ms();
    r.assert_status(StatusCode::CREATED);
    assert!(r.content_type().starts_with("application/json"));
    let body = r.json();
    assert_eq!(body["created"], true);
    let run = &body["run"];
    let id = id_of(run);
    assert_eq!(id.len(), 36, "UUID string");
    assert_eq!(id, id.to_lowercase());
    assert_eq!(&id[14..15], "7", "UUIDv7");
    assert_eq!(run["workflow"], "send-report");
    assert_eq!(run["queue"], "default");
    assert_eq!(run["status"], "pending");
    assert_eq!(run["attempt"], 0);
    assert_eq!(run["input"], json!({"to": "a@b.c", "n": [1, 2.5, null]}));
    assert_eq!(run["metadata"], json!({"team": "ops"}));
    assert_eq!(run["output"], Value::Null);
    assert_eq!(run["error"], Value::Null);
    assert_eq!(run["idempotency_key"], Value::Null);
    assert_eq!(run["parent_run_id"], Value::Null);
    assert_eq!(run["parent_step_key"], Value::Null);
    assert_eq!(run["schedule_id"], Value::Null);
    assert_eq!(run["timeout_ms"], Value::Null);
    assert_eq!(run["deadline_at"], Value::Null);
    assert_eq!(run["worker_id"], Value::Null);
    assert_eq!(run["lease_expires_at"], Value::Null);
    assert_eq!(run["started_at"], Value::Null);
    assert_eq!(run["completed_at"], Value::Null);
    assert_between(ms(&run["wake_at"]), before, after);
    assert_between(ms(&run["created_at"]), before, after);
    assert_between(ms(&run["updated_at"]), before, after);

    // Every documented field is present.
    for field in [
        "id",
        "workflow",
        "queue",
        "status",
        "attempt",
        "idempotency_key",
        "parent_run_id",
        "parent_step_key",
        "schedule_id",
        "metadata",
        "error",
        "wake_at",
        "timeout_ms",
        "deadline_at",
        "worker_id",
        "lease_expires_at",
        "lease_expiries",
        "created_at",
        "updated_at",
        "started_at",
        "completed_at",
        "input",
        "output",
    ] {
        assert!(run.get(field).is_some(), "missing field {field}");
    }

    // GET returns the same run.
    let got = app.run(&id).await;
    assert_eq!(&got, run);

    // History.
    let events = app.events(&id).await;
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e["type"], "run.created");
    assert_eq!(e["run_id"], id.as_str());
    assert_eq!(e["step_key"], Value::Null);
    assert_eq!(e["data"]["workflow"], "send-report");
    assert_eq!(e["data"]["queue"], "default");
    assert!(!e["data"]["wake_at"].is_null());
    assert!(e["id"].as_i64().is_some());
    assert_between(ms(&e["at"]), before, after);
    assert_eq!(app.metrics.runs_created.get(), 1);
}

#[tokio::test]
async fn start_run_payloads_are_passed_through_verbatim() {
    let app = TestApp::new().await;
    for input in [
        json!(null),
        json!("text with \"quotes\" and unicode \u{3042}"),
        json!(12345678901234567_i64),
        json!(-0.5),
        json!(true),
        json!([]),
        json!({"nested": {"deep": [1, {"x": "y"}]}}),
    ] {
        let run = app
            .start(json!({ "workflow": "w", "input": input.clone() }))
            .await;
        assert_eq!(run["input"], input);
        assert_eq!(app.run(&id_of(&run)).await["input"], input);
    }
    // Omitted input is null.
    let run = app.start(json!({ "workflow": "w" })).await;
    assert_eq!(run["input"], Value::Null);
}

#[tokio::test]
async fn start_run_idempotency_key_returns_the_existing_run() {
    let app = TestApp::new().await;
    let first = app
        .post(
            "/v1/runs",
            json!({ "workflow": "w", "idempotency_key": "order-42", "input": 1 }),
        )
        .await;
    first.assert_status(StatusCode::CREATED);
    let first = first.json();
    assert_eq!(first["created"], true);
    assert_eq!(first["run"]["idempotency_key"], "order-42");

    // Same key, different payload: the original run is returned untouched.
    let second = app
        .post(
            "/v1/runs",
            json!({ "workflow": "w", "idempotency_key": "order-42", "input": 2 }),
        )
        .await;
    second.assert_status(StatusCode::OK);
    let second = second.json();
    assert_eq!(second["created"], false);
    assert_eq!(second["run"], first["run"]);
    assert_eq!(
        app.event_types(&id_of(&first["run"])).await,
        ["run.created"]
    );
    // Same key, another workflow: rejected rather than answered with a run
    // of a different workflow.
    let conflict = app
        .post(
            "/v1/runs",
            json!({ "workflow": "other", "idempotency_key": "order-42" }),
        )
        .await;
    conflict.assert_problem(StatusCode::CONFLICT, "idempotency_conflict");
    assert_eq!(conflict.json()["run_id"], first["run"]["id"]);
    assert_eq!(app.metrics.runs_created.get(), 1);

    // The key is still honoured once the run is terminal.
    app.post(
        &format!("/v1/runs/{}/cancel", id_of(&first["run"])),
        json!({}),
    )
    .await
    .assert_status(StatusCode::OK);
    let third = app
        .post(
            "/v1/runs",
            json!({ "workflow": "w", "idempotency_key": "order-42" }),
        )
        .await;
    third.assert_status(StatusCode::OK);
    assert_eq!(third.json()["run"]["status"], "cancelled");

    // A different key creates a new run.
    app.post(
        "/v1/runs",
        json!({ "workflow": "w", "idempotency_key": "order-43" }),
    )
    .await
    .assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn start_run_concurrent_idempotent_starts_create_exactly_one_run() {
    let app = std::sync::Arc::new(TestApp::new().await);
    let mut handles = Vec::new();
    for i in 0..64 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            let r = app
                .post(
                    "/v1/runs",
                    json!({ "workflow": "w", "idempotency_key": "same", "input": i }),
                )
                .await;
            (r.status, r.json())
        }));
    }
    let mut created = 0;
    let mut ids = std::collections::HashSet::new();
    for h in handles {
        let (status, body) = h.await.expect("task");
        match status {
            StatusCode::CREATED => {
                created += 1;
                assert_eq!(body["created"], true);
            }
            StatusCode::OK => assert_eq!(body["created"], false),
            other => panic!("unexpected status {other}: {body}"),
        }
        ids.insert(id_of(&body["run"]));
    }
    assert_eq!(created, 1);
    assert_eq!(ids.len(), 1);
    let list = app.get("/v1/runs").await.json();
    assert_eq!(list["items"].as_array().expect("items").len(), 1);
}

#[tokio::test]
async fn start_run_delay_start_at_and_timeout() {
    let app = TestApp::new().await;

    // delay_ms: wake_at = now + delay; deadline = wake_at + timeout.
    let before = now_ms();
    let run = app
        .start(json!({ "workflow": "w", "delay_ms": 60_000, "timeout_ms": 5_000, "queue": "q1" }))
        .await;
    let after = now_ms();
    assert_eq!(run["queue"], "q1");
    let wake = ms(&run["wake_at"]);
    assert_between(wake, before + 60_000, after + 60_000);
    assert_eq!(run["timeout_ms"], 5_000);
    assert_eq!(ms(&run["deadline_at"]), wake + 5_000);

    // start_at in the future is used as is.
    let at = chrono::Utc::now() + chrono::Duration::hours(2);
    let at_ms = at.timestamp_millis();
    let run = app
        .start(json!({ "workflow": "w", "start_at": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }))
        .await;
    assert_eq!(ms(&run["wake_at"]), at_ms);
    assert_eq!(run["deadline_at"], Value::Null);

    // start_at in the past means now.
    let before = now_ms();
    let run = app
        .start(json!({ "workflow": "w", "start_at": "2001-01-01T00:00:00Z", "timeout_ms": 1000 }))
        .await;
    let after = now_ms();
    let wake = ms(&run["wake_at"]);
    assert_between(wake, before, after);
    assert_eq!(ms(&run["deadline_at"]), wake + 1000);

    // Non-UTC offsets are accepted and normalised to UTC.
    let run = app
        .start(json!({ "workflow": "w", "start_at": "2999-01-01T09:00:00+09:00" }))
        .await;
    assert_eq!(run["wake_at"], "2999-01-01T00:00:00.000Z");

    // delay_ms 0 is allowed.
    app.start(json!({ "workflow": "w", "delay_ms": 0 })).await;
}

#[tokio::test]
async fn start_run_validation() {
    let app = TestApp::new().await;
    let long = |n: usize| "x".repeat(n);
    let cases: Vec<(&str, Value)> = vec![
        ("empty workflow", json!({ "workflow": "" })),
        ("long workflow", json!({ "workflow": long(257) })),
        ("control char workflow", json!({ "workflow": "a\nb" })),
        ("tab in workflow", json!({ "workflow": "a\tb" })),
        ("DEL in workflow", json!({ "workflow": "a\u{7f}b" })),
        ("empty queue", json!({ "workflow": "w", "queue": "" })),
        ("long queue", json!({ "workflow": "w", "queue": long(257) })),
        (
            "control queue",
            json!({ "workflow": "w", "queue": "q\u{0}" }),
        ),
        (
            "empty idempotency key",
            json!({ "workflow": "w", "idempotency_key": "" }),
        ),
        (
            "long idempotency key",
            json!({ "workflow": "w", "idempotency_key": long(513) }),
        ),
        ("negative delay", json!({ "workflow": "w", "delay_ms": -1 })),
        ("zero timeout", json!({ "workflow": "w", "timeout_ms": 0 })),
        (
            "negative timeout",
            json!({ "workflow": "w", "timeout_ms": -5 }),
        ),
        (
            "start_at and delay_ms",
            json!({ "workflow": "w", "delay_ms": 10, "start_at": "2030-01-01T00:00:00Z" }),
        ),
        ("unknown field", json!({ "workflow": "w", "priority": 1 })),
        ("missing workflow", json!({ "input": 1 })),
        ("wrong type", json!({ "workflow": 5 })),
        (
            "bad timestamp",
            json!({ "workflow": "w", "start_at": "tomorrow" }),
        ),
        (
            "fractional delay",
            json!({ "workflow": "w", "delay_ms": 1.5 }),
        ),
        ("not an object", json!([1, 2])),
    ];
    for (what, body) in cases {
        let r = app.post("/v1/runs", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: {}", r.text());
        r.assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }

    // Boundaries that are valid.
    app.start(json!({ "workflow": long(256), "queue": long(256), "idempotency_key": long(512) }))
        .await;
    app.start(json!({ "workflow": "unicode \u{3042}\u{1F600}" }))
        .await;

    // Malformed JSON and a missing content type are problems too.
    let req = axum::http::Request::post("/v1/runs")
        .header("content-type", "application/json")
        .body(axum::body::Body::from("{\"workflow\": "))
        .expect("request");
    app.send(req)
        .await
        .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    let req = axum::http::Request::post("/v1/runs")
        .body(axum::body::Body::from("{\"workflow\": \"w\"}"))
        .expect("request");
    let r = app.send(req).await;
    assert!(r.status.is_client_error());
    assert_eq!(r.content_type(), "application/problem+json");

    // Nothing was created by the invalid requests (only the 2 valid ones).
    let list = app.get("/v1/runs").await.json();
    assert_eq!(list["items"].as_array().expect("items").len(), 2);
}

// ----- get / list ------------------------------------------------------------------

#[tokio::test]
async fn get_run_not_found_is_a_problem() {
    let app = TestApp::new().await;
    for uri in [
        "/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
        "/v1/runs/not-a-uuid",
        "/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/steps",
        "/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/events",
        "/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/wait?timeout_ms=0",
    ] {
        app.get(uri)
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
    }
    for uri in ["cancel", "retry"] {
        app.post_empty(&format!("/v1/runs/nope/{uri}"))
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
    }
    app.delete("/v1/runs/nope")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    app.post("/v1/runs/nope/signals", json!({ "name": "s" }))
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn list_runs_orders_newest_first_and_paginates() {
    let app = TestApp::new().await;
    let mut ids = Vec::new();
    for i in 0..7 {
        ids.push(
            app.start_simple(if i % 2 == 0 { "even" } else { "odd" })
                .await,
        );
    }
    ids.reverse(); // newest first

    let all = app.get("/v1/runs").await.json();
    let got: Vec<String> = all["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(got, ids);
    assert_eq!(all["next_cursor"], Value::Null);
    // Summaries do not carry payloads.
    assert!(all["items"][0].get("input").is_none());
    assert!(all["items"][0].get("output").is_none());
    assert!(all["items"][0].get("metadata").is_some());

    // Page through with limit 3: 3 + 3 + 1.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let uri = match &cursor {
            Some(c) => format!("/v1/runs?limit=3&cursor={c}"),
            None => "/v1/runs?limit=3".to_owned(),
        };
        let page = app.get(&uri).await;
        page.assert_status(StatusCode::OK);
        let page = page.json();
        pages += 1;
        let items = page["items"].as_array().expect("items");
        assert!(items.len() <= 3);
        seen.extend(items.iter().map(id_of));
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_owned()),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, ids);

    // Exactly `limit` rows left: no next_cursor.
    let page = app.get("/v1/runs?limit=7").await.json();
    assert_eq!(page["items"].as_array().expect("items").len(), 7);
    assert_eq!(page["next_cursor"], Value::Null);

    // Filter by workflow, paginated.
    let even: Vec<String> = ids
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 2 == 0)
        .map(|(_, id)| id.clone())
        .collect();
    let page = app.get("/v1/runs?workflow=even&limit=2").await.json();
    let first: Vec<String> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(first, even[..2]);
    let c = page["next_cursor"].as_str().expect("cursor");
    let page = app
        .get(&format!("/v1/runs?workflow=even&limit=2&cursor={c}"))
        .await
        .json();
    let second: Vec<String> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(second, even[2..]);
    assert_eq!(page["next_cursor"], Value::Null);
}

#[tokio::test]
async fn list_runs_filters() {
    let app = TestApp::new().await;
    let a = app.start(json!({ "workflow": "a", "queue": "q1" })).await;
    let b = app.start(json!({ "workflow": "b", "queue": "q2" })).await;
    let c = app.start(json!({ "workflow": "a", "queue": "q2" })).await;
    app.post(&format!("/v1/runs/{}/cancel", id_of(&b)), json!({}))
        .await
        .assert_status(StatusCode::OK);

    let ids = |v: Value| -> Vec<String> {
        v["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(id_of)
            .collect()
    };
    assert_eq!(
        ids(app.get("/v1/runs?workflow=a").await.json()),
        [id_of(&c), id_of(&a)]
    );
    assert_eq!(
        ids(app.get("/v1/runs?queue=q2").await.json()),
        [id_of(&c), id_of(&b)]
    );
    assert_eq!(
        ids(app.get("/v1/runs?status=cancelled").await.json()),
        [id_of(&b)]
    );
    assert_eq!(
        ids(app.get("/v1/runs?status=pending").await.json()),
        [id_of(&c), id_of(&a)]
    );
    assert_eq!(
        ids(app.get("/v1/runs?status=pending&queue=q1").await.json()),
        [id_of(&a)]
    );
    assert_eq!(
        ids(app
            .get("/v1/runs?workflow=a&queue=q2&status=pending")
            .await
            .json()),
        [id_of(&c)]
    );
    // Several statuses, comma-separated (also percent-encoded); duplicates
    // are harmless.
    for uri in [
        "/v1/runs?status=pending,cancelled",
        "/v1/runs?status=cancelled%2Cpending",
        "/v1/runs?status=pending,running,cancelled,pending",
    ] {
        assert_eq!(
            ids(app.get(uri).await.json()),
            [id_of(&c), id_of(&b), id_of(&a)],
            "{uri}"
        );
    }
    assert_eq!(
        ids(app
            .get("/v1/runs?status=pending,running,suspended&queue=q2")
            .await
            .json()),
        [id_of(&c)]
    );
    assert!(ids(app.get("/v1/runs?workflow=zzz").await.json()).is_empty());
    assert!(ids(app.get("/v1/runs?status=running").await.json()).is_empty());
    assert!(ids(app.get("/v1/runs?schedule_id=nope").await.json()).is_empty());
    assert!(
        ids(app
            .get(&format!("/v1/runs?parent_run_id={}", id_of(&a)))
            .await
            .json())
        .is_empty()
    );
    // Percent-encoded filter values.
    let sp = app.start(json!({ "workflow": "with space/slash" })).await;
    assert_eq!(
        ids(app
            .get("/v1/runs?workflow=with%20space%2Fslash")
            .await
            .json()),
        [id_of(&sp)]
    );
}

#[tokio::test]
async fn list_runs_validation() {
    let app = TestApp::new().await;
    app.start_simple("w").await;
    for uri in [
        "/v1/runs?limit=0",
        "/v1/runs?limit=501",
        "/v1/runs?limit=-1",
        "/v1/runs?limit=abc",
        "/v1/runs?status=bogus",
        "/v1/runs?status=pending,bogus",
        "/v1/runs?status=",
        "/v1/runs?status=pending,",
        "/v1/runs?status=pending&status=running",
        "/v1/runs?cursor=garbage",
        "/v1/runs?cursor=",
        "/v1/runs?cursor=%00%01",
    ] {
        let r = app.get(uri).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri}: {}", r.text());
        r.assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    app.get("/v1/runs?limit=1")
        .await
        .assert_status(StatusCode::OK);
    app.get("/v1/runs?limit=500")
        .await
        .assert_status(StatusCode::OK);

    // A cursor returned by the server stays usable after that run is deleted.
    let older = app.start_simple("w").await;
    let newest = app.start_simple("w").await;
    let page = app.get("/v1/runs?limit=1").await.json();
    assert_eq!(id_of(&page["items"][0]), newest);
    let cursor = page["next_cursor"].as_str().expect("cursor").to_owned();
    app.post_empty(&format!("/v1/runs/{newest}/cancel"))
        .await
        .assert_status(StatusCode::OK);
    app.delete(&format!("/v1/runs/{newest}"))
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let page = app.get(&format!("/v1/runs?limit=1&cursor={cursor}")).await;
    page.assert_status(StatusCode::OK);
    assert_eq!(id_of(&page.json()["items"][0]), older);
}

#[tokio::test]
async fn run_summary_leaves_out_the_payloads() {
    let app = TestApp::new().await;
    let run = app
        .start(json!({ "workflow": "w", "input": { "big": "x" }, "metadata": { "m": 1 } }))
        .await;
    let id = id_of(&run);
    let r = app.get(&format!("/v1/runs/{id}/summary")).await;
    r.assert_status(StatusCode::OK);
    let summary = r.json();
    assert_eq!(summary["status"], "pending");
    assert_eq!(summary["metadata"], json!({ "m": 1 }));
    assert!(summary.get("input").is_none() && summary.get("output").is_none());
    // Everything else is what the full run says.
    let mut full = app.run(&id).await;
    let fields = full.as_object_mut().expect("object");
    assert_eq!(fields.remove("input"), Some(json!({ "big": "x" })));
    assert_eq!(fields.remove("output"), Some(Value::Null));
    assert_eq!(full, summary);
    app.get("/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/summary")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn list_steps_after_seq_returns_later_resolutions_in_seq_order() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let task = app.poll_one("w").await.expect("task");
    let lease = lease_of(&task);
    // Created first, resolved last.
    app.post(
        &format!("/v1/runs/{id}/steps/wait-signal"),
        json!({ "lease_id": lease, "key": "sig", "signal": "go" }),
    )
    .await
    .assert_status(StatusCode::OK);
    for key in ["a", "b"] {
        app.complete_step(&id, &lease, key, json!(key))
            .await
            .assert_status(StatusCode::OK);
    }
    let after = |seq: i64| {
        let (app, id) = (&app, &id);
        async move {
            let r = app
                .get(&format!("/v1/runs/{id}/steps?after_seq={seq}"))
                .await;
            r.assert_status(StatusCode::OK);
            r.json()["items"]
                .as_array()
                .expect("items")
                .iter()
                .map(|s| {
                    (
                        s["key"].as_str().expect("key").to_owned(),
                        s["seq"].as_i64(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    // Open steps have no seq and are left out.
    assert_eq!(
        after(0).await,
        [("a".to_owned(), Some(1)), ("b".to_owned(), Some(2))]
    );
    app.post(&format!("/v1/runs/{id}/signals"), json!({ "name": "go" }))
        .await
        .assert_status(StatusCode::ACCEPTED);
    assert_eq!(
        after(1).await,
        [("b".to_owned(), Some(2)), ("sig".to_owned(), Some(3))]
    );
    assert_eq!(after(3).await, []);
    // Without the parameter: every step in creation order.
    let keys: Vec<Value> = app
        .steps(&id)
        .await
        .iter()
        .map(|s| s["key"].clone())
        .collect();
    assert_eq!(keys, [json!("sig"), json!("a"), json!("b")]);
    for bad in ["-1", "x", "1.5"] {
        app.get(&format!("/v1/runs/{id}/steps?after_seq={bad}"))
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    app.get("/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/steps?after_seq=0")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
}

/// `status` lists only the steps in those statuses (the open ones:
/// `waiting,retrying`), and combines with `after_seq`.
#[tokio::test]
async fn list_steps_by_status() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let task = app.poll_one("w").await.expect("task");
    let lease = lease_of(&task);
    app.complete_step(&id, &lease, "a", json!("big output"))
        .await
        .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{id}/steps/wait-signal"),
        json!({ "lease_id": lease, "key": "sig", "signal": "go" }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{id}/steps/fail"),
        json!({ "lease_id": lease, "key": "call", "attempt": 1, "retry_delay_ms": 60000,
                "error": { "name": "Error", "message": "boom" } }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.complete_step(&id, &lease, "b", json!(2))
        .await
        .assert_status(StatusCode::OK);
    let keys = |query: &'static str| {
        let (app, id) = (&app, &id);
        async move {
            let r = app.get(&format!("/v1/runs/{id}/steps?{query}")).await;
            r.assert_status(StatusCode::OK);
            r.json()["items"]
                .as_array()
                .expect("items")
                .iter()
                .map(|s| s["key"].as_str().expect("key").to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(keys("status=waiting,retrying").await, ["sig", "call"]);
    assert_eq!(keys("status=retrying%2Cwaiting").await, ["sig", "call"]);
    assert_eq!(keys("status=waiting").await, ["sig"]);
    assert_eq!(keys("status=completed").await, ["a", "b"]);
    assert_eq!(
        keys("status=completed,failed,retrying,waiting,timed_out").await,
        ["a", "sig", "call", "b"]
    );
    // With after_seq: resolved after seq 1, in seq order; open steps never.
    assert_eq!(keys("status=completed&after_seq=1").await, ["b"]);
    assert!(keys("status=waiting,retrying&after_seq=0").await.is_empty());
    for bad in [
        "status=bogus",
        "status=waiting,bogus",
        "status=",
        "status=waiting,",
        "status=pending",
        "status=waiting&status=retrying",
    ] {
        app.get(&format!("/v1/runs/{id}/steps?{bad}"))
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    app.get("/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/steps?status=waiting")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn list_steps_is_empty_for_a_new_run() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let r = app.get(&format!("/v1/runs/{id}/steps")).await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json(), json!({ "items": [] }));
}

#[tokio::test]
async fn list_events_paginates_in_ascending_order() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let task = app.poll_one("w").await.expect("task");
    let lease = lease_of(&task);
    for i in 0..10 {
        app.complete_step(&id, &lease, &format!("s{i}"), json!(i))
            .await
            .assert_status(StatusCode::OK);
    }
    app.complete_run(&id, &lease, json!("done"))
        .await
        .assert_status(StatusCode::OK);
    // run.created, run.started, 10 x step.completed, run.completed
    let all = app.events(&id).await;
    assert_eq!(all.len(), 13);
    let ids: Vec<i64> = all.iter().map(|e| e["id"].as_i64().expect("id")).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "ascending ids");
    for (i, e) in all[2..12].iter().enumerate() {
        assert_eq!(e["type"], "step.completed");
        assert_eq!(e["step_key"], format!("s{i}"));
    }

    let page = app
        .get(&format!("/v1/runs/{id}/events?limit=5"))
        .await
        .json();
    let items = page["items"].as_array().expect("items");
    assert_eq!(items.len(), 5);
    assert_eq!(page["next_after"], ids[4]);
    let page = app
        .get(&format!("/v1/runs/{id}/events?limit=5&after={}", ids[4]))
        .await
        .json();
    assert_eq!(page["items"][0]["id"], ids[5]);
    assert_eq!(page["next_after"], ids[9]);
    let page = app
        .get(&format!("/v1/runs/{id}/events?limit=5&after={}", ids[9]))
        .await
        .json();
    assert_eq!(page["items"].as_array().expect("items").len(), 3);
    assert_eq!(page["next_after"], Value::Null);
    // Exactly `limit` remaining.
    let page = app
        .get(&format!("/v1/runs/{id}/events?limit=3&after={}", ids[9]))
        .await
        .json();
    assert_eq!(page["items"].as_array().expect("items").len(), 3);
    assert_eq!(page["next_after"], Value::Null);
    // `after` beyond the end.
    let page = app
        .get(&format!("/v1/runs/{id}/events?after={}", ids[12]))
        .await
        .json();
    assert_eq!(page, json!({ "items": [], "next_after": null }));
    // Events of another run are not included.
    let other = app.start_simple("w").await;
    assert_eq!(app.events(&other).await.len(), 1);

    for bad in ["limit=0", "limit=1001", "after=x", "limit=-3"] {
        app.get(&format!("/v1/runs/{id}/events?{bad}"))
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    app.get(&format!("/v1/runs/{id}/events?limit=1000"))
        .await
        .assert_status(StatusCode::OK);
    assert_invariants(&app.db_path);
}

// ----- cancel ---------------------------------------------------------------------

#[tokio::test]
async fn cancel_pending_run() {
    let app = TestApp::new().await;
    let id = app
        .start(json!({ "workflow": "w", "timeout_ms": 60_000 }))
        .await["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let before = now_ms();
    let r = app
        .post(
            &format!("/v1/runs/{id}/cancel"),
            json!({ "reason": "user request" }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    let run = r.json();
    assert_eq!(run["status"], "cancelled");
    assert_eq!(
        run["error"],
        json!({ "name": "RunCancelled", "message": "user request" })
    );
    assert!(ms(&run["completed_at"]) >= before);
    assert_eq!(run["wake_at"], Value::Null);
    assert_eq!(run["deadline_at"], Value::Null);
    assert_eq!(run["lease_expires_at"], Value::Null);
    assert_eq!(run["timeout_ms"], 60_000, "configuration is kept");
    assert!(run.get("input").is_some(), "full run is returned");

    // Idempotent: the same run comes back unchanged.
    let again = app
        .post(
            &format!("/v1/runs/{id}/cancel"),
            json!({ "reason": "other" }),
        )
        .await;
    again.assert_status(StatusCode::OK);
    assert_eq!(again.json(), run);

    let events = app.events(&id).await;
    assert_eq!(count_events(&events, "run.cancelled"), 1);
    assert_eq!(
        event(&events, "run.cancelled")["data"]["reason"],
        "user request"
    );
    assert_eq!(app.metrics.runs_cancelled.get(), 1);

    // It is no longer claimable.
    assert!(app.poll_one("w").await.is_none());
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn cancel_without_reason_and_body_forms() {
    let app = TestApp::new().await;
    // No body at all.
    let id = app.start_simple("w").await;
    let r = app.post_empty(&format!("/v1/runs/{id}/cancel")).await;
    r.assert_status(StatusCode::OK);
    assert_eq!(
        r.json()["error"],
        json!({ "name": "RunCancelled", "message": "cancelled" })
    );
    // Empty object / explicit null reason.
    let id = app.start_simple("w").await;
    let r = app.post(&format!("/v1/runs/{id}/cancel"), json!({})).await;
    assert_eq!(r.json()["error"]["message"], "cancelled");
    let id = app.start_simple("w").await;
    let r = app
        .post(&format!("/v1/runs/{id}/cancel"), json!({ "reason": null }))
        .await;
    assert_eq!(r.json()["error"]["message"], "cancelled");
    // A `null` body: the schema allows it and generated clients send it for
    // `body: null`.
    let id = app.start_simple("w").await;
    let r = app
        .post(&format!("/v1/runs/{id}/cancel"), Value::Null)
        .await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json()["error"]["message"], "cancelled");
    // Unknown fields and garbage are rejected.
    let id = app.start_simple("w").await;
    app.post(&format!("/v1/runs/{id}/cancel"), json!({ "why": "x" }))
        .await
        .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    let req = axum::http::Request::post(format!("/v1/runs/{id}/cancel"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from("not json"))
        .expect("request");
    app.send(req)
        .await
        .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    assert_eq!(app.run(&id).await["status"], "pending");
}

#[tokio::test]
async fn cancel_finished_runs_is_invalid_state() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    app.complete_run(&id, &lease_of(&t), json!(1))
        .await
        .assert_status(StatusCode::OK);
    app.post(&format!("/v1/runs/{id}/cancel"), json!({}))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");

    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    app.post(
        &format!("/v1/runs/{id}/fail"),
        json!({ "lease_id": lease_of(&t), "error": { "name": "E", "message": "m" } }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(&format!("/v1/runs/{id}/cancel"), json!({}))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
}

#[tokio::test]
async fn cancel_running_run_revokes_the_lease() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    let lease = lease_of(&t);
    let run = app
        .post(&format!("/v1/runs/{id}/cancel"), json!({}))
        .await
        .json();
    assert_eq!(run["status"], "cancelled");
    assert_eq!(run["lease_expires_at"], Value::Null);
    assert_eq!(run["worker_id"], "w1", "last worker is kept");

    // Heartbeat reports the loss with the current status.
    let hb = app
        .post(
            "/v1/worker/heartbeat",
            json!({ "worker_id": "w1", "leases": [{ "run_id": id, "lease_id": lease }] }),
        )
        .await
        .json();
    assert_eq!(hb["leases"][0]["ok"], false);
    assert_eq!(hb["leases"][0]["run_status"], "cancelled");
    assert_eq!(hb["leases"][0]["lease_expires_at"], Value::Null);
    // Any lease-authenticated call fails with lease_lost.
    app.complete_step(&id, &lease, "s", json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");
    app.complete_run(&id, &lease, json!(1))
        .await
        .assert_problem(StatusCode::CONFLICT, "lease_lost");
    assert_invariants(&app.db_path);
}

// ----- retry ---------------------------------------------------------------------

#[tokio::test]
async fn retry_run_requeues_failed_runs_and_clears_failed_steps() {
    let app = TestApp::new().await;
    let run = app
        .start(json!({ "workflow": "w", "timeout_ms": 600_000 }))
        .await;
    let id = id_of(&run);
    let t = app.poll_one("w").await.expect("task");
    let lease = lease_of(&t);
    app.complete_step(&id, &lease, "ok", json!("kept"))
        .await
        .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{id}/steps/fail"),
        json!({ "lease_id": lease, "key": "bad", "attempt": 1, "error": { "name": "E", "message": "boom" } }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{id}/fail"),
        json!({ "lease_id": lease, "error": { "name": "StepFailedError", "message": "boom" } }),
    )
    .await
    .assert_status(StatusCode::OK);

    // Only failed/cancelled runs can be retried.
    let pending = app.start_simple("w2").await;
    app.post_empty(&format!("/v1/runs/{pending}/retry"))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");

    let before = now_ms();
    let r = app.post_empty(&format!("/v1/runs/{id}/retry")).await;
    let after = now_ms();
    r.assert_status(StatusCode::OK);
    let run = r.json();
    assert_eq!(run["status"], "pending");
    assert_eq!(run["output"], Value::Null);
    assert_eq!(run["error"], Value::Null);
    assert_eq!(run["completed_at"], Value::Null);
    assert_eq!(run["lease_expires_at"], Value::Null);
    let wake = ms(&run["wake_at"]);
    assert_between(wake, before, after);
    assert_between(ms(&run["deadline_at"]), before + 600_000, after + 600_000);
    assert_eq!(run["attempt"], 1, "attempt counter is kept");

    let steps = app.steps(&id).await;
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["key"], "ok");
    assert_eq!(
        event(&app.events(&id).await, "run.retried")["run_id"],
        id.as_str()
    );

    // Retrying a pending run again is invalid.
    app.post_empty(&format!("/v1/runs/{id}/retry"))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");

    // It is claimable again with the completed step memoized.
    let t = app.poll_one("w").await.expect("task");
    assert_eq!(task_run_id(&t), id);
    assert_eq!(t["run"]["attempt"], 2);
    assert_eq!(t["steps"].as_array().expect("steps").len(), 1);
    assert_eq!(t["steps"][0]["output"], "kept");
    app.complete_run(&id, &lease_of(&t), json!("second time"))
        .await
        .assert_status(StatusCode::OK);
    // Completed runs cannot be retried.
    app.post_empty(&format!("/v1/runs/{id}/retry"))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn retry_cancelled_run() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    app.post_empty(&format!("/v1/runs/{id}/cancel"))
        .await
        .assert_status(StatusCode::OK);
    let run = app.post_empty(&format!("/v1/runs/{id}/retry")).await.json();
    assert_eq!(run["status"], "pending");
    assert_eq!(run["deadline_at"], Value::Null, "no timeout configured");
    assert!(app.poll_one("w").await.is_some());
    assert_invariants(&app.db_path);
}

// ----- delete ---------------------------------------------------------------------

#[tokio::test]
async fn delete_run_only_when_terminal() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    app.delete(&format!("/v1/runs/{id}"))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
    let t = app.poll_one("w").await.expect("task");
    app.delete(&format!("/v1/runs/{id}"))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
    let lease = lease_of(&t);
    app.complete_step(&id, &lease, "a", json!(1))
        .await
        .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{id}/steps/wait-signal"),
        json!({ "lease_id": lease, "key": "sig", "signal": "go" }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        &format!("/v1/runs/{id}/signals"),
        json!({ "name": "buffered" }),
    )
    .await
    .assert_status(StatusCode::ACCEPTED);
    app.complete_run(&id, &lease, json!(null))
        .await
        .assert_status(StatusCode::OK);

    let r = app.delete(&format!("/v1/runs/{id}")).await;
    r.assert_status(StatusCode::NO_CONTENT);
    assert!(r.body.is_empty());
    app.get(&format!("/v1/runs/{id}"))
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    app.get(&format!("/v1/runs/{id}/steps"))
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    app.get(&format!("/v1/runs/{id}/events"))
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    app.delete(&format!("/v1/runs/{id}"))
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    // The heartbeat of a deleted run reports `run_status: null`.
    let hb = app
        .post(
            "/v1/worker/heartbeat",
            json!({ "worker_id": "w1", "leases": [{ "run_id": id, "lease_id": lease }] }),
        )
        .await
        .json();
    assert_eq!(
        hb["leases"][0],
        json!({ "run_id": id, "ok": false, "lease_expires_at": null, "run_status": null })
    );
    assert_invariants(&app.db_path);
}

// ----- signals ---------------------------------------------------------------------

#[tokio::test]
async fn send_signal_buffers_and_deduplicates() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let r = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "approve", "payload": {"by": "me"}, "idempotency_key": "k1" }),
        )
        .await;
    r.assert_status(StatusCode::ACCEPTED);
    let first = r.json();
    assert!(first["signal_id"].as_i64().is_some());
    assert_eq!(first["delivered_to_step"], Value::Null);
    assert_eq!(first["duplicate"], false);

    let dup = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "approve", "payload": "different", "idempotency_key": "k1" }),
        )
        .await;
    dup.assert_status(StatusCode::OK);
    let dup = dup.json();
    assert_eq!(dup["signal_id"], first["signal_id"]);
    assert_eq!(dup["duplicate"], true);
    assert_eq!(dup["delivered_to_step"], Value::Null);

    // The key identifies the signal: another name under it is a conflict
    // that names the key, and nothing is stored.
    let conflict = app
        .post(
            &format!("/v1/runs/{id}/signals"),
            json!({ "name": "reject", "idempotency_key": "k1" }),
        )
        .await;
    conflict.assert_problem(StatusCode::CONFLICT, "idempotency_conflict");
    let detail = conflict.json()["detail"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        detail.contains("\"k1\"")
            && detail.contains("\"approve\"")
            && detail.contains("\"reject\""),
        "{detail}"
    );

    // The same idempotency key on another run is independent.
    let other = app.start_simple("w").await;
    let r = app
        .post(
            &format!("/v1/runs/{other}/signals"),
            json!({ "name": "approve", "idempotency_key": "k1" }),
        )
        .await
        .json();
    assert_eq!(r["duplicate"], false);

    let events = app.events(&id).await;
    assert_eq!(count_events(&events, "signal.received"), 1);
    let e = event(&events, "signal.received");
    assert_eq!(e["data"]["name"], "approve");
    assert_eq!(app.metrics.signals_received.get(), 2);

    // The buffered signal (first payload) is consumed by a later wait.
    let t = app.poll_one("w").await.expect("task");
    let step = app
        .post(
            &format!("/v1/runs/{id}/steps/wait-signal"),
            json!({ "lease_id": lease_of(&t), "key": "wait", "signal": "approve" }),
        )
        .await
        .json();
    assert_eq!(step["status"], "completed");
    assert_eq!(step["output"], json!({"by": "me"}));
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn send_signal_validation_and_terminal_runs() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    for body in [
        json!({ "name": "" }),
        json!({ "name": "x".repeat(257) }),
        json!({ "name": "a\u{1}" }),
        json!({ "name": "s", "idempotency_key": "" }),
        json!({ "name": "s", "idempotency_key": "k".repeat(513) }),
        json!({ "name": "s", "extra": 1 }),
        json!({ "payload": 1 }),
    ] {
        app.post(&format!("/v1/runs/{id}/signals"), body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    app.post_empty(&format!("/v1/runs/{id}/cancel"))
        .await
        .assert_status(StatusCode::OK);
    app.post(&format!("/v1/runs/{id}/signals"), json!({ "name": "s" }))
        .await
        .assert_problem(StatusCode::CONFLICT, "invalid_state");
}

#[tokio::test]
async fn send_signal_retry_after_the_run_finished_returns_the_delivery() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    let lease = lease_of(&t);
    app.post(
        &format!("/v1/runs/{id}/steps/wait-signal"),
        json!({ "lease_id": lease, "key": "approval", "signal": "decision" }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.suspend(&id, &lease).await.assert_status(StatusCode::OK);
    let body = json!({ "name": "decision", "payload": {"approved": true}, "idempotency_key": "decision:1" });
    let r = app
        .post(&format!("/v1/runs/{id}/signals"), body.clone())
        .await;
    r.assert_status(StatusCode::ACCEPTED);
    let first = r.json();
    assert_eq!(first["delivered_to_step"], "approval");
    assert_eq!(first["duplicate"], false);

    // The signal lets the run finish before the client retries.
    let t = app.poll_run("w", &id, Duration::from_secs(5)).await;
    app.complete_run(&id, &lease_of(&t), json!("done"))
        .await
        .assert_status(StatusCode::OK);
    let r = app.post(&format!("/v1/runs/{id}/signals"), body).await;
    r.assert_status(StatusCode::OK);
    assert_eq!(
        r.json(),
        json!({
            "signal_id": first["signal_id"],
            "delivered_to_step": "approval",
            "duplicate": true,
        })
    );
    assert_eq!(app.metrics.signals_received.get(), 1);
    // Anything but the delivered key is refused by the finished run.
    for body in [
        json!({ "name": "decision" }),
        json!({ "name": "decision", "idempotency_key": "decision:2" }),
    ] {
        app.post(&format!("/v1/runs/{id}/signals"), body)
            .await
            .assert_problem(StatusCode::CONFLICT, "invalid_state");
    }
    assert_invariants(&app.db_path);
}

// ----- wait ------------------------------------------------------------------------

#[tokio::test]
async fn wait_run_returns_when_the_run_finishes() {
    let app = std::sync::Arc::new(TestApp::new().await);
    let id = app.start_simple("w").await;

    // timeout 0 returns the current state immediately.
    let r = app.get(&format!("/v1/runs/{id}/wait?timeout_ms=0")).await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json()["status"], "pending");

    // A short timeout returns the non-terminal run after roughly that time.
    let started = Instant::now();
    let r = app.get(&format!("/v1/runs/{id}/wait?timeout_ms=150")).await;
    let elapsed = started.elapsed();
    assert_eq!(r.json()["status"], "pending");
    assert!(elapsed >= Duration::from_millis(140), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");

    // Waiter is woken by completion.
    let waiter = {
        let app = app.clone();
        let id = id.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let r = app
                .get(&format!("/v1/runs/{id}/wait?timeout_ms=10000"))
                .await;
            (r.json(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = app.poll_one("w").await.expect("task");
    app.complete_run(&id, &lease_of(&t), json!({"answer": 42}))
        .await
        .assert_status(StatusCode::OK);
    let (run, elapsed) = waiter.await.expect("waiter");
    assert_eq!(run["status"], "completed");
    assert_eq!(run["output"], json!({"answer": 42}));
    assert!(
        elapsed < Duration::from_secs(5),
        "woken promptly: {elapsed:?}"
    );

    // Terminal runs return immediately, even with a long timeout.
    let started = Instant::now();
    let r = app
        .get(&format!("/v1/runs/{id}/wait?timeout_ms=60000"))
        .await;
    assert_eq!(r.json()["status"], "completed");
    assert!(started.elapsed() < Duration::from_secs(1));

    // Waiter woken by cancellation too.
    let id2 = app.start_simple("w").await;
    let waiter = {
        let app = app.clone();
        let id2 = id2.clone();
        tokio::spawn(async move { app.get(&format!("/v1/runs/{id2}/wait")).await.json() })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    app.post_empty(&format!("/v1/runs/{id2}/cancel"))
        .await
        .assert_status(StatusCode::OK);
    let run = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("woken")
        .expect("task");
    assert_eq!(run["status"], "cancelled");

    // Bad parameters.
    for bad in ["timeout_ms=abc", "timeout_ms=-1"] {
        app.get(&format!("/v1/runs/{id}/wait?{bad}"))
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
}

#[tokio::test]
async fn many_concurrent_waiters_are_all_woken() {
    let app = std::sync::Arc::new(TestApp::new().await);
    let id = app.start_simple("w").await;
    let mut waiters = Vec::new();
    for _ in 0..50 {
        let app = app.clone();
        let id = id.clone();
        waiters.push(tokio::spawn(async move {
            app.get(&format!("/v1/runs/{id}/wait?timeout_ms=20000"))
                .await
                .json()
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = app.poll_one("w").await.expect("task");
    app.complete_run(&id, &lease_of(&t), json!(7))
        .await
        .assert_status(StatusCode::OK);
    for w in waiters {
        let run = tokio::time::timeout(Duration::from_secs(5), w)
            .await
            .expect("woken")
            .expect("task");
        assert_eq!(run["status"], "completed");
        assert_eq!(run["output"], 7);
    }
}

#[tokio::test]
async fn wait_runs_long_polls_for_any_of_several_runs() {
    let app = std::sync::Arc::new(TestApp::new().await);
    let a = app.start_simple("w").await;
    let b = app.start_simple("w").await;

    // Nothing finished yet: timeout 0 answers at once with empty lists.
    let r = app
        .post(
            "/v1/runs/wait",
            json!({ "run_ids": [a, b, a], "timeout_ms": 0 }),
        )
        .await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.json(), json!({ "runs": [], "missing": [] }));

    // Missing ids are reported at once.
    let missing = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
    let started = Instant::now();
    let r = app
        .post("/v1/runs/wait", json!({ "run_ids": [a, missing] }))
        .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(r.json(), json!({ "runs": [], "missing": [missing] }));

    // One request waits for both; the first to finish wakes it.
    let waiter = {
        let app = app.clone();
        let (a, b) = (a.clone(), b.clone());
        tokio::spawn(async move {
            let started = Instant::now();
            let r = app
                .post(
                    "/v1/runs/wait",
                    json!({ "run_ids": [a, b], "timeout_ms": 10000 }),
                )
                .await;
            (r.json(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = app.poll_one("w").await.expect("task");
    let first = task_run_id(&t);
    app.complete_run(&first, &lease_of(&t), json!({ "answer": 42 }))
        .await
        .assert_status(StatusCode::OK);
    let (body, elapsed) = waiter.await.expect("waiter");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let runs = body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["id"], first.as_str());
    assert_eq!(runs[0]["status"], "completed");
    assert_eq!(runs[0]["output"], json!({ "answer": 42 }));
    assert_eq!(body["missing"], json!([]));

    // A timeout returns empty lists after roughly that long.
    let rest = if first == a { &b } else { &a };
    let started = Instant::now();
    let r = app
        .post(
            "/v1/runs/wait",
            json!({ "run_ids": [rest], "timeout_ms": 150 }),
        )
        .await;
    assert!(started.elapsed() >= Duration::from_millis(140));
    assert_eq!(r.json(), json!({ "runs": [], "missing": [] }));

    // Bad requests.
    let too_many: Vec<String> = (0..1001).map(|i| format!("r{i}")).collect();
    for bad in [
        json!({ "run_ids": [] }),
        json!({ "run_ids": too_many }),
        json!({ "run_ids": [""] }),
        json!({ "run_ids": ["a"], "timeout_ms": 60001 }),
        json!({ "run_ids": ["a"], "timeout_ms": -1 }),
        json!({ "run_ids": ["a"], "unknown": 1 }),
        json!({ "timeout_ms": 5 }),
    ] {
        app.post("/v1/runs/wait", bad.clone())
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
}
