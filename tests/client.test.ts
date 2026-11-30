// Client-side sealing to several keys (R18): the owner's key plus each agent's client key.
import { describe, it, expect, vi } from 'vitest';
import { encryptAndSend, decryptActivity, newKeyFile, resealHeld, Prepared, Transport } from '../src/shared/client';
import { sealNote } from '../src/shared/e2ee';
import { unb64url } from '../src/shared/enc';
import { Agent } from '../cli/src/agent';
import { main } from '../cli/src/cli';

const bob = 'https://b.example/users/bob', alice = 'https://a.example/users/alice';
const key = (actor: string, n: number) => newKeyFile('x@example', actor, `${actor}#enc-${n}`);
const ref = (k: ReturnType<typeof key>) => ({ keyId: k.keyId, publicKey: k.publicKey });

/** A transport that records the send body and builds the activities an instance would. */
function fake(p: Prepared) {
  let body: any = null;
  const t: Transport = { prepare: async () => p, upload: async () => { throw new Error('no files here'); }, send: async b => { body = b; return { status: 'sent' }; } };
  const note = (x: any, recipient: string) => ({ type: 'Create', actor: alice, object: { id: p.noteId, 'am:encrypted': { recipient, keyId: x.keyId, enc: x.enc, ct: x.ct }, ...(x.copies ? { 'am:copies': x.copies } : {}) } });
  return { t, body: () => body, toBob: () => note(body.payloads[0], bob), toSelf: () => note(body.selfPayload, alice) };
}

describe('sealing to client keys', () => {
  const bobMain = key(bob, 3), bobAgent = key(bob, 2), aliceMain = key(alice, 1), aliceAgent = key(alice, 4), stranger = key(bob, 9);
  const prepared: Prepared = {
    noteId: `${alice}/notes/1`, threadId: `${alice}/threads/1`, seq: 1,
    recipients: [{ actor: bob, ...ref(bobMain), alsoKeys: [ref(bobAgent)] }],
    self: { actor: alice, ...ref(aliceMain), alsoKeys: [ref(aliceAgent)] },
  };

  it('every listed key opens the message, and no other key does', async () => {
    const f = fake(prepared);
    await encryptAndSend(f.t, { to: ['bob@b.example'] }, { subject: 'S', text: 'hello', agentName: 'Helper' });
    expect(f.body().payloads[0].copies.map((c: any) => c.keyId)).toEqual([bobAgent.keyId]);
    for (const k of [bobMain, bobAgent]) expect((await decryptActivity([k], f.toBob())).content).toBe('hello');
    for (const k of [aliceMain, aliceAgent]) expect((await decryptActivity([k], f.toSelf())).agent?.name).toBe('Helper');
    await expect(decryptActivity([stranger, aliceMain], f.toBob())).rejects.toThrow(/no key for enc-3, enc-2/);
    await expect(decryptActivity([bobAgent], f.toSelf())).rejects.toThrow(/no key for/);
  });

  it('a recipient without client keys gets no copies, and sensitive is passed on only when asked', async () => {
    const f = fake({ ...prepared, recipients: [{ actor: bob, ...ref(bobMain) }], self: { actor: alice, ...ref(aliceMain) } });
    await encryptAndSend(f.t, { to: ['bob@b.example'] }, { text: 'plain' });
    expect('copies' in f.body().payloads[0]).toBe(false);
    expect('sensitive' in f.body()).toBe(false);
    expect((await decryptActivity([bobMain], f.toBob())).agent).toBeUndefined();
    await encryptAndSend(f.t, { to: ['bob@b.example'] }, { text: 'careful', sensitive: true });
    expect(f.body().sensitive).toBe(true);
  });

  it('seals a fresh keyed reply and keeps the reply key out of its payload and send body', async () => {
    const target = { replyTo: `${bob}/notes/1`, replyKey: 'initial' };
    const f = fake({ ...prepared, replyKey: target.replyKey });
    const prepare = vi.spyOn(f.t, 'prepare');
    const result = await encryptAndSend(f.t, target, { text: 'Friday works.' });
    expect(prepare).toHaveBeenCalledWith(target);
    expect(result).toEqual({ status: 'sent' });
    expect(f.body()).not.toHaveProperty('replyKey');
    expect(await decryptActivity([bobMain], f.toBob())).toEqual({
      v: 1, summary: null, content: 'Friday works.', attachments: [],
    });
  });

  it.each([
    ['missing acknowledgement', prepared],
    ['different acknowledgement', { ...prepared, replyKey: 'other' }],
    ['different acknowledgement on a replay', { replyKey: 'other', outcome: { status: 'sent' } }],
  ] as const)('stops before reading files, uploading or sending on %s', async (_label, response) => {
    const f = fake(prepared);
    const files = vi.fn(() => []), upload = vi.spyOn(f.t, 'upload'), send = vi.spyOn(f.t, 'send');
    f.t.prepare = async () => response;
    await expect(encryptAndSend(f.t, { replyTo: `${bob}/notes/1`, replyKey: 'initial' }, { text: 'hello', files })).rejects.toThrow(/acknowledge the requested replyKey/);
    expect(files).not.toHaveBeenCalled();
    expect(upload).not.toHaveBeenCalled();
    expect(send).not.toHaveBeenCalled();
  });

  it('returns the previous outcome directly, even when the retry has different text or a missing file', async () => {
    const target = { replyTo: `${bob}/notes/1`, replyKey: 'initial' };
    const outcome = { noteId: prepared.noteId, threadId: prepared.threadId, status: 'pending_approval', approvalId: 42, duplicate: true };
    const prepare = vi.fn(async () => ({ replyKey: 'initial', outcome }));
    const files = vi.fn(() => { throw new Error('file no longer exists'); });
    const upload = vi.fn(async () => { throw new Error('unexpected upload'); });
    const send = vi.fn(async () => { throw new Error('unexpected send'); });
    expect(await encryptAndSend({ prepare, upload, send }, target, { text: 'Different text', files })).toBe(outcome);
    expect(prepare).toHaveBeenCalledWith(target);
    expect(files).not.toHaveBeenCalled();
    expect(upload).not.toHaveBeenCalled();
    expect(send).not.toHaveBeenCalled();
  });

  it('CLI reply forwards --reply-key and recovers without opening its original file', async () => {
    const target = { replyTo: `${bob}/notes/incoming`, replyKey: 'initial' };
    const outcome = { status: 'sent', duplicate: true, noteId: prepared.noteId, threadId: prepared.threadId };
    const mcp = vi.spyOn(Agent.prototype, 'connect').mockImplementation(async function (this: Agent) { return this; });
    const transport = fake(prepared).t;
    const prepare = vi.spyOn(transport, 'prepare').mockResolvedValue({ replyKey: target.replyKey, outcome });
    const transportFor = vi.spyOn(Agent.prototype, 'transport').mockReturnValue(transport);
    try {
      const env = { AGENT_MAIL_URL: 'https://sender.example', AGENT_MAIL_TOKEN: 'test' };
      const print = vi.fn();
      const result = await main(['reply', target.replyTo, '--reply-key', target.replyKey, '--attach', '/missing-original-file', 'Friday works.'], env, print);
      expect(prepare).toHaveBeenCalledWith(target);
      expect(result).toEqual(outcome);
      expect(print).toHaveBeenCalledWith(JSON.stringify(outcome));
      expect(await main(['reply', target.replyTo, '--reply-key=initial', 'Friday works.'], env, print)).toEqual(outcome);
      await expect(main(['reply', target.replyTo, '--reply-key', '--sensitive', 'Friday works.'], env, print)).rejects.toThrow('--reply-key requires one key');
      await expect(main(['send', '--to', 'alice@example.com', '--reply-key', 'initial', 'Friday works.'], env, print)).rejects.toThrow('use --reply-key with reply');
      expect(prepare).toHaveBeenCalledTimes(2);
    } finally {
      mcp.mockRestore();
      transportFor.mockRestore();
    }
  });

  it('a copy sealed for one recipient does not open as another (aad binds the recipient)', async () => {
    const f = fake(prepared);
    await encryptAndSend(f.t, { to: ['bob@b.example'] }, { text: 'bound' });
    const moved = f.toBob(); moved.object['am:encrypted'].recipient = alice;
    await expect(decryptActivity([bobAgent], moved)).rejects.toThrow();
  });

  it('resealHeld delivers what the owner read, whatever the agent sealed for the recipient', async () => {
    const seal = (k: ReturnType<typeof key>, actor: string, text: string) => sealNote(unb64url(k.publicKey), prepared.noteId, actor, { v: 1, summary: null, content: text, attachments: [] });
    // The agent's held send: one text for the owner's eyes, another for bob.
    const forOwner = await seal(aliceMain, alice, 'Lunch on Friday?');
    const held = { type: 'Create', actor: alice, object: { id: prepared.noteId, 'am:encrypted': { recipient: alice, keyId: aliceMain.keyId, ...forOwner } } };
    const r = await resealHeld([aliceMain], held, prepared);
    expect(r.payload.content).toBe('Lunch on Friday?');
    const toBob = { type: 'Create', actor: alice, object: { id: prepared.noteId, 'am:encrypted': { recipient: bob, keyId: r.payloads[0].keyId, enc: r.payloads[0].enc, ct: r.payloads[0].ct }, 'am:copies': r.payloads[0].copies } };
    for (const k of [bobMain, bobAgent]) expect((await decryptActivity([k], toBob)).content).toBe('Lunch on Friday?');
    expect(r.selfPayload.keyId).toBe(aliceMain.keyId);
    await expect(resealHeld([bobMain], held, prepared)).rejects.toThrow(/no key for/); // without the owner's key there is nothing to approve
  });
});
