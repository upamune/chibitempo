//! Worker protocol inside write jobs: claiming runs, lease checks and the
//! lease-authenticated step / run transitions (`docs/DESIGN.md` §4.2).

use rusqlite::{Connection, OptionalExtension as _, params};
use uuid::Uuid;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use super::DispatchOrder;
use super::budget::{ByteBudget, Reservation};
use super::json::JsonObject;
use super::reads::{load_input, run_status, run_steps};
use super::rows::{self, STEP_OVERHEAD_BYTES, step_cols, summary_cols, timestamp};
use super::runs::{
    Finish, NewRun, StartAt, error_json, finish_run, insert_run, next_step_seq, time_out_run,
};
use super::tx::{Stat, Tx};
use super::validate::{MAX_TIMESTAMP_MS, add_ms};
use crate::error::{EngineError, Result};
use crate::model::*;

/// A workflow of a validated poll request.
#[derive(Debug)]
pub(crate) struct PolledWorkflow {
    pub(crate) name: String,
    /// The maximum number of runs of this workflow to hand out.
    pub(crate) limit: u32,
    /// Timeout for its runs that have none (the workflow definition's).
    pub(crate) default_timeout_ms: Option<i64>,
}

/// A validated poll request.
#[derive(Debug)]
pub(crate) struct PollSpec {
    pub(crate) worker_id: String,
    pub(crate) queue: String,
    pub(crate) workflows: Vec<PolledWorkflow>,
    pub(crate) max_tasks: u32,
    pub(crate) lease_ms: i64,
    /// Server limit on a run's step history (`history_bytes`).
    pub(crate) max_history_bytes: i64,
    /// Server-wide memory for tasks being handed out.
    pub(crate) budget: Arc<ByteBudget>,
    /// How the ready runs of several workflows are ordered.
    pub(crate) dispatch_order: DispatchOrder,
    /// Consecutive lease expiries from which a run is a suspect
    /// ([`suspect_after`]).
    pub(crate) suspect_after: i64,
}

/// A run whose lease expired this many times in a row without progress is
/// a *suspect*: the worker processes that held it died twice (or more)
/// while it ran, and it may be what killed them (a poison run). A poll
/// hands out at most one suspect, and none to a worker that holds one
/// already, until that one records progress or its lease ends.
///
/// Without that, the runs that shared the crashing process were claimed
/// again together with the poison run by the next worker process, died
/// with it again and again, and reached `--max-lease-expiries` in the same
/// round (measured: a run held at the first crash failed with
/// `LeaseExpiredRepeatedly` in 3 out of 3 trials). Kept apart, an innocent
/// run makes progress and starts over, while the poison run keeps expiring
/// on its own. The first expiry does not make a suspect: after an ordinary
/// crash (or a power loss) every run the process held is claimed again at
/// once and in parallel, as before.
const SUSPECT_AFTER: i64 = 2;

/// [`SUSPECT_AFTER`], or less when `--max-lease-expiries` (`max`; `0`: no
/// limit) is that low, so that a run held by a crashing worker is kept
/// apart before it can reach the limit.
pub(crate) fn suspect_after(max: i64) -> i64 {
    if max > 0 {
        SUSPECT_AFTER.min(max - 1).max(1)
    } else {
        SUSPECT_AFTER
    }
}

/// Whether worker `?1` holds a running suspect (lease expiries `>= ?2`).
/// Scans the small `runs_lease` index, which holds exactly the running runs.
pub(crate) const HOLDS_SUSPECT_SQL: &str = "SELECT EXISTS (SELECT 1 FROM runs \
     INDEXED BY runs_lease WHERE status = 'running' AND worker_id = ?1 AND lease_expiries >= ?2)";

/// A poll stops leasing further runs once the tasks gathered so far carry
/// this many bytes of input and step history (it always returns at least
/// one). Bounds the memory of building and sending one response; the rest
/// stays claimable for the next poll.
pub(crate) const MAX_POLL_BYTES: i64 = 16 * 1024 * 1024;

/// Result of one claim attempt.
#[derive(Debug)]
pub(crate) enum Claim {
    /// Leased runs (never empty), with the memory reserved for them.
    Tasks(Vec<Task>, Reservation),
    /// Nothing leased; the earliest future `wake_at` of the polled
    /// workflows, if any, and whether runs were ready but the server-wide
    /// task budget ([`ByteBudget`]) had no room for them.
    Idle {
        next_wake_at: Option<i64>,
        budget_exhausted: bool,
    },
}

fn internal(msg: &str) -> EngineError {
    EngineError::Internal(anyhow::anyhow!("{msg}"))
}

/// The runs of one workflow on one queue with a `wake_at`, soonest first: a
/// range scan of the covering `runs_ready` index, already in claim order.
pub(crate) const READY_SQL: &str = "SELECT wake_at, id FROM runs INDEXED BY runs_ready \
     WHERE queue = ?1 AND workflow = ?2 AND wake_at IS NOT NULL \
     ORDER BY wake_at, id LIMIT ?3";

/// [`READY_SQL`] without suspects (lease expiries `>= ?4`), for a worker
/// that holds one: the same range scan, reading each row's count from the
/// table (only while a worker holds a suspect, i.e. in a crash loop).
pub(crate) const READY_NO_SUSPECTS_SQL: &str = "SELECT wake_at, id FROM runs \
     INDEXED BY runs_ready WHERE queue = ?1 AND workflow = ?2 AND wake_at IS NOT NULL \
     AND lease_expiries < ?4 ORDER BY wake_at, id LIMIT ?3";

/// Outcome of [`probe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// Some polled workflow has a run that is claimable now.
    Ready,
    /// Nothing is claimable; the earliest future `wake_at`, if any.
    Idle { next_wake_at: Option<i64> },
}

/// Checks on a read connection whether a claim could lease anything.
///
/// Long-polls call this before [`claim`], so that the pollers woken by a
/// commit on their queue (all of them, including those polling other
/// workflows) cost a read each instead of a write transaction on the single
/// writer. The claim itself re-checks everything.
pub(crate) fn probe(conn: &Connection, spec: &PollSpec, now: i64) -> Result<Probe> {
    let mut next_wake_at: Option<i64> = None;
    let mut stmt = conn.prepare_cached(READY_SQL)?;
    for workflow in &spec.workflows {
        let first: Option<i64> = stmt
            .query_row(params![spec.queue, workflow.name, 1], |row| row.get(0))
            .optional()?;
        match first {
            Some(wake_at) if wake_at <= now => return Ok(Probe::Ready),
            Some(wake_at) => next_wake_at = Some(next_wake_at.map_or(wake_at, |t| t.min(wake_at))),
            None => {}
        }
    }
    Ok(Probe::Idle { next_wake_at })
}

/// A claimable run: `(wake_at, id, index of its workflow in the poll)`.
type Ready = (i64, String, usize);

/// Claims up to `max_tasks` claimable runs while honouring per-workflow
/// limits, in the poll's [`DispatchOrder`]: oldest first within each
/// workflow, and across workflows either the least busy one first
/// ([`fair_order`]) or oldest first. At most one of them is a suspect
/// ([`SUSPECT_AFTER`]), and none if the worker holds one already.
///
/// One range scan of the covering `runs_ready` index per workflow returns the
/// oldest ready runs of that workflow (and, past `now`, the next wake-up), so
/// the cost does not depend on how many runs are queued.
pub(crate) fn claim(tx: &mut Tx<'_>, spec: &PollSpec) -> Result<Claim> {
    let now = tx.now;
    let mut ready: Vec<Ready> = Vec::new();
    let mut next_wake_at: Option<i64> = None;
    // A worker that holds a suspect gets no other: they are left out of the
    // scan, so that they do not take the places of runs it may take.
    // Otherwise the first suspect in claim order goes out, and the others
    // wait for other workers or later polls.
    let mut suspect_taken: bool = tx
        .conn
        .prepare_cached(HOLDS_SUSPECT_SQL)?
        .query_row(params![spec.worker_id, spec.suspect_after], |row| {
            row.get(0)
        })?;
    {
        let mut stmt = tx.conn.prepare_cached(if suspect_taken {
            READY_NO_SUSPECTS_SQL
        } else {
            READY_SQL
        })?;
        for (index, workflow) in spec.workflows.iter().enumerate() {
            let mut rows = if suspect_taken {
                stmt.query(params![
                    spec.queue,
                    workflow.name,
                    workflow.limit,
                    spec.suspect_after
                ])?
            } else {
                stmt.query(params![spec.queue, workflow.name, workflow.limit])?
            };
            while let Some(row) = rows.next()? {
                let wake_at: i64 = row.get(0)?;
                if wake_at > now {
                    next_wake_at = Some(next_wake_at.map_or(wake_at, |t| t.min(wake_at)));
                    break;
                }
                ready.push((wake_at, row.get(1)?, index));
            }
        }
    }
    if ready.is_empty() {
        return Ok(Claim::Idle {
            next_wake_at,
            budget_exhausted: false,
        });
    }
    let max_tasks = spec.max_tasks as usize;
    let ready = match spec.dispatch_order {
        DispatchOrder::Fair => fair_order(tx, spec, ready, max_tasks)?,
        DispatchOrder::Fifo => {
            ready.sort_unstable();
            ready.truncate(max_tasks);
            ready
        }
    };
    // First fail every oversized run (and time out every run whose default
    // timeout already passed), then lease: failing a run cancels its
    // descendants, which may be further down the same list (they must not be
    // leased, before or after).
    let mut sizes = Vec::with_capacity(ready.len());
    for (wake_at, run_id, index) in &ready {
        let (history_bytes, input_bytes, queue, has_timeout, lease_expiries): (
            i64,
            i64,
            String,
            bool,
            i64,
        ) = tx
            .conn
            .prepare_cached(
                "SELECT history_bytes, \
                 (SELECT octet_length(input) FROM run_inputs WHERE run_id = ?1), queue, \
                 timeout_ms IS NOT NULL, lease_expiries FROM runs WHERE id = ?1",
            )?
            .query_row([run_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?;
        let default_timeout = spec.workflows[*index]
            .default_timeout_ms
            .filter(|_| !has_timeout);
        if history_bytes > spec.max_history_bytes {
            fail_oversized(tx, run_id, &queue, history_bytes, spec.max_history_bytes)?;
        } else if let Some(timeout_ms) = default_timeout
            && wake_at.saturating_add(timeout_ms) <= now
        {
            // Queued for longer than the definition allows: as a run started
            // with that timeout would have been failed while it waited.
            // (Unless an oversized ancestor above just cancelled it.)
            tx.conn
                .prepare_cached(
                    "UPDATE runs SET timeout_ms = ?2 \
                     WHERE id = ?1 AND status IN ('pending', 'suspended')",
                )?
                .execute(params![run_id, timeout_ms])?;
            if time_out_run(tx, run_id, timeout_ms)? {
                tx.notify_queue(&queue);
            }
        } else if lease_expiries >= spec.suspect_after {
            // Only the first suspect; the others stay claimable.
            if !suspect_taken {
                suspect_taken = true;
                sizes.push((run_id, *index, history_bytes + input_bytes));
            }
        } else {
            sizes.push((run_id, *index, history_bytes + input_bytes));
        }
    }
    let mut tasks = Vec::with_capacity(sizes.len());
    let mut bytes = 0;
    let mut reservation = Reservation::new(&spec.budget);
    let mut budget_exhausted = false;
    for (run_id, index, size) in sizes {
        if bytes >= MAX_POLL_BYTES {
            break;
        }
        if !reservation.try_add(size) {
            budget_exhausted = true;
            break;
        }
        let default_timeout_ms = spec.workflows[index].default_timeout_ms;
        // `None`: cancelled above together with an oversized ancestor.
        if let Some(task) = claim_one(tx, run_id, spec, default_timeout_ms)? {
            tasks.push(task);
            bytes += size;
        } else {
            reservation.give_back(size);
        }
    }
    Ok(if tasks.is_empty() {
        // Only oversized runs (and their descendants), now finished (the
        // notification sent for them makes the poll look again right
        // away), or no room in the budget.
        Claim::Idle {
            next_wake_at,
            budget_exhausted,
        }
    } else {
        Claim::Tasks(tasks, reservation)
    })
}

/// Running runs of a workflow (on any queue), from the trigger-maintained
/// `run_counts` (a primary key lookup).
pub(crate) const RUNNING_COUNT_SQL: &str =
    "SELECT n FROM run_counts WHERE workflow = ?1 AND status = 'running'";

/// Picks up to `max_tasks` of the `ready` runs (each workflow's runs
/// together, oldest first) so that the least busy workflow goes first:
/// again and again the oldest run of the workflow with the fewest running
/// runs plus runs already picked by this poll, ties broken by `(wake_at,
/// id)`. So a backlog of one workflow does not hold up another one that
/// shares the queue (and the worker), each workflow keeps its oldest-first
/// order, and a workflow that is ready alone gets every slot.
fn fair_order(
    tx: &Tx<'_>,
    spec: &PollSpec,
    ready: Vec<Ready>,
    max_tasks: usize,
) -> Result<Vec<Ready>> {
    let mut groups: Vec<std::vec::IntoIter<Ready>> = Vec::new();
    let mut group: Vec<Ready> = Vec::new();
    for run in ready {
        if group.last().is_some_and(|last| last.2 != run.2) {
            groups.push(std::mem::take(&mut group).into_iter());
        }
        group.push(run);
    }
    groups.push(group.into_iter());
    // Heads of the groups by (load, wake_at, id); ids are unique.
    let mut heads = BinaryHeap::with_capacity(groups.len());
    let mut running = tx.conn.prepare_cached(RUNNING_COUNT_SQL)?;
    for (g, runs) in groups.iter_mut().enumerate() {
        if let Some((wake_at, id, index)) = runs.next() {
            let load: i64 = running
                .query_row([&spec.workflows[index].name], |row| row.get(0))
                .optional()?
                .unwrap_or(0);
            heads.push(Reverse((load, wake_at, id, index, g)));
        }
    }
    let mut picked = Vec::with_capacity(max_tasks.min(heads.len() * 4));
    while picked.len() < max_tasks
        && let Some(Reverse((load, wake_at, id, index, g))) = heads.pop()
    {
        picked.push((wake_at, id, index));
        if let Some((wake_at, id, index)) = groups[g].next() {
            heads.push(Reverse((load + 1, wake_at, id, index, g)));
        }
    }
    Ok(picked)
}

/// Fails a run whose step history grew beyond the limit instead of handing
/// it out: loading and shipping it could exhaust the server's (and the
/// worker's) memory, and it would be claimed again after every crash.
fn fail_oversized(
    tx: &mut Tx<'_>,
    run_id: &str,
    queue: &str,
    bytes: i64,
    limit: i64,
) -> Result<()> {
    let error = error_json(
        "HistoryLimitExceeded",
        &format!(
            "the run's step history ({bytes} bytes) exceeds the server limit of {limit} bytes \
             (--max-history-bytes)"
        ),
    );
    let data = JsonObject::new().raw("error", &error).finish();
    let finish = Finish {
        status: RunStatus::Failed,
        output: None,
        error: Some(&error),
        event: RunEventType::RunFailed,
        event_data: Some(&data),
    };
    // `None`: already cancelled with an oversized ancestor in the same claim.
    if finish_run(tx, run_id, &finish, Some("parent run finished"))?.is_some() {
        tracing::warn!(
            run_id,
            bytes,
            limit,
            "run failed: step history exceeds the limit"
        );
        tx.notify_queue(queue);
    }
    Ok(())
}

/// Resolves the due timers of run `?1` at time `?2`: `sleep` steps complete,
/// `signal` waits time out. They take the run's next `seq` numbers in
/// `(wake_at, id)` order (the caller advances `runs.step_seq`).
pub(crate) const DUE_TIMERS_SQL: &str = "UPDATE steps SET \
       status = CASE kind WHEN 'sleep' THEN 'completed' ELSE 'timed_out' END, \
       seq = due.base + due.n, completed_at = ?2, updated_at = ?2 \
     FROM (SELECT id, row_number() OVER (ORDER BY wake_at, id) AS n, \
             (SELECT step_seq FROM runs WHERE id = ?1) AS base \
           FROM steps WHERE run_id = ?1 AND status = 'waiting' \
           AND kind IN ('sleep', 'signal') AND wake_at <= ?2) AS due \
     WHERE steps.id = due.id RETURNING seq, key, kind";

/// Leases one ready run and builds its task; `None` if the run is no longer
/// claimable. A run without a timeout gets `default_timeout_ms` (if any),
/// its deadline counted from when it became claimable: its start time on
/// the first claim.
fn claim_one(
    tx: &mut Tx<'_>,
    run_id: &str,
    spec: &PollSpec,
    default_timeout_ms: Option<i64>,
) -> Result<Option<Task>> {
    let now = tx.now;
    let lease_id = Uuid::new_v4().to_string();
    let lease_expires_at = now + spec.lease_ms;
    let run = tx
        .conn
        .prepare_cached(concat!(
            "UPDATE runs SET status = 'running', wake_at = NULL, wake_pending = 0, \
             attempt = attempt + 1, lease_id = ?2, lease_ms = ?3, lease_expires_at = ?4, \
             worker_id = ?5, started_at = COALESCE(started_at, ?6), updated_at = ?6, \
             timeout_ms = COALESCE(timeout_ms, ?7), \
             deadline_at = CASE WHEN timeout_ms IS NULL AND ?7 IS NOT NULL \
               THEN MIN(wake_at + ?7, ?8) ELSE deadline_at END \
             WHERE id = ?1 AND wake_at IS NOT NULL AND status IN ('pending', 'suspended') \
             RETURNING ",
            summary_cols!()
        ))?
        .query_row(
            params![
                run_id,
                lease_id,
                spec.lease_ms,
                lease_expires_at,
                spec.worker_id,
                now,
                default_timeout_ms,
                MAX_TIMESTAMP_MS,
            ],
            rows::run_without_payloads,
        )
        .optional()?;
    let Some(mut run) = run else {
        return Ok(None);
    };
    if let Some(deadline) = run.summary.deadline_at {
        tx.timer_at(deadline.timestamp_millis());
    }
    run.input = load_input(tx.conn, run_id)?;
    let data = JsonObject::new()
        .int("attempt", run.summary.attempt)
        .str("worker_id", &spec.worker_id)
        .finish();
    tx.event(run_id, RunEventType::RunStarted, None, Some(&data))?;

    // Timers of this run that are due resolve now: sleeps complete, signal
    // waits time out. They are numbered (`seq`) in the order they fell due.
    let mut resolved = tx
        .conn
        .prepare_cached(DUE_TIMERS_SQL)?
        .query_map(params![run_id, now], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !resolved.is_empty() {
        tx.conn
            .prepare_cached("UPDATE runs SET step_seq = step_seq + ?2 WHERE id = ?1")?
            .execute(params![run_id, resolved.len() as i64])?;
        resolved.sort_unstable_by_key(|(seq, ..)| *seq);
    }
    for (_, key, kind) in &resolved {
        let event = if kind == StepKind::Sleep.as_str() {
            RunEventType::StepCompleted
        } else {
            RunEventType::StepTimedOut
        };
        tx.event(run_id, event, Some(key), None)?;
    }

    let steps = run_steps(tx.conn, run_id)?;
    tx.count(Stat::RunsLeased);
    tx.timer_at(lease_expires_at);
    Ok(Some(Task {
        run,
        lease_id,
        lease_expires_at: timestamp(lease_expires_at)
            .ok_or_else(|| internal("lease expiry out of range"))?,
        steps,
        server_time: timestamp(now).ok_or_else(|| internal("clock out of range"))?,
    }))
}

/// Puts runs back that were claimed for a poll whose response could not be
/// delivered (the client went away). Runs whose lease already changed are
/// left alone.
pub(crate) fn release_abandoned(tx: &mut Tx<'_>, leases: &[(String, String)]) -> Result<()> {
    let data = JsonObject::new().str("reason", "poll aborted").finish();
    for (run_id, lease_id) in leases {
        let queue: Option<String> = tx
            .conn
            .prepare_cached(
                "UPDATE runs SET status = 'pending', wake_at = ?3, lease_id = NULL, \
                 lease_ms = NULL, lease_expires_at = NULL, updated_at = ?3 \
                 WHERE id = ?1 AND status = 'running' AND lease_id = ?2 RETURNING queue",
            )?
            .query_row(params![run_id, lease_id, tx.now], |row| row.get(0))
            .optional()?;
        if let Some(queue) = queue {
            tx.event(run_id, RunEventType::RunReleased, None, Some(&data))?;
            tx.notify_queue(&queue);
        }
    }
    Ok(())
}

/// Puts back up to `?3` runs leased to worker `?1` (claimable at `?2`,
/// `worker_id` kept). Scans the small `runs_lease` index, which holds exactly
/// the running runs.
pub(crate) const RELEASE_WORKER_SQL: &str = "UPDATE runs SET status = 'pending', wake_at = ?2, \
     wake_pending = 0, lease_id = NULL, lease_ms = NULL, lease_expires_at = NULL, updated_at = ?2 \
     WHERE id IN (SELECT id FROM runs INDEXED BY runs_lease \
                  WHERE status = 'running' AND worker_id = ?1 LIMIT ?3) \
     RETURNING id, queue";

/// `deregister_worker`: puts back up to `limit` runs leased to `worker_id`
/// and returns their ids.
pub(crate) fn release_worker(
    tx: &mut Tx<'_>,
    worker_id: &str,
    limit: usize,
) -> Result<Vec<String>> {
    let released = tx
        .conn
        .prepare_cached(RELEASE_WORKER_SQL)?
        .query_map(
            params![worker_id, tx.now, i64::try_from(limit).unwrap_or(i64::MAX)],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let data = JsonObject::new()
        .str("reason", "worker deregistered")
        .finish();
    let mut ids = Vec::with_capacity(released.len());
    for (run_id, queue) in released {
        tx.event(&run_id, RunEventType::RunReleased, None, Some(&data))?;
        tx.notify_queue(&queue);
        ids.push(run_id);
    }
    Ok(ids)
}

/// A valid lease after it has been extended.
pub(crate) struct Held {
    pub(crate) queue: String,
    pub(crate) wake_pending: bool,
    pub(crate) lease_expires_at: i64,
    /// Current size of the run's step history.
    pub(crate) history_bytes: i64,
}

/// Outcome of checking a lease.
pub(crate) enum LeaseCheck {
    Held(Held),
    /// The run exists but the lease is not (or no longer) valid.
    Lost(RunStatus),
    Missing,
}

/// Checks `lease_id` against the run and, if it is valid, extends the lease to
/// `max(lease_expires_at, now + lease_ms)`. An expired lease that has not been
/// reaped yet is still valid. With `progress` (every lease-authenticated call
/// but a heartbeat: the worker records a step, suspends, releases or
/// finishes the run) the run's consecutive lease expiries start over; the
/// write is rolled back with the job if the call fails. Starting over also
/// wakes the queue's long-polls: a worker that held a suspect
/// ([`SUSPECT_AFTER`]) may take the next one now.
pub(crate) fn check_lease(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    progress: bool,
) -> Result<LeaseCheck> {
    let held = tx
        .conn
        .prepare_cached(
            "UPDATE runs SET lease_expires_at = MAX(lease_expires_at, ?3 + lease_ms), \
             updated_at = ?3 WHERE id = ?1 AND status = 'running' AND lease_id = ?2 \
             RETURNING queue, wake_pending, lease_expires_at, history_bytes, lease_expiries",
        )?
        .query_row(params![run_id, lease_id, tx.now], |row| {
            Ok((
                Held {
                    queue: row.get(0)?,
                    wake_pending: row.get(1)?,
                    lease_expires_at: row.get(2)?,
                    history_bytes: row.get(3)?,
                },
                row.get::<_, i64>(4)?,
            ))
        })
        .optional()?;
    Ok(match held {
        Some((held, lease_expiries)) => {
            if progress && lease_expiries > 0 {
                tx.conn
                    .prepare_cached("UPDATE runs SET lease_expiries = 0 WHERE id = ?1")?
                    .execute([run_id])?;
                tx.notify_queue(&held.queue);
            }
            LeaseCheck::Held(held)
        }
        None => match run_status(tx.conn, run_id)? {
            Some(status) => LeaseCheck::Lost(status),
            None => LeaseCheck::Missing,
        },
    })
}

/// [`check_lease`] with progress, as an error: 404 for a missing run, 409
/// `lease_lost` otherwise.
pub(crate) fn lease(tx: &mut Tx<'_>, run_id: &str, lease_id: &str) -> Result<Held> {
    match check_lease(tx, run_id, lease_id, true)? {
        LeaseCheck::Held(held) => Ok(held),
        LeaseCheck::Lost(RunStatus::Running) => Err(EngineError::LeaseLost(format!(
            "run {run_id} is leased by another worker"
        ))),
        LeaseCheck::Lost(status) => Err(EngineError::LeaseLost(format!(
            "run {run_id} is {}",
            status.as_str()
        ))),
        LeaseCheck::Missing => Err(EngineError::not_found("run", run_id)),
    }
}

/// `heartbeat`: checks and extends every lease in one job. A heartbeat is
/// not progress: a run whose worker keeps it alive without recording
/// anything is not a crash loop, and its lease does not expire.
pub(crate) fn heartbeat(tx: &mut Tx<'_>, leases: &[LeaseRef]) -> Result<Vec<LeaseStatus>> {
    leases
        .iter()
        .map(|l| {
            Ok(match check_lease(tx, &l.run_id, &l.lease_id, false)? {
                LeaseCheck::Held(held) => LeaseStatus {
                    run_id: l.run_id.clone(),
                    ok: true,
                    lease_expires_at: timestamp(held.lease_expires_at),
                    run_status: Some(RunStatus::Running),
                },
                LeaseCheck::Lost(status) => LeaseStatus {
                    run_id: l.run_id.clone(),
                    ok: false,
                    lease_expires_at: None,
                    run_status: Some(status),
                },
                LeaseCheck::Missing => LeaseStatus {
                    run_id: l.run_id.clone(),
                    ok: false,
                    lease_expires_at: None,
                    run_status: None,
                },
            })
        })
        .collect()
}

fn find_step(tx: &Tx<'_>, run_id: &str, key: &str) -> Result<Option<Step>> {
    Ok(tx
        .conn
        .prepare_cached(concat!(
            "SELECT ",
            step_cols!(),
            " FROM steps WHERE run_id = ?1 AND key = ?2"
        ))?
        .query_row([run_id, key], rows::step)
        .optional()?)
}

/// Rejects reuse of a step key with a different kind (non-deterministic
/// workflow code).
fn expect_kind(step: &Step, kind: StepKind) -> Result<()> {
    if step.kind == kind {
        Ok(())
    } else {
        Err(EngineError::StepConflict(format!(
            "step {:?} already exists as a {} step, not a {} step",
            step.key,
            step.kind.as_str(),
            kind.as_str()
        )))
    }
}

/// Columns of a newly inserted step.
struct NewStep<'a> {
    key: &'a str,
    kind: StepKind,
    status: StepStatus,
    attempts: i64,
    output: Option<&'a str>,
    error: Option<&'a str>,
    wake_at: Option<i64>,
    signal: Option<&'a str>,
    child_run_id: Option<&'a str>,
}

impl<'a> NewStep<'a> {
    fn new(key: &'a str, kind: StepKind, status: StepStatus) -> Self {
        NewStep {
            key,
            kind,
            status,
            attempts: 0,
            output: None,
            error: None,
            wake_at: None,
            signal: None,
            child_run_id: None,
        }
    }
}

/// Inserts a step; a resolved one gets the run's next `seq`.
fn insert_step(tx: &Tx<'_>, run_id: &str, s: &NewStep<'_>) -> Result<Step> {
    let finished = matches!(
        s.status,
        StepStatus::Completed | StepStatus::Failed | StepStatus::TimedOut
    );
    let seq = finished.then(|| next_step_seq(tx, run_id)).transpose()?;
    Ok(tx
        .conn
        .prepare_cached(concat!(
            "INSERT INTO steps (run_id, key, kind, status, attempts, output, error, wake_at, \
             signal, child_run_id, created_at, updated_at, completed_at, seq) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12, ?13) RETURNING ",
            step_cols!()
        ))?
        .query_row(
            params![
                run_id,
                s.key,
                s.kind.as_str(),
                s.status.as_str(),
                s.attempts,
                s.output,
                s.error,
                s.wake_at,
                s.signal,
                s.child_run_id,
                tx.now,
                finished.then_some(tx.now),
                seq,
            ],
            rows::step,
        )?)
}

/// `complete_step`: records the result of a `run` step (first write wins).
/// A result that would grow the run's step history beyond
/// `max_history_bytes` is rejected with `413 payload_too_large`.
pub(crate) fn complete_step(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    key: &str,
    output: Option<&str>,
    max_history_bytes: i64,
) -> Result<Step> {
    let held = lease(tx, run_id, lease_id)?;
    let existing = find_step(tx, run_id, key)?;
    if existing
        .as_ref()
        .is_none_or(|s| s.status != StepStatus::Completed)
    {
        let added = STEP_OVERHEAD_BYTES + key.len() as i64 + output.map_or(0, |o| o.len() as i64);
        if held.history_bytes + added > max_history_bytes {
            return Err(EngineError::PayloadTooLarge(format!(
                "step {key:?}: storing this output would grow the run's step history to {} \
                 bytes, beyond the server limit of {max_history_bytes} bytes \
                 (--max-history-bytes)",
                held.history_bytes + added
            )));
        }
    }
    let step = match existing {
        None => {
            let mut new = NewStep::new(key, StepKind::Run, StepStatus::Completed);
            new.attempts = 1;
            new.output = output;
            insert_step(tx, run_id, &new)?
        }
        Some(existing) => {
            expect_kind(&existing, StepKind::Run)?;
            match existing.status {
                StepStatus::Completed => return Ok(existing),
                StepStatus::Retrying => {
                    let seq = next_step_seq(tx, run_id)?;
                    tx.conn
                        .prepare_cached(concat!(
                            "UPDATE steps SET status = 'completed', attempts = attempts + 1, \
                             output = ?3, error = NULL, wake_at = NULL, completed_at = ?4, \
                             updated_at = ?4, seq = ?5 WHERE run_id = ?1 AND key = ?2 RETURNING ",
                            step_cols!()
                        ))?
                        .query_row(params![run_id, key, output, tx.now, seq], rows::step)?
                }
                status => {
                    return Err(EngineError::InvalidState(format!(
                        "step {key:?} is {}",
                        status.as_str()
                    )));
                }
            }
        }
    };
    let data = JsonObject::new().int("attempts", step.attempts).finish();
    tx.event(run_id, RunEventType::StepCompleted, Some(key), Some(&data))?;
    tx.count(Stat::StepsCompleted);
    Ok(step)
}

/// Longest error name and message (in bytes, each) that a
/// `step.retry_scheduled` event keeps.
pub(crate) const RETRY_EVENT_MESSAGE_BYTES: usize = 1024;

/// The longest prefix of `s` of at most `max` bytes that ends on a
/// character boundary.
fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A validated `fail_step` request.
pub(crate) struct FailStepArgs<'a> {
    pub(crate) key: &'a str,
    pub(crate) attempt: i64,
    pub(crate) error: &'a ErrorInfo,
    pub(crate) retry_delay_ms: Option<i64>,
}

/// `fail_step`: records a failed attempt of a `run` step, scheduling a retry or
/// failing the step permanently. Reports for attempts that were already
/// recorded return the stored step unchanged.
pub(crate) fn fail_step(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    args: &FailStepArgs<'_>,
) -> Result<Step> {
    lease(tx, run_id, lease_id)?;
    let key = args.key;
    let existing = find_step(tx, run_id, key)?;
    if let Some(existing) = existing {
        expect_kind(&existing, StepKind::Run)?;
        // A re-sent report of the attempt that failed the step permanently is
        // a duplicate, not a conflict.
        let duplicate = existing.attempts >= args.attempt;
        match existing.status {
            StepStatus::Failed if duplicate => return Ok(existing),
            StepStatus::Completed | StepStatus::Failed => {
                return Err(EngineError::InvalidState(format!(
                    "step {key:?} is already {}",
                    existing.status.as_str()
                )));
            }
            _ if duplicate => return Ok(existing),
            _ => {}
        }
    }
    let error_json = serde_json::to_string(args.error)?;
    let now = tx.now;
    let (status, wake_at) = match args.retry_delay_ms {
        Some(delay) => (
            StepStatus::Retrying,
            Some(add_ms(now, delay, "the retry time")?),
        ),
        None => (StepStatus::Failed, None),
    };
    let completed_at = (status == StepStatus::Failed).then_some(now);
    let seq = completed_at
        .map(|_| next_step_seq(tx, run_id))
        .transpose()?;
    let step = tx
        .conn
        .prepare_cached(concat!(
            "INSERT INTO steps (run_id, key, kind, status, attempts, error, wake_at, created_at, \
             updated_at, completed_at, seq) VALUES (?1, ?2, 'run', ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9) \
             ON CONFLICT (run_id, key) DO UPDATE SET status = excluded.status, \
             attempts = excluded.attempts, error = excluded.error, wake_at = excluded.wake_at, \
             updated_at = excluded.updated_at, completed_at = excluded.completed_at, \
             seq = excluded.seq \
             RETURNING ",
            step_cols!()
        ))?
        .query_row(
            params![
                run_id,
                key,
                status.as_str(),
                args.attempt,
                error_json,
                wake_at,
                now,
                completed_at,
                seq
            ],
            rows::step,
        )?;
    if status == StepStatus::Retrying {
        // A step failing over and over (with a large stack or error data
        // each time) must not grow the run's history by its full error per
        // attempt: the event keeps the name and the start of the message,
        // the step keeps the last error in full.
        let brief = JsonObject::new()
            .str(
                "name",
                truncate_utf8(&args.error.name, RETRY_EVENT_MESSAGE_BYTES),
            )
            .str(
                "message",
                truncate_utf8(&args.error.message, RETRY_EVENT_MESSAGE_BYTES),
            )
            .finish();
        let data = JsonObject::new()
            .int("attempt", args.attempt)
            .raw("error", &brief)
            .time("wake_at", wake_at)
            .finish();
        tx.event(
            run_id,
            RunEventType::StepRetryScheduled,
            Some(key),
            Some(&data),
        )?;
        tx.count(Stat::StepsRetried);
    } else {
        let data = JsonObject::new()
            .int("attempt", args.attempt)
            .raw("error", &error_json)
            .finish();
        tx.event(run_id, RunEventType::StepFailed, Some(key), Some(&data))?;
        tx.count(Stat::StepsFailed);
    }
    Ok(step)
}

/// When a sleep ends.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SleepUntil {
    Duration(i64),
    At(i64),
}

/// `sleep_step`: a durable timer; completes immediately if already due.
pub(crate) fn sleep_step(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    key: &str,
    until: SleepUntil,
) -> Result<Step> {
    lease(tx, run_id, lease_id)?;
    if let Some(existing) = find_step(tx, run_id, key)? {
        expect_kind(&existing, StepKind::Sleep)?;
        return Ok(existing);
    }
    let now = tx.now;
    let wake_at = match until {
        SleepUntil::Duration(ms) => add_ms(now, ms, "the wake-up time")?,
        SleepUntil::At(at) => at,
    };
    let mut new = NewStep::new(key, StepKind::Sleep, StepStatus::Waiting);
    new.wake_at = Some(wake_at);
    if wake_at <= now {
        new.status = StepStatus::Completed;
        let step = insert_step(tx, run_id, &new)?;
        tx.event(run_id, RunEventType::StepCompleted, Some(key), None)?;
        return Ok(step);
    }
    let step = insert_step(tx, run_id, &new)?;
    let data = JsonObject::new().time("wake_at", Some(wake_at)).finish();
    tx.event(run_id, RunEventType::StepSleeping, Some(key), Some(&data))?;
    Ok(step)
}

/// `wait_signal_step`: consumes the oldest buffered signal of that name, or
/// starts waiting for one (with an optional timeout).
pub(crate) fn wait_signal_step(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    key: &str,
    signal: &str,
    timeout_ms: Option<i64>,
) -> Result<Step> {
    lease(tx, run_id, lease_id)?;
    if let Some(existing) = find_step(tx, run_id, key)? {
        expect_kind(&existing, StepKind::Signal)?;
        return Ok(existing);
    }
    let now = tx.now;
    let buffered: Option<(i64, Option<String>)> = tx
        .conn
        .prepare_cached(
            "SELECT id, payload FROM signals \
             WHERE run_id = ?1 AND name = ?2 AND consumed_by_step IS NULL ORDER BY id LIMIT 1",
        )?
        .query_row([run_id, signal], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let mut new = NewStep::new(key, StepKind::Signal, StepStatus::Waiting);
    new.signal = Some(signal);
    if let Some((signal_id, payload)) = &buffered {
        tx.conn
            .prepare_cached(
                "UPDATE signals SET consumed_by_step = ?2, consumed_at = ?3 WHERE id = ?1",
            )?
            .execute(params![signal_id, key, now])?;
        new.status = StepStatus::Completed;
        new.output = payload.as_deref();
        let step = insert_step(tx, run_id, &new)?;
        let data = JsonObject::new().str("signal", signal).finish();
        tx.event(run_id, RunEventType::StepCompleted, Some(key), Some(&data))?;
        return Ok(step);
    }
    new.wake_at = timeout_ms
        .map(|t| add_ms(now, t, "the signal timeout"))
        .transpose()?;
    let step = insert_step(tx, run_id, &new)?;
    let data = JsonObject::new()
        .str("signal", signal)
        .time("timeout_at", new.wake_at)
        .finish();
    tx.event(
        run_id,
        RunEventType::StepWaitingSignal,
        Some(key),
        Some(&data),
    )?;
    Ok(step)
}

/// A validated `invoke_step` request.
pub(crate) struct InvokeArgs<'a> {
    pub(crate) key: &'a str,
    pub(crate) workflow: &'a str,
    pub(crate) queue: &'a str,
    pub(crate) input: Option<&'a str>,
    pub(crate) timeout_ms: Option<i64>,
    pub(crate) metadata: Option<&'a str>,
}

/// `invoke_step`: starts a child run and waits for it.
pub(crate) fn invoke_step(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    args: &InvokeArgs<'_>,
) -> Result<Step> {
    lease(tx, run_id, lease_id)?;
    if let Some(existing) = find_step(tx, run_id, args.key)? {
        expect_kind(&existing, StepKind::Invoke)?;
        return Ok(existing);
    }
    let child = insert_run(
        tx,
        &NewRun {
            workflow: args.workflow,
            queue: args.queue,
            input: args.input,
            metadata: args.metadata,
            idempotency_key: None,
            parent: Some((run_id, args.key)),
            schedule_id: None,
            start: StartAt::Now,
            timeout_ms: args.timeout_ms,
        },
    )?;
    let child_id = &child.summary.id;
    let mut new = NewStep::new(args.key, StepKind::Invoke, StepStatus::Waiting);
    new.child_run_id = Some(child_id);
    let step = insert_step(tx, run_id, &new)?;
    let data = JsonObject::new()
        .str("child_run_id", child_id)
        .str("workflow", args.workflow)
        .finish();
    tx.event(
        run_id,
        RunEventType::StepChildStarted,
        Some(args.key),
        Some(&data),
    )?;
    Ok(step)
}

/// `suspend_run`: parks the run until its earliest timer, or until a signal /
/// child run wakes it.
pub(crate) fn suspend_run(tx: &mut Tx<'_>, run_id: &str, lease_id: &str) -> Result<RunSummary> {
    let held = lease(tx, run_id, lease_id)?;
    let now = tx.now;
    let wake_at = if held.wake_pending {
        Some(now)
    } else {
        let (earliest, open_waits): (Option<i64>, i64) = tx
            .conn
            .prepare_cached(
                "SELECT MIN(wake_at), COALESCE(SUM(status = 'waiting' AND wake_at IS NULL), 0) \
                 FROM steps WHERE run_id = ?1 AND status IN ('waiting', 'retrying')",
            )?
            .query_row([run_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if earliest.is_none() && open_waits == 0 {
            return Err(EngineError::InvalidState(format!(
                "run {run_id} has nothing to wait for (no waiting or retrying steps)"
            )));
        }
        earliest
    };
    let summary = tx
        .conn
        .prepare_cached(concat!(
            "UPDATE runs SET status = 'suspended', wake_at = ?2, wake_pending = 0, \
             lease_id = NULL, lease_ms = NULL, lease_expires_at = NULL, updated_at = ?3 \
             WHERE id = ?1 RETURNING ",
            summary_cols!()
        ))?
        .query_row(params![run_id, wake_at, now], rows::run_summary)?;
    let data = JsonObject::new().time("wake_at", wake_at).finish();
    tx.event(run_id, RunEventType::RunSuspended, None, Some(&data))?;
    if wake_at.is_some() {
        tx.notify_queue(&held.queue);
    }
    Ok(summary)
}

/// `complete_run` / `fail_run`: finishes a leased run, cancelling its
/// non-terminal children.
pub(crate) fn finish_leased(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    finish: &Finish<'_>,
) -> Result<RunSummary> {
    lease(tx, run_id, lease_id)?;
    finish_run(tx, run_id, finish, Some("parent run finished"))?
        .ok_or_else(|| internal("leased run was not active"))
}

/// `release_run`: gives the run back without finishing it.
pub(crate) fn release_run(
    tx: &mut Tx<'_>,
    run_id: &str,
    lease_id: &str,
    delay_ms: i64,
) -> Result<RunSummary> {
    let held = lease(tx, run_id, lease_id)?;
    let wake_at = add_ms(tx.now, delay_ms, "the wake-up time")?;
    let summary = tx
        .conn
        .prepare_cached(concat!(
            "UPDATE runs SET status = 'pending', wake_at = ?2, wake_pending = 0, \
             lease_id = NULL, lease_ms = NULL, lease_expires_at = NULL, updated_at = ?3 \
             WHERE id = ?1 RETURNING ",
            summary_cols!()
        ))?
        .query_row(params![run_id, wake_at, tx.now], rows::run_summary)?;
    let data = JsonObject::new().time("wake_at", Some(wake_at)).finish();
    tx.event(run_id, RunEventType::RunReleased, None, Some(&data))?;
    tx.notify_queue(&held.queue);
    Ok(summary)
}
