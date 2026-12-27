"""Check Quint's ITF traces with Lean, then replay them against the Blood engine."""

import json
import os
from pathlib import Path
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
SEED = os.environ.get("VERIFY_SEED", "0xc41b1")
SAMPLES = 128
STEPS = 24

# Exercise narrow races and the entire backoff ladder on every seed.
EDGES = [
    "start poll one almost tick ms tick stale poll stale two finish stale poll",
    "start poll age beat tick age two tick age tick poll one release poll cancel stale",
    "start poll age tick poll beat age tick poll wait poll age tick wait poll age tick wait poll age tick stale poll",
    "start poll age tick poll one age tick poll two age tick poll beat release stale poll finish",
]


def decode(obj):
    return int(obj["#bigint"]) if "#bigint" in obj else obj


def generate(work):
    quint = HERE / "node_modules/.bin/quint"
    subprocess.run([quint, "typecheck", "recovery.qnt"], cwd=HERE, check=True)
    subprocess.run([
        quint, "run", "recovery.qnt", "--backend=typescript", "--invariant=safety",
        f"--seed={SEED}", f"--max-steps={STEPS}", f"--max-samples={SAMPLES}",
        f"--n-traces={SAMPLES}", f"--out-itf={work}/trace-{{seq}}.json", "--verbosity=1",
    ], cwd=HERE, check=True)
    traces = []
    for i in range(SAMPLES):
        data = json.loads((work / f"trace-{i}.json").read_text(), object_hook=decode)
        states = data["states"]
        if len(states) != STEPS + 1 or states[0]["op"] != "start":
            raise ValueError(f"incomplete Quint trace {i}")
        traces.append([
            "{op} {status} {attempt} {lost} {due} {saved} {now}".format(
                op=s["op"], now=s["now"], **s["state"]
            ) for s in states
        ])
    # Prevent a stuttering generator from quietly losing the critical races.
    transitions = {(row.split()[0], row.split()[1]) for t in traces for row in t}
    missing = {("tick", "pending"), ("stale", "running"), ("finish", "completed")} - transitions
    if missing:
        raise ValueError(f"missing Quint transitions: {missing}")
    return traces


def check_models(traces):
    commands = [" ".join(row.split()[0] for row in trace) for trace in traces] + EDGES
    lean = subprocess.run(
        [os.environ.get("LEAN", "lean"), "-DwarningAsError=true", "--run", "Recovery.lean"],
        cwd=HERE, input="\n".join(commands) + "\n", text=True, stdout=subprocess.PIPE,
    )
    if lean.returncode:
        print(lean.stdout)
        lean.check_returncode()
    rows = iter(lean.stdout.splitlines())
    generated = len(traces)
    for i, line in enumerate(commands):
        expected = [next(rows) for _ in line.split()]
        if i < generated:
            if traces[i] != expected:
                raise ValueError(f"trace {i}: {line}\nQuint: {traces[i]}\nLean: {expected}")
        else:
            traces.append(expected)
    if next(rows, None) is not None:
        raise ValueError("unexpected extra Lean output")


def main():
    print(f"Quint seed {SEED}", flush=True)
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        traces = generate(work)
        check_models(traces)
        path = work / "traces"
        path.write_text("".join(",".join(t) + "\n" for t in traces))
        print(f"Replaying {len(traces)} traces, {sum(map(len, traces))} states", flush=True)
        subprocess.run([
            os.environ.get("BLOOD", "blood"), "test", "--slot", "verify", "--exact",
            "-k", "recovery matches the reference model",
        ], cwd=HERE.parent, check=True, env={
            **os.environ, "CHIBITEMPO_TRACES": str(path), "BLOOD_NO_VERDICT_CACHE": "1",
        })
        # A renamed test, filtered environment or cached verdict must not pass.
        if (work / "traces.checked").read_text() != str(len(traces)):
            raise ValueError("engine did not replay all traces")


if __name__ == "__main__":
    main()
