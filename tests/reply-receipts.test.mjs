import { DatabaseSync } from 'node:sqlite';
import { readdirSync, readFileSync } from 'node:fs';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { cancelApproval, decideApproval, gatedSend } from '../src/worker/approvals';
import { revokeToken } from '../src/worker/auth';
import { getReplyOutcome } from '../src/worker/reply-receipts';
import { databaseBinding } from './sqlite.mjs';

const grant = { id: 1, label: 'worker', scopes: ['send'], ask: [] };
const caller = { user: { id: 1, handle: 'bob' }, token: grant };
const op = { tokenId: grant.id, parent: 'https://a.example/notes/incoming', key: 'stable' };
const bob = 'https://b.example/users/bob', alice = 'https://a.example/users/alice';
const thread = alice + '/threads/thread', members = JSON.stringify([alice, bob]);
const now = new Date().toISOString(), future = '9999-01-01';

describe('grant-scoped reply receipts', () => {
  let sqlite, env;
  beforeEach(() => {
    sqlite = new DatabaseSync(':memory:');
    const migrations = new URL('../migrations/', import.meta.url);
    for (const name of readdirSync(migrations).filter(n => n.endsWith('.sql')).sort()) sqlite.exec(readFileSync(new URL(name, migrations), 'utf8'));
    sqlite.prepare("INSERT INTO api_tokens (id, user_id, label, token_hash, created_at) VALUES (1, 1, 'test', 'token-fingerprint', ?)").run(now);
    sqlite.prepare('INSERT INTO enc_keys (user_id, n, public_key, created_at) VALUES (1, 1, ?, ?)').run('A'.repeat(43), now);
    sqlite.prepare('INSERT INTO threads (user_id, uri, creator, members, created_at, updated_at) VALUES (1, ?, ?, ?, ?, ?)').run(thread, alice, members, now, now);
    env = { DB: databaseBinding(sqlite), SITE_URL: 'https://b.example', DELIVERY: { send: async () => {} } };
  });
  afterEach(() => sqlite.close());

  function draft(label, sensitive = true) {
    const noteId = bob + '/notes/' + label;
    const recipient = { actor: alice, inbox: alice + '/inbox', keyId: alice + '#enc-1' };
    sqlite.prepare(`INSERT INTO drafts (note_id, user_id, thread, in_reply_to, recipients, members, seq, new_thread, expires_at, reply_token_id, reply_key)
      VALUES (?, 1, ?, ?, ?, ?, 1, 0, ?, ?, ?)`).run(noteId, thread, op.parent, JSON.stringify({ activityId: bob + '/activities/' + label, recipients: [recipient] }), members, future, grant.id, op.key);
    const sealed = { enc: 'A'.repeat(43), ct: label[0].repeat(28) };
    return { noteId, sensitive, payloads: [{ ...sealed, recipient: alice, keyId: recipient.keyId }], selfPayload: { ...sealed, keyId: bob + '#enc-1' } };
  }
  const submit = body => gatedSend(env, {}, caller, body);
  const read = () => getReplyOutcome(env, caller.user.id, op);
  const cleanup = () => sqlite.exec('DELETE FROM drafts; DELETE FROM approvals');

  it('holds one of two differently sealed drafts, preserving the winning ciphertext', async () => {
    const bodies = [draft('first'), draft('second')];
    const results = await Promise.all(bodies.map(submit));
    const approval = sqlite.prepare('SELECT id, payload FROM approvals').all();
    expect(approval).toHaveLength(1);
    const [first, replay] = results.sort((a, b) => Number(!!a.duplicate) - Number(!!b.duplicate));
    expect(first.duplicate).toBeUndefined();
    expect(replay).toMatchObject({ approvalId: first.approvalId, noteId: first.noteId, status: 'pending_approval', duplicate: true });
    expect(JSON.parse(approval[0].payload).selfPayload).toEqual(bodies.find(b => b.noteId === first.noteId).selfPayload);
    expect(await read()).toEqual(replay);
  });

  it.each(['denied', 'cancelled', 'failed', 'sent'])('retains %s after both ciphertext records are gone', async status => {
    const body = draft('reply'), { approvalId } = await submit(body);
    if (status === 'cancelled') await cancelApproval(env, caller, approvalId);
    else {
      if (status === 'failed') sqlite.prepare('UPDATE threads SET members = ? WHERE uri = ?').run(JSON.stringify([bob]), thread);
      const result = await decideApproval(env, {}, caller.user, approvalId, status !== 'denied', body);
      expect(result.status).toBe(status === 'sent' ? 'approved' : status);
    }
    cleanup();
    const outcome = await read();
    expect(outcome).toMatchObject({ status, noteId: body.noteId, threadId: thread, approvalId, duplicate: true });
    if (status === 'failed') expect(outcome.error).toBe('membership_changed');
    if (status === 'sent') expect(outcome.deliveries).toEqual([{ target: alice, status: 'queued' }]);
    expect(await submit({ noteId: body.noteId })).toEqual(outcome);
    expect(JSON.stringify(outcome)).not.toContain(body.selfPayload.ct);
  });

  it('persists a pending expiration before cron and preserves active approvals past their deadline', async () => {
    const { approvalId } = await submit(draft('reply'));
    sqlite.prepare("UPDATE approvals SET status = 'approving', expires_at = '2000-01-01' WHERE id = ?").run(approvalId);
    expect(await read()).toMatchObject({ status: 'pending_approval', approvalId });
    sqlite.prepare("UPDATE approvals SET status = 'pending' WHERE id = ?").run(approvalId);
    expect(await read()).toMatchObject({ status: 'expired', approvalId });
    expect(sqlite.prepare('SELECT status FROM approvals WHERE id = ?').get(approvalId).status).toBe('expired');
    cleanup();
    expect(await read()).toMatchObject({ status: 'expired', approvalId });
  });

  it('binds a keyed draft to its grant before and after the first submission, and forgets it on revocation', async () => {
    const body = draft('reply'), other = { ...caller, token: { ...grant, id: 2 } };
    await expect(gatedSend(env, {}, other, body)).rejects.toMatchObject({ status: 403 });
    await expect(gatedSend(env, {}, { user: caller.user }, body)).rejects.toMatchObject({ status: 403 });
    const { approvalId } = await submit(body);
    sqlite.exec('DELETE FROM drafts');
    await expect(gatedSend(env, {}, other, body)).rejects.toMatchObject({ status: 403 });
    expect(await getReplyOutcome(env, caller.user.id, { ...op, tokenId: 2 })).toBeNull();
    await revokeToken(env, caller.user.id, grant.id);
    expect(await read()).toBeNull();
    expect(sqlite.prepare('SELECT status FROM approvals WHERE id = ?').get(approvalId).status).toBe('cancelled');
  });
});
