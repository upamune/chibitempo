#!/bin/sh
# Writes the license notices of the Rust crates compiled into chibitempo to
# OUTPUT with cargo-about (settings in about.toml, template about.hbs). Used by
# `make licenses`, the release workflow and the Dockerfile; run it from the
# repository root.
#
#   scripts/third-party-licenses.sh OUTPUT [--features tls]
#
# cargo-about only warns when a clarification in about.toml no longer matches
# the files of its crate (say, after an update of ring) and then takes every
# license-like text in the crate's sources instead. This script fails then:
# read the crate's new license files and update the clarification.
set -eu

if [ "$#" -lt 1 ]; then
  echo "usage: $0 OUTPUT [cargo about generate options]" >&2
  exit 2
fi
output=$1
shift

log=$(mktemp)
trap 'rm -f "$log"' EXIT
status=0
cargo about generate --locked --fail "$@" --output-file "$output" about.hbs 2>"$log" || status=$?
cat "$log" >&2
if [ "$status" -ne 0 ]; then
  exit "$status"
fi
if grep -q 'failed to validate all files specified in clarification' "$log"; then
  echo "error: a clarification in about.toml no longer matches its crate (see above)" >&2
  rm -f "$output"
  exit 1
fi
