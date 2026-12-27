# パフォーマンス

← [README](../README.md)

サーバー単体と、TypeScript SDK のワーカーを通した場合のスループット、メモリ、サイズの計測結果と、その再現方法です。

計測環境: 4 vCPU のクラウド VM(Linux x86_64)、ローカル SSD(`fsync` 約 0.25 ms)、リリースビルド、既定の設定(`--synchronous full`)。

| 項目 | 結果 |
|---|---|
| サーバー単体のスループット(HTTP 経由、クライアント 8 並列。5 ステップの run を開始 → リース → ステップ記録 → 完了) | 約 820〜1,250 runs/s・4,100〜6,300 steps/s(`--synchronous normal` では約 1,150〜1,500 runs/s・5,800〜7,600 steps/s) |
| HTTP + TypeScript SDK のワーカー 1 プロセス(3 ステップの run × 2,000、同時実行 64) | 約 910〜1,030 runs/s・2,700〜3,100 steps/s |
| 同上(20 ステップの run × 500) | 約 3,700〜4,700 steps/s |
| グループコミット | サーバー単体の計測で、1 トランザクション(fsync 1 回)あたり平均 約 5 操作 |
| メモリ(RSS) | アイドル時 約 6〜8 MB、上記の負荷中のピーク 約 17 MB。ロングポーリング中の接続 1 本あたり約 90 KiB |
| Docker イメージ | 圧縮 約 3.4 MB |
| バイナリ | 約 5.5 MB(依存ライブラリの無い静的リンク版は約 6.9 MB。CLI、MCP サーバー、HTTPS を含む) |

数値の幅は同じ VM での測定ごとの揺れで、静的リンク版と `make build` の版の差はその範囲に収まります。

ホビー用途では、ボトルネックになるのはほぼ確実にジョブ自身の処理時間です。1 台のマシンで 1 日に数百万ステップを
記録しても、サーバーの CPU とメモリはわずかしか使いません。

グループコミットで速くなる理由は [仕組み](concepts.md#仕組み)、`--synchronous` の設定は [運用ガイドの設定](operations.md#設定) を参照してください。

## 再現方法

サーバー単体は [tests/stress_tests.blood](../tests/stress_tests.blood)、HTTP + SDK は [sdk/typescript/bench/throughput.ts](../sdk/typescript/bench/throughput.ts) で計測します。

```sh
make build
# サーバー単体
BENCH_RUNS=2000 CHIBITEMPO_BIN=$PWD/build/chibitempo blood test tests/stress_tests.blood -k benchmark --show-output
./build/chibitempo serve --db /tmp/bench.db &
cd sdk/typescript && npm run bench                                   # HTTP + SDK(RUNS / STEPS / CONCURRENCY で調整)
```
