//! Engine integration tests against temporary SQLite databases.
//!
//! Most tests use a manual [`Clock`] and drive the timer loop by hand
//! ([`Inner::run_timers`]), so leases, timeouts, schedules and retention are
//! exercised without sleeping. Long-poll tests use the system clock.

use std::time::Duration;

use chrono::{TimeZone as _, Utc};
use serde_json::value::RawValue;
use tempfile::TempDir;

use super::timers::TimerState;
use super::*;
use crate::model::ErrorCode;

const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;

/// 2026-01-01T00:00:30Z.
fn t0() -> i64 {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 30)
        .single()
        .expect("valid date")
        .timestamp_millis()
}

fn ms(t: &Option<chrono::DateTime<Utc>>) -> Option<i64> {
    t.map(|t| t.timestamp_millis())
}

fn json(s: &str) -> Box<RawValue> {
    RawValue::from_string(s.to_owned()).expect("valid json")
}

fn text(v: &Option<Box<RawValue>>) -> Option<&str> {
    v.as_deref().map(RawValue::get)
}

fn start_req(workflow: &str) -> StartRunRequest {
    StartRunRequest {
        workflow: workflow.to_owned(),
        queue: None,
        input: None,
        idempotency_key: None,
        start_at: None,
        delay_ms: None,
        timeout_ms: None,
        metadata: None,
    }
}

fn poll_req(workflows: &[&str], max_tasks: u32, wait_ms: u64) -> PollRequest {
    PollRequest {
        worker_id: "worker-1".to_owned(),
        queue: None,
        workflows: workflows
            .iter()
            .map(|w| PollWorkflow {
                name: (*w).to_owned(),
                max_tasks: None,
                default_timeout_ms: None,
            })
            .collect(),
        max_tasks: Some(max_tasks),
        wait_ms: Some(wait_ms),
        lease_ms: None,
    }
}

fn code<T: std::fmt::Debug>(result: Result<T>) -> ErrorCode {
    result.expect_err("expected an error").code()
}

fn error(name: &str, message: &str) -> ErrorInfo {
    ErrorInfo::new(name, message)
}

struct Harness {
    engine: Arc<Engine>,
    clock: Clock,
    dir: TempDir,
}

async fn open_at(dir: TempDir, clock: Clock) -> Harness {
    open_configured(dir, clock, |_| {}).await
}

async fn open_configured(
    dir: TempDir,
    clock: Clock,
    configure: impl FnOnce(&mut EngineConfig),
) -> Harness {
    let mut config = EngineConfig::with_db_path(dir.path().join("test.db"));
    configure(&mut config);
    let engine = Engine::start(config, Arc::new(Metrics::default()), clock.clone(), false)
        .await
        .expect("open engine");
    Harness { engine, clock, dir }
}

/// [`manual`] with a custom configuration.
async fn manual_with(configure: impl FnOnce(&mut EngineConfig)) -> Harness {
    open_configured(
        tempfile::tempdir().expect("tempdir"),
        Clock::manual(t0()),
        configure,
    )
    .await
}

/// Engine with a manual clock at [`t0`] and no background timer loop.
async fn manual() -> Harness {
    open_at(tempfile::tempdir().expect("tempdir"), Clock::manual(t0())).await
}

/// Engine with the system clock (for real long-polls), no timer loop.
async fn system() -> Harness {
    open_at(tempfile::tempdir().expect("tempdir"), Clock::System).await
}

impl Harness {
    fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn metrics(&self) -> &Metrics {
        self.engine.metrics()
    }

    async fn start(&self, workflow: &str) -> Run {
        self.engine
            .start_run(start_req(workflow))
            .await
            .expect("start run")
            .run
    }

    async fn poll(&self, workflows: &[&str], max_tasks: u32) -> Vec<Task> {
        self.engine
            .poll(poll_req(workflows, max_tasks, 0))
            .await
            .expect("poll")
            .tasks
    }

    async fn claim(&self, workflow: &str) -> Task {
        let mut tasks = self.poll(&[workflow], 1).await;
        assert_eq!(tasks.len(), 1, "expected one task for {workflow}");
        tasks.remove(0)
    }

    async fn run(&self, id: &str) -> Run {
        self.engine.get_run(id).await.expect("get run")
    }

    async fn step(&self, run_id: &str, key: &str) -> Step {
        self.engine
            .list_steps(run_id)
            .await
            .expect("list steps")
            .items
            .into_iter()
            .find(|s| s.key == key)
            .expect("step exists")
    }

    async fn events(&self, run_id: &str) -> Vec<RunEventType> {
        self.engine
            .list_events(run_id, ListEventsParams::default())
            .await
            .expect("list events")
            .items
            .into_iter()
            .map(|e| e.event_type)
            .collect()
    }

    async fn tick(&self) {
        let mut state = TimerState::new(self.now());
        self.engine
            .inner
            .run_timers(&mut state)
            .await
            .expect("timer pass");
    }

    async fn complete_step(&self, task: &Task, key: &str, output: &str) -> Result<Step> {
        self.engine
            .complete_step(
                &task.run.summary.id,
                CompleteStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: key.to_owned(),
                    output: Some(json(output)),
                },
            )
            .await
    }

    async fn fail_step(
        &self,
        task: &Task,
        key: &str,
        attempt: u32,
        retry: Option<u64>,
    ) -> Result<Step> {
        self.engine
            .fail_step(
                &task.run.summary.id,
                FailStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: key.to_owned(),
                    attempt,
                    error: error("Error", "boom"),
                    retry_delay_ms: retry,
                },
            )
            .await
    }

    async fn sleep(&self, task: &Task, key: &str, duration_ms: u64) -> Result<Step> {
        self.engine
            .sleep_step(
                &task.run.summary.id,
                SleepStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: key.to_owned(),
                    duration_ms: Some(duration_ms),
                    until: None,
                },
            )
            .await
    }

    async fn wait_signal(
        &self,
        task: &Task,
        key: &str,
        signal: &str,
        timeout_ms: Option<u64>,
    ) -> Result<Step> {
        self.engine
            .wait_signal_step(
                &task.run.summary.id,
                WaitSignalStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: key.to_owned(),
                    signal: signal.to_owned(),
                    timeout_ms,
                },
            )
            .await
    }

    async fn invoke(&self, task: &Task, key: &str, workflow: &str) -> Result<Step> {
        self.engine
            .invoke_step(
                &task.run.summary.id,
                InvokeStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: key.to_owned(),
                    workflow: workflow.to_owned(),
                    queue: None,
                    input: Some(json(r#"{"n":1}"#)),
                    timeout_ms: None,
                    metadata: None,
                },
            )
            .await
    }

    async fn signal(
        &self,
        run_id: &str,
        name: &str,
        payload: &str,
        key: Option<&str>,
    ) -> Result<SendSignalResponse> {
        self.engine
            .send_signal(
                run_id,
                SendSignalRequest {
                    name: name.to_owned(),
                    payload: Some(json(payload)),
                    idempotency_key: key.map(str::to_owned),
                },
            )
            .await
    }

    async fn suspend(&self, task: &Task) -> Result<RunSummary> {
        self.engine
            .suspend_run(
                &task.run.summary.id,
                LeaseRequest {
                    lease_id: task.lease_id.clone(),
                },
            )
            .await
    }

    async fn complete_run(&self, task: &Task, output: &str) -> Result<RunSummary> {
        self.engine
            .complete_run(
                &task.run.summary.id,
                CompleteRunRequest {
                    lease_id: task.lease_id.clone(),
                    output: Some(json(output)),
                },
            )
            .await
    }

    async fn fail_run(&self, task: &Task) -> Result<RunSummary> {
        self.engine
            .fail_run(
                &task.run.summary.id,
                FailRunRequest {
                    lease_id: task.lease_id.clone(),
                    error: error("TypeError", "bad input"),
                },
            )
            .await
    }

    async fn cancel(&self, run_id: &str, reason: Option<&str>) -> Result<Run> {
        self.engine
            .cancel_run(
                run_id,
                CancelRunRequest {
                    reason: reason.map(str::to_owned),
                },
            )
            .await
    }

    async fn upsert(
        &self,
        id: &str,
        cron: &str,
        f: impl FnOnce(&mut UpsertScheduleRequest),
    ) -> Result<(Schedule, bool)> {
        let mut req = UpsertScheduleRequest {
            cron: cron.to_owned(),
            timezone: None,
            workflow: "tick".to_owned(),
            queue: None,
            input: Some(json(r#"{"from":"schedule"}"#)),
            timeout_ms: None,
            metadata: None,
            overlap_policy: None,
            catchup_window_ms: None,
            paused: None,
        };
        f(&mut req);
        self.engine.upsert_schedule(id, req).await
    }

    async fn pause(&self, id: &str, reason: Option<&str>) -> Result<Schedule> {
        self.engine
            .pause_schedule(
                id,
                PauseScheduleRequest {
                    reason: reason.map(str::to_owned),
                },
            )
            .await
    }

    async fn runs_of_schedule(&self, id: &str) -> Vec<RunSummary> {
        self.engine
            .list_runs(ListRunsParams {
                schedule_id: Some(id.to_owned()),
                ..Default::default()
            })
            .await
            .expect("list runs")
            .items
    }
}

// ----- database ---------------------------------------------------------------

#[tokio::test]
async fn migrations_are_idempotent_and_data_survives_reopen() {
    let h = manual().await;
    let run = h.start("persisted").await;
    h.engine.shutdown().await;
    let dir = h.dir;

    let config = EngineConfig::with_db_path(dir.path().join("test.db"));
    let conn = db::open_write_connection(&config).expect("reopen");
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("user_version");
    assert_eq!(version, db::SCHEMA_VERSION);
    db::migrate(&conn).expect("second migration is a no-op");
    let auto_vacuum: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .expect("auto_vacuum");
    assert_eq!(auto_vacuum, 2, "incremental auto-vacuum");
    conn.pragma_update(None, "user_version", 999)
        .expect("bump version");
    assert!(db::migrate(&conn).is_err(), "newer schema is rejected");
    conn.pragma_update(None, "user_version", db::SCHEMA_VERSION)
        .expect("restore version");
    drop(conn);

    let h = open_at(dir, Clock::manual(t0())).await;
    let reopened = h.run(&run.summary.id).await;
    assert_eq!(reopened.summary.workflow, "persisted");
    assert_eq!(reopened.summary.status, RunStatus::Pending);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_starts_are_group_committed() {
    let h = system().await;
    let mut handles = Vec::new();
    for i in 0..300 {
        let engine = h.engine.clone();
        handles.push(tokio::spawn(async move {
            engine.start_run(start_req(&format!("wf-{}", i % 3))).await
        }));
    }
    let mut ids = HashSet::new();
    for handle in handles {
        let res = handle.await.expect("join").expect("start");
        assert!(ids.insert(res.run.summary.id));
    }
    assert_eq!(h.metrics().runs_created.get(), 300);
    assert!(h.metrics().db_write_jobs.get() >= 300);
    assert!(h.metrics().db_write_batches.get() < h.metrics().db_write_jobs.get());
    let stats = h.engine.stats().await.expect("stats");
    assert_eq!(stats.runs.pending, 300);
}

// ----- start_run ----------------------------------------------------------------

#[tokio::test]
async fn start_run_creates_a_pending_run() {
    let h = manual().await;
    let mut req = start_req("send-report");
    req.input = Some(json(r#"{"to":"a@b.c"}"#));
    req.metadata = Some(json(r#"{"team":"x"}"#));
    let res = h.engine.start_run(req).await.expect("start");
    assert!(res.created);
    let s = &res.run.summary;
    assert_eq!(s.status, RunStatus::Pending);
    assert_eq!(s.queue, DEFAULT_QUEUE);
    assert_eq!(s.attempt, 0);
    assert_eq!(ms(&s.wake_at), Some(t0()));
    assert_eq!(s.created_at.timestamp_millis(), t0());
    assert_eq!(s.deadline_at, None);
    assert_eq!(text(&res.run.input), Some(r#"{"to":"a@b.c"}"#));
    assert_eq!(text(&s.metadata), Some(r#"{"team":"x"}"#));
    assert_eq!(h.events(&s.id).await, vec![RunEventType::RunCreated]);
    assert_eq!(h.metrics().runs_created.get(), 1);
    let fetched = h.run(&s.id).await;
    assert_eq!(text(&fetched.input), Some(r#"{"to":"a@b.c"}"#));
}

#[tokio::test]
async fn start_run_is_idempotent() {
    let h = manual().await;
    let mut req = start_req("wf");
    req.idempotency_key = Some("order-42".to_owned());
    let first = h.engine.start_run(req).await.expect("first");
    assert!(first.created);
    let mut again = start_req("wf");
    again.idempotency_key = Some("order-42".to_owned());
    let second = h.engine.start_run(again).await.expect("second");
    assert!(!second.created);
    assert_eq!(second.run.summary.id, first.run.summary.id);
    assert_eq!(second.run.summary.workflow, "wf");
    // The key belongs to a run of `wf`: another workflow must not silently
    // get that run back.
    let mut other = start_req("other-workflow");
    other.idempotency_key = Some("order-42".to_owned());
    match h.engine.start_run(other).await {
        Err(EngineError::IdempotencyConflict {
            key,
            run_id,
            workflow,
        }) => {
            assert_eq!(key, "order-42");
            assert_eq!(run_id, first.run.summary.id);
            assert_eq!(workflow, "wf");
        }
        other => panic!("expected an idempotency conflict, got {other:?}"),
    }
    assert_eq!(h.metrics().runs_created.get(), 1);
}

#[tokio::test]
async fn schedule_occurrence_whose_key_is_taken_is_skipped() {
    let h = manual().await;
    h.upsert("s", "* * * * *", |_| {}).await.expect("create");
    let first_fire = t0() + 30_000;
    let mut req = start_req("something-else");
    req.idempotency_key = Some(format!("schedule:s:{first_fire}"));
    h.engine.start_run(req).await.expect("squat the key");
    h.advance(30_000);
    h.tick().await;
    assert_eq!(h.metrics().schedule_skips.get(), 1);
    let s = h.engine.get_schedule("s").await.expect("get");
    assert_eq!(ms(&s.next_fire_at), Some(first_fire + MINUTE));
    // The next occurrence fires normally.
    h.advance(MINUTE);
    h.tick().await;
    assert_eq!(h.runs_of_schedule("s").await.len(), 1);
}

#[tokio::test]
async fn start_run_honours_delay_start_at_and_timeout() {
    let h = manual().await;
    let mut delayed = start_req("wf");
    delayed.delay_ms = Some(5_000);
    delayed.timeout_ms = Some(1_000);
    let delayed = h.engine.start_run(delayed).await.expect("delayed").run;
    assert_eq!(ms(&delayed.summary.wake_at), Some(t0() + 5_000));
    assert_eq!(ms(&delayed.summary.deadline_at), Some(t0() + 6_000));
    assert_eq!(delayed.summary.timeout_ms, Some(1_000));

    let mut past = start_req("wf");
    past.start_at = Utc.timestamp_millis_opt(t0() - DAY).single();
    let past = h.engine.start_run(past).await.expect("past").run;
    assert_eq!(ms(&past.summary.wake_at), Some(t0()));

    let mut future = start_req("wf");
    future.start_at = Utc.timestamp_millis_opt(t0() + 10_000).single();
    let future = h.engine.start_run(future).await.expect("future").run;
    assert_eq!(ms(&future.summary.wake_at), Some(t0() + 10_000));

    // Only the run due now is claimable.
    let tasks = h.poll(&["wf"], 10).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run.summary.id, past.summary.id);
    h.advance(5_000);
    let tasks = h.poll(&["wf"], 10).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run.summary.id, delayed.summary.id);
    h.advance(5_000);
    assert_eq!(
        h.poll(&["wf"], 10).await[0].run.summary.id,
        future.summary.id
    );
}

#[tokio::test]
async fn start_run_validation() {
    let h = manual().await;
    let invalid = |f: fn(&mut StartRunRequest)| {
        let mut req = start_req("wf");
        f(&mut req);
        req
    };
    let cases = [
        invalid(|r| r.workflow = String::new()),
        invalid(|r| r.workflow = "a".repeat(257)),
        invalid(|r| r.workflow = "bad\u{0}name".to_owned()),
        invalid(|r| r.queue = Some(String::new())),
        invalid(|r| r.idempotency_key = Some(String::new())),
        invalid(|r| r.idempotency_key = Some("k".repeat(513))),
        invalid(|r| r.delay_ms = Some(-1)),
        invalid(|r| r.timeout_ms = Some(0)),
        invalid(|r| r.timeout_ms = Some(-5)),
        invalid(|r| {
            r.delay_ms = Some(1);
            r.start_at = Some(Utc::now());
        }),
        invalid(|r| r.delay_ms = Some(i64::MAX)),
    ];
    for req in cases {
        let desc = format!("{req:?}");
        assert_eq!(
            code(h.engine.start_run(req).await),
            ErrorCode::InvalidRequest,
            "{desc}"
        );
    }
    assert_eq!(h.metrics().runs_created.get(), 0);
}

// ----- polling ------------------------------------------------------------------

#[tokio::test]
async fn poll_claims_in_order_and_honours_limits() {
    let h = manual().await;
    let a1 = h.start("a").await;
    let a2 = h.start("a").await;
    let b1 = h.start("b").await;
    h.start("c").await;
    let mut other_queue = start_req("a");
    other_queue.queue = Some("other".to_owned());
    h.engine.start_run(other_queue).await.expect("start");

    // Fair dispatch: once a1 is picked, `b` has fewer runs (running or
    // picked) than `a`.
    let tasks = h.poll(&["a", "b"], 10).await;
    let ids: Vec<_> = tasks.iter().map(|t| t.run.summary.id.clone()).collect();
    assert_eq!(
        ids,
        vec![a1.summary.id.clone(), b1.summary.id, a2.summary.id]
    );
    let task = &tasks[0];
    assert_eq!(task.run.summary.status, RunStatus::Running);
    assert_eq!(task.run.summary.attempt, 1);
    assert_eq!(task.run.summary.worker_id.as_deref(), Some("worker-1"));
    assert_eq!(task.run.summary.wake_at, None);
    assert_eq!(ms(&task.run.summary.started_at), Some(t0()));
    assert_eq!(task.lease_expires_at.timestamp_millis(), t0() + 30_000);
    assert_eq!(task.server_time.timestamp_millis(), t0());
    assert!(task.steps.is_empty());
    assert_eq!(
        h.events(&a1.summary.id).await,
        vec![RunEventType::RunCreated, RunEventType::RunStarted]
    );
    assert_eq!(h.metrics().runs_leased.get(), 3);
    assert!(h.poll(&["a", "b"], 10).await.is_empty());

    // Per-workflow limits.
    let a3 = h.start("a").await;
    h.start("a").await;
    let b2 = h.start("b").await;
    let mut req = poll_req(&["a", "b"], 10, 0);
    req.workflows[0].max_tasks = Some(1);
    let tasks = h.engine.poll(req).await.expect("poll").tasks;
    let ids: Vec<_> = tasks.iter().map(|t| t.run.summary.id.clone()).collect();
    // `b` goes first: one running run against two of `a`.
    assert_eq!(ids, vec![b2.summary.id, a3.summary.id]);

    // Earlier wake_at wins over creation order.
    let mut later = start_req("d");
    later.delay_ms = Some(100);
    let later = h.engine.start_run(later).await.expect("start").run;
    h.advance(1);
    let sooner = h.start("d").await;
    h.advance(200);
    assert_eq!(h.poll(&["d"], 1).await[0].run.summary.id, sooner.summary.id);
    assert_eq!(h.poll(&["d"], 1).await[0].run.summary.id, later.summary.id);

    // Queues are separate.
    let mut req = poll_req(&["a"], 10, 0);
    req.queue = Some("other".to_owned());
    assert_eq!(h.engine.poll(req).await.expect("poll").tasks.len(), 1);
}

fn ids_of_tasks(tasks: &[Task]) -> Vec<&str> {
    tasks.iter().map(|t| t.run.summary.id.as_str()).collect()
}

/// A backlog of one workflow does not hold up another one on the same
/// queue: the workflow with the fewest running (and already picked) runs
/// goes first, oldest first within a workflow; `--dispatch-order fifo`
/// restores the global `(wake_at, id)` order.
#[tokio::test]
async fn fair_dispatch_prefers_the_least_busy_workflow() {
    for order in [DispatchOrder::Fair, DispatchOrder::Fifo] {
        let h = manual_with(|c| c.dispatch_order = order).await;
        let mut backlog = Vec::new();
        for _ in 0..6 {
            backlog.push(h.start("bulk").await.summary.id);
            h.advance(1);
        }
        let late = [h.start("urgent").await.summary.id, {
            h.advance(1);
            h.start("urgent").await.summary.id
        }];
        // Three of the backlog are already running.
        let running = h.poll(&["bulk"], 3).await;
        assert_eq!(ids_of_tasks(&running), backlog[..3]);

        let tasks = h.poll(&["bulk", "urgent"], 3).await;
        let expected = match order {
            // urgent: 0 running, then 1 picked; bulk: 3 running.
            DispatchOrder::Fair => [&late[0], &late[1], &backlog[3]],
            DispatchOrder::Fifo => [&backlog[3], &backlog[4], &backlog[5]],
        };
        assert_eq!(ids_of_tasks(&tasks), expected, "{order:?}");

        // A workflow that is ready alone gets every slot, oldest first.
        let rest = h.poll(&["bulk", "urgent"], 10).await;
        let expected = match order {
            DispatchOrder::Fair => [&backlog[4], &backlog[5]],
            DispatchOrder::Fifo => [&late[0], &late[1]],
        };
        assert_eq!(ids_of_tasks(&rest), expected, "{order:?}");
    }

    // Equal loads: the older run first, and the loads grow as runs are
    // picked (a, b, a, b, …).
    let h = manual().await;
    let mut a = Vec::new();
    let mut b = Vec::new();
    for _ in 0..3 {
        a.push(h.start("a").await.summary.id);
        h.advance(1);
    }
    for _ in 0..3 {
        b.push(h.start("b").await.summary.id);
        h.advance(1);
    }
    let tasks = h.poll(&["b", "a"], 5).await;
    assert_eq!(ids_of_tasks(&tasks), [&a[0], &b[0], &a[1], &b[1], &a[2]]);
}

#[tokio::test]
async fn poll_validation() {
    let h = manual().await;
    let modified = |f: fn(&mut PollRequest)| {
        let mut req = poll_req(&["a"], 1, 0);
        f(&mut req);
        req
    };
    let cases = vec![
        poll_req(&[], 1, 0),
        poll_req(&["a", "a"], 1, 0),
        poll_req(&["a"], 0, 0),
        poll_req(&["a"], 101, 0),
        poll_req(&["a"], 1, 60_001),
        poll_req(&[""], 1, 0),
        modified(|r| r.lease_ms = Some(999)),
        modified(|r| r.lease_ms = Some(3_600_001)),
        modified(|r| r.worker_id = String::new()),
        modified(|r| r.workflows[0].max_tasks = Some(0)),
    ];
    for req in cases {
        let desc = format!("{req:?}");
        assert_eq!(
            code(h.engine.poll(req).await),
            ErrorCode::InvalidRequest,
            "{desc}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_poll_is_woken_by_a_new_run() {
    let h = system().await;
    let engine = h.engine.clone();
    let poller = tokio::spawn(async move { engine.poll(poll_req(&["wf"], 1, 10_000)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.engine.gauges().await.expect("gauges").poll_waiters, 1);
    let started = std::time::Instant::now();
    let run = h.start("wf").await;
    let tasks = tokio::time::timeout(Duration::from_secs(5), poller)
        .await
        .expect("poll returned")
        .expect("join")
        .expect("poll")
        .tasks;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run.summary.id, run.summary.id);
    assert_eq!(h.engine.gauges().await.expect("gauges").poll_waiters, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_long_polls_do_not_occupy_the_writer() {
    let h = system().await;
    let pollers: Vec<_> = (0..8)
        .map(|_| {
            let engine = h.engine.clone();
            tokio::spawn(async move { engine.poll(poll_req(&["a"], 1, 3_000)).await })
        })
        .collect();
    for _ in 0..100 {
        if h.engine.gauges().await.expect("gauges").poll_waiters == 8 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.engine.gauges().await.expect("gauges").poll_waiters, 8);
    // Runs of another workflow on the same queue wake every poller, but
    // only a read tells them there is nothing for them: the writer runs the
    // five starts and nothing else.
    let jobs = h.metrics().db_write_jobs.get();
    for _ in 0..5 {
        h.start("b").await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.metrics().db_write_jobs.get() - jobs, 5);
    // A matching run is still handed out promptly.
    let run = h.start("a").await;
    let mut claimed = Vec::new();
    for poller in pollers {
        claimed.extend(poller.await.expect("join").expect("poll").tasks);
    }
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].run.summary.id, run.summary.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_poll_is_woken_when_wake_at_arrives() {
    let h = system().await;
    let mut req = start_req("wf");
    req.delay_ms = Some(300);
    let run = h.engine.start_run(req).await.expect("start").run;
    let started = std::time::Instant::now();
    let tasks = h
        .engine
        .poll(poll_req(&["wf"], 1, 10_000))
        .await
        .expect("poll")
        .tasks;
    let waited = started.elapsed();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run.summary.id, run.summary.id);
    assert!(waited >= Duration::from_millis(250), "{waited:?}");
    assert!(waited < Duration::from_secs(3), "{waited:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_poll_times_out_empty() {
    let h = system().await;
    let started = std::time::Instant::now();
    let tasks = h
        .engine
        .poll(poll_req(&["wf"], 1, 150))
        .await
        .expect("poll")
        .tasks;
    assert!(tasks.is_empty());
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert_eq!(h.metrics().polls.get(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_polls_return_empty_on_shutdown() {
    let h = system().await;
    let engine = h.engine.clone();
    let poller = tokio::spawn(async move { engine.poll(poll_req(&["wf"], 1, 30_000)).await });
    let run = h.start("other").await;
    let engine = h.engine.clone();
    let id = run.summary.id.clone();
    let waiter = tokio::spawn(async move { engine.wait_run(&id, Duration::from_secs(30)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = std::time::Instant::now();
    h.engine.initiate_shutdown();
    h.engine.initiate_shutdown();
    let tasks = poller.await.expect("join").expect("poll").tasks;
    assert!(tasks.is_empty());
    let waited = waiter.await.expect("join").expect("wait");
    assert_eq!(waited.summary.status, RunStatus::Pending);
    assert!(started.elapsed() < Duration::from_secs(2));

    // New polls return immediately without claiming.
    h.start("wf").await;
    let tasks = h
        .engine
        .poll(poll_req(&["wf"], 1, 30_000))
        .await
        .expect("poll")
        .tasks;
    assert!(tasks.is_empty());
    assert_eq!(h.metrics().runs_leased.get(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_poll_releases_claimed_runs() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let (spec, _) = h
        .engine
        .inner
        .validate_poll(poll_req(&["wf"], 1, 0))
        .expect("valid");
    // Poll the claim once (which starts it) and drop it immediately, like a
    // request whose client disconnected.
    let since = h.engine.inner.departures.current();
    let claim = h.engine.inner.claim_detached(Arc::new(spec), since);
    let _ = tokio::time::timeout(Duration::ZERO, claim).await;

    let mut released = false;
    for _ in 0..500 {
        if h.events(&id).await.contains(&RunEventType::RunReleased) {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(released, "claimed run was not released");
    let run = h.run(&id).await;
    assert_eq!(run.summary.status, RunStatus::Pending);
    assert_eq!(run.summary.lease_expires_at, None);
    let events = h
        .engine
        .list_events(&id, ListEventsParams::default())
        .await
        .expect("events");
    let released = events
        .items
        .iter()
        .find(|e| e.event_type == RunEventType::RunReleased)
        .expect("released event");
    assert_eq!(text(&released.data), Some(r#"{"reason":"poll aborted"}"#));
    let task = h.claim("wf").await;
    assert_eq!(task.run.summary.attempt, 2);
}

/// Regression: the in-memory effects of a committed write (long-poll wake-ups,
/// metrics) used to be applied by the caller after the commit, so a caller
/// that stopped waiting (an HTTP client that disconnected) swallowed them and
/// a long-poll slept through a run that was already claimable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effects_of_a_committed_write_survive_a_dropped_caller() {
    let h = system().await;
    // Keep the writer busy so that the writes below queue up behind it.
    let inner = Arc::clone(&h.engine.inner);
    let blocker = tokio::spawn(async move {
        inner
            .write(|_| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(())
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A long-poll whose first claim is queued before the start below.
    let engine = h.engine.clone();
    let poller = tokio::spawn(async move { engine.poll(poll_req(&["wf"], 1, 10_000)).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    // The caller gives up while its write is still queued; the write commits.
    let started = std::time::Instant::now();
    let dropped = tokio::time::timeout(
        Duration::from_millis(50),
        h.engine.start_run(start_req("wf")),
    )
    .await;
    assert!(dropped.is_err(), "the start must still be queued");
    blocker.await.expect("join").expect("blocker");

    let tasks = tokio::time::timeout(Duration::from_secs(5), poller)
        .await
        .expect("the long-poll was not woken by the committed start")
        .expect("join")
        .expect("poll")
        .tasks;
    assert_eq!(tasks.len(), 1);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(h.metrics().runs_created.get(), 1);
}

// ----- leases -----------------------------------------------------------------

#[tokio::test]
async fn lease_checks_and_extension() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;

    let mut wrong = h.claim_like(&task, "not-the-lease");
    assert_eq!(
        code(h.complete_step(&wrong, "a", "1").await),
        ErrorCode::LeaseLost
    );
    wrong.run.summary.id = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".to_owned();
    assert_eq!(
        code(h.complete_step(&wrong, "a", "1").await),
        ErrorCode::NotFound
    );

    // A successful call extends the lease to now + lease_ms.
    h.advance(20_000);
    h.complete_step(&task, "a", "1")
        .await
        .expect("complete step");
    assert_eq!(
        ms(&h.run(&id).await.summary.lease_expires_at),
        Some(t0() + 20_000 + 30_000)
    );

    // An expired but not yet reaped lease is still valid.
    h.advance(40_000);
    h.complete_step(&task, "b", "2")
        .await
        .expect("late but valid");

    let hb = h
        .engine
        .heartbeat(HeartbeatRequest {
            worker_id: "worker-1".to_owned(),
            leases: vec![
                LeaseRef {
                    run_id: id.clone(),
                    lease_id: task.lease_id.clone(),
                },
                LeaseRef {
                    run_id: id.clone(),
                    lease_id: "stale".to_owned(),
                },
                LeaseRef {
                    run_id: "missing".to_owned(),
                    lease_id: "x".to_owned(),
                },
            ],
        })
        .await
        .expect("heartbeat")
        .leases;
    assert!(hb[0].ok);
    assert_eq!(ms(&hb[0].lease_expires_at), Some(t0() + 60_000 + 30_000));
    assert_eq!(hb[0].run_status, Some(RunStatus::Running));
    assert!(!hb[1].ok);
    assert_eq!(hb[1].run_status, Some(RunStatus::Running));
    assert!(!hb[2].ok);
    assert_eq!(hb[2].run_status, None);
    let workers = h.engine.list_workers().await.expect("workers").items;
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].active_leases, 3);

    h.cancel(&id, None).await.expect("cancel");
    let hb = h
        .engine
        .heartbeat(HeartbeatRequest {
            worker_id: "worker-1".to_owned(),
            leases: vec![LeaseRef {
                run_id: id.clone(),
                lease_id: task.lease_id.clone(),
            }],
        })
        .await
        .expect("heartbeat")
        .leases;
    assert!(!hb[0].ok);
    assert_eq!(hb[0].run_status, Some(RunStatus::Cancelled));
    assert_eq!(
        code(h.complete_step(&task, "c", "3").await),
        ErrorCode::LeaseLost
    );
    assert_eq!(
        code(
            h.engine
                .heartbeat(HeartbeatRequest {
                    worker_id: String::new(),
                    leases: vec![],
                })
                .await
        ),
        ErrorCode::InvalidRequest
    );
}

impl Harness {
    /// A copy of `task` carrying another lease id.
    fn claim_like(&self, task: &Task, lease_id: &str) -> Task {
        Task {
            run: Run {
                summary: task.run.summary.clone(),
                input: None,
                output: None,
            },
            lease_id: lease_id.to_owned(),
            lease_expires_at: task.lease_expires_at,
            steps: Vec::new(),
            server_time: task.server_time,
        }
    }
}

#[tokio::test]
async fn expired_leases_are_requeued() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let mut req = poll_req(&["wf"], 1, 0);
    req.lease_ms = Some(1_000);
    let task = h.engine.poll(req).await.expect("poll").tasks.remove(0);
    assert_eq!(task.lease_expires_at.timestamp_millis(), t0() + 1_000);

    h.advance(999);
    h.tick().await;
    assert_eq!(h.run(&id).await.summary.status, RunStatus::Running);

    h.advance(1);
    h.tick().await;
    let run = h.run(&id).await;
    assert_eq!(run.summary.status, RunStatus::Pending);
    assert_eq!(ms(&run.summary.wake_at), Some(h.now()));
    assert_eq!(run.summary.lease_expires_at, None);
    assert_eq!(run.summary.worker_id.as_deref(), Some("worker-1"));
    assert_eq!(
        h.events(&id).await.last(),
        Some(&RunEventType::RunLeaseExpired)
    );
    assert_eq!(h.metrics().leases_expired.get(), 1);
    assert_eq!(
        code(h.complete_step(&task, "a", "1").await),
        ErrorCode::LeaseLost
    );
    assert_eq!(run.summary.lease_expiries, 1);
    let expired = last_event(&h, &id, RunEventType::RunLeaseExpired).await;
    assert_eq!(
        expired,
        serde_json::json!({
            "worker_id": "worker-1",
            "consecutive": 1,
            "wake_at": json::rfc3339(h.now()),
        })
    );
    assert_eq!(h.claim("wf").await.run.summary.attempt, 2);
}

/// The data of the last event of type `kind` of a run.
async fn last_event(h: &Harness, run_id: &str, kind: RunEventType) -> serde_json::Value {
    let events = h
        .engine
        .list_events(run_id, ListEventsParams::default())
        .await
        .expect("events")
        .items;
    let event = events
        .iter()
        .rev()
        .find(|e| e.event_type == kind)
        .expect("event");
    serde_json::from_str(event.data.as_deref().map_or("null", RawValue::get)).expect("json")
}

/// Leases a run of `workflow` for 1 s and lets the lease expire.
async fn claim_and_crash(h: &Harness, workflow: &str) -> Task {
    let mut req = poll_req(&[workflow], 1, 0);
    req.lease_ms = Some(1_000);
    let task = h.engine.poll(req).await.expect("poll").tasks.remove(0);
    h.advance(1_000);
    h.tick().await;
    task
}

/// A run whose workers keep dying while they execute it (a poison run):
/// every lease expiry after the first delays the next claim, and at
/// `--max-lease-expiries` the run fails like any other failure (children
/// cancelled, parent step resolved).
#[tokio::test]
async fn repeated_lease_expiries_back_off_and_fail_the_run() {
    let h = manual().await;
    h.start("parent").await;
    let parent = h.claim("parent").await;
    let pid = parent.run.summary.id.clone();
    let poison = h
        .invoke(&parent, "c", "poison")
        .await
        .expect("invoke")
        .child_run_id
        .expect("child");
    h.suspend(&parent).await.expect("suspend");

    // The first claim still records a step (progress), then the worker dies.
    let mut req = poll_req(&["poison"], 1, 0);
    req.lease_ms = Some(1_000);
    let task = h.engine.poll(req).await.expect("poll").tasks.remove(0);
    let grandchild = h
        .invoke(&task, "g", "grandchild")
        .await
        .expect("invoke")
        .child_run_id
        .expect("grandchild");
    h.advance(1_000);
    h.tick().await;
    let run = h.run(&poison).await;
    assert_eq!(run.summary.status, RunStatus::Pending);
    assert_eq!(run.summary.lease_expiries, 1);
    assert_eq!(ms(&run.summary.wake_at), Some(h.now()), "first: at once");

    // Expiries 2-4: pending, claimable after 5 s, 10 s, 20 s.
    for n in 2..=4 {
        claim_and_crash(&h, "poison").await;
        let run = h.run(&poison).await;
        assert_eq!(run.summary.status, RunStatus::Pending, "expiry {n}");
        assert_eq!(run.summary.lease_expiries, n);
        let delay = timers::lease_expiry_delay_ms(n);
        assert_eq!(delay, 5_000 << (n - 2));
        assert_eq!(ms(&run.summary.wake_at), Some(h.now() + delay));
        let data = last_event(&h, &poison, RunEventType::RunLeaseExpired).await;
        assert_eq!(data["consecutive"], n);
        assert!(h.poll(&["poison"], 1).await.is_empty(), "delayed");
        h.advance(delay - 1);
        assert!(h.poll(&["poison"], 1).await.is_empty(), "delayed");
        h.advance(1);
    }

    // The fifth: failed.
    claim_and_crash(&h, "poison").await;
    let run = h.run(&poison).await;
    assert_eq!(run.summary.status, RunStatus::Failed);
    assert_eq!(run.summary.lease_expiries, 5);
    assert_eq!(run.summary.wake_at, None);
    let error = run.summary.error.expect("error");
    assert_eq!(error.name, "LeaseExpiredRepeatedly");
    assert!(error.message.contains("5 times"), "{}", error.message);
    // The last one: its step waiting for the cancelled grandchild.
    let events = h.events(&poison).await;
    assert_eq!(
        events[events.len() - 3..],
        [
            RunEventType::RunLeaseExpired,
            RunEventType::RunFailed,
            RunEventType::StepFailed
        ]
    );
    let data = last_event(&h, &poison, RunEventType::RunLeaseExpired).await;
    assert_eq!(data["consecutive"], 5);
    assert_eq!(data["wake_at"], serde_json::Value::Null);
    assert_eq!(h.metrics().leases_expired.get(), 5);
    assert_eq!(h.metrics().runs_failed.get(), 1);
    // Descendants cancelled, the parent's step failed and the parent woken.
    assert_eq!(
        h.run(&grandchild).await.summary.status,
        RunStatus::Cancelled
    );
    let step = h.step(&pid, "c").await;
    assert_eq!(step.status, StepStatus::Failed);
    assert_eq!(step.error.expect("error").name, "ChildRunFailed");
    assert_eq!(h.claim("parent").await.run.summary.id, pid);
    assert_derived_counters(&h).await;
}

/// A run failed by its lease expiries starts counting afresh when retried.
#[tokio::test]
async fn a_retried_run_starts_its_lease_expiry_count_over() {
    let h = manual_with(|c| c.max_lease_expiries = 2).await;
    let id = h.start("wf").await.summary.id;
    claim_and_crash(&h, "wf").await;
    claim_and_crash(&h, "wf").await;
    let run = h.run(&id).await;
    assert_eq!(run.summary.status, RunStatus::Failed);
    assert_eq!(run.summary.lease_expiries, 2);
    let retried = h.engine.retry_run(&id).await.expect("retry");
    assert_eq!(retried.summary.status, RunStatus::Pending);
    assert_eq!(retried.summary.lease_expiries, 0);
    claim_and_crash(&h, "wf").await;
    let run = h.run(&id).await;
    assert_eq!(run.summary.status, RunStatus::Pending);
    assert_eq!(ms(&run.summary.wake_at), Some(h.now()));
}

/// Progress (anything a worker records but a heartbeat) starts the count
/// over; heartbeats do not.
#[tokio::test]
async fn progress_resets_the_lease_expiry_count() {
    let h = manual().await;
    let id = h.start("wf").await.summary.id;
    let task = h.claim("wf").await;
    h.complete_step(&task, "a", "1").await.expect("step");
    h.advance(30_000);
    h.tick().await;
    assert_eq!(h.run(&id).await.summary.lease_expiries, 1);
    // A heartbeat is not progress.
    let task = h.claim("wf").await;
    let beat = h
        .engine
        .heartbeat(HeartbeatRequest {
            worker_id: "worker-1".to_owned(),
            leases: vec![LeaseRef {
                run_id: id.clone(),
                lease_id: task.lease_id.clone(),
            }],
        })
        .await
        .expect("heartbeat");
    assert!(beat.leases[0].ok);
    h.advance(30_000);
    h.tick().await;
    assert_eq!(h.run(&id).await.summary.lease_expiries, 2);
    h.advance(timers::lease_expiry_delay_ms(2));

    // Neither is a call that fails (its job is rolled back).
    let task = h.claim("wf").await;
    assert_eq!(
        code(h.fail_step(&task, "a", 1, None).await),
        ErrorCode::InvalidState
    );
    assert_eq!(h.run(&id).await.summary.lease_expiries, 2);
    let release = |task: &Task| {
        h.engine.release_run(
            &id,
            ReleaseRunRequest {
                lease_id: task.lease_id.clone(),
                delay_ms: None,
            },
        )
    };
    release(&task).await.expect("release");
    assert_eq!(h.run(&id).await.summary.lease_expiries, 0);

    // Every kind of progress starts the count over.
    for what in [
        "step", "fail", "sleep", "signal", "invoke", "suspend", "release", "complete",
    ] {
        claim_and_crash(&h, "wf").await;
        let n = h.run(&id).await.summary.lease_expiries;
        assert_eq!(n, 1, "{what}");
        let task = h.claim("wf").await;
        let ok = match what {
            "step" => h.complete_step(&task, what, "1").await.is_ok(),
            "fail" => h.fail_step(&task, what, 1, Some(10)).await.is_ok(),
            "sleep" => h.sleep(&task, what, 10).await.is_ok(),
            "signal" => h.wait_signal(&task, what, "go", None).await.is_ok(),
            "invoke" => h.invoke(&task, what, "child").await.is_ok(),
            // Its earliest timer (the retry) is due already.
            "suspend" => h.suspend(&task).await.is_ok(),
            "release" => release(&task).await.is_ok(),
            _ => h.complete_run(&task, "1").await.is_ok(),
        };
        assert!(ok, "{what}");
        assert_eq!(h.run(&id).await.summary.lease_expiries, 0, "{what}");
        if !matches!(what, "suspend" | "release" | "complete") {
            release(&task).await.expect("release");
        }
    }
    assert_eq!(h.run(&id).await.summary.status, RunStatus::Completed);
}

/// `--max-lease-expiries 0`: never fails, the delay stops growing at 5
/// minutes.
#[tokio::test]
async fn unlimited_lease_expiries_only_delay() {
    let h = manual_with(|c| c.max_lease_expiries = 0).await;
    let id = h.start("wf").await.summary.id;
    for n in 1..=9 {
        claim_and_crash(&h, "wf").await;
        let run = h.run(&id).await;
        assert_eq!(run.summary.status, RunStatus::Pending);
        assert_eq!(run.summary.lease_expiries, n);
        let delay = timers::lease_expiry_delay_ms(n);
        assert_eq!(ms(&run.summary.wake_at), Some(h.now() + delay), "{n}");
        h.advance(delay);
    }
    assert_eq!(timers::lease_expiry_delay_ms(8), 300_000);
    assert_eq!(timers::lease_expiry_delay_ms(9), 300_000);
    assert_eq!(timers::lease_expiry_delay_ms(60), 300_000);
}

/// A poll of `workflows` by worker `worker_id` (up to 10 tasks, a 1 s
/// lease).
async fn lease_briefly(h: &Harness, worker_id: &str, workflows: &[&str]) -> Vec<Task> {
    let mut req = poll_req(workflows, 10, 0);
    req.worker_id = worker_id.to_owned();
    req.lease_ms = Some(1_000);
    h.engine.poll(req).await.expect("poll").tasks
}

/// A poison run kills every worker process that executes it; another run
/// shares the process at the first crashes. The processes claimed both
/// together each time, so both reached `--max-lease-expiries` in the same
/// round. Once both are suspects (after the second crash; the first when
/// the limit is 2), the server hands them to a worker one at a time: the
/// other run gets a process of its own, completes, and never reaches the
/// limit, while the poison run does.
#[tokio::test]
async fn a_run_held_along_with_a_poison_run_does_not_reach_the_limit() {
    assert_eq!(worker::suspect_after(0), 2);
    assert_eq!(worker::suspect_after(5), 2);
    assert_eq!(worker::suspect_after(3), 2);
    assert_eq!(worker::suspect_after(2), 1);
    assert_eq!(worker::suspect_after(1), 1);
    for max in [5_i64, 3, 2] {
        let h = manual_with(|c| c.max_lease_expiries = max as u32).await;
        let innocent = h.start("innocent").await.summary.id;
        let poison = h.start("poison").await.summary.id;
        let mut crashes_together = 0;
        let mut highest = 0;
        for process in 1.. {
            assert!(process < 200, "max {max}: no end");
            let tasks =
                lease_briefly(&h, &format!("process-{process}"), &["innocent", "poison"]).await;
            let leased = ids_of_tasks(&tasks);
            if leased.contains(&poison.as_str()) {
                // The poison run kills the process: its leases expire.
                if leased.contains(&innocent.as_str()) {
                    crashes_together += 1;
                }
                h.advance(1_000);
                h.tick().await;
            } else if let Some(task) = tasks.iter().find(|t| t.run.summary.id == innocent) {
                h.complete_step(task, "a", "1").await.expect("step");
                h.complete_run(task, "1").await.expect("complete");
            } else {
                // Nothing claimable before the delayed next claim.
                h.advance(1_000);
                h.tick().await;
            }
            highest = highest.max(h.run(&innocent).await.summary.lease_expiries);
            if h.run(&poison).await.summary.status.is_terminal() {
                break;
            }
        }
        let run = h.run(&poison).await;
        assert_eq!(run.summary.status, RunStatus::Failed, "max {max}");
        assert_eq!(run.summary.lease_expiries, max, "max {max}");
        assert_eq!(
            run.summary.error.expect("error").name,
            "LeaseExpiredRepeatedly"
        );
        let suspect_after = worker::suspect_after(max);
        assert_eq!(crashes_together, suspect_after, "max {max}");
        assert_eq!(highest, suspect_after, "max {max}");
        // The other run completes (at the latest once the poison run is gone).
        if h.run(&innocent).await.summary.status != RunStatus::Completed {
            let task = h.claim("innocent").await;
            h.complete_run(&task, "1").await.expect("complete");
        }
        assert_eq!(h.run(&innocent).await.summary.lease_expiries, 0);
        assert_derived_counters(&h).await;
    }
}

/// A poll hands out at most one suspect, and none to a worker that holds
/// one; other runs go out as usual. Progress of the held suspect wakes
/// the worker's long-poll, which may then take the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_gets_one_suspect_at_a_time() {
    let h = manual().await;
    let a = h.start("wf").await.summary.id;
    let b = h.start("wf").await.summary.id;
    // Held together at two crashes in a row: both are suspects.
    for process in ["process-1", "process-2"] {
        assert_eq!(lease_briefly(&h, process, &["wf"]).await.len(), 2);
        h.advance(1_000);
        h.tick().await;
    }
    for id in [&a, &b] {
        assert_eq!(h.run(id).await.summary.lease_expiries, 2);
    }
    h.advance(timers::lease_expiry_delay_ms(2));
    let fresh = h.start("wf").await.summary.id;
    // A worker that stays alive (a long lease).
    let steady = |wait_ms| {
        let mut req = poll_req(&["wf"], 10, wait_ms);
        req.worker_id = "steady".to_owned();
        req.lease_ms = Some(600_000);
        req
    };

    // One suspect (the first in claim order) and the fresh run.
    let tasks = h.engine.poll(steady(0)).await.expect("poll").tasks;
    assert_eq!(tasks.len(), 2, "{:?}", ids_of_tasks(&tasks));
    assert!(ids_of_tasks(&tasks).contains(&fresh.as_str()));
    let held = tasks
        .iter()
        .find(|t| t.run.summary.id != fresh)
        .expect("a suspect");
    let other = if held.run.summary.id == a { &b } else { &a };
    // Not the other one to the same worker while it holds a suspect, but
    // new runs ...
    let newer = h.start("wf").await.summary.id;
    let tasks = h.engine.poll(steady(0)).await.expect("poll").tasks;
    assert_eq!(ids_of_tasks(&tasks), [newer.as_str()]);
    assert!(
        h.engine
            .poll(steady(0))
            .await
            .expect("poll")
            .tasks
            .is_empty()
    );
    // ... and the other one to another worker, which dies too.
    assert_eq!(
        ids_of_tasks(&lease_briefly(&h, "process-3", &["wf"]).await),
        [other.as_str()]
    );
    h.advance(1_000);
    h.tick().await;
    assert_eq!(h.run(other).await.summary.lease_expiries, 3);
    h.advance(timers::lease_expiry_delay_ms(3));

    // The steady worker waits; the step its suspect records wakes it up.
    let engine = h.engine.clone();
    let poller = tokio::spawn(async move { engine.poll(steady(5_000)).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!poller.is_finished());
    let started = std::time::Instant::now();
    h.complete_step(held, "a", "1").await.expect("step");
    let tasks = tokio::time::timeout(Duration::from_secs(5), poller)
        .await
        .expect("poll returned")
        .expect("join")
        .expect("poll")
        .tasks;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(ids_of_tasks(&tasks), [other.as_str()]);
    assert_eq!(h.run(&held.run.summary.id).await.summary.lease_expiries, 0);
}

/// Leases that ran out while the server was down are extended by their
/// lease duration when it starts again, before the first timer pass: a live
/// worker reconnects and keeps its run. `lease_grace: false` expires them
/// at once, as before.
#[tokio::test]
async fn leases_get_a_grace_period_when_the_engine_opens() {
    for grace in [true, false] {
        let h = manual_with(|c| c.lease_grace = grace).await;
        let short = h.start("short").await.summary.id;
        let long = h.start("long").await.summary.id;
        let mut req = poll_req(&["short"], 1, 0);
        req.lease_ms = Some(2_000);
        let task = h.engine.poll(req).await.expect("poll").tasks.remove(0);
        let mut req = poll_req(&["long"], 1, 0);
        req.lease_ms = Some(600_000);
        h.engine.poll(req).await.expect("poll");
        h.engine.shutdown().await;
        // Down for a minute: the short lease ran out, the long one did not.
        h.clock.advance(60_000);
        let restarted = t0() + 60_000;
        let h = open_configured(h.dir, h.clock, |c| c.lease_grace = grace).await;
        h.tick().await;
        let run = h.run(&short).await;
        let long = h.run(&long).await;
        // Extended as a heartbeat would: to at least now + lease_ms.
        let expected = if grace { restarted } else { t0() };
        assert_eq!(ms(&long.summary.lease_expires_at), Some(expected + 600_000));
        if !grace {
            assert_eq!(run.summary.status, RunStatus::Pending);
            assert_eq!(run.summary.lease_expiries, 1);
            continue;
        }
        assert_eq!(run.summary.status, RunStatus::Running);
        assert_eq!(ms(&run.summary.lease_expires_at), Some(restarted + 2_000));
        // The worker's next heartbeat keeps it.
        h.advance(1_000);
        let beat = h
            .engine
            .heartbeat(HeartbeatRequest {
                worker_id: "worker-1".to_owned(),
                leases: vec![LeaseRef {
                    run_id: short.clone(),
                    lease_id: task.lease_id.clone(),
                }],
            })
            .await
            .expect("heartbeat");
        assert!(beat.leases[0].ok);
        h.complete_step(&task, "a", "1").await.expect("step");
        // A worker that is really gone loses the run one lease later.
        h.advance(2_000);
        h.tick().await;
        let run = h.run(&short).await;
        assert_eq!(run.summary.status, RunStatus::Pending);
        assert_eq!(run.summary.lease_expiries, 1);
    }
}

/// Leases a run of `wf` for `lease_ms` and runs a timer pass, as the loop
/// does right after a claim. Returns the run id, the loop state and when
/// the next pass is due.
async fn leased_before_a_pass(h: &Harness, lease_ms: u64) -> (String, TimerState, i64) {
    let id = h.start("wf").await.summary.id;
    let mut req = poll_req(&["wf"], 1, 0);
    req.lease_ms = Some(lease_ms);
    h.engine.poll(req).await.expect("poll");
    let mut state = TimerState::new(h.now());
    let next = h
        .engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    assert_eq!(next, h.now() + lease_ms as i64, "due at the lease expiry");
    (id, state, next)
}

/// A timer pass that starts much later than planned (the server or the
/// machine was frozen, so no heartbeat got through) extends the leases
/// instead of expiring them; an ordinary pass expires them. Measured
/// before with a 5 s threshold: a 7 s freeze with 2.7 s of a 3 s lease
/// left went unnoticed, and the running step was thrown away.
#[tokio::test]
async fn a_late_timer_pass_extends_leases_before_expiring_them() {
    for grace in [true, false] {
        let h = manual_with(|c| c.lease_grace = grace).await;
        let (id, mut state, next) = leased_before_a_pass(&h, 3_000).await;
        state.sleeping_until(next);
        // Frozen for 7 s: the pass starts 4 s late.
        h.advance(7_000);
        h.engine
            .inner
            .run_timers(&mut state)
            .await
            .expect("timer pass");
        let run = h.run(&id).await;
        if grace {
            assert_eq!(run.summary.status, RunStatus::Running);
            assert_eq!(ms(&run.summary.lease_expires_at), Some(h.now() + 3_000));
        } else {
            assert_eq!(run.summary.status, RunStatus::Pending);
            continue;
        }
        // On time (within the stall threshold of 1 s): expired.
        state.sleeping_until(h.now() + 3_000);
        h.advance(3_000 + 1_000);
        h.engine
            .inner
            .run_timers(&mut state)
            .await
            .expect("timer pass");
        assert_eq!(h.run(&id).await.summary.status, RunStatus::Pending);
    }
}

/// Between two passes the loop looks at the clock every second, so a freeze
/// is noticed however it falls between them: not only when it overshoots
/// the next pass by more than the threshold. Measured before (a pass
/// checked against a 5 s threshold): a 30 s freeze with 27 s of the default
/// 30 s lease left, and a 7 s freeze with 2.7 s of a 3 s lease left,
/// expired the leases of live workers. The last case overshoots the lease
/// by only 0.5 s, less than the threshold itself.
#[tokio::test]
async fn the_timer_loop_notices_a_stall_between_two_passes() {
    // (lease, when the freeze starts after the claim, how long it lasts)
    for (lease, frozen_at, freeze) in [
        (30_000, 3_000, 30_000),
        (3_000, 300, 7_000),
        (3_000, 100, 3_400),
    ] {
        let h = manual().await;
        let (id, mut state, next) = leased_before_a_pass(&h, lease).await;
        let lease = lease as i64;
        // Asleep, in slices of at most a second, until the freeze begins.
        let mut elapsed = 0;
        let woken_at = loop {
            let delay = state.next_sleep(h.now(), next).expect("not due yet");
            assert!(delay <= 1_000);
            if elapsed + delay > frozen_at {
                // Frozen in the middle of this slice.
                break frozen_at + freeze;
            }
            h.advance(delay);
            elapsed += delay;
        };
        h.advance(woken_at - elapsed);
        assert_eq!(
            state.next_sleep(h.now(), next),
            None,
            "a stall: the pass runs at once"
        );
        h.engine
            .inner
            .run_timers(&mut state)
            .await
            .expect("timer pass");
        let run = h.run(&id).await;
        assert_eq!(run.summary.status, RunStatus::Running, "{lease} {freeze}");
        assert_eq!(ms(&run.summary.lease_expires_at), Some(h.now() + lease));
    }

    // Without a freeze the loop sleeps until the lease expiry, which it
    // then reclaims.
    let h = manual().await;
    let (id, mut state, next) = leased_before_a_pass(&h, 3_000).await;
    while let Some(delay) = state.next_sleep(h.now(), next) {
        h.advance(delay);
    }
    assert_eq!(h.now(), next);
    h.engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    assert_eq!(h.run(&id).await.summary.status, RunStatus::Pending);
}

// ----- steps ------------------------------------------------------------------

#[tokio::test]
async fn complete_step_is_idempotent_and_detects_kind_conflicts() {
    let h = manual().await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let first = h
        .complete_step(&task, "fetch", r#"{"v":1}"#)
        .await
        .expect("first");
    assert_eq!(first.kind, StepKind::Run);
    assert_eq!(first.status, StepStatus::Completed);
    assert_eq!(first.attempts, 1);
    assert_eq!(text(&first.output), Some(r#"{"v":1}"#));
    assert_eq!(ms(&first.completed_at), Some(t0()));

    let second = h
        .complete_step(&task, "fetch", r#"{"v":2}"#)
        .await
        .expect("second");
    assert_eq!(text(&second.output), Some(r#"{"v":1}"#), "first write wins");
    assert_eq!(h.metrics().steps_completed.get(), 1);

    assert_eq!(
        code(h.sleep(&task, "fetch", 10).await),
        ErrorCode::StepConflict
    );
    h.sleep(&task, "nap", 10_000).await.expect("sleep");
    assert_eq!(
        code(h.complete_step(&task, "nap", "1").await),
        ErrorCode::StepConflict
    );
    assert_eq!(
        code(h.wait_signal(&task, "nap", "s", None).await),
        ErrorCode::StepConflict
    );
    assert_eq!(
        code(h.invoke(&task, "nap", "child").await),
        ErrorCode::StepConflict
    );
    assert_eq!(
        code(h.complete_step(&task, "", "1").await),
        ErrorCode::InvalidRequest
    );
    let steps = h
        .engine
        .list_steps(&task.run.summary.id)
        .await
        .expect("steps")
        .items;
    assert_eq!(
        steps.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
        vec!["fetch", "nap"]
    );
}

#[tokio::test]
async fn fail_step_retries_durably() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;

    let step = h
        .fail_step(&task, "call", 1, Some(5_000))
        .await
        .expect("fail");
    assert_eq!(step.status, StepStatus::Retrying);
    assert_eq!(step.attempts, 1);
    assert_eq!(ms(&step.wake_at), Some(t0() + 5_000));
    assert_eq!(
        step.error.as_ref().map(|e| e.message.as_str()),
        Some("boom")
    );
    let duplicate = h
        .fail_step(&task, "call", 1, Some(9_000))
        .await
        .expect("dup");
    assert_eq!(
        ms(&duplicate.wake_at),
        Some(t0() + 5_000),
        "duplicate report ignored"
    );
    assert_eq!(h.metrics().steps_retried.get(), 1);

    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(suspended.status, RunStatus::Suspended);
    assert_eq!(ms(&suspended.wake_at), Some(t0() + 5_000));
    assert_eq!(suspended.lease_expires_at, None);
    assert!(h.poll(&["wf"], 1).await.is_empty());

    h.advance(5_000);
    let task = h.claim("wf").await;
    assert_eq!(task.run.summary.attempt, 2);
    assert_eq!(task.steps[0].status, StepStatus::Retrying);
    let done = h
        .complete_step(&task, "call", "42")
        .await
        .expect("complete");
    assert_eq!(done.status, StepStatus::Completed);
    assert_eq!(done.attempts, 2);
    assert!(done.error.is_none());
    assert_eq!(done.wake_at, None);
    assert_eq!(
        code(h.fail_step(&task, "call", 3, None).await),
        ErrorCode::InvalidState
    );

    let failed = h
        .fail_step(&task, "fatal", 1, None)
        .await
        .expect("fail permanently");
    assert_eq!(failed.status, StepStatus::Failed);
    assert!(failed.completed_at.is_some());
    let again = h
        .fail_step(&task, "fatal", 1, None)
        .await
        .expect("re-sent report");
    assert_eq!(again.updated_at, failed.updated_at);
    assert_eq!(
        code(h.fail_step(&task, "fatal", 2, None).await),
        ErrorCode::InvalidState
    );
    assert_eq!(
        code(h.complete_step(&task, "fatal", "1").await),
        ErrorCode::InvalidState
    );
    assert_eq!(
        code(h.fail_step(&task, "x", 0, None).await),
        ErrorCode::InvalidRequest
    );
    h.sleep(&task, "nap", 10).await.expect("sleep");
    assert_eq!(
        code(h.fail_step(&task, "nap", 1, None).await),
        ErrorCode::StepConflict
    );
    assert_eq!(h.metrics().steps_failed.get(), 1);

    let events = h.events(&id).await;
    assert!(events.contains(&RunEventType::StepRetryScheduled));
    assert!(events.contains(&RunEventType::StepFailed));
    assert!(events.contains(&RunEventType::RunSuspended));
}

#[tokio::test]
async fn sleep_steps() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;

    let zero = h.sleep(&task, "zero", 0).await.expect("zero");
    assert_eq!(zero.status, StepStatus::Completed);
    assert_eq!(zero.kind, StepKind::Sleep);
    let past = h
        .engine
        .sleep_step(
            &id,
            SleepStepRequest {
                lease_id: task.lease_id.clone(),
                key: "past".to_owned(),
                duration_ms: None,
                until: Utc.timestamp_millis_opt(t0() - 1_000).single(),
            },
        )
        .await
        .expect("past");
    assert_eq!(past.status, StepStatus::Completed);

    let nap = h.sleep(&task, "nap", 10_000).await.expect("nap");
    assert_eq!(nap.status, StepStatus::Waiting);
    assert_eq!(ms(&nap.wake_at), Some(t0() + 10_000));
    let again = h.sleep(&task, "nap", 99_000).await.expect("idempotent");
    assert_eq!(ms(&again.wake_at), Some(t0() + 10_000));

    for (duration_ms, until) in [(None, None), (Some(1), Some(Utc::now()))] {
        let res = h
            .engine
            .sleep_step(
                &id,
                SleepStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: "bad".to_owned(),
                    duration_ms,
                    until,
                },
            )
            .await;
        assert_eq!(code(res), ErrorCode::InvalidRequest);
    }

    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(ms(&suspended.wake_at), Some(t0() + 10_000));
    h.advance(9_999);
    assert!(h.poll(&["wf"], 1).await.is_empty());
    h.advance(1);
    let task = h.claim("wf").await;
    let nap = task.steps.iter().find(|s| s.key == "nap").expect("nap");
    assert_eq!(nap.status, StepStatus::Completed);
    assert_eq!(ms(&nap.completed_at), Some(t0() + 10_000));
    assert_eq!(
        h.events(&id).await,
        vec![
            RunEventType::RunCreated,
            RunEventType::RunStarted,
            RunEventType::StepCompleted,
            RunEventType::StepCompleted,
            RunEventType::StepSleeping,
            RunEventType::RunSuspended,
            RunEventType::RunStarted,
            RunEventType::StepCompleted,
        ]
    );
}

// ----- signals ----------------------------------------------------------------

#[tokio::test]
async fn buffered_signal_is_consumed_by_wait_signal_step() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let sent = h
        .signal(&id, "go", r#"{"a":1}"#, None)
        .await
        .expect("signal");
    assert_eq!(sent.delivered_to_step, None);
    assert!(!sent.duplicate);
    let second = h
        .signal(&id, "go", r#"{"a":2}"#, None)
        .await
        .expect("signal");
    assert!(second.signal_id > sent.signal_id);

    let task = h.claim("wf").await;
    let step = h.wait_signal(&task, "w1", "go", None).await.expect("wait");
    assert_eq!(step.status, StepStatus::Completed);
    assert_eq!(step.kind, StepKind::Signal);
    assert_eq!(step.signal.as_deref(), Some("go"));
    assert_eq!(text(&step.output), Some(r#"{"a":1}"#), "oldest first");
    let step = h.wait_signal(&task, "w2", "go", None).await.expect("wait");
    assert_eq!(text(&step.output), Some(r#"{"a":2}"#));
    let step = h.wait_signal(&task, "w3", "go", None).await.expect("wait");
    assert_eq!(step.status, StepStatus::Waiting);
    assert_eq!(step.wake_at, None);
    assert_eq!(h.metrics().signals_received.get(), 2);
}

#[tokio::test]
async fn signal_is_delivered_to_a_waiting_step_and_wakes_the_run() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;
    h.wait_signal(&task, "approval", "approve", None)
        .await
        .expect("wait");
    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(suspended.wake_at, None, "waits for the signal only");
    h.advance(DAY);
    assert!(h.poll(&["wf"], 1).await.is_empty());

    let sent = h
        .signal(&id, "approve", r#"{"ok":true}"#, None)
        .await
        .expect("signal");
    assert_eq!(sent.delivered_to_step.as_deref(), Some("approval"));
    let run = h.run(&id).await;
    assert_eq!(run.summary.status, RunStatus::Suspended);
    assert_eq!(ms(&run.summary.wake_at), Some(h.now()));
    let task = h.claim("wf").await;
    assert_eq!(task.steps[0].status, StepStatus::Completed);
    assert_eq!(text(&task.steps[0].output), Some(r#"{"ok":true}"#));
    let events = h.events(&id).await;
    assert!(events.contains(&RunEventType::SignalReceived));
    assert!(events.contains(&RunEventType::StepWaitingSignal));
}

#[tokio::test]
async fn signal_while_running_sets_wake_pending() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;
    h.wait_signal(&task, "w", "x", None).await.expect("wait");
    let sent = h.signal(&id, "x", "1", None).await.expect("signal");
    assert_eq!(sent.delivered_to_step.as_deref(), Some("w"));
    assert_eq!(h.run(&id).await.summary.status, RunStatus::Running);
    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(ms(&suspended.wake_at), Some(h.now()), "wakes immediately");
    assert_eq!(h.claim("wf").await.run.summary.attempt, 2);
}

#[tokio::test]
async fn signal_wait_times_out_at_claim() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;
    let step = h
        .wait_signal(&task, "w", "x", Some(1_000))
        .await
        .expect("wait");
    assert_eq!(ms(&step.wake_at), Some(t0() + 1_000));
    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(ms(&suspended.wake_at), Some(t0() + 1_000));
    h.advance(1_000);
    // The timeout passed: the signal is buffered instead of delivered.
    let sent = h.signal(&id, "x", "1", None).await.expect("signal");
    assert_eq!(sent.delivered_to_step, None);
    let task = h.claim("wf").await;
    assert_eq!(task.steps[0].status, StepStatus::TimedOut);
    assert!(task.steps[0].output.is_none());
    assert!(h.events(&id).await.contains(&RunEventType::StepTimedOut));
}

#[tokio::test]
async fn signal_idempotency_and_errors() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let first = h.signal(&id, "s", "1", Some("k1")).await.expect("first");
    let again = h.signal(&id, "s", "2", Some("k1")).await.expect("again");
    assert!(again.duplicate);
    assert_eq!(again.signal_id, first.signal_id);
    assert_eq!(h.metrics().signals_received.get(), 1);
    assert_eq!(
        code(h.signal(&id, "", "1", None).await),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(h.signal("missing", "s", "1", None).await),
        ErrorCode::NotFound
    );
    h.cancel(&id, None).await.expect("cancel");
    assert_eq!(
        code(h.signal(&id, "s", "1", None).await),
        ErrorCode::InvalidState
    );
    // The key identifies the signal: reused for another name it is a
    // conflict (nothing is stored), not a duplicate.
    let err = h
        .signal(&id, "other", "1", Some("k1"))
        .await
        .expect_err("another signal under the same key");
    assert_eq!(err.code(), ErrorCode::IdempotencyConflict);
    let message = err.to_string();
    assert!(
        message.contains("\"k1\"") && message.contains("\"s\"") && message.contains("\"other\""),
        "{message}"
    );
    assert_eq!(h.metrics().signals_received.get(), 1);
    // A key that was delivered still answers once the run is terminal.
    let late = h.signal(&id, "s", "3", Some("k1")).await.expect("retry");
    assert!(late.duplicate);
    assert_eq!(late.signal_id, first.signal_id);
    assert_eq!(
        code(h.signal(&id, "s", "1", Some("k2")).await),
        ErrorCode::InvalidState
    );
    // Also after the run finished: another name under the key conflicts.
    assert_eq!(
        code(h.signal(&id, "other", "1", Some("k1")).await),
        ErrorCode::IdempotencyConflict
    );
}

#[tokio::test]
async fn signal_retry_after_it_finished_the_run_returns_the_delivery() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;
    h.wait_signal(&task, "approval", "decision", None)
        .await
        .expect("wait");
    h.suspend(&task).await.expect("suspend");
    let sent = h
        .signal(&id, "decision", r#"{"approved":true}"#, Some("decision:1"))
        .await
        .expect("signal");
    assert_eq!(sent.delivered_to_step.as_deref(), Some("approval"));
    let task = h.claim("wf").await;
    h.complete_run(&task, "1").await.expect("complete");
    assert_eq!(h.run(&id).await.summary.status, RunStatus::Completed);

    // The client lost the first response and retries with the same key.
    let again = h
        .signal(&id, "decision", r#"{"approved":true}"#, Some("decision:1"))
        .await
        .expect("retry of a delivered signal");
    assert!(again.duplicate);
    assert_eq!(again.signal_id, sent.signal_id);
    assert_eq!(again.delivered_to_step.as_deref(), Some("approval"));
    assert_eq!(h.metrics().signals_received.get(), 1);
    let events = h.events(&id).await;
    assert_eq!(
        events.last(),
        Some(&RunEventType::RunCompleted),
        "no writes"
    );
    // Without the key (or with a new one) the finished run refuses it.
    for key in [None, Some("decision:2")] {
        assert_eq!(
            code(h.signal(&id, "decision", "1", key).await),
            ErrorCode::InvalidState
        );
    }
    // A deleted run has no signals left.
    h.engine.delete_run(&id).await.expect("delete");
    assert_eq!(
        code(h.signal(&id, "decision", "1", Some("decision:1")).await),
        ErrorCode::NotFound
    );
}

// ----- child runs -------------------------------------------------------------

#[tokio::test]
async fn child_completion_completes_the_parent_step_and_wakes_the_parent() {
    let h = manual().await;
    let parent = h.start("parent").await;
    let pid = parent.summary.id.clone();
    let task = h.claim("parent").await;
    let step = h.invoke(&task, "child", "child-wf").await.expect("invoke");
    assert_eq!(step.kind, StepKind::Invoke);
    assert_eq!(step.status, StepStatus::Waiting);
    let child_id = step.child_run_id.clone().expect("child id");
    let again = h
        .invoke(&task, "child", "child-wf")
        .await
        .expect("idempotent");
    assert_eq!(again.child_run_id.as_deref(), Some(child_id.as_str()));

    let child = h.run(&child_id).await;
    assert_eq!(child.summary.parent_run_id.as_deref(), Some(pid.as_str()));
    assert_eq!(child.summary.parent_step_key.as_deref(), Some("child"));
    assert_eq!(child.summary.queue, DEFAULT_QUEUE);
    assert_eq!(text(&child.input), Some(r#"{"n":1}"#));
    assert!(
        h.events(&pid)
            .await
            .contains(&RunEventType::StepChildStarted)
    );

    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(suspended.wake_at, None);

    let child_task = h.claim("child-wf").await;
    h.complete_run(&child_task, r#"{"r":2}"#)
        .await
        .expect("complete child");
    let step = h.step(&pid, "child").await;
    assert_eq!(step.status, StepStatus::Completed);
    assert_eq!(text(&step.output), Some(r#"{"r":2}"#));
    assert_eq!(ms(&h.run(&pid).await.summary.wake_at), Some(h.now()));
    let task = h.claim("parent").await;
    assert_eq!(text(&task.steps[0].output), Some(r#"{"r":2}"#));
    let children = h
        .engine
        .list_runs(ListRunsParams {
            parent_run_id: Some(pid.clone()),
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(children.items.len(), 1);
}

#[tokio::test]
async fn child_failure_or_cancellation_fails_the_parent_step() {
    let h = manual().await;
    h.start("parent").await;
    let task = h.claim("parent").await;
    let pid = task.run.summary.id.clone();
    let failing = h
        .invoke(&task, "a", "child")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");
    let cancelled = h
        .invoke(&task, "b", "child")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");

    let child_task = h.claim("child").await;
    assert_eq!(child_task.run.summary.id, failing);
    h.fail_run(&child_task).await.expect("fail child");
    let step = h.step(&pid, "a").await;
    assert_eq!(step.status, StepStatus::Failed);
    let err = step.error.expect("error");
    assert_eq!(err.name, "ChildRunFailed");
    assert!(err.message.contains("bad input"), "{}", err.message);
    let data: serde_json::Value =
        serde_json::from_str(err.data.as_deref().map(RawValue::get).expect("data")).expect("json");
    assert_eq!(data["child_run_id"], failing.as_str());
    assert_eq!(data["error"]["name"], "TypeError");

    h.cancel(&cancelled, Some("no longer needed"))
        .await
        .expect("cancel child");
    let step = h.step(&pid, "b").await;
    assert_eq!(step.status, StepStatus::Failed);
    assert_eq!(step.error.expect("error").name, "ChildRunCancelled");

    // The parent was running: its next suspend returns immediately.
    let suspended = h.suspend(&task).await.expect("suspend");
    assert_eq!(ms(&suspended.wake_at), Some(h.now()));
}

#[tokio::test]
async fn child_runs_are_retried_through_their_parent() {
    let h = manual().await;
    h.start("parent").await;
    let task = h.claim("parent").await;
    let child = h
        .invoke(&task, "a", "child")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");
    let child_task = h.claim("child").await;
    h.fail_run(&child_task).await.expect("fail child");
    h.fail_run(&task).await.expect("fail parent");

    let err = h.engine.retry_run(&child).await.expect_err("child retry");
    assert_eq!(err.code(), ErrorCode::InvalidState);
    assert!(err.to_string().contains("retry the parent"), "{err}");
    assert_eq!(h.run(&child).await.summary.status, RunStatus::Failed);

    // Retrying the parent re-invokes the child from scratch.
    h.engine
        .retry_run(&task.run.summary.id)
        .await
        .expect("parent retry");
    // A child whose parent is gone is an ordinary run.
    h.cancel(&task.run.summary.id, None).await.expect("cancel");
    h.engine
        .delete_run(&task.run.summary.id)
        .await
        .expect("delete parent");
    let retried = h.engine.retry_run(&child).await.expect("orphan retry");
    assert_eq!(retried.summary.status, RunStatus::Pending);
}

#[tokio::test]
async fn cancelling_a_parent_cascades_to_descendants() {
    let h = manual().await;
    h.start("parent").await;
    let task = h.claim("parent").await;
    let pid = task.run.summary.id.clone();
    let child = h
        .invoke(&task, "c", "child")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");
    let child_task = h.claim("child").await;
    let grandchild = h
        .invoke(&child_task, "g", "grandchild")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");

    let cancelled = h.cancel(&pid, Some("operator")).await.expect("cancel");
    assert_eq!(cancelled.summary.status, RunStatus::Cancelled);
    let err = cancelled.summary.error.expect("error");
    assert_eq!(err.name, "RunCancelled");
    assert_eq!(err.message, "operator");
    for id in [&child, &grandchild] {
        let run = h.run(id).await;
        assert_eq!(run.summary.status, RunStatus::Cancelled);
        assert_eq!(
            run.summary.error.expect("error").message,
            "parent run cancelled"
        );
    }
    assert_eq!(h.metrics().runs_cancelled.get(), 3);
    // The parent's step is updated even though the parent is terminal.
    assert_eq!(h.step(&pid, "c").await.status, StepStatus::Failed);
    assert_eq!(
        code(h.complete_step(&child_task, "x", "1").await),
        ErrorCode::LeaseLost
    );
}

#[tokio::test]
async fn finishing_a_parent_cancels_running_children() {
    let h = manual().await;
    h.start("parent").await;
    let task = h.claim("parent").await;
    let child = h
        .invoke(&task, "c", "child")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");
    let summary = h.complete_run(&task, "\"done\"").await.expect("complete");
    assert_eq!(summary.status, RunStatus::Completed);
    let child = h.run(&child).await;
    assert_eq!(child.summary.status, RunStatus::Cancelled);
    assert_eq!(
        child.summary.error.expect("error").message,
        "parent run finished"
    );
}

// ----- run transitions --------------------------------------------------------

#[tokio::test]
async fn suspend_requires_something_to_wait_for() {
    let h = manual().await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    assert_eq!(code(h.suspend(&task).await), ErrorCode::InvalidState);
    h.complete_step(&task, "a", "1").await.expect("step");
    assert_eq!(code(h.suspend(&task).await), ErrorCode::InvalidState);
    assert_eq!(
        h.run(&task.run.summary.id).await.summary.status,
        RunStatus::Running
    );
}

#[tokio::test]
async fn complete_fail_and_release_runs() {
    let h = manual().await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let id = task.run.summary.id.clone();
    let done = h
        .complete_run(&task, r#"{"total":3}"#)
        .await
        .expect("complete");
    assert_eq!(done.status, RunStatus::Completed);
    assert_eq!(ms(&done.completed_at), Some(t0()));
    assert_eq!(done.lease_expires_at, None);
    assert_eq!(text(&h.run(&id).await.output), Some(r#"{"total":3}"#));
    assert_eq!(code(h.complete_run(&task, "1").await), ErrorCode::LeaseLost);
    assert_eq!(h.metrics().runs_completed.get(), 1);

    h.start("wf").await;
    let task = h.claim("wf").await;
    let failed = h.fail_run(&task).await.expect("fail");
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(failed.error.expect("error").name, "TypeError");
    assert_eq!(h.metrics().runs_failed.get(), 1);

    h.start("wf").await;
    let task = h.claim("wf").await;
    let id = task.run.summary.id.clone();
    let released = h
        .engine
        .release_run(
            &id,
            ReleaseRunRequest {
                lease_id: task.lease_id.clone(),
                delay_ms: Some(1_000),
            },
        )
        .await
        .expect("release");
    assert_eq!(released.status, RunStatus::Pending);
    assert_eq!(ms(&released.wake_at), Some(t0() + 1_000));
    assert_eq!(released.worker_id.as_deref(), Some("worker-1"));
    assert!(h.poll(&["wf"], 1).await.is_empty());
    h.advance(1_000);
    assert_eq!(h.claim("wf").await.run.summary.attempt, 2);
    assert!(h.events(&id).await.contains(&RunEventType::RunReleased));
}

#[tokio::test]
async fn cancel_retry_and_delete_state_rules() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let cancelled = h.cancel(&id, None).await.expect("cancel");
    assert_eq!(cancelled.summary.status, RunStatus::Cancelled);
    assert_eq!(
        cancelled.summary.error.as_ref().expect("error").message,
        "cancelled"
    );
    assert_eq!(cancelled.summary.wake_at, None);
    assert!(cancelled.summary.completed_at.is_some());
    let again = h.cancel(&id, Some("twice")).await.expect("idempotent");
    assert_eq!(again.summary.error.expect("error").message, "cancelled");
    assert_eq!(h.metrics().runs_cancelled.get(), 1);
    assert_eq!(code(h.cancel("missing", None).await), ErrorCode::NotFound);

    // Retry of a cancelled run.
    let retried = h.engine.retry_run(&id).await.expect("retry");
    assert_eq!(retried.summary.status, RunStatus::Pending);
    assert!(retried.summary.error.is_none());
    assert_eq!(retried.summary.completed_at, None);
    assert_eq!(ms(&retried.summary.wake_at), Some(t0()));
    assert_eq!(code(h.engine.retry_run(&id).await), ErrorCode::InvalidState);
    assert_eq!(
        code(h.engine.delete_run(&id).await),
        ErrorCode::InvalidState
    );

    // Retry of a failed run keeps completed steps and drops failed ones.
    let mut req = start_req("timed");
    req.timeout_ms = Some(60_000);
    h.engine.start_run(req).await.expect("start");
    let task = h.claim("timed").await;
    let tid = task.run.summary.id.clone();
    h.complete_step(&task, "ok", "1").await.expect("ok");
    h.fail_step(&task, "bad", 1, None).await.expect("bad");
    h.fail_run(&task).await.expect("fail run");
    h.advance(10_000);
    let retried = h.engine.retry_run(&tid).await.expect("retry");
    assert_eq!(
        ms(&retried.summary.deadline_at),
        Some(t0() + 10_000 + 60_000)
    );
    let steps = h.engine.list_steps(&tid).await.expect("steps").items;
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].key, "ok");
    assert!(h.events(&tid).await.contains(&RunEventType::RunRetried));

    // Completed runs can be neither cancelled nor retried, but deleted.
    let task = h.claim("timed").await;
    h.complete_run(&task, "1").await.expect("complete");
    assert_eq!(code(h.cancel(&tid, None).await), ErrorCode::InvalidState);
    assert_eq!(
        code(h.engine.retry_run(&tid).await),
        ErrorCode::InvalidState
    );
    h.signal(&tid, "late", "1", None)
        .await
        .expect_err("terminal");
    h.engine.delete_run(&tid).await.expect("delete");
    assert_eq!(code(h.engine.get_run(&tid).await), ErrorCode::NotFound);
    assert_eq!(code(h.engine.list_steps(&tid).await), ErrorCode::NotFound);
    assert_eq!(
        code(
            h.engine
                .list_events(&tid, ListEventsParams::default())
                .await
        ),
        ErrorCode::NotFound
    );
    assert_eq!(code(h.engine.delete_run(&tid).await), ErrorCode::NotFound);
    assert_eq!(code(h.engine.retry_run(&tid).await), ErrorCode::NotFound);
}

/// Starts `n` child runs (workflow `child`) of the leased run of `task`
/// in one write job. Returns their ids in creation order.
async fn invoke_many(h: &Harness, task: &Task, n: usize) -> Vec<String> {
    let run_id = task.run.summary.id.clone();
    let lease_id = task.lease_id.clone();
    h.engine
        .inner
        .write(move |tx| {
            (0..n)
                .map(|i| {
                    let key = format!("child-{i}");
                    let args = worker::InvokeArgs {
                        key: &key,
                        workflow: "child",
                        queue: DEFAULT_QUEUE,
                        input: None,
                        timeout_ms: None,
                        metadata: None,
                    };
                    let step = worker::invoke_step(tx, &run_id, &lease_id, &args)?;
                    Ok(step.child_run_id.expect("child"))
                })
                .collect()
        })
        .await
        .expect("invoke")
}

/// Runs of `ids` per status.
async fn statuses(h: &Harness, ids: &[String]) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for id in ids {
        let status = h.run(id).await.summary.status;
        *counts.entry(status.as_str().to_owned()).or_default() += 1;
    }
    counts
}

async fn pending_cascades(h: &Harness) -> Vec<String> {
    h.engine
        .inner
        .read(|conn| {
            Ok(conn
                .prepare("SELECT root_id FROM cascade_pending ORDER BY created_at")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?)
        })
        .await
        .expect("cascades")
}

/// A run with more descendants than one write job cancels: the first
/// `CASCADE_INLINE` (parents first) go at once, the timer loop cancels the
/// rest in bounded jobs. Meanwhile the run cannot be retried, and what the
/// remaining descendants do (start children) is cancelled with them.
#[tokio::test]
async fn large_cascades_are_finished_by_the_timer_loop() {
    let h = manual().await;
    h.start("parent").await;
    let parent = h.claim("parent").await;
    let pid = parent.run.summary.id.clone();
    let children = invoke_many(&h, &parent, 600).await;

    let cancelled = h.cancel(&pid, Some("enough")).await.expect("cancel");
    assert_eq!(cancelled.summary.status, RunStatus::Cancelled);
    let counts = statuses(&h, &children).await;
    assert_eq!(counts["cancelled"], runs::CASCADE_INLINE);
    assert_eq!(counts["pending"], 600 - runs::CASCADE_INLINE);
    // Oldest first.
    assert_eq!(
        h.run(&children[runs::CASCADE_INLINE - 1])
            .await
            .summary
            .status,
        RunStatus::Cancelled
    );
    assert_eq!(pending_cascades(&h).await, std::slice::from_ref(&pid));
    assert_eq!(
        code(h.engine.retry_run(&pid).await),
        ErrorCode::InvalidState
    );

    // A remaining child still runs meanwhile and starts a child of its own.
    let child = h.claim("child").await;
    assert_eq!(child.run.summary.id, children[runs::CASCADE_INLINE]);
    let grandchild = h
        .invoke(&child, "g", "grandchild")
        .await
        .expect("invoke")
        .child_run_id
        .expect("grandchild");

    h.tick().await;
    let counts = statuses(&h, &children).await;
    assert_eq!(counts.get("cancelled"), Some(&600), "{counts:?}");
    let run = h.run(&children[599]).await;
    assert_eq!(
        run.summary.error.expect("error").message,
        "parent run cancelled"
    );
    assert_eq!(
        h.run(&grandchild).await.summary.status,
        RunStatus::Cancelled
    );
    assert!(pending_cascades(&h).await.is_empty());
    assert_eq!(h.metrics().runs_cancelled.get(), 1 + 600 + 1);
    assert_eq!(
        code(h.complete_step(&child, "x", "1").await),
        ErrorCode::LeaseLost
    );
    h.engine.retry_run(&pid).await.expect("retry");
    assert_derived_counters(&h).await;
}

/// A pending cascade is in the database: after a crash the timer loop of
/// the next process finishes it.
#[tokio::test]
async fn a_pending_cascade_survives_a_restart() {
    let h = manual().await;
    h.start("parent").await;
    let parent = h.claim("parent").await;
    let pid = parent.run.summary.id.clone();
    let children = invoke_many(&h, &parent, 300).await;
    h.complete_run(&parent, "1").await.expect("complete");
    assert_eq!(statuses(&h, &children).await["pending"], 300 - 256);
    drop(h.engine);
    let h = open_at(h.dir, h.clock).await;
    assert_eq!(pending_cascades(&h).await, [pid]);
    h.tick().await;
    assert_eq!(statuses(&h, &children).await["cancelled"], 300);
    let run = h.run(&children[299]).await;
    assert_eq!(
        run.summary.error.expect("error").message,
        "parent run finished"
    );
    assert!(pending_cascades(&h).await.is_empty());
}

/// The inline part of cascades is bounded per write job, not per run: a
/// batch of timeouts whose runs have many children each cancels at most
/// `CASCADE_INLINE` of them and leaves the rest to the timer loop.
#[tokio::test]
async fn inline_cascades_are_bounded_per_job() {
    let h = manual().await;
    let mut parents = Vec::new();
    let mut children = Vec::new();
    for _ in 0..2 {
        let mut req = start_req("parent");
        req.timeout_ms = Some(60_000);
        h.engine.start_run(req).await.expect("start");
        let parent = h.claim("parent").await;
        children.extend(invoke_many(&h, &parent, 200).await);
        parents.push(parent.run.summary.id);
    }
    h.advance(60_000);
    // Only the deadline batch, not the whole pass (which drains cascades).
    let timed_out = h
        .engine
        .inner
        .write(|tx| timers::expire_deadlines(tx, 100))
        .await
        .expect("deadlines");
    assert_eq!(timed_out, 2);
    let counts = statuses(&h, &children).await;
    assert_eq!(counts["cancelled"], runs::CASCADE_INLINE);
    assert_eq!(counts["pending"], 400 - runs::CASCADE_INLINE);
    // The first parent's 200 went at once, 56 of the second one's.
    assert_eq!(
        pending_cascades(&h).await,
        std::slice::from_ref(&parents[1])
    );
    h.tick().await;
    assert_eq!(statuses(&h, &children).await["cancelled"], 400);
    assert!(pending_cascades(&h).await.is_empty());
}

/// One pass cancels at most `CASCADE_JOBS_PER_PASS` jobs of `CASCADE_BATCH`
/// runs, then asks for the next pass right away (other timer work runs in
/// between).
#[tokio::test]
async fn cascade_jobs_are_bounded_per_pass() {
    let h = manual().await;
    h.start("parent").await;
    let parent = h.claim("parent").await;
    let pid = parent.run.summary.id.clone();
    let n = runs::CASCADE_INLINE + 10 * runs::CASCADE_BATCH + 44;
    let children = invoke_many(&h, &parent, n).await;
    h.cancel(&pid, None).await.expect("cancel");
    let mut state = TimerState::new(h.now());
    let next = h
        .engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    assert_eq!(next, h.now(), "more to do");
    let counts = statuses(&h, &children).await;
    assert_eq!(counts["pending"], 44);
    let next = h
        .engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    assert!(next > h.now());
    assert_eq!(statuses(&h, &children).await["cancelled"], n);
    assert!(pending_cascades(&h).await.is_empty());
}

#[tokio::test]
async fn run_timeout_fails_the_run_and_cancels_children() {
    let h = manual().await;
    let mut req = start_req("wf");
    req.timeout_ms = Some(5_000);
    let run = h.engine.start_run(req).await.expect("start").run;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;
    let child = h
        .invoke(&task, "c", "child")
        .await
        .expect("invoke")
        .child_run_id
        .expect("id");

    h.advance(4_999);
    h.tick().await;
    assert_eq!(h.run(&id).await.summary.status, RunStatus::Running);
    h.advance(1);
    h.tick().await;
    let run = h.run(&id).await;
    assert_eq!(run.summary.status, RunStatus::Failed);
    assert_eq!(run.summary.deadline_at, None);
    let err = run.summary.error.expect("error");
    assert_eq!(err.name, "RunTimedOut");
    assert_eq!(err.message, "run exceeded its timeout of 5000 ms");
    // The cancelled child fails the parent's (already terminal) invoke step.
    let events = h.events(&id).await;
    assert_eq!(
        &events[events.len() - 2..],
        &[RunEventType::RunTimedOut, RunEventType::StepFailed]
    );
    assert_eq!(h.step(&id, "c").await.status, StepStatus::Failed);
    assert_eq!(h.run(&child).await.summary.status, RunStatus::Cancelled);
    assert_eq!(h.metrics().runs_timed_out.get(), 1);
    assert_eq!(h.metrics().runs_failed.get(), 1);
    assert_eq!(
        code(h.complete_step(&task, "x", "1").await),
        ErrorCode::LeaseLost
    );
}

/// A poll carrying the workflow definition's timeout gives it to the runs
/// that have none (started from the CLI, the web UI, the raw API), counted
/// from when they became claimable; a run's own timeout wins.
#[tokio::test]
async fn a_polls_default_timeout_applies_to_runs_without_one() {
    let h = manual().await;
    let poll = |max_tasks: u32| {
        let mut req = poll_req(&["wf"], max_tasks, 0);
        req.workflows[0].default_timeout_ms = Some(10_000);
        h.engine.poll(req)
    };
    let plain = h.start("wf").await.summary.id;
    let mut req = start_req("wf");
    req.timeout_ms = Some(60_000);
    let own = h.engine.start_run(req).await.expect("start").run.summary.id;
    let mut req = start_req("wf");
    req.delay_ms = Some(5_000);
    let delayed = h.engine.start_run(req).await.expect("start").run.summary.id;
    let queued_too_long = {
        let mut req = start_req("wf");
        req.queue = Some("other".to_owned());
        h.engine.start_run(req).await.expect("start").run.summary.id
    };

    h.advance(1_000);
    let tasks = poll(10).await.expect("poll").tasks;
    assert_eq!(ids_of_tasks(&tasks), [&plain, &own]);
    let summary = &tasks[0].run.summary;
    assert_eq!(summary.timeout_ms, Some(10_000));
    assert_eq!(ms(&summary.deadline_at), Some(t0() + 10_000));
    assert_eq!(
        ms(&h.run(&plain).await.summary.deadline_at),
        Some(t0() + 10_000)
    );
    let summary = &tasks[1].run.summary;
    assert_eq!(summary.timeout_ms, Some(60_000));
    assert_eq!(ms(&summary.deadline_at), Some(t0() + 60_000));

    // A delayed start: from its start time.
    h.advance(4_000);
    let tasks = poll(10).await.expect("poll").tasks;
    assert_eq!(ids_of_tasks(&tasks), [&delayed]);
    assert_eq!(
        ms(&tasks[0].run.summary.deadline_at),
        Some(t0() + 5_000 + 10_000)
    );

    // The timer loop enforces it like any other timeout.
    h.advance(5_000);
    h.tick().await;
    let run = h.run(&plain).await;
    assert_eq!(run.summary.status, RunStatus::Failed);
    let error = run.summary.error.expect("error");
    assert_eq!(error.name, "RunTimedOut");
    assert_eq!(error.message, "run exceeded its timeout of 10000 ms");

    // A run that waited longer than the timeout is timed out, not leased.
    let mut req = poll_req(&["wf"], 1, 0);
    req.queue = Some("other".to_owned());
    req.workflows[0].default_timeout_ms = Some(10_000);
    assert!(h.engine.poll(req).await.expect("poll").tasks.is_empty());
    let run = h.run(&queued_too_long).await;
    assert_eq!(run.summary.status, RunStatus::Failed);
    assert_eq!(run.summary.timeout_ms, Some(10_000));
    assert_eq!(run.summary.error.expect("error").name, "RunTimedOut");
    assert_eq!(
        h.events(&queued_too_long).await,
        [RunEventType::RunCreated, RunEventType::RunTimedOut]
    );
    assert_eq!(h.metrics().runs_timed_out.get(), 2);

    // Validation.
    for bad in [0, -1] {
        let mut req = poll_req(&["wf"], 1, 0);
        req.workflows[0].default_timeout_ms = Some(bad);
        assert_eq!(code(h.engine.poll(req).await), ErrorCode::InvalidRequest);
    }
    assert_derived_counters(&h).await;
}

/// Step retries come at least `--min-retry-delay` after the failure, and
/// their events carry only the error's name and the start of its message
/// (the step keeps the whole error).
#[tokio::test]
async fn retries_have_a_minimum_delay_and_brief_events() {
    for (floor, asked, expected) in [(1_000, 0, 1_000), (1_000, 2_500, 2_500), (0, 0, 0)] {
        let h = manual_with(|c| c.min_retry_delay = Duration::from_millis(floor)).await;
        let id = h.start("wf").await.summary.id;
        let task = h.claim("wf").await;
        let message = format!("{}é{}", "x".repeat(1_023), "y".repeat(5_000));
        let error = ErrorInfo {
            stack: Some("s".repeat(10_000)),
            data: Some(json(r#"{"body":"big"}"#)),
            ..error("UpstreamError", &message)
        };
        let step = h
            .engine
            .fail_step(
                &id,
                FailStepRequest {
                    lease_id: task.lease_id.clone(),
                    key: "call".to_owned(),
                    attempt: 1,
                    error: error.clone(),
                    retry_delay_ms: Some(asked),
                },
            )
            .await
            .expect("fail step");
        assert_eq!(step.status, StepStatus::Retrying);
        assert_eq!(ms(&step.wake_at), Some(h.now() + expected as i64));
        let stored = step.error.expect("error");
        assert_eq!(stored.message, message);
        assert_eq!(stored.stack, error.stack);
        let data = last_event(&h, &id, RunEventType::StepRetryScheduled).await;
        // "é" (two bytes) would end at byte 1025: cut before it.
        assert_eq!(
            data["error"],
            serde_json::json!({"name": "UpstreamError", "message": "x".repeat(1_023)})
        );
        assert_eq!(data["attempt"], 1);
    }
}

#[tokio::test]
async fn happy_path_history() {
    let h = manual().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let task = h.claim("wf").await;
    h.complete_step(&task, "a", "1").await.expect("step");
    h.sleep(&task, "nap", 1_000).await.expect("sleep");
    h.suspend(&task).await.expect("suspend");
    h.advance(1_000);
    let task = h.claim("wf").await;
    assert_eq!(task.steps.len(), 2);
    h.complete_run(&task, "\"ok\"").await.expect("complete");
    let events = h
        .engine
        .list_events(&id, ListEventsParams::default())
        .await
        .expect("events");
    let types: Vec<_> = events.items.iter().map(|e| e.event_type).collect();
    assert_eq!(
        types,
        vec![
            RunEventType::RunCreated,
            RunEventType::RunStarted,
            RunEventType::StepCompleted,
            RunEventType::StepSleeping,
            RunEventType::RunSuspended,
            RunEventType::RunStarted,
            RunEventType::StepCompleted,
            RunEventType::RunCompleted,
        ]
    );
    assert_eq!(events.next_after, None);
    let created: serde_json::Value =
        serde_json::from_str(text(&events.items[0].data).expect("data")).expect("json");
    assert_eq!(created["workflow"], "wf");
    assert_eq!(created["queue"], "default");
    assert_eq!(created["wake_at"], "2026-01-01T00:00:30.000Z");
    assert_eq!(events.items[2].step_key.as_deref(), Some("a"));

    // Pagination.
    let mut after = None;
    let mut seen = Vec::new();
    loop {
        let page = h
            .engine
            .list_events(
                &id,
                ListEventsParams {
                    after,
                    limit: Some(3),
                },
            )
            .await
            .expect("page");
        seen.extend(page.items.iter().map(|e| e.id));
        match page.next_after {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, events.items.iter().map(|e| e.id).collect::<Vec<_>>());
    assert_eq!(
        code(
            h.engine
                .list_events(
                    &id,
                    ListEventsParams {
                        after: None,
                        limit: Some(1001)
                    }
                )
                .await
        ),
        ErrorCode::InvalidRequest
    );
}

// ----- wait_run ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_run_returns_when_the_run_finishes() {
    let h = system().await;
    let run = h.start("wf").await;
    let id = run.summary.id.clone();
    let now = h.engine.wait_run(&id, Duration::ZERO).await.expect("wait");
    assert_eq!(now.summary.status, RunStatus::Pending);

    let engine = h.engine.clone();
    let waiter_id = id.clone();
    let waiter =
        tokio::spawn(async move { engine.wait_run(&waiter_id, Duration::from_secs(10)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = std::time::Instant::now();
    let task = h.claim("wf").await;
    h.complete_run(&task, "7").await.expect("complete");
    let done = waiter.await.expect("join").expect("wait");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(done.summary.status, RunStatus::Completed);
    assert_eq!(text(&done.output), Some("7"));

    let immediate = h
        .engine
        .wait_run(&id, Duration::from_secs(10))
        .await
        .expect("wait");
    assert_eq!(immediate.summary.status, RunStatus::Completed);
    assert_eq!(
        code(h.engine.wait_run("missing", Duration::ZERO).await),
        ErrorCode::NotFound
    );

    let other = h.start("wf").await;
    let started = std::time::Instant::now();
    let timed_out = h
        .engine
        .wait_run(&other.summary.id, Duration::from_millis(100))
        .await
        .expect("wait");
    assert_eq!(timed_out.summary.status, RunStatus::Pending);
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert_eq!(
        h.engine.inner.run_waiters.len(),
        0,
        "subscriptions cleaned up"
    );
}

// ----- wait_runs --------------------------------------------------------------

fn wait_req(ids: &[&str], timeout_ms: u64) -> WaitRunsRequest {
    WaitRunsRequest {
        run_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        timeout_ms: Some(timeout_ms),
    }
}

fn ids_of(runs: &[Run]) -> Vec<&str> {
    runs.iter().map(|r| r.summary.id.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_runs_returns_finished_and_missing_runs() {
    let h = system().await;
    let a = h.start("wf").await.summary.id;
    let b = h.start("wf").await.summary.id;

    // Nothing finished: an immediate answer with timeout 0, empty.
    let now = h
        .engine
        .wait_runs(wait_req(&[&a, &b, &a], 0))
        .await
        .expect("wait");
    assert!(now.runs.is_empty() && now.missing.is_empty());

    // A missing run is reported at once, even with a long timeout.
    let started = std::time::Instant::now();
    let missing = h
        .engine
        .wait_runs(wait_req(&[&a, "no-such-run", "no-such-run"], 10_000))
        .await
        .expect("wait");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(missing.runs.is_empty());
    assert_eq!(missing.missing, vec!["no-such-run"]);

    // A waiter is woken by the first of its runs to finish, with its output.
    let engine = h.engine.clone();
    let (wa, wb) = (a.clone(), b.clone());
    let waiter = tokio::spawn(async move { engine.wait_runs(wait_req(&[&wa, &wb], 10_000)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());
    let started = std::time::Instant::now();
    let task = h.claim("wf").await;
    assert_eq!(task.run.summary.id, a);
    h.complete_run(&task, r#"{"n":7}"#).await.expect("complete");
    let done = waiter.await.expect("join").expect("wait");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(ids_of(&done.runs), vec![a.as_str()]);
    assert_eq!(done.runs[0].summary.status, RunStatus::Completed);
    assert_eq!(text(&done.runs[0].output), Some(r#"{"n":7}"#));
    assert!(done.missing.is_empty());

    // Terminal runs are returned at once; cancellation counts as finished.
    h.cancel(&b, Some("stop")).await.expect("cancel");
    let both = h
        .engine
        .wait_runs(wait_req(&[&b, &a], 60_000))
        .await
        .expect("wait");
    let mut got = ids_of(&both.runs);
    got.sort_unstable();
    let mut want = vec![a.as_str(), b.as_str()];
    want.sort_unstable();
    assert_eq!(got, want);

    // A timeout returns empty lists after roughly that long.
    let c = h.start("wf").await.summary.id;
    let started = std::time::Instant::now();
    let timed_out = h
        .engine
        .wait_runs(wait_req(&[&c], 150))
        .await
        .expect("wait");
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert!(timed_out.runs.is_empty() && timed_out.missing.is_empty());
    assert_eq!(h.engine.inner.finished.receiver_count(), 0, "unsubscribed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_runs_ignores_other_runs_and_returns_on_shutdown() {
    let h = system().await;
    let mine = h.start("mine").await.summary.id;
    let other = h.start("other").await.summary.id;
    let engine = h.engine.clone();
    let id = mine.clone();
    let waiter = tokio::spawn(async move { engine.wait_runs(wait_req(&[&id], 30_000)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Another run finishing wakes nobody who waits for `mine`.
    let task = h.claim("other").await;
    h.complete_run(&task, "1").await.expect("complete");
    h.engine.delete_run(&other).await.expect("delete");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished(), "woken by an unrelated run");
    let started = std::time::Instant::now();
    h.engine.initiate_shutdown();
    let stopped = waiter.await.expect("join").expect("wait");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(stopped.runs.is_empty() && stopped.missing.is_empty());
    // During shutdown new waits answer at once with the current state.
    let now = h
        .engine
        .wait_runs(wait_req(&[&mine, &other], 30_000))
        .await
        .expect("wait");
    assert!(now.runs.is_empty());
    assert_eq!(now.missing, vec![other.as_str()]);
}

/// Long-polls answer at once when the HTTP server asks them to give their
/// connection up (a new connection waits for a slot).
#[tokio::test]
async fn long_polls_answer_when_interrupted() {
    let h = system().await;
    let id = h.start("wf").await.summary.id;
    let soon = || tokio::time::sleep(Duration::from_millis(100));
    let started = std::time::Instant::now();
    let polled = h
        .engine
        .poll_until(poll_req(&["other"], 1, 30_000), soon())
        .await
        .expect("poll");
    assert!(polled.tasks.is_empty());
    let run = h
        .engine
        .wait_run_until(&id, Duration::from_secs(30), soon())
        .await
        .expect("wait run");
    assert_eq!(run.summary.status, RunStatus::Pending);
    let found = h
        .engine
        .wait_runs_until(wait_req(&[&id], 30_000), soon())
        .await
        .expect("wait runs");
    assert!(found.runs.is_empty() && found.missing.is_empty());
    assert!(started.elapsed() < Duration::from_secs(5));
    // Tasks that are ready are still handed out.
    let polled = h
        .engine
        .poll_until(poll_req(&["wf"], 1, 30_000), std::future::ready(()))
        .await
        .expect("poll");
    assert_eq!(polled.tasks.len(), 1);
}

/// A waiter that falls behind the finished-runs channel must re-read its
/// runs rather than miss the one that finished.
#[tokio::test]
async fn wait_runs_rereads_after_falling_behind() {
    let h = system().await;
    let id = h.start("wf").await.summary.id;
    let engine = h.engine.clone();
    let wid = id.clone();
    let waiter = tokio::spawn(async move { engine.wait_runs(wait_req(&[&wid], 30_000)).await });
    while h.engine.inner.finished.receiver_count() == 0 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Finish the run without its notification, then overflow the channel
    // before the (single-threaded) waiter gets to run again.
    let finish_id = id.clone();
    h.engine
        .inner
        .write(move |tx| {
            tx.conn.execute(
                "UPDATE runs SET status = 'completed', wake_at = NULL, completed_at = ?2 \
                 WHERE id = ?1",
                rusqlite::params![finish_id, tx.now],
            )?;
            Ok(())
        })
        .await
        .expect("finish");
    for i in 0..FINISHED_CHANNEL_CAPACITY + 10 {
        let _ = h
            .engine
            .inner
            .finished
            .send(Arc::new(vec![format!("unrelated-{i}")]));
    }
    let done = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the lagging waiter re-read its runs")
        .expect("join")
        .expect("wait");
    assert_eq!(ids_of(&done.runs), vec![id.as_str()]);
}

#[tokio::test]
async fn wait_runs_bounds_the_response_size() {
    let h = system().await;
    let big = format!("\"{}\"", "x".repeat(MAX_WAIT_RESPONSE_BYTES / 2));
    let mut ids = Vec::new();
    for _ in 0..3 {
        let task = {
            h.start("big").await;
            h.claim("big").await
        };
        h.complete_run(&task, &big).await.expect("complete");
        ids.push(task.run.summary.id);
    }
    let mut left: Vec<&str> = ids.iter().map(String::as_str).collect();
    for _ in 0..3 {
        // One run fits; the next one would exceed the budget.
        let got = h
            .engine
            .wait_runs(wait_req(&left, 1_000))
            .await
            .expect("wait");
        assert_eq!(got.runs.len(), 1);
        let done = got.runs[0].summary.id.clone();
        left.retain(|id| *id != done);
    }
    assert!(left.is_empty());
}

/// After the first of its runs finished, a waiter keeps collecting runs
/// that finish right after it, so they share one answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_runs_collects_runs_that_finish_right_after_the_first() {
    let h = system().await;
    let mut tasks = Vec::new();
    for _ in 0..3 {
        h.start("wf").await;
        tasks.push(h.claim("wf").await);
    }
    let ids: Vec<String> = tasks.iter().map(|t| t.run.summary.id.clone()).collect();
    let engine = h.engine.clone();
    let wait_ids = ids.clone();
    let waiter = tokio::spawn(async move {
        let ids: Vec<&str> = wait_ids.iter().map(String::as_str).collect();
        engine.wait_runs(wait_req(&ids, 10_000)).await
    });
    while h.engine.inner.finished.receiver_count() == 0 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = std::time::Instant::now();
    h.complete_run(&tasks[0], "1").await.expect("complete");
    tokio::time::sleep(Duration::from_millis(5)).await;
    h.complete_run(&tasks[1], "2").await.expect("complete");
    let got = waiter.await.expect("join").expect("wait");
    let mut got_ids = ids_of(&got.runs);
    got_ids.sort_unstable();
    let mut want = vec![ids[0].as_str(), ids[1].as_str()];
    want.sort_unstable();
    assert_eq!(got_ids, want, "the second run was not collected");
    // The third run never finished: the answer came after a short linger,
    // not at the timeout.
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// The payloads of a `wait_runs` response are reserved in the server-wide
/// task budget: while other responses hold all of it, finished runs wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_runs_payloads_count_against_the_task_budget() {
    const BUDGET: u64 = 1024 * 1024;
    let h = open_configured(tempfile::tempdir().expect("tempdir"), Clock::System, |c| {
        c.task_budget_bytes = BUDGET
    })
    .await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let output = format!("\"{}\"", "x".repeat(300_000));
    h.complete_run(&task, &output).await.expect("complete");
    let id = task.run.summary.id.clone();

    // Another response holds the whole budget.
    let budget = Arc::clone(&h.engine.inner.task_budget);
    let mut held = Reservation::new(&budget);
    assert!(held.try_add(BUDGET as i64));
    let engine = h.engine.clone();
    let wait_id = id.clone();
    let waiter = tokio::spawn(async move { engine.wait_runs(wait_req(&[&wait_id], 10_000)).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !waiter.is_finished(),
        "answered while the budget had no room"
    );
    drop(held);
    let got = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("answered once the budget had room")
        .expect("join")
        .expect("wait");
    assert_eq!(ids_of(&got.runs), vec![id.as_str()]);
    // The response keeps its payload reserved until it is dropped
    // (after it has been encoded).
    assert!(budget.used() >= 300_000, "used {}", budget.used());
    drop(got);
    assert_eq!(budget.used(), 0);
}

/// A finished run the budget has no room for is not loaded at all: its
/// size comes from SQL, and only a reserved run is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_runs_does_not_load_runs_the_budget_has_no_room_for() {
    const BUDGET: u64 = 1024 * 1024;
    let h = open_configured(tempfile::tempdir().expect("tempdir"), Clock::System, |c| {
        c.task_budget_bytes = BUDGET
    })
    .await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    h.complete_run(&task, "1").await.expect("complete");
    let id = task.run.summary.id.clone();
    // Loading this run fails, so any attempt to load it shows.
    let corrupt = id.clone();
    h.engine
        .inner
        .write(move |tx| {
            tx.conn
                .execute("UPDATE runs SET metadata = '{' WHERE id = ?1", [&corrupt])?;
            Ok(())
        })
        .await
        .expect("corrupt the run");
    let budget = Arc::clone(&h.engine.inner.task_budget);
    let mut held = Reservation::new(&budget);
    assert!(held.try_add(BUDGET as i64));
    let got = h
        .engine
        .wait_runs(wait_req(&[&id], 300))
        .await
        .expect("the run was loaded although the budget had no room for it");
    assert!(got.is_empty());
    assert_eq!(budget.used(), BUDGET as i64);
    drop(held);
}

/// While the budget has no room for a finished run, missing ids in later
/// read chunks are still reported at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_runs_reports_missing_ids_at_once_while_the_budget_is_full() {
    const BUDGET: u64 = 1024 * 1024;
    let h = open_configured(tempfile::tempdir().expect("tempdir"), Clock::System, |c| {
        c.task_budget_bytes = BUDGET
    })
    .await;
    // The finished run sorts first (ids sort in creation order), in the
    // first read chunk; the pending runs fill two more chunks and the
    // missing id sorts last.
    h.start("done").await;
    let task = h.claim("done").await;
    h.complete_run(&task, "1").await.expect("complete");
    let mut ids = vec![task.run.summary.id.clone()];
    for _ in 0..2 * WAIT_READ_CHUNK {
        ids.push(h.start("wf").await.summary.id);
    }
    let missing = "zzzz-not-a-run".to_owned();
    ids.push(missing.clone());
    let budget = Arc::clone(&h.engine.inner.task_budget);
    let mut held = Reservation::new(&budget);
    assert!(held.try_add(BUDGET as i64));
    let wait: Vec<&str> = ids.iter().map(String::as_str).collect();
    let started = std::time::Instant::now();
    let got = h
        .engine
        .wait_runs(wait_req(&wait, 5_000))
        .await
        .expect("wait");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the missing id waited for the budget"
    );
    assert!(got.runs.is_empty());
    assert_eq!(got.missing, [missing]);
    drop(held);
}

/// Listing a run's steps reserves their size in the task budget: while
/// other responses hold all of it, the listing waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_steps_counts_against_the_task_budget() {
    const BUDGET: u64 = 1024 * 1024;
    let h = open_configured(tempfile::tempdir().expect("tempdir"), Clock::System, |c| {
        c.task_budget_bytes = BUDGET
    })
    .await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let big = format!("\"{}\"", "x".repeat(200_000));
    h.complete_step(&task, "a", &big).await.expect("step");
    let id = task.run.summary.id.clone();
    // Empty listings never wait.
    let budget = Arc::clone(&h.engine.inner.task_budget);
    let mut held = Reservation::new(&budget);
    assert!(held.try_add(BUDGET as i64));
    let after = h
        .engine
        .list_steps_with(
            &id,
            ListStepsParams {
                after_seq: Some(1),
                ..ListStepsParams::default()
            },
        )
        .await
        .expect("empty listing");
    assert!(after.items.is_empty());
    assert_eq!(
        code(h.engine.list_steps("no-such-run").await),
        ErrorCode::NotFound
    );
    for params in [
        ListStepsParams::default(),
        ListStepsParams {
            after_seq: Some(0),
            ..ListStepsParams::default()
        },
        ListStepsParams {
            status: Some(vec![StepStatus::Completed]),
            ..ListStepsParams::default()
        },
    ] {
        let engine = h.engine.clone();
        let list_id = id.clone();
        let lister = tokio::spawn(async move { engine.list_steps_with(&list_id, params).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!lister.is_finished(), "listed while the budget had no room");
        drop(held);
        let got = tokio::time::timeout(Duration::from_secs(5), lister)
            .await
            .expect("listed once the budget had room")
            .expect("join")
            .expect("list");
        assert_eq!(got.items.len(), 1);
        // Reserved until the list is dropped (after it has been encoded).
        assert!(budget.used() >= 200_000, "used {}", budget.used());
        drop(got);
        assert_eq!(budget.used(), 0);
        held = Reservation::new(&budget);
        assert!(held.try_add(BUDGET as i64));
    }
}

/// A status filter lists only the steps in those statuses and reserves only
/// their size: the open steps of a run with a large history fit in a budget
/// the whole history does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_steps_by_status_loads_only_those_steps() {
    const BUDGET: u64 = 1024 * 1024;
    let h = open_configured(tempfile::tempdir().expect("tempdir"), Clock::System, |c| {
        c.task_budget_bytes = BUDGET
    })
    .await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let id = task.run.summary.id.clone();
    let big = format!("\"{}\"", "x".repeat(200_000));
    h.complete_step(&task, "big", &big).await.expect("step");
    h.fail_step(&task, "call", 1, Some(60_000))
        .await
        .expect("retrying");
    h.wait_signal(&task, "approval", "decision", None)
        .await
        .expect("waiting");
    h.complete_step(&task, "small", "1").await.expect("step");
    let list = |statuses: Vec<StepStatus>, after_seq: Option<i64>| {
        let engine = h.engine.clone();
        let id = id.clone();
        async move {
            let params = ListStepsParams {
                after_seq,
                status: Some(statuses),
            };
            let steps = engine.list_steps_with(&id, params).await.expect("steps");
            steps
                .items
                .iter()
                .map(|s| s.key.clone())
                .collect::<Vec<_>>()
        }
    };
    let open = vec![StepStatus::Waiting, StepStatus::Retrying];
    // Creation order; duplicates and order of the filter do not matter.
    assert_eq!(list(open.clone(), None).await, ["call", "approval"]);
    assert_eq!(
        list(
            vec![
                StepStatus::Retrying,
                StepStatus::Waiting,
                StepStatus::Retrying
            ],
            None
        )
        .await,
        ["call", "approval"]
    );
    assert_eq!(
        list(vec![StepStatus::Completed], None).await,
        ["big", "small"]
    );
    assert_eq!(list(StepStatus::ALL.to_vec(), None).await.len(), 4);
    // With after_seq, both filters apply: open steps have no seq.
    assert!(list(open.clone(), Some(0)).await.is_empty());
    assert_eq!(list(vec![StepStatus::Completed], Some(1)).await, ["small"]);
    // While the budget has room for the open steps only, they are listed
    // at once and the whole history waits.
    let budget = Arc::clone(&h.engine.inner.task_budget);
    let mut held = Reservation::new(&budget);
    assert!(held.try_add(BUDGET as i64 - 100_000));
    let open_steps = tokio::time::timeout(Duration::from_secs(2), list(open, None))
        .await
        .expect("the open steps fit");
    assert_eq!(open_steps.len(), 2);
    let engine = h.engine.clone();
    let all = tokio::spawn(async move {
        engine
            .list_steps_with(&id, ListStepsParams::default())
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!all.is_finished(), "the whole history does not fit");
    drop(held);
    let all = tokio::time::timeout(Duration::from_secs(5), all)
        .await
        .expect("listed once there was room")
        .expect("join")
        .expect("list");
    assert_eq!(all.items.len(), 4);
    assert_eq!(
        code(
            h.engine
                .list_steps_with(
                    "no-such-run",
                    ListStepsParams {
                        status: Some(vec![StepStatus::Waiting]),
                        ..ListStepsParams::default()
                    }
                )
                .await
        ),
        ErrorCode::NotFound
    );
}

/// Poll and `wait_runs` responses are encoded into buffers sized from
/// their reservations: large enough, without much to spare.
#[tokio::test]
async fn response_size_hints_cover_the_encoded_responses() {
    use crate::http::json::SizeHint as _;
    let h = manual().await;
    h.engine
        .start_run(StartRunRequest {
            input: Some(json(&format!("\"{}\"", "i".repeat(10_000)))),
            ..start_req("wf")
        })
        .await
        .expect("start");
    let task = h.claim("wf").await;
    let id = task.run.summary.id.clone();
    for i in 0..200 {
        let output = format!("{{\"n\":{i},\"text\":\"{}\"}}", "o".repeat(i * 10));
        h.complete_step(&task, &format!("step-{i}"), &output)
            .await
            .expect("step");
    }
    h.engine
        .release_run(
            &id,
            ReleaseRunRequest {
                lease_id: task.lease_id.clone(),
                delay_ms: None,
            },
        )
        .await
        .expect("release");
    let polled = h.engine.poll(poll_req(&["wf"], 1, 0)).await.expect("poll");
    assert_eq!(polled.tasks.len(), 1);
    let encoded = serde_json::to_vec(&polled).expect("encode").len();
    let hint = polled.size_hint();
    assert!(hint >= encoded, "hint {hint} < {encoded}");
    assert!(
        hint <= encoded + encoded / 5 + 2048,
        "hint {hint} for {encoded}"
    );

    let task = polled.tasks.into_iter().next().expect("task");
    let output = format!("\"{}\"", "r".repeat(50_000));
    h.complete_run(&task, &output).await.expect("complete");
    let waited = h
        .engine
        .wait_runs(wait_req(&[&id, "no-such-run"], 0))
        .await
        .expect("wait");
    assert_eq!(waited.runs.len(), 1);
    let encoded = serde_json::to_vec(&waited).expect("encode").len();
    let hint = waited.size_hint();
    assert!(hint >= encoded, "hint {hint} < {encoded}");
    assert!(
        hint <= encoded + encoded / 5 + 2048,
        "hint {hint} for {encoded}"
    );
    drop(waited);

    for params in [
        ListStepsParams::default(),
        ListStepsParams {
            after_seq: Some(0),
            ..ListStepsParams::default()
        },
        ListStepsParams {
            after_seq: Some(150),
            ..ListStepsParams::default()
        },
        ListStepsParams {
            status: Some(vec![StepStatus::Completed]),
            after_seq: Some(150),
        },
    ] {
        let steps = h.engine.list_steps_with(&id, params).await.expect("steps");
        let encoded = serde_json::to_vec(&steps).expect("encode").len();
        let hint = steps.size_hint();
        assert!(hint >= encoded, "hint {hint} < {encoded}");
        assert!(
            hint <= encoded + encoded / 5 + 2048,
            "hint {hint} for {encoded}"
        );
    }
}

#[tokio::test]
async fn wait_runs_validation() {
    let h = system().await;
    let too_many: Vec<String> = (0..1_001).map(|i| format!("r{i}")).collect();
    let long = "r".repeat(129);
    let cases = [
        ("no ids", wait_req(&[], 0)),
        (
            "too many ids",
            WaitRunsRequest {
                run_ids: too_many,
                timeout_ms: None,
            },
        ),
        ("empty id", wait_req(&[""], 0)),
        ("long id", wait_req(&[&long], 0)),
        ("control character", wait_req(&["a\nb"], 0)),
        ("timeout", wait_req(&["a"], 60_001)),
    ];
    for (desc, req) in cases {
        assert_eq!(
            code(h.engine.wait_runs(req).await),
            ErrorCode::InvalidRequest,
            "{desc}"
        );
    }
    let max: Vec<String> = (0..1_000).map(|i| format!("r{i}")).collect();
    let all_missing = h
        .engine
        .wait_runs(WaitRunsRequest {
            run_ids: max,
            timeout_ms: None,
        })
        .await
        .expect("1000 ids are fine");
    assert_eq!(all_missing.missing.len(), 1_000);
}

// ----- deregister_worker ------------------------------------------------------

fn poll_as(worker_id: &str, workflows: &[&str], max_tasks: u32, wait_ms: u64) -> PollRequest {
    PollRequest {
        worker_id: worker_id.to_owned(),
        ..poll_req(workflows, max_tasks, wait_ms)
    }
}

fn deregister(worker_id: &str) -> DeregisterWorkerRequest {
    DeregisterWorkerRequest {
        worker_id: worker_id.to_owned(),
    }
}

#[tokio::test]
async fn deregister_worker_releases_its_runs() {
    let h = manual().await;
    for _ in 0..4 {
        h.start("wf").await;
    }
    let mine = h
        .engine
        .poll(poll_as("leaving", &["wf"], 3, 0))
        .await
        .expect("poll")
        .tasks;
    assert_eq!(mine.len(), 3);
    let theirs = h
        .engine
        .poll(poll_as("staying", &["wf"], 1, 0))
        .await
        .expect("poll")
        .tasks;
    assert_eq!(theirs.len(), 1);
    // A suspended run of the leaving worker is not leased: left alone.
    h.sleep(&mine[2], "nap", 60_000).await.expect("sleep");
    h.suspend(&mine[2]).await.expect("suspend");

    h.advance(5);
    let released = h
        .engine
        .deregister_worker(deregister("leaving"))
        .await
        .expect("deregister")
        .released;
    let mut expected = vec![
        mine[0].run.summary.id.clone(),
        mine[1].run.summary.id.clone(),
    ];
    expected.sort_unstable();
    let mut got = released.clone();
    got.sort_unstable();
    assert_eq!(got, expected);
    for id in &released {
        let run = h.run(id).await;
        assert_eq!(run.summary.status, RunStatus::Pending);
        assert_eq!(ms(&run.summary.wake_at), Some(h.now()));
        assert_eq!(run.summary.lease_expires_at, None);
        assert_eq!(run.summary.worker_id.as_deref(), Some("leaving"));
        let events = h
            .engine
            .list_events(id, ListEventsParams::default())
            .await
            .expect("events");
        let last = events.items.last().expect("event");
        assert_eq!(last.event_type, RunEventType::RunReleased);
        assert_eq!(
            text(&last.data),
            Some(r#"{"reason":"worker deregistered"}"#)
        );
    }
    // The old lease is gone; the run resumes on another worker.
    assert_eq!(
        code(h.complete_step(&mine[0], "k", "1").await),
        ErrorCode::LeaseLost
    );
    assert_eq!(
        h.run(&mine[2].run.summary.id).await.summary.status,
        RunStatus::Suspended
    );
    assert_eq!(
        h.run(&theirs[0].run.summary.id).await.summary.status,
        RunStatus::Running
    );
    let workers = h.engine.list_workers().await.expect("workers").items;
    let names: Vec<&str> = workers.iter().map(|w| w.worker_id.as_str()).collect();
    assert_eq!(names, vec!["staying"]);
    let again = h.engine.poll(poll_as("staying", &["wf"], 10, 0)).await;
    assert_eq!(again.expect("poll").tasks.len(), 2);

    // Unknown workers are fine; invalid ids are not.
    let none = h
        .engine
        .deregister_worker(deregister("never-seen"))
        .await
        .expect("deregister");
    assert!(none.released.is_empty());
    assert_eq!(
        code(h.engine.deregister_worker(deregister("")).await),
        ErrorCode::InvalidRequest
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polls_in_flight_of_a_deregistered_worker_lease_nothing() {
    let h = system().await;
    let engine = h.engine.clone();
    let poller =
        tokio::spawn(async move { engine.poll(poll_as("leaving", &["wf"], 1, 10_000)).await });
    for _ in 0..200 {
        if h.engine.gauges().await.expect("gauges").poll_waiters == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.engine.gauges().await.expect("gauges").poll_waiters, 1);
    let released = h
        .engine
        .deregister_worker(deregister("leaving"))
        .await
        .expect("deregister");
    assert!(released.released.is_empty());
    // A run arriving now wakes the abandoned poll, which must not take it.
    let run = h.start("wf").await.summary.id;
    let tasks = tokio::time::timeout(Duration::from_secs(5), poller)
        .await
        .expect("the poll ended")
        .expect("join")
        .expect("poll")
        .tasks;
    assert!(tasks.is_empty());
    assert_eq!(h.run(&run).await.summary.status, RunStatus::Pending);

    // Same for a claim that raced with the deregistration: decided inside
    // the write job.
    let (spec, _) = h
        .engine
        .inner
        .validate_poll(poll_as("racing", &["wf"], 1, 0))
        .expect("valid");
    let since = h.engine.inner.departures.current();
    h.engine
        .deregister_worker(deregister("racing"))
        .await
        .expect("deregister");
    let claimed = h
        .engine
        .inner
        .claim_detached(Arc::new(spec), since)
        .await
        .expect("claim");
    assert!(matches!(claimed, Claimed::Idle { .. }));

    // A poll started afterwards (the worker id came back) works normally.
    let tasks = h
        .engine
        .poll(poll_as("leaving", &["wf"], 1, 0))
        .await
        .expect("poll")
        .tasks;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run.summary.id, run);
}

// ----- schedules --------------------------------------------------------------

#[tokio::test]
async fn schedule_upsert_semantics() {
    let h = manual().await;
    let (s, created) = h
        .upsert("every-minute", "* * * * *", |_| {})
        .await
        .expect("create");
    assert!(created);
    assert_eq!(s.timezone, "UTC");
    assert_eq!(s.queue, DEFAULT_QUEUE);
    assert_eq!(s.overlap_policy, OverlapPolicy::Skip);
    assert_eq!(s.catchup_window_ms, DAY);
    assert!(!s.paused);
    assert_eq!(ms(&s.next_fire_at), Some(t0() + 30_000));
    assert_eq!(text(&s.input), Some(r#"{"from":"schedule"}"#));

    // Re-declaring an unchanged schedule keeps the next fire time.
    h.advance(45_000);
    let (s, created) = h
        .upsert("every-minute", "* * * * *", |_| {})
        .await
        .expect("update");
    assert!(!created);
    assert_eq!(ms(&s.next_fire_at), Some(t0() + 30_000));
    assert_eq!(s.created_at.timestamp_millis(), t0());

    // A cron change recomputes it from now (00:01:15).
    let (s, _) = h
        .upsert("every-minute", "*/5 * * * *", |_| {})
        .await
        .expect("update");
    assert_eq!(ms(&s.next_fire_at), Some(t0() - 30_000 + 5 * MINUTE));

    let (s, _) = h
        .upsert("every-minute", "*/5 * * * *", |r| r.paused = Some(true))
        .await
        .expect("pause");
    assert!(s.paused);
    assert_eq!(s.next_fire_at, None);
    let (s, _) = h
        .upsert("every-minute", "*/5 * * * *", |_| {})
        .await
        .expect("keep paused");
    assert!(s.paused);
    assert_eq!(s.next_fire_at, None);
    let (s, _) = h
        .upsert("every-minute", "*/5 * * * *", |r| r.paused = Some(false))
        .await
        .expect("unpause");
    assert!(!s.paused);
    assert_eq!(ms(&s.next_fire_at), Some(t0() - 30_000 + 5 * MINUTE));

    let (s, _) = h
        .upsert("seconds", "*/10 * * * * *", |_| {})
        .await
        .expect("6 fields");
    assert_eq!(ms(&s.next_fire_at), Some(h.now() + 5_000));
    let (s, _) = h.upsert("hourly", "@hourly", |_| {}).await.expect("macro");
    assert_eq!(ms(&s.next_fire_at), Some(t0() - 30_000 + 60 * MINUTE));
    let (s, _) = h
        .upsert("created-paused", "@daily", |r| r.paused = Some(true))
        .await
        .expect("paused");
    assert!(s.paused && s.next_fire_at.is_none());

    let list = h.engine.list_schedules().await.expect("list").items;
    let ids: Vec<_> = list.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["created-paused", "every-minute", "hourly", "seconds"]
    );
}

/// Adjusts an upsert request in a table-driven test.
type Customize = fn(&mut UpsertScheduleRequest);

#[tokio::test]
async fn schedule_validation() {
    let h = manual().await;
    let bad: Vec<(&str, &str, Customize)> = vec![
        ("has space", "* * * * *", |_| {}),
        ("", "* * * * *", |_| {}),
        ("ok", "not a cron", |_| {}),
        ("ok", "* * * * * * *", |_| {}),
        ("ok", "@reboot", |_| {}),
        ("ok", "0 0 30 2 *", |_| {}),
        ("ok", "* * * * *", |r| {
            r.timezone = Some("Mars/Olympus".to_owned())
        }),
        ("ok", "* * * * *", |r| r.workflow = String::new()),
        ("ok", "* * * * *", |r| r.queue = Some(String::new())),
        ("ok", "* * * * *", |r| r.timeout_ms = Some(0)),
        ("ok", "* * * * *", |r| r.catchup_window_ms = Some(-1)),
    ];
    for (id, cron, f) in bad {
        assert_eq!(
            code(h.upsert(id, cron, f).await),
            ErrorCode::InvalidRequest,
            "{id:?} {cron:?}"
        );
    }
    assert!(
        h.engine
            .list_schedules()
            .await
            .expect("list")
            .items
            .is_empty()
    );
}

#[tokio::test]
async fn schedules_fire_with_idempotency_keys_and_overlap_policy() {
    let h = manual().await;
    h.upsert("s1", "* * * * *", |r| r.timeout_ms = Some(DAY))
        .await
        .expect("create");
    h.tick().await;
    assert!(h.runs_of_schedule("s1").await.is_empty(), "not due yet");

    // 00:01:00
    h.advance(30_000);
    h.tick().await;
    let runs = h.runs_of_schedule("s1").await;
    assert_eq!(runs.len(), 1);
    let first_fire = t0() + 30_000;
    assert_eq!(
        runs[0].idempotency_key.as_deref(),
        Some(format!("schedule:s1:{first_fire}").as_str())
    );
    assert_eq!(runs[0].workflow, "tick");
    assert_eq!(runs[0].timeout_ms, Some(DAY));
    let s = h.engine.get_schedule("s1").await.expect("get");
    assert_eq!(ms(&s.last_fire_at), Some(first_fire));
    assert_eq!(s.last_run_id.as_deref(), Some(runs[0].id.as_str()));
    assert_eq!(ms(&s.next_fire_at), Some(first_fire + MINUTE));
    assert_eq!(h.metrics().schedule_fires.get(), 1);

    // 00:02:00: the previous run is still pending -> skipped.
    h.advance(MINUTE);
    h.tick().await;
    assert_eq!(h.runs_of_schedule("s1").await.len(), 1);
    assert_eq!(h.metrics().schedule_skips.get(), 1);
    let s = h.engine.get_schedule("s1").await.expect("get");
    assert_eq!(ms(&s.next_fire_at), Some(first_fire + 2 * MINUTE));
    assert_eq!(ms(&s.last_fire_at), Some(first_fire));

    // 00:03:00 after the run finished -> fires again.
    h.cancel(&runs[0].id, None).await.expect("cancel");
    h.advance(MINUTE);
    h.tick().await;
    assert_eq!(h.runs_of_schedule("s1").await.len(), 2);

    // With overlap allowed runs pile up.
    h.upsert("s1", "* * * * *", |r| {
        r.overlap_policy = Some(OverlapPolicy::Allow)
    })
    .await
    .expect("update");
    h.advance(MINUTE);
    h.tick().await;
    assert_eq!(h.runs_of_schedule("s1").await.len(), 3);
    assert_eq!(h.metrics().schedule_fires.get(), 3);
}

#[tokio::test]
async fn a_schedule_timeout_past_the_timestamp_range_is_rejected() {
    let h = manual().await;
    let max = validate::MAX_TIMESTAMP_MS;
    let err = h
        .upsert("s", "* * * * *", |r| r.timeout_ms = Some(max - 1_000))
        .await
        .expect_err("the deadline of the first run would overflow");
    assert_eq!(err.code(), ErrorCode::InvalidRequest);
    assert!(err.to_string().contains("timeout_ms"), "{err}");
    // Paused: checked against the time of the upsert.
    assert_eq!(
        code(
            h.upsert("s", "* * * * *", |r| {
                r.timeout_ms = Some(max - 1_000);
                r.paused = Some(true);
            })
            .await
        ),
        ErrorCode::InvalidRequest
    );
    h.upsert("s", "* * * * *", |r| r.timeout_ms = Some(DAY))
        .await
        .expect("fits");
}

#[tokio::test]
async fn an_occurrence_whose_run_cannot_be_built_is_skipped() {
    let h = manual().await;
    h.upsert("s", "* * * * *", |_| {}).await.expect("create");
    // A definition stored before the upsert check (or the clock moved on):
    // the run deadline of this occurrence overflows.
    let path = h.dir.path().join("test.db");
    let timeout = validate::MAX_TIMESTAMP_MS - t0();
    tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open(path).expect("open");
        conn.execute("UPDATE schedules SET timeout_ms = ?1", [timeout])
            .expect("update");
    })
    .await
    .expect("join");
    h.advance(30_000);
    h.tick().await;
    assert!(h.runs_of_schedule("s").await.is_empty());
    assert_eq!(h.metrics().schedule_skips.get(), 1);
    let s = h.engine.get_schedule("s").await.expect("get");
    assert_eq!(ms(&s.next_fire_at), Some(t0() + 30_000 + MINUTE));
}

#[tokio::test]
async fn missed_fires_outside_the_catchup_window_are_skipped() {
    let h = manual().await;
    h.upsert("s", "0 * * * *", |r| r.catchup_window_ms = Some(1_000))
        .await
        .expect("create");
    let first = t0() - 30_000 + 60 * MINUTE;
    // Down for a while: the latest occurrence (05:00) is 5 minutes old.
    h.advance(first - h.now() + 4 * 60 * MINUTE + 5 * MINUTE);
    h.tick().await;
    assert!(h.runs_of_schedule("s").await.is_empty());
    assert_eq!(h.metrics().schedule_skips.get(), 1);
    let s = h.engine.get_schedule("s").await.expect("get");
    assert_eq!(ms(&s.next_fire_at), Some(first + 5 * 60 * MINUTE));

    // Within the window only the latest missed occurrence fires, once.
    h.upsert("s", "0 * * * *", |r| {
        r.catchup_window_ms = Some(3 * 60 * MINUTE)
    })
    .await
    .expect("update");
    h.advance(2 * 60 * MINUTE);
    h.tick().await;
    let runs = h.runs_of_schedule("s").await;
    assert_eq!(runs.len(), 1);
    let latest = first + 6 * 60 * MINUTE;
    assert_eq!(
        runs[0].idempotency_key.as_deref(),
        Some(format!("schedule:s:{latest}").as_str())
    );
}

#[tokio::test]
async fn overlap_skip_considers_every_unfinished_run_of_the_schedule() {
    let h = manual().await;
    h.upsert("s", "* * * * *", |_| {}).await.expect("create");
    // 00:01:00 fires R1, which stays pending.
    h.advance(30_000);
    h.tick().await;
    let fired = h.runs_of_schedule("s").await;
    assert_eq!(fired.len(), 1);
    // A manual trigger replaces `last_run_id` and finishes.
    let manual_run = h.engine.trigger_schedule("s").await.expect("trigger");
    h.cancel(&manual_run.run.summary.id, None)
        .await
        .expect("cancel");
    // 00:02:00: R1 is still pending, so the occurrence is skipped.
    h.advance(MINUTE);
    h.tick().await;
    let runs = h.runs_of_schedule("s").await;
    assert_eq!(runs.len(), 2, "no new run while R1 is unfinished");
    assert_eq!(h.metrics().schedule_skips.get(), 1);

    // Once every run finished the schedule fires again.
    h.cancel(&fired[0].id, None).await.expect("cancel");
    h.advance(MINUTE);
    h.tick().await;
    assert_eq!(h.runs_of_schedule("s").await.len(), 3);
}

#[tokio::test]
async fn small_catchup_windows_tolerate_timer_latency() {
    let h = manual().await;
    // `0` means "do not catch up after downtime", not "never fire": the
    // timer loop always wakes up a little after the occurrence.
    for (id, window) in [("zero", 0), ("tiny", 5)] {
        h.upsert(id, "* * * * *", |r| {
            r.overlap_policy = Some(OverlapPolicy::Allow);
            r.catchup_window_ms = Some(window);
        })
        .await
        .expect("create");
    }
    // 00:01:00.250 and 00:02:03: ordinary timer-loop latency.
    h.advance(30_000 + 250);
    h.tick().await;
    h.advance(MINUTE + 2_750);
    h.tick().await;
    for id in ["zero", "tiny"] {
        assert_eq!(h.runs_of_schedule(id).await.len(), 2, "{id}");
    }
    assert_eq!(h.metrics().schedule_skips.get(), 0);

    // Real downtime (the latest occurrence is more than a minute old) is
    // still skipped.
    h.upsert("hourly", "0 * * * *", |r| r.catchup_window_ms = Some(0))
        .await
        .expect("create");
    h.advance(60 * MINUTE + 5 * MINUTE);
    h.tick().await;
    assert!(h.runs_of_schedule("hourly").await.is_empty());
    assert!(h.metrics().schedule_skips.get() >= 1);
}

#[tokio::test]
async fn schedule_timezones() {
    let h = manual().await;
    // 2026-01-01T00:00:30Z is 09:00:30 in Tokyo: the next 09:00 is tomorrow.
    let (s, _) = h
        .upsert("tokyo", "0 9 * * *", |r| {
            r.timezone = Some("Asia/Tokyo".to_owned())
        })
        .await
        .expect("create");
    assert_eq!(s.timezone, "Asia/Tokyo");
    assert_eq!(ms(&s.next_fire_at), Some(t0() - 30_000 + DAY));
    let (s, _) = h
        .upsert("ny", "0 9 * * *", |r| {
            r.timezone = Some("America/New_York".to_owned())
        })
        .await
        .expect("create");
    // 09:00 EST = 14:00 UTC.
    assert_eq!(ms(&s.next_fire_at), Some(t0() - 30_000 + 14 * 60 * MINUTE));
    // Changing only the time zone recomputes the next fire time.
    let (s, _) = h.upsert("ny", "0 9 * * *", |_| {}).await.expect("to UTC");
    assert_eq!(ms(&s.next_fire_at), Some(t0() - 30_000 + 9 * 60 * MINUTE));
}

#[tokio::test]
async fn pause_resume_trigger_and_delete_schedules() {
    let h = manual().await;
    h.upsert("s", "* * * * *", |_| {}).await.expect("create");
    let paused = h.pause("s", None).await.expect("pause");
    assert!(paused.paused);
    assert_eq!(paused.next_fire_at, None);
    let again = h.pause("s", None).await.expect("pause again");
    assert_eq!(again.updated_at, paused.updated_at);
    h.advance(10 * MINUTE);
    h.tick().await;
    assert!(h.runs_of_schedule("s").await.is_empty());

    let resumed = h.engine.resume_schedule("s").await.expect("resume");
    assert!(!resumed.paused);
    let expected_next = t0() + 30_000 + 10 * MINUTE;
    assert_eq!(ms(&resumed.next_fire_at), Some(expected_next));
    let again = h.engine.resume_schedule("s").await.expect("resume again");
    assert_eq!(ms(&again.next_fire_at), Some(expected_next));

    h.pause("s", None).await.expect("pause");
    let triggered = h.engine.trigger_schedule("s").await.expect("trigger");
    assert!(triggered.created);
    assert_eq!(triggered.run.summary.schedule_id.as_deref(), Some("s"));
    assert_eq!(triggered.run.summary.idempotency_key, None);
    assert_eq!(text(&triggered.run.input), Some(r#"{"from":"schedule"}"#));
    let s = h.engine.get_schedule("s").await.expect("get");
    assert_eq!(
        s.last_run_id.as_deref(),
        Some(triggered.run.summary.id.as_str())
    );
    assert_eq!(s.last_fire_at, None);
    // Triggering ignores the overlap policy.
    assert!(
        h.engine
            .trigger_schedule("s")
            .await
            .expect("trigger")
            .created
    );

    h.engine.delete_schedule("s").await.expect("delete");
    assert_eq!(code(h.engine.get_schedule("s").await), ErrorCode::NotFound);
    assert_eq!(
        code(h.engine.delete_schedule("s").await),
        ErrorCode::NotFound
    );
    assert_eq!(code(h.pause("s", None).await), ErrorCode::NotFound);
    assert_eq!(
        code(h.engine.resume_schedule("s").await),
        ErrorCode::NotFound
    );
    assert_eq!(
        code(h.engine.trigger_schedule("s").await),
        ErrorCode::NotFound
    );
    // Runs keep their schedule id.
    assert_eq!(h.runs_of_schedule("s").await.len(), 2);
}

#[tokio::test]
async fn a_pause_reason_is_kept_until_the_schedule_is_resumed() {
    let h = manual().await;
    let (s, _) = h.upsert("s", "* * * * *", |_| {}).await.expect("create");
    assert_eq!(s.paused_reason, None);
    let paused = h.pause("s", Some("disk migration")).await.expect("pause");
    assert!(paused.paused);
    assert_eq!(paused.paused_reason.as_deref(), Some("disk migration"));
    assert_eq!(
        h.engine.get_schedule("s").await.expect("get").paused_reason,
        paused.paused_reason
    );
    // Pausing again: without a reason keeps it, a new one replaces it.
    h.advance(MINUTE);
    let again = h.pause("s", None).await.expect("pause again");
    assert_eq!(again.paused_reason.as_deref(), Some("disk migration"));
    assert_eq!(again.updated_at, paused.updated_at, "unchanged");
    let again = h.pause("s", Some("disk migration")).await.expect("same");
    assert_eq!(again.updated_at, paused.updated_at, "unchanged");
    let replaced = h.pause("s", Some("reindexing")).await.expect("replace");
    assert_eq!(replaced.paused_reason.as_deref(), Some("reindexing"));
    assert_eq!(ms(&Some(replaced.updated_at)), Some(h.now()));
    // Re-declaring the paused schedule keeps it; resuming clears it.
    let (s, _) = h
        .upsert("s", "* * * * *", |r| r.paused = Some(true))
        .await
        .expect("redeclare");
    assert_eq!(s.paused_reason.as_deref(), Some("reindexing"));
    let (s, _) = h.upsert("s", "* * * * *", |_| {}).await.expect("keep");
    assert_eq!(s.paused_reason.as_deref(), Some("reindexing"));
    let resumed = h.engine.resume_schedule("s").await.expect("resume");
    assert_eq!(resumed.paused_reason, None);
    // A pause without a reason has none; unpausing by upsert clears it too.
    assert_eq!(h.pause("s", None).await.expect("pause").paused_reason, None);
    h.pause("s", Some("again")).await.expect("pause");
    let (s, _) = h
        .upsert("s", "* * * * *", |r| r.paused = Some(false))
        .await
        .expect("unpause");
    assert!(!s.paused);
    assert_eq!(s.paused_reason, None);

    for reason in [String::new(), "a\nb".to_owned(), "x".repeat(1025)] {
        assert_eq!(
            code(h.pause("s", Some(&reason)).await),
            ErrorCode::InvalidRequest
        );
    }
    let long = "é".repeat(1024);
    let paused = h.pause("s", Some(&long)).await.expect("1024 characters");
    assert_eq!(paused.paused_reason, Some(long));
    assert_eq!(
        code(h.pause("missing", Some("x")).await),
        ErrorCode::NotFound
    );
}

// ----- retention, listing, stats ------------------------------------------------

#[tokio::test]
async fn retention_purges_old_terminal_runs() {
    let h = manual().await;
    h.start("wf").await;
    let old = h.claim("wf").await;
    h.complete_step(&old, "a", "1").await.expect("step");
    h.signal(&old.run.summary.id, "s", "1", None)
        .await
        .expect("signal");
    h.complete_run(&old, "1").await.expect("complete");
    h.advance(10 * DAY);
    h.start("wf").await;
    let recent = h.claim("wf").await;
    h.complete_run(&recent, "2").await.expect("complete");
    let pending = h.start("wf").await;

    h.advance(20 * DAY + 1);
    h.tick().await;
    assert_eq!(
        code(h.engine.get_run(&old.run.summary.id).await),
        ErrorCode::NotFound
    );
    h.run(&recent.run.summary.id).await;
    h.run(&pending.summary.id).await;
    assert_eq!(h.metrics().runs_purged.get(), 1);
    let orphans: i64 = h
        .engine
        .inner
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT (SELECT COUNT(*) FROM steps) + (SELECT COUNT(*) FROM signals) \
                 + (SELECT COUNT(*) FROM events WHERE run_id NOT IN (SELECT id FROM runs))",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .expect("count");
    assert_eq!(orphans, 0, "steps, signals and events cascade");
}

#[tokio::test]
async fn retention_backlog_is_purged_over_several_passes() {
    let h = manual().await;
    let old = 2_500i64;
    let expired_at = h.now() - 40 * DAY;
    h.engine
        .inner
        .write(move |tx| {
            tx.conn.execute(
                "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?1) \
                 INSERT INTO runs (id, workflow, queue, status, created_at, updated_at, \
                 completed_at) SELECT printf('old-%06d', x), 'wf', 'default', 'completed', \
                 ?2, ?2, ?2 FROM n",
                rusqlite::params![old, expired_at],
            )?;
            tx.conn.execute(
                "INSERT INTO run_inputs (run_id, input) \
                 SELECT id, json_quote(hex(randomblob(2000))) FROM runs WHERE id LIKE 'old-%'",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("insert finished runs");
    // A worker died: its lease expires while the backlog is being purged.
    h.start("wf").await;
    let task = h.claim("wf").await;
    h.advance(31_000);

    let mut state = TimerState::new(h.now());
    let next = h
        .engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    let per_pass = (timers::PURGE_BATCHES_PER_PASS * timers::PURGE_BATCH) as u64;
    assert_eq!(h.metrics().runs_purged.get(), per_pass);
    assert_eq!(
        h.run(&task.run.summary.id).await.summary.status,
        RunStatus::Pending,
        "lease expiry is not held up by the purge"
    );
    assert!(next <= h.now(), "the backlog continues right away");

    let pages = |h: &Harness| {
        let inner = h.engine.inner.clone();
        async move {
            inner
                .read(|conn| {
                    let free: i64 =
                        conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
                    let total: i64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
                    Ok((free, total))
                })
                .await
                .expect("pragmas")
        }
    };
    let mut passes = 1;
    while state.housekeeping_due(h.now()) {
        h.engine
            .inner
            .run_timers(&mut state)
            .await
            .expect("timer pass");
        passes += 1;
        assert!(passes < 100, "housekeeping does not converge");
    }
    assert_eq!(h.metrics().runs_purged.get(), old as u64);
    // The freed space went back to the file system, except a small reserve.
    let (free, total) = pages(&h).await;
    assert!(
        free <= 1_024.max(total / 16),
        "free {free} of {total} pages"
    );
    assert!(total < 1_000, "file still holds {total} pages");
}

/// Asserts that the trigger-maintained tables agree with a full recount:
/// `run_counts` with the runs per workflow and status, `history_bytes` with
/// the steps of each run.
async fn assert_derived_counters(h: &Harness) {
    let (counts, recount, history, recomputed) = h
        .engine
        .inner
        .read(|conn| {
            let rows = |sql: &str| -> Result<Vec<(String, String, i64)>> {
                Ok(conn
                    .prepare(sql)?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            };
            let sizes = |sql: &str| -> Result<Vec<(String, i64)>> {
                Ok(conn
                    .prepare(sql)?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            };
            Ok((
                rows("SELECT workflow, status, n FROM run_counts WHERE n > 0 ORDER BY 1, 2")?,
                rows("SELECT workflow, status, COUNT(*) FROM runs GROUP BY 1, 2 ORDER BY 1, 2")?,
                sizes("SELECT id, history_bytes FROM runs ORDER BY id")?,
                sizes(concat!(
                    "SELECT r.id, COALESCE((SELECT SUM(",
                    rows::step_size_sql!(),
                    ") FROM steps WHERE run_id = r.id), 0) FROM runs r ORDER BY r.id"
                ))?,
            ))
        })
        .await
        .expect("recount");
    assert_eq!(counts, recount, "run_counts");
    assert_eq!(history, recomputed, "history_bytes");
    assert_step_seqs(h).await;
}

/// Asserts that every run's resolved steps are numbered exactly
/// `1..=runs.step_seq` and that open steps have no `seq`.
async fn assert_step_seqs(h: &Harness) {
    let bad: Vec<String> = h
        .engine
        .inner
        .read(|conn| {
            Ok(conn
                .prepare(
                    "SELECT run_id || '/' || key FROM steps WHERE \
                       (status IN ('completed', 'failed', 'timed_out')) <> (seq IS NOT NULL) \
                     UNION ALL \
                     SELECT r.id FROM runs r LEFT JOIN (SELECT run_id, COUNT(seq) AS n, \
                       COUNT(DISTINCT seq) AS distinct_n, MIN(seq) AS lo, MAX(seq) AS hi \
                       FROM steps GROUP BY run_id) s ON s.run_id = r.id \
                     WHERE r.step_seq <> COALESCE(s.n, 0) \
                       OR r.step_seq <> COALESCE(s.distinct_n, 0) \
                       OR r.step_seq <> COALESCE(s.hi, 0) OR COALESCE(s.lo, 1) < 1",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .expect("check seqs");
    assert!(bad.is_empty(), "step seq invariant violated by {bad:?}");
}

/// `(key, seq)` of a run's steps in creation order.
async fn step_seqs(h: &Harness, run_id: &str) -> Vec<(String, Option<i64>)> {
    h.engine
        .list_steps(run_id)
        .await
        .expect("list steps")
        .items
        .into_iter()
        .map(|s| (s.key, s.seq))
        .collect()
}

#[tokio::test]
async fn every_step_resolution_takes_the_next_seq_of_its_run() {
    let h = manual().await;
    h.start("parent").await;
    let task = h.claim("parent").await;
    let pid = task.run.summary.id.clone();

    // Open steps have no seq.
    let open = [
        h.fail_step(&task, "flaky", 1, Some(1_000))
            .await
            .expect("retrying"),
        h.wait_signal(&task, "sig", "go", None).await.expect("wait"),
        h.sleep(&task, "nap", 60_000).await.expect("sleep"),
        h.invoke(&task, "kid", "child").await.expect("invoke"),
        h.invoke(&task, "doomed", "child").await.expect("invoke"),
    ];
    assert!(open.iter().all(|s| s.seq.is_none()), "{open:?}");
    let doomed = open[4].child_run_id.clone().expect("child");

    // complete_step of a new step; repeating it changes nothing.
    let a = h.complete_step(&task, "a", "1").await.expect("a");
    assert_eq!(a.seq, Some(1));
    let again = h.complete_step(&task, "a", "2").await.expect("again");
    assert_eq!(again.seq, Some(1));
    // A child run completing / being cancelled resolves the parent's step.
    let child = h.claim("child").await;
    h.complete_run(&child, "3").await.expect("child done");
    h.cancel(&doomed, None).await.expect("cancel child");
    assert_eq!(h.step(&pid, "kid").await.seq, Some(2));
    assert_eq!(h.step(&pid, "doomed").await.seq, Some(3));

    // The server clock stepping backwards does not affect the order.
    h.advance(-3_600_000);
    // complete_step of a retrying step.
    let flaky = h.complete_step(&task, "flaky", "4").await.expect("flaky");
    assert_eq!(flaky.seq, Some(4));
    assert!(flaky.completed_at < a.completed_at);
    // fail_step without a retry, of a new and of a retrying step; a
    // duplicate report changes nothing.
    assert_eq!(
        h.fail_step(&task, "bad", 1, None).await.expect("bad").seq,
        Some(5)
    );
    assert_eq!(
        h.fail_step(&task, "bad", 1, None).await.expect("dup").seq,
        Some(5)
    );
    h.fail_step(&task, "flaky2", 1, Some(1))
        .await
        .expect("retrying");
    assert_eq!(
        h.fail_step(&task, "flaky2", 2, None)
            .await
            .expect("failed")
            .seq,
        Some(6)
    );
    // A sleep that is already due completes at once.
    assert_eq!(h.sleep(&task, "zero", 0).await.expect("zero").seq, Some(7));
    // A signal delivered to a waiting step.
    h.signal(&pid, "go", "8", None).await.expect("signal");
    assert_eq!(h.step(&pid, "sig").await.seq, Some(8));
    // A buffered signal consumed by a new wait.
    h.signal(&pid, "early", "9", None).await.expect("buffer");
    let sig2 = h
        .wait_signal(&task, "sig2", "early", None)
        .await
        .expect("consume");
    assert_eq!(sig2.seq, Some(9));
    assert_derived_counters(&h).await;

    // retry_run drops the failed steps and renumbers the rest in order.
    h.fail_run(&task).await.expect("fail run");
    h.engine.retry_run(&pid).await.expect("retry");
    let expected = [
        ("flaky", Some(3)),
        ("sig", Some(5)),
        ("nap", None),
        ("kid", Some(2)),
        ("a", Some(1)),
        ("zero", Some(4)),
        ("sig2", Some(6)),
    ]
    .map(|(k, s)| (k.to_owned(), s));
    assert_eq!(step_seqs(&h, &pid).await, expected);
    assert_derived_counters(&h).await;
    let task = h.claim("parent").await;
    assert_eq!(
        h.complete_step(&task, "after", "10")
            .await
            .expect("after")
            .seq,
        Some(7)
    );
    assert_derived_counters(&h).await;
}

#[tokio::test]
async fn due_timers_are_numbered_in_wake_order_at_claim() {
    let h = manual().await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let id = task.run.summary.id.clone();
    // Created in the order b, a, c; due in the order a / c (same time, `a`
    // created first), b.
    h.sleep(&task, "b", 20_000).await.expect("b");
    h.wait_signal(&task, "a", "go", Some(10_000))
        .await
        .expect("a");
    h.sleep(&task, "c", 10_000).await.expect("c");
    h.sleep(&task, "later", 60_000).await.expect("later");
    h.complete_step(&task, "first", "1").await.expect("first");
    h.suspend(&task).await.expect("suspend");
    h.advance(30_000);

    let task = h.claim("wf").await;
    let seqs: Vec<_> = task
        .steps
        .iter()
        .map(|s| (s.key.as_str(), s.status, s.seq))
        .collect();
    assert_eq!(
        seqs,
        [
            ("b", StepStatus::Completed, Some(4)),
            ("a", StepStatus::TimedOut, Some(2)),
            ("c", StepStatus::Completed, Some(3)),
            ("later", StepStatus::Waiting, None),
            ("first", StepStatus::Completed, Some(1)),
        ]
    );
    // The events follow the same order.
    let events = h
        .engine
        .list_events(&id, ListEventsParams::default())
        .await
        .expect("events")
        .items;
    let started = events
        .iter()
        .rposition(|e| e.event_type == RunEventType::RunStarted)
        .expect("run.started");
    let resolved: Vec<_> = events[started + 1..]
        .iter()
        .map(|e| (e.event_type, e.step_key.as_deref()))
        .collect();
    assert_eq!(
        resolved,
        [
            (RunEventType::StepTimedOut, Some("a")),
            (RunEventType::StepCompleted, Some("c")),
            (RunEventType::StepCompleted, Some("b")),
        ]
    );
    assert_derived_counters(&h).await;
}

#[tokio::test]
async fn derived_counters_follow_every_transition() {
    let h = manual().await;
    // Parent with a child, a signal wait, a sleep and a retried step.
    h.start("parent").await;
    let parent = h.claim("parent").await;
    let pid = parent.run.summary.id.clone();
    h.complete_step(&parent, "a", r#"{"big":"xxxxxxxxxxxxxxxx"}"#)
        .await
        .expect("step");
    h.fail_step(&parent, "b", 1, Some(1_000))
        .await
        .expect("retry");
    h.complete_step(&parent, "b", "2")
        .await
        .expect("retried ok");
    h.fail_step(&parent, "c", 1, None).await.expect("failed");
    h.sleep(&parent, "nap", 60_000).await.expect("sleep");
    h.wait_signal(&parent, "sig", "go", None)
        .await
        .expect("wait");
    h.invoke(&parent, "kid", "child").await.expect("invoke");
    h.suspend(&parent).await.expect("suspend");
    assert_derived_counters(&h).await;
    h.signal(&pid, "go", r#"{"payload":[1,2,3]}"#, None)
        .await
        .expect("signal");
    h.signal(&pid, "buffered", "42", None)
        .await
        .expect("buffer");
    let child = h.claim("child").await;
    h.complete_run(&child, r#"{"child":"output"}"#)
        .await
        .expect("child done");
    assert_derived_counters(&h).await;

    // Terminal transitions, retry (drops the failed step) and deletion.
    let parent = h.claim("parent").await;
    h.wait_signal(&parent, "sig2", "buffered", None)
        .await
        .expect("consume");
    h.fail_run(&parent).await.expect("fail");
    assert_derived_counters(&h).await;
    h.engine.retry_run(&pid).await.expect("retry");
    assert_derived_counters(&h).await;
    h.cancel(&pid, None).await.expect("cancel");
    for _ in 0..3 {
        h.start("other").await;
    }
    h.claim("other").await;
    h.advance(31_000);
    h.tick().await; // lease expiry
    let released = h.claim("other").await;
    h.engine
        .release_run(
            &released.run.summary.id,
            ReleaseRunRequest {
                lease_id: released.lease_id.clone(),
                delay_ms: None,
            },
        )
        .await
        .expect("release");
    h.engine.delete_run(&pid).await.expect("delete");
    assert_derived_counters(&h).await;
    h.advance(40 * DAY);
    h.tick().await; // retention
    assert_derived_counters(&h).await;
    let stats = h.engine.stats().await.expect("stats");
    assert_eq!(stats.runs.pending, 3);
    assert_eq!(stats.runs.completed, 0, "the child was purged");
    let names: Vec<_> = stats
        .workflows
        .iter()
        .map(|w| w.workflow.as_str())
        .collect();
    assert_eq!(names, ["other"]);
}

#[tokio::test]
async fn step_results_beyond_the_history_limit_are_rejected() {
    let h = manual_with(|c| c.max_history_bytes = 10_000).await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let big = format!("\"{}\"", "x".repeat(6_000));
    h.complete_step(&task, "first", &big).await.expect("fits");
    let err = h
        .complete_step(&task, "second", &big)
        .await
        .expect_err("over the limit");
    assert_eq!(err.code(), ErrorCode::PayloadTooLarge);
    assert!(err.to_string().contains("--max-history-bytes"), "{err}");
    // Nothing was stored; the run carries on (the SDK fails the step).
    assert_eq!(
        h.engine
            .list_steps(&task.run.summary.id)
            .await
            .expect("steps")
            .items
            .len(),
        1
    );
    h.fail_step(&task, "second", 1, None)
        .await
        .expect("fail step");
    // Re-sending a result that is already stored is still fine.
    h.complete_step(&task, "first", &big)
        .await
        .expect("idempotent");
    h.complete_run(&task, "1").await.expect("complete");
}

#[tokio::test]
async fn runs_over_the_history_limit_fail_instead_of_being_claimed() {
    let h = manual_with(|c| c.max_history_bytes = 10_000).await;
    h.start("wf").await;
    let task = h.claim("wf").await;
    let id = task.run.summary.id.clone();
    h.wait_signal(&task, "s", "blob", None).await.expect("wait");
    h.suspend(&task).await.expect("suspend");
    // A signal pushes the history over the limit (signals are not rejected).
    let blob = format!("\"{}\"", "y".repeat(20_000));
    h.signal(&id, "blob", &blob, None).await.expect("signal");
    let other = h.start("wf").await;

    let tasks = h.poll(&["wf"], 10).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run.summary.id, other.summary.id);
    let failed = h.run(&id).await;
    assert_eq!(failed.summary.status, RunStatus::Failed);
    let error = failed.summary.error.expect("error");
    assert_eq!(error.name, "HistoryLimitExceeded");
    assert!(h.events(&id).await.contains(&RunEventType::RunFailed));
}

/// An oversized parent and its ready child in the same poll: failing the
/// parent cancels the child, which must then be neither leased nor break the
/// claim (whichever of the two comes first in claim order).
async fn oversized_parent_with_ready_child(child_first: bool) {
    let h = manual_with(|c| c.max_history_bytes = 10_000).await;
    let parent = h.start("p").await;
    let pid = parent.summary.id.clone();
    let task = h.claim("p").await;
    h.invoke(&task, "child", "c").await.expect("invoke");
    h.wait_signal(&task, "s", "blob", None).await.expect("wait");
    h.suspend(&task).await.expect("suspend");
    let child = h.claim("c").await;
    let cid = child.run.summary.id.clone();
    let blob = format!("\"{}\"", "y".repeat(20_000));
    let release = || async {
        h.engine
            .release_run(
                &cid,
                ReleaseRunRequest {
                    lease_id: child.lease_id.clone(),
                    delay_ms: None,
                },
            )
            .await
            .expect("release");
    };
    if child_first {
        release().await;
        h.advance(5);
        h.signal(&pid, "blob", &blob, None).await.expect("signal");
    } else {
        h.signal(&pid, "blob", &blob, None).await.expect("signal");
        h.advance(5);
        release().await;
    }
    let other = h.start("c").await;

    let tasks = h.poll(&["p", "c"], 10).await;
    let ids: Vec<_> = tasks.iter().map(|t| t.run.summary.id.clone()).collect();
    assert_eq!(ids, [other.summary.id]);
    assert_eq!(h.run(&pid).await.summary.status, RunStatus::Failed);
    assert_eq!(h.run(&cid).await.summary.status, RunStatus::Cancelled);
    assert!(
        !h.events(&cid).await[2..].contains(&RunEventType::RunStarted),
        "the cancelled child was not leased again"
    );
    assert_derived_counters(&h).await;
}

#[tokio::test]
async fn an_oversized_parent_before_its_ready_child_does_not_break_the_poll() {
    oversized_parent_with_ready_child(false).await;
}

#[tokio::test]
async fn an_oversized_parent_after_its_ready_child_does_not_lease_the_child() {
    oversized_parent_with_ready_child(true).await;
}

#[tokio::test]
async fn a_poll_stops_leasing_once_its_response_is_large() {
    let h = manual().await;
    let input = format!("\"{}\"", "z".repeat(4 * 1024 * 1024));
    for _ in 0..5 {
        let mut req = start_req("big");
        req.input = Some(json(&input));
        h.engine.start_run(req).await.expect("start");
    }
    let limit = worker::MAX_POLL_BYTES as usize;
    let tasks = h.poll(&["big"], 5).await;
    assert_eq!(tasks.len(), limit.div_ceil(input.len()));
    // The rest is left for the next poll.
    assert_eq!(h.poll(&["big"], 5).await.len(), 5 - tasks.len());
}

/// Tasks being handed out share a server-wide memory budget: a poll that
/// finds no room waits until a response holding it has been serialized.
#[tokio::test]
async fn polls_wait_for_room_in_the_task_budget() {
    let h = open_configured(tempfile::tempdir().expect("tempdir"), Clock::System, |c| {
        c.task_budget_bytes = 10_000;
    })
    .await;
    let input = format!("\"{}\"", "i".repeat(6_000));
    for _ in 0..3 {
        let mut req = start_req("wf");
        req.input = Some(json(&input));
        h.engine.start_run(req).await.expect("start");
    }
    let first = h.engine.poll(poll_req(&["wf"], 1, 0)).await.expect("poll");
    assert_eq!(first.tasks.len(), 1);
    // A second task does not fit while the first response is held.
    let engine = h.engine.clone();
    let second = tokio::spawn(async move { engine.poll(poll_req(&["wf"], 1, 30_000)).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!second.is_finished(), "waits for room");
    let started = std::time::Instant::now();
    drop(first); // serialized and sent
    let second = second.await.expect("join").expect("poll");
    assert_eq!(second.tasks.len(), 1);
    assert!(started.elapsed() < Duration::from_secs(5));
    // One poll takes only what fits (at least one task, whatever its size).
    drop(second);
    let mut req = start_req("wf");
    req.input = Some(json(&format!("\"{}\"", "b".repeat(20_000))));
    h.engine.start_run(req).await.expect("start");
    let both = h.engine.poll(poll_req(&["wf"], 5, 0)).await.expect("poll");
    assert_eq!(both.tasks.len(), 1, "the 6 KB run, not the 20 KB one too");
    drop(both);
    let big = h.engine.poll(poll_req(&["wf"], 5, 0)).await.expect("poll");
    assert_eq!(big.tasks.len(), 1, "larger than the budget, alone");
}

/// Frames in the write-ahead log (pages written since it was last reset).
async fn wal_frames(h: &Harness, reset: bool) -> i64 {
    let path = h.dir.path().join("test.db");
    tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open(path).expect("open");
        let mode = if reset { "TRUNCATE" } else { "PASSIVE" };
        conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |r| r.get(1))
            .expect("checkpoint")
    })
    .await
    .expect("join")
}

#[tokio::test]
async fn resuming_a_run_does_not_rewrite_its_input() {
    let h = manual().await;
    let mut req = start_req("wf");
    req.input = Some(json(&format!("\"{}\"", "i".repeat(256 * 1024))));
    h.engine.start_run(req).await.expect("start");
    wal_frames(&h, true).await;
    for i in 0..5 {
        let task = h.claim("wf").await;
        h.sleep(&task, &format!("nap-{i}"), 1_000)
            .await
            .expect("sleep");
        h.suspend(&task).await.expect("suspend");
        h.advance(1_000);
    }
    // 15 small commits. With the input stored in the row, every claim and
    // suspend rewrote its 64 overflow pages: 640+ frames.
    let frames = wal_frames(&h, false).await;
    assert!(frames < 200, "{frames} WAL frames");
    let task = h.claim("wf").await;
    assert_eq!(text(&task.run.input).map(str::len), Some(256 * 1024 + 2));
}

#[tokio::test]
async fn list_runs_pagination_and_filters() {
    let h = manual().await;
    let mut ids = Vec::new();
    for i in 0..7 {
        ids.push(h.start(if i < 4 { "a" } else { "b" }).await.summary.id);
    }
    ids.reverse();
    let mut seen = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = h
            .engine
            .list_runs(ListRunsParams {
                limit: Some(3),
                cursor: cursor.clone(),
                ..Default::default()
            })
            .await
            .expect("page");
        pages += 1;
        seen.extend(page.items.into_iter().map(|r| r.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, ids, "newest first, no duplicates");

    let list = |params: ListRunsParams| {
        let engine = h.engine.clone();
        async move { engine.list_runs(params).await.expect("list").items.len() }
    };
    assert_eq!(list(ListRunsParams::default()).await, 7);
    assert_eq!(
        list(ListRunsParams {
            workflow: Some("b".to_owned()),
            ..Default::default()
        })
        .await,
        3
    );
    h.claim("a").await;
    assert_eq!(
        list(ListRunsParams {
            status: Some(vec![RunStatus::Running]),
            ..Default::default()
        })
        .await,
        1
    );
    assert_eq!(
        list(ListRunsParams {
            status: Some(vec![RunStatus::Pending]),
            workflow: Some("a".to_owned()),
            queue: Some(DEFAULT_QUEUE.to_owned()),
            ..Default::default()
        })
        .await,
        3
    );
    assert_eq!(
        list(ListRunsParams {
            queue: Some("other".to_owned()),
            ..Default::default()
        })
        .await,
        0
    );
    for params in [
        ListRunsParams {
            cursor: Some("not-a-cursor".to_owned()),
            ..Default::default()
        },
        ListRunsParams {
            limit: Some(0),
            ..Default::default()
        },
        ListRunsParams {
            limit: Some(501),
            ..Default::default()
        },
    ] {
        assert_eq!(
            code(h.engine.list_runs(params).await),
            ErrorCode::InvalidRequest
        );
    }
}

#[tokio::test]
async fn list_runs_with_several_statuses() {
    let h = manual().await;
    let completed = h.start("x").await.summary.id;
    let task = h.claim("x").await;
    h.complete_run(&task, "1").await.expect("complete");
    let suspended = h.start("y").await.summary.id;
    let task = h.claim("y").await;
    h.wait_signal(&task, "w", "go", None).await.expect("wait");
    h.suspend(&task).await.expect("suspend");
    let failed = h.start("x").await.summary.id;
    let task = h.claim("x").await;
    h.fail_run(&task).await.expect("fail");
    let running = h.start("x").await.summary.id;
    h.claim("x").await;
    let cancelled = h.start("y").await.summary.id;
    h.cancel(&cancelled, None).await.expect("cancel");
    let pending_x = h.start("x").await.summary.id;
    let pending_y = h.start("y").await.summary.id;

    use RunStatus::*;
    let list =
        |status: Vec<RunStatus>, workflow: Option<&str>, limit: u32, cursor: Option<String>| {
            let engine = h.engine.clone();
            let workflow = workflow.map(str::to_owned);
            async move {
                let page = engine
                    .list_runs(ListRunsParams {
                        status: Some(status),
                        workflow,
                        limit: Some(limit),
                        cursor,
                        ..Default::default()
                    })
                    .await
                    .expect("list");
                let ids: Vec<String> = page.items.into_iter().map(|r| r.id).collect();
                (ids, page.next_cursor)
            }
        };
    // The unfinished runs, newest first, paged across the statuses.
    let unfinished = vec![Suspended, Pending, Running];
    let (page, cursor) = list(unfinished.clone(), None, 2, None).await;
    assert_eq!(page, [pending_y.clone(), pending_x.clone()]);
    assert_eq!(cursor.as_deref(), Some(pending_x.as_str()));
    let (page, cursor) = list(unfinished.clone(), None, 2, cursor).await;
    assert_eq!(page, [running.clone(), suspended.clone()]);
    assert_eq!(cursor, None);
    let (page, _) = list(unfinished, Some("x"), 50, None).await;
    assert_eq!(page, [pending_x.clone(), running.clone()]);
    let (page, _) = list(vec![Completed, Failed, Cancelled], None, 50, None).await;
    assert_eq!(page, [cancelled.clone(), failed.clone(), completed.clone()]);
    // Duplicates are harmless; every status is no filter at all.
    let (page, _) = list(vec![Pending, Pending], None, 50, None).await;
    assert_eq!(page, [pending_y.clone(), pending_x.clone()]);
    let (page, _) = list(
        [RunStatus::ALL.as_slice(), &[Failed]].concat(),
        None,
        50,
        None,
    )
    .await;
    assert_eq!(
        page,
        [
            pending_y, pending_x, cancelled, running, failed, suspended, completed
        ]
    );
    assert_eq!(reads::status_set(RunStatus::ALL.to_vec()), []);
    assert_eq!(
        reads::status_set(vec![Suspended, Pending, Suspended]),
        [Pending, Suspended]
    );
}

#[tokio::test]
async fn stats_gauges_and_workers() {
    let h = manual().await;
    h.start("a").await;
    h.start("a").await;
    h.start("b").await;
    let task = h.claim("b").await;
    h.complete_run(&task, "1").await.expect("complete");
    h.upsert("s", "@daily", |_| {}).await.expect("schedule");

    let stats = h.engine.stats().await.expect("stats");
    assert_eq!(stats.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(stats.server_time.timestamp_millis(), t0());
    assert_eq!(stats.runs.pending, 2);
    assert_eq!(stats.runs.completed, 1);
    assert_eq!(stats.schedules, 1);
    assert_eq!(stats.workers, 1);
    assert_eq!(stats.workflows.len(), 2);
    assert_eq!(stats.workflows[0].workflow, "a");
    assert_eq!(stats.workflows[0].counts.pending, 2);
    assert_eq!(stats.workflows[1].workflow, "b");
    assert_eq!(stats.workflows[1].counts.completed, 1);

    let gauges = h.engine.gauges().await.expect("gauges");
    assert_eq!(gauges.runs.pending, 2);
    assert_eq!(gauges.runs.completed, 1);
    assert_eq!(gauges.workers, 1);
    assert_eq!(gauges.poll_waiters, 0);
    assert!(gauges.db_size_bytes > 0);
    let rendered = h.metrics().render(&gauges);
    assert!(rendered.contains("chibitempo_runs_created_total 3"));
    assert!(rendered.contains("chibitempo_db_write_batches_total"));

    let workers = h.engine.list_workers().await.expect("workers").items;
    assert_eq!(workers[0].worker_id, "worker-1");
    assert_eq!(workers[0].workflows, vec!["b".to_owned()]);
    h.advance(registry::WORKER_TTL_MS + 1);
    h.tick().await;
    assert!(
        h.engine
            .list_workers()
            .await
            .expect("workers")
            .items
            .is_empty()
    );
    h.engine.ready().await.expect("ready");
}

#[tokio::test]
async fn operations_fail_after_shutdown() {
    let h = manual().await;
    let run = h.start("wf").await;
    h.engine.shutdown().await;
    h.engine.shutdown().await;
    assert_eq!(
        code(h.engine.start_run(start_req("wf")).await),
        ErrorCode::Unavailable
    );
    assert_eq!(
        code(h.engine.get_run(&run.summary.id).await),
        ErrorCode::Unavailable
    );
    assert_eq!(
        code(h.engine.poll(poll_req(&["wf"], 1, 0)).await),
        ErrorCode::Unavailable
    );
    assert_eq!(code(h.engine.ready().await), ErrorCode::Unavailable);
    assert_eq!(
        code(h.engine.wait_run(&run.summary.id, Duration::ZERO).await),
        ErrorCode::Unavailable
    );
}

/// Regression: a second `shutdown` made while the first was still draining
/// returned at once, before the database was closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_shutdowns_wait_for_the_database_to_close() {
    let h = system().await;
    h.start("wf").await;
    // A slow queued write keeps the first shutdown busy draining.
    let inner = Arc::clone(&h.engine.inner);
    let slow = tokio::spawn(async move {
        inner
            .write(|_| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(())
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let engine = h.engine.clone();
    let first = tokio::spawn(async move { engine.shutdown().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    h.engine.shutdown().await;
    // The WAL is checkpointed and removed only when the last connection closes.
    let wal = db::wal_path(&h.dir.path().join("test.db"));
    assert!(
        !wal.exists(),
        "second shutdown returned before the database was closed"
    );
    slow.await.expect("join").expect("queued write drained");
    first.await.expect("join");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn wait_run_accepts_huge_timeouts() {
    let h = manual().await;
    let run = h.start("wf").await;
    h.engine.initiate_shutdown();
    let got = h
        .engine
        .wait_run(&run.summary.id, Duration::MAX)
        .await
        .expect("wait");
    assert_eq!(got.summary.status, RunStatus::Pending);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_timer_loop_expires_leases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::with_db_path(dir.path().join("bg.db"));
    let engine = Engine::open(config, Arc::new(Metrics::default()))
        .await
        .expect("open");
    engine.start_run(start_req("wf")).await.expect("start");
    let mut req = poll_req(&["wf"], 1, 0);
    req.lease_ms = Some(1_000);
    let task = engine.poll(req).await.expect("poll").tasks.remove(0);
    // The claim woke the timer loop, which now sleeps until the expiry.
    let mut expired = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if engine
            .get_run(&task.run.summary.id)
            .await
            .expect("get")
            .summary
            .status
            == RunStatus::Pending
        {
            expired = true;
            break;
        }
    }
    assert!(expired, "lease was not expired by the timer loop");
    engine.shutdown().await;
}

#[tokio::test]
async fn maintenance_pass_runs_optimize() {
    let h = manual().await;
    // A state whose retention sweep and optimize are both due.
    let mut state = TimerState::new(h.now() - 6 * 3_600_000);
    let next = h
        .engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    assert!(next > h.now());
    assert!(next <= h.now() + 30_000);
}

/// `EXPLAIN QUERY PLAN` details of `sql` (on the writer: explaining an
/// UPDATE / DELETE needs a writable connection).
async fn query_plan(h: &Harness, sql: String) -> String {
    h.engine
        .inner
        .write(move |tx| {
            let mut stmt = tx.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let nulls = vec![rusqlite::types::Null; stmt.parameter_count()];
            let details = stmt
                .query_map(rusqlite::params_from_iter(nulls), |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(details.join("\n"))
        })
        .await
        .expect("explain")
}

#[tokio::test]
async fn list_runs_queries_use_their_indexes() {
    let h = manual().await;
    let cases: [(&[&str], &str); 9] = [
        (&[], "sqlite_autoindex_runs_1"),
        (&["id < ?"], "sqlite_autoindex_runs_1"),
        (&["status = ?"], "runs_status (status=?)"),
        (&["status = ?", "id < ?"], "runs_status (status=? AND id<?)"),
        (&["workflow = ?"], "runs_workflow (workflow=?)"),
        (
            &["workflow = ?", "id < ?"],
            "runs_workflow (workflow=? AND id<?)",
        ),
        (&["queue = ?", "id < ?"], "runs_queue (queue=? AND id<?)"),
        (&["schedule_id = ?"], "runs_schedule (schedule_id=?)"),
        (&["parent_run_id = ?"], "runs_parent (parent_run_id=?)"),
    ];
    for (conditions, expected) in cases {
        let sql = reads::list_runs_sql(conditions, 1);
        let plan = query_plan(&h, sql.clone()).await;
        assert!(plan.contains(expected), "{sql}\n{plan}");
        // Rows come out of the index already in `id DESC` order.
        assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
    }
    // Several statuses: one arm per status, merged without sorting, each
    // arm walking its index in id order (e.g. the unfinished runs).
    let cases: [(&[&str], &str); 5] = [
        (&["status = ?"], "runs_status (status=?)"),
        (&["status = ?", "id < ?"], "runs_status (status=? AND id<?)"),
        // Either index serves this one in id order.
        (
            &["status = ?", "workflow = ?"],
            "SEARCH runs USING INDEX runs_",
        ),
        (
            &["status = ?", "queue = ?", "id < ?"],
            "runs_queue (queue=? AND id<?)",
        ),
        (
            &["status = ?", "schedule_id = ?"],
            "runs_schedule (schedule_id=?)",
        ),
    ];
    for (conditions, expected) in cases {
        let sql = reads::list_runs_sql(conditions, 3);
        let plan = query_plan(&h, sql.clone()).await;
        assert!(plan.contains("MERGE (UNION ALL)"), "{sql}\n{plan}");
        assert_eq!(plan.matches(expected).count(), 3, "{sql}\n{plan}");
        assert!(!plan.contains("SCAN"), "{sql}\n{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
    }
}

#[tokio::test]
async fn hot_queries_use_their_indexes() {
    let h = manual().await;
    let cases: [(&str, &[&str]); 19] = [
        (worker::READY_SQL, &["COVERING INDEX runs_ready"]),
        // The same range scan, in order (reading `lease_expiries` per row).
        (
            worker::READY_NO_SUSPECTS_SQL,
            &["SEARCH runs USING INDEX runs_ready (queue=? AND workflow=?"],
        ),
        (worker::HOLDS_SUSPECT_SQL, &["runs_lease"]),
        (
            worker::RUNNING_COUNT_SQL,
            &["SEARCH run_counts USING PRIMARY KEY (workflow=? AND status=?)"],
        ),
        (timers::EXTEND_LEASES_SQL, &["runs_lease"]),
        (
            reads::STEPS_AFTER_SEQ_SQL,
            &["SEARCH steps USING INDEX steps_seq (run_id=? AND seq>?)"],
        ),
        (
            reads::STEPS_AFTER_SEQ_SIZE_SQL,
            &["SEARCH steps USING INDEX steps_seq (run_id=? AND seq>?)"],
        ),
        (
            reads::FINISHED_STATUS_SQL,
            &["SEARCH r USING INDEX sqlite_autoindex_runs_1 (id=?)"],
        ),
        (
            worker::DUE_TIMERS_SQL,
            &["SEARCH steps USING INDEX sqlite_autoindex_steps_1 (run_id=?)"],
        ),
        (
            schedules::ACTIVE_SCHEDULE_RUN_SQL,
            &["COVERING INDEX runs_schedule_active (schedule_id=?"],
        ),
        (
            reads::NEXT_DUE_SQL,
            &["runs_lease", "runs_deadline", "schedules_due"],
        ),
        (reads::RUN_COUNTS_SQL, &["SCAN run_counts"]),
        (reads::WORKFLOW_COUNTS_SQL, &["SCAN run_counts"]),
        (timers::EXPIRE_LEASES_SQL, &["runs_lease"]),
        (timers::DUE_DEADLINES_SQL, &["runs_deadline"]),
        (timers::DUE_SCHEDULES_SQL, &["schedules_due"]),
        (timers::PURGE_SQL, &["runs_finished"]),
        (runs::ACTIVE_DESCENDANTS_SQL, &["runs_parent"]),
        (worker::RELEASE_WORKER_SQL, &["runs_lease"]),
    ];
    for (sql, expected) in cases {
        let plan = query_plan(&h, sql.to_owned()).await;
        for index in expected {
            assert!(plan.contains(index), "{sql}\n{plan}");
        }
        assert!(!plan.contains("runs_status"), "{sql}\n{plan}");
        assert!(!plan.contains("SCAN steps"), "{sql}\n{plan}");
        assert!(
            !plan
                .lines()
                .any(|l| l.trim() == "SCAN runs" || l.trim() == "SCAN r"),
            "full table scan: {sql}\n{plan}"
        );
        // Rows come out of the index in the order asked for.
        if sql == reads::STEPS_AFTER_SEQ_SQL || sql == worker::READY_NO_SUSPECTS_SQL {
            assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
        }
        // The statistics never look at `runs` (its size is unbounded) and
        // come out of the primary key in order.
        if sql == reads::RUN_COUNTS_SQL || sql == reads::WORKFLOW_COUNTS_SQL {
            assert!(!plan.contains(" runs"), "{sql}\n{plan}");
        }
        if sql == reads::WORKFLOW_COUNTS_SQL {
            assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
        }
    }
    // A step status filter reads only the run's steps.
    let open = [StepStatus::Waiting, StepStatus::Retrying];
    for (after_seq, index) in [
        (false, "sqlite_autoindex_steps_1 (run_id=?)"),
        (true, "steps_seq (run_id=? AND seq>?)"),
    ] {
        for select in ["key", "COUNT(*)"] {
            let sql = reads::steps_in_sql(select, &open, after_seq, select == "key");
            let plan = query_plan(&h, sql.clone()).await;
            assert!(plan.contains(index), "{sql}\n{plan}");
            assert!(!plan.contains("SCAN steps"), "{sql}\n{plan}");
        }
    }
}

#[tokio::test]
async fn descendant_query_plan_does_not_depend_on_statistics() {
    let h = manual().await;
    // What `PRAGMA optimize` records for a database whose runs never had
    // children: the `runs_parent` index looks empty. With that row the
    // planner would be free to scan every child run once per tree row.
    h.engine
        .inner
        .write(|tx| {
            tx.conn.execute_batch(
                "ANALYZE; \
                 INSERT OR REPLACE INTO sqlite_stat1 (tbl, idx, stat) VALUES \
                   ('runs', 'runs_parent', '0 0 0'), ('runs', NULL, '3000'); \
                 ANALYZE sqlite_schema;",
            )?;
            Ok(())
        })
        .await
        .expect("plant statistics");
    let plan = query_plan(&h, runs::ACTIVE_DESCENDANTS_SQL.to_owned()).await;
    assert!(
        plan.contains("SEARCH r USING INDEX runs_parent (parent_run_id=?)"),
        "{plan}"
    );
    assert!(!plan.contains("SCAN r"), "{plan}");
}

// ----- free disk space watermark (`--min-free-disk`) ------------------------

const MIB: u64 = 1024 * 1024;

/// An engine whose watermark is 256 MiB; the tests set the free space by
/// hand (`DiskWatermark::record`: no monitor runs without the timer loop).
async fn watermarked() -> Harness {
    manual_with(|c| c.min_free_disk_bytes = 256 * MIB).await
}

#[tokio::test]
async fn low_disk_space_refuses_new_work_but_not_progress() {
    let h = watermarked().await;
    h.upsert("nightly", "0 3 * * *", |_| {})
        .await
        .expect("schedule");
    let running = h.start("w").await;
    let doomed = h.start("other").await;
    let finished = h.start("done").await;
    let task = h.claim("w").await;
    let done = h.claim("done").await;
    h.complete_run(&done, "1").await.expect("complete");

    h.engine.disk().record(Some(100 * MIB));
    let full = |r: Result<()>| {
        let err = r.expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InsufficientStorage);
        assert!(err.to_string().contains("100.0 MiB"), "{err}");
    };
    full(h.engine.start_run(start_req("w")).await.map(|_| ()));
    full(
        h.signal(&running.summary.id, "go", "1", Some("k"))
            .await
            .map(|_| ()),
    );
    full(h.engine.trigger_schedule("nightly").await.map(|_| ()));
    // Schedules can still be declared (a restarting worker does so before
    // it polls); they do not fire meanwhile.
    h.upsert("hourly", "0 * * * *", |_| {})
        .await
        .expect("schedule");

    // Everything that finishes, releases or removes work goes on.
    h.engine
        .heartbeat(HeartbeatRequest {
            worker_id: "worker-1".to_owned(),
            leases: vec![LeaseRef {
                run_id: running.summary.id.clone(),
                lease_id: task.lease_id.clone(),
            }],
        })
        .await
        .expect("heartbeat");
    h.complete_step(&task, "a", "1").await.expect("step");
    h.complete_run(&task, "2").await.expect("complete run");
    h.cancel(&doomed.summary.id, None).await.expect("cancel");
    h.engine
        .delete_run(&finished.summary.id)
        .await
        .expect("delete");
    h.pause("nightly", None).await.expect("pause");
    h.engine.delete_schedule("nightly").await.expect("delete");
    assert!(h.poll(&["w"], 1).await.is_empty());

    // Once there is room again, new work is accepted.
    h.engine.disk().record(Some(300 * MIB));
    h.start("w").await;
    h.engine.trigger_schedule("hourly").await.expect("trigger");
}

#[tokio::test]
async fn schedules_wait_while_disk_space_is_low() {
    let h = watermarked().await;
    h.upsert("minutely", "* * * * *", |_| {})
        .await
        .expect("schedule");
    h.engine.disk().record(Some(MIB));
    h.advance(3 * MINUTE);
    let mut state = TimerState::new(h.now());
    let next = h
        .engine
        .inner
        .run_timers(&mut state)
        .await
        .expect("timer pass");
    assert!(h.runs_of_schedule("minutely").await.is_empty());
    // It looks again once the free space was sampled again, not in a loop.
    let interval = crate::disk::SAMPLE_INTERVAL.as_millis() as i64;
    assert_eq!(next, h.now() + interval);
    let schedule = h.engine.get_schedule("minutely").await.expect("get");
    assert!(ms(&schedule.next_fire_at).expect("due") <= h.now());
    assert_eq!(h.metrics().schedule_skips.get(), 0);

    // Room again: the latest occurrence fires, once (like after an outage).
    h.engine.disk().record(Some(300 * MIB));
    h.tick().await;
    assert_eq!(h.runs_of_schedule("minutely").await.len(), 1);
    assert_eq!(h.metrics().schedule_fires.get(), 1);
    let schedule = h.engine.get_schedule("minutely").await.expect("get");
    assert!(ms(&schedule.next_fire_at).expect("next") > h.now());
}

#[tokio::test]
async fn the_watermark_is_off_by_default_and_the_free_space_a_gauge() {
    let h = manual().await;
    h.engine.disk().record(Some(0));
    h.start("w").await;
    let gauges = h.engine.gauges().await.expect("gauges");
    assert_eq!(gauges.disk_free_bytes, Some(0));
    h.engine.disk().record(None);
    let gauges = h.engine.gauges().await.expect("gauges");
    assert_eq!(gauges.disk_free_bytes, None);
}
