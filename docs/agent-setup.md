# Install Pulse with a coding agent

**English** · [日本語](agent-setup.ja.md) · [Documentation](README.md)

Install the official binary as a [systemd service](operations.md#systemd) on Linux. The server includes its own database engine. Workers run separately.

## Check the host

Use Bash on an x86_64 or ARM64 Linux host with systemd and sudo access. Keep the token out of logs, command arguments and chat.
Check for an existing binary, service, data directory or listener on port 7777 first. If the server is already installed, inspect it before changing anything. Never overwrite a database. For a switch from an older version, follow [the upgrade guide](operations.md#retention-and-upgrades).

## Verify the release

Use the latest stable [GitHub release](https://github.com/upamune/pulse/releases/latest). In a private temporary directory, download the archive for the host and verify it with the [Packslip CLI](https://packslip.dev/) and jq before extracting it.

```bash
set -euo pipefail
set +x
umask 077
work=$(mktemp -d)
cd "$work"
repo=https://github.com/upamune/pulse
url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
version=${url##*/}
[[ $version =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) exit 1 ;;
esac
name="pulse-$version-$arch-linux-static"
for file in "$name.tar.gz" packslip.sigstore.json; do
  curl -fsSLO --retry 3 "$repo/releases/download/$version/$file"
done
packslip verify packslip.sigstore.json --artifact "$name.tar.gz" \
  --issuer https://token.actions.githubusercontent.com --source-repository "$repo"
packslip show packslip.sigstore.json | jq -e --arg version "${version#v}" '
  .predicate.project == "github.com/upamune/pulse" and .predicate.version == $version'
tar -xzf "$name.tar.gz" "$name/pulse" "$name/deploy/systemd/pulse.service"
cd "$name"
./pulse --version
```

Check that the binary version matches the release. Stop if verification fails. If GitHub CLI is available, also run `gh attestation verify "$work/$name.tar.gz" --repo upamune/pulse`.

## Start the service

For a fresh installation, continue in the same shell. Keep any existing token private and unchanged. The unit reads it through `LoadCredential` and stores the database in `/var/lib/pulse`.

```bash
sudo install -m 0755 pulse /usr/local/bin/pulse
sudo install -d -m 0755 /etc/pulse
if ! sudo test -e /etc/pulse/auth-token; then
  openssl rand -hex 32 > "$work/token"
  sudo install -o root -g root -m 0600 "$work/token" /etc/pulse/auth-token
  rm "$work/token"
fi
sudo install -m 0644 deploy/systemd/pulse.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now pulse
```

## Check the result

```bash
systemctl is-active pulse
sudo ss -ltnp 'sport = :7777'
base=http://127.0.0.1:7777
curl -fsS --retry 5 --retry-connrefused -o /dev/null -w 'readyz %{http_code}\n' "$base/readyz"
curl -sS -o /dev/null -w 'anonymous %{http_code}\n' "$base/v1/stats"
printf 'Authorization: Bearer %s\n' "$(sudo cat /etc/pulse/auth-token)" |
  curl -fsS -H @- -o /dev/null -w 'authenticated %{http_code}\n' "$base/v1/stats"
```

Confirm that Pulse listens only on `127.0.0.1:7777` and that the checks return **200, 401, 200** in order. Report the version, binding, status codes and [dashboard URL](http://127.0.0.1:7777/). If a check fails, report which one and omit credentials.

Run `pulse guide` to explore the CLI. See [CLI and MCP](cli.md) for client authentication and [the agent skill](../skills/pulse/SKILL.md) for working with jobs.
