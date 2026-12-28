# chibitempo ドキュメント

[English](README.md) · **日本語**

> Blood 製の SQLite 実装 [bsqlite](https://github.com/anomalyco/blood/tree/v0.0.23/pkg/bsqlite) を使います。**新規 DB（スキーマ 1002）が必要です。** [旧版からの切り替え](operations.ja.md#データの保持とアップグレード) · [性能測定](bsqlite-performance.ja.md)

[README](../README.ja.md) · [再開デモ](https://upamune.github.io/chibitempo/ja/#workflow)

## 使い始める

- [TypeScript で最初のジョブを実行する](quickstart.ja.md)
- [シェルスクリプトをジョブにする](shell-jobs.ja.md)
- [Docker Compose でセットアップする手順を AI エージェントに渡す](agent-setup.ja.md)
- [ダッシュボードで実行履歴を確認する](web-ui.ja.md)

## 実装する

- [仕組みと実行の保証](concepts.ja.md)
- [Blood SDK](../sdk/blood/README.ja.md) · [サンプルアプリ](../sdk/blood/example/main.blood)
- [TypeScript SDK](../sdk/typescript/README.ja.md) · [サンプル](../sdk/typescript/examples/)
- [CLI と MCP](cli.ja.md) · [エージェント向け CLI ガイド](../src/cli/guide.md)
- [HTTP API](http-api.ja.md) · [OpenAPI](../openapi.json)

## 運用・開発する

- [運用ガイド](operations.ja.md) · [パフォーマンス](performance.ja.md)
- [開発環境と CI](development.ja.md) · [設計仕様](DESIGN.md)
- [ロゴとマスコット](../assets/brand/README.ja.md)
- [MIT ライセンス](../LICENSE) · [サードパーティのライセンス表示](development.ja.md#サードパーティのライセンス表示)
- [セキュリティポリシー](../SECURITY.ja.md)
