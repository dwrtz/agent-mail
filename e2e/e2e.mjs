import { b64url, multikeyEncode, randomBytes } from "./oracle.mjs";
import { spawn, execFileSync } from "node:child_process";
import { existsSync, rmSync, mkdirSync, writeFileSync } from "node:fs";
import { ed25519 } from "@noble/curves/ed25519.js";
import { Account, Probe, waitFor } from "./lib.mjs";
import { runSuite } from "./suite.mjs";
import { runAgentSuite } from "./agents.mjs";
import { runUi } from "./ui.mjs";
import { nativeBinary } from "./native-cli.mjs";
// Two independently persisted Rust Workers, using distinct synthetic instance keys.
const A_URL = "http://localhost:8787", B_URL = "http://localhost:8788";
const procs = [];
function start(port, dir, vars) {
  execFileSync("npx", ["--no-install", "wrangler", "d1", "migrations", "apply", "DB", "--config", "wrangler.example.jsonc", "--local", "--persist-to", dir], { stdio: "inherit" });
  const args = ["--no-install","wrangler", "dev", "--config","wrangler.example.jsonc", "--port", String(port), "--persist-to", dir, "--inspector-port", String(port + 1e3), "--show-interactive-dev-session=false"];
  for (const [k, v] of Object.entries({ ...vars, SIGNING_SEED: b64url(randomBytes(32)) })) args.push("--var", `${k}:${v}`);
  const p = spawn("npx", args, { stdio: ["ignore", "pipe", "pipe"], detached: true, env: { ...process.env, WRANGLER_SEND_METRICS: "false" } });
  let out = "";
  p.stdout.on("data", (d) => {
    out = (out + d).slice(-12000);
  });
  p.stderr.on("data", (d) => {
    out = (out + d).slice(-12000);
  });
  procs.push(p);
  return () => out;
}
const stop = () => {
  for (const p of procs) {
    try {
      if (p.pid) process.kill(-p.pid, "SIGTERM");
    } catch {
    }
  }
};
process.on("exit", stop);
process.on("SIGINT", () => {
  stop();
  process.exit(1);
});
async function main() {
  if (!existsSync("crates/mail-worker/build/index.js") || !existsSync(nativeBinary)) {
    throw new Error("Build the Rust Worker and native CLI with npm run build and npm run build:cli before running the suite.");
  }
  rmSync(".e2e/a", { recursive: true, force: true });
  rmSync(".e2e/b", { recursive: true, force: true });
  mkdirSync(".e2e", { recursive: true });
  const probeKey = randomBytes(32);
  const logA = start(8787, ".e2e/a", { SITE_URL: A_URL, ALLOW_HTTP_LOCALHOST: "1" });
  const logB = start(8788, ".e2e/b", { SITE_URL: B_URL, ALLOW_HTTP_LOCALHOST: "1", ALLOW_SERVER_KEYS: "1", TEST_ROUTES: "1", TEST_PROBE_KEY: multikeyEncode("ed25519", ed25519.getPublicKey(probeKey)) });
  try {
    await Promise.all([A_URL, B_URL].map(u => waitFor(`${u} up`, async () => (await fetch(`${u}/api/config`)).ok, 90000)));
  } catch (error) {
    console.error(logA().slice(-3000), logB().slice(-3000));
    throw error;
  }
  const A = new Account(A_URL), B = new Account(B_URL), C = new Account(B_URL);
  await A.signup("alice@example.com", "correct horse battery", "alice", "Alice");
  await B.signup("bob@example.com", "correct horse battery", "bob", "Bob");
  await C.signup("carol@example.com", "correct horse battery", "carol", "Carol");
  for (const x of [A, B, C]) await x.setupKey();
  const ctx = { A, B, C, probe: new Probe(B_URL, probeKey), sinkBase: B_URL, log: (s) => console.log(s) };
  const results = await runSuite(ctx);
  results.push(...await runAgentSuite(ctx));
  try {
    const D = new Account(B_URL);
    await D.signup("dave@example.com", "correct horse battery", "dave", "Dave");
    await D.setupKey();
    const E = new Account(B_URL);
    await E.signup("erin@example.com", "correct horse battery", "erin", "Erin");
    await E.setupKey();
    const ui = await runUi({ A: { base: A_URL, email: "ann@example.com", password: "correct horse battery", handle: "ann", name: "Ann", signup: true }, B: D, bEmail: "dave@example.com", bPassword: "correct horse battery", C: E, shots: ".e2e/shots" });
    for (const s of ui) results.push({ id: "UI", name: s.name, pass: s.pass, detail: s.detail });
  } catch (e) {
    results.push({ id: "UI", name: "browser pass", pass: false, detail: String(e).slice(0, 300) });
  }
  writeFileSync(".e2e/results.json", JSON.stringify(results, null, 2));
  const failed = results.filter((r) => !r.pass);
  console.log(`
${results.length - failed.length}/${results.length} passed`);
  if (failed.length) {
    console.log("--- instance A log tail ---\n" + logA().slice(-3e3));
    console.log("--- instance B log tail ---\n" + logB().slice(-3e3));
  }
  stop();
  process.exit(failed.length ? 1 : 0);
}
main().catch((e) => {
  console.error(e);
  stop();
  process.exit(1);
});
