#!/bin/sh
# Writes the license notices of what the static chibitempo binary is built
# from into OUTPUT (THIRD_PARTY_LICENSES): Blood's runtime, standard library
# and packages, the musl C library, SQLite and the time zone database. Used by
# `make licenses`, the release workflow and the Dockerfile; run it from the
# repository root, on the system that builds the binary: it records and copies
# what is installed there (Blood's license files lie next to the compiler,
# musl's copyright file in the Debian / Ubuntu package).
#
#   scripts/third-party-licenses.sh OUTPUT
#
# It fails when one of them is missing, rather than write incomplete notices.
set -eu

if [ "$#" -ne 1 ]; then
  echo "usage: $0 OUTPUT" >&2
  exit 2
fi
output=$1
trap 'rm -f "$output.tmp"' EXIT

fail() {
  echo "error: $*" >&2
  exit 1
}

blood=$(command -v "${BLOOD:-blood}") || fail "blood is not installed (make blood)"
blood_dir=$(dirname "$(readlink -f "$blood")")
blood_version=$("$blood" --version | sed -n 's/^blood \([0-9.]*\).*/\1/p')
[ -n "$blood_version" ] || fail "blood --version printed no version"
musl=${MUSL_COPYRIGHT_FILE:-/usr/share/doc/musl-dev/copyright}
for f in "$blood_dir/LICENSE" "$blood_dir/THIRD-PARTY-NOTICES.md" "$blood_dir/UNICODE-LICENSE.txt"; do
  [ -s "$f" ] || fail "$f not found: is this Blood installed from a release (make blood)?"
done
[ -s "$musl" ] || fail "$musl not found: run this on Debian or Ubuntu with the package musl-dev, or set MUSL_COPYRIGHT_FILE"
musl_version=$(dpkg-query -W -f '${Version}' musl-dev 2>/dev/null) || musl_version=
sqlite_version=$(sed -n 's/^#define SQLITE_VERSION  *"\(.*\)"/\1/p' vendor/sqlite/sqlite3.h)
[ -n "$sqlite_version" ] || fail "vendor/sqlite/sqlite3.h names no version"
tz_version=$(sed -n 's/.*time zone database \([0-9]*[a-z]\);.*/\1/p' src/embedded/tz.blood | head -n 1)
[ -n "$tz_version" ] || fail "src/embedded/tz.blood names no version"

# section TITLE: a heading.
section() {
  printf '\n%s\n%s\n\n' "--------------------------------------------------------------------------------" "$1"
}

{
  cat <<EOF
Third-party software in chibitempo

chibitempo itself is distributed under the MIT License (LICENSE). Its binary
also contains the software below.
EOF
  section "Blood $blood_version (MIT): runtime, standard library, packages http, html, schedule and tls"
  echo "https://github.com/anomalyco/blood"
  echo
  cat "$blood_dir/LICENSE"
  section "Third-party works in Blood (not all of them are in the binary)"
  cat "$blood_dir/THIRD-PARTY-NOTICES.md"
  section "Unicode data in Blood's standard library (Unicode License V3)"
  cat "$blood_dir/UNICODE-LICENSE.txt"
  section "musl C library${musl_version:+ $musl_version} (MIT)"
  echo "https://musl.libc.org/"
  echo
  cat "$musl"
  section "SQLite $sqlite_version (public domain)"
  echo "https://www.sqlite.org/copyright.html"
  section "IANA time zone database $tz_version (public domain)"
  echo "https://www.iana.org/time-zones"
} >"$output.tmp"
chmod 0644 "$output.tmp"
mv "$output.tmp" "$output"
