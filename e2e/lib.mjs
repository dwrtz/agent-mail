// Test harness helpers: accounts over the owner API, MCP, and raw signed requests from the test probe actor.
import { ed25519 } from '@noble/curves/ed25519.js';
import { McpClient, newKeyFile, contentDigest, signRequest, te } from './oracle.mjs';
export class Account {
    base;
    cookie = '';
    me;
    keys = [];
    token = '';
    tokenId = 0;
    mcp;
    constructor(base) {
        this.base = base;
    }
    get actor() { return this.me.actor; }
    get address() { return this.me.address; }
    async api(path, o = {}) {
        const headers = { origin: this.base };
        if (this.cookie)
            headers.cookie = this.cookie;
        if (o.raw)
            headers['content-type'] = 'application/octet-stream';
        else if (o.body !== undefined)
            headers['content-type'] = 'application/json';
        const res = await fetch(this.base + path, { method: o.method ?? (o.body !== undefined || o.raw ? 'POST' : 'GET'), headers, body: o.raw ? o.raw : o.body !== undefined ? JSON.stringify(o.body) : undefined });
        const sc = res.headers.get('set-cookie');
        if (sc)
            this.cookie = sc.split(';')[0];
        const ct = res.headers.get('content-type') ?? '';
        const data = ct.includes('octet-stream') ? new Uint8Array(await res.arrayBuffer()) : await res.json().catch(() => null);
        if (o.expect !== undefined ? res.status !== o.expect : !res.ok)
            throw new Error(`${o.method ?? 'GET'} ${path}: ${res.status} ${JSON.stringify(data)}`);
        return data;
    }
    async signup(email, password, handle, name) {
        await this.api('/api/auth/signup', { body: { email, password, handle, name } });
        this.me = (await this.api('/api/me')).user;
    }
    async login(email, password) {
        await this.api('/api/auth/login', { body: { email, password } });
        this.me = (await this.api('/api/me')).user;
    }
    async setupKey() {
        const n = (this.me.encKeys.at(-1)?.n ?? 0) + 1;
        const k = newKeyFile(this.address, this.actor, `${this.actor}#enc-${n}`);
        const r = await this.api('/api/keys/encryption', { method: 'PUT', body: { publicKey: k.publicKey } });
        k.keyId = r.keyId;
        this.keys.push(k);
        this.me = (await this.api('/api/me')).user;
        return k;
    }
    /** Makes a connector token and an MCP session with it. By default the token asks the owner about nothing. */
    async connect(o = {}) {
        const t = await this.api('/api/tokens', { body: { label: o.label ?? 'e2e', scopes: o.scopes, ask: o.ask ?? [] } });
        this.token = t.token;
        this.tokenId = t.id;
        this.mcp = new McpClient(`${this.base}/mcp`, this.token);
        await this.mcp.init();
    }
    /** A second, separate agent on the same account. */
    async agent(o = {}) {
        const t = await this.api('/api/tokens', { body: { label: o.label ?? 'agent', scopes: o.scopes, ask: o.ask ?? [] } });
        const mcp = new McpClient(`${this.base}/mcp`, t.token);
        await mcp.init();
        return { id: t.id, token: t.token, mcp, transport: { prepare: (a) => mcp.tool('prepare_message', a), upload: (b) => this.api('/api/attachments', { raw: b }), send: (b) => mcp.tool('send_message', b) } };
    }
    apiTransport() {
        return { prepare: a => this.api('/api/outbox/prepare', { body: a }), upload: b => this.api('/api/attachments', { raw: b }), send: b => this.api(`/users/${this.me.handle}/outbox`, { body: b }) };
    }
    mcpTransport() {
        return { prepare: a => this.mcp.tool('prepare_message', a), upload: b => this.api('/api/attachments', { raw: b }), send: b => this.mcp.tool('send_message', b) };
    }
}
/** The test probe: a remote actor at <testBase>/__test/probe whose private key the harness holds. */
export class Probe {
    testBase;
    privateKey;
    constructor(testBase, privateKey) {
        this.testBase = testBase;
        this.privateKey = privateKey;
    }
    get actor() { return `${this.testBase}/__test/probe`; }
    get keyId() { return `${this.actor}#sig-1`; }
    static publicMultikeyFor(priv) { return ed25519.getPublicKey(priv); }
    /** Builds a signed inbox POST. Options let a test break exactly one thing. */
    async request(inbox, activity, o = {}) {
        const body = o.bodyOverride ?? JSON.stringify(activity);
        const headers = { 'content-type': o.contentType ?? 'application/activity+json', 'content-digest': await contentDigest(te.encode(o.digestBody ?? body)) };
        const s = signRequest({ method: 'POST', url: inbox, headers }, { keyId: o.keyId ?? this.keyId, privateKey: o.key ?? this.privateKey, created: o.created, nonce: o.nonce });
        if (!o.omitSignature) {
            headers['signature-input'] = s['signature-input'];
            headers.signature = s.signature;
        }
        return { url: inbox, init: { method: 'POST', headers, body } };
    }
}
export async function send(r) {
    const res = await fetch(r.url, r.init);
    return { status: res.status, body: await res.json().catch(() => null) };
}
export async function waitFor(what, fn, ms = 40000) {
    const end = Date.now() + ms;
    for (;;) {
        const v = await fn().catch(() => null);
        if (v)
            return v;
        if (Date.now() > end)
            throw new Error(`timed out waiting for ${what}`);
        await new Promise(r => setTimeout(r, 700));
    }
}
