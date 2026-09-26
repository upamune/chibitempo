#!/bin/sh
# Checks that the tool versions written down in more than one place agree
# (`make lint-versions`; CI runs it in its lint job). Run it from the
# repository root.
#
# The Makefile's variables (CARGO_DENY_VERSION, ...) are what `make lint-all`
# expects locally. CI cannot read them: the workflows name the same versions
# themselves, in action inputs or in the release that Dependabot pins an
# action to (crate-ci/typos@<sha> # v1.2.3 runs typos 1.2.3). When Dependabot
# bumps such an action, this check says which Makefile variable to bump.
set -eu

workflows=.github/workflows
ci=$workflows/ci.yml
release=$workflows/release.yml

failed=0

# make_var NAME: sets v to the value of the Makefile variable NAME (NAME :=,
# =, ?= or ::= VALUE); fails the check when there is none.
make_var() {
  v=$(sed -n "s/^$1[[:space:]]*[:?]*=[[:space:]]*\([^[:space:]#]*\).*/\1/p" Makefile | sed -n 1p)
  if [ -z "$v" ]; then
    echo "Makefile: variable $1 not found (expected a line like \"$1 := 1.2.3\")" >&2
    failed=1
  fi
}

# expect WHAT FOUND EXPECTED HINT: fails the check unless FOUND = EXPECTED.
# An empty EXPECTED (a variable that make_var did not find) was reported.
expect() {
  if [ -z "$2" ]; then
    echo "$1: not found (did its format change?)" >&2
    failed=1
  elif [ -n "$3" ] && [ "$2" != "$3" ]; then
    echo "$1 is $2, but $3 is expected: $4" >&2
    failed=1
  fi
}

# ---- The linters of `make lint-all` / the CI jobs ----

make_var CARGO_DENY_VERSION
expect "cargo-deny in $ci (install-action tool:)" \
  "$(sed -n 's/.*tool: .*cargo-deny@\([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "set the same version there and as CARGO_DENY_VERSION in the Makefile"

make_var CARGO_ABOUT_VERSION
expect "cargo-about in $ci (install-action tool:)" \
  "$(sed -n 's/.*tool: .*cargo-about@\([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "set the same version there and as CARGO_ABOUT_VERSION in the Makefile"
expect "cargo-about in $release (cargo install)" \
  "$(sed -n 's/.*cargo install .*cargo-about --version \([0-9.]*\).*/\1/p' "$release")" "$v" \
  "set the same version there and as CARGO_ABOUT_VERSION in the Makefile"
expect "cargo-about in Dockerfile (ARG CARGO_ABOUT_VERSION)" \
  "$(sed -n 's/^ARG CARGO_ABOUT_VERSION=//p' Dockerfile)" "$v" \
  "set the same version there and as CARGO_ABOUT_VERSION in the Makefile"

make_var ACTIONLINT_VERSION
expect "actionlint in $ci (ACTIONLINT_VERSION)" \
  "$(sed -n 's/^ *ACTIONLINT_VERSION: *\([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "set the same version (and ACTIONLINT_SHA256 of its release archive) there and as ACTIONLINT_VERSION in the Makefile"

make_var ZIZMOR_VERSION
expect "zizmor in $ci (zizmor-action's version:)" \
  "$(sed -n '/uses: zizmorcore\/zizmor-action@/,/^ *- /s/^ *version: *\([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "set the same version there and as ZIZMOR_VERSION in the Makefile"

make_var EDITORCONFIG_CHECKER_VERSION
expect "editorconfig-checker in $ci (action-editorconfig-checker's version:)" \
  "$(sed -n '/uses: editorconfig-checker\/action-editorconfig-checker@/,/^ *- /s/^ *version: *v\([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "set the same version there and as EDITORCONFIG_CHECKER_VERSION in the Makefile"

make_var TYPOS_VERSION
expect "typos in $ci (the release of crate-ci/typos)" \
  "$(sed -n 's/.*uses: crate-ci\/typos@[0-9a-f]* # v\([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "the action runs the typos of its own release: set TYPOS_VERSION in the Makefile to it"

# hadolint-action runs the hadolint of the image in its Dockerfile; the
# comment above it in ci.yml records which one ("runs hadolint X").
action=$(sed -n 's/.*uses: hadolint\/hadolint-action@[0-9a-f]* # v\([0-9.]*\).*/\1/p' "$ci")
noted=$(sed -n 's/.*hadolint-action v\([0-9.]*\) runs hadolint [0-9.]*.*/\1/p' "$ci")
expect "hadolint-action in $ci" "$action" "$noted" \
  "look up the hadolint that this release runs (FROM in its Dockerfile), then update the comment above it (\"hadolint-action vX runs hadolint Y\") and HADOLINT_VERSION in the Makefile"
make_var HADOLINT_VERSION
expect "hadolint in $ci (the comment above hadolint-action)" \
  "$(sed -n 's/.*hadolint-action v[0-9.]* runs hadolint \([0-9.]*\).*/\1/p' "$ci")" "$v" \
  "set HADOLINT_VERSION in the Makefile to the hadolint that the action runs"

# ---- Build tools ----

# The builder image runs the Rust release of rust-toolchain.toml. The image
# tag names major.minor or the full release, and so does the channel: a tag
# X.Y matches the channel X.Y and every X.Y.Z, a tag X.Y.Z only X.Y.Z.
channel=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)
image=$(sed -n 's/^ARG RUST_IMAGE=.*rust:\([0-9.]*\)-.*/\1/p' Dockerfile)
case "$image" in
  *.*.*) want=$channel ;;
  *)
    case "$channel" in
      *.*.*) want=${channel%.*} ;;
      *) want=$channel ;;
    esac
    ;;
esac
expect "the Rust image in Dockerfile (ARG RUST_IMAGE)" "$image" "$want" \
  "use the same release as channel in rust-toolchain.toml ($channel): bump the image tag and its digest"

v=$(sed -n 's/^ARG CARGO_AUDITABLE_VERSION=//p' Dockerfile)
expect "cargo-auditable in $release (cargo install)" \
  "$(sed -n 's/.*cargo install .*cargo-auditable --version \([0-9.]*\).*/\1/p' "$release")" "$v" \
  "set the same version there and as CARGO_AUDITABLE_VERSION in the Dockerfile"

if [ "$failed" -ne 0 ]; then
  exit 1
fi
echo "tool versions agree (Makefile, Dockerfile, rust-toolchain.toml, $ci, $release)"
