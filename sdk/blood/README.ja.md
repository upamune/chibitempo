# Blood SDK

[English](README.md) · **日本語** · [ドキュメント](../../docs/README.ja.md)

Blood アプリから HTTP 経由で chibitempo を利用できます。クライアントはジョブの起動と結果の取得を、ワーカーはワークフローの実行とステップごとの結果の保存を担当します。SDK は SQLite に依存せず、FFI の許可も不要です。

## サンプルを動かす

Blood 0.0.26 と[起動済みのサーバー](../../README.ja.md#手動で試す)を用意します。[サンプル](example/main.blood)の接続先は既定で `http://127.0.0.1:7777` です。別の開発用サーバーを使う場合は `CHIBITEMPO_URL` を設定し、認証が必要なら環境変数 `CHIBITEMPO_AUTH_TOKEN` にトークンを渡してください。

空のディレクトリに [package.blood](example/package.blood) と [main.blood](example/main.blood) をコピーし、次のコマンドを実行します。

```sh
blood pkg lock
blood check
blood build app.main -o ./welcome
./welcome
./welcome
```

1 回目は `Creating greeting` と表示し、サーバーに 2 秒のタイマーを登録して終了します。2 回目は同じジョブを再開し、保存済みの挨拶を使って `Hello, Ada!` と表示します。3 回目以降も同じ冪等キーで実行すれば、保存した結果が返ります。

## 既存のアプリに追加する

次の `deps` と `grants` をアプリの設定に追加します。ワークスペースを使う場合は `grants` を `workspace.blood` に書いてください。取得先は `sdk/blood` です。サーバーの `v0.1.1` タグには SDK が含まれていません。`blood pkg lock` が生成する `package.lock` をコミットし、取得したリビジョンを固定してください。特定のコミットを指定する場合は `branch: "main"` を `rev` とコミットハッシュの全文に置き換えます。

```blood
Package {
    name: "app"
    entry: "app.main"
    version: "0.1.0"
    deps: [
        Dep { name: "chibitempo", source: .Git { url: "https://github.com/upamune/chibitempo", branch: "main", path: "sdk/blood" }, caps: [.Clock, .Fs, .Net, .Process, .Random, .Scheduler] }
        Dep { name: "http", source: .Blood, caps: [.Clock, .Fs, .Net, .Process, .Random, .Scheduler] }
    ]
    grants: [
        Grant { via: ["http", "schedule"], caps: [.Clock] }
        Grant { via: ["http", "tls"], caps: [.Fs] }
        Grant { via: ["http", "tls.io"], caps: [.Fs, .Net] }
    ]
}
```

`http.Client` はアプリ側で提供します。サンプルではローカル開発用に HTTP を許可しています。リモート接続には HTTPS を使い、プライベート IP への接続は必要な場合だけ許可してください。Bearer トークンを使う場合はリダイレクトを追跡するレイヤーを追加しないでください。

## ワークフローを定義する

```blood
namespace app

@derive(std.Json)
struct Input { name: str }

@derive(std.Json)
struct Greeting { text: str }

fn welcome(mut ctx: chibitempo.Context) -> Greeting needs { http.Client, std.sys.Stdio } fails { chibitempo.Error } {
    let input: Input = ctx.input()?
    let greeting: Greeting = ctx.step("greet", { info =>
        std.sys.Stdio.eprintln("Creating greeting (${info.idempotency_key})")
        .Ok(Greeting { text: "Hello, ${input.name}!" })
    })?
    ctx.sleep("pause", 2000)?
    greeting
}
```

独自の型には `@derive(std.Json)` を付けます。入力、保存済みのステップ、最終結果をどの型に復元するかは、呼び出し元の型で決まります。同じジョブの中ではステップごとに異なるキーを使い、再開時も同じキーを使います。ステップの外にある処理は再開のたびに実行されることがあります。

外部サービスへの書き込みには `info.idempotency_key` を渡してください。書き込み後、結果の保存前にワーカーが停止すると同じ処理が再実行されます。その場合も `run_id:step_key` の値は変わりません。

## ワーカーを実行する

```blood
pub fn main() fails { chibitempo.Error, std.sys.IoError } {
    // Explicitly allow the local development server.
    let config = http.ClientFetchConfig { allow_http: true, allow_private_ips: true }
    provide { std.sys.Host, http.DnsLookup, http.ClientFetch(config) } {
        let url = std.sys.Env.var("CHIBITEMPO_URL") ?? "http://127.0.0.1:7777"
        let client = chibitempo.Client.new(url, std.sys.Env.var("CHIBITEMPO_AUTH_TOKEN"))?
        let options = chibitempo.Start { idempotency_key: .Some("welcome:ada") }
        let run = client.start("welcome", Input { name: "Ada" }, options)?
        let worker = chibitempo.Worker.new(client, "welcome")?
        if run.status != "completed" {
            let tick = worker.tick(5000, { mut ctx => try welcome(mut ctx) })?
            worker.shutdown()?
            if tick == .Suspended {
                std.sys.Stdio.write_out("Suspended. Run this program again to resume.\n")?
                return
            }
        }
        let output: Greeting = client.result(run.id, 5000)?
        std.sys.Stdio.write_out("${output.text}\n")?
    }
}
```

ワーカーは 1 種類のワークフローを 1 件ずつ処理します。`tick` は 1 回ポーリングして `Idle`、`Completed`、`Suspended`、`Failed` のいずれかを返します。常駐させる場合は停止条件を渡して `worker.run({ => stopping() }, { mut ctx => try welcome(mut ctx) })?` を呼びます。停止時にはワーカーの登録を自動的に解除します。自分で `tick` を繰り返す場合は、終了前に処理の合間で `worker.shutdown()` を呼びます。起動側とワーカー側で同じキューを指定してください。`ctx.sleep` と `ctx.wait_signal` には `?` を付け、ワーカーに待機を伝えます。

新しいステップを実行する直前に、ワーカーは処理権の有効期限を更新します。時間がかかる処理では、コールバック内で `info.heartbeat()?` を定期的に呼ぶか、`worker.lease_ms` を既定の 30 秒から処理時間に合わせて延ばしてください。バックグラウンドでの自動更新はありません。`LeaseLost` が返ったら処理を止めます。

## クライアントの操作

| 操作 | API |
|---|---|
| 起動・状態取得 | `client.start(workflow, input, options)?` と `client.get(id)?` |
| 完了を待つ | `client.wait(id, timeout_ms)?` は出力とエラーを JSON のまま保持する `Run` を返します |
| 結果を型に復元 | `let output: Greeting = client.result(id, 5000)?` |
| キャンセル・再試行 | `client.cancel(id)?` と `client.retry(id)?` |
| シグナルの送受信 | `client.signal(id, name, payload, idempotency_key)?` と `ctx.wait_signal(key, name)?` |
| スケジュールの作成・置き換え | `Schedule { id, workflow, cron, timezone }` を `client.put_schedule(config, input)?` に渡します |
| スケジュールの操作 | `get_schedule`、`pause_schedule`、`resume_schedule`、`trigger_schedule`、`delete_schedule` |

`Start` には `queue`、`idempotency_key`、`delay_ms`、`timeout_ms` を指定できます。結果待ちがタイムアウトしてもジョブは続きます。業務上の失敗を記録するには `Error.Workflow { message }` を返します。通信エラーと処理権の失効は呼び出し元に返ります。起動リクエストが届いたか不明な場合は、同じ冪等キーを使って再試行してください。

リポジトリのルートで `make blood-sdk-test` を実行すると、一時的な認証付きサーバーと Git 経由で SDK を取得した別アプリを使って検証できます。
