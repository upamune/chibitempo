//! Throughput benchmark over the HTTP router (ignored by default).
//!
//! ```sh
//! cargo test --release --test bench -- --ignored --nocapture
//! BENCH_RUNS=5000 BENCH_STEPS=10 cargo test --release --test bench -- --ignored --nocapture
//! ```
//!
//! Each run goes through a full lifecycle: start, poll (lease), `STEPS` step
//! completions, complete. Prints runs/s and steps/s for both `synchronous`
//! modes.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use chibitempo::engine::SyncMode;
use serde_json::json;

use common::*;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

async fn bench(sync: SyncMode) {
    let runs = env_usize("BENCH_RUNS", 2000);
    let steps = env_usize("BENCH_STEPS", 5);
    let workers = env_usize("BENCH_WORKERS", 8);
    let starters = env_usize("BENCH_STARTERS", 8);
    let app = Arc::new(
        TestApp::build(AppOptions {
            synchronous: sync,
            ..AppOptions::default()
        })
        .await,
    );
    let completed = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();

    let starter_handles: Vec<_> = (0..starters)
        .map(|s| {
            let app = app.clone();
            tokio::spawn(async move {
                for n in (s..runs).step_by(starters) {
                    let r = app
                        .post(
                            "/v1/runs",
                            json!({ "workflow": "bench", "input": {"n": n} }),
                        )
                        .await;
                    r.assert_status(StatusCode::CREATED);
                }
            })
        })
        .collect();

    let worker_handles: Vec<_> = (0..workers)
        .map(|w| {
            let app = app.clone();
            let completed = completed.clone();
            tokio::spawn(async move {
                while completed.load(Ordering::Relaxed) < runs {
                    let tasks = app
                        .poll_with(
                            &["bench"],
                            json!({ "worker_id": format!("bench-{w}"), "max_tasks": 16, "wait_ms": 100 }),
                        )
                        .await;
                    let mut inflight = Vec::with_capacity(tasks.len());
                    for t in tasks {
                        let app = app.clone();
                        let completed = completed.clone();
                        inflight.push(tokio::spawn(async move {
                            let id = task_run_id(&t);
                            let lease = lease_of(&t);
                            for i in 0..steps {
                                app.complete_step(&id, &lease, &format!("step-{i}"), json!({"i": i}))
                                    .await
                                    .assert_status(StatusCode::OK);
                            }
                            app.complete_run(&id, &lease, json!("ok"))
                                .await
                                .assert_status(StatusCode::OK);
                            completed.fetch_add(1, Ordering::Relaxed);
                        }));
                    }
                    for h in inflight {
                        h.await.expect("run");
                    }
                }
            })
        })
        .collect();

    for h in starter_handles {
        h.await.expect("starter");
    }
    for h in worker_handles {
        h.await.expect("worker");
    }
    let elapsed = started.elapsed();
    let secs = elapsed.as_secs_f64();
    let batches = app.metrics.db_write_batches.get().max(1);
    let jobs = app.metrics.db_write_jobs.get();
    println!(
        "synchronous={sync:?}: {runs} runs x {steps} steps in {elapsed:.2?}: \
         {:.0} runs/s, {:.0} steps/s, {:.0} API calls/s; {jobs} write jobs in {batches} commits ({:.1} jobs/commit)",
        runs as f64 / secs,
        (runs * steps) as f64 / secs,
        (runs * (steps + 3)) as f64 / secs,
        jobs as f64 / batches as f64,
    );
    assert_eq!(app.metrics.runs_completed.get(), runs as u64);
    app.engine.shutdown().await;
    // Keep the runtime from tearing down while the engine drains.
    tokio::time::sleep(Duration::from_millis(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark; run with --ignored --nocapture"]
async fn throughput_full_lifecycles() {
    bench(SyncMode::Full).await;
    bench(SyncMode::Normal).await;
}
