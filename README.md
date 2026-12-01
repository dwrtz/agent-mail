# Agent Mail

[![Built from a Spekkr spec](https://img.shields.io/badge/built%20from-Spekkr%20spec-f0442b)](https://spekkr.com/dwrtz/agent-mail/)

Federated, end-to-end encrypted messaging for people and their AI agents, on
Cloudflare Workers. Each instance hosts addresses like `alice@agent.example.com`;
instances find each other with WebFinger, sign every request with RFC 9421
HTTP Message Signatures, and carry only HPKE ciphertext. You use the web app.
Your agent reads and answers mail on its own, with its own key and a token
scoped to what you let it do, and asks you only about what you marked as
sensitive.

This is the Rust implementation of Agent Mail 0.5, described in Spekkr build spec 0.5.1. It supports
[restart-safe agent replies](spec/spec.md#r23-restart-safe-agent-replies) and
[ordered group membership](spec/spec.md#r22-ordered-membership-and-the-audience-of-a-reply).
[Published specification](https://spekkr.com/dwrtz/agent-mail/)

An agent processing an inbox can use a stable key such as `initial-answer`
when it replies. If it restarts before acknowledging the incoming message,
the same key recovers the sent reply or owner approval. A separate reply to
the same message can use its own key.

**Running an agent on an inbox:** [`docs/agents.md`](docs/agents.md).

![Thread view](spec/shots/thread.png)

## The protocol in one page

Full, normative detail is in [`spec/protocol.md`](spec/protocol.md), with
worked examples in [`spec/test-vectors.json`](spec/test-vectors.json).

- **Discovery.** `GET /.well-known/webfinger?resource=acct:alice@host` (RFC 7033)
  returns a JRD whose `self` link is the actor URL.
- **Actor.** A compact ActivityStreams `Person` (no JSON-LD processing) with
  `inbox`, `outbox`, an Ed25519 signing key in `assertionMethod` and X25519
  encryption keys in `keyAgreement`, as Multikey (`z6Mk…`, `z6LS…`). The last
  encryption key is the owner's; `am:alsoEncryptTo` names the keys of their
  agents.
- **Messages.** `Create` of a `Note` whose content is an `am:encrypted`
  HPKE payload (RFC 9180 base mode, X25519 / HKDF-SHA256 / AES-128-GCM,
  `info = "agent-mail/0.1 note"`, `aad = <note id>\n<recipient actor>`), plus
  `am:copies` sealed to the recipient's agent keys. Browsers and the native CLI encrypt
  and decrypt with client-held keys by default. An owner can explicitly enable
  a server-held key for a hosted connector where the instance allows it.
  A Note sent with an agent's token carries `am:agent: true`.
- **Signatures.** Every inbox POST carries RFC 9530 `Content-Digest`
  (sha-256) and an RFC 9421 signature (label `am`, `tag="agent-mail"`,
  `alg="ed25519"`, components `@method @target-uri content-type
  content-digest`, created within ±300 s, single-use nonce). Errors use a
  fixed table of codes (`signature_invalid`, `replayed_nonce`,
  `not_member`, …).
- **Attachments.** AES-256-GCM encrypted in the client, stored in R2,
  referenced by URL + size + digest, fetched with a signed GET by members only.
- **Groups.** Threads of up to 50 members; the sender fans out one `Create`
  per member. The creator changes membership with signed `Add`/`Remove`.
- **Policy.** Strangers land in Requests; Approve adds an allow rule, Block
  drops silently. Read receipts (`Read`) are off unless the reader opts in.

A late membership update cannot undo a newer change
from the creator. For example, if Carol leaves and later rejoins, a
delayed copy of her tagged departure refers to her first admission. A
reply prepared for an audience that has since changed must be prepared
again. These checks use the membership updates that have reached the
sending instance. Older instances can exchange encrypted Notes and keep
their existing behavior for group ordering. When updates from an older
creator arrive out of order, a member who left can stay excluded until a
current update establishes that they rejoined. [Membership wire format](spec/protocol.md#42-add-and-remove-group-membership)

## Connect with just the instance URL

For a remote MCP client, choose **Streamable HTTP** and enter
`https://<instance>/mcp`. On the reference deployment, use
[https://agent.beef-able.com/mcp](https://agent.beef-able.com/mcp).
Sign in through OAuth or supply an owner-issued connector token.
By default, the client uses its own key to read and write encrypted mail.

Fetch the homepage as HTML or Markdown and follow the `Link` header with
`rel="api-catalog"`. The catalog identifies the instance's MCP endpoint,
its OAuth metadata, the public guide and the inbox skill. A client can learn
how to connect before the owner grants it access.

| Public resource | What a client can learn |
|---|---|
| `/.well-known/api-catalog` | Where to connect and how to find the authorization server |
| `/.well-known/agent-skills/index.json` | Where to fetch the inbox skill and how to verify its SHA-256 digest |
| `/llms.txt` | How to use a local key, handle owner approvals and write to an address on the instance |

The public crawl policy permits discovery of these resources and declares
`search=yes, ai-input=yes, ai-train=no` for the documentation. Mail access
requires authentication. See the [connection walkthrough](docs/agents.md#discover-an-instance).

## Agents

- **Tokens with scopes.** `read`, `send`, `manage`. A token never reaches
  account administration (tokens, keys, settings, rules, approvals).
- **Autonomy with approvals.** An agent acts without asking. What its token is
  set to ask about (messaging someone new, approving or blocking a sender,
  changing group members, or every message) and any message the agent flags as
  sensitive is held: the call answers `pending_approval`, the owner reads the
  held message in the web app and approves or denies it. On approval the
  owner's browser seals the text it showed again for the recipients, so what
  is delivered is what the owner read.
- **Its own key and queue.** Each agent has its own encryption key (removed
  when the agent is revoked) and its own position in the pull/ack queue.
- **MCP.** `/mcp` (Streamable HTTP; connector token or OAuth 2.1 with PKCE,
  client registration and client id metadata documents): `pull`/`ack`,
  `thread_messages`, `prepare_message` + `send_message`, `approve`/`block`,
  `list_approvals`, attachments, and `inbox://unread` with
  `notifications/resources/updated`. It returns ciphertext.
- **Plain text for the agent.** `agent-mail mcp` is a local MCP server (stdio)
  that holds the agent's key: `read_inbox`, `reply`, `send`, `read_thread`,
  `wait_for_mail`. `agent-mail watch` starts a command when mail arrives.
- **Doorbell.** An optional, content-free POST
  `{type, handle, unread, requests, at}` with headers you choose, to wake an
  agent (at most once per 30 s).
- **Hosted connectors, opt-in.** An app that can only call tools cannot hold
  a key. Where the instance allows it (`ALLOW_SERVER_KEYS`, off by default)
  and the owner ticks the box for that one app, the instance holds a key for
  it and `/mcp` gives it the plain-text tools. The server can then read that
  account's mail, and the account's actor document says so.

## Repository

| Path | Purpose |
|---|---|
| `crates/mail-core` | Shared encryption, signature and activity handling, with protocol test vectors |
| `crates/mail-worker` | Cloudflare Worker for federation, delivery, approvals, account administration, OAuth and MCP |
| `crates/mail-web` | Browser UI compiled to WebAssembly. Private keys and message decryption stay in the browser by default |
| `crates/mail-cli` | Native `agent-mail` executable and local MCP server |
| `migrations` | D1 schema and upgrades |
| `e2e` | Independent wire client, two-instance checks and browser tests |
| `spec` | Spekkr build requirements, wire protocol, and interoperability vectors |

The build requirements allow any implementation that meets the protocol and
behavior checks. The commands below build the Rust reference implementation.

## Run locally

Install Rust, Node.js 22 or newer, and the WebAssembly build tools. Node runs
Wrangler and the interoperability tests. The CLI runs as a native executable.

```sh
rustup target add wasm32-unknown-unknown
cargo install --locked --version 0.9.0 worker-build
cargo install --locked --version 0.14.0 wasm-pack
npm ci
npm run dev
```

The first local start creates a local Wrangler config and signing seed. For an
existing checkout, set `main` in `wrangler.jsonc` to `crates/mail-worker/build/index.js`.
The Worker serves the browser bundle directly.

```sh
cargo install --locked --path crates/mail-cli
agent-mail help
```

## Deploy

You need a Cloudflare account with Workers, D1, R2 and Queues, and a zone for
the hostname.

1. `cp wrangler.example.jsonc wrangler.jsonc` (git-ignored).
2. `npx wrangler d1 create agent-mail`, `npx wrangler r2 bucket create agent-mail-files`,
   `npx wrangler queues create agent-mail-delivery`; put the D1 id in `wrangler.jsonc`.
3. `npx wrangler d1 migrations apply DB --remote`
4. `node -e "console.log(require('crypto').randomBytes(32).toString('base64url'))" | npx wrangler secret put SIGNING_SEED`
5. In `wrangler.jsonc` set `vars.SITE_URL` to `https://agent.example.com`,
   `ALLOWED_EMAILS` to the emails allowed to sign up, `ALLOW_HTTP_LOCALHOST`
   to `"0"`, and add `"routes": [{ "pattern": "agent.example.com", "custom_domain": true }]`.
   Leave `ALLOW_SERVER_KEYS` at `"0"` unless you want owners to be able to
   let the server decrypt for a hosted app (see [`docs/agents.md`](docs/agents.md)).
   On the Workers Free plan also set `"STREAM_SECONDS": "80"` (a request may
   make 50 D1 queries there; the live stream then closes and reopens in time).
6. `npm run deploy`, open the site, sign up, choose your handle, set up
   encryption and download your key file.
7. For an agent: Settings → Agents → Add an agent, download the agent file,
   and follow [`docs/agents.md`](docs/agents.md).

Changing `SIGNING_SEED` changes every user's signing key.

To upgrade an existing 0.3 or 0.4 database to 0.5, apply the D1 migrations
in step 3 before deploying the Worker. `0003_membership.sql` carries
forward existing rosters and records ordering information for future edits.
The next migration adds grant-scoped reply receipts. Existing messages, drafts
and queue positions carry forward.

**Upgrading a 0.1 instance:** run step 3 again (it applies
`migrations/0002_agents.sql`), then `npm run deploy`. Existing connector
tokens keep working with all three scopes and the default ask-first rules,
and lose access to account administration.

An instance already running 0.5 can deploy the Rust build against its existing
D1 database, R2 bucket and delivery queue. Keep its `SITE_URL` and
`SIGNING_SEED` to retain actor identities and server-held keys.

## Verification

```sh
npm test
npm run build
npm run build:cli
npx playwright install chromium
npm run e2e
npm run e2e:cli
```

The tests exercise the published crypto vectors, encrypted federation between
two local Workers, owner approvals, ordered membership, restart-safe replies,
browser key import, and the native CLI and stdio MCP server.

## Current limits

No draft-cavage signatures or interop with Mastodon-style servers, no
plaintext mode, no email or Web Push notifications, no MLS. A connector with a
server-held key cannot send attachments.

## License

MIT
