# Development

**English** · [日本語](development.ja.md) · [Documentation](README.md)

> Pulse uses [bsqlite](https://github.com/anomalyco/blood/tree/v0.0.26/pkg/bsqlite), a SQLite implementation written in Blood. **Start with a fresh database (schema 1002).** [Switching from older versions](operations.md#retention-and-upgrades) · [Benchmarks](bsqlite-performance.md)

Run `nix develop` at the repository root to put Blood, clang, lld, Node.js, Python 3, and the
linters on your path. For [direnv](https://direnv.net/), put `use flake` in `.envrc`.
[Nix](https://nixos.org/) pins tools in `flake.lock`. Use `nix flake update` to update them.
`package.blood` pins Blood and `sdk/typescript/package-lock.json` pins SDK dependencies.
Without Nix, run `make blood` and install clang, lld, Node.js, and Python 3 separately.

## Build and test

Run `make help` for the full list. Choose the target for your change.

| Target | What it does |
|---|---|
| `make blood` | Install the pinned compiler in `~/.blood` outside the Nix shell |
| `make build` | Build `build/pulse` |
| `make test` | Build the binary and test the server, CLI, and MCP server |
| `make verify` | Check the [recovery model and implementation](../verification/README.md) on Linux with Lean 4 |
| `make fmt`, `make lint` | Format SDK code and JSON, or check Blood, embedded files, and Biome |
| `make embed` | Refresh `src/embedded/` from the UI, API specification, CLI guide, and skill |
| `make sdk`, `make sdk-test`, `make e2e` | Build and check the SDK, run unit tests, or test against a real server |
| `make test-scripts` | Test scripts and deployment configuration |
| `make openapi`, `make openapi-check` | Regenerate or verify the embedded specification and generated client |
| `make check` | Run lint, server and script tests, OpenAPI checks, SDK build, unit tests, and end-to-end tests |
| `make check-all` | Add full linting, a static build, and license checks using the Nix tools |

For a single test, rebuild after changes to `src/`, then run a matching test by name.

```sh
make build
PULSE_BIN=$PWD/build/pulse blood test tests/api_runs_tests.blood -k substring
```

`scripts/test.sh` splits the suite across parallel Blood processes. `TEST_SHARD=1/2 make test`
runs the first half.
Run `blood guide` for language and command help.

## Repository layout

| Path | Contents |
|---|---|
| `flake.nix`, `flake.lock` | Development tools and pinned versions |
| `package.blood`, `package.lock` | Compiler, dependencies, C bindings, and dependency versions |
| `src/engine/` | Runs, steps, workers, schedules, timers, group commit, and read pool |
| `src/db.blood`, `src/migrations.blood`, `src/sqlite.blood` | bsqlite connections, fresh schema and prepared statements |
| `src/http/`, `src/model.blood` | HTTP server, handlers, and API types |
| `src/cli/`, `src/mcp/` | CLI, HTTP client, shared operations, output, exit codes, agent guide, and MCP server |
| `src/embedded/` | Generated files. Edit their sources and run `make embed`. |
| `openapi.json` | Hand-maintained API definition |
| `skills/pulse/` | Claude Code skill embedded in the binary |
| `tests/` | API, CLI, MCP, durability, and stress tests and benchmarks |
| `verification/` | Lean recovery model, Quint specification, and comparison scripts |
| `sdk/typescript/` | Generated client and worker runtime |
| `ui/index.html`, `scripts/embed.py` | Dashboard source and generator for embedded assets, including gzip and ETag |
| `deploy/` | systemd units for the server and workers |
| `.github/workflows/` | CI, releases, container images, and site publishing |
| `docs/DESIGN.md` | Design and semantics |

## CI

The [GitHub Actions workflows](../.github/workflows/) run the checks above, including `make verify`,
the SDK on Node.js 22 and 24, and an online zizmor audit. Jobs in `ci.yml` run independently.
The shared Blood action caches compiled dependencies and reuses a binary if server sources are unchanged.
CI runs the server tests in two shards.

[Native packages](../.github/workflows/native.yml) builds and tests on Linux ARM64 by default.
To test on Apple silicon, run `gh workflow run native.yml --ref main -f target=macos-arm64`.
Download the matching artifact from a successful run or build locally with `make blood`,
`export PATH="$HOME/.blood/bin:$PATH"` and `make build`. On both Linux and macOS, keep the
`.pulse-lock` file beside the database. It prevents two servers from using the same database.
Run `python3 scripts/test-install.py --binary build/pulse` to try both README examples with the
published npm SDK. The [daily installation test](../.github/workflows/install.yml) uses mise to verify and install
the signed Linux release before running the same recovery test.

To preview the documentation, run `npm ci --prefix website --ignore-scripts` and
`python3 scripts/build-site.py build/preview` with an empty destination. Serve the result with
`python3 -m http.server --bind 127.0.0.1 --directory build/preview`. The build checks links and
regenerates search, `llms.txt` and `llms-full.txt` from the English and Japanese guides.

The SDK reinstalls dependencies if its manifest or lockfile is newer than the last `npm ci`.
End-to-end tests run concurrently. Use `isolated()` from `test/e2e/suite.ts` for a dedicated server.
On failure, look in `build/e2e-logs/` or download the CI log artifact.

## Server releases

A push to `main` lets [tagpr](../.github/workflows/tagpr.yml) open or update a release PR.
Review `package.blood` and `CHANGELOG.md`, then merge with a merge commit or squash to create a
`vX.Y.Z` tag. [Release](../.github/workflows/release.yml) builds static Linux binaries for x86_64 and ARM64.
After both archives pass their installation tests and SHA-256 checks, it attests them and publishes
the archives and checksums to [GitHub Releases](https://github.com/upamune/pulse/releases).
The signing job links the existing build attestations in a [Packslip](https://packslip.dev/) manifest.
The publish job attaches `packslip.sigstore.json` alongside the archives. For releases that include it,
`mise use -g packslip:github.com/upamune/pulse` installs the matching Linux binary with a Packslip-capable
version of mise. Run `mise skills sync --dir .agents/skills` to link the bundled Pulse skill.
[Docker image](../.github/workflows/docker.yml) publishes to GHCR separately.

To retry an unpublished tag with the current workflow, run `gh workflow run release.yml --ref main -f tag=vX.Y.Z`.
Both builds use the tagged commit from the history of `main`. The workflow checks the tag again before publishing.
For manual runs the attestation identifies the workflow on `main`. The run summary records the exact source commit.

For initial setup, install a GitHub App with read/write access to Contents and Pull requests and
read access to Issues. Store `TAGPR_APP_PRIVATE_KEY` in the `release-automation` environment
restricted to `main`. Set the repository variable `TAGPR_APP_CLIENT_ID` last. The job skips until
that variable exists. You can then run it manually on `main`.

## Formatting and linting

`make fmt` and `make lint` require Blood, Python 3, and npm. Blood has no formatter.
`blood check` checks types, ownership, and external capabilities. Any `blood lint` finding fails
the build. See `blood-lint.json` for exceptions such as `silent_catch`.
When updating the `toolchain` pin, copy checksums from that release's `SHA256SUMS.txt` to
`scripts/blood.sha256` and run `blood pkg update` to refresh `package.lock`.

[Biome](https://biomejs.dev/) follows `biome.jsonc` for TypeScript, UI code, and JSON.
It lints embedded scripts and styles in `ui/index.html` without reformatting the file because
dashboard tests check source strings. `openapi.json` and `sdk/typescript/src/gen/` are excluded.
Follow [.editorconfig](../.editorconfig) for whitespace and encoding.

CI uses `nix develop .#lint` for the same tool versions as the development shell.

| Target | Tools and checks |
|---|---|
| `lint-actions` | actionlint, shellcheck, and zizmor for workflows, embedded shell scripts, and Dependabot |
| `lint-docker` | hadolint for Dockerfiles |
| `lint-nix` | nixfmt for `flake.nix` |
| `lint-text` | typos, editorconfig-checker, and comparison of SDK and root licenses |
| `lint-versions` | `scripts/check-tool-versions.sh` checks compiler pins and checksums |
| `licenses` | Generate static distribution notices on Debian or Ubuntu |

## Third-party notices

The binary bundles the Blood runtime, standard library, `bsqlite`, `http`, `html`, `schedule`, `time`, and `tls` packages,
and IANA time zone data. Release and container binaries also link glibc (LGPL-2.1-or-later)
statically. `scripts/third-party-licenses.sh` collects notices from the build environment, including
the Blood compiler directory and the glibc copyright file. Missing files fail the build.

Run `make licenses` to generate `build/licenses/`. Releases include `THIRD_PARTY_LICENSES`,
`LGPL-2.1`, and `glibc-copyright`. The image stores these under `/usr/share/doc/pulse/`.
The glibc section explains how to obtain sources and relink. The generated SDK runtime from
Hey API is covered by [the SDK notices](../sdk/typescript/THIRD_PARTY_NOTICES.md).

## OpenAPI and generated client

When changing the HTTP API, edit `openapi.json` and run `make openapi`. Tests check the endpoint
list and `make openapi-check` checks generated files for drift. See
[client generation](../sdk/typescript/README.md#regenerate-the-client) and
[SDK testing](../sdk/typescript/README.md#build-and-test).

## Benchmarks

See the [measurements and reproduction steps](performance.md#reproduce-the-benchmarks).

## Publish the TypeScript SDK

In `sdk/typescript`, bump the version with a command such as `npm version patch --no-git-tag-version`.
Commit both `package.json` and `package-lock.json`. When the manifest change reaches `main`,
[Publish SDK to npm](../.github/workflows/npm.yml) tests and packs the SDK. It publishes only
a stable version newer than npm's `latest`, independently of server release tags. A manual run
on `main` also publishes a qualifying version.

Restrict npm Trusted Publishing to `upamune/pulse`, workflow `npm.yml`, and GitHub environment
`npm`. Only the publish job obtains an OIDC token. It publishes with provenance and requires
no stored npm token.
