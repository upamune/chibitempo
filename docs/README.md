# chibitempo documentation

**English** · [日本語](README.ja.md) · [Project overview](../README.md) · [Try the recovery demo](https://upamune.github.io/chibitempo/#workflow)

> chibitempo uses [bsqlite](https://github.com/anomalyco/blood/tree/v0.0.23/pkg/bsqlite), a SQLite implementation written in Blood. **Start with a fresh database (schema 1002).** [Switching from older versions](operations.md#retention-and-upgrades) · [Benchmarks](bsqlite-performance.md)

## Get started

- [Install the server binary with a coding agent](agent-setup.md)
- [Run your first TypeScript job](quickstart.md)
- [Run a shell script as a job](shell-jobs.md)
- [Inspect a run in the dashboard](web-ui.md)

## Build a workflow

- [Execution model and guarantees](concepts.md)
- [Blood SDK](../sdk/blood/README.md) · [Example application](../sdk/blood/example/main.blood)
- [TypeScript SDK](../sdk/typescript/README.md) · [Examples](../sdk/typescript/examples/)
- [CLI and MCP server](cli.md) · [CLI guide for agents](../src/cli/guide.md)
- [HTTP API](http-api.md) · [OpenAPI specification](../openapi.json)

## Operate and develop chibitempo

- [Operations](operations.md) · [Performance](performance.md)
- [Development and CI](development.md) · [Design specification](DESIGN.md)
- [Logo and mascot](../assets/brand/README.md)
- [MIT license](../LICENSE) · [Third-party notices](development.md#third-party-notices)
- [Security policy](../SECURITY.md)
