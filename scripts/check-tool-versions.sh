#!/bin/sh
# Checks that the versions of Blood written down in more than one place agree
# (`make lint-versions`; CI runs it in its lint job). Run it from the
# repository root. The other tools have one version each, that of flake.lock.
set -eu

failed=0

# expect WHAT FOUND EXPECTED HINT: fails the check unless FOUND = EXPECTED.
expect() {
  if [ -z "$2" ]; then
    echo "$1: not found (did its format change?)" >&2
    failed=1
  elif [ -n "$3" ] && [ "$2" != "$3" ]; then
    echo "$1 is $2, but $3 is expected: $4" >&2
    failed=1
  fi
}

# package.blood names the compiler. scripts/install-blood.sh, which installs
# it, needs the checksums of that release, and package.lock takes Blood's own
# packages from its tag.
blood=$(sed -n 's/^ *toolchain: "\([0-9.]*\)".*/\1/p' package.blood)
if [ -z "$blood" ]; then
  echo "package.blood: no line like toolchain: \"1.2.3\"" >&2
  failed=1
fi
expect "the archives in scripts/blood.sha256 (blood-X.Y.Z-...)" \
  "$(sed -n 's/^[0-9a-f]*  blood-\([0-9.]*\)-.*/\1/p' scripts/blood.sha256 | sort -u)" "$blood" \
  "copy the checksums from SHA256SUMS.txt of the release in package.blood (toolchain)"
expect "the tag of Blood's packages in package.lock" \
  "$(sed -n 's|^ *ref: "refs/tags/v\([0-9.]*\)".*|\1|p' package.lock | sort -u)" "$blood" \
  "run blood pkg update after changing toolchain in package.blood"

if [ "$failed" -ne 0 ]; then
  exit 1
fi
echo "tool versions agree (package.blood, package.lock, scripts/blood.sha256)"
