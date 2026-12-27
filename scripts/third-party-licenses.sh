#!/bin/sh
# Writes the license notices of what the static chibitempo binary is built
# from into OUTPUT (THIRD_PARTY_LICENSES): Blood's runtime, standard library
# and packages, the GNU C Library, SQLite and the time zone database; and, in
# the same directory, LGPL-2.1 (the license of glibc) and glibc-copyright
# (glibc's copyright file). Used by
# `make licenses`, the release workflow and the Dockerfile; run it from the
# repository root, on the system that builds the binary: it records and copies
# what is installed there (Blood's license files lie next to the compiler,
# glibc's copyright file and the LGPL in Debian / Ubuntu packages).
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
dir=$(dirname "$output")
trap 'rm -f "$output.tmp"' EXIT

fail() {
  echo "error: $*" >&2
  exit 1
}

blood=$(command -v "${BLOOD:-blood}") || fail "blood is not installed (make blood)"
blood_dir=$(dirname "$(readlink -f "$blood")")
blood_version=$("$blood" --version | sed -n 's/^blood \([0-9.]*\).*/\1/p')
[ -n "$blood_version" ] || fail "blood --version printed no version"
# libc6-dev is the package of libc.a, which the static binary links.
lgpl=${LGPL_2_1_FILE:-/usr/share/common-licenses/LGPL-2.1}
glibc_copyright=${GLIBC_COPYRIGHT_FILE:-/usr/share/doc/libc6-dev/copyright}
for f in "$blood_dir/LICENSE" "$blood_dir/THIRD-PARTY-NOTICES.md" "$blood_dir/UNICODE-LICENSE.txt"; do
  [ -s "$f" ] || fail "$f not found: is this Blood installed from a release (make blood)?"
done
if [ "$(uname -s)" = Linux ]; then
  for f in "$lgpl" "$glibc_copyright"; do
    [ -s "$f" ] || fail "$f not found: run this on Debian or Ubuntu (packages base-files and libc6-dev), or set LGPL_2_1_FILE and GLIBC_COPYRIGHT_FILE"
  done
  glibc_version=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc //p') || true
  [ -n "$glibc_version" ] || fail "no GNU C Library here (getconf GNU_LIBC_VERSION): run this on the Linux system that builds the static binary"
  glibc_build=
  if [ -r /etc/os-release ]; then
    # shellcheck source=/dev/null
    glibc_build=$(. /etc/os-release && echo "${PRETTY_NAME:-${NAME:-}}")
  fi
  package=$(dpkg-query -W -f '${Version}' libc6-dev 2>/dev/null) || package=
  [ -z "$package" ] || glibc_build="${glibc_build:+$glibc_build, }package libc6-dev $package"
  [ -n "$glibc_build" ] || glibc_build="the build system"
fi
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
  if [ "$(uname -s)" = Linux ]; then
    section "GNU C Library (glibc) (LGPL-2.1-or-later)"
  cat <<EOF
The Linux release binaries and the binary in the Docker image are
statically linked with the GNU C Library (glibc):

  glibc $glibc_version ($glibc_build)

The GNU C Library is free software; you can redistribute it and/or modify it
under the terms of the GNU Lesser General Public License as published by the
Free Software Foundation; either version 2.1 of the License, or (at your
option) any later version. The GNU C Library is distributed in the hope that
it will be useful, but WITHOUT ANY WARRANTY; without even the implied
warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
Lesser General Public License for more details.

  - The GNU Lesser General Public License version 2.1 is in the file LGPL-2.1
    next to this file. glibc's copyright file, glibc-copyright (also next to
    this file), names its authors and the terms of the parts of glibc that are
    under other licenses.
  - glibc's source code: the upstream release, glibc-$glibc_version at
    https://ftp.gnu.org/gnu/glibc/, and the glibc source package of the
    distribution named above (\`apt-get source glibc=<version>\` on Debian and
    Ubuntu; all their versions are archived at
    https://snapshot.debian.org/package/glibc/ and
    https://launchpad.net/ubuntu/+source/glibc).
  - Relinking with a modified glibc (LGPL-2.1, section 6): chibitempo's
    complete source code, including the build of the static binary (\`make
    static\`, the Dockerfile), is at https://github.com/upamune/chibitempo,
    tagged for each release. Build it with the modified library to get a
    modified executable. For at least three years after each release, the
    chibitempo maintainers also provide these materials on request, for no
    more than the cost of providing them: the source code of that release and
    of the glibc version it was built with (ask at
    https://github.com/upamune/chibitempo/issues).
EOF
  fi
  section "SQLite $sqlite_version (public domain)"
  echo "https://www.sqlite.org/copyright.html"
  section "IANA time zone database $tz_version (public domain)"
  echo "https://www.iana.org/time-zones"
} >"$output.tmp"
if [ "$(uname -s)" = Linux ]; then
  cp "$lgpl" "$dir/LGPL-2.1"
  cp "$glibc_copyright" "$dir/glibc-copyright"
  chmod 0644 "$dir/LGPL-2.1" "$dir/glibc-copyright"
fi
chmod 0644 "$output.tmp"
mv "$output.tmp" "$output"
