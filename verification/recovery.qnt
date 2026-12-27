// One run, one worker that can restart, one durable step. Time is in ms.
// due is wake_at while pending and lease_expires_at while running.
module recovery {
  type Run = { status: str, attempt: int, lost: int, due: int, saved: int }
  var state: Run
  var before: Run
  var now: int
  var op: str

  pure val initial = { status: "pending", attempt: 0, lost: 0, due: 0, saved: 0 }
  pure def terminal(r: Run): bool = Set("completed", "cancelled", "failed").contains(r.status)
  pure def backoff(n: int): int = if (n == 1) 0 else 5000 * 2^(n - 2)

  action init = all { state' = initial, before' = initial, now' = 0, op' = "start" }
  action act(label: str, nextRun: Run, elapsed: int): bool = all {
    before' = state, state' = nextRun, now' = now + elapsed, op' = label
  }

  action poll = {
    val ready = state.status == "pending" and now >= state.due
    val claimed = { ...state, status: "running", attempt: state.attempt + 1, due: now + 1000 }
    act("poll", if (ready) claimed else state, 0)
  }

  action reap = {
    val n = state.lost + 1
    val expired = if (n == 5) { ...state, status: "failed", lost: n, due: 0 }
                  else { ...state, status: "pending", lost: n, due: now + backoff(n) }
    act("tick", if (state.status == "running" and now >= state.due) expired else state, 0)
  }

  action save = {
    nondet value = Set(1, 2).oneOf()
    val first = if (state.saved == 0) value else state.saved
    act(if (value == 1) "one" else "two", { ...state, saved: first, due: now + 1000, lost: 0 }, 0)
  }

  val active = state.status == "running"
  action step = any {
    poll,
    all { active, save },
    all { active, act("beat", { ...state, due: now + 1000 }, 0) },
    all { active, act("age", state, 1000) },
    all { active, act("almost", state, 999) },
    all { active, act("ms", state, 1) },
    all { active, reap },
    all { active, act("release", { ...state, status: "pending", due: now, lost: 0 }, 0) },
    all { active and state.attempt > 1, act("finish", { ...state, status: "completed", due: 0, lost: 0 }, 0) },
    all { state.status == "pending" and state.due > now, act("wait", state, state.due - now) },
    all { state.attempt > 1 and not(terminal(state)), act("cancel", { ...state, status: "cancelled", due: 0 }, 0) },
    // A delayed request from the most recently revoked lease.
    all { state.attempt > (if (state.status == "running") 1 else 0), act("stale", state, 0) },
  }

  val safety = and {
    before.saved == 0 or state.saved == before.saved,
    not(terminal(before)) or state == before,
    op != "stale" or state == before,
    state.attempt >= before.attempt,
    (state.status == "failed") == (state.lost == 5),
    state.status != "running" or state.attempt > 0,
  }
}
