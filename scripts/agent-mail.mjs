#!/usr/bin/env node
// Preserve existing npx/stdio configurations while running the native Rust CLI.
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const manifest = fileURLToPath(new URL('../crates/mail-cli/Cargo.toml', import.meta.url));
const child = spawn('cargo', ['run', '--quiet', '--release', '--locked', '--manifest-path', manifest, '--', ...process.argv.slice(2)], { stdio: 'inherit' });
child.on('error', error => {
  process.stderr.write(error.code === 'ENOENT' ? 'The Agent Mail npx launcher requires Rust and Cargo.\n' : error.message + '\n');
  process.exitCode = 1;
});
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => child.kill(signal));
child.on('exit', (code, signal) => { process.exitCode = code ?? (signal === 'SIGINT' ? 130 : 1); });
