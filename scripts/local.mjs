// Initialize only local development files. Existing bindings and secrets belong to the operator.
import { copyFileSync, constants, writeFileSync } from 'node:fs';
import { randomBytes } from 'node:crypto';

function createOnce(write) {
  try { write(); } catch (error) { if (error.code !== 'EEXIST') throw error; }
}
createOnce(() => copyFileSync('wrangler.example.jsonc', 'wrangler.jsonc', constants.COPYFILE_EXCL));
createOnce(() => writeFileSync('.dev.vars', `SIGNING_SEED=${randomBytes(32).toString('base64url')}\n`, { flag: 'wx', mode: 0o600 }));
