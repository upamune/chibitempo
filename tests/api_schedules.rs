//! Conformance tests for cron schedules (DESIGN §4.5).

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use chrono::{Datelike, TimeZone, Timelike, Utc};
use serde_json::{Value, json};

use common::*;

fn daily(workflow: &str) -> Value {
    json!({ "cron": "0 3 * * *", "workflow": workflow })
}

#[tokio::test]
async fn upsert_creates_with_defaults() {
    let app = TestApp::new().await;
    let before = now_ms();
    let r = app
        .put("/v1/schedules/nightly-backup", daily("backup"))
        .await;
    r.assert_status(StatusCode::CREATED);
    let s = r.json();
    assert_eq!(s["id"], "nightly-backup");
    assert_eq!(s["cron"], "0 3 * * *");
    assert_eq!(s["timezone"], "UTC");
    assert_eq!(s["workflow"], "backup");
    assert_eq!(s["queue"], "default");
    assert_eq!(s["input"], Value::Null);
    assert_eq!(s["timeout_ms"], Value::Null);
    assert_eq!(s["metadata"], Value::Null);
    assert_eq!(s["overlap_policy"], "skip");
    assert_eq!(s["catchup_window_ms"], 86_400_000);
    assert_eq!(s["paused"], false);
    assert_eq!(s["paused_reason"], Value::Null);
    assert_eq!(s["last_fire_at"], Value::Null);
    assert_eq!(s["last_run_id"], Value::Null);
    assert!(ms(&s["created_at"]) >= before);
    assert!(ms(&s["updated_at"]) >= before);
    let next = ts(&s["next_fire_at"]);
    assert_eq!((next.hour(), next.minute(), next.second()), (3, 0, 0));
    assert!(next.timestamp_millis() > before);
    assert!(next.timestamp_millis() <= before + 86_400_000);

    let got = app.get("/v1/schedules/nightly-backup").await;
    got.assert_status(StatusCode::OK);
    assert_eq!(got.json(), s);
}

#[tokio::test]
async fn upsert_with_every_option() {
    let app = TestApp::new().await;
    let r = app
        .put(
            "/v1/schedules/A.b_c:d-1",
            json!({
                "cron": "0 9 * * *",
                "timezone": "Asia/Tokyo",
                "workflow": "report",
                "queue": "reports",
                "input": {"kind": "daily"},
                "timeout_ms": 60_000,
                "metadata": ["m"],
                "overlap_policy": "allow",
                "catchup_window_ms": 0,
                "paused": false,
            }),
        )
        .await;
    r.assert_status(StatusCode::CREATED);
    let s = r.json();
    assert_eq!(s["timezone"], "Asia/Tokyo");
    assert_eq!(s["queue"], "reports");
    assert_eq!(s["input"], json!({"kind": "daily"}));
    assert_eq!(s["timeout_ms"], 60_000);
    assert_eq!(s["metadata"], json!(["m"]));
    assert_eq!(s["overlap_policy"], "allow");
    assert_eq!(s["catchup_window_ms"], 0);
    // 09:00 in Tokyo is 00:00 UTC.
    let next = ts(&s["next_fire_at"]);
    assert_eq!((next.hour(), next.minute(), next.second()), (0, 0, 0));
}

#[tokio::test]
async fn cron_dialects() {
    let app = TestApp::new().await;
    let now = Utc::now();
    let next = |s: &Value| ts(&s["next_fire_at"]);

    // Six fields: leading seconds.
    let s = app
        .put(
            "/v1/schedules/secs",
            json!({ "cron": "*/10 * * * * *", "workflow": "w", "paused": true }),
        )
        .await;
    s.assert_status(StatusCode::CREATED);
    assert_eq!(s.json()["next_fire_at"], Value::Null, "paused");
    let s = app.post_empty("/v1/schedules/secs/resume").await.json();
    let n = next(&s);
    assert_eq!(n.second() % 10, 0);
    assert!(n > now && n <= Utc::now() + chrono::Duration::seconds(10));
    app.post_empty("/v1/schedules/secs/pause")
        .await
        .assert_status(StatusCode::OK);

    // Five fields.
    let s = app
        .put(
            "/v1/schedules/five",
            json!({ "cron": "*/5 * * * *", "workflow": "w" }),
        )
        .await
        .json();
    let n = next(&s);
    assert_eq!((n.minute() % 5, n.second()), (0, 0));
    assert!(n > now && n <= Utc::now() + chrono::Duration::minutes(5));

    // Macros.
    for (id, cron) in [
        ("h", "@hourly"),
        ("d", "@daily"),
        ("wk", "@weekly"),
        ("mo", "@monthly"),
        ("y", "@yearly"),
    ] {
        let r = app
            .put(
                &format!("/v1/schedules/{id}"),
                json!({ "cron": cron, "workflow": "w" }),
            )
            .await;
        r.assert_status(StatusCode::CREATED);
        let n = next(&r.json());
        assert_eq!((n.minute(), n.second()), (0, 0), "{cron}");
        match cron {
            "@daily" => assert_eq!(n.hour(), 0),
            "@monthly" => assert_eq!((n.day(), n.hour()), (1, 0)),
            "@yearly" => assert_eq!((n.month(), n.day(), n.hour()), (1, 1, 0)),
            _ => {}
        }
    }

    // New York in January is UTC-5.
    let r = app
        .put(
            "/v1/schedules/ny",
            json!({ "cron": "30 8 1 1 *", "timezone": "America/New_York", "workflow": "w" }),
        )
        .await
        .json();
    let n = next(&r);
    assert_eq!((n.month(), n.day(), n.hour(), n.minute()), (1, 1, 13, 30));
    let expected_year = if Utc::now()
        < Utc
            .with_ymd_and_hms(Utc::now().year(), 1, 1, 13, 30, 0)
            .unwrap()
    {
        Utc::now().year()
    } else {
        Utc::now().year() + 1
    };
    assert_eq!(n.year(), expected_year);
}

#[tokio::test]
async fn upsert_validation() {
    let app = TestApp::new().await;
    let cases: Vec<(&str, Value)> = vec![
        ("/v1/schedules/bad%20id", daily("w")),
        ("/v1/schedules/bad*id", daily("w")),
        ("/v1/schedules/%C3%A9", daily("w")),
        (
            "/v1/schedules/x",
            json!({ "cron": "not a cron", "workflow": "w" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "* * *", "workflow": "w" }),
        ),
        ("/v1/schedules/x", json!({ "cron": "", "workflow": "w" })),
        (
            "/v1/schedules/x",
            json!({ "cron": "61 * * * *", "workflow": "w" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 0 0 1 1 * 2030", "workflow": "w" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "@sometimes", "workflow": "w" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "timezone": "Mars/Olympus", "workflow": "w" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "timezone": "", "workflow": "w" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "workflow": "" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "workflow": "w", "queue": "" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "workflow": "w", "timeout_ms": 0 }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "workflow": "w", "catchup_window_ms": -1 }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "workflow": "w", "overlap_policy": "queue" }),
        ),
        (
            "/v1/schedules/x",
            json!({ "cron": "0 3 * * *", "workflow": "w", "every": 5 }),
        ),
        ("/v1/schedules/x", json!({ "workflow": "w" })),
        ("/v1/schedules/x", json!({ "cron": "0 3 * * *" })),
    ];
    for (uri, body) in cases {
        let r = app.put(uri, body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::BAD_REQUEST,
            "{uri} {body}: {}",
            r.text()
        );
        r.assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let long_id = "a".repeat(129);
    app.put(&format!("/v1/schedules/{long_id}"), daily("w"))
        .await
        .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    let max_id = "a".repeat(128);
    app.put(&format!("/v1/schedules/{max_id}"), daily("w"))
        .await
        .assert_status(StatusCode::CREATED);
    // Only the valid one exists.
    let list = app.get("/v1/schedules").await.json();
    assert_eq!(list["items"].as_array().expect("items").len(), 1);
}

#[tokio::test]
async fn upsert_update_semantics() {
    let app = TestApp::new().await;
    let created = app.put("/v1/schedules/s", daily("w")).await.json();

    // Re-declaring the same definition keeps next_fire_at (and created_at).
    tokio::time::sleep(Duration::from_millis(5)).await;
    let r = app.put("/v1/schedules/s", daily("w")).await;
    r.assert_status(StatusCode::OK);
    let same = r.json();
    assert_eq!(same["next_fire_at"], created["next_fire_at"]);
    assert_eq!(same["created_at"], created["created_at"]);

    // Other fields are replaced; omitted optional fields fall back to defaults.
    let r = app
        .put(
            "/v1/schedules/s",
            json!({ "cron": "0 3 * * *", "workflow": "w2", "input": 1, "overlap_policy": "allow", "catchup_window_ms": 5 }),
        )
        .await
        .json();
    assert_eq!(r["workflow"], "w2");
    assert_eq!(r["input"], 1);
    assert_eq!(r["overlap_policy"], "allow");
    assert_eq!(r["catchup_window_ms"], 5);
    assert_eq!(r["next_fire_at"], created["next_fire_at"]);
    let r = app.put("/v1/schedules/s", daily("w2")).await.json();
    assert_eq!(r["input"], Value::Null);
    assert_eq!(r["overlap_policy"], "skip");
    assert_eq!(r["catchup_window_ms"], 86_400_000);

    // Changing cron recomputes.
    let r = app
        .put(
            "/v1/schedules/s",
            json!({ "cron": "0 4 * * *", "workflow": "w2" }),
        )
        .await
        .json();
    assert_eq!(ts(&r["next_fire_at"]).hour(), 4);
    // Changing the timezone recomputes.
    let r = app
        .put(
            "/v1/schedules/s",
            json!({ "cron": "0 4 * * *", "timezone": "Asia/Tokyo", "workflow": "w2" }),
        )
        .await
        .json();
    assert_eq!(ts(&r["next_fire_at"]).hour(), 19);

    // paused: true clears next_fire_at; paused omitted keeps it paused.
    let r = app.put("/v1/schedules/s", json!({ "cron": "0 4 * * *", "timezone": "Asia/Tokyo", "workflow": "w2", "paused": true })).await.json();
    assert_eq!(r["paused"], true);
    assert_eq!(r["next_fire_at"], Value::Null);
    let r = app
        .put(
            "/v1/schedules/s",
            json!({ "cron": "0 4 * * *", "timezone": "Asia/Tokyo", "workflow": "w2" }),
        )
        .await
        .json();
    assert_eq!(r["paused"], true);
    assert_eq!(r["next_fire_at"], Value::Null);
    // Changing the cron of a paused schedule keeps it paused.
    let r = app
        .put(
            "/v1/schedules/s",
            json!({ "cron": "0 5 * * *", "workflow": "w2" }),
        )
        .await
        .json();
    assert_eq!(r["paused"], true);
    assert_eq!(r["next_fire_at"], Value::Null);
    // paused: false resumes with a fresh next_fire_at.
    let r = app
        .put(
            "/v1/schedules/s",
            json!({ "cron": "0 5 * * *", "workflow": "w2", "paused": false }),
        )
        .await
        .json();
    assert_eq!(r["paused"], false);
    assert_eq!(ts(&r["next_fire_at"]).hour(), 5);

    // A new schedule created paused.
    let r = app
        .put(
            "/v1/schedules/p",
            json!({ "cron": "0 5 * * *", "workflow": "w", "paused": true }),
        )
        .await;
    r.assert_status(StatusCode::CREATED);
    assert_eq!(r.json()["next_fire_at"], Value::Null);
}

#[tokio::test]
async fn pause_resume_list_delete() {
    let app = TestApp::new().await;
    for id in ["zeta", "alpha", "mid"] {
        app.put(&format!("/v1/schedules/{id}"), daily("w"))
            .await
            .assert_status(StatusCode::CREATED);
    }
    let list = app.get("/v1/schedules").await.json();
    let ids: Vec<&str> = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|s| s["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, ["alpha", "mid", "zeta"]);

    let p = app.post_empty("/v1/schedules/mid/pause").await;
    p.assert_status(StatusCode::OK);
    let p = p.json();
    assert_eq!(p["paused"], true);
    assert_eq!(p["next_fire_at"], Value::Null);
    let p2 = app.post_empty("/v1/schedules/mid/pause").await.json();
    assert_eq!(p2["paused"], true);
    assert_eq!(p2["next_fire_at"], Value::Null);

    let r = app.post_empty("/v1/schedules/mid/resume").await;
    r.assert_status(StatusCode::OK);
    let r = r.json();
    assert_eq!(r["paused"], false);
    let n = ts(&r["next_fire_at"]);
    assert_eq!(n.hour(), 3);
    let r2 = app.post_empty("/v1/schedules/mid/resume").await.json();
    assert_eq!(
        r2["next_fire_at"], r["next_fire_at"],
        "resume is idempotent"
    );

    for op in ["pause", "resume", "trigger"] {
        app.post_empty(&format!("/v1/schedules/nope/{op}"))
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
    }
    app.get("/v1/schedules/nope")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");

    // A pause can record why; resuming clears it.
    let p = app
        .post(
            "/v1/schedules/mid/pause",
            json!({ "reason": "disk migration <b>" }),
        )
        .await;
    p.assert_status(StatusCode::OK);
    let p = p.json();
    assert_eq!(p["paused"], true);
    assert_eq!(p["paused_reason"], "disk migration <b>");
    assert_eq!(app.get("/v1/schedules/mid").await.json(), p);
    // A pause without a body (or with `null`) keeps the reason.
    let p = app
        .post("/v1/schedules/mid/pause", Value::Null)
        .await
        .json();
    assert_eq!(p["paused_reason"], "disk migration <b>");
    let p = app.post("/v1/schedules/mid/pause", json!({})).await.json();
    assert_eq!(p["paused_reason"], "disk migration <b>");
    let r = app.post_empty("/v1/schedules/mid/resume").await.json();
    assert_eq!(r["paused"], false);
    assert_eq!(r["paused_reason"], Value::Null);
    for body in [
        json!({ "reason": "" }),
        json!({ "reason": "a\nb" }),
        json!({ "reason": "x".repeat(1025) }),
        json!({ "reason": 1 }),
        json!({ "why": "x" }),
    ] {
        app.post("/v1/schedules/mid/pause", body)
            .await
            .assert_problem(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_eq!(app.get("/v1/schedules/mid").await.json()["paused"], false);
    // Unpausing with an upsert clears the reason too.
    app.post("/v1/schedules/mid/pause", json!({ "reason": "later" }))
        .await
        .assert_status(StatusCode::OK);
    let u = app
        .put(
            "/v1/schedules/mid",
            json!({ "cron": "0 3 * * *", "workflow": "w", "paused": false }),
        )
        .await
        .json();
    assert_eq!(u["paused"], false);
    assert_eq!(u["paused_reason"], Value::Null);

    let d = app.delete("/v1/schedules/mid").await;
    d.assert_status(StatusCode::NO_CONTENT);
    assert!(d.body.is_empty());
    app.delete("/v1/schedules/mid")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    app.get("/v1/schedules/mid")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    assert_eq!(
        app.get("/v1/schedules").await.json()["items"]
            .as_array()
            .expect("items")
            .len(),
        2
    );
}

#[tokio::test]
async fn trigger_starts_a_run_now() {
    let app = TestApp::new().await;
    app.put(
        "/v1/schedules/t",
        json!({ "cron": "0 3 * * *", "workflow": "job", "queue": "q", "input": {"a": 1}, "timeout_ms": 60_000, "metadata": "m", "paused": true }),
    )
    .await
    .assert_status(StatusCode::CREATED);
    let before = now_ms();
    let r = app.post_empty("/v1/schedules/t/trigger").await;
    r.assert_status(StatusCode::CREATED);
    let body = r.json();
    assert_eq!(body["created"], true);
    let run = &body["run"];
    assert_eq!(run["workflow"], "job");
    assert_eq!(run["queue"], "q");
    assert_eq!(run["input"], json!({"a": 1}));
    assert_eq!(run["metadata"], "m");
    assert_eq!(run["timeout_ms"], 60_000);
    assert_eq!(run["schedule_id"], "t");
    assert_eq!(run["idempotency_key"], Value::Null);
    assert_eq!(run["status"], "pending");
    assert!(ms(&run["wake_at"]) >= before);

    // Overlap policy is ignored: a second trigger starts another run.
    let second = app.post_empty("/v1/schedules/t/trigger").await.json();
    assert_ne!(second["run"]["id"], run["id"]);

    let s = app.get("/v1/schedules/t").await.json();
    assert_eq!(s["last_run_id"], second["run"]["id"]);
    assert_eq!(
        s["last_fire_at"],
        Value::Null,
        "trigger does not touch last_fire_at"
    );
    assert_eq!(s["paused"], true);

    let runs = app.get("/v1/runs?schedule_id=t").await.json();
    assert_eq!(runs["items"].as_array().expect("items").len(), 2);

    // Deleting the schedule leaves its runs alone.
    app.delete("/v1/schedules/t")
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let r = app.run(&id_of(run)).await;
    assert_eq!(r["schedule_id"], "t");
    assert_eq!(
        app.get("/v1/runs?schedule_id=t").await.json()["items"]
            .as_array()
            .expect("items")
            .len(),
        2
    );
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn schedules_fire_with_overlap_skip() {
    let app = TestApp::new().await;
    app.put(
        "/v1/schedules/tick",
        json!({ "cron": "* * * * * *", "workflow": "tick" }),
    )
    .await
    .assert_status(StatusCode::CREATED);
    let run = app
        .eventually(Duration::from_secs(5), "first firing", || async {
            let items = app.get("/v1/runs?schedule_id=tick").await.json()["items"].clone();
            items.as_array().and_then(|a| a.first().cloned())
        })
        .await;
    let id = id_of(&run);
    let s = app.get("/v1/schedules/tick").await.json();
    assert_eq!(s["last_run_id"], id.as_str());
    let fired = ms(&s["last_fire_at"]);
    assert_eq!(fired % 1000, 0, "occurrence times are whole seconds");
    assert!(ms(&s["next_fire_at"]) > fired);
    let full = app.run(&id).await;
    assert_eq!(full["idempotency_key"], format!("schedule:tick:{fired}"));
    assert_eq!(full["schedule_id"], "tick");
    assert!(app.metrics.schedule_fires.get() >= 1);

    // While that run is not finished, later firings are skipped.
    app.eventually(Duration::from_secs(5), "a skipped firing", || async {
        (app.metrics.schedule_skips.get() >= 1).then_some(())
    })
    .await;
    let runs = app.get("/v1/runs?schedule_id=tick").await.json();
    assert_eq!(runs["items"].as_array().expect("items").len(), 1);

    // Finish it: the next firing starts a new run.
    let t = app.poll_run("tick", &id, Duration::from_secs(5)).await;
    app.complete_run(&id, &lease_of(&t), json!(null))
        .await
        .assert_status(StatusCode::OK);
    app.eventually(Duration::from_secs(5), "second firing", || async {
        let n = app.get("/v1/runs?schedule_id=tick").await.json()["items"]
            .as_array()
            .map_or(0, Vec::len);
        (n >= 2).then_some(())
    })
    .await;

    // Pausing stops firings.
    app.post_empty("/v1/schedules/tick/pause")
        .await
        .assert_status(StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let n = app.get("/v1/runs?schedule_id=tick").await.json()["items"]
        .as_array()
        .map_or(0, Vec::len);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let m = app.get("/v1/runs?schedule_id=tick").await.json()["items"]
        .as_array()
        .map_or(0, Vec::len);
    assert_eq!(n, m, "paused schedules do not fire");
    assert_invariants(&app.db_path);
}

#[tokio::test]
async fn schedules_fire_with_overlap_allow() {
    let app = TestApp::new().await;
    app.put(
        "/v1/schedules/many",
        json!({ "cron": "* * * * * *", "workflow": "m", "overlap_policy": "allow", "input": {"x": 1} }),
    )
    .await
    .assert_status(StatusCode::CREATED);
    let items = app
        .eventually(Duration::from_secs(6), "two concurrent runs", || async {
            let items = app.get("/v1/runs?schedule_id=many").await.json()["items"].clone();
            let items = items.as_array().cloned().unwrap_or_default();
            (items.len() >= 2).then_some(items)
        })
        .await;
    // Distinct occurrences, all with the schedule's input.
    let mut keys = std::collections::HashSet::new();
    for s in &items {
        let full = app.run(&id_of(s)).await;
        assert_eq!(full["input"], json!({"x": 1}));
        assert!(keys.insert(full["idempotency_key"].as_str().expect("key").to_owned()));
    }
    app.delete("/v1/schedules/many")
        .await
        .assert_status(StatusCode::NO_CONTENT);
}
