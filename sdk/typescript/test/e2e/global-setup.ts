import { SERVER_BIN, serverAvailable } from './harness.js';

/** Explains up front why the end-to-end suites are skipped when there is no server binary. */
export default function setup(): void {
  if (!serverAvailable) {
    process.stderr.write(
      `\n[e2e] SKIPPING end-to-end tests: server binary not found at ${SERVER_BIN}\n` +
        '[e2e] run `cargo build` in the repository root or set CHIBITEMPO_BIN\n\n',
    );
  }
}
