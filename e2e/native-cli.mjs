// Each call starts a new native process, including retries after an interrupted reply.
import { execFile } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

export const nativeBinary = process.env.AGENT_MAIL_BIN ||
  fileURLToPath(new URL('../target/debug/agent-mail' + (process.platform === 'win32' ? '.exe' : ''), import.meta.url));
const exec = promisify(execFile);

export async function cli(args, env) {
  const { stdout } = await exec(nativeBinary, args, {
    env: { ...process.env, ...env },
    maxBuffer: 16 * 1024 * 1024,
  });
  return JSON.parse(stdout);
}
