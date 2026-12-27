#!/bin/sh
# Tests of the shell scripts in scripts/ (`make test-scripts`). Each case runs
# a script in a temporary directory, on fixture files, with fake tools on PATH
# (blood, curl, uname, dpkg-query), so it needs nothing but a POSIX shell and
# the usual text tools. Run it from the repository root. The last cases check
# the settings of deploy/ that the documentation relies on (stop timeouts, OOM
# policy, weights, thread limits).
set -eu

repo=$(pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0
cases=0

# run COMMAND...: runs COMMAND with its output in $work/out and its exit
# status in $status.
run() {
  status=0
  "$@" >"$work/out" 2>&1 || status=$?
}

pass() {
  cases=$((cases + 1))
}

fail_case() {
  cases=$((cases + 1))
  failures=$((failures + 1))
  echo "FAIL: $1" >&2
  sed 's/^/    | /' "$work/out" >&2
}

# expect_status NAME WANT: WANT is 0 or "nonzero".
expect_status() {
  if [ "$2" = 0 ] && [ "$status" -ne 0 ]; then
    fail_case "$1: exited with $status, expected success"
    return 1
  fi
  if [ "$2" = nonzero ] && [ "$status" -eq 0 ]; then
    fail_case "$1: succeeded, expected a failure"
    return 1
  fi
  return 0
}

# expect_output NAME TEXT: the output contains TEXT (a fixed string).
expect_output() {
  if ! grep -qF -- "$2" "$work/out"; then
    fail_case "$1: output lacks \"$2\""
    return 1
  fi
  return 0
}

# expect_no_output NAME TEXT: the output does not contain TEXT.
expect_no_output() {
  if grep -qF -- "$2" "$work/out"; then
    fail_case "$1: output contains \"$2\""
    return 1
  fi
  return 0
}

# ---- check-tool-versions.sh ----

# versions_fixture DIR: a repository whose tool versions agree.
versions_fixture() {
  rm -rf "$1"
  mkdir -p "$1/.github/workflows"
  cat >"$1/Makefile" <<'EOF'
ACTIONLINT_VERSION := 1.7.12
ZIZMOR_VERSION := 1.30.1
HADOLINT_VERSION := 2.15.1
TYPOS_VERSION := 1.50.2
EDITORCONFIG_CHECKER_VERSION := 4.0.1
EOF
  mkdir "$1/scripts"
  printf 'Package {\n    name: "x"\n    version: "0.1.0"\n    toolchain: "1.2.3"\n}\n' >"$1/package.blood"
  printf '      ref: "refs/tags/v1.2.3"\n      ref: "refs/tags/v1.2.3"\n' >"$1/package.lock"
  printf '0a1b  blood-1.2.3-linux-x86_64.tar.gz\n2c3d  blood-1.2.3-linux-arm64.tar.gz\n' >"$1/scripts/blood.sha256"
  cat >"$1/.github/workflows/ci.yml" <<'EOF'
env:
  ACTIONLINT_VERSION: 1.7.12
jobs:
  lint:
    steps:
      - uses: zizmorcore/zizmor-action@0000000000000000000000000000000000000000 # v0.3.0
        with:
          version: 1.30.1
      - uses: editorconfig-checker/action-editorconfig-checker@0000000000000000000000000000000000000000 # v2
        with:
          version: v4.0.1
      - uses: crate-ci/typos@0000000000000000000000000000000000000000 # v1.50.2
      # hadolint-action v3.3.0 runs hadolint 2.15.1 (FROM in its Dockerfile).
      - uses: hadolint/hadolint-action@0000000000000000000000000000000000000000 # v3.3.0
EOF
}

versions() {
  (cd "$work/v" && sh "$repo/scripts/check-tool-versions.sh")
}

versions_fixture "$work/v"
run versions
expect_status "versions: agreeing files" 0 && pass

# Another release of Blood than the checksums and the lock file have.
sed -i.bak 's/toolchain: "1.2.3"/toolchain: "1.2.4"/' "$work/v/package.blood"
run versions
expect_status "versions: new Blood release" nonzero &&
  expect_output "versions: new Blood release" "(blood-X.Y.Z-...) is 1.2.3, but 1.2.4 is expected" &&
  expect_output "versions: new Blood release" "the tag of Blood's packages in package.lock is 1.2.3, but 1.2.4 is expected" && pass

# Makefile variables assigned with =, ?= and ::= (and trailing comments).
versions_fixture "$work/v"
sed -i.bak -e 's/^ACTIONLINT_VERSION := /ACTIONLINT_VERSION = /' \
  -e 's/^TYPOS_VERSION := \(.*\)/TYPOS_VERSION ?= \1  # comment/' \
  -e 's/^ZIZMOR_VERSION := /ZIZMOR_VERSION::=/' "$work/v/Makefile"
run versions
expect_status "versions: =, ?= and ::= in the Makefile" 0 && pass

# A Makefile variable that is missing: named as such.
versions_fixture "$work/v"
sed -i.bak '/^HADOLINT_VERSION/d' "$work/v/Makefile"
run versions
expect_status "versions: missing Makefile variable" nonzero &&
  expect_output "versions: missing Makefile variable" "Makefile: variable HADOLINT_VERSION not found" &&
  expect_no_output "versions: missing Makefile variable" "but  is expected" && pass

# A version that differs.
versions_fixture "$work/v"
sed -i.bak 's/version: 1.30.1/version: 1.31.0/' "$work/v/.github/workflows/ci.yml"
run versions
expect_status "versions: zizmor differs" nonzero &&
  expect_output "versions: zizmor differs" "zizmor in .github/workflows/ci.yml (zizmor-action's version:) is 1.31.0, but 1.30.1 is expected" && pass

# ---- install-blood.sh ----

bin=$work/bin
mkdir -p "$bin" "$work/release"
# A release: an archive whose blood prints its version, and a curl that
# downloads it.
printf '#!/bin/sh\necho "blood 1.2.3 (#abc)"\n' >"$work/release/blood"
chmod +x "$work/release/blood"
tar -czf "$work/archive" -C "$work/release" blood
cat >"$bin/curl" <<'EOF'
#!/bin/sh
echo "curl $*"
while [ "$#" -gt 0 ]; do
  if [ "$1" = -o ]; then cp "$FAKE_ARCHIVE" "$2"; fi
  shift
done
EOF
printf '#!/bin/sh\necho "Linux x86_64"\n' >"$bin/uname"
chmod +x "$bin/curl" "$bin/uname"
versions_fixture "$work/i"
if command -v sha256sum >/dev/null 2>&1; then sum=$(sha256sum "$work/archive"); else sum=$(shasum -a 256 "$work/archive"); fi
echo "${sum%% *}  blood-1.2.3-linux-x86_64.tar.gz" >"$work/i/scripts/blood.sha256"

install() {
  (cd "$work/i" && env PATH="$bin:$PATH" FAKE_ARCHIVE="$work/archive" BLOOD_HOME="$work/home" sh "$repo/scripts/install-blood.sh")
}

run install
expect_status "install: first time" 0 &&
  expect_output "install: first time" "/releases/download/v1.2.3/blood-1.2.3-linux-x86_64.tar.gz" &&
  expect_output "install: first time" "blood 1.2.3" && pass
run install
expect_status "install: installed already" 0 &&
  expect_output "install: installed already" "blood 1.2.3" &&
  expect_no_output "install: installed already" "curl" && pass
rm -rf "$work/home"
echo >>"$work/archive"
run install
expect_status "install: another archive" nonzero &&
  expect_output "install: another archive" "does not match scripts/blood.sha256" &&
  expect_no_output "install: another archive" "blood 1.2.3 (" && pass
: >"$work/i/scripts/blood.sha256"
run install
expect_status "install: no checksum" nonzero &&
  expect_output "install: no checksum" "has no checksum of blood-1.2.3-linux-x86_64.tar.gz" &&
  expect_no_output "install: no checksum" "curl" && pass

# ---- third-party-licenses.sh ----

lic=$work/lic
mkdir -p "$lic/out" "$lic/toolchain" "$lic/vendor/sqlite" "$lic/src/embedded"
cp "$work/release/blood" "$lic/toolchain/blood"
echo "Blood license" >"$lic/toolchain/LICENSE"
echo "Blood notices" >"$lic/toolchain/THIRD-PARTY-NOTICES.md"
echo "Unicode license" >"$lic/toolchain/UNICODE-LICENSE.txt"
echo "LGPL text" >"$lic/LGPL-2.1"
echo "glibc copyright" >"$lic/glibc-copyright"
echo '#define SQLITE_VERSION        "3.99.1"' >"$lic/vendor/sqlite/sqlite3.h"
echo '/// Generated from the IANA time zone database 2099z; do not edit.' >"$lic/src/embedded/tz.blood"
printf '#!/bin/sh\necho "9.8-1+test1"\n' >"$bin/dpkg-query"
printf '#!/bin/sh\n[ "$1" = GNU_LIBC_VERSION ] && echo "glibc 9.99"\n' >"$bin/getconf"
chmod +x "$bin/dpkg-query" "$bin/getconf"
# The compiler on PATH is a link into the toolchain.
ln -s "$lic/toolchain/blood" "$bin/blood"

licenses() {
  (cd "$lic" && env PATH="$bin:$PATH" LGPL_2_1_FILE="$lic/LGPL-2.1" GLIBC_COPYRIGHT_FILE="$lic/glibc-copyright" \
    sh "$repo/scripts/third-party-licenses.sh" "$lic/out/THIRD_PARTY_LICENSES")
}

run licenses
if expect_status "licenses: complete notices" 0; then
  cp "$lic/out/THIRD_PARTY_LICENSES" "$work/out"
  expect_output "licenses: complete notices" "Blood 1.2.3 (MIT)" &&
    expect_output "licenses: complete notices" "Blood license" &&
    expect_output "licenses: complete notices" "Blood notices" &&
    expect_output "licenses: complete notices" "Unicode license" &&
    expect_output "licenses: complete notices" "  glibc 9.99 (" &&
    expect_output "licenses: complete notices" "package libc6-dev 9.8-1+test1)" &&
    expect_output "licenses: complete notices" "glibc-9.99 at" &&
    cmp "$lic/out/LGPL-2.1" "$lic/LGPL-2.1" && cmp "$lic/out/glibc-copyright" "$lic/glibc-copyright" &&
    expect_output "licenses: complete notices" "SQLite 3.99.1 (public domain)" &&
    expect_output "licenses: complete notices" "IANA time zone database 2099z (public domain)" && pass
fi
rm -f "$lic/out/"*

# Anything missing: no notices at all.
for file in toolchain/THIRD-PARTY-NOTICES.md LGPL-2.1 glibc-copyright; do
  mv "$lic/$file" "$lic/away"
  run licenses
  if expect_status "licenses: no $file" nonzero && expect_output "licenses: no $file" "$lic/$file not found"; then
    if [ -z "$(ls "$lic/out")" ]; then pass; else fail_case "licenses: no $file: files left behind"; fi
  fi
  mv "$lic/away" "$lic/$file"
done

# ---- deploy/ ----

# setting NAME FILE KEY: prints the value of KEY= in FILE (the last one).
setting() {
  sed -n "s/^$2=//p" "$1" | tail -n 1
}

# seconds VALUE: a systemd time span such as 60s, 1min or 1min 30s in seconds.
seconds() {
  echo "$1" | awk '{
    total = 0
    for (i = 1; i <= NF; i++) {
      n = $i + 0; unit = $i; sub(/^[0-9.]+/, "", unit)
      if (unit == "min" || unit == "m") n *= 60
      else if (unit == "h") n *= 3600
      total += n
    }
    print int(total)
  }'
}

# deploy_case NAME CONDITION...: passes when the test command succeeds.
deploy_case() {
  name=$1
  shift
  if "$@" 2>/dev/null; then pass; else
    echo "deploy: $name" >"$work/out"
    fail_case "deploy: $name"
  fi
}

units=$repo/deploy/systemd
server_unit=$units/chibitempo.service
shell_unit=$units/chibitempo-shell.service
worker_unit=$units/chibitempo-worker@.service

# The worker unit's stop timeout covers shutdownGraceMs (30 s) +
# stepStopTimeoutMs (15 s) + handing runs back (about 7 s); the shell unit's
# --shutdown-grace (30 s) + killGracePeriod (10 s) + about 10 s.
deploy_case "chibitempo-worker@: TimeoutStopSec >= 60s" \
  test "$(seconds "$(setting "$worker_unit" TimeoutStopSec)")" -ge 60
deploy_case "chibitempo-shell: TimeoutStopSec >= 50s" \
  test "$(seconds "$(setting "$shell_unit" TimeoutStopSec)")" -ge 50
# One job's OOM kill must not stop the unit (and every other job).
deploy_case "chibitempo-shell: OOMPolicy=continue" test "$(setting "$shell_unit" OOMPolicy)" = continue
deploy_case "chibitempo-worker@: OOMPolicy=continue" test "$(setting "$worker_unit" OOMPolicy)" = continue
# The jobs yield CPU and IO to the server.
deploy_case "CPUWeight: server > shell jobs" \
  test "$(setting "$server_unit" CPUWeight)" -gt "$(setting "$shell_unit" CPUWeight)"
deploy_case "IOWeight: server > shell jobs" \
  test "$(setting "$server_unit" IOWeight)" -gt "$(setting "$shell_unit" IOWeight)"
deploy_case "chibitempo.service: MemoryLow" test -n "$(setting "$server_unit" MemoryLow)"
# The server waits for the clock where time-sync.target does.
deploy_case "chibitempo.service: Wants=time-sync.target" \
  grep -q '^Wants=.*time-sync\.target' "$server_unit"
deploy_case "chibitempo.service: After=time-sync.target" \
  grep -q '^After=.*time-sync\.target' "$server_unit"
# The server runs a thread for each of up to 256 connections (the default of
# --max-connections).
deploy_case "chibitempo.service: TasksMax > 256" test "$(setting "$server_unit" TasksMax)" -gt 256
deploy_case "compose.yaml: pids_limit > 256" \
  test "$(sed -n 's/^ *pids_limit: //p' "$repo/deploy/docker/compose.yaml")" -gt 256

if [ "$failures" -ne 0 ]; then
  echo "$failures of $cases script tests failed" >&2
  exit 1
fi
echo "$cases script tests passed"
