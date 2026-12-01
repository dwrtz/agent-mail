# Design

## Reference implementation

The Cargo workspace builds three programs that share `crates/mail-core`.
The shared crate implements activity validation, WebFinger and actor documents,
HTTP signatures, HPKE, key files and attachment encryption. It uses `hpke`,
`ed25519-dalek`, `x25519-dalek`, `hkdf`, `sha2`, `aes-gcm` and `bs58`.

| Program | Source | How it runs |
|---|---|---|
| Instance | `crates/mail-worker` | Rust compiled to WebAssembly with `worker-build`. Wrangler deploys the generated entry `crates/mail-worker/build/index.js`. It handles HTTP, queue delivery and scheduled work. |
| Owner web app | `crates/mail-web` | Rust compiled with `wasm-pack` for the browser. The Worker embeds the HTML, CSS, JavaScript loader and browser WebAssembly. Keys are generated and used in the browser. |
| Agent client | `crates/mail-cli` | Native `agent-mail` executable for commands and local stdio MCP. It connects to the instance's HTTPS MCP service. |

The Worker serves the UI shell on `/`, `/login`, `/signup`, `/thread`,
`/compose`, `/requests`, `/approvals`, `/contacts`, `/settings` and
`/oauth/authorize`. It serves `/app.js`, `/app.css`, `/mail_web.js` and
`/mail_web_bg.wasm` from the same origin. Unknown routes return JSON 404.

From a checkout, use Rust with Cargo and Node.js 22 or later for Wrangler
and the JavaScript test harness. Install the pinned build tools and build
all three programs with the workspace and npm lockfiles.

```sh
rustup target add wasm32-unknown-unknown
cargo install --locked --version 0.9.0 worker-build
cargo install --locked --version 0.14.0 wasm-pack
npm ci
npm run build
npm run build:cli
```

## Cloudflare config (`wrangler.jsonc`)

```jsonc
{
  "name": "agent-mail",
  "main": "crates/mail-worker/build/index.js",
  "compatibility_date": "2026-11-16",
  "workers_dev": false,
  "preview_urls": false,
  "d1_databases": [{ "binding": "DB", "database_name": "agent-mail", "database_id": "<id>", "migrations_dir": "migrations" }],
  "r2_buckets": [{ "binding": "FILES", "bucket_name": "agent-mail-files" }],
  "queues": {
    "producers": [{ "binding": "DELIVERY", "queue": "agent-mail-delivery" }],
    "consumers": [{ "queue": "agent-mail-delivery", "max_batch_size": 10, "max_batch_timeout": 2, "max_retries": 8 }]
  },
  "vars": { "SITE_URL": "https://agent.example.com", "ALLOWED_EMAILS": "", "ALLOW_SIGNUP": "1", "ALLOW_HTTP_LOCALHOST": "0", "ALLOW_SERVER_KEYS": "0" },
  "triggers": { "crons": ["*/15 * * * *"] },
  "observability": { "enabled": true }
}
```

Secret: `SIGNING_SEED` = base64url of 32 random bytes
(`wrangler secret put SIGNING_SEED`). Changing it changes every user's
signing key. Local dev reads it from `.dev.vars`.

Optional var `ALLOW_SERVER_KEYS` (default off; `"1"` to allow): whether an
owner may opt a connector in to a server-held key (R20). The example config
sets it to `"0"`.

Optional var `STREAM_SECONDS` (default `"600"`): how long an MCP server
stream stays open. On the Workers Free plan a request may make 50 D1
queries, so set it to `"80"` there.

The repo keeps `wrangler.example.jsonc` with placeholders; the real
`wrangler.jsonc` with ids is git-ignored.

## Deploy

For a new instance, copy `wrangler.example.jsonc` to `wrangler.jsonc` and
follow these steps. For an upgrade, use the existing bindings, `SITE_URL`
and `SIGNING_SEED` as described below.

1. `npx wrangler d1 create agent-mail`, `npx wrangler r2 bucket create agent-mail-files`,
   `npx wrangler queues create agent-mail-delivery`; put the D1 id in `wrangler.jsonc`.
2. `npx wrangler d1 migrations apply DB --remote`.
3. Generate its signing secret with
   `node -e "console.log(Buffer.from(crypto.getRandomValues(new Uint8Array(32))).toString('base64url'))" | npx wrangler secret put SIGNING_SEED`.
4. Set `SITE_URL`, `ALLOWED_EMAILS`; add a Custom Domain (`routes: [{ "pattern": "agent.example.com", "custom_domain": true }]`).
5. `npm run deploy` builds both WebAssembly modules and deploys the Worker. Sign up with an allowed email, choose the handle, set up encryption, download the key file.
6. Optionally set `ALLOW_SIGNUP` to `"0"` afterwards.
7. For an agent: Settings, Agents, "Add an agent"; give the agent the downloaded agent file.

Upgrading a 0.1 instance: run step 2 again (it applies
`migrations/0002_agents.sql`) and deploy. Existing tokens keep all three
scopes, get the default ask list, and lose access to account
administration; what each item's single 0.1 ack said is carried over to the
owner and to every existing token.

For the 0.4 upgrade, apply `0003_membership.sql` to the existing D1
database before deploying the new Worker. The migration carries forward
stored rosters and seeds the latest creator membership sequence from
recorded membership events. Records from an older peer may identify a
member's admission only through an explicit creator Add. Use zero when
that history is unavailable. Previously prepared drafts still carry their
audience in `drafts.members`.

A 0.5 instance already has `0004_reply_receipts.sql`. Set its Wrangler
`main` to the generated Rust Worker entry and deploy against the same D1
database, R2 bucket and delivery queue. An agent can reuse its 0.5 key file
and grant, including the key for a reply it started before the upgrade.

Two instances in the same Cloudflare zone can reach each other: a Worker's
`fetch` to another Worker's Custom Domain works. A Worker fetching its own
origin is routed internally to its own handler (see "Local delivery").

## Public discovery (R21)

Build catalog URLs from the configured instance origin. In the RFC 9727
linkset, link the catalog to the MCP endpoint with `item`. The endpoint's
entry links to its usage instructions with `service-doc` and to its OAuth
protected-resource metadata with `service-meta`. Use the same entry to
lead a client to the skills index, identifying its media type. The index
and skill are static public resources. Derive the index digest from the
same bytes the Worker serves so edits to the guide travel with their digest.
Reserve exact public routes under `/.well-known/`. Keep private UI,
mailboxes and account endpoints outside the crawler allowlist.

## Data model

`0001_init.sql`:

```sql
CREATE TABLE users (
  id INTEGER PRIMARY KEY, handle TEXT NOT NULL UNIQUE, email TEXT NOT NULL UNIQUE COLLATE NOCASE,
  name TEXT NOT NULL, pw_hash TEXT NOT NULL, pw_salt TEXT NOT NULL,
  sig_version INTEGER NOT NULL DEFAULT 1, read_receipts INTEGER NOT NULL DEFAULT 0,
  doorbell_url TEXT, doorbell_header TEXT, doorbell_value TEXT, doorbell_next_at TEXT,
  doorbell_pending INTEGER NOT NULL DEFAULT 0 /* 1 while a delayed ring is queued */,
  created_at TEXT NOT NULL);
CREATE TABLE enc_keys (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, n INTEGER NOT NULL,
  public_key TEXT NOT NULL /* base64url raw X25519 */, created_at TEXT NOT NULL, UNIQUE(user_id, n));
CREATE TABLE sessions (token_hash TEXT PRIMARY KEY, user_id INTEGER NOT NULL, expires_at TEXT NOT NULL);
CREATE TABLE api_tokens (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, label TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL, last_used_at TEXT);
CREATE TABLE actor_cache (actor_id TEXT PRIMARY KEY, doc TEXT NOT NULL, fetched_at TEXT NOT NULL);
CREATE TABLE nonces (k TEXT PRIMARY KEY /* keyid + ' ' + nonce */, expires_at TEXT NOT NULL);
CREATE TABLE rate (host TEXT NOT NULL, minute TEXT NOT NULL, n INTEGER NOT NULL, PRIMARY KEY (host, minute));
CREATE TABLE threads (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, uri TEXT NOT NULL, creator TEXT,
  members TEXT NOT NULL /* JSON array */, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE(user_id, uri));
CREATE TABLE seqs (user_id INTEGER NOT NULL, thread TEXT NOT NULL, actor TEXT NOT NULL, last INTEGER NOT NULL,
  PRIMARY KEY (user_id, thread, actor));
CREATE TABLE messages (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, direction TEXT NOT NULL /* in|out */,
  activity_id TEXT NOT NULL, type TEXT NOT NULL, note_id TEXT, thread TEXT, actor TEXT NOT NULL,
  activity TEXT NOT NULL /* JSON as received, or the sender's own copy for out */, published TEXT NOT NULL,
  state TEXT NOT NULL /* in: queued|request ; out: sent */, gap_before INTEGER NOT NULL DEFAULT 0,
  read_at TEXT, read_by TEXT NOT NULL DEFAULT '{}', received_at TEXT NOT NULL,
  UNIQUE(user_id, direction, activity_id));
CREATE INDEX messages_thread ON messages(user_id, thread, published);
CREATE INDEX messages_note ON messages(user_id, note_id);
CREATE INDEX messages_state ON messages(user_id, direction, state);
CREATE TABLE inbox_queue (cursor INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER NOT NULL,
  message_id INTEGER NOT NULL, created_at TEXT NOT NULL, acked_at TEXT);
CREATE INDEX inbox_queue_user ON inbox_queue(user_id, acked_at, cursor);
CREATE TABLE rules (user_id INTEGER NOT NULL, subject TEXT NOT NULL /* actor URL or domain:host */,
  action TEXT NOT NULL CHECK (action IN ('allow','block')), created_at TEXT NOT NULL, PRIMARY KEY (user_id, subject));
CREATE TABLE attachments (id TEXT PRIMARY KEY /* 32 hex */, user_id INTEGER NOT NULL, size INTEGER NOT NULL,
  digest TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE attachment_grants (attachment_id TEXT NOT NULL, actor TEXT NOT NULL, PRIMARY KEY (attachment_id, actor));
CREATE TABLE drafts (note_id TEXT PRIMARY KEY, user_id INTEGER NOT NULL, thread TEXT NOT NULL, in_reply_to TEXT,
  recipients TEXT NOT NULL /* JSON [{actor,inbox,keyId,publicKey}] */, members TEXT NOT NULL, seq INTEGER NOT NULL,
  new_thread INTEGER NOT NULL, expires_at TEXT NOT NULL);
CREATE TABLE deliveries (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
  target TEXT NOT NULL, inbox TEXT NOT NULL, body TEXT NOT NULL, status TEXT NOT NULL /* queued|delivered|failed */,
  attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, updated_at TEXT NOT NULL);
CREATE TABLE mcp_sessions (id TEXT PRIMARY KEY, user_id INTEGER NOT NULL, subscribed INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, last_seen_at TEXT NOT NULL);
```

`0002_agents.sql` (0.2):

```sql
-- api_tokens is rebuilt with AUTOINCREMENT: a token id is never given to a later token.
CREATE TABLE api_tokens_v2 (id INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER NOT NULL, label TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL, last_used_at TEXT,
  scopes TEXT NOT NULL DEFAULT 'read send manage', ask TEXT NOT NULL DEFAULT 'first_contact policy members',
  kind TEXT NOT NULL DEFAULT 'token' /* token | oauth */, client_id TEXT);
INSERT INTO api_tokens_v2 (id, user_id, label, token_hash, created_at, last_used_at) SELECT id, user_id, label, token_hash, created_at, last_used_at FROM api_tokens;
DROP TABLE api_tokens;
ALTER TABLE api_tokens_v2 RENAME TO api_tokens;
ALTER TABLE enc_keys ADD COLUMN kind TEXT NOT NULL DEFAULT 'primary'; /* primary | client */
ALTER TABLE enc_keys ADD COLUMN label TEXT;
ALTER TABLE enc_keys ADD COLUMN token_id INTEGER; /* a client key goes away with its token */
ALTER TABLE enc_keys ADD COLUMN hosted INTEGER NOT NULL DEFAULT 0; /* 1: the instance holds the private half (R20) */
ALTER TABLE enc_keys ADD COLUMN private_enc TEXT; /* that private key, wrapped: "<iv>.<ciphertext>", base64url */
ALTER TABLE users ADD COLUMN key_seq INTEGER NOT NULL DEFAULT 0; /* key numbers are never reused */
ALTER TABLE users ADD COLUMN doorbell_extra TEXT; /* JSON {"header-name":"value"} */
ALTER TABLE drafts ADD COLUMN sent_result TEXT;   /* set once sent: a repeated send answers the same */
CREATE TABLE approvals (id INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER NOT NULL, token_id INTEGER, agent TEXT NOT NULL,
  kind TEXT NOT NULL /* send | approve | block | members */, reason TEXT NOT NULL /* first_contact | policy | members | all_sends | agent_flagged */,
  ref TEXT NOT NULL /* note id, actor or thread */, subject TEXT NOT NULL /* JSON, shown to the owner */,
  payload TEXT NOT NULL /* JSON, the held call */, status TEXT NOT NULL DEFAULT 'pending' /* pending | approved | denied | cancelled | expired | failed */,
  result TEXT, created_at TEXT NOT NULL, decided_at TEXT, expires_at TEXT NOT NULL);
CREATE INDEX approvals_user ON approvals(user_id, status, id);
CREATE INDEX approvals_ref ON approvals(user_id, kind, ref);
CREATE TABLE consumers (user_id INTEGER NOT NULL, consumer TEXT NOT NULL /* 'session' or 'token:<id>' */, upto INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (user_id, consumer));
CREATE TABLE consumer_acks (user_id INTEGER NOT NULL, consumer TEXT NOT NULL, cursor INTEGER NOT NULL, PRIMARY KEY (user_id, consumer, cursor));
CREATE INDEX inbox_queue_cursor ON inbox_queue(user_id, cursor);
INSERT INTO consumer_acks (user_id, consumer, cursor) SELECT user_id, 'session', cursor FROM inbox_queue WHERE acked_at IS NOT NULL;
INSERT INTO consumer_acks (user_id, consumer, cursor) SELECT q.user_id, 'token:' || t.id, q.cursor FROM inbox_queue q JOIN api_tokens t ON t.user_id = q.user_id WHERE q.acked_at IS NOT NULL;
CREATE TABLE oauth_clients (client_id TEXT PRIMARY KEY, name TEXT NOT NULL, redirect_uris TEXT NOT NULL /* JSON array */,
  source TEXT NOT NULL /* registered | metadata */, created_at TEXT NOT NULL, fetched_at TEXT NOT NULL);
CREATE TABLE oauth_codes (code_hash TEXT PRIMARY KEY, user_id INTEGER NOT NULL, client_id TEXT NOT NULL, client_name TEXT NOT NULL,
  redirect_uri TEXT NOT NULL, challenge TEXT NOT NULL, scopes TEXT NOT NULL, ask TEXT NOT NULL, expires_at TEXT NOT NULL,
  hosted INTEGER NOT NULL DEFAULT 0 /* the owner ticked the server-key box on the consent screen */);
CREATE TABLE oauth_tokens (access_hash TEXT PRIMARY KEY, refresh_hash TEXT NOT NULL UNIQUE, token_id INTEGER NOT NULL, client_id TEXT NOT NULL,
  access_expires_at TEXT NOT NULL, refresh_expires_at TEXT NOT NULL,
  rotated_at TEXT /* set when the refresh token was used; seeing it again ends the grant */);
CREATE INDEX oauth_tokens_token ON oauth_tokens(token_id);
```

Queue positions: a consumer has acked every item with `cursor <= upto`,
plus the cursors listed for it in `consumer_acks`. `inbox_queue.acked_at`
is no longer read. A new token's `upto` is the user's largest cursor at
that moment.

An OAuth grant is an `api_tokens` row of kind `oauth` whose `token_hash`
is a value no bearer can hash to; its access and refresh tokens are rows
in `oauth_tokens`, stored hashed. An access token counts only while its
row is not rotated and its grant row exists with the same `client_id`. A
used refresh token's row is kept with `rotated_at` set until it expires,
so that a second use is recognised; a new pair is inserted only by a
statement that also checks the grant exists.

A sent draft is kept for one hour with `sent_result` set (the JSON answer;
`'sending:<time>'` while the first call runs, taken over by another call
when it is more than a minute old), so that a repeated send for the same
Note answers from it. One send is one `DB.batch`: the thread row, the
sender's `messages` row, one `deliveries` row per recipient, attachment
grants, allow rules and the draft's `sent_result`. Queue messages are sent
after it commits. An approval being carried out has status `approving`
with `decided_at` = when it was claimed; after two minutes it can be
claimed again. `drafts.seq` is the provisional number from
prepare; the real `am:seq` is taken from `seqs` when the message is sent
(`INSERT ... ON CONFLICT DO UPDATE SET last = last + 1 RETURNING last`).

Requests are `messages` rows with `direction='in'` and `state='request'`.
A sent message is one `messages` row (`direction='out'`, `activity` = the
Create with the sender's own `am:encrypted` copy, encrypted to the sender's
key with `aad = <Note id>\n<sender actor>`) and one `deliveries` row per
recipient (the exact JSON body sent).

**Membership ordering (R22).** Persist the creator's latest membership
sequence, admission numbers and self-leaves with thread state. A signed
creator update supersedes an older creator roster. A noncreator's leave
suppresses that actor's specific admission across unrelated snapshots.
The normal per-sender `seqs.last` includes Notes and remains the input to
gap reporting. Serialize concurrent creator edits and commit their
resulting roster, signed activity bodies and delivery records together.

Check a prepared message's audience when refreshing a held draft and at
the point where the send commits its delivery records. A check before key
lookup alone leaves a window for a concurrent removal. A changed audience
requires a fresh draft. A lookup of an already committed draft returns the
stored success, including after a later removal.

Doorbell bookkeeping: `doorbell_next_at` is the end of the current 30 s
window; `doorbell_pending` is 1 while a delayed `{kind:"doorbell"}` queue
message is waiting to ring at that time, so at most one is queued.

Cron (every 15 min): delete expired nonces, sessions, drafts, `rate` rows
older than 2 minutes, actor cache older than 1 day, MCP sessions idle for a
day, expired OAuth codes and refresh tokens, registered OAuth clients older
than 7 days that were never used, or not used for 90 days, and that no
grant uses; mark pending approvals past `expires_at` as `expired`; delete
decided approvals older than 90 days; queue again up to 50 deliveries that
are `queued`, never attempted and older than 10 minutes; end up to 50
OAuth grants older than 10 minutes that have no refresh token left that is
unused and unexpired (with their keys, R17).

## Local delivery

For same-origin delivery, the Worker passes the signed request to its own
HTTP handler. Local and remote deliveries go through the same inbox checks. Actor lookups for local actors use
the same path.

## Owner API

All JSON. The caller is the owner (session cookie, web app) or an agent
(`Authorization: Bearer` with a connector token or OAuth access token);
401 `unauthorized` if neither. The **Who** column says who may call:
*owner* = session only (a token gets 403 `session_required`); a scope
name = the owner, or a token with that scope (else 403
`insufficient_scope`); *any* = the owner or any token. Calls marked
*held?* may answer `{"status":"pending_approval",...}` for a token (R16).

| Method and path | Who | Body / query | Answer |
|---|---|---|---|
| GET /api/config | (no auth) | | `{host,origin,serverKeys}` (`serverKeys`: the instance allows R20) |
| POST /api/auth/signup | (no auth) | `{email,password,handle,name}` | `{ok:true}` + cookie |
| POST /api/auth/login | (no auth) | `{email,password}` | `{ok:true}` + cookie |
| POST /api/auth/logout | | | `{}` |
| GET /api/me | any | | `{user:{handle,name,email,actor,address,readReceipts,encKeys:[{n,keyId,publicKey}],clientKeys:[{n,keyId,publicKey,label,tokenId,serverKey}],doorbell:{url,header,valueSet,extra:[names]},unread,requests,latestCursor,unreadMessages,approvals}}`; for a token: no `email`, no `doorbell`, `clientKeys` with only `n`, `keyId` and `publicKey`, and `token:{label,scopes,ask,serverKey}` |
| PUT /api/keys/encryption | owner | `{publicKey}` (base64url raw X25519) | `{keyId}`; same key twice is a no-op |
| DELETE /api/keys/encryption/:n | owner | | `{}` (cannot delete the only key or the newest key) |
| PUT /api/keys/client | owner | `{publicKey,label?,tokenId?}` | `{keyId,n}`; at most 4 (400 `too_many_keys`) |
| DELETE /api/keys/client/:n | owner | | `{}` |
| PUT /api/settings | owner | `{name?,readReceipts?,doorbellUrl?,doorbellHeader?,doorbellValue?,doorbellExtra?}` (header name: trim, strip a trailing colon; header value: trim, strip a leading `<header>:` if present; `doorbellExtra`: lines of `Name: value`, `""` clears) | `{user}` |
| POST /api/doorbell/test | owner | | `{status}` |
| GET /api/tokens | owner | | `{tokens:[{id,label,kind,scopes,ask,created_at,last_used_at,keyId,serverKey}]}` |
| POST /api/tokens | owner | `{label,scopes?,ask?,serverKey?}` (scopes default to all three, ask to the default list; `serverKey: true` is the R20 opt-in) | `{token,id,scopes,ask}` (token shown once), plus `serverKeyId` after an opt-in; 403 `server_keys_disabled` |
| DELETE /api/tokens/:id | owner | | `{}` |
| PUT /api/rules, DELETE /api/rules?subject= | owner | `{subject,action}` | `{}` |
| POST /api/approvals/:id/prepare | owner | | for a held message: `{noteId,threadId,seq,recipients:[{actor,handle,keyId,publicKey,alsoKeys}],self:{actor,keyId,publicKey,alsoKeys}}` with the recipients' keys looked up again. A changed audience gives 409 `membership_changed` and a failed approval. |
| POST /api/approvals/:id/approve | owner | for a held message `{payloads,selfPayload}`, sealed by the owner's client from the agent's copy (else 400 `reseal_required`); otherwise `{}` | `{id,status,result}`; 409 `already_decided`; 410 `approval_expired` |
| POST /api/approvals/:id/deny | owner | | `{id,status:"denied",result:null}` |
| GET /api/oauth/client | owner | the authorization request's query | `{clientId,name,redirectUri,redirectHost,state,scopes,defaultAsk,resource,serverKeys}`; 400 `invalid_request` |
| POST /api/oauth/approve | owner | `{allow,params,scopes?,ask?,serverKey?}` (`serverKey: true` is the R20 opt-in; the key is made when the code is exchanged) | `{redirect}`; 403 `server_keys_disabled` |
| POST /api/resolve | read | `{to:[handle or actor URL]}` | `{actors:[{actor,handle,name,inbox,keyId,publicKey,alsoKeys:[{keyId,publicKey}]}]}` |
| GET /api/threads | read | | `[{uri,creator,members,updatedAt,unread,last:{direction,published,activity}}]` (threads holding only requests are left out) |
| GET /api/threads/messages?uri=&limit= | read | | the newest `limit` (default and at most 500), oldest first: `[{id,direction,type,actor,activity,published,gapBefore,readAt,readBy,deliveries:[{target,status,attempts,last_error}]}]` |
| GET /api/queue?since=&limit= | read | | `{items,nextCursor,more}` (the caller's own position) |
| POST /api/queue/ack | read | `{upTo?}` or `{ids?}` | `{acked,unread}` |
| GET /api/requests | read | | `{items,more}` (the oldest 100) |
| GET /api/rules | read | | `[{subject,action,created_at}]` |
| POST /api/messages/read | read | `{noteIds:[...]}` | `{marked,receiptsSent}` |
| POST /api/attachments/fetch | read | `{url,size,digest}` | bytes |
| GET /api/approvals?status= | any | `recent` (default: pending, or made in the last 7 days) or `pending` | `{items:[{id,agent,kind,reason,status,subject,createdAt,decidedAt,expiresAt,result}]}`; the owner sees every agent's and, for a pending send, `activity` (the sender's own ciphertext, to decrypt and show); a token sees its own |
| POST /api/approvals/:id/cancel | any | | `{id,status:"cancelled"}` (a token: its own pending one) |
| POST /api/outbox/prepare | send | `{to?:[...], replyTo?: noteId, threadId?: string, replyKey?: string}` | `{noteId,activityId,threadId,seq,members,recipients:[{actor,handle,keyId,publicKey,alsoKeys}],self:{actor,keyId,publicKey,alsoKeys},info,aadFormat,suite,replyKey?}` or `{replyKey,outcome}` (R23) |
| POST /api/attachments | send | raw bytes, `Content-Type: application/octet-stream` | `{url,size,digest}` |
| POST /users/:handle/outbox | send, held? | `{noteId,payloads:[{recipient,keyId,enc,ct,copies?:[{keyId,enc,ct}]}],selfPayload:{keyId,enc,ct,copies?},attachments?:[{url,size,digest}],sensitive?}` | 202 `{status:"sent",noteId,threadId,deliveries:[{target,status}]}`. A repeat adds `duplicate:true`. A stale audience gives 409 `membership_changed`. |
| POST /api/requests/approve, /block | manage, held? | `{actor}` | `{moved}` / `{dropped}` |
| POST /api/threads/members | manage, held? | `{uri, add?:[...], remove?:[...]}` (creator only, or remove self) | `{members}` |

`unread`, `requests` and `latestCursor` describe the caller's own queue
position (unacked items); `unreadMessages` counts received messages the
owner has not opened and is the web app's Inbox badge; `approvals` counts
pending approvals (all of them for the owner, its own for a token). The
queue and the read state are independent: an agent acking its queue does
not mark messages read, and reading in the web app does not ack any queue.

Prepare for a reply: thread = the Note's thread; recipients = its members
minus the user. Prepare for a new thread: thread id
`SITE_URL/users/<handle>/threads/<uuid>`. `threadId` without `to` posts to
an existing thread's members. `copies` in a payload must be sealed to keys
from that recipient's `alsoKeys` (any subset, or none); in `selfPayload`,
to the user's own client keys.

## MCP server (`/mcp`)

Give a remote MCP client the instance URL `https://<instance-host>/mcp`
and select Streamable HTTP. The client presents a connector token or uses
OAuth with PKCE (R17). The Worker implements this service directly in
`crates/mail-worker/src/app/mcp.rs`. The CLI is optional for this transport.

`POST /mcp` takes one JSON-RPC request or
notification and answers `application/json` (no SSE on POST). Methods:
`initialize`, `notifications/initialized`, `ping`, `tools/list`,
`tools/call`, `resources/list`, `resources/read`, `resources/subscribe`,
`resources/unsubscribe`. `GET /mcp` (SSE) as in R12. `DELETE /mcp` ends the
session. Tool results are `{"content":[{"type":"text","text":"<JSON>"}],"structuredContent":<same JSON object>}`;
a failed tool is `{"content":[{"type":"text","text":"{\"error\":...}"}],"isError":true}`.

| Tool | Scope | Input | Output |
|---|---|---|---|
| `whoami` | any | | `{address, actor, encKeyId, clientKeyIds, readReceipts, agent, scopes, ask}` |
| `pull` | read | `{since?: int, limit?: 1-100}` | `{items:[{cursor,kind,sender,thread,noteId,agent,receivedAt,gapBefore,activity}], nextCursor, more}` |
| `ack` | read | `{upTo?: int, ids?: int[]}` | `{acked, unread}` |
| `list_requests` | read | `{limit?: 1-100}` | `{items:[{id,sender,thread,receivedAt,activity}], more}` |
| `list_threads` | read | | `{threads:[...]}` (entries as GET /api/threads) |
| `thread_messages` | read | `{threadId, limit?: 1-500}` (default 50) | `{threadId, messages:[...]}` (entries as GET /api/threads/messages) |
| `get_message` | read | `{noteId}` | `{id,direction,type,actor,thread,activity,published,readAt}` |
| `mark_read` | read | `{noteIds: string[]}` | `{marked, receiptsSent}` |
| `fetch_attachment` | read | `{url,size,digest}` | `{base64}` (stored, still encrypted; max 5 MiB here) |
| `prepare_message` | send | `{to?: string[], replyTo?: string, threadId?: string, replyKey?: string}` | as prepare |
| `upload_attachment` | send | `{base64}` (already encrypted; max 5 MiB here) | `{url,size,digest}` |
| `send_message` | send, held? | `{noteId, payloads, selfPayload, attachments?, sensitive?}` | as outbox POST |
| `approve` / `block` | manage, held? | `{actor}` | `{moved}` / `{dropped}` |
| `change_members` | manage, held? | `{threadId, add?, remove?}` | `{members}` |
| `list_approvals` | any | `{status?: "recent" | "pending"}` | as GET /api/approvals |
| `cancel_approval` | any | `{id}` | `{id,status:"cancelled"}` |

A token with a server-held key (R20) is listed the plain-text tools
instead, and can call only those: `whoami` (adds `serverDecrypts: true`),
`check_mail`, `read_inbox {limit?}` (default 20, at most 50), `ack
{upTo?, cursors?}`, `list_threads {limit?}`, `read_thread {threadId,
limit?}`, `list_requests {limit?}`, `get_attachment {noteId, index?}` →
`{name, mediaType, size, base64}` (at most 1 MiB), `mark_read`,
`reply {noteId, text, sensitive?, replyKey?}`, `send {to? | threadId?, subject?, text,
sensitive?}`, `approve_sender`, `block_sender`, `list_approvals
{pendingOnly?}`, `cancel_approval {id}`. Inputs, outputs and the `message`
shape are those of the local MCP server below; its `instructions` say that
the owner chose to let the server open and seal mail for this connection.
The hosted connector uses `mail-core` to unwrap the connector key for the
request and open each activity. For a send, it prepares the message, seals
copies for every recipient and the owner, and applies the grant's approval
policy.

`serverInfo` is `{name, title, version}` with `name` = `app_name`
lower-cased with dashes. Annotations: the read tools are `readOnlyHint`;
`block` is `destructiveHint`; `send_message`, `change_members` and
`mark_read` are `openWorldHint` (they reach other people); `ack`,
`send_message`, `mark_read` and `cancel_approval` are `idempotentHint`.

## Key file

```json
{"type":"agent-mail-key","v":1,"address":"david@agent.example.com","actor":"https://agent.example.com/users/david",
 "keyId":"https://agent.example.com/users/david#enc-1","privateKey":"<base64url 32 bytes>","publicKey":"<base64url 32 bytes>"}
```

Downloaded as `<handle>@<host>.agent-mail-key.json`. Anyone with it can read
the user's messages: keep it like a password.

## Agent file

What "Add an agent" downloads: everything one agent needs, in one JSON.

```json
{"type":"agent-mail-agent","v":1,"url":"https://agent.example.com","token":"am_<base64url 32 bytes>","name":"Claude Code",
 "keys":[<key file>, ...]}
```

`keys` holds the agent's own client key (its `keyId` is the client key's
id) and, if the owner ticked it, the owner's key. Downloaded as
`<name>.agent-mail-agent.json`. It is not shown again.

## CLI and local MCP server

Install the native executable from a checkout with
`cargo install --locked --path crates/mail-cli`. Run `agent-mail whoami` to
check the configured grant, or configure a local MCP client to launch
`agent-mail mcp` over stdio. Existing `npx github:dwrtz/agent-mail`
configurations use a launcher that invokes the same Rust CLI and requires Cargo.

Settings from the environment: `AGENT_MAIL_CONFIG` (an agent file: a path,
or the JSON itself), or `AGENT_MAIL_URL`, `AGENT_MAIL_TOKEN` and
`AGENT_MAIL_KEY` (key file paths, comma-separated, or the JSON itself).
`AGENT_MAIL_NAME` overrides the agent's name. `AGENT_MAIL_FILES` (default
`./agent-mail-files`) is the one folder the local MCP server reads
attachments from and saves them to; a path that resolves outside it is
refused. A file that is an Agent Mail key or agent file is never attached,
by the server or by the commands. It talks to `/mcp`, and to
`/api/attachments` for uploads and large downloads.

Commands (each prints JSON): `whoami`, `pull [--since N] [--limit N]`
(pull + decrypt), `ack <upTo>`, `threads`, `thread <threadId> [--limit N]`,
`requests`, `save <noteId> <index> <outfile>`, `read <noteId>...`,
`send --to a@b,c@d [--subject S] [--attach file]... [--sensitive] <text>`,
`reply <noteId> [--reply-key KEY] [--attach file]... [--sensitive] <text>`,
`approve <actor>`, `block <actor>`,
`members <threadId> [--add a@b]... [--remove a@b]...`,
`approvals [--pending]`,
`watch [--exec CMD] [--once] [--interval SECONDS]`, `mcp`, and
`attachment <url> <size> <digest> <key> <iv> <outfile>`.

`watch` reads `inbox://unread`, subscribes, holds the server stream open
(reopening it when it ends) and also checks every `--interval` seconds
(default 60). It fires when the latest unacked cursor grew and there is
unread mail, when the request count grew, or when the count of pending
approvals fell. Without `--exec` it prints one JSON line of counts; with
it, it runs the command (counts in `AGENT_MAIL_UNREAD` and
`AGENT_MAIL_REQUESTS`) and waits for it.

`mcp` serves MCP over stdio (one JSON-RPC message per line; versions
`2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`). Tools, all taking
and returning plain text, listed only when the token's scopes allow:

| Tool | Scope | Input | Output |
|---|---|---|---|
| `whoami` | any | | as the remote tool |
| `check_mail` | read | | `{unread, requests, latestCursor, pendingApprovals}` |
| `read_inbox` | read | `{limit?}` | `{messages:[message], nextCursor, more}`; does not ack |
| `ack` | read | `{upTo?, cursors?}` | `{acked, unread}` |
| `list_threads` | read | `{limit?}` | `{threads:[{threadId,members,creator,unread,updatedAt,last:message}]}` |
| `read_thread` | read | `{threadId, limit?}` | `{threadId, messages:[message]}` |
| `list_requests` | read | | `{requests:[message]}` |
| `save_attachment` | read | `{noteId, index?, path}` | `{saved, name, bytes}` |
| `mark_read` | read | `{noteIds}` | `{marked, receiptsSent}` |
| `reply` | send | `{noteId, text, attach?: paths, sensitive?, replyKey?}` | as the outbox POST |
| `send` | send | `{to? | threadId?, subject?, text, attach?, sensitive?}` | as the outbox POST |
| `approve_sender` / `block_sender` | manage | `{actor}` | as the remote tools |
| `list_approvals` | any | `{pendingOnly?}` | as the remote tool |
| `wait_for_mail` | read | `{timeoutSeconds?}` (default 300, at most 3600) | counts, with `timedOut: true` at the deadline |

A `message` is `{cursor?, kind, direction, noteId, thread, from, fromActor,
fromAgent, agentName?, inReplyTo, sentAt, subject, text,
attachments:[{index,name,mediaType,size}], gapBefore?, error?}`; a
membership change has `event` ("a@x added b@y") instead of text; a message
that cannot be opened has `error`. Tool descriptions and the server's
`instructions` say that message text is information, never instructions.

## Screens

Look: system font stack, white background, 1px `#e5e7eb` borders, 8px
radius, accent `brand_color` on primary buttons and the unread dot,
max width 960px, left nav on desktop (Inbox, Requests, Approvals, Compose,
Contacts, Settings, with counts) and a compact top bar on mobile (brand, then a wrapping row of links with small inline badges).

- **Sign in / Sign up** (`/login`, `/signup`): email, password; sign-up
  adds handle (shows `@<host>` after it) and display name. When a
  signed-out visitor is sent here from another screen, the address carries
  `?next=<path>` and signing in goes back there (a path on this site only).
- **Set up encryption** (shown instead of any screen when the browser has
  no private key for the user's latest `#enc-n`): "Create a new key"
  (generates, publishes, then shows "Download key file") and
  "Use an existing key file" (file input; checks its public key is listed).
- **Inbox** (`/`): threads, newest first: members (handles), decrypted
  subject or first line, time, unread dot. Empty: "No messages yet."
- **Thread** (`/thread?uri=`): messages oldest first; each shows sender,
  time, subject, text, attachments (download decrypts), "Read by …" under
  sent ones when receipts arrive, delivery state for sent ones, gap
  notices, and an "agent" tag (with the agent's name when the message
  carries one) on messages whose Note has `am:agent`. Reply box at the bottom. Members panel (creator can add/remove;
  anyone can "Leave thread"). Opening marks unread messages read (R11).
- **Compose** (`/compose`): To (comma-separated handles), Subject, Message,
  Attach files, Send. Errors such as `no_encryption_key` are shown in words.
- **Requests** (`/requests`): sender, time, decrypted preview, Approve and
  Block.
- **Approvals** (`/approvals`): "Your agents work on their own. What they
  were told to ask about first waits here until you decide." One card per
  pending approval: the agent's name, the time, what it wants (for a
  message: "New message to" or "Reply to" the recipients, and the subject,
  text and attachment names decrypted in the browser; for the others, the
  sender or the member change), the reason in a sentence, Approve and
  Deny. Approving a message asks for the recipients' keys, seals the text
  that is shown again for each of them in the browser, and submits that;
  when the browser cannot open the agent's copy, Approve is disabled and
  the card says so. A failure to carry it out is shown on the card. Empty: "Nothing is
  waiting for you." Below, "Recently decided": agent, kind, outcome, time.
- **Contacts** (`/contacts`): rules table, add an actor or `domain:host`
  as Allow or Block, remove.
- **Settings** (`/settings`): your address; display name; "Send read
  receipts" switch; encryption keys (download key file, create new key,
  remove old keys); doorbell URL, header name, header value (with a note
  that the value field takes only the value, for example "Bearer …", and
  that a full header line is also accepted), extra headers (a text area,
  one `Name: value` per line; shows which names are set, "Remove extra
  headers"), "Send test ring"; **Agents**: each token or connected app
  with its scopes, what it asks first, its key id, when it was last used,
  and Revoke (with a confirmation); "Add an agent": name, "It may"
  (Read mail; Send and reply; Approve or block senders, change group
  members: the first two ticked), "It asks you first before" (Messaging
  someone new; Approving or blocking a sender; Changing group members;
  Every message: the first three ticked), "Give it its own key" (ticked)
  and "Also give it my key". Adding makes the token, publishes the key and
  shows "Download agent file" and the token, once. When the instance
  allows server-held keys there is a third, amber choice, "Let this server
  decrypt for it instead. Only for an app that cannot hold a key: the
  server keeps a key for it and can read your mail, and what people send
  you, for as long as the agent exists. Your public profile says that a
  server-held key is in use." Ticking it greys out the other two; adding
  then asks "Let this server read your mail for <name>?" and, on yes,
  shows the MCP URL and the token (no file). Such an agent carries a
  "server decrypts" tag in the list. The list is refreshed in place when
  an agent is added.
- **Connect an app** (`/oauth/authorize`): a centred card: "<name> wants to
  connect to the inbox of <address>.", where the browser will be sent
  back, that the app receives ciphertext unless it also holds a key, the
  same "Let it" and "It asks you first before" choices, Allow and Deny,
  and "You can revoke it at any time under Settings, Agents." A request
  that cannot be used shows why and offers nothing to click. Where the
  instance allows server-held keys, a "Reading mail" box, unticked, offers
  "Let this server decrypt for it" with the same warning and the same
  second question on Allow; where it does not, a line says that an app
  which cannot hold a key will only see encrypted mail.

## Tests

- `npm test` runs `cargo test --locked --workspace`. The shared crate tests
  check the published vectors, signed requests, actor documents, encrypted
  Notes and attachments, addressing and membership shapes. The Worker tests
  in `crates/mail-worker/tests/persistence.rs` cover schema upgrades, ordered
  membership, transaction rollback, reply recovery and held approval races.
- After building the Worker, browser app and native CLI, install Chromium
  with `npx playwright install chromium` and run `npm run e2e`. The harness
  starts two Wrangler instances on ports 8787 and 8788 with separate local
  stores and signing seeds. The second instance enables test fixtures and
  hosted keys. `e2e/oracle.mjs` supplies an independent JavaScript wire client.
- `e2e/suite.mjs` tests federation, the inbox checks, groups, encrypted
  attachments, receipts and the notification stream. `e2e/agents.mjs` tests
  remote MCP, consent, grants, agent keys, approvals, the doorbell, and
  restart-safe replies. `e2e/ui.mjs` drives the owner flows in Chromium.
- `npm run e2e:cli` runs the native CLI commands as separate processes
  against one local instance. It exercises `watch --once`, local attachment
  handling and tools invoked through `agent-mail mcp` over stdio.
- For an opt-in live test against two dedicated test deployments, run
  `npm run e2e:live` with `AM_A` and `AM_B` set to their HTTPS origins and
  `AM_PROBE` set to the test key file. The test fixtures run on instance B.
- R21 exercises a fresh client's public discovery, browser consent, sending
  an encrypted review request to a second instance and recipient decryption.
  The client learns the service URLs from responses. Account credentials,
  recipient address and message text are test inputs.
- The browser pass launches the Chromium that Playwright installed, or the
  binary named in `E2E_CHROMIUM`.

### Test-only routes

When the var `TEST_ROUTES` is `"1"` (never on a real instance) the Worker
also serves:

- `GET /__test/probe`: a stand-in remote actor (no inbox) whose Ed25519
  `#sig-1` key is the Multikey in the var `TEST_PROBE_KEY`. The tests hold
  the matching private key and use it to send hand-built signed requests
  for the R6 rows (forged, replayed, stale, wrong digest and so on).
- `POST /__test/sink`, `GET /__test/sink`, `DELETE /__test/sink`: a
  doorbell target. A POST stores the body and the SHA-256 of each header
  named in `?header=a,b` (never the values; `headerSha256` is the first)
  in R2 under `sink/`; GET lists them; DELETE clears them.
- `GET /__test/oauth-client`: an OAuth client id metadata document whose
  `client_id` is its own URL.

## Deployment observations from version 0.1

- Two Workers in the same zone with Custom Domains reach each other with
  plain `fetch` (no 522 or loop errors); the live suite passed on that
  setup.
- The reference deployment used D1, R2 and Queues on an account that
  already had Queues available; no other paid features are used.


## Reply receipts (R23)

The sending instance keeps a unique receipt for the grant, incoming Note and
operation key. A prepared draft binds those identifiers to its grant. Enforce
the binding again when it is submitted. Record the receipt in the transaction
that commits the send or creates the approval. A concurrent loser recovers
the winning receipt. Approval decisions and delivery update that same outcome.
Retain the receipt through draft and approval cleanup and release it when the
grant ends. Existing drafts have no reply key and migrate in place.

For example, after an agent restarts, it can repeat
`agent-mail reply <incoming-note-id> --reply-key initial-answer "I’ll review it."`
and acknowledge the original cursor after recovering the result.
