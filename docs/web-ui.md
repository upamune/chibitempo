# Dashboard

**English** · [日本語](web-ui.ja.md) · [Documentation](README.md)

Start the server and open <http://127.0.0.1:7777/> or <http://127.0.0.1:7777/ui>.
The dashboard ships in the server binary as one precompressed HTML file with an ETag. It loads no external resources.
To disable it, set `--no-ui` or `PULSE_NO_UI`. The [API reference](http://127.0.0.1:7777/docs) stays available.

## Find a run

**Runs** shows each change in state as it happens. The chart tracks completions per minute.
Filter by status, workflow, or queue to find an existing run. You can also start one here.

![Runs and their current states](images/dashboard-runs.png)

Select a run to see its steps in resolution order, by `Step.seq`. The map uses a moon for sleep,
radio waves for a signal wait, a circular arrow for retries, and a branch for a child run.
A train marks progress. **Lease expiries** counts consecutive lost leases without progress.
If the number keeps rising, [check whether the run crashes its worker](operations.md#runs-that-crash-workers).

Inspect the input, output, errors, children, and event history. You can send a signal, cancel, retry, or delete the run.

![Run details and step history](images/dashboard-run.png)

## Monitor workers and schedules

- **Workers** shows a heartbeat trace per worker. A flat line indicates a stopped worker.
- **Schedules** shows the time left until the next firing. You can pause, resume, edit, or trigger a schedule.
- **The mark** in the header beats faster as more runs start, jumps on completion, turns red on failure, and goes nearly flat when idle.

![States of the mark](images/pulse-states.png)

The layout adapts to phones and supports light and dark themes. Animations pause in hidden tabs.
Enable reduced motion in your operating system to turn them off.

## API token

If the server requires authentication, the dashboard asks for the token when the API returns HTTP 401.
The browser saves it in `localStorage` for this origin. Use the key button in the header to replace or remove it.
See [Server security](operations.md#security) before you expose the dashboard to a network.
