# Verify worker recovery

**English** · [日本語](README.ja.md) · [Development](../docs/development.md)

A worker saves a step result, stops, then claims the run again under the same worker ID.
These checks verify that late requests from the previous lease cannot overwrite results and
that the SDK skips completed steps on replay.

## Run the checks

On Linux, set up the [development environment](../docs/development.md) and Lean 4.
elan reads [lean-toolchain](lean-toolchain). For a standalone binary, set `LEAN` to its
absolute path. From the repository root, run the default suite or supply a seed.

```sh
make verify
VERIFY_SEED=0x365fab make verify
```

CI defaults to `0xc41b1`. To reproduce a failure, use the seed in the log.
Engine failures print the zero-based trace index, operations, and expected states.
For SDK failures, fast-check shrinks the input and prints a counterexample.

## What the checks cover

1. [Quint](recovery.qnt) generates 128 traces of 24 operations and checks the invariants after
   each transition. Clock advancement and timer processing are separate. A heartbeat or step
   write can still renew a lease after the deadline if the server has yet to reclaim it.
2. [Lean](Recovery.lean) checks the model's theorems and runs the same traces using the transition
   function from the proofs. The [comparison script](verify.py) checks state, attempt number,
   consecutive expiries, deadline, saved result, and time after every operation. Four fixed traces
   cover one millisecond before expiry, the deadline itself, renewal before reclamation, repeated
   expiry, and progress resetting the expiry count.
3. [Blood tests](../tests/engine_recovery_tests.blood) open a fresh SQLite database per trace
   and call the API handlers with a manual clock. They use lease IDs from poll responses to verify
   rejection of stale heartbeats, step writes, and completion requests. They compare run and step
   reads after each operation, check history on reacquisition, and verify database integrity.
4. [SDK property tests](../sdk/typescript/test/unit/recovery.test.ts) generate 100 cases with
   one to eight JSON outputs and an interruption point. They seed a test server with the completed
   prefix, run the actual worker, and compare callback order, final output, and stored history.
   These tests also run under `make sdk-test`.

## Scope

The Lean proofs cover traces of arbitrary length for one run, one step, and a fresh lease per attempt.
The first recorded result stays fixed, reclaimed leases remain invalid even after reacquisition,
and terminal runs stay terminal. The model excludes manual retries, history deletion, and interactions
between runs.

Quint simulation and implementation comparisons cover a finite set of traces. Separate
[durability tests](../tests/durability_tests.blood) exercise process termination and server restarts.
A crash between calling an external API and saving its result can still repeat that call.
Use idempotency keys for external effects.
