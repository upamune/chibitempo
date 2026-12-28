# Changelog

## [v0.1.2](https://github.com/upamune/chibitempo/compare/v0.1.1...v0.1.2) - 2026-12-28

### Server and storage

- The server now uses Blood's bsqlite. **Start with a fresh database (schema 1002)** and keep the v0.1.1 data and binary together. See [switching from older versions](docs/operations.md#retention-and-upgrades).
- Use [offline snapshots](docs/operations.md#backup-and-restore) in place of the former `backup` and `restore` commands. The `--mmap-size-mib` flag was removed.
- The [agent setup guide](docs/agent-setup.md) now installs the standalone binary and starts it with systemd. The container image remains available via GHCR.

### Other Changes
- Bump the actions group across 2 directories with 12 updates by @dependabot[bot] in https://github.com/upamune/chibitempo/pull/49
- Bump the minor-and-patch group across 1 directory with 3 updates by @dependabot[bot] in https://github.com/upamune/chibitempo/pull/48

## [v0.1.1](https://github.com/upamune/chibitempo/compare/v0.1.0...v0.1.1) - 2026-12-27

### Other Changes
- Web サイト: バイナリと npm の SDK で始めるクイックスタートに書き換え by @upamune in https://github.com/upamune/chibitempo/pull/43
- 導入ガイド: バイナリと npm の SDK で始める手順に書き換え by @upamune in https://github.com/upamune/chibitempo/pull/45
- Web サイト: ブランドページを削除 by @upamune in https://github.com/upamune/chibitempo/pull/46
- Web サイト: 再開の仕組みの図にアニメーションを追加 by @upamune in https://github.com/upamune/chibitempo/pull/47

## [v0.1.0](https://github.com/upamune/chibitempo/commits/v0.1.0) - 2026-12-27

### Other Changes
- Move GitHub Actions workflows into .github/workflows by @upamune in https://github.com/upamune/chibitempo/pull/3
- Grant actions: read so Trivy SARIF upload can read the workflow run by @upamune in https://github.com/upamune/chibitempo/pull/4
- Publish Docker images as JST YYYYMMDDHHmm-<shortsha> by @upamune in https://github.com/upamune/chibitempo/pull/5
- Upload the Trivy SARIF report as a workflow artifact by @upamune in https://github.com/upamune/chibitempo/pull/6
- README: pasteable agent setup by @upamune in https://github.com/upamune/chibitempo/pull/7
- CI: elle のワークフロー更新を適用する by @upamune in https://github.com/upamune/chibitempo/pull/10
- Rewrite the server, CLI and MCP server in Blood by @upamune in https://github.com/upamune/chibitempo/pull/31
- Fix CI: fetch Blood's packages, SDK tests on current Node.js by @upamune in https://github.com/upamune/chibitempo/pull/33
- Make CI faster by @upamune in https://github.com/upamune/chibitempo/pull/34
- Manage the development tools with a Nix flake by @upamune in https://github.com/upamune/chibitempo/pull/36
- Tune the server and the SDK by @upamune in https://github.com/upamune/chibitempo/pull/38
- Automate chibitempo releases with tagpr by @upamune in https://github.com/upamune/chibitempo/pull/39
- README: バイナリと npm の SDK で始めるクイックスタートに書き換え by @upamune in https://github.com/upamune/chibitempo/pull/42
