"""Exercise a real Git dependency from a separate Blood application."""

import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import tempfile
import time
from urllib.error import URLError
from urllib.request import Request, urlopen


ROOT = Path(__file__).resolve().parents[1]
SDK = ROOT / "sdk/blood"
BLOOD = os.environ.get("BLOOD", "blood")
SOURCE = "https://github.com/upamune/chibitempo"


def prepare(tmp, published):
    # Use the same Git subdirectory layout on uncommitted and published builds.
    app = tmp / "consumer"
    shutil.copytree(SDK / "example", app, ignore=shutil.ignore_patterns("package.lock", ".blood"))
    # Both guides must compile the exact application we exercise.
    for guide in ("README.md", "README.ja.md"):
        manifest, workflow, program = re.findall(r"^`{3}blood\n(.*?)^`{3}$", (SDK / guide).read_text(), re.M | re.S)
        assert manifest == (app / "package.blood").read_text(), guide
        assert workflow + "\n" + program == (app / "main.blood").read_text(), guide
    if not published:
        repo = tmp / "source"
        shutil.copytree(SDK, repo / "sdk/blood", ignore=shutil.ignore_patterns(".blood", "build", "package.lock.old"))
        subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
        subprocess.run(["git", "add", "sdk/blood"], cwd=repo, check=True)
        subprocess.run(["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                        "-c", "commit.gpgsign=false", "commit", "-qm", "Test SDK snapshot"], cwd=repo, check=True)
        manifest = app / "package.blood"
        source = manifest.read_text()
        assert source.count(SOURCE) == 1
        manifest.write_text(source.replace(SOURCE, repo.as_uri()))
    for command in (["pkg", "lock"], ["check"], ["build", "app.main", "-o", "./welcome"]):
        subprocess.run([BLOOD, *command], cwd=app, check=True)
    lock = (app / "package.lock").read_text()
    assert 'path: "sdk/blood"' in lock and "allow_ffi: true" not in lock
    return app


def exercise(app, binary, data):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{sock.getsockname()[1]}"
    url = "http://" + addr
    token = secrets.token_hex(32)
    env = {k: v for k, v in os.environ.items() if not k.startswith("CHIBITEMPO_")}
    env.update(CHIBITEMPO_URL=url, CHIBITEMPO_AUTH_TOKEN=token)

    def get(path):
        req = Request(url + path, headers={"Authorization": "Bearer " + token})
        with urlopen(req, timeout=3) as response:
            return json.load(response)

    def run():
        return subprocess.run([app / "welcome"], cwd=app, env=env, text=True, capture_output=True,
                              check=True, timeout=20)

    with subprocess.Popen([binary, "serve", "--listen", addr], cwd=data, env=env) as server:
        try:
            for _ in range(100):
                if server.poll() is not None:
                    raise RuntimeError("server exited before becoming ready")
                try:
                    get("/v1/stats")
                    break
                except URLError:
                    time.sleep(0.1)
            else:
                raise TimeoutError("waiting for server readiness")

            first = run()
            assert "Suspended" in first.stdout
            item, = get("/v1/runs")["items"]
            run_id = item["id"]
            assert item["status"] == "suspended" and first.stderr.count(f"{run_id}:greet") == 1
            second = run()
            assert "Creating greeting" not in second.stderr and second.stdout.strip() == "Hello, Ada!"
            item, = get("/v1/runs")["items"]
            assert item["id"] == run_id and item["status"] == "completed"
            steps = get(f"/v1/runs/{run_id}/steps")["items"]
            assert [(s["key"], s["status"]) for s in steps] == [("greet", "completed"), ("pause", "completed")]
            assert steps[0]["attempts"] == 1
            print("A fresh Blood process resumed the original run without repeating greet.", flush=True)

            with socket.socket() as offline:
                offline.bind(("127.0.0.1", 0))
                env.update(CHIBITEMPO_TEST_URL=url, CHIBITEMPO_TEST_TOKEN=token, BLOOD_NO_VERDICT_CACHE="1",
                           CHIBITEMPO_TEST_OFFLINE=f"http://127.0.0.1:{offline.getsockname()[1]}")
                subprocess.run([BLOOD, "test", "--show-output"], cwd=app, env=env, check=True, timeout=150)
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise
            assert server.returncode == 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "build/chibitempo")
    parser.add_argument("--published", action="store_true", help="Fetch the published SDK from GitHub")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        exercise(prepare(tmp, args.published), args.binary.resolve(), tmp)
