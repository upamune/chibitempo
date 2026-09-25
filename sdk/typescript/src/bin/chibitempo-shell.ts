#!/usr/bin/env node
/**
 * `chibitempo-shell`: durable shell jobs from a JSON file.
 * See `chibitempo-shell --help` and the README.
 */
import { main } from '../internal/shell-cli.js';

const code = await main(process.argv.slice(2));
// Exit once the output is flushed, even if a handle were left open.
process.stdout.write('', () => process.stderr.write('', () => process.exit(code)));
