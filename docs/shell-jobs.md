# シェルジョブ (chibitempo-shell)

← [README](../README.md)

TypeScript を書かなくても、SDK に同梱の `chibitempo-shell` コマンドで既存のシェルスクリプトを durable なジョブにできます。
各コマンドが 1 つのステップになり、完了したコマンドは記録され、失敗したコマンドは指数バックオフでリトライされ、
ワーカーが落ちても中断したステップから再開します(完了済みのコマンドは再実行しません)。cron スケジュール、キャンセル、
ダッシュボードでの確認もそのまま使えます。

このページは定義の例、動かし方、systemd での常駐の手順をまとめます。定義ファイルの全フィールドとコマンドのオプションは
SDK の README にあります([リファレンス](#リファレンス))。

## インストール

`chibitempo-shell` は npm パッケージ `chibitempo`(TypeScript SDK)に含まれるコマンドで、Node.js 22 以上で動きます。
SDK を入れたディレクトリでは `npx chibitempo-shell` で実行できます(SDK の入れ方は README の [クイックスタート](../README.md#2-ワークフローとワーカーを書く))。
サーバーの常駐用には `/opt/chibitempo-shell` に入れます([systemd で常駐させる](#systemd-で常駐させる))。

## ジョブを定義する

```json
{
  "jobs": [
    {
      "name": "nightly-backup",
      "timeout": "4h",
      "retry": { "maxAttempts": 4, "initialInterval": "1m" },
      "env": { "SOURCE": "/srv/app/data", "BACKUP_DIR": "/var/backups/app" },
      "schedules": [{ "cron": "30 3 * * *", "timezone": "Asia/Tokyo" }],
      "steps": [
        { "name": "archive", "timeout": "1h",
          "run": "tar -czf \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" -C \"$SOURCE\" ." },
        { "name": "upload", "retry": { "maxAttempts": 8 },
          "run": "rclone copy \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" offsite:backups" },
        { "name": "prune", "continueOnError": true,
          "run": ["find", "/var/backups/app", "-name", "data-*.tar.gz", "-mtime", "+14", "-delete"] }
      ]
    }
  ]
}
```

この例は `/srv/app/data`、`/var/backups/app` と rclone のリモート `offsite` があることを前提にしています。

## 動かす

SDK を入れたディレクトリで `npx chibitempo-shell` として実行します(systemd 用に入れた場合は `/opt/chibitempo-shell/node_modules/.bin/chibitempo-shell`)。

```sh
npx chibitempo-shell validate --config jobs.json                      # 定義ファイルを検証するだけ
npx chibitempo-shell --config jobs.json                               # ワーカーとして常駐(スケジュールも登録される)
npx chibitempo-shell start nightly-backup --config jobs.json --wait   # 別の端末で: 今すぐ実行して完了を待つ(終了コードが結果を表す)
```

## 動きの要点

- `run` が文字列なら `/bin/sh -c` で、配列ならシェルを通さずに実行します。コマンドは独立したプロセスグループで動き、
  キャンセル・タイムアウト・ワーカーの停止ではグループ全体に SIGTERM(猶予後に SIGKILL)が送られます。停止による中断は失敗として数えられず、
  run は中断したステップから再開します。この場合 run がサーバーに返却されるのはコマンドが終了した後なので、止めたコマンドと再開したステップが同時に動くことはありません。
  例外は、ワーカーのプロセスがリースより長く止まったとき(SIGSTOP やスワップ。同じキューに別のワーカーがいる場合)と、ワーカーが systemd の外で
  SIGKILL や OOM で落ちて、SIGTERM を無視するコマンドやグループの外に出たプロセスが残ったときで、同じステップが一時的に 2 か所で動くことがあります
  ([並走させたくないステップ](#並走させたくないステップ))。
  ワーカーの停止中は新しいステップを始めず、次のステップの手前で run を返却します。
- ワーカーが `kill -9` や OOM killer で突然死んだときも、コマンドのプロセスグループにいる小さな見張り(`chibitempo-guard`)が
  ワーカーとのパイプが閉じたことに気づき、グループに SIGTERM(`killGracePeriod` 後に SIGKILL)を送ります。run はリースが切れてから
  別のワーカーで再実行されるので、SIGTERM で終わるコマンドは再実行と並走しません(SIGTERM を無視するコマンドのために、`killGracePeriod` は
  `--lease` より短くしてください)。コマンドは Linux では `oom_score_adj` 500 で動くので、メモリ不足のときはワーカーより先に止められます。
- コマンドが終わると、グループに残ったプロセスも止められます。ステップより長く動かし続けるプロセスは、
  `setsid -f -w sh -c 'cmd </dev/null >/dev/null 2>&1 &' </dev/null >/dev/null 2>&1` のように切り離してください
  (`-w` が無いと、切り離す前にグループごと止められることがあります。詳しくは [コマンドの実行のされ方](../sdk/typescript/README.md#コマンドの実行のされ方))。
- 出力は 1 行ずつワーカーのログに流れ、各ステップの結果として終了コード・所要時間・stdout / stderr の末尾(`outputTailBytes`、既定 4 KiB)が記録されます
  (ダッシュボードの Run 詳細で見られます)。失敗は `ShellCommandFailed` エラー(終了コード・シグナル・出力の末尾付き)としてリトライされます。
  ログに流す行はステップごとに毎秒 100 行(一度に 1,000 行まで)、ワーカー全体で毎秒 250 行までで、超えた分は捨てて 5 秒ごとに
  `1234 lines suppressed (stdout)` と数だけを出します(`tar -v` のような大量の出力でワーカーのメモリが溢れないように)。
  ジョブやステップの `"logOutput": "stderr"` で stderr だけ、`false` で出さないようにもできます。記録される末尾はどの設定でも同じです。
- コマンドには `CHIBITEMPO_RUN_ID`、`CHIBITEMPO_STEP_KEY`、`CHIBITEMPO_ATTEMPT`、`CHIBITEMPO_RUN_ATTEMPT`、`CHIBITEMPO_IDEMPOTENCY_KEY` が渡されるので、
  2 回実行されても安全な(冪等な)スクリプトにできます(ステップは at-least-once です)。`CHIBITEMPO_ATTEMPT` は結果が記録された試行だけを数え、
  ワーカーのクラッシュで中断した試行は数えません。クラッシュ後の引き継ぎも数えるのは `CHIBITEMPO_RUN_ATTEMPT`(run がワーカーに渡された回数)です。
- 同じキューに複数のジョブがあるとき、`concurrency` を指定していないジョブは `--concurrency` − 1(最低 1)までしか同時に動かず、
  1 つのジョブに溜まった run が他のジョブを待たせません。`timeout` がジョブにもステップにも無いジョブは、止まったコマンドが枠を占有し続けるので起動時に警告します。
- run の入力(`start -e KEY=VALUE` など)で上書きできる環境変数は、ジョブの `inputEnv` に列挙したものだけです
  (`PATH` や `LD_PRELOAD` で固定のコマンドに任意の処理を実行させられないようにするため)。`inputEnv` を `{ "KEEP": "[1-9][0-9]{0,2}" }`
  のようなオブジェクトにすると値も正規表現で制限できます。入力の値はそのままコマンドに渡るので、必ず引用符で囲み、`$((...))` や `eval` には使わないでください。
- ステップから `chibitempo-shell start other-job` を呼ぶと、ワーカーと同じサーバー・トークンファイルで、同じ定義ファイルのジョブのキューとタイムアウトで
  run を開始できます(ワーカーが `CHIBITEMPO_URL` / `CHIBITEMPO_AUTH_TOKEN_FILE` / `CHIBITEMPO_SHELL_CONFIG` をコマンドに渡します)。
- TypeScript からは `import { defineShellWorkflow } from 'chibitempo/shell'` で同じことができます。

## 並走させたくないステップ

ステップは at-least-once で、上の例外では前の試行のコマンドがまだ動いているうちに同じステップが再開します。同じ出力先に書くコマンド
(`tar`、`rsync`、`pg_dump > file`)が並走すると、壊れた成果物のまま成功と記録されることがあります。ステップの先頭で `flock` のロックを取ると、
前の試行が残っていても、それが終わるのを待ってから始まります。

```sh
#!/bin/sh
# /usr/local/bin/archive.sh(jobs.json のステップの "run": "/usr/local/bin/archive.sh" から呼ぶ)
set -eu
# ステップ(run ID とステップ名)ごとのロック。前の試行のコマンドがまだ動いていれば、終わるまで待つ
exec 9>"${LOCK_DIR:-/tmp}/chibitempo-$(printf %s "$CHIBITEMPO_IDEMPOTENCY_KEY" | tr / _).lock"
flock 9
out="$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz"
[ -s "$out" ] && exit 0            # 前の試行が完成させていれば何もしない
tar -czf "$out.tmp" -C "$SOURCE" .
mv "$out.tmp" "$out"               # 完成したものだけが $out になる
```

- ロックは、ファイルディスクリプタ 9 を受け継いだプロセス(`tar` のような子プロセスも含む)がすべて終わるまで保持されます。
  ワーカーが落ちて孤児になったコマンドも、終わるまでロックを持ち続けます。
- ロックなしの `[ -s "$out" ] && exit 0` は、並走したコピー同士には効きません(どちらもまだ完成していないのを見て書き始めます)。
  ロックと組み合わせ、一時ファイルに書いてから `mv` してください。
- ロックファイルは、同じジョブを実行しうるすべてのワーカーから見える場所に置きます。systemd のユニットの `/tmp` はユニット専用
  (`PrivateTmp=yes`)なので、ワーカーが 1 つのユニットの中だけならそのままで構いません。別のユニットや手で起動したワーカーも同じキューを
  処理するなら、共有するディレクトリを `ReadWritePaths=` で許可して `LOCK_DIR` に指定してください。
- 外部 API には `$CHIBITEMPO_IDEMPOTENCY_KEY` を冪等キーとして渡してください。

## systemd で常駐させる

シェルジョブ(`chibitempo-shell`)用のユニットは [deploy/systemd/chibitempo-shell.service](../deploy/systemd/chibitempo-shell.service) です。
`/etc/chibitempo/jobs.json` のジョブを実行します。

```sh
sudo npm install --prefix /opt/chibitempo-shell chibitempo   # npm 公開前は chibitempo の代わりに npm pack で作った .tgz のパス
sudo install -D -m 0644 jobs.json /etc/chibitempo/jobs.json
/opt/chibitempo-shell/node_modules/.bin/chibitempo-shell validate --config /etc/chibitempo/jobs.json
sudo install -m 0644 deploy/systemd/chibitempo-shell.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now chibitempo-shell
```

トークンは `LoadCredential` + `CHIBITEMPO_AUTH_TOKEN_FILE` で渡し、停止時(`KillMode=mixed`)は新しいステップを始めず、実行中のコマンドを猶予付きで止め、
終了してから run をサーバーに返却します。コマンドは既定で一時的な UID(`DynamicUser`)で動き、`/tmp` と `/var/tmp` はユニット専用です。
状態ディレクトリ(`/var/lib/chibitempo-shell`)以外に書き込むジョブは、drop-in で `DynamicUser=no` と `User=backup` のような固定アカウントに切り替えてから、
そのアカウントが書き込めるディレクトリを `ReadWritePaths=` で、ホストの `/var/tmp` 以下は `BindPaths=` で、読むだけのディレクトリは `BindReadOnlyPaths=` で許可してください
(`ReadWritePaths=` は見え方を変えるだけで、ファイルの権限はそのまま適用されます)。`cp -a` や `rsync -a` によるグループの変更は許可されており、
サンドボックスで禁止されたシステムコールは SIGSYS で強制終了されず EPERM エラーになります。

```ini
# sudo systemctl edit chibitempo-shell
[Service]
DynamicUser=no
User=backup
ReadWritePaths=/var/backups/app
BindPaths=/var/tmp/app-scratch
BindReadOnlyPaths=/srv/app/data
```

- ユニットはサーバーと同じトークンファイル `/etc/chibitempo/auth-token` を読み込みます(無いと起動しません)。
  サーバーのユニットとトークンの作り方は [運用ガイドの systemd](operations.md#systemd) を参照してください。
- `jobs.json` を変更したら `sudo systemctl restart chibitempo-shell` で読み込み直します。実行中のステップはサーバーに返却され、新しいプロセスが続きから再開します。
- ワーカーが `SIGKILL` や OOM で落ちても、実行中のコマンドは見張りによって `killGracePeriod` 以内に止められます。
  ステップから `setsid` で切り離したプロセスのようにグループの外に出たものも含めて止まるのは、systemd で動かしたときです(ワーカーが落ちると、再起動の前に cgroup ごと止まります)。
  systemd の外(tmux、nohup)で動かすときも `kill -9` は使わず、Ctrl-C か `SIGTERM` で止めてください(2 回目で猶予を飛ばし、3 回目でコマンドを強制終了します)。
  `SIGKILL` で落ちたワーカーの run はサーバーに返却されず、リースが切れるまで再開しません。
- ユニットは、あるジョブのコマンドがメモリ不足で強制終了されても他のジョブを止めない設定(`OOMPolicy=continue`)と、CPU とディスクが
  混んでいるときの取り分を小さくする設定(`CPUWeight=20`、`IOWeight=20`)にしてあります(詳しくは [運用ガイドの noisy neighbor](operations.md#noisy-neighbor-対策))。

## リファレンス

定義ファイルの全フィールド、終了コード、セキュリティについては [sdk/typescript/README.md のシェルジョブの節](../sdk/typescript/README.md#シェルジョブ-chibitempo-shell)、
実践的な例(バックアップ・一時ファイルの掃除・ヘルスチェック)は [sdk/typescript/examples/jobs.json](../sdk/typescript/examples/jobs.json) を参照してください。

- [ジョブ定義ファイル](../sdk/typescript/README.md#ジョブ定義ファイル) — ジョブとステップの全フィールド
- [コマンドの実行のされ方](../sdk/typescript/README.md#コマンドの実行のされ方) — プロセスグループ、出力、コマンドに渡る環境変数
- [コマンドラインリファレンス](../sdk/typescript/README.md#コマンドラインリファレンス) — オプションと終了コード
- [セキュリティ](../sdk/typescript/README.md#セキュリティ) — `inputEnv` と値の制限、トークンの渡し方
