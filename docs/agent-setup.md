# Set up chibitempo with a coding agent

**English** · [日本語](agent-setup.ja.md) · [Documentation](README.md)

Give the following instructions to an agent with access to your Linux host.
They use the [Compose file](../deploy/docker/compose.yaml) and leave the server on loopback.
See [Docker operations](operations.md#docker) for the image and storage settings.

```text
Set up chibitempo with Docker Compose on this Linux host.
Use an existing checkout or clone https://github.com/upamune/chibitempo.
Work from the repository root. Run the commands below in Bash.

Keep the published port on 127.0.0.1:7777 only. Never add another port mapping.
Keep authentication enabled. Never use CHIBITEMPO_INSECURE_NO_AUTH.
Do not print the token, enable shell tracing, or put secrets in logs or chat.
Preserve existing data volumes. The bsqlite server requires schema 1002 and cannot migrate older databases. For an older installation, use a new Compose project and volume after the old server has stopped.
Keep deploy/docker/auth-token and deploy/docker/.env out of Git.

1. Choose a published image.

Compose requires CHIBITEMPO_IMAGE. By default use the newest verified main
tag, in the form YYYYMMDDHHmm-<7 hex digits> in Asia/Tokyo.
Use a release tag (semver, major.minor, or latest) only if requested.
There is no edge tag. Do not use an example tag from the docs or construct one.

List tags from GitHub Container Registry (GHCR).
  gh api --paginate /users/upamune/packages/container/chibitempo/versions --jq '.[].metadata.container.tags[]'
If the user endpoint returns 404, try the corresponding /orgs/upamune/ endpoint.
Filter the output with ^[0-9]{12}-[0-9a-f]{7}$ and take the last tag in lexical order.

If that yields nothing or returns 403 or 404, look up the last successful
main push. Pull request builds do not publish images.
  id=$(gh run list --repo upamune/chibitempo --workflow docker.yml --branch main --event push --status success --limit 1 --json databaseId --jq '.[0].databaseId')
  gh run view "$id" --repo upamune/chibitempo --log | grep -oE 'image tag [0-9]{12}-[0-9a-f]{7}'

Public images require no login. If a pull is denied or package access is private,
use the host's authorized GitHub credentials for GHCR, then retry discovery or the pull.
  user=$(gh api user --jq .login)
  gh auth token | docker login ghcr.io -u "$user" --password-stdin
If the user lookup fails and GH_TOKEN is available, substitute the known login for USER.
  printf '%s' "$GH_TOKEN" | docker login ghcr.io -u USER --password-stdin
Stop and report the missing publication or access if you cannot verify a tag.

2. Start the service.

Set TAG to the published tag you found. The secret path is relative to compose.yaml.
  cd deploy/docker
  test -f auth-token || (umask 077; openssl rand -hex 32 > auth-token)
  if [ "$(id -u)" -eq 0 ]; then chown 65532:65532 auth-token; else sudo -n chown 65532:65532 auth-token; fi

Preserve any existing token. Keep the file at mode 0600 for container UID 65532.
If ownership cannot be set, stop and report the permissions issue. Do not relax access.
  export CHIBITEMPO_IMAGE="ghcr.io/upamune/chibitempo:$TAG"
  if [ ! -e .env ]; then printf 'CHIBITEMPO_IMAGE=%s\n' "$CHIBITEMPO_IMAGE" > .env; fi
If .env already exists, update just that variable and preserve other settings instead.
  docker compose up -d
If the pull fails with an authentication error, follow the GHCR login steps and retry.

3. Verify the deployment.

  docker compose port chibitempo 7777
The only binding must be 127.0.0.1:7777. If necessary, restore the original
loopback mapping and recreate the service before continuing.

  for _ in $(seq 1 30); do curl -fsS -o /dev/null http://127.0.0.1:7777/readyz && break; sleep 1; done
  curl -sS -o /dev/null -w 'readyz %{http_code}\n' http://127.0.0.1:7777/readyz
  if [ "$(id -u)" -eq 0 ]; then reader=(cat); else reader=(sudo -n cat); fi
  printf 'Authorization: Bearer %s\n' "$("${reader[@]}" auth-token)" | curl -sS -o /dev/null -w 'stats %{http_code}\n' -H @- http://127.0.0.1:7777/v1/stats

Report success only if both checks return 200 and the binding is correct.
Include the image tag, binding, both status codes, dashboard URL
http://127.0.0.1:7777/ and API reference http://127.0.0.1:7777/docs.
Report a failed check accurately. Never include credentials.
```

## Use the running server

The image has no shell. To read the built-in CLI guide, run
`docker compose exec -T chibitempo /usr/local/bin/chibitempo guide` in `deploy/docker`.
For local clients, set `CHIBITEMPO_URL` and point `CHIBITEMPO_AUTH_TOKEN_FILE` at a private file readable by the client user.
See [CLI and MCP](cli.md) for `chibitempo mcp --read-only` and the [agent skill](../skills/chibitempo/SKILL.md).
