# HTTP API

[English](http-api.md) · **日本語** · [ドキュメント](README.ja.md)

すべて `/v1` 以下の JSON API です。完全な仕様は [openapi.json](../openapi.json)(OpenAPI 3.1、サーバーからは `/openapi.json`)を参照してください。
動いているサーバーでは <http://127.0.0.1:7777/docs> で API リファレンスを読めます。

```sh
curl -sS -X POST http://127.0.0.1:7777/v1/runs \
  -H 'content-type: application/json' \
  -d '{"workflow":"send-report","input":{"userId":"u-1"}}'
```

## エンドポイント

| グループ | エンドポイント |
|---|---|
| runs | `POST /v1/runs`, `GET /v1/runs`(`?status=pending,running,suspended` のようにカンマ区切りで複数の状態を指定できます), `GET/DELETE /v1/runs/{id}`, `GET /v1/runs/{id}/summary`(input / output を含まない軽い取得), `GET /v1/runs/{id}/steps`(`?after_seq=N` で seq が N より後に確定したステップだけを seq 順に。`?status=waiting,retrying` のように状態でも絞り込めます), `GET /v1/runs/{id}/events`, `POST /v1/runs/{id}/cancel`, `POST /v1/runs/{id}/retry`, `POST /v1/runs/{id}/signals`, `GET /v1/runs/{id}/wait`, `POST /v1/runs/wait`(複数 run の完了をまとめて待つ) |
| schedules | `GET /v1/schedules`, `PUT/GET/DELETE /v1/schedules/{id}`, `POST /v1/schedules/{id}/pause`(任意の `{"reason": "..."}` は再開まで `paused_reason` に残ります), `/resume`, `/trigger` |
| worker | `POST /v1/worker/poll`, `POST /v1/worker/heartbeat`, `POST /v1/worker/deregister`, `POST /v1/runs/{id}/steps/{complete,fail,sleep,wait-signal,invoke}`, `POST /v1/runs/{id}/{suspend,complete,fail,release}` |
| system | `GET /v1/workers`, `GET /v1/stats` |
| 運用 | `GET /healthz`, `GET /readyz`, `GET /metrics`, `GET /openapi.json`, `GET /docs`, `GET /` と `GET /ui`(Web UI) |

## 約束事

- 時刻は RFC 3339(UTC)、期間はミリ秒の整数で、フィールド名は `_ms` で終わります。ユーザーのペイロード(`input`, `output`, シグナルの `payload`,
  `metadata`)は任意の JSON で、サーバーは中身を解釈せずにそのまま保存します。
- エラーは RFC 9457 の `application/problem+json`(`{type, title, status, detail, code}`)で返ります。`code`(`not_found`, `lease_lost`, `invalid_state`, `idempotency_conflict`, `request_timeout`, `payload_too_large`, `unavailable`, `insufficient_storage` など)で分岐できます。
  `code` と HTTP ステータスの対応表は DESIGN.md の [§5 Error mapping](DESIGN.md#5-error-mapping) にあります。
- ロングポーリング(`poll`, `wait`)は、サーバーが接続を他のクライアントに回す必要があるときなどに早めに(空の結果で)返ることがあります。クライアントはそのまま再度呼び出してください(SDK は自動で行います)。
- 64 KiB 以上のリクエストボディは、サーバー全体の予算(`--max-inflight-body-bytes`、既定 32 MiB)の空きを待ちます。10 秒待っても空かなければ
  `503 unavailable` と `Retry-After: 1` を返して接続を閉じます(リクエストは処理されていないので、そのまま再試行できます)。
  応答の前にボディを最大 `--max-body-bytes`・5 秒まで読み捨てるので、ボディを送り終えてから応答を読むクライアントにも `503` が届きます。
  それを超えるボディでは、`503` の代わりに接続がリセットされることがありますが、その場合もリクエストは処理されていません
  (`idempotency_key` を付けて再試行してください)。
  ボディ全体は `--body-deadline`(既定 60 秒)以内に届く必要があり、超えると `408 request_timeout` になります
  (`detail` に `--body-deadline` と書かれます。ボディが 30 秒途切れたときの `408` とはここで区別できます)。
- ディスクの空きが `--min-free-disk` を下回っている間、`POST /v1/runs`、`POST /v1/runs/{id}/signals`、
  `POST /v1/schedules/{id}/trigger` は `507 insufficient_storage` と `Retry-After: 10` を返し、スケジュールは発火しません。それ以外(ワーカーの操作、キャンセル、削除など)は
  通常どおり動きます([ディスクの空き容量](operations.ja.md#ディスクの空き容量))。
- サーバーが同時に保持する大きなレスポンス(タスク、終了した run、ステップ一覧)の合計はタスク予算(既定 32 MiB)で制限されます。予算が埋まっている間、
  `/v1/runs/wait` は終了した run の返却を待ち(存在しない ID はすぐ返します)、`/v1/runs/{id}/steps` は空きが出るまで待ちます。
- `--auth-token` を指定すると `/v1/*` と `/metrics` に `Authorization: Bearer <token>` が必要になります(`/healthz`, `/readyz`, `/openapi.json`, `/docs`, UI の HTML は認証不要)。

各操作のセマンティクス(状態遷移、冪等性、競合の条件)は DESIGN.md の [§4 Operations](DESIGN.md#4-operations-engine-methods--http-endpoints) で定義しています。

## 他の言語の SDK

OpenAPI 3.1 仕様から任意のジェネレーターでクライアントを生成できます。TypeScript SDK の低レベル層は
[`@hey-api/openapi-ts`](https://heyapi.dev/) で生成しています([`sdk/typescript/src/gen/`](../sdk/typescript/src/gen/))。
ワーカーを別の言語で書く場合は、[DESIGN.md](DESIGN.md) の [§3](DESIGN.md#3-execution-model-what-the-sdk-does)(実行モデル)と
[§4.2](DESIGN.md#42-worker-operations)(ワーカープロトコル)に従ってください。特に次の点です。

- `POST /v1/worker/poll` の各ワークフローには、`timeout_ms` なしで起動された run に付けるタイムアウト(`default_timeout_ms`)を指定できます。
  このフィールドを知らない古いサーバーは `400` を返すので、そのときは付けずに送り直してください。
- `503` と `507` はサーバーがリクエストを処理しなかったことを示します。heartbeat やポーリングは `Retry-After` の時間だけ待って送り直してください。
- ステップのリトライ間隔は最短 1 秒に引き上げられます(`--min-retry-delay`)。進捗(heartbeat 以外の呼び出し)のないままリースが続けて切れた run は、
  再実行を遅らされ、`--max-lease-expiries` 回目に `LeaseExpiredRepeatedly` で失敗します(Run の `lease_expiries`、`run.lease_expired` イベントの `consecutive`)。
  続けて 2 回切れた run は 1 つのワーカーに一度に 1 つしか渡さないので、配れる run があっても、ポーリングが `max_tasks` より少ないタスクを
  返すことがあります。空いたスロットの分は、続けてポーリングしてください。
