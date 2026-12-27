"""Exercise the two README examples using the public npm package and a released or local binary."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import subprocess
import tempfile
import time
from urllib.error import URLError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]


def download(directory, version):
    name = f"chibitempo-{version}-x86_64-linux-static"
    archive = f"{name}.tar.gz"
    base = f"https://github.com/upamune/chibitempo/releases/download/{version}"
    for file in [archive, archive + ".sha256"]:
        subprocess.run(["curl", "-fsSLO", "--retry", "3", f"{base}/{file}"], cwd=directory, check=True)
    digest, filename = (directory / (archive + ".sha256")).read_text().split()
    if filename != archive or hashlib.sha256((directory / archive).read_bytes()).hexdigest() != digest:
        raise RuntimeError(f"Release checksum mismatch for {archive}")
    subprocess.run(["tar", "-xzf", archive, f"{name}/chibitempo"], cwd=directory, check=True)
    return directory / name / "chibitempo"


def wait_for(fn, process, seconds=10):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        if process.poll() is not None:
            raise RuntimeError(f"Process exited early with {process.returncode}")
        try:
            result = fn()
            if result:
                return result
        except URLError:
            pass
        time.sleep(0.1)
    raise TimeoutError(f"Timed out waiting for {fn.__name__}")


def exercise(binary, directory, readme, version):
    directory.mkdir()
    code, = re.findall(r"^```ts\n(.*?)^```$", readme.read_text(), re.M | re.S)
    (directory / "welcome.ts").write_text(code)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = "127.0.0.1:" + str(sock.getsockname()[1])
    url = "http://" + address
    token = secrets.token_hex(32)
    env = {k: v for k, v in os.environ.items() if not k.startswith("CHIBITEMPO_")}
    env.update(CHIBITEMPO_URL=url, CHIBITEMPO_AUTH_TOKEN=token)

    def get(path):
        req = Request(url + path, headers={"Authorization": "Bearer " + token})
        with urlopen(req, timeout=2) as response:
            return json.load(response)

    def waiting():
        runs = get("/v1/runs?status=suspended")["items"]
        if runs:
            return runs[0]["id"]

    with subprocess.Popen([binary, "serve", "--listen", address], env=env, cwd=directory) as server:
        try:
            stats = wait_for(lambda: get("/v1/stats"), server)
            assert stats["version"] == version.removeprefix("v"), stats["version"]
            cmd = ["node", "welcome.ts"]
            with subprocess.Popen(cmd, cwd=directory, env=env, stdout=subprocess.PIPE, text=True) as worker:
                try:
                    run_id = wait_for(waiting, worker, 8)
                    steps = get(f"/v1/runs/{run_id}/steps")["items"]
                    user = next(s["output"]["id"] for s in steps if s["key"] == "create-user")
                    worker.send_signal(signal.SIGINT)
                    first, _ = worker.communicate(timeout=5)
                finally:
                    if worker.poll() is None:
                        worker.kill()
            second = subprocess.run(cmd, cwd=directory, env=env, timeout=60, check=True,
                                    stdout=subprocess.PIPE, text=True).stdout
            run = get(f"/v1/runs/{run_id}")
            assert run["status"] == "completed" and run["output"]["userId"] == user
            assert len(get("/v1/runs")["items"]) == 1
            log = "ユーザーを作成" if readme.name.endswith(".ja.md") else "Creating user"
            assert first.count(log) == 1 and log not in second
            assert second.count(f"{run_id}:send-mail") == 1 and user in second
            print(f"{readme.name} passed. Reused the saved user ID and sent one simulated email.")
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise
            assert server.returncode == 0, server.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Use a native build instead of the published Linux x86_64 binary")
    args = parser.parse_args()
    guides = [ROOT / "README.md", ROOT / "README.ja.md"]
    versions = {re.search(r"^VERSION=(v\d+\.\d+\.\d+)$", p.read_text(), re.M)[1] for p in guides}
    version, = versions
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        binary = args.binary.resolve() if args.binary else download(directory, version)
        (directory / "package.json").write_text('{"private":true,"type":"module"}\n')
        subprocess.run(["npm", "install", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-online",
                        "--registry=https://registry.npmjs.org", "chibitempo"], cwd=directory, check=True)
        actual = json.loads((directory / "node_modules/chibitempo/package.json").read_text())["version"]
        print(f"Testing {version} with chibitempo@{actual}", flush=True)
        for guide in guides:
            exercise(binary, directory / guide.stem, guide, version)


if __name__ == "__main__":
    main()
