// Test-only interoperability client, frozen from dwrtz/agent-mail at aad4c7a85cc4314b7214e20af2e9ff7055b0a7ea.
// The Rust Worker and native CLI run independently of this implementation.

// src/shared/e2ee.ts
import { Aes128Gcm, CipherSuite, HkdfSha256 } from "@hpke/core";
import { DhkemX25519HkdfSha256 } from "@hpke/dhkem-x25519";
import { x25519 } from "@noble/curves/ed25519.js";

// src/shared/enc.ts
import { base58 } from "@scure/base";
var te = new TextEncoder();
var td = new TextDecoder();
function b64(bytes) {
  let s = "";
  for (let i = 0; i < bytes.length; i += 32768) s += String.fromCharCode(...bytes.subarray(i, i + 32768));
  return btoa(s);
}
function unb64(s) {
  const bin = atob(s);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}
var b64url = (bytes) => b64(bytes).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
function unb64url(s) {
  if (!/^[A-Za-z0-9_-]*$/.test(s)) throw new Error("bad base64url");
  const p = s.replace(/-/g, "+").replace(/_/g, "/");
  return unb64(p + "=".repeat((4 - p.length % 4) % 4));
}
function concat(...parts) {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let o = 0;
  for (const p of parts) {
    out.set(p, o);
    o += p.length;
  }
  return out;
}
async function sha256(data) {
  const bytes = typeof data === "string" ? te.encode(data) : data;
  return new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
}
function randomBytes(n) {
  return crypto.getRandomValues(new Uint8Array(n));
}
var ED25519_PUB = [237, 1];
var X25519_PUB = [236, 1];
function multikeyEncode(kind, pub) {
  if (pub.length !== 32) throw new Error("public key must be 32 bytes");
  return "z" + base58.encode(concat(Uint8Array.from(kind === "ed25519" ? ED25519_PUB : X25519_PUB), pub));
}

// src/shared/e2ee.ts
var HPKE_INFO = "agent-mail/0.1 note";
var suite = new CipherSuite({ kem: new DhkemX25519HkdfSha256(), kdf: new HkdfSha256(), aead: new Aes128Gcm() });
var ab = (u) => u.slice().buffer;
function aadFor(noteId, recipientActor) {
  return te.encode(`${noteId}
${recipientActor}`);
}
function x25519Generate() {
  const privateKey = randomBytes(32);
  return { privateKey, publicKey: x25519.getPublicKey(privateKey) };
}
async function seal(recipientPublic, plaintext, aad, ikmE) {
  const pk = await suite.kem.deserializePublicKey(ab(recipientPublic));
  const sender = await suite.createSenderContext({ recipientPublicKey: pk, info: ab(te.encode(HPKE_INFO)), ...ikmE ? { ekm: ab(ikmE) } : {} });
  const ct = new Uint8Array(await sender.seal(ab(plaintext), ab(aad)));
  return { enc: b64url(new Uint8Array(sender.enc)), ct: b64url(ct) };
}
async function open(recipientPrivate, sealed, aad) {
  const sk = await suite.kem.deserializePrivateKey(ab(recipientPrivate));
  const r = await suite.createRecipientContext({ recipientKey: sk, enc: ab(unb64url(sealed.enc)), info: ab(te.encode(HPKE_INFO)) });
  return new Uint8Array(await r.open(ab(unb64url(sealed.ct)), ab(aad)));
}
async function sealNote(recipientPublic, noteId, recipientActor, payload, ikmE) {
  return seal(recipientPublic, te.encode(JSON.stringify(payload)), aadFor(noteId, recipientActor), ikmE);
}
async function openNote(recipientPrivate, noteId, recipientActor, sealed) {
  const pt = await open(recipientPrivate, sealed, aadFor(noteId, recipientActor));
  const p = JSON.parse(td.decode(pt));
  if (p?.v !== 1 || typeof p.content !== "string" || !Array.isArray(p.attachments)) throw new Error("bad note payload");
  return p;
}
async function encryptFile(plain, key = randomBytes(32), iv = randomBytes(12)) {
  const k = await crypto.subtle.importKey("raw", ab(key), "AES-GCM", false, ["encrypt"]);
  const stored = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: ab(iv) }, k, ab(plain)));
  return { stored, key: b64url(key), iv: b64url(iv), digest: await sha256(stored) };
}
async function decryptFile(stored, key, iv) {
  const k = await crypto.subtle.importKey("raw", ab(unb64url(key)), "AES-GCM", false, ["decrypt"]);
  return new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: ab(unb64url(iv)) }, k, ab(stored)));
}

// src/shared/client.ts
function newKeyFile(address, actor, keyId) {
  const k = x25519Generate();
  return { type: "agent-mail-key", v: 1, address, actor, keyId, privateKey: b64url(k.privateKey), publicKey: b64url(k.publicKey) };
}
async function sealFor(t, noteId, payload) {
  const main = await sealNote(unb64url(t.publicKey), noteId, t.actor, payload);
  const copies = [];
  for (const k of t.alsoKeys ?? []) copies.push({ keyId: k.keyId, ...await sealNote(unb64url(k.publicKey), noteId, t.actor, payload) });
  return { recipient: t.actor, keyId: t.keyId, ...main, ...copies.length ? { copies } : {} };
}
async function encryptAndSend(t, target, msg) {
  const p = await t.prepare(target);
  if (target.replyKey !== void 0 && p.replyKey !== target.replyKey) {
    throw new Error("The sender instance did not acknowledge the requested replyKey. A keyed reply requires a compatible sender instance.");
  }
  if ("outcome" in p) {
    if (target.replyKey === void 0) throw new Error("Unexpected reply outcome for an unkeyed message");
    return p.outcome;
  }
  const attachments = [];
  const refs = [];
  const files = typeof msg.files === "function" ? msg.files() : msg.files ?? [];
  for (const f of files) {
    const e = await encryptFile(f.bytes);
    const up = await t.upload(e.stored);
    refs.push(up);
    attachments.push({ url: up.url, name: f.name, mediaType: f.mediaType || "application/octet-stream", size: f.bytes.length, key: e.key, iv: e.iv });
  }
  const payload = { v: 1, summary: msg.subject?.trim() || null, content: msg.text, attachments, ...msg.agentName ? { agent: { name: msg.agentName.slice(0, 80) } } : {} };
  const payloads = [];
  for (const r of p.recipients) payloads.push(await sealFor(r, p.noteId, payload));
  const selfPayload = await sealFor(p.self, p.noteId, payload);
  return t.send({ noteId: p.noteId, payloads, selfPayload, attachments: refs, ...msg.sensitive ? { sensitive: true } : {} });
}
async function resealHeld(keys, heldActivity, p) {
  const payload = await decryptActivity(keys, heldActivity);
  const payloads = [];
  for (const r of p.recipients) payloads.push(await sealFor(r, p.noteId, payload));
  return { payload, payloads, selfPayload: await sealFor(p.self, p.noteId, payload) };
}
async function decryptActivity(keys, activity) {
  const n = activity?.object;
  const e = n?.["am:encrypted"];
  if (!e) throw new Error("not an encrypted note");
  const blocks = [e, ...Array.isArray(n["am:copies"]) ? n["am:copies"] : []];
  for (const b of blocks) {
    const k = keys.find((x) => x.keyId === b?.keyId);
    if (k) return openNote(unb64url(k.privateKey), n.id, e.recipient, { enc: b.enc, ct: b.ct });
  }
  throw new Error(`no key for ${blocks.map((b) => String(b?.keyId).split("#")[1] ?? "?").join(", ")}`);
}
async function decryptAttachment(stored, a) {
  return decryptFile(stored, a.key, a.iv);
}

// src/shared/httpsig.ts
import { ed25519 } from "@noble/curves/ed25519.js";

// src/shared/digest.ts
async function contentDigest(body) {
  return `sha-256=:${b64(await sha256(body))}:`;
}

// src/shared/activity.ts
var AS = "https://www.w3.org/ns/activitystreams";
var AM_NS = "https://spekkr.com/dwrtz/agent-mail/ns#";
var ACTIVITY_CONTEXT = [AS, { am: AM_NS }];
var MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024;
var MAX_INBOX_BODY = 256 * 1024;

// src/shared/httpsig.ts
var SIG_LABEL = "am";
var SIG_TAG = "agent-mail";
var MAX_LIFETIME_S = 300;
var POST_COMPONENTS = ["@method", "@target-uri", "content-type", "content-digest"];
var GET_COMPONENTS = ["@method", "@target-uri"];
function sfString(v) {
  return '"' + v.replace(/\\/g, "\\\\").replace(/"/g, '\\"') + '"';
}
function serializeParams(components, params, order) {
  const keys = order ?? Object.keys(params);
  let s = "(" + components.map((c) => sfString(c)).join(" ") + ")";
  for (const k of keys) {
    if (!(k in params)) continue;
    const v = params[k];
    s += `;${k}=` + (typeof v === "number" ? String(v) : sfString(v));
  }
  return s;
}
function componentValue(name, m) {
  const u = new URL(m.url);
  switch (name) {
    case "@method":
      return m.method.toUpperCase();
    case "@target-uri":
      return m.url;
    case "@authority":
      return u.host.toLowerCase();
    case "@path":
      return u.pathname;
    case "@query":
      return u.search || "?";
    case "@scheme":
      return u.protocol.replace(":", "");
    default: {
      if (name.startsWith("@")) throw new SigError("signature_invalid", `unsupported component ${name}`);
      const v = m.headers[name.toLowerCase()];
      if (v === void 0) throw new SigError("signature_invalid", `covered header ${name} missing`);
      return v.trim();
    }
  }
}
function signatureBase(components, paramsText, m) {
  const lines = components.map((c) => `"${c}": ${componentValue(c, m)}`);
  lines.push(`"@signature-params": ${paramsText}`);
  return lines.join("\n");
}
var SigError = class extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
  code;
};
function signRequest(m, o) {
  const created = o.created ?? Math.floor(Date.now() / 1e3);
  const params = {
    created,
    expires: o.expires ?? created + MAX_LIFETIME_S,
    nonce: o.nonce ?? b64url(randomBytes(16)),
    keyid: o.keyId,
    alg: "ed25519",
    tag: SIG_TAG
  };
  const components = o.components ?? (m.method.toUpperCase() === "GET" ? GET_COMPONENTS : POST_COMPONENTS);
  const p = serializeParams(components, params);
  const base = signatureBase(components, p, m);
  const sig = ed25519.sign(te.encode(base), o.privateKey);
  return { "signature-input": `${SIG_LABEL}=${p}`, signature: `${SIG_LABEL}=:${b64(sig)}:`, base };
}

// package.json
var version = "0.5.0";

// cli/src/mcp-client.ts
var McpClient = class {
  constructor(url, token) {
    this.url = url;
    this.token = token;
  }
  url;
  token;
  sessionId = null;
  n = 0;
  headers(extra = {}) {
    return { authorization: `Bearer ${this.token}`, "content-type": "application/json", accept: "application/json, text/event-stream", ...this.sessionId ? { "mcp-session-id": this.sessionId } : {}, ...extra };
  }
  async rpc(method, params, retry = true) {
    const res = await fetch(this.url, { method: "POST", headers: this.headers(), body: JSON.stringify({ jsonrpc: "2.0", id: ++this.n, method, params }) });
    const sid = res.headers.get("mcp-session-id");
    if (sid) this.sessionId = sid;
    const data = await res.json().catch(() => null);
    if (res.status === 404 && data?.error?.code === -32001 && retry && method !== "initialize") {
      this.sessionId = null;
      await this.init();
      return this.rpc(method, params, false);
    }
    if (!res.ok || data?.error) throw new Error(`MCP ${method}: ${res.status} ${JSON.stringify(data?.error ?? data)}`);
    return data.result;
  }
  async init() {
    const r = await this.rpc("initialize", { protocolVersion: "2025-11-25", capabilities: {}, clientInfo: { name: "agent-mail-cli", version } });
    await fetch(this.url, { method: "POST", headers: this.headers(), body: JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) });
    return r;
  }
  async tool(name, args = {}) {
    const r = await this.rpc("tools/call", { name, arguments: args });
    if (r.isError) throw new Error(`${name}: ${r.content?.[0]?.text}`);
    return r.structuredContent ?? JSON.parse(r.content[0].text);
  }
  async resource(uri) {
    return JSON.parse((await this.rpc("resources/read", { uri })).contents[0].text);
  }
  /** Opens the server stream and calls onEvent for each JSON-RPC message, onEnd when it closes. Returns a function that closes it. */
  async listen(onEvent, onEnd = () => {
  }) {
    const ac = new AbortController();
    const res = await fetch(this.url, { method: "GET", headers: { authorization: `Bearer ${this.token}`, accept: "text/event-stream", "mcp-session-id": this.sessionId ?? "" }, signal: ac.signal });
    if (!res.ok || !res.body) throw new Error(`stream: ${res.status}`);
    (async () => {
      const reader = res.body.getReader();
      const dec = new TextDecoder();
      let buf = "";
      try {
        for (; ; ) {
          const { value, done } = await reader.read();
          if (done) break;
          buf += dec.decode(value, { stream: true });
          let i;
          while ((i = buf.indexOf("\n\n")) >= 0) {
            const chunk = buf.slice(0, i);
            buf = buf.slice(i + 2);
            const data = chunk.split("\n").filter((l) => l.startsWith("data:")).map((l) => l.slice(5).trim()).join("\n");
            if (data) {
              try {
                onEvent(JSON.parse(data));
              } catch {
              }
            }
          }
        }
      } catch {
      }
      if (!ac.signal.aborted) onEnd();
    })();
    return () => ac.abort();
  }
};
export {
  ACTIVITY_CONTEXT,
  McpClient,
  b64,
  b64url,
  contentDigest,
  decryptActivity,
  decryptAttachment,
  encryptAndSend,
  multikeyEncode,
  newKeyFile,
  randomBytes,
  resealHeld,
  sealNote,
  sha256,
  signRequest,
  te,
  unb64url
};
