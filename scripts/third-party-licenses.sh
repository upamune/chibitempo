#!/bin/sh
# Writes the license notices of what the chibitempo binary is built from:
# OUTPUT (THIRD_PARTY_LICENSES: the Rust crates, with cargo-about, settings in
# about.toml, template about.hbs, plus the Rust standard library and the
# statically linked GNU C Library) and, in the same directory, LGPL-2.1 (the
# license of glibc) and glibc-copyright (glibc's copyright file). Used by
# `make licenses`, the release workflow and the Dockerfile; run it from the
# repository root, on the system that builds the binary (it records that
# system's glibc and Rust releases, and copies the two files from it: Debian
# and Ubuntu, where the release binary and the Docker image are built).
#
#   scripts/third-party-licenses.sh OUTPUT [--features tls]
#
# cargo-about only warns when a clarification in about.toml no longer matches
# the files of its crate (say, after an update of ring) and then takes every
# license-like text in the crate's sources instead; and it falls back to a
# license template ("Copyright (c) <year> <copyright holders>") for a crate
# whose own notice it cannot find. This script fails in both cases: read the
# crate's license files and add or update its clarification.
set -eu

if [ "$#" -lt 1 ]; then
  echo "usage: $0 OUTPUT [cargo about generate options]" >&2
  exit 2
fi
output=$1
shift
dir=$(dirname "$output")

# Files copied next to OUTPUT: Debian / Ubuntu paths (libc6-dev is the package
# of libc.a, which the static binary links); set LGPL_2_1_FILE and
# GLIBC_COPYRIGHT_FILE on other systems.
lgpl=${LGPL_2_1_FILE:-/usr/share/common-licenses/LGPL-2.1}
glibc_copyright=${GLIBC_COPYRIGHT_FILE:-/usr/share/doc/libc6-dev/copyright}

fail() {
  echo "error: $*" >&2
  rm -f "$output" "$dir/LGPL-2.1" "$dir/glibc-copyright"
  exit 1
}

# The releases recorded in the notices of the Rust standard library and glibc.
rustc_version=$(rustc --version) || fail "rustc --version failed"
glibc_version=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc //p') || true
[ -n "$glibc_version" ] ||
  fail "no GNU C Library here (getconf GNU_LIBC_VERSION): run this on the Linux system that builds the static binary"
for f in "$lgpl" "$glibc_copyright"; do
  [ -r "$f" ] || fail "$f not found: run this on Debian or Ubuntu (packages base-files and libc6-dev), as the release workflow and the Dockerfile do, or set LGPL_2_1_FILE and GLIBC_COPYRIGHT_FILE"
done
glibc_build=
if [ -r /etc/os-release ]; then
  # shellcheck source=/dev/null
  glibc_build=$(. /etc/os-release && echo "${PRETTY_NAME:-${NAME:-}}")
fi
package=$(dpkg-query -W -f '${Version}' libc6-dev 2>/dev/null) || package=
if [ -n "$package" ]; then
  glibc_build="${glibc_build:+$glibc_build, }package libc6-dev $package"
fi
[ -n "$glibc_build" ] || glibc_build="the build system"

log=$(mktemp)
trap 'rm -f "$log"' EXIT
status=0
cargo about generate --locked --fail "$@" --output-file "$output" about.hbs 2>"$log" || status=$?
# ring is only compiled in with --features tls, so its clarification is unused
# (and cargo-about warns about it) in the default build: drop that warning.
awk '
  /^warning: config found for a crate not present in the graph/ { held = $0 "\n"; next }
  held != "" {
    held = held $0 "\n"
    if ($0 ~ /^[[:space:]]*$/) {
      if (held !~ /\[ring\.clarify\]/) printf "%s", held
      held = ""
    }
    next
  }
  { print }
  END { if (held != "") printf "%s", held }
' "$log" >&2
if [ "$status" -ne 0 ]; then
  rm -f "$output"
  exit "$status"
fi
if grep -q 'failed to validate all files specified in clarification' "$log"; then
  fail "a clarification in about.toml no longer matches its crate (see above)"
fi

# Fill in the @NAME@ fields of about.hbs (sed replacements: escape \ & |).
escape() {
  printf '%s' "$1" | sed 's/[\\&|]/\\&/g'
}
tmp=$output.tmp
sed -e "s|@RUSTC_VERSION@|$(escape "$rustc_version")|g" \
  -e "s|@GLIBC_VERSION@|$(escape "$glibc_version")|g" \
  -e "s|@GLIBC_BUILD@|$(escape "$glibc_build")|g" \
  "$output" >"$tmp"
mv "$tmp" "$output"

if grep -q '@RING_ISC_COPYRIGHTS_UNCHECKED_FOR_THIS_VERSION@' "$output"; then
  fail "ring has a new version: check the copyright lines of the ISC headers in its sources, then update the list and the version in about.hbs"
fi
if grep -n '@[A-Z_][A-Z_]*@' "$output" >&2; then
  fail "about.hbs has a field that this script does not fill in (above)"
fi
# A license template instead of a crate's own copyright notice.
if grep -n -e '<year>' -e '<owner>' -e '<copyright holders>' "$output" >&2; then
  fail "a crate's section is a license template with placeholders (above), not the crate's own notice: cargo-about found no license file for it; add a clarification to about.toml"
fi

cp "$lgpl" "$dir/LGPL-2.1"
cp "$glibc_copyright" "$dir/glibc-copyright"
chmod 0644 "$output" "$dir/LGPL-2.1" "$dir/glibc-copyright"
