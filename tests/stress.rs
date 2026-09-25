//! Concurrency stress: many concurrent starts, polls, step completions,
//! signals and suspends through the router. Checks that no run is ever leased
//! twice at the same time, no wake-up is lost and every run completes exactly
//! once.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

const RUNS: usize = 400;
const WORKERS: usize = 8;
const STEPS: usize = 3;

/// Every `SIGNAL_EVERY`-th run waits for a signal sent concurrently by a client.
const SIGNAL_EVERY: usize = 4;

struct Shared {
    app: TestApp,
    /// Runs currently leased (run id -> lease id).
    held: Mutex<HashMap<String, String>>,
    completed: AtomicUsize,
    done: AtomicBool,
}

/// Executes one leased task following the SDK protocol: replay memoized
/// steps, run missing ones, block on the signal, suspend when blocked.
async fn execute(s: &Shared, task: Value) {
    let id = task_run_id(&task);
    let lease = lease_of(&task);
    let steps: HashMap<String, Value> = task["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|st| (st["key"].as_str().expect("key").to_owned(), st.clone()))
        .collect();
    let n = task["run"]["input"]["n"].as_u64().expect("n") as usize;

    let result = async {
        let mut sum = 0u64;
        for i in 0..STEPS {
            let key = format!("s{i}");
            let out = match steps.get(&key) {
                Some(st) if st["status"] == "completed" => st["output"].clone(),
                _ => {
                    let r = s
                        .app
                        .complete_step(&id, &lease, &key, json!(n * 10 + i))
                        .await;
                    if r.status != StatusCode::OK {
                        return Err(r);
                    }
                    r.json()["output"].clone()
                }
            };
            sum += out.as_u64().expect("u64");
        }
        if n.is_multiple_of(SIGNAL_EVERY) {
            let st = match steps.get("go") {
                Some(st) => st.clone(),
                None => {
                    let r = s
                        .app
                        .post(
                            &format!("/v1/runs/{id}/steps/wait-signal"),
                            json!({ "lease_id": lease, "key": "go", "signal": "go" }),
                        )
                        .await;
                    if r.status != StatusCode::OK {
                        return Err(r);
                    }
                    r.json()
                }
            };
            if st["status"] != "completed" {
                forget(s, &id);
                let r = s.app.suspend(&id, &lease).await;
                return if r.status == StatusCode::OK {
                    Ok(None)
                } else {
                    Err(r)
                };
            }
            sum += st["output"].as_u64().expect("signal payload");
        }
        forget(s, &id);
        let r = s.app.complete_run(&id, &lease, json!(sum)).await;
        if r.status != StatusCode::OK {
            return Err(r);
        }
        Ok(Some(sum))
    }
    .await;

    match result {
        Ok(Some(_)) => {
            s.completed.fetch_add(1, Ordering::SeqCst);
        }
        Ok(None) => {}
        Err(r) => panic!("run {id}: unexpected {}: {}", r.status, r.text()),
    }
}

/// Drops the "currently held" record right before the call that ends the
/// lease, so the next holder can register without a false positive.
fn forget(s: &Shared, id: &str) {
    s.held.lock().expect("lock").remove(id);
}

async fn worker(s: Arc<Shared>, idx: usize) {
    while !s.done.load(Ordering::SeqCst) {
        let tasks = s
            .app
            .poll_with(
                &["stress"],
                json!({ "worker_id": format!("w{idx}"), "max_tasks": 4, "wait_ms": 200, "lease_ms": 60_000 }),
            )
            .await;
        let mut handles = Vec::new();
        for t in tasks {
            let id = task_run_id(&t);
            let prev = s
                .held
                .lock()
                .expect("lock")
                .insert(id.clone(), lease_of(&t));
            assert!(prev.is_none(), "run {id} leased twice concurrently");
            let s = s.clone();
            handles.push(tokio::spawn(async move { execute(&s, t).await }));
        }
        for h in handles {
            h.await.expect("execute");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_workers_complete_every_run_exactly_once() {
    let shared = Arc::new(Shared {
        app: TestApp::new().await,
        held: Mutex::new(HashMap::new()),
        completed: AtomicUsize::new(0),
        done: AtomicBool::new(false),
    });

    // Workers first, so that starts race with long polls.
    let workers: Vec<_> = (0..WORKERS)
        .map(|i| tokio::spawn(worker(shared.clone(), i)))
        .collect();

    // Concurrent starts.
    let starts: Vec<_> = (0..RUNS)
        .map(|n| {
            let s = shared.clone();
            tokio::spawn(async move {
                let run = s
                    .app
                    .start(json!({ "workflow": "stress", "input": {"n": n}, "idempotency_key": format!("k{n}") }))
                    .await;
                (n, id_of(&run))
            })
        })
        .collect();
    let mut ids = HashMap::new();
    for h in starts {
        let (n, id) = h.await.expect("start");
        ids.insert(n, id);
    }
    assert_eq!(ids.len(), RUNS);

    // Concurrent signals for the signal runs, at arbitrary moments.
    let signals: Vec<_> = ids
        .iter()
        .filter(|(n, _)| *n % SIGNAL_EVERY == 0)
        .map(|(n, id)| {
            let s = shared.clone();
            let id = id.clone();
            let delay = Duration::from_millis((*n as u64 * 7) % 300);
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let r = s
                    .app
                    .post(
                        &format!("/v1/runs/{id}/signals"),
                        json!({ "name": "go", "payload": 1000, "idempotency_key": "once" }),
                    )
                    .await;
                r.assert_status(StatusCode::ACCEPTED);
            })
        })
        .collect();
    for h in signals {
        h.await.expect("signal");
    }

    // Wait for completion.
    let s2 = shared.clone();
    eventually(Duration::from_secs(120), "all runs completed", &mut || {
        let s2 = s2.clone();
        async move { (s2.completed.load(Ordering::SeqCst) >= RUNS).then_some(()) }
    })
    .await;
    shared.done.store(true, Ordering::SeqCst);
    for w in workers {
        w.await.expect("worker");
    }

    let app = &shared.app;
    assert_eq!(shared.completed.load(Ordering::SeqCst), RUNS);
    assert_eq!(app.metrics.runs_completed.get(), RUNS as u64);
    assert_eq!(app.metrics.leases_expired.get(), 0);
    let stats = app.get("/v1/stats").await.json();
    assert_eq!(stats["runs"]["completed"], RUNS);
    assert_eq!(stats["runs"]["running"], 0);
    assert_eq!(stats["runs"]["pending"], 0);
    assert_eq!(stats["runs"]["suspended"], 0);

    let mut seen = HashSet::new();
    for (n, id) in &ids {
        assert!(seen.insert(id.clone()));
        let run = app.run(id).await;
        assert_eq!(run["status"], "completed");
        let expected: u64 = (0..STEPS as u64).map(|i| *n as u64 * 10 + i).sum::<u64>()
            + if n % SIGNAL_EVERY == 0 { 1000 } else { 0 };
        assert_eq!(run["output"], expected, "run {n}");
        let events = app.events(id).await;
        assert_eq!(count_events(&events, "run.completed"), 1);
        assert_eq!(count_events(&events, "run.created"), 1);
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "step.completed" && e["step_key"] != "go")
                .count(),
            STEPS,
            "each run step recorded exactly once"
        );
        let started = count_events(&events, "run.started");
        let suspended = count_events(&events, "run.suspended");
        let released = count_events(&events, "run.released");
        // Every lease ends in exactly one of: suspend, release (aborted poll), completion.
        assert_eq!(started, suspended + released + 1, "run {n}: {events:?}");
        if n % SIGNAL_EVERY == 0 {
            assert_eq!(count_events(&events, "signal.received"), 1);
            assert!(suspended <= 1);
        } else {
            assert_eq!(suspended, 0);
        }
        // Event ids strictly increase.
        let eids: Vec<i64> = events
            .iter()
            .map(|e| e["id"].as_i64().expect("id"))
            .collect();
        assert!(eids.windows(2).all(|w| w[0] < w[1]));
    }
    assert_invariants(&shared.app.db_path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_heartbeats_cancels_and_completions_stay_consistent() {
    let app = Arc::new(TestApp::new().await);
    let n = 150;
    for i in 0..n {
        app.start(json!({ "workflow": "c", "input": i })).await;
    }
    let mut tasks = Vec::new();
    while tasks.len() < n {
        tasks.extend(app.poll_with(&["c"], json!({ "max_tasks": 100 })).await);
    }
    // Race: cancel every run while its worker completes it and heartbeats.
    let mut handles = Vec::new();
    for t in tasks {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            let id = task_run_id(&t);
            let lease = lease_of(&t);
            let cancel_url = format!("/v1/runs/{id}/cancel");
            let (hb, done, cancel) = tokio::join!(
                app.post(
                    "/v1/worker/heartbeat",
                    json!({ "worker_id": "w1", "leases": [{ "run_id": id, "lease_id": lease }] })
                ),
                app.complete_run(&id, &lease, json!("done")),
                app.post_empty(&cancel_url),
            );
            hb.assert_status(StatusCode::OK);
            let run = app.run(&id).await;
            match (done.status, cancel.status) {
                // Completion won; the cancel came too late.
                (StatusCode::OK, StatusCode::CONFLICT) => {
                    cancel.assert_problem(StatusCode::CONFLICT, "invalid_state");
                    assert_eq!(run["status"], "completed");
                }
                // Cancel won; the worker lost its lease.
                (StatusCode::CONFLICT, StatusCode::OK) => {
                    done.assert_problem(StatusCode::CONFLICT, "lease_lost");
                    assert_eq!(run["status"], "cancelled");
                }
                other => panic!("inconsistent outcome {other:?} for {id}: {run}"),
            }
            let events = app.events(&id).await;
            assert_eq!(
                count_events(&events, "run.completed") + count_events(&events, "run.cancelled"),
                1
            );
        }));
    }
    for h in handles {
        h.await.expect("race");
    }
    let stats = app.get("/v1/stats").await.json();
    let total = stats["runs"]["completed"].as_i64().expect("n")
        + stats["runs"]["cancelled"].as_i64().expect("n");
    assert_eq!(total, n as i64);
    assert_eq!(stats["runs"]["running"], 0);
    assert_invariants(&app.db_path);
}
