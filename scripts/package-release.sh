#!/bin/sh
# Package an already-built binary. Keep the archive layout identical across systems.
set -eu
case "$(uname -sm)" in
  "Linux x86_64") platform=x86_64-linux-static; binary=build/static/chibitempo ;;
  "Linux aarch64") platform=arm64-linux-static; binary=build/static/chibitempo ;;
  "Darwin arm64") platform=arm64-macos; binary=build/chibitempo ;;
  *) echo "Unsupported platform" >&2; exit 1 ;;
esac
version=$("$binary" --version | awk '{print $2}')
python3 scripts/sync-version.py --check --tag "v$version"
name=chibitempo-v$version-$platform
mkdir -p dist
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
out=$stage/$name
mkdir -p "$out/sdk/blood/example" "$out/sdk/typescript" "$out/assets/brand/logo" "$out/src/cli" "$out/skills/chibitempo"
cp "$binary" LICENSE README.md README.ja.md SECURITY.md SECURITY.ja.md openapi.json "$out/"
sh scripts/third-party-licenses.sh "$out/THIRD_PARTY_LICENSES"
cp -R docs "$out/"
# Do not include local service secrets, even in an archive built outside CI.
mkdir -p "$out/deploy/docker"
cp deploy/docker/compose.yaml "$out/deploy/docker/"
cp -R deploy/systemd "$out/deploy/"
cp assets/brand/logo/lockup-classic.svg assets/brand/logo/lockup-reverse.svg "$out/assets/brand/logo/"
cp sdk/typescript/README.md sdk/typescript/README.ja.md sdk/typescript/LICENSE sdk/typescript/THIRD_PARTY_NOTICES.md "$out/sdk/typescript/"
cp sdk/blood/README.md sdk/blood/README.ja.md "$out/sdk/blood/"
cp sdk/blood/example/main.blood sdk/blood/example/package.blood "$out/sdk/blood/example/"
cp src/cli/guide.md "$out/src/cli/"
cp skills/chibitempo/SKILL.md "$out/skills/chibitempo/"
COPYFILE_DISABLE=1 tar -C "$stage" -czf "dist/$name.tar.gz" "$name"
cd dist
if command -v sha256sum >/dev/null; then
  sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
else
  shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256"
fi
