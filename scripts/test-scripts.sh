#!/bin/sh
# Tests of scripts/check-tool-versions.sh and scripts/third-party-licenses.sh
# (`make test-scripts`). Each case runs a script in a temporary directory, on
# fixture files, with fake tools on PATH (cargo, rustc, getconf, dpkg-query),
# so it needs nothing but a POSIX shell and the usual text tools. Run it from
# the repository root. The last cases check the settings of deploy/ and the
# Dockerfile that the documentation relies on (stop timeouts, OOM policy,
# weights, malloc arenas).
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
CARGO_DENY_VERSION := 0.20.2
ACTIONLINT_VERSION := 1.7.12
ZIZMOR_VERSION := 1.30.1
HADOLINT_VERSION := 2.15.1
TYPOS_VERSION := 1.50.2
EDITORCONFIG_CHECKER_VERSION := 4.0.1
CARGO_ABOUT_VERSION := 0.9.2
EOF
  cat >"$1/Dockerfile" <<'EOF'
ARG RUST_IMAGE=docker.io/library/rust:1.94-slim-trixie@sha256:0000
FROM ${RUST_IMAGE} AS licenses
ARG CARGO_ABOUT_VERSION=0.9.2
FROM ${RUST_IMAGE} AS build
ARG CARGO_AUDITABLE_VERSION=0.7.6
EOF
  printf '[toolchain]\nchannel = "1.94.1"\n' >"$1/rust-toolchain.toml"
  cat >"$1/.github/workflows/ci.yml" <<'EOF'
env:
  ACTIONLINT_VERSION: 1.7.12
jobs:
  lint:
    steps:
      - uses: taiki-e/install-action@0000000000000000000000000000000000000000 # v2
        with:
          tool: cargo-deny@0.20.2,cargo-about@0.9.2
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
  cat >"$1/.github/workflows/release.yml" <<'EOF'
jobs:
  release:
    steps:
      - run: cargo install --locked cargo-auditable --version 0.7.6
      - run: cargo install --locked cargo-about --version 0.9.2 --features cli
EOF
}

versions() {
  (cd "$work/v" && sh "$repo/scripts/check-tool-versions.sh")
}

versions_fixture "$work/v"
run versions
expect_status "versions: agreeing files" 0 && pass

# rust-toolchain.toml's channel X.Y against the image tag X.Y.
sed -i.bak 's/^channel = .*/channel = "1.94"/' "$work/v/rust-toolchain.toml"
run versions
expect_status "versions: channel X.Y, image X.Y" 0 && pass
sed -i.bak 's/rust:1\.94-/rust:1.95-/' "$work/v/Dockerfile"
run versions
expect_status "versions: channel 1.94, image 1.95" nonzero &&
  expect_output "versions: channel 1.94, image 1.95" "the Rust image in Dockerfile (ARG RUST_IMAGE) is 1.95, but 1.94 is expected" && pass

versions_fixture "$work/v"
sed -i.bak 's/rust:1\.94-/rust:1.94.1-/' "$work/v/Dockerfile"
run versions
expect_status "versions: channel X.Y.Z, image X.Y.Z" 0 && pass
sed -i.bak 's/^channel = .*/channel = "1.94.2"/' "$work/v/rust-toolchain.toml"
run versions
expect_status "versions: channel 1.94.2, image 1.94.1" nonzero &&
  expect_output "versions: channel 1.94.2, image 1.94.1" "is 1.94.1, but 1.94.2 is expected" && pass

# Makefile variables assigned with =, ?= and ::= (and trailing comments).
versions_fixture "$work/v"
sed -i.bak -e 's/^CARGO_DENY_VERSION := /CARGO_DENY_VERSION = /' \
  -e 's/^TYPOS_VERSION := \(.*\)/TYPOS_VERSION ?= \1  # comment/' \
  -e 's/^ZIZMOR_VERSION := /ZIZMOR_VERSION::=/' "$work/v/Makefile"
run versions
expect_status "versions: =, ?= and ::= in the Makefile" 0 && pass

# A Makefile variable that is missing: named as such.
versions_fixture "$work/v"
sed -i.bak '/^CARGO_DENY_VERSION/d' "$work/v/Makefile"
run versions
expect_status "versions: missing Makefile variable" nonzero &&
  expect_output "versions: missing Makefile variable" "Makefile: variable CARGO_DENY_VERSION not found" &&
  expect_no_output "versions: missing Makefile variable" "but  is expected" && pass

# A version that differs.
versions_fixture "$work/v"
sed -i.bak 's/cargo-about@0.9.2/cargo-about@0.9.3/' "$work/v/.github/workflows/ci.yml"
run versions
expect_status "versions: cargo-about differs" nonzero &&
  expect_output "versions: cargo-about differs" "cargo-about in .github/workflows/ci.yml (install-action tool:) is 0.9.3, but 0.9.2 is expected" && pass

# ---- third-party-licenses.sh ----

bin=$work/bin
mkdir -p "$bin"
# cargo about generate ... --output-file FILE about.hbs: writes $FAKE_ABOUT
# to FILE and $FAKE_ABOUT_STDERR to stderr, exits with $FAKE_ABOUT_STATUS.
cat >"$bin/cargo" <<'EOF'
#!/bin/sh
out=
while [ "$#" -gt 0 ]; do
  if [ "$1" = --output-file ]; then out=$2; fi
  shift
done
cat "$FAKE_ABOUT_STDERR" >&2
cp "$FAKE_ABOUT" "$out"
exit "${FAKE_ABOUT_STATUS:-0}"
EOF
printf '#!/bin/sh\necho "rustc 9.8.7 (a|b&c 2099-01-01)"\n' >"$bin/rustc"
cat >"$bin/getconf" <<'EOF'
#!/bin/sh
[ "$1" = GNU_LIBC_VERSION ] && [ -z "${FAKE_NO_GLIBC:-}" ] && echo "glibc 9.99"
EOF
printf '#!/bin/sh\necho "9.99-1+test1"\n' >"$bin/dpkg-query"
chmod +x "$bin/cargo" "$bin/rustc" "$bin/getconf" "$bin/dpkg-query"

lic=$work/lic
mkdir -p "$lic/out"
echo "LGPL text" >"$lic/LGPL-2.1"
echo "glibc copyright" >"$lic/glibc-copyright"
: >"$lic/stderr"
cat >"$lic/good" <<'EOF'
Third-party software in chibitempo
MIT
Copyright (c) 2014, Someone.
Rust standard library of @RUSTC_VERSION@.
glibc @GLIBC_VERSION@ (@GLIBC_BUILD@)
EOF

# licenses [VAR=VALUE...]: runs third-party-licenses.sh in $lic with the fake
# tools (and these variables: FAKE_ABOUT is the file cargo-about "writes",
# FAKE_ABOUT_STDERR what it prints).
licenses() {
  (cd "$lic" &&
    env PATH="$bin:$PATH" FAKE_ABOUT="$lic/good" FAKE_ABOUT_STDERR="$lic/stderr" \
      LGPL_2_1_FILE="$lic/LGPL-2.1" GLIBC_COPYRIGHT_FILE="$lic/glibc-copyright" "$@" \
      sh "$repo/scripts/third-party-licenses.sh" "$lic/out/THIRD_PARTY_LICENSES" --features tls)
}

# no_output NAME: fails the case if the script left files in $lic/out.
no_output() {
  if [ -n "$(ls "$lic/out")" ]; then
    fail_case "$1: files left behind: $(ls "$lic/out")"
    return 1
  fi
  return 0
}

run licenses
if expect_status "licenses: complete notices" 0; then
  cp "$lic/out/THIRD_PARTY_LICENSES" "$work/out"
  if expect_output "licenses: complete notices" "Rust standard library of rustc 9.8.7 (a|b&c 2099-01-01)." &&
    expect_output "licenses: complete notices" "glibc 9.99 (" &&
    expect_output "licenses: complete notices" "package libc6-dev 9.99-1+test1)" &&
    expect_no_output "licenses: complete notices" "@"; then
    if cmp -s "$lic/out/LGPL-2.1" "$lic/LGPL-2.1" && cmp -s "$lic/out/glibc-copyright" "$lic/glibc-copyright"; then
      pass
    else
      fail_case "licenses: complete notices: LGPL-2.1 and glibc-copyright not copied next to the output"
    fi
  fi
fi

# A crate that fell back to a license template: the script fails and removes
# what it wrote (from this run and the previous one).
sed 's/Copyright (c) 2014, Someone./Copyright (c) <year> <copyright holders>/' "$lic/good" >"$lic/template"
run licenses FAKE_ABOUT="$lic/template"
expect_status "licenses: placeholder" nonzero &&
  expect_output "licenses: placeholder" "license template with placeholders" &&
  no_output "licenses: placeholder" && pass

# The ISC copyright lines of ring were checked for another version.
cat "$lic/good" >"$lic/ring"
echo '@RING_ISC_COPYRIGHTS_UNCHECKED_FOR_THIS_VERSION@' >>"$lic/ring"
run licenses FAKE_ABOUT="$lic/ring"
expect_status "licenses: new ring version" nonzero &&
  expect_output "licenses: new ring version" "ring has a new version" &&
  no_output "licenses: new ring version" && pass

# A field of the template that the script does not fill in.
cat "$lic/good" >"$lic/field"
echo 'built on @BUILD_HOST@' >>"$lic/field"
run licenses FAKE_ABOUT="$lic/field"
expect_status "licenses: unknown field" nonzero &&
  expect_output "licenses: unknown field" "@BUILD_HOST@" && no_output "licenses: unknown field" && pass

# A clarification that no longer matches its crate.
echo 'warning: failed to validate all files specified in clarification for crate ring 0.17.15: checksum mismatch' >"$lic/stderr.mismatch"
run licenses FAKE_ABOUT_STDERR="$lic/stderr.mismatch"
expect_status "licenses: stale clarification" nonzero &&
  expect_output "licenses: stale clarification" "no longer matches its crate" &&
  no_output "licenses: stale clarification" && pass

# The unused ring clarification of the default build is not reported; other
# warnings are.
cat >"$lic/stderr.unused" <<'EOF'
warning: config found for a crate not present in the graph
   ┌─ about.toml:78:1
   │
78 │ ╭ [ring.clarify]
79 │ │ license = "Apache-2.0 AND ISC"
   │ ╰──────────────────────────────^

warning: config found for a crate not present in the graph
   ┌─ about.toml:12:1
   │
12 │ ╭ [gone.clarify]
   │ ╰──────────────^

warning: something else
EOF
run licenses FAKE_ABOUT_STDERR="$lic/stderr.unused"
expect_status "licenses: unused clarification warnings" 0 &&
  expect_no_output "licenses: unused clarification warnings" "[ring.clarify]" &&
  expect_output "licenses: unused clarification warnings" "[gone.clarify]" &&
  expect_output "licenses: unused clarification warnings" "warning: something else" && pass
rm -f "$lic/out/"*

# cargo-about fails: its exit status, no output.
run licenses FAKE_ABOUT_STATUS=3
if [ "$status" -eq 3 ]; then
  no_output "licenses: cargo-about fails" && pass
else
  fail_case "licenses: cargo-about fails: exit $status, expected 3"
fi

# No glibc on the build system, or no LGPL text: the notices would be
# incomplete.
run licenses FAKE_NO_GLIBC=1
expect_status "licenses: no glibc" nonzero &&
  expect_output "licenses: no glibc" "no GNU C Library here" && no_output "licenses: no glibc" && pass
run licenses LGPL_2_1_FILE="$lic/missing"
expect_status "licenses: no LGPL text" nonzero &&
  expect_output "licenses: no LGPL text" "$lic/missing not found" && no_output "licenses: no LGPL text" && pass

# ---- deploy/ and the Dockerfile ----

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
# Few malloc arenas wherever the server runs.
deploy_case "chibitempo.service: MALLOC_ARENA_MAX=2" \
  grep -q '^Environment=MALLOC_ARENA_MAX=2$' "$server_unit"
deploy_case "Dockerfile: ENV MALLOC_ARENA_MAX=2" \
  grep -q '^ *MALLOC_ARENA_MAX=2$' "$repo/Dockerfile"
deploy_case "compose.yaml: MALLOC_ARENA_MAX" \
  grep -q '^ *MALLOC_ARENA_MAX: "2"$' "$repo/deploy/docker/compose.yaml"

if [ "$failures" -ne 0 ]; then
  echo "$failures of $cases script tests failed" >&2
  exit 1
fi
echo "$cases script tests passed"
