import Std

/- One run, one completed-step slot. A fresh lease is named by its claim
   number. Real opaque lease IDs are retained by the engine test. -/
inductive Phase where
  | pending | running | completed | cancelled | failed
  deriving DecidableEq

structure Run where
  phase : Phase := .pending
  attempt : Nat := 0
  lost : Nat := 0
  due : Nat := 0
  saved : Option Nat := none

inductive Request where
  | beat | save (value : Nat) | release | finish

inductive Op where
  | poll | tick | cancel | send (lease : Nat) (req : Request)

def terminal (s : Run) : Prop := s.phase ≠ .pending ∧ s.phase ≠ .running

def applyRequest (s : Run) (now : Nat) : Request → Run
  | .beat => { s with due := now + 1000 }
  | .save v => { s with due := now + 1000, lost := 0, saved := s.saved.or (some v) }
  | .release => { s with phase := .pending, due := now, lost := 0 }
  | .finish => { s with phase := .completed, due := 0, lost := 0 }

-- The timer pass revokes the lease. Merely reaching its deadline does not.
def step (s : Run) (now : Nat) : Op → Run
  | .poll =>
    if s.phase = .pending ∧ s.due ≤ now then
      { s with phase := .running, attempt := s.attempt + 1, due := now + 1000 }
    else s
  | .tick =>
    if s.phase = .running ∧ s.due ≤ now then
      if s.lost ≥ 4 then { s with phase := .failed, lost := s.lost + 1, due := 0 }
      else
        let delay := if s.lost = 0 then 0 else 5000 * 2 ^ (s.lost - 1)
        { s with phase := .pending, lost := s.lost + 1, due := now + delay }
    else s
  | .cancel =>
    if s.phase = .pending ∨ s.phase = .running then { s with phase := .cancelled, due := 0 }
    else s
  | .send lease req =>
    if s.phase = .running ∧ lease = s.attempt then applyRequest s now req else s

def replay (s : Run) (xs : List (Nat × Op)) : Run :=
  xs.foldl (fun r x => step r x.1 x.2) s

theorem savedStep (s : Run) (now v : Nat) (op : Op) (h : s.saved = some v) :
    (step s now op).saved = some v := by
  cases op with
  | send _ req => cases req <;> simp [step, applyRequest, h, Option.or] <;> split <;> simp [h, Option.or]
  | _ => simp [step] <;> (repeat' split) <;> exact h

theorem firstResultPersists (s : Run) (v : Nat) (xs : List (Nat × Op)) (h : s.saved = some v) :
    (replay s xs).saved = some v := by
  induction xs generalizing s with
  | nil => exact h
  | cons x xs ih => exact ih _ (savedStep s x.1 v x.2 h)

theorem commitSurvives (s : Run) (now v : Nat) (xs : List (Nat × Op))
    (active : s.phase = .running) (fresh : s.saved = none) :
    (replay (step s now (.send s.attempt (.save v))) xs).saved = some v := by
  apply firstResultPersists
  simp [step, active, applyRequest, fresh, Option.or]

theorem attemptsMonotone (s : Run) (xs : List (Nat × Op)) :
    s.attempt ≤ (replay s xs).attempt := by
  induction xs generalizing s with
  | nil => exact Nat.le_refl _
  | cons x xs ih =>
    apply Nat.le_trans _ (ih (step s x.1 x.2))
    cases x.2 with
    | send _ req => cases req <;> simp [step, applyRequest] <;> split <;> simp
    | _ => simp [step] <;> (repeat' split) <;> simp

-- No later retry can make an older token current again.
theorem staleForever (s : Run) (xs : List (Nat × Op)) (now lease : Nat) (req : Request)
    (old : lease < s.attempt) :
    step (replay s xs) now (.send lease req) = replay s xs := by
  have lt := Nat.lt_of_lt_of_le old (attemptsMonotone s xs)
  simp [step, Nat.ne_of_lt lt]

-- Immediately after reaping, the revoked lease still has the same attempt
-- number. Before the next claim no request is accepted. After it, staleForever applies.
theorem revokedForever (s : Run) (xs : List (Nat × Op)) (now : Nat) (req : Request)
    (inactive : s.phase ≠ .running) :
    step (replay s xs) now (.send s.attempt req) = replay s xs := by
  induction xs generalizing s with
  | nil => simp [replay, step, inactive]
  | cons x xs ih =>
    change step (replay (step s x.1 x.2) xs) now _ = replay (step s x.1 x.2) xs
    cases x.2 with
    | poll =>
      simp only [step]
      split
      · exact staleForever _ xs now _ req (Nat.lt_succ_self _)
      · exact ih _ inactive
    | cancel =>
      simp only [step]
      split
      · exact ih { s with phase := .cancelled, due := 0 } (by simp)
      · exact ih _ inactive
    | _ => simpa [step, inactive] using ih s inactive

theorem reapedLeaseCannotWrite (s : Run) (xs : List (Nat × Op)) (atMs now : Nat)
    (req : Request) (running : s.phase = .running) (due : s.due ≤ atMs) :
    let next := replay (step s atMs .tick) xs
    step next now (.send s.attempt req) = next := by
  let expired := step s atMs .tick
  have inactive : expired.phase ≠ .running := by
    simp [expired, step, running, due]
    split <;> simp
  have same : expired.attempt = s.attempt := by
    simp [expired, step, running, due]
    split <;> rfl
  exact same ▸ revokedForever expired xs now req inactive

theorem terminalAbsorbs (s : Run) (xs : List (Nat × Op)) (h : terminal s) :
    replay s xs = s := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    have fixed : step s x.1 x.2 = s := by cases x.2 <;> simp [step, h.1, h.2]
    change replay (step s x.1 x.2) xs = s
    rw [fixed, ih]

-- Execute the proved transition function on the same commands as the engine.
def command (s : Run) (now : Nat) (label : String) : IO (Run × Nat) := do
  let send := fun req => step s now (.send s.attempt req)
  match label with
  | "start" => return ({}, 0)
  | "poll" => return (step s now .poll, now)
  | "tick" => return (step s now .tick, now)
  | "cancel" => return (step s now .cancel, now)
  | "one" => return (send (.save 1), now)
  | "two" => return (send (.save 2), now)
  | "beat" => return (send .beat, now)
  | "release" => return (send .release, now)
  | "finish" => return (send .finish, now)
  | "age" => return (s, now + 1000)
  | "almost" => return (s, now + 999)
  | "ms" => return (s, now + 1)
  | "wait" => return (s, max now s.due)
  | "stale" =>
    let old := if s.phase = .running then s.attempt - 1 else s.attempt
    return (step s now (.send old (.save 9)), now)
  | _ => throw (IO.userError s!"unknown command {label}")

def main : IO Unit := do
  let input ← IO.getStdin
  repeat
    let line ← input.getLine
    if line.isEmpty then break
    let mut s : Run := {}
    let mut now := 0
    for label in line.trim.splitOn " " do
      (s, now) ← command s now label
      let status := match s.phase with
        | .pending => "pending"
        | .running => "running"
        | .completed => "completed"
        | .cancelled => "cancelled"
        | .failed => "failed"
      IO.println s!"{label} {status} {s.attempt} {s.lost} {s.due} {s.saved.getD 0} {now}"
