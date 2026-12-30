"""Keep the server, API and quick start versions in sync with package.blood."""

import argparse
import json
import re
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--check", action="store_true")
parser.add_argument("--tag", help="expected release tag, including the v prefix")
args = parser.parse_args()

match = re.search(r'^    version: "([0-9]+\.[0-9]+\.[0-9]+)"$', Path("package.blood").read_text(), re.M)
if not match:
    raise SystemExit("missing or invalid version in package.blood")
version = match[1]
if args.tag and args.tag != f"v{version}":
    raise SystemExit(f"{args.tag} does not match package.blood (v{version})")

server = Path("src/error.blood")
source = server.read_text()
updated, count = re.subn(
    r'^pub const VERSION: str = "[^"]+"$', f'pub const VERSION: str = "{version}"', source, flags=re.M
)
if count != 1:
    raise SystemExit(f"expected one VERSION in {server}")

# The download commands of the quick starts
guides = {}
for guide in (Path("README.md"), Path("README.ja.md"), Path("docs/quickstart.md"), Path("docs/quickstart.ja.md")):
    text = guide.read_text()
    new_text, count = re.subn(
        r"packslip:github\.com/upamune/pulse@[0-9.]+", f"packslip:github.com/upamune/pulse@{version}", text
    )
    if count != 1:
        raise SystemExit(f"expected one VERSION in {guide}")
    if text != new_text:
        guides[guide] = new_text

api = Path("openapi.json")
spec = json.loads(api.read_text())
if args.check:
    if source != updated or guides or spec["info"]["version"] != version:
        raise SystemExit("version mismatch: run python3 scripts/sync-version.py && make embed")
else:
    if source != updated:
        server.write_text(updated)
    for guide, text in guides.items():
        guide.write_text(text)
    if spec["info"]["version"] != version:
        spec["info"]["version"] = version
        api.write_text(json.dumps(spec, ensure_ascii=False, indent=2) + "\n")
