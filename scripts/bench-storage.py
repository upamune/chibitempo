#!/usr/bin/env python3
"""Check recovery, then compare fresh Pulse servers over loopback HTTP."""
import argparse
import concurrent.futures
import contextlib
import http.client
import itertools
import json
import math
import os
import platform
import re
import socket
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def api(conn, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    conn.request("GET" if data is None else "POST", "/v1/" + path, data,
                 {"Content-Type": "application/json"})
    response = conn.getresponse()
    raw = response.read()
    require(200 <= response.status < 300, (path, response.status, raw[:300]))
    return json.loads(raw) if raw else {}


@contextlib.contextmanager
def server(binary, db):
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        address = "127.0.0.1:%d" % s.getsockname()[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith("PULSE_")}
    process = subprocess.Popen([binary, "serve", "--db", db, "--listen", address,
                                "--synchronous", "full"], env=env, cwd=db.parent)
    stats = {}
    try:
        with contextlib.closing(http.client.HTTPConnection(address, timeout=10)) as c:
            deadline = time.monotonic() + 10
            while True:
                try:
                    api(c, "stats")
                    break
                except ConnectionRefusedError:
                    c.close()
                    require(process.poll() is None and time.monotonic() < deadline, "startup failed")
                    time.sleep(.01)
            yield address, c, process, stats
    finally:
        if process.poll() is None:
            process.terminate()
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
            stats["peak_mib"] = round(usage.ru_maxrss / (1024**2 if sys.platform == "darwin" else 1024), 2)
            stats["cpu_s"] = round(usage.ru_utime + usage.ru_stime, 4)
            require(process.returncode == 0, ("shutdown", process.returncode))
        elif process.returncode != -9:
            raise RuntimeError(("unexpected exit", process.returncode))


def claim(c, lane, path, worker):
    tasks = api(c, "worker/poll", {"worker_id": worker, "queue": lane, "wait_ms": 0,
                                   "max_tasks": 1, "workflows": [{"name": "bench"}]})["tasks"]
    require(len(tasks) == 1 and path == "runs/" + tasks[0]["run"]["id"], tasks)
    return tasks[0]


def start(c, lane, i, padding=""):
    value = {"lane": lane, "i": i}
    if padding:
        value["payload"] = padding
    run = api(c, "runs", {"workflow": "bench", "queue": lane, "input": value})["run"]
    path = "runs/" + run["id"]
    task = claim(c, lane, path, "worker-" + lane)
    require(task["run"]["input"] == value and not task["steps"], task)
    lease = {"lease_id": task["lease_id"]}
    step = api(c, path + "/steps/complete", dict(lease, key="save", output=value))
    require(step["output"] == value and step["attempts"] == 1, step)
    return path, lease, value


def finish(c, path, lease, value):
    result = api(c, path + "/complete", dict(lease, output=value))
    require(result["status"] == "completed", result)
    run = api(c, path)
    require(run["status"] == "completed" and run["output"] == value, run)


def check(db, count, recovery=False, held=0):
    # Use an independent SQLite implementation after the last server exits.
    with contextlib.closing(sqlite3.connect(db)) as conn:
        for query, expected in [
            ("PRAGMA integrity_check", [("ok",)]),
            ("PRAGMA foreign_key_check", []),
            ("SELECT status,count(*) FROM runs GROUP BY status ORDER BY status",
             [("completed", count)] + ([("running", held)] if held else [])),
            ("SELECT count(*) FROM run_outputs o JOIN run_inputs i ON i.run_id=o.run_id "
             "JOIN steps s ON s.run_id=i.run_id AND s.key='save' "
             "WHERE o.output=i.input AND s.output=i.input", [(count,)]),
            ("SELECT count(*) FROM steps WHERE key='save' AND attempts=1 AND status='completed'", [(count,)]),
            ("SELECT count(*) FROM events", [(count * (8 if recovery else 4) + 2 * held,)]),
        ]:
            actual = conn.execute(query).fetchall()
            require(actual == expected, (query, expected, actual[:8]))
        return conn.execute("PRAGMA page_size").fetchone()[0]


def recover(binary):
    with tempfile.TemporaryDirectory() as tmp:
        db = Path(tmp) / "test.db"
        with server(binary, db) as (_, c, proc, _):
            path, lease, value = start(c, "replay", 1)
            api(c, path + "/steps/sleep", dict(lease, key="nap", duration_ms=500))
            run = api(c, path + "/suspend", lease)
            require(run["status"] == "suspended", run)
            proc.kill()
            proc.wait()
        time.sleep(.55)
        with server(binary, db) as (_, c, _, _):
            task = claim(c, "replay", path, "replacement")
            steps = {s["key"]: s for s in task["steps"]}
            require(steps["save"]["output"] == value and steps["save"]["attempts"] == 1
                    and steps["nap"]["status"] == "completed", task)
            finish(c, path, {"lease_id": task["lease_id"]}, value)
            require(api(c, "stats")["runs"]["completed"] == 1, "recovery counters")
        check(db, 1, recovery=True)


def hold_leases(c, count):
    # Keep another queue busy while measured workers look for their own tasks.
    for _ in range(count):
        run = api(c, "runs", {"workflow": "busy", "queue": "background"})["run"]
        tasks = api(c, "worker/poll", {
            "worker_id": "background", "queue": "background", "wait_ms": 0,
            "workflows": [{"name": "busy"}], "max_tasks": 1, "lease_ms": 3600000,
        })["tasks"]
        require(len(tasks) == 1 and tasks[0]["run"]["id"] == run["id"], tasks)


def sample(binary, lanes, warmup, count, payload_bytes=0, held=0):
    padding = "x" * payload_bytes

    def loop(lane, n, offset):
        timings = []
        c = clients[lane]
        for i in range(offset, offset + n):
            begin = time.perf_counter()
            finish(c, *start(c, str(lane), i, padding))
            timings.append(1000 * (time.perf_counter() - begin))
        return timings

    with tempfile.TemporaryDirectory() as tmp:
        db = Path(tmp) / "test.db"
        with server(binary, db) as (address, c, proc, stats), contextlib.ExitStack() as stack:
            hold_leases(c, held)
            clients = [stack.enter_context(contextlib.closing(
                http.client.HTTPConnection(address, timeout=15))) for _ in range(lanes)]
            pool = stack.enter_context(concurrent.futures.ThreadPoolExecutor(lanes))
            for f in [pool.submit(loop, i, warmup, 0) for i in range(lanes)]:
                f.result()
            if os.getenv("PROFILE_STORAGE"):
                print("sampling PID", proc.pid, flush=True)
            t = time.perf_counter()
            jobs = [pool.submit(loop, i, count // lanes, warmup) for i in range(lanes)]
            ms = [v for f in jobs for v in f.result()]
            elapsed = time.perf_counter() - t
            total = count + warmup * lanes
            runs = api(c, "stats")["runs"]
            require(runs["completed"] == total and runs["running"] == held
                    and sum(runs.values()) == total + held, runs)
            # Server counters include warmup and housekeeping. Only the
            # end-to-end timings above exclude that work.
            c.request("GET", "/metrics")
            response = c.getresponse()
            require(response.status == 200, response.status)
            for line in response.read().decode().splitlines():
                # The prefix is the project's name when that build was made.
                if match := re.match(r"[a-z]+_db_write_(\w+) (\S+)$", line):
                    stats[match[1]] = float(match[2])
        stats["page_bytes"] = check(db, total, held=held)
        return dict(stats, runs_s=round(count / elapsed, 2), median_ms=round(statistics.median(ms), 3),
                    p95_ms=round(sorted(ms)[math.ceil(.95 * count) - 1], 3),
                    db_bytes=db.stat().st_size)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for engine in ("sqlite", "bsqlite"):
        p.add_argument("--" + engine, type=Path, required=True)
    p.add_argument("--previous-bsqlite", type=Path, help="include the unoptimized port as a third server")
    p.add_argument("--payload-bytes", type=int, default=0, help="additional ASCII bytes in input and results")
    p.add_argument("--held", type=int, default=0, help="unrelated running jobs leased before warmup")
    p.add_argument("--runs", type=int, default=1000)
    p.add_argument("--warmup", type=int, default=10, help="untimed workflows per lane")
    p.add_argument("--lanes", type=int, nargs="+", default=[1, 4])
    p.add_argument("--repeat", type=int, default=6)
    p.add_argument("--recovery", type=int, default=3, help="SIGKILL trials per engine")
    p.add_argument("--out", type=Path)
    args = p.parse_args()
    if min(args.lanes) < 1 or args.runs <= 0 or any(args.runs % n for n in args.lanes):
        p.error("--runs must be positive and divisible by each lane count")
    if min(args.warmup, args.recovery, args.payload_bytes, args.held) < 0 or args.repeat < 1:
        p.error("invalid payload size, held leases, warmup, recovery or repeat count")
    engines = [("sqlite", args.sqlite.resolve()), ("bsqlite", args.bsqlite.resolve())]
    if args.previous_bsqlite:
        engines.insert(1, ("previous", args.previous_bsqlite.resolve()))
    # Balance the order of each pair and each engine's position.
    orders = list(itertools.permutations(engines))
    results = dict(system=platform.system(), arch=platform.machine(), python=platform.python_version(),
                   checker=sqlite3.sqlite_version, cores=os.cpu_count(), load=os.getloadavg(),
                   binary_bytes={k: v.stat().st_size for k, v in engines},
                   runs=args.runs, warmup_per_lane=args.warmup, recovery_per_engine=args.recovery,
                   payload_bytes=args.payload_bytes, held=args.held, samples=[])
    for i in range(args.recovery):
        for name, binary in orders[i % len(orders)]:
            recover(binary)
            print(name, "recovered", i + 1, flush=True)
    for lanes in args.lanes:
        for i in range(args.repeat):
            for name, binary in orders[i % len(orders)]:
                row = dict(engine=name, lanes=lanes, trial=i + 1,
                           **sample(binary, lanes, args.warmup, args.runs, args.payload_bytes, args.held))
                results["samples"].append(row)
                print(row, flush=True)
    for lanes in args.lanes:
        for name, _ in engines:
            rows = [r for r in results["samples"] if r["lanes"] == lanes and r["engine"] == name]
            rates = [r["runs_s"] for r in rows]
            print(f"{name} ({lanes} clients) {statistics.median(rates):.1f} runs/s "
                  f"[{min(rates):.1f}, {max(rates):.1f}], "
                  f"p95 {statistics.median(r['p95_ms'] for r in rows):.2f} ms, "
                  f"peak RSS {statistics.median(r['peak_mib'] for r in rows):.1f} MiB")
    if args.out:
        args.out.write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()
