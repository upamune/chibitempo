# 運用ガイド

[English](operations.md) · **日本語** · [ドキュメント](README.ja.md)

> このページは公開版の説明です。比較ブランチでは新規 DB を使い、`backup` と `restore` は利用できません。[bsqlite 版の機能差と計測結果](bsqlite.ja.md)

サーバーを常駐させて運用するための設定、セキュリティ、systemd と Docker での動かし方、バックアップ、監視、データの保持をまとめます。

- [設定](#設定)
- [セキュリティ](#セキュリティ)
- [systemd](#systemd)
- [Docker](#docker)
- [クラッシュとリース](#クラッシュとリース)
- [noisy neighbor 対策](#noisy-neighbor-対策)
- [バックアップとリストア](#バックアップとリストア)
- [メトリクスとヘルスチェック](#メトリクスとヘルスチェック)
- [ディスクの空き容量](#ディスクの空き容量)
- [データの保持とアップグレード](#データの保持とアップグレード)

## 設定

`chibitempo serve` のすべてのフラグは環境変数でも指定できます(クライアントのコマンドの接続先と出力の設定は
[接続先とトークン](cli.ja.md#接続先とトークン)を参照してください)。

| フラグ | 環境変数 | 既定値 | 説明 |
|---|---|---|---|
| `--listen` | `CHIBITEMPO_LISTEN` | `127.0.0.1:7777` | 待ち受けアドレス |
| `--db` | `CHIBITEMPO_DB` | `chibitempo.db` | SQLite ファイル(無ければ作成) |
| `--auth-token` | `CHIBITEMPO_AUTH_TOKEN` | なし | API に Bearer トークンを要求する |
| `--auth-token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | なし | トークンをファイルから読む(systemd credential 向け) |
| `--insecure-no-auth` | `CHIBITEMPO_INSECURE_NO_AUTH` | | トークン無しでループバック以外のアドレスで待ち受けることを明示的に許可する |
| `--allowed-hosts` | `CHIBITEMPO_ALLOWED_HOSTS` | なし | トークン無しのとき、`localhost` 以外に受け付ける `Host` 名(カンマ区切り) |
| `--max-connections` | `CHIBITEMPO_MAX_CONNECTIONS` | `256` | 同時接続数の上限(ロングポーリング中の接続は 1 本あたり 1 スレッド、約 90 KiB。起動時に open file 上限を引き上げ、それに合わせて自動で下げる) |
| `--synchronous` | `CHIBITEMPO_SYNCHRONOUS` | `full` | `full` は電源断に耐える / `normal` は速い |
| `--cache-size-kib` | `CHIBITEMPO_CACHE_SIZE_KIB` | `4096` | SQLite のページキャッシュ(接続ごと) |
| `--mmap-size-mib` | `CHIBITEMPO_MMAP_SIZE_MIB` | `0` | SQLite の mmap サイズ |
| `--read-connections` | `CHIBITEMPO_READ_CONNECTIONS` | `2` | 読み取り専用接続の数 |
| `--threads` | `CHIBITEMPO_THREADS` | `2` | 互換性のために受け付けるだけで、使われない(スレッドは必要な数だけ自動で増減する) |
| `--lease-timeout` | `CHIBITEMPO_LEASE_TIMEOUT` | `30s` | ワーカーがリース期間を指定しない場合の既定値(TypeScript SDK は常に `leaseMs`(既定 30 秒)を指定する) |
| `--retention` | `CHIBITEMPO_RETENTION` | `30d` | 終了した run を削除するまでの期間(`0` で無期限) |
| `--max-body-bytes` | `CHIBITEMPO_MAX_BODY_BYTES` | `4194304` | リクエストボディの上限 |
| `--max-inflight-body-bytes` | `CHIBITEMPO_MAX_INFLIGHT_BODY_BYTES` | `33554432` | 受信・処理中のリクエストボディ全体のバイト予算(64 KiB 以上のボディが対象。空きを最大 10 秒待ち、なければ `503` と `Retry-After: 1`。`0` で無効) |
| `--body-deadline` | `CHIBITEMPO_BODY_DEADLINE` | `60s` | リクエストボディ全体を受け取り終えるまでの期限(超えると `408`。`0` で無効) |
| `--min-free-disk` | `CHIBITEMPO_MIN_FREE_DISK` | `256MiB` | DB のファイルシステムの空きがこれを下回ると新しい仕事を `507` で断る([ディスクの空き容量](#ディスクの空き容量)。`0` で無効) |
| `--max-history-bytes` | `CHIBITEMPO_MAX_HISTORY_BYTES` | `33554432` | 1 つの run のステップ履歴(結果・エラー)の合計サイズ上限 |
| `--max-lease-expiries` | `CHIBITEMPO_MAX_LEASE_EXPIRIES` | `5` | 進捗のないままリースが続けてこの回数切れた run を `LeaseExpiredRepeatedly` で失敗させる(`0` で失敗させない)。2 回目以降の再実行は 5 秒、10 秒、20 秒…(最大 5 分)遅らせる([ワーカーを落とす run](#ワーカーを落とす-run)) |
| `--no-lease-grace` | `CHIBITEMPO_NO_LEASE_GRACE` | | 起動時と、サーバーやマシンの停止・凍結から戻ったときのリースの猶予をやめる([サーバーの再起動とリース](#サーバーの再起動とリース)) |
| `--dispatch-order` | `CHIBITEMPO_DISPATCH_ORDER` | `fair` | 複数のワークフローの run を配る順番。`fair` は実行中の run が少ないワークフローから(同じワークフローの中は古い順)、`fifo` はワークフローを問わず古い順 |
| `--min-retry-delay` | `CHIBITEMPO_MIN_RETRY_DELAY` | `1s` | ステップのリトライ間隔の下限。ワーカーがこれより短い間隔を指定しても、この時間は空ける(`0` で下限なし) |
| `--no-ui` | `CHIBITEMPO_NO_UI` | | Web UI を無効にする |
| `--log-format` | `CHIBITEMPO_LOG_FORMAT` | `text` | `text` / `json` |
| `--log` | `CHIBITEMPO_LOG` | `info` | ログフィルタ(`RUST_LOG` より優先。不正な値は起動エラー) |

`--max-connections` の決め方(ワーカーの同時実行数との関係、ファイルディスクリプタの上限)は DESIGN.md の
[HTTP server](DESIGN.md#http-server) の「Connections and file descriptors」を参照してください。

大きなリクエストボディは、処理中にボディの 4〜6 倍のメモリを使います。`--max-inflight-body-bytes`(既定 32 MiB)は、
64 KiB 以上のボディを同時に抱える量をサーバー全体で制限し、4 MiB の `start_run` が一斉に届いてもメモリ上限 256 MiB の
環境で OOM kill されないようにします。heartbeat や poll のような小さなリクエストは待たされません。既定の 4 MiB のボディなら
同時に約 8 本までで、それ以上は空きを待ち、10 秒待っても空かなければ `503 unavailable`(`Retry-After: 1`)を返します
(リクエストは処理されていないので、再試行しても安全です。SDK のワーカーの呼び出しは自動で再試行されます)。
`--max-body-bytes` を上げる場合は、メモリ上限と合わせてこの値も見直してください。

## セキュリティ

- `127.0.0.1` 以外で待ち受けるには `--auth-token`(または `--auth-token-file`)が必要です。トークン無しで公開したい場合は
  `--insecure-no-auth` を明示する必要があります。
- トークン無しで動かしている間は、ブラウザ経由の攻撃を防ぐため、別オリジンからの状態変更リクエスト(`Sec-Fetch-Site` / `Origin` で判定)と、
  `localhost` / IP アドレス / `--allowed-hosts` 以外の `Host` ヘッダー(DNS リバインディング)を `403` で拒否します。
- HTTP サーバーにはヘッダー読み取り・アイドル・ボディ送信のタイムアウトと同時接続数の上限があります。
- `/docs` の API リファレンスは CDN から読み込むスクリプトをバージョン固定 + SRI ハッシュ付きで読み込み、専用の CSP で配信します。
- Web UI はトークンをブラウザの `localStorage` に保存します([Web UI の認証トークン](web-ui.ja.md#認証トークン))。
- シェルジョブで run の入力から受け付ける環境変数は `inputEnv` で制限します([シェルジョブのセキュリティ](../sdk/typescript/README.ja.md#セキュリティ))。

タイムアウトの値など HTTP サーバーの詳細は DESIGN.md の [HTTP server](DESIGN.md#http-server) にあります。

## systemd

[deploy/systemd/chibitempo.service](../deploy/systemd/chibitempo.service) は `DynamicUser`、`StateDirectory`、各種サンドボックス設定、
メモリ上限を入れたユニットです。

```sh
sudo install -m 0755 build/static/chibitempo /usr/local/bin/chibitempo
sudo install -d -m 0755 /etc/chibitempo
openssl rand -hex 32 | sudo install -m 0600 /dev/stdin /etc/chibitempo/auth-token
sudo install -m 0644 deploy/systemd/chibitempo.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now chibitempo
curl -H "Authorization: Bearer $(sudo cat /etc/chibitempo/auth-token)" http://127.0.0.1:7777/v1/stats
```

ユニットは既定で `/etc/chibitempo/auth-token` のトークンを `LoadCredential` で読み込み、API に Bearer トークンを要求します
(ファイルが無いとユニットは起動しません: status 243/CREDENTIALS)。トークン無しだと同じマシンのどのユーザー・プロセスからでも run を開始でき、
`chibitempo-shell` のジョブのコマンドも実行できてしまうためです。単一ユーザーのマシンでトークン無しで動かす場合は、ユニットの `LoadCredential=` と
`Environment=CHIBITEMPO_AUTH_TOKEN_FILE=` の 2 行を削除してください。ワーカー用ユニット(`chibitempo-worker@.service`, `chibitempo-shell.service`)も同じファイルを読み込みます。

トークンファイルは root しか読めないので、同じマシンの CLI や MCP サーバー(Claude Code など)から使うときは自分用にコピーし、
`--token-file` / `CHIBITEMPO_AUTH_TOKEN_FILE` で指定します([接続先とトークン](cli.ja.md#接続先とトークン))。

```sh
mkdir -p ~/.config/chibitempo
sudo install -o "$USER" -m 0600 /etc/chibitempo/auth-token ~/.config/chibitempo/token
CHIBITEMPO_AUTH_TOKEN_FILE=~/.config/chibitempo/token chibitempo server status
```

### TypeScript のワーカー

TypeScript のワーカーを systemd で動かすためのテンプレートは
[deploy/systemd/chibitempo-worker@.service](../deploy/systemd/chibitempo-worker@.service) です。
インスタンスごとに `/opt/<インスタンス名>` のプロジェクトを動かし、既定では JavaScript にコンパイルした `worker.js` を実行します。
[TypeScript の実行例](quickstart.ja.md#ワークフローとワーカーを書く)の `worker.ts` は、Node.js 22.18 以上なら drop-in で `ExecStart` を置き換えてそのまま動かせます。

```sh
sudo cp -r ../my-jobs /opt/jobs      # node_modules ごと。インスタンス名 jobs → /opt/jobs
sudo install -m 0644 deploy/systemd/chibitempo-worker@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl edit chibitempo-worker@jobs     # worker.ts をそのまま動かす場合: 下の drop-in を書く
sudo systemctl enable --now chibitempo-worker@jobs
```

```ini
# sudo systemctl edit chibitempo-worker@jobs
[Service]
ExecStart=
ExecStart=/usr/bin/env node worker.ts
```

`tsc` でコンパイルする場合、`./workflows.ts` のような `.ts` で終わる import は `rewriteRelativeImportExtensions`(TypeScript 5.7 以降)で `.js` に書き換えます。
ジョブが読み書きするディレクトリは drop-in の `ReadWritePaths=` / `BindReadOnlyPaths=` で許可してください(ユニットの先頭のコメントに例があります)。

### シェルジョブ

シェルジョブ(`chibitempo-shell`)用のユニット [deploy/systemd/chibitempo-shell.service](../deploy/systemd/chibitempo-shell.service) の
インストールとサンドボックスの調整は [シェルジョブの systemd の節](shell-jobs.ja.md#systemd-で常駐させる) を参照してください。

## Docker

公開イメージ(pull request 以外の `main` への push、`v*` タグ、手動実行で GHCR へ公開されます)。各公開には Asia/Tokyo の時刻と 7 文字の commit SHA を組み合わせたタグが付きます(例: `202609261014-164feea` は 2026-09-26 10:14 JST の `164feea`)。動く `:edge` と `sha-<完全な SHA>` は付きません。

```sh
docker pull ghcr.io/upamune/chibitempo:202609261014-164feea  # 公開時刻(JST)と短い SHA
docker pull ghcr.io/upamune/chibitempo:0.1.0                 # リリース(タグ v0.1.0)
```

手元でビルドする場合:

```sh
make docker   # または docker build -t chibitempo:dev .

docker run -d --name chibitempo --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -p 127.0.0.1:7777:7777 -v chibitempo:/data \
  -e CHIBITEMPO_AUTH_TOKEN=change-me chibitempo:dev   # 公開イメージなら ghcr.io/upamune/chibitempo:202609261014-164feea
```

Docker Compose 用の設定は [deploy/docker/compose.yaml](../deploy/docker/compose.yaml) にあります。イメージは `CHIBITEMPO_IMAGE` で公開タグ(時刻タグかリリース)を指定します。トークンは secret ファイルで渡し、
読み取り専用のルートファイルシステム、全 capability の削除、`no-new-privileges`、メモリと PID の上限を設定済みです。
エージェントに渡して立てる手順は [エージェント向けセットアップ (コピペ用)](agent-setup.ja.md) にあります。

イメージの中身は静的リンクされたバイナリ 1 つと、`/usr/share/doc/chibitempo/` のライセンス文書だけです: `LICENSE` と、バイナリに含まれる
ソフトウェアのライセンス表示 `THIRD_PARTY_LICENSES`。

| | |
|---|---|
| ベース | `scratch`(シェル、libc、パッケージマネージャー無し) |
| サイズ | 圧縮 約 3.4 MB / 展開 約 7 MB |
| メモリ | アイドル時 約 2 MiB(`docker stats`) |
| ユーザー | 非 root(UID/GID 65532)。書き込めるのは `/data` だけなので `--read-only` で動く |
| ヘルスチェック | `HEALTHCHECK`(`chibitempo healthcheck` が `/readyz` を確認) |
| 脆弱性スキャン | Trivy で設定の問題と秘密情報の混入を検査する。Blood のパッケージを知るスキャナはまだ無いので、バイナリの中身の脆弱性は検査できない(更新は Blood と SQLite のリリースを追う) |
| 再現性 | ビルド用イメージはダイジェスト、Blood はチェックサム、依存パッケージは `package.lock` のハッシュで固定 |

- バイナリは musl ではなく glibc の静的リンクです(musl より 3〜5 割ほど高いスループットが出ます)。AVX2 の無い CPU でも動くようにビルドしています。
- ロングポーリング中の接続は 1 本ごとに 1 スレッドを使うので、PID の上限(`--pids-limit`)は `--max-connections`(既定 256)より大きくしてください。
  足りないと、上限を超えた接続は順番を待つことになります(サーバーは動き続け、警告をログに出します)。
- コンテナ内では `0.0.0.0` で待ち受けるため、トークン(`CHIBITEMPO_AUTH_TOKEN` または `CHIBITEMPO_AUTH_TOKEN_FILE`)の指定が必須です。
  指定しないと起動を拒否します(意図的に認証無しで動かす場合は `CHIBITEMPO_INSECURE_NO_AUTH=true`)。
- バックアップ: `docker exec chibitempo chibitempo backup --db /data/chibitempo.db /data/backup.db`
- リストア(コンテナを止めてから): `docker run --rm -v chibitempo:/data ghcr.io/upamune/chibitempo:202609261014-164feea restore --db /data/chibitempo.db /data/backup.db`
  (ホストから持ち込むバックアップは、コンテナのユーザー(UID 65532)が読めるようにしてからボリュームに置いてください)
- SQLite の WAL は共有メモリとファイルロックを使うので、`/data` はローカルのボリュームにしてください(NFS / SMB は不可)。

### CI でのビルドと公開

[.github/workflows/docker.yml](../.github/workflows/docker.yml) は、イメージをビルドして次の順に処理します。

1. 起動テスト: 読み取り専用・capability 無しで起動して API を叩き、graceful stop の終了コードと、トークン無しでは起動を拒否することを確認
2. Trivy でスキャン: SARIF をワークフローの artifact (`trivy-sarif`) として残し、修正版のある HIGH / CRITICAL があれば失敗させる
3. pull request 以外(`main`、`v*` タグ、手動実行)では GHCR(`ghcr.io/<owner>/<repo>`)に push する。毎回 `YYYYMMDDHHmm-<短い SHA>`(Asia/Tokyo。例: `202609261014-164feea`)を付ける。`v*` の安定版では `1.2.3` と `1.2` に加え `latest` も付く。`:edge` と `sha-<完全な SHA>` は付けない。SBOM と SLSA provenance 付き
4. cosign によるキーレス署名と、GitHub の artifact attestation

公開されたイメージは次のように検証できます。

```sh
cosign verify ghcr.io/upamune/chibitempo:202609261014-164feea \
  --certificate-identity-regexp 'https://github.com/upamune/chibitempo/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
gh attestation verify oci://ghcr.io/upamune/chibitempo:202609261014-164feea --owner upamune
```

ベースイメージのダイジェスト、Actions のコミット SHA、npm パッケージは
[.github/dependabot.yml](../.github/dependabot.yml) で自動更新されます。新しいリリースは 7 日の待機期間の後に提案され、セキュリティ更新はすぐに作られます。
Blood と同梱の `bsqlite` は Dependabot の対象外なので、手で更新します([開発](development.ja.md#フォーマッタとリンタ))。

## クラッシュとリース

ワーカーやサーバーが落ちたときの動きと、運用上の注意です(保証の定義は[仕組みと概念](concepts.ja.md#保証とセマンティクス)にあります)。

- **ワーカーは systemd で動かす。** `chibitempo-shell` と TypeScript のワーカーは、同梱のユニット(`KillMode=mixed`)で常駐させてください。
  ワーカーが `SIGKILL` や OOM で落ちても、残ったコマンドや子プロセスは再起動の前に cgroup ごと止められるので、再開したステップと並走しません。
  systemd の外でも、`chibitempo-shell`(と `runShellCommand`)のコマンドはプロセスグループ内の見張りが `killGracePeriod` 以内に止めますが、
  グループの外に出たプロセス(`setsid` で切り離したもの)や、ステップが `child_process` で直接起動した子プロセスは残ります。
  tmux や nohup で動かすときは `kill -9` を使わず、Ctrl-C か `SIGTERM` で止めてください(`chibitempo-shell` は 2 回目で猶予を飛ばし、3 回目でコマンドを強制終了します)。
  端末や tmux のセッションを閉じたときの `SIGHUP` でも、Worker は同じように正常に停止します。
- **引き継ぎまでの時間。** 落ちたワーカーの run は、最後の heartbeat からリース期間の 2/3〜1 倍(既定の 30 秒なら 20〜30 秒)で別のワーカー
  (または再起動したワーカー)に渡り、中断したステップを最初から実行し直します。完了済みのステップは再実行しません。
  リース期間は SDK の `leaseMs`、`chibitempo-shell` の `--lease` です。短くすると引き継ぎは速くなりますが、スワップやプロセスの凍結
  (heartbeat スレッドを使わない Worker では GC や重い同期処理も)で誤ってリースを失いやすくなるので、20 秒より短くしないでください。
  戻ってこないワーカーの run をすぐに引き継がせるには、`chibitempo run describe <run-id>` で `worker_id` を確かめて
  `chibitempo worker deregister <worker-id>` を実行します(約 1 秒で別のワーカーが続きから再開します)。
- **ワーカーを落とすワークフローには run のタイムアウトを。** 大量のメモリを使う、ネイティブモジュールで落ちる、`process.exit` を呼ぶといった
  ワークフローは、引き継がれるたびにワーカーを落とし、同じワーカーの他の run も巻き添えにします。ステップの `maxAttempts` はクラッシュで
  中断した試行を数えないので、これでは止まりません。サーバーは進捗のないままリースが続けて切れた run の再実行を遅らせ、5 回目で
  `LeaseExpiredRepeatedly` として失敗させます([ワーカーを落とす run](#ワーカーを落とす-run))。それより早く止めたいときは run の `timeout`
  (`chibitempo run start --timeout`、`defineWorkflow({ timeout })`、ジョブ定義の `timeout`)を付けておくと、その時間で `RunTimedOut` になります。
  引き継がれた回数はステップの中で `StepContext.runAttempt` / `$CHIBITEMPO_RUN_ATTEMPT` として見られます(`attempt` / `$CHIBITEMPO_ATTEMPT` は
  クラッシュで中断した試行を数えません)。
- **副作用は at-least-once。** 外部 API には `StepContext.idempotencyKey` / `$CHIBITEMPO_IDEMPOTENCY_KEY` を渡し、ファイルは一時ファイルに
  書いてから `mv` してください。ワーカーがリースより長く止まったときなどは同じステップが一時的に並走しうるので、並走させたくない
  シェルステップは `flock` で直列化します([例](shell-jobs.ja.md#並走させたくないステップ))。
- **サーバーの再起動。** `systemctl restart chibitempo`(数秒)は透過で、実行中のステップはそのまま続きます。起動時には実行中の run の
  リースを 1 リース期間延ばしてから回収するので、長く止めても、ワーカーがその間に再接続すればステップはやり直しになりません
  ([サーバーの再起動とリース](#サーバーの再起動とリース))。
- **ディスクと時計。** `--synchronous` は既定の `full` のままにし(成功を返した操作は電源断でも残ります)、DB を NFS などの
  ネットワークファイルシステムに置かないでください。リース・sleep・スケジュール・タイムアウトは壁時計を使います。RTC のないマシン
  (Raspberry Pi など)では `sudo systemctl enable systemd-time-wait-sync` で、時計が合ってからサーバーが起動するようにしてください
  (`chibitempo.service` は `time-sync.target` の後に起動します)。

## noisy neighbor 対策

同じマシンのジョブ同士や、ほかのプロセスとの資源の取り合いを抑える方法です。

- **一括投入・backfill・長いジョブを分ける。** サーバーは既定で、実行中の run が少ないワークフローから配ります(`--dispatch-order fair`)。
  あるワークフローの run を大量に投入しても、他のワークフローの run がその後ろに並ぶことはありませんが、Worker の実行枠(`concurrency`)を
  長い run が埋めると、他のワークフローは枠が空くまで待ちます。`defineWorkflow({ concurrency })`(`chibitempo-shell` ではジョブの `concurrency`)で
  同時実行数を抑えるか、別のキュー・別の Worker に分けてください。SDK は、複数のワークフローを持つ Worker でどれにも `concurrency` が無いと
  起動時に警告します。`chibitempo-shell` は、同じキューに複数のジョブがあると、`concurrency` の無いジョブを `--concurrency` − 1 までにします。
- **すべてのワークフローとシェルジョブにタイムアウトを。** 止まったまま進まない run や終わらないコマンドは、heartbeat がリースを延長し続けるので
  回収されず、ワーカーのスロットを占有し続けます。run の `timeout` とステップの `timeout` を付けてください。`defineWorkflow({ timeout })` は、
  CLI や Web UI から `timeout` なしで起動した run にも効きます(Worker がポーリングで送り、サーバーが run を渡すときに付けます)。
  `chibitempo-shell` はタイムアウトの無いジョブを起動時に警告し、SDK はステップの外で `ctx` 以外の Promise を 60 秒以上待っているワークフローを警告します。
- **重い同期処理はイベントループの外で。** 数秒以上 CPU を使う同期処理(zlib の `*Sync`、巨大な JSON、画像処理)は `worker_threads` か
  子プロセスで動かし、重いワークフローは専用の `chibitempo-worker@` インスタンスに分けてください。heartbeat は既定で専用のスレッドから
  送るので、イベントループを止めてもリースは失いませんが(`maxEventLoopBlockMs`、既定 5 分まで)、止めている間は同じ Worker の
  すべての run が止まります。止まった時間が `leaseMs` の 1/3 を超えると、Worker がワークフロー名を付けて警告をログに出します。
- **リトライの間隔。** `maxAttempts: Infinity` と短い間隔を組み合わせないでください。失敗し続ける run がリトライし続けてサーバーの CPU と
  ディスクを使い、終わらないので保持期間でも消えません。サーバーはリトライの間隔を最短 1 秒にし(`--min-retry-delay`)、SDK はこの組み合わせを
  `CHIBITEMPO_RETRY_STORM` の警告で知らせます。
- **大量に出力するコマンド。** `chibitempo-shell` がワーカーのログに流すコマンドの出力は、ステップごとに毎秒 100 行、ワーカー全体で毎秒 250 行までに
  抑えます(超えた分は数だけを出します)。ログが要らないジョブは `"logOutput": false`(または `"stderr"`)にしてください。
- **メモリ。** コマンドは `oom_score_adj` 500 で動くので、メモリが足りなくなるとワーカーやサーバーより先に止められます。サーバーは大きな
  リクエストボディを合わせて `--max-inflight-body-bytes`(既定 32 MiB)までしか同時に受け付けず、残りは待たせます。
- **ディスク。** DB はバックアップ先とは別のファイルシステムに置いてください。SD カードや HDD、バックアップと共有するディスクで、
  隣の IO のために commit が遅くなるときは `--synchronous normal` も選べます(fsync の待ちが減る代わりに、電源断で直近のコミットが
  巻き戻ることがあります。プロセスのクラッシュでは失われません)。隣のプロセスがディスクを埋めかけると、サーバーは新しい仕事を断り、
  実行中の run を終わらせるための空きを残します([ディスクの空き容量](#ディスクの空き容量))。

同梱の systemd ユニットは次の資源設定をしています。

| ユニット | 設定 | 効果 |
|---|---|---|
| `chibitempo.service` | `CPUWeight=200`、`IOWeight=200`、`MemoryLow=64M` | CPU とディスクが混んでいるとき、通常のサービス(100)の 2 倍を受け取る。メモリが逼迫しても作業領域を回収されにくい |
| `chibitempo-shell.service` | `CPUWeight=20`、`IOWeight=20`、`OOMPolicy=continue`、`MemoryMax=1G`、`TasksMax=512` | ジョブの取り分を小さくする。1 つのコマンドがメモリ不足で強制終了されても、ユニット全体(他のジョブ)を止めない |
| `chibitempo-worker@.service` | `OOMPolicy=continue`、`MemoryMax=512M`、`TasksMax=256` | 同上(強制終了されたのがワーカー自身なら再起動し、run は引き継がれる) |

- `Nice=` と `IOSchedulingPriority=` はユニットの中での順位付けにしか効きません(コマンドは独立したセッションで動き、autogroup のあるカーネルでは
  セッションごとに CPU が配分されるため)。ホスト全体での配分は `CPUWeight` / `IOWeight` が決めます。`CPUWeight` を設定すると
  `system.slice` の cpu コントローラが有効になり、ホスト全体の CPU 配分が weight に従うようになります。
- `IOWeight` が効くのは、ディスクの I/O スケジューラが BFQ(`cat /sys/block/<デバイス>/queue/scheduler`)のときか、io.cost が有効なときだけです。
  `none` や `mq-deadline` のディスクでサーバーの IO の遅れを抑えたいときは、drop-in で `IODeviceLatencyTargetSec=` を設定できます
  (目標値はデバイスに合わせます。速い SSD なら数 ms、SD カードや HDD なら数十 ms)。

```ini
# sudo systemctl edit chibitempo
[Service]
IODeviceLatencyTargetSec=/dev/mmcblk0 50ms
```

## バックアップとリストア

```sh
# サーバーを止めずに一貫したスナップショットを取る(VACUUM INTO)
# systemd のユニットの DB(DynamicUser の StateDirectory)は root しか読めないので sudo で実行する
sudo install -d -m 0700 /backup
sudo chibitempo backup --db /var/lib/chibitempo/chibitempo.db /backup/chibitempo-$(date +%F).db

# リストア(サーバーを止めてから)
sudo systemctl stop chibitempo
sudo chibitempo restore --db /var/lib/chibitempo/chibitempo.db /backup/chibitempo-2026-09-25.db
sudo systemctl start chibitempo
```

ファイルを手でコピーして戻さないでください。古い `-wal` ファイルが残っていると、SQLite がそれを復元したファイルに適用して壊してしまいます。
`chibitempo restore` はバックアップを検査し(`integrity_check`、スキーマのバージョン)、`-wal` / `-shm` を片付け、元の DB を `<db>.pre-restore` として残し、
元のファイルの所有者とパーミッションを引き継いでアトミックに置き換えます。サーバーは DB ファイルをロックするので、
動作中のサーバーに対するリストアや、同じ DB での 2 つ目のサーバーの起動は拒否されます。
また、`<db>.pre-restore` が既に残っている場合(前回のリストアで退避した元データを守るため)、`<db>` がシンボリックリンクの場合、
他のプロセスが DB を開いていてチェックポイントできない場合も、何も変更せずに中断します。バックアップファイルは所有者だけが読めるモード(0600)で作成されます。

手順の詳細は DESIGN.md の [§4.8](DESIGN.md#48-database-ownership-backup-and-restore) を参照してください。

## メトリクスとヘルスチェック

- `GET /metrics`(Prometheus 形式): `chibitempo_runs{status}`, `chibitempo_runs_created_total`, `chibitempo_runs_finished_total{status}`,
  `chibitempo_steps_completed_total`, `chibitempo_steps_retried_total`, `chibitempo_leases_expired_total`,
  `chibitempo_schedule_fires_total`, `chibitempo_db_write_batches_total`, `chibitempo_db_write_jobs_total`,
  `chibitempo_db_size_bytes`, `chibitempo_wal_size_bytes`, `chibitempo_disk_free_bytes`(DB のファイルシステムの空き。10 秒ごとに測定),
  `process_resident_memory_bytes` など
- `GET /healthz`(プロセスが生きている)、`GET /readyz`(DB に問い合わせられる)、`chibitempo healthcheck`(コンテナ用)、
  `chibitempo server status`(準備状態に加えて、トークンが通るか、バージョン、run の件数)
- ディスクの空きが `--min-free-disk` を下回っている間も `/readyz` は `200` のままで、本文が `ok` ではなく
  `degraded: <理由>` になります(heartbeat や空きを作る操作は受け付け続けるので、ヘルスチェックやリバースプロキシが
  サーバーを外さないようにするためです)。`chibitempo server status` は `degraded` に理由を出します。

## ディスクの空き容量

SQLite は、heartbeat やステップの完了、キャンセル、保持期間による削除など、仕事を終わらせたり減らしたりする書き込みにも空き容量を使います。
ディスクが満杯になるとそれらもすべて失敗するので、サーバーは DB のファイルシステムの空き(一般ユーザーが使える分)を 10 秒ごとに測り、
`--min-free-disk`(既定 256 MiB)を下回っている間は新しい仕事だけを `507 insufficient_storage`(`Retry-After: 10`)で断ります。

- 断る操作: run の開始、シグナルの送信、スケジュールの手動実行(`trigger`)。スケジュールの自動発火も止まり、
  空きが戻ったら、キャッチアップ期間内の最新の 1 回だけが発火します(サーバー停止中と同じ扱い)。
- 受け付け続ける操作: poll、heartbeat、ステップと run の完了・失敗、release、キャンセル、retry、削除、ワーカーの deregister、
  スケジュールの作成・置き換え・一時停止・再開・削除、保持期間による削除。スケジュールの作成・置き換えを受け付けるのは、
  ワーカーが起動時に poll より先にスケジュールを登録するためです(断ると、再起動したワーカーが run を片付けられなくなります)。
- 状態が変わるとログ(警告 / 情報)に出ます。監視には `chibitempo_disk_free_bytes` を使えます。

空きを作るには、不要な run を `chibitempo run delete --status completed --yes` などで消すか、`--retention` を短くするか、
隣のプロセスが使っている領域を片付けます。空きが戻れば、次の測定(最大 10 秒後)から自動で受け付けを再開します。

## データの保持とアップグレード

- 終了した run は `--retention`(既定 30 日)を過ぎると、ステップや履歴と一緒に自動で削除され、空き領域は徐々に OS に返されます。
- スキーマは `PRAGMA user_version` で管理され、新しいバージョンのバイナリは起動時に自動でマイグレーションします。
  新しいスキーマの DB を古いバイナリで開こうとすると起動を拒否します。

### サーバーの再起動とリース

サーバーは起動すると、最初にリースを回収する前に、実行中の run のリースを「今 + その run のリース期間」(SDK の `leaseMs`、既定 30 秒)まで延ばします。
止まっていた間にリースの期限が過ぎていても、生きているワーカーは heartbeat を再送して 1 リース期間のうちに再接続し、実行中のステップをそのまま続けられます。
アップグレードなどで 20 秒以上止めても、ワーカーが再接続できれば、数時間かかるジョブのステップが最初からやり直しになることはありません。
本当に落ちていたワーカーの run は、それより 1 リース期間遅れて別のワーカーに渡されます。

サーバーのプロセスやマシン全体が一時停止・凍結していた場合(SIGSTOP、VM の一時停止、スワップ、時計が前に跳んだとき)も同じです。
サーバーは 1 秒ごとに時計を確かめていて、予定より 1 秒以上遅れて動いたときは、リースを回収する前に同じように延ばし、警告をログに出します。
そのため、約 2 秒より長い停止は、リースの期限との前後関係によらず検出されます(以前は、リースの期限を 5 秒以上過ぎるまで
止まっていないと検出されず、たとえば 3 秒のリースで 7 秒、既定の 30 秒のリースで 30 秒の停止でも、実行中のステップがやり直しになっていました)。
リースを厳密に回収する以前の動きに戻すには `--no-lease-grace` を付けます。

### ワーカーを落とす run

ワーカーのプロセスごと落とす run(メモリを使い切る、ネイティブモジュールがクラッシュする、`process.exit` を呼ぶなど)は、
リースが切れるたびに別のワーカーに渡され、そのワーカーもまた落とします。ステップが失敗を記録する前にプロセスが死ぬので、
ステップのリトライ上限も効きません。そこでサーバーは、進捗(ステップの記録、suspend、返却、完了。heartbeat は含みません)のないまま
リースが切れた回数を run ごとに数えます(Run の `lease_expiries`、`run.lease_expired` イベントの `consecutive`)。

- 1 回目はすぐに再実行します(普通のクラッシュからの復旧)。
- 2 回目以降は、5 秒、10 秒、20 秒、40 秒…(最大 5 分)待ってから再実行します。
- `--max-lease-expiries`(既定 5)回目で、run を `LeaseExpiredRepeatedly` エラーで失敗させます。子 run はキャンセルされ、親には失敗として伝わります。
  `chibitempo run retry` で再開すると、数え直します。

同じワーカーのプロセスで同時に動いていて、その間に何も記録できなかった run も、落ちるたびに同じように数えられます(どの run が
プロセスを落としたかはサーバーには分からないため)。ただし、続けて 2 回切れた run(`--max-lease-expiries 2` なら 1 回)は「容疑者」として扱い、
1 つのワーカーには容疑者を一度に 1 つしか渡しません(進捗を記録するか、リースが終わるまで。容疑者でない run は今までどおり一緒に渡します)。
そのため、最初の 2 回のクラッシュに巻き込まれた run も、その後は毒の run とは別のワーカープロセスで動いて進捗を記録し、数え直しになります。
上限に達して失敗するのは、プロセスを落とし続けている run だけです。1 回目は容疑者にしないので、普通のクラッシュや電源断の後は、
今までどおりすべての run がすぐに並行して再開します。クラッシュが続いている間は、容疑者の run が 1 つずつ実行されるので、再開が遅くなることがあります。
それでも危ないワークフローは専用のワーカー(`chibitempo-worker@` のユニット)に分けてください。
失敗させずに待つだけにするには `--max-lease-expiries 0` にします。
