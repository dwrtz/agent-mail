# Tasks

Work in this order. Finish each check before the next task.

1. **Set up the reference build.** Create the Cargo workspace for the
   shared protocol, Worker, browser app and native agent CLI. Use the
   tooling and Wrangler config in `design.md`, with a local signing seed.
   Run `npm run dev` and verify the app's title is `app_name`.
2. **Protocol library.** Implement Base64url, Multikey, Content-Digest,
   RFC 9421 signatures, HPKE, attachment AES-GCM, HKDF signing keys and
   activity validation. Check `crates/mail-core` against `test-vectors.json`,
   including the three RFC vectors.
3. **Schema and accounts (R1, R2).** Migration, sign-up/in/out, sessions,
   allow-list, Origin check. Check: allowed vs not-allowed sign-up.
4. **Keys and discovery (R3, R4).** Actor document, WebFinger, encryption
   key publish/remove. Check: R4's check.
5. **Inbox checks (R6).** In the table's order, plus the test-only routes
   (`design.md`). Check: an e2e case per row.
6. **Policy, queue, threads (R7, R8, R9).** Check: R7-R9 checks in the
   e2e suite.
7. **Sending (R5).** Resolve, prepare, outbox, queue consumer with retries,
   local delivery. Check: two local instances exchange a message.
8. **Attachments (R10) and read receipts (R11).**
9. **Remote MCP (R12), doorbell (R13), CLI helper.** Expose the instance's
   HTTPS `/mcp` endpoint. Connect an independent Streamable HTTP client
   with a bearer grant, initialize a session and list its scoped tools.
10. **Web app (R14).**
11. **End-to-end tests.** Build the Worker, browser app and native CLI.
    Run `npm run e2e` across two local instances and capture the browser flows.
12. **Deploy and live test.** Deploy two instances (`design.md`, "Deploy")
    and run `npm run e2e:live` against the two test deployments.
13. **Agents (R16).** Migration `0002_agents.sql`. Token scopes, the
    session-only administration routes, the ask list, held calls, the
    Approvals screen. Check: T15 and T16.
14. **Queues, sends, keys (R5, R8, R18).** A queue position per consumer,
    `am:seq` at send, repeated sends, client keys with `am:alsoEncryptTo`
    and `am:copies`, the agent marker, the agent file. Check: T17 and T18.
15. **OAuth (R17) and MCP conformance (R12).** Check: T14 and T19, and the
    official MCP SDK client against a local instance.
16. **The agent's side (R13, R19).** Doorbell extra headers, the stream's
    one query per check, CLI commands, `watch`, `agent-mail mcp`,
    `/llms.txt`, `/robots.txt`. Check: T20, `npm run e2e:cli`.
17. **The unattended loop.** Check: T21 passes, and CI is green.
18. **Server-held key opt-in (R20).** The instance switch, the owner's box
    (Add an agent, consent screen), the wrapped key, `am:serverKeys`, the
    plain-text tools on `/mcp`. Check: T22.
19. **Public discovery (R21).** Serve the catalog, inbox skill and index,
    root discovery links, crawler rules and Content Signals. Verify GET,
    HEAD and skill integrity, then run the two-instance OAuth-to-delivery
    journey. On a deployed instance, record the Cloudflare readiness scan.
20. **Ordered group membership (R22).** Migrate existing rosters, handle
    reordered creator snapshots and signed self-leaves, serialize creator
    edits, and check a draft's audience when committing a send. Exercise
    duplicates, legacy peers, re-admission, concurrent changes and held
    replies against the two-instance harness.
21. **Restart-safe replies (R23).** Add a durable reply receipt, expose keyed
    prepare and replay to agents, and exercise process restart, concurrent
    submissions and owner approval across the normal message entry points.
