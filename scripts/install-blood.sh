#!/bin/sh
# Installs the release of Blood that package.blood names into ~/.blood (or
# $BLOOD_HOME), laid out as Blood's own installer does (`make blood`, CI, the
# Dockerfile), and fetches the packages of package.lock. The archive must match its checksum in scripts/blood.sha256,
# copied from the release's SHA256SUMS.txt when the version was chosen: a
# release that is replaced later does not get in. Run it from the repository
# root; put ~/.blood/bin on PATH afterwards.
set -eu

version=$(sed -n 's/^ *toolchain: "\([0-9.]*\)".*/\1/p' package.blood)
[ -n "$version" ] || { echo "error: package.blood names no toolchain" >&2; exit 1; }
home=${BLOOD_HOME:-$HOME/.blood}
target=$home/toolchains/v$version

case "$(uname -sm)" in
  "Linux x86_64") host=linux-x86_64 ;;
  "Linux aarch64") host=linux-arm64 ;;
  "Darwin arm64") host=macos-arm64 ;;
  *) echo "error: Blood has no release for $(uname -sm)" >&2; exit 1 ;;
esac
archive=blood-$version-$host.tar.gz
sum=$(sed -n "s/^\([0-9a-f]\{64\}\)  $archive\$/\1/p" scripts/blood.sha256)
[ -n "$sum" ] || { echo "error: scripts/blood.sha256 has no checksum of $archive: add it from SHA256SUMS.txt of the release v$version of https://github.com/anomalyco/blood" >&2; exit 1; }

if [ ! -x "$target/blood" ]; then
  mkdir -p "$home/toolchains"
  # In the same directory, so that the move below is atomic.
  work=$(mktemp -d "$home/toolchains/.install.XXXXXX")
  trap 'rm -rf "$work"' EXIT
  curl -fsSL --proto '=https' --retry 3 -o "$work/$archive" \
    "https://github.com/anomalyco/blood/releases/download/v$version/$archive"
  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$work/$archive")
  else
    actual=$(shasum -a 256 "$work/$archive")
  fi
  if [ "${actual%% *}" != "$sum" ]; then
    echo "error: $archive does not match scripts/blood.sha256" >&2
    exit 1
  fi
  mkdir "$work/unpacked"
  tar -xzf "$work/$archive" -C "$work/unpacked"
  mv "$work/unpacked" "$target"
fi

mkdir -p "$home/bin"
ln -sfn "toolchains/v$version" "$home/default"
ln -sfn ../default/blood "$home/bin/blood"
"$home/bin/blood" --version
# The packages of package.lock: Blood never fetches them by itself.
"$home/bin/blood" pkg fetch
