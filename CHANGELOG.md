# Changelog

## [v0.1.4](https://github.com/upamune/pulse/compare/v0.1.3...v0.1.4) - 2027-01-02

### Other Changes
- Upgrade Blood toolchain from 0.0.26 to 0.0.28 by @upamune in https://github.com/upamune/pulse/pull/55
- Upgrade Blood toolchain from 0.0.28 to 0.0.29 by @upamune in https://github.com/upamune/pulse/pull/57
- Upgrade Blood toolchain from 0.0.29 to 0.0.30 by @upamune in https://github.com/upamune/pulse/pull/59

## [v0.1.3](https://github.com/upamune/pulse/compare/v0.1.2...v0.1.3) - 2026-12-30

### Other Changes
- Upgrade Blood toolchain from 0.0.23 to 0.0.26 by @upamune in https://github.com/upamune/pulse/pull/52
- プロジェクト名を Pulse に変更し、ロゴを差し替える by @upamune in https://github.com/upamune/pulse/pull/53
- Publish signed Pulse releases and the matching skill with Packslip by @upamune in https://github.com/upamune/pulse/pull/54

## Unreleased

### Project name

- プロジェクト名を Pulse に変更。The binary, configuration directories, systemd units, container image and Blood SDK are named `pulse`. Environment variables start with `PULSE_`, metrics with `pulse_`, and SDK error classes with `Pulse`.
- The TypeScript SDK is published as [`@upamune/pulse`](https://www.npmjs.com/package/@upamune/pulse).
- New logo based on a heartbeat trace.

## [v0.1.2](https://github.com/upamune/pulse/compare/v0.1.1...v0.1.2) - 2026-12-28

### Server and storage

- The server now uses Blood's bsqlite. **Start with a fresh database (schema 1002)** and keep the v0.1.1 data and binary together. See [switching from older versions](docs/operations.md#retention-and-upgrades).
- Use [offline snapshots](docs/operations.md#backup-and-restore) in place of the former `backup` and `restore` commands. The `--mmap-size-mib` flag was removed.
- The [agent setup guide](docs/agent-setup.md) now installs the standalone binary and starts it with systemd. The container image remains available via GHCR.

### Other Changes
- Bump the actions group across 2 directories with 12 updates by @dependabot[bot] in https://github.com/upamune/pulse/pull/49
- Bump the minor-and-patch group across 1 directory with 3 updates by @dependabot[bot] in https://github.com/upamune/pulse/pull/48

## [v0.1.1](https://github.com/upamune/pulse/compare/v0.1.0...v0.1.1) - 2026-12-27

### Other Changes
- Web サイト: バイナリと npm の SDK で始めるクイックスタートに書き換え by @upamune in https://github.com/upamune/pulse/pull/43
- 導入ガイド: バイナリと npm の SDK で始める手順に書き換え by @upamune in https://github.com/upamune/pulse/pull/45
- Web サイト: ブランドページを削除 by @upamune in https://github.com/upamune/pulse/pull/46
- Web サイト: 再開の仕組みの図にアニメーションを追加 by @upamune in https://github.com/upamune/pulse/pull/47

## [v0.1.0](https://github.com/upamune/pulse/commits/v0.1.0) - 2026-12-27

### Other Changes
- Move GitHub Actions workflows into .github/workflows by @upamune in https://github.com/upamune/pulse/pull/3
- Grant actions: read so Trivy SARIF upload can read the workflow run by @upamune in https://github.com/upamune/pulse/pull/4
- Publish Docker images as JST YYYYMMDDHHmm-<shortsha> by @upamune in https://github.com/upamune/pulse/pull/5
- Upload the Trivy SARIF report as a workflow artifact by @upamune in https://github.com/upamune/pulse/pull/6
- README: pasteable agent setup by @upamune in https://github.com/upamune/pulse/pull/7
- CI: elle のワークフロー更新を適用する by @upamune in https://github.com/upamune/pulse/pull/10
- Rewrite the server, CLI and MCP server in Blood by @upamune in https://github.com/upamune/pulse/pull/31
- Fix CI: fetch Blood's packages, SDK tests on current Node.js by @upamune in https://github.com/upamune/pulse/pull/33
- Make CI faster by @upamune in https://github.com/upamune/pulse/pull/34
- Manage the development tools with a Nix flake by @upamune in https://github.com/upamune/pulse/pull/36
- Tune the server and the SDK by @upamune in https://github.com/upamune/pulse/pull/38
- Automate Pulse releases with tagpr by @upamune in https://github.com/upamune/pulse/pull/39
- README: バイナリと npm の SDK で始めるクイックスタートに書き換え by @upamune in https://github.com/upamune/pulse/pull/42
