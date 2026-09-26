# CLI と MCP サーバー(AI エージェントから使う)

← [README](../README.md)

`chibitempo` バイナリはサーバーであると同時に、動いているサーバーを操作するクライアントでもあります。
コマンド体系は Temporal CLI(`temporal workflow ...` / `temporal schedule ...`)にならっています。
AI エージェントやスクリプトから使うことを前提に作ってあります([設計方針](#設計方針))。

全コマンドの例、JSON の形、よく使う手順と落とし穴は `chibitempo guide`(英語。[src/cli/guide.md](../src/cli/guide.md) と同じ内容)に、
コマンドとオプションの一覧は `chibitempo commands --json` にあります。実装の仕様は [DESIGN.md の §7](DESIGN.md#7-command-line-client-and-mcp-server-srccli-srcmcprs) です。

## 設計方針

- **非対話。** プロンプトもページャーもありません。まとめて操作するバッチモードは `--yes` が必須です(無ければ終了コード 2)。
- **JSON 出力。** `-o, --output auto|text|json|jsonl|none`(`CHIBITEMPO_OUTPUT`)。既定の `auto` は端末なら表、それ以外(パイプ、エージェント)なら JSON です。
  JSON は HTTP API のレスポンスそのもの(snake_case、キーの順序も API のまま)か、コマンドごとのラッパーです。`jsonl` は一覧とストリームを 1 行 1 値で出力します。
- **エラーは stderr に。** JSON モードでは 1 行の `{"error":{"code":"not_found","status":404,"message":"...", ...}}`。
  サーバーのエラー(RFC 9457 の problem)は `type` / `title` / `detail` / `run_id` などもそのまま含みます。
- **安定した終了コード**([下表](#終了コード))。`run execute` / `run result` / `run wait` は run の結果も終了コードで返します。
- JSON の引数(`--input`, `--metadata`, `--data`)はインライン、`@ファイル`、`-`(標準入力)のどれでもよく、送る前に検証します。
- 期間は `ms` / `s` / `m` / `h` / `d`(小文字)の単位付きの整数だけで、`30s` / `5m` / `1h30m` のように組み合わせられます
  (各単位は 1 回だけ、大きい順。単位の無い数値、`5M`、`1.5h`、`1y`、`1h1h`、`30m1h` などはエラー)。時刻は RFC 3339 です。
- 読み取り・待機・冪等な書き込みは、一時的な失敗(接続拒否、タイムアウト、408 / 429 / 502〜504)をバックオフ付きで再試行します。
  run の開始とシグナル送信は、冪等キーが無ければ、リクエストが届いていないことが確実なとき(接続拒否)だけ再試行します。
- 成功は 2xx だけです。リダイレクトはたどらず(トークンが別の場所へ送られるため)、`--address` に指定すべき URL を示すエラー(終了コード 6)にします。
- 注意すべき状況は stderr の `note:` 行で知らせます: その workflow / queue をポーリングしているワーカーがいない、
  冪等キーで既存の run が返った(入力が違えばその旨)、run が別の名前のシグナルを待っている、など。
  `--command-timeout` でコマンド全体の時間を制限できます。

待機の打ち切り時間、注記のための問い合わせの時間、64 ビットを超える数値の扱い(`chibitempo api` はそのまま出力)、
制御文字のエスケープ、閉じた標準出力などの細かい決まりは `chibitempo guide` の [Conventions](../src/cli/guide.md#conventions) を参照してください。

## よく使うコマンド

```sh
chibitempo server status                                   # 到達できるか、準備できているか、トークンが通るか、バージョン、件数
chibitempo run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1
chibitempo run execute -w nightly-backup --command-timeout 30m   # 開始して履歴を流し、結果を表示(失敗なら終了コード 1)
chibitempo run list --status failed -o json                # {"items": [...], "next_cursor": ...}
chibitempo run list --unfinished                           # 実行中のもの全部(pending / running / suspended)
chibitempo run list -s pending,suspended                   # 状態は複数指定できる(カンマ区切りか -s の繰り返し)
chibitempo run describe <run-id>                           # --summary で input / output を省く
chibitempo run steps <run-id>                              # どのステップが何回失敗したか
chibitempo run steps <run-id> -s waiting,retrying          # 未確定のステップだけ(何を待っているか)
chibitempo run show <run-id> --follow                      # 履歴(イベント)。--follow で完了まで追う
chibitempo run trace <run-id>                              # 子 run を含む木
chibitempo run result <run-id> --timeout 5m                # 出力を表示。失敗 / キャンセルなら 1、時間切れなら 124
chibitempo run wait <id1> <id2> --timeout 10m              # 複数の run を 1 本の接続で待つ
chibitempo run signal <run-id> --name approve -i '{"ok":true}'
chibitempo run cancel <run-id> --reason 'wrong input'
chibitempo run retry <run-id>                              # 失敗 / キャンセルした run を最後に完了したステップから再開
chibitempo run cancel --workflow import --status pending --dry-run   # バッチ: 対象を確認してから --yes
chibitempo schedule create nightly --cron '30 3 * * *' --tz Asia/Tokyo -w nightly-backup
chibitempo schedule upsert nightly --cron '0 4 * * *' -w nightly-backup   # 定義全体を置き換える(一時停止の状態は --paused を付けない限りそのまま)
chibitempo schedule pause nightly --reason 'ディスク移行'   # 理由は再開まで paused_reason に残る。再開は schedule unpause(resume でも可)
chibitempo worker list
chibitempo worker deregister <worker-id>                   # 死んだワーカーが持っていた run をすぐに解放する(リース切れを待たない)
chibitempo api GET '/v1/runs?status=failed&limit=5'       # 任意のエンドポイントを叩く抜け道
```

run の絞り込み(`run list` とバッチの `run cancel` / `retry` / `delete`)は `--status`、`--workflow`、`--queue`、`--schedule`、`--parent` を AND で組み合わせます。
`--status` には複数の状態を指定でき(どれかに当てはまる run)、`--unfinished` は `pending,running,suspended`、`--finished` は `completed,failed,cancelled` の略記です。
バッチは操作できる状態の run だけを選び(cancel は未完了、retry は failed / cancelled、delete は完了済み)、どれにも当たらない `--status`(`run cancel -s completed` など)は終了コード 2 にします。

`runs` / `schedules` / `workers` のような複数形も使えます。接続と出力のオプションは名詞の前後どちらにも置けます
(`chibitempo run list -o json` も `chibitempo -o json run list` も同じ)。ただし `serve` などサーバー側のコマンドの前には置けません。

## 終了コード

| 終了コード | 意味 |
|---|---|
| 0 | 成功 |
| 1 | 待っていた run が失敗した / キャンセルされた |
| 2 | 引数・入力が不正、またはサーバーが拒否した(400、405、413) |
| 3 | 見つからない(404) |
| 4 | 競合(409: `invalid_state` / `lease_lost` / `step_conflict` / `idempotency_conflict`、`schedule create` で既に存在する) |
| 5 | 認証エラー(401 / 403) |
| 6 | サーバー・通信のエラー(5xx、408、429、リダイレクト、接続拒否、タイムアウト)。コード `response_unreadable` は書き込み自体は成功しているので繰り返さないこと。コード `insufficient_storage`(507)はサーバーのディスクの空きが足りず、新しい run・シグナル・スケジュールの手動実行を断っている状態 |
| 124 | 待機または `--command-timeout` が先に終わった(run は動き続けている) |

コマンドごとの JSON 出力の形(`run start` の `{run, created, dashboard_url}`、バッチの `{action, matched, succeeded, failed, results}` など)は
`chibitempo guide` の [JSON shapes](../src/cli/guide.md#json-shapes) にまとめてあります。

## 接続先とトークン

| フラグ | 環境変数 | 既定値 |
|---|---|---|
| `--address`(`--url`) | `CHIBITEMPO_URL` | `http://127.0.0.1:7777` |
| `--token` | `CHIBITEMPO_AUTH_TOKEN` | なし |
| `--token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | なし |
| `--env` | `CHIBITEMPO_ENV` | なし |
| `--command-timeout` | `CHIBITEMPO_COMMAND_TIMEOUT` | なし |
| `-o, --output` | `CHIBITEMPO_OUTPUT` | `auto` |
| `--time-format` | `CHIBITEMPO_TIME_FORMAT` | `relative`(`iso` / `raw`) |
| `--color` | `CHIBITEMPO_COLOR` | `auto`(`NO_COLOR` を尊重) |

環境変数は SDK や `chibitempo-shell` と共通です。トークンは出力にもエラーにも表示しません(`--token` はプロセス一覧から見えるので `--token-file` を推奨)。
接続先を名前で切り替えるには `chibitempo env set prod --url http://10.0.0.5:7777 --token-file /etc/chibitempo/token` のように登録し、
`--env prod`(または `CHIBITEMPO_ENV=prod`)で使います。設定は `~/.config/chibitempo/cli.json`
(`XDG_CONFIG_HOME` があれば `$XDG_CONFIG_HOME/chibitempo/cli.json`。`CHIBITEMPO_CONFIG_FILE` で変更可、モード 0600)に保存され、
トークンそのものは `--token` を明示したときだけ保存します。優先順位はフラグ、`--env`、環境変数の順です。

トークンはそれを設定したサーバーにだけ送ります。名前付き環境のトークンはその環境の URL に、`CHIBITEMPO_AUTH_TOKEN(_FILE)` は `CHIBITEMPO_URL`
(未設定なら `http://127.0.0.1:7777`)にだけ送り、`--address` で別のサーバーを指したときは、コマンドラインに `--token` / `--token-file` が無い限り送りません
(401 になったときはエラーの `hint` が理由と対処を示します)。ループバック以外のホストへ平文の `http://` でトークンを送るときは、stderr に警告を 1 行出します。

### HTTPS と名前解決

HTTPS(TLS 終端のリバースプロキシの後ろのサーバー)に接続するには `cargo build --release --features tls` でビルドしてください。
既定のビルドと Docker イメージは平文の HTTP だけです(TLS を入れるとバイナリが約 1.4 MB 増えるため。静的リンクのビルドでも使えます)。
GitHub のリリースで配布する静的バイナリ([.github/workflows/release.yml](../.github/workflows/release.yml))は `--features tls` 付きでビルドしています。
`localhost` は名前解決せずにループバックアドレスへ接続します。それ以外のホスト名は OS の名前解決を使うので、
静的リンク版を NSS の無い環境(Docker イメージの中など)で使うときは IP アドレスか `localhost` を指定してください。

## Temporal CLI との対応

| Temporal CLI | chibitempo |
|---|---|
| `temporal server start-dev` | `chibitempo server start-dev` |
| `temporal workflow start --type T --task-queue Q --workflow-id ID --input '{...}'` | `chibitempo run start -w T -q Q --idempotency-key ID -i '{...}'`(`--id` でも可) |
| `temporal workflow execute ...` | `chibitempo run execute ...` |
| `temporal workflow describe -w ID` | `chibitempo run describe <run-id>` |
| `temporal workflow list --query '...'` | `chibitempo run list --status ... --workflow ... --queue ...`(`--status` は複数指定可。`--unfinished` / `--finished`) |
| `temporal workflow count` | `chibitempo run count [--by-workflow]` |
| `temporal workflow show -w ID --follow` | `chibitempo run show <run-id> --follow` |
| `temporal workflow result -w ID` | `chibitempo run result <run-id>` |
| `temporal workflow trace -w ID` | `chibitempo run trace <run-id>` |
| `temporal workflow signal -w ID --name N --input '{...}'` | `chibitempo run signal <run-id> --name N -i '{...}'` |
| `temporal workflow cancel` / `terminate` | `chibitempo run cancel`(即座に止まる。terminate に相当。`run terminate` でも可) |
| `temporal workflow reset` | `chibitempo run retry`(失敗したステップから再開) |
| `temporal workflow delete` | `chibitempo run delete` |
| `temporal workflow cancel --query '...' --yes`(バッチ) | `chibitempo run cancel --status ... --workflow ... --yes`(`retry` / `delete` も同様) |
| `temporal schedule create / update / describe / list / delete / toggle / trigger` | `chibitempo schedule ...`(同名。`upsert` と、toggle の代わりの `pause` / `unpause` もある。`--pause --reason` の理由は `paused_reason` に保存) |
| `temporal task-queue describe`(ポーラー) | `chibitempo worker list` |
| `temporal operator cluster health` | `chibitempo server status` |
| `temporal env set / get / list / delete` | `chibitempo env set / get / list / delete` |

名前空間はありません。Temporal の workflow ID は run ID(サーバーが採番)と冪等キーに分かれています。クエリ言語の代わりにフィルタのフラグを使います。

## MCP サーバー

`chibitempo mcp` は Model Context Protocol のサーバーを標準入出力で動かします(JSON-RPC 2.0、依存追加なし)。
ツールは CLI と同じ処理を使い、結果を `structuredContent`(API の JSON)で返します。`list_runs`, `get_run`, `start_run`(`wait` で完了まで待てる),
`wait_runs`, `cancel_run`, `retry_run`, `delete_run`, `send_signal`, `list_steps`, `list_events`, `list_schedules`, `get_schedule`,
`upsert_schedule`, `pause_schedule`, `resume_schedule`, `trigger_schedule`, `delete_schedule`, `list_workers`, `get_stats` があり、
それぞれ JSON Schema と `readOnlyHint` / `destructiveHint` / `idempotentHint` を持ちます。`--read-only` を付けると読み取り専用のツールだけを公開します。

```sh
claude mcp add chibitempo -- chibitempo mcp                     # Claude Code
claude mcp add chibitempo -e CHIBITEMPO_URL=http://127.0.0.1:7777 \
  -e CHIBITEMPO_AUTH_TOKEN_FILE="$HOME/.config/chibitempo/token" -- chibitempo mcp --read-only
```

`chibitempo` が PATH に無ければ、`--` の後にバイナリの絶対パスを書きます。
トークンファイルは Claude Code を動かすユーザーが読める必要があります。systemd で動かしているサーバーのトークン(`/etc/chibitempo/auth-token`)は
root しか読めないので、自分用にコピーしてください([運用ガイドの systemd](operations.md#systemd))。

他の MCP クライアントでは、stdio のサーバーとして `{"command": "chibitempo", "args": ["mcp"], "env": {"CHIBITEMPO_URL": "http://127.0.0.1:7777"}}` を登録してください。

- ツール呼び出しはそれぞれ別スレッドで動き、同時に 16 個までです。超えた分は順番待ちのキューに入り(最大 256 個。
  それも超えるとリトライ可能なエラー `busy`)、その間も `ping` やキャンセルにはすぐ応答します。
  `--command-timeout` / `CHIBITEMPO_COMMAND_TIMEOUT` はサーバーの寿命ではなく、呼び出しごとの制限時間として働きます。
- `notifications/cancelled` を受けると、キューで待っている呼び出しは実行されず、実行中の呼び出しはすぐに枠を空けます
  (送信済みの HTTP リクエストは中断できないため、その応答かタイムアウトまでバックグラウンドで続き、結果は捨てられます)。応答は送りません。
- 結果はコンテキストを節約するため、一覧・サマリー・`wait_runs`・`start_run` では run の入力と `error` 内のスタックトレースを省きます(`get_run` には含まれます)。
  ワーカーのいない pending の run には `hint` が付きます。`start_run` の待機が失敗しても結果には `run.id`・`created`・`wait_error` が入るので、
  同じ run を二重に起動せずに済みます。
- `list_runs` の `status` は状態の配列です(`["pending", "running", "suspended"]` で実行中のもの全部。文字列 1 つでも可)。
  `list_steps` の `status` も同様です(`["waiting", "retrying"]` で未確定のステップだけ)。
  `pause_schedule` は任意の `reason` を受け取り、スケジュールの `paused_reason` に保存します。
- 期間は CLI と同じ単位付きの文字列(`"500ms"`、`"30s"`、`"5m"`、`"1h30m"`、`"2d"`)です。
  数値は単位が推測になるので受け付けません(`60` をミリ秒とは解釈しません。`0` だけは可)。
  待機(`wait_runs`、`start_run` の `wait`)は 0 秒から 1 時間までで、`_meta.progressToken` を付けると `notifications/progress` を送ります。

JSON-RPC のメッセージの検証、バッチ、処理中の id の再利用、標準入力が閉じたときの終了手順などの細部は
`chibitempo guide` の [MCP](../src/cli/guide.md#mcp) と DESIGN.md の [MCP server](DESIGN.md#mcp-server) を参照してください。

## Claude Code のスキル

[skills/chibitempo/SKILL.md](../skills/chibitempo/SKILL.md) は、エージェントがいつ・どう CLI を使うか(安全な使い方、よく使う手順、終了コード)をまとめた
Claude Code のスキルです。バイナリにも埋め込んであるので、リポジトリが無くてもインストールできます。

```sh
mkdir -p ~/.claude/skills/chibitempo                                  # すべてのプロジェクトで使う
chibitempo guide --skill > ~/.claude/skills/chibitempo/SKILL.md
mkdir -p .claude/skills/chibitempo && cp skills/chibitempo/SKILL.md .claude/skills/chibitempo/   # 1 つのプロジェクトだけ
```
