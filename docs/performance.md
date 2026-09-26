# パフォーマンス

← [README](../README.md)

サーバー単体と、TypeScript SDK のワーカーを通した場合のスループット、メモリ、サイズの計測結果と、その再現方法です。

計測環境: 4 vCPU のクラウド VM(Linux x86_64)、ローカル SSD(`fsync` 約 0.25 ms)、リリースビルド、既定の設定(`--synchronous full`)。

| 項目 | 結果 |
|---|---|
| サーバー単体のスループット(HTTP ルーター経由、5 ステップの run を開始 → リース → ステップ記録 → 完了) | 約 1,700 runs/s・8,500 steps/s(`--synchronous normal` では約 2,000 runs/s・10,000 steps/s) |
| 実際の HTTP + TypeScript SDK のワーカー 1 プロセス(3 ステップの run × 2,000、同時実行 64) | 約 530〜640 runs/s・1,600〜1,900 steps/s(ボトルネックは Node.js 側) |
| 同上(20 ステップの run × 500) | 約 2,500 steps/s |
| グループコミット | 1 トランザクション(fsync 1 回)あたり平均 約 28 操作 |
| メモリ(RSS) | アイドル時 約 12 MB、上記の負荷中のピーク 約 22 MB |
| Docker イメージ | 圧縮 約 5.1 MB。コンテナのメモリ使用量はアイドル時 約 4 MiB |
| バイナリ | 約 11 MB(依存ライブラリ無しの静的バイナリは約 12 MB。CLI と MCP サーバーを含む。`--features tls` はそれぞれ約 1.4 MB 増) |

ホビー用途では、ボトルネックになるのはほぼ確実にジョブ自身の処理時間です。1 台のマシンで 1 日に数百万ステップを
記録しても、サーバーの CPU とメモリはわずかしか使いません。

グループコミットで速くなる理由は [仕組み](concepts.md#仕組み)、`--synchronous` の設定は [運用ガイドの設定](operations.md#設定) を参照してください。

## 再現方法

サーバー単体は [tests/bench.rs](../tests/bench.rs)、HTTP + SDK は [sdk/typescript/bench/throughput.ts](../sdk/typescript/bench/throughput.ts) で計測します。

```sh
cargo test --release --test bench -- --ignored --nocapture          # サーバー単体
./target/release/chibitempo serve --db /tmp/bench.db &
cd sdk/typescript && npm run bench                                   # HTTP + SDK(RUNS / STEPS / CONCURRENCY で調整)
```
