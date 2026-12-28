# Blood SDK

**English** · [日本語](README.ja.md) · [Documentation](../../docs/README.md)

Use chibitempo from a Blood application over HTTP. A client starts a run and reads its result. A worker executes a workflow and saves each step on the server. The SDK has no SQLite dependency and needs no FFI grant.

## Run the example

Use Blood 0.0.23 and a [running server](../../README.md#manual-quickstart). The [example](example/main.blood) defaults to `http://127.0.0.1:7777`. For a different server, set `CHIBITEMPO_URL` and supply `CHIBITEMPO_AUTH_TOKEN` through your environment if required. Use an isolated development server for this example.

Copy [package.blood](example/package.blood) and [main.blood](example/main.blood) into an empty directory. Run the following commands there.

```sh
blood pkg lock
blood check
blood build app.main -o ./welcome
./welcome
./welcome
```

The first process prints `Creating greeting` and exits after the server records a two-second timer. The second process resumes the same run and prints `Hello, Ada!`. It skips the greeting step. Subsequent invocations with the same idempotency key return the stored result.

## Add the SDK to an application

Merge the dependencies and grants below into your manifest. In a workspace, put grants in `workspace.blood`. The source path is `sdk/blood`. The server tag `v0.1.1` predates the SDK. Commit the generated `package.lock` to pin the resolved Git revision. To select a specific commit directly, replace `branch: "main"` with `rev` and a full commit hash.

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

The application supplies `http.Client`. The example allows local HTTP for development. For remote servers use HTTPS. Only enable private addresses when needed and avoid a redirects layer with a bearer token.

## Define a workflow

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

Use `@derive(std.Json)` for custom payloads. The type at each call site determines how input, saved steps and the final result are decoded. Keep step keys unique within a run and stable on replay. Effects outside a step can repeat on every restart.

For an external write, send `info.idempotency_key` to the destination. A worker can stop after the write but before the server saves its result. The next attempt receives the same `run_id:step_key`.

## Run a worker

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

A worker handles one workflow and one run at a time. Each `tick` polls once and returns `Idle`, `Completed`, `Suspended` or `Failed`. For a service use `worker.run({ => stopping() }, { mut ctx => try welcome(mut ctx) })?` with your own stop predicate. It polls until stopped and deregisters automatically. If you drive the loop yourself, call `worker.shutdown()` between ticks when exiting. Use the same queue on the client and worker. Propagate `ctx.sleep` and `ctx.wait_signal` with `?` so the worker can suspend the run.

A new step checks its lease before invoking the callback. For long operations, call `info.heartbeat()?` periodically within the action, or increase `worker.lease_ms` from the 30-second default to cover the operation. There is no background heartbeat. Stop work on `LeaseLost`.

## Client operations

| Operation | API |
|---|---|
| Start and inspect | `client.start(workflow, input, options)?` and `client.get(id)?` |
| Wait for a terminal run | `client.wait(id, timeout_ms)?` returns a `Run` including the raw JSON output and error |
| Decode the result | `let output: Greeting = client.result(id, 5000)?` |
| Cancel or retry | `client.cancel(id)?` and `client.retry(id)?` |
| Send a signal | `client.signal(id, name, payload, idempotency_key)?` and `ctx.wait_signal(key, name)?` |
| Create or replace a schedule | `client.put_schedule(config, input)?` with `Schedule { id, workflow, cron, timezone }` |
| Manage a schedule | `get_schedule`, `pause_schedule`, `resume_schedule`, `trigger_schedule` and `delete_schedule` |

`Start` accepts `queue`, `idempotency_key`, `delay_ms` and `timeout_ms`. A client wait timeout does not cancel the run. Return `Error.Workflow { message }` to record an application failure. Network failures and lease loss propagate to the caller. After an uncertain start, retry with the same idempotency key.

Run `make blood-sdk-test` from the repository root to check a separate Git consumer against a temporary authenticated server.
