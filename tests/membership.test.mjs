import { DatabaseSync } from 'node:sqlite';
import { mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { isUrl, MAX_GROUP, validateActivity } from '../src/shared/activity';
import { encryptAndSend } from '../src/shared/client';
import { receive } from '../src/worker/federation';
import { uploadAttachment } from '../src/worker/api';
import { changeMembers, checkSend, deliver as commitSend, prepare } from '../src/worker/outbox';

const vectors = JSON.parse(readFileSync(new URL('../spec/test-vectors.json', import.meta.url), 'utf8'));
const initialNote = JSON.parse(vectors.signed_post.body_utf8);
const alice = initialNote.actor;
const [bob] = initialNote.to;
const carol = 'https://c.example/users/carol';
const thread = initialNote.object.context;
const initial = { [alice]: 0, [bob]: 0 };
const migrations = new URL('../migrations/', import.meta.url);

// Execute the Worker's D1 SQL directly on a fresh SQLite database, including atomic batches.
function databaseBinding(sqlite) {
  function prepare(sql, parameters = []) {
    const stmt = sqlite.prepare(sql);
    const execute = () => ({ meta: stmt.run(...parameters) });
    return {
      bind: (...values) => prepare(sql, values),
      first: async column => {
        const row = stmt.get(...parameters);
        return (column === undefined ? row : row?.[column]) ?? null;
      },
      all: async () => ({ results: stmt.all(...parameters) }),
      run: async () => execute(),
      execute,
    };
  }
  return {
    prepare,
    async batch(statements) {
      sqlite.exec('BEGIN');
      try {
        const results = statements.map(statement => statement.execute());
        sqlite.exec('COMMIT');
        return results;
      } catch (error) {
        sqlite.exec('ROLLBACK');
        throw error;
      }
    },
  };
}

function membership(actor, type, member, seq, members, since) {
  const to = [...new Set([...members, ...(type === 'Remove' ? [member] : [])])].filter(address => address !== actor);
  return {
    id: `${actor}/activities/${seq}`, actor, type, target: thread, object: member, to,
    published: '2026-11-17T00:00:00Z', 'am:seq': seq, 'am:members': members,
    ...(since === undefined ? {} : { 'am:memberSince': since }),
  };
}
const addCarol = seq => membership(alice, 'Add', carol, seq, [alice, bob, carol], { ...initial, [carol]: seq });
const removeCarol = seq => membership(alice, 'Remove', carol, seq, [alice, bob], initial);
const leave = (seq, admission) => membership(carol, 'Remove', carol, seq, [alice, bob], admission);

describe('persisted roster after independent deliveries', () => {
  let sqlite, env, user;
  beforeEach(() => {
    sqlite = new DatabaseSync(':memory:');
    for (const name of readdirSync(migrations).filter(name => name.endsWith('.sql')).sort()) {
      sqlite.exec(readFileSync(new URL(name, migrations), 'utf8'));
    }
    sqlite.exec("INSERT INTO users (id, handle, email, name, pw_hash, pw_salt, created_at) VALUES (1,'bob','bob@example.test','Bob','','','2026-11-17')");
    for (const actor of [alice, carol]) sqlite.prepare("INSERT INTO rules VALUES (1, ?, 'allow', '2026-11-17')").run(actor);
    user = sqlite.prepare('SELECT * FROM users WHERE id=1').get();
    env = { DB: databaseBinding(sqlite), SITE_URL: new URL(bob).origin };
  });
  afterEach(() => sqlite.close());

  async function deliver(activity) {
    const pending = [];
    const status = await receive(env, { waitUntil: promise => pending.push(promise) }, user, validateActivity(activity));
    await Promise.all(pending);
    return status;
  }
  function members() {
    const row = sqlite.prepare('SELECT members FROM threads WHERE user_id=? AND uri=?').get(user.id, thread);
    return row ? JSON.parse(row.members).sort() : null;
  }

  it.each([true, false])('converges when the newer creator snapshot arrives first (admission markers: %s)', async tagged => {
    const add = addCarol(2), remove = removeCarol(3);
    if (!tagged) {
      delete add['am:memberSince'];
      delete remove['am:memberSince'];
    }
    await deliver(initialNote);
    await deliver(remove);
    await deliver(add);
    expect(members()).toEqual([alice, bob].sort());
    expect(await deliver(add)).toBe('duplicate');
    expect(sqlite.prepare('SELECT COUNT(*) AS n FROM inbox_queue').get().n).toBe(3);
  });

  it('converges when independent deliveries overlap', async () => {
    await deliver(initialNote);
    await Promise.all([deliver(addCarol(2)), deliver(removeCarol(3))]);
    expect(members()).toEqual([alice, bob].sort());
  });

  it('applies a delayed creator roster even after a newer ordinary Note', async () => {
    await deliver(initialNote);
    const laterNote = structuredClone(initialNote);
    laterNote.id += '-later';
    laterNote.object.id += '-later';
    laterNote.object['am:seq'] = 3;
    await deliver(laterNote);
    await deliver(addCarol(2));
    expect(members()).toEqual([alice, bob, carol].sort());
  });

  it('keeps a re-admission when a self-leave for the earlier admission arrives later', async () => {
    const { add, leave: oldLeave, readd } = vectors.membership_order;
    await deliver(initialNote);
    await deliver(add);
    await deliver(readd);
    await deliver(oldLeave);
    expect(members()).toEqual([alice, bob, carol].sort());
    const currentLeave = leave(2, readd['am:seq']);
    await deliver(currentLeave);
    expect(members()).toEqual([alice, bob].sort());
    expect(await deliver(currentLeave)).toBe('duplicate');
  });

  it('remembers a leave that arrives before the local copy of the group', async () => {
    await deliver(leave(1, 2));
    expect(members()).toBeNull();
    await deliver(addCarol(2));
    expect(members()).toEqual([alice, bob].sort());
    await deliver(addCarol(4));
    expect(members()).toEqual([alice, bob, carol].sort());
  });

  it.each([true, false])('preserves independent joins and leaves (leave first: %s)', async leaveFirst => {
    const dave = 'https://d.example/users/dave';
    await deliver(initialNote);
    await deliver(addCarol(2));
    const join = membership(alice, 'Add', dave, 3, [alice, bob, carol, dave], { ...initial, [carol]: 2, [dave]: 3 });
    const departed = leave(1, 2);
    for (const event of leaveFirst ? [departed, join] : [join, departed]) await deliver(event);
    expect(members()).toEqual([alice, bob, dave].sort());
  });

  it('rechecks the audience at commit after an encrypted draft has passed validation', async () => {
    await deliver(initialNote);
    sqlite.prepare('INSERT INTO seqs(user_id,thread,actor,last) VALUES(1,?,?,5)').run(thread, bob);
    const now = new Date().toISOString();
    sqlite.prepare('INSERT INTO actor_cache VALUES(?,?,?)').run(alice, JSON.stringify(vectors.actor.response), now);
    const publicKey = Buffer.from(vectors.x25519_key.public, 'hex').toString('base64url');
    sqlite.prepare('INSERT INTO enc_keys(user_id,n,public_key,created_at) VALUES(1,1,?,?)').run(publicKey, now);
    env.FILES = { put: async () => {} };
    const { checked } = await encryptAndSend({
      prepare: args => prepare(env, {}, user, args),
      upload: bytes => uploadAttachment(env, user, bytes),
      send: body => checkSend(env, user, body),
    }, { threadId: thread }, {
      text: 'Review the agenda.',
      files: [{ name: 'agenda.txt', mediaType: 'text/plain', bytes: Buffer.from('Agenda') }],
    });
    expect(checked.recipients.map(recipient => recipient.actor)).toEqual([alice]);
    expect(checked.attEntries).toHaveLength(1);
    await deliver(addCarol(2));
    sqlite.prepare('DELETE FROM rules WHERE subject=?').run(alice);
    await expect(commitSend(env, {}, user, checked)).rejects.toMatchObject({ status: 409, code: 'membership_changed' });
    expect(sqlite.prepare("SELECT id FROM messages WHERE direction='out'").all()).toEqual([]);
    expect(sqlite.prepare('SELECT id FROM deliveries').all()).toEqual([]);
    expect(sqlite.prepare('SELECT actor FROM attachment_grants').all()).toEqual([]);
    expect(sqlite.prepare('SELECT subject FROM rules WHERE subject=?').all(alice)).toEqual([]);
    expect(sqlite.prepare('SELECT sent_result FROM drafts WHERE note_id=?').get(checked.noteId).sent_result).toBeNull();
    expect(sqlite.prepare('SELECT last FROM seqs WHERE user_id=1 AND thread=? AND actor=?').get(thread, bob).last).toBe(5);
  });

  it('rejects a creator snapshot above the wire byte limit before writing the edit', async () => {
    const uri = bob + '/threads/project';
    const peers = Array.from({ length: MAX_GROUP - 2 }, (_, i) => `https://peers.example/users/${i}/${'a'.repeat(1950)}`);
    const roster = [bob, ...peers];
    expect(roster.every(isUrl)).toBe(true);
    const now = new Date().toISOString();
    sqlite.prepare('INSERT INTO threads(user_id,uri,creator,members,created_at,updated_at) VALUES(1,?,?,?,?,?)')
      .run(uri, bob, JSON.stringify(roster), now, now);
    const changes = sqlite.prepare('SELECT total_changes() AS n');
    const before = changes.get().n;
    await expect(changeMembers(env, {}, user, { uri, remove: [peers[0]] })).rejects.toMatchObject({ status: 413, code: 'too_large' });
    expect(changes.get().n).toBe(before);
  });

  it('applies an older peer’s self-leave to its current admission alone', async () => {
    const dave = 'https://d.example/users/dave';
    await deliver(initialNote);
    const oldAdd = addCarol(2);
    delete oldAdd['am:memberSince'];
    await deliver(oldAdd);
    // Dave joined before Carol learned of him. Her local snapshot still lists only Alice and Bob.
    await deliver(membership(alice, 'Add', dave, 3, [alice, bob, carol, dave], undefined));
    await deliver(leave(1, undefined));
    expect(members()).toEqual([alice, bob, dave].sort());
  });
});

it('upgrades and reopens a populated 0.3 database with its pending work intact', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'agent-mail-upgrade-'));
  const sqlite = new DatabaseSync(join(dir, 'inbox.sqlite'));
  try {
    for (const name of ['0001_init.sql', '0002_agents.sql']) sqlite.exec(readFileSync(new URL(name, migrations), 'utf8'));
    const dave = 'https://d.example/users/dave';
    const now = initialNote.published;
    sqlite.exec("INSERT INTO users (id,handle,email,name,pw_hash,pw_salt,created_at) VALUES (1,'bob','bob@example.test','Bob','','','2026-11-17')");
    sqlite.prepare('INSERT INTO threads(user_id,uri,creator,members,created_at,updated_at) VALUES (1,?,?,?,?,?)')
      .run(thread, alice, JSON.stringify([alice, bob, dave]), now, now);
    const oldAdd = membership(alice, 'Add', carol, 2, [alice, bob, carol]);
    const addedDave = membership(alice, 'Add', dave, 3, [alice, bob, carol, dave]);
    const left = leave(1, undefined);
    const laterNote = structuredClone(initialNote);
    laterNote.object['am:seq'] = 7;
    const insert = sqlite.prepare(`INSERT INTO messages(user_id,direction,activity_id,type,note_id,thread,actor,activity,published,state,received_at)
      VALUES (1,'in',?,?,?,?,?,?,?,'queued',?)`);
    for (const event of [oldAdd, addedDave, left, laterNote]) {
      const row = insert.run(event.id, event.type, event.object?.id ?? null, thread, event.actor, JSON.stringify(event), now, now);
      sqlite.prepare('INSERT INTO inbox_queue(user_id,message_id,created_at) VALUES(1,?,?)').run(row.lastInsertRowid, now);
    }
    sqlite.prepare('INSERT INTO seqs VALUES (1,?,?,7)').run(thread, alice);
    const noteId = bob + '/notes/draft';
    const recipients = [alice, carol, dave].map(actor => ({ actor, inbox: actor + '/inbox', keyId: actor + '#enc-1', also: [] }));
    sqlite.prepare(`INSERT INTO drafts(note_id,user_id,thread,recipients,members,seq,new_thread,expires_at)
      VALUES (?,1,?,?,?,1,0,'9999-01-01T00:00:00Z')`).run(noteId, thread, JSON.stringify({ activityId: bob + '/activities/draft', recipients }), JSON.stringify([alice, bob, carol, dave]));
    sqlite.exec(readFileSync(new URL('0003_membership.sql', migrations), 'utf8'));
    sqlite.close();
    sqlite.open();
    const env = { DB: databaseBinding(sqlite), SITE_URL: new URL(bob).origin };
    const user = sqlite.prepare('SELECT * FROM users WHERE id=1').get();
    const saved = sqlite.prepare('SELECT members, member_since, membership_seq FROM threads WHERE uri=?').get(thread);
    expect(JSON.parse(saved.members)).toEqual([alice, bob, dave]);
    expect(saved.membership_seq).toBe(3);
    expect(JSON.parse(saved.member_since)).toEqual({ ...initial, [dave]: 3 });
    expect(sqlite.prepare('SELECT member_since FROM thread_leaves WHERE actor=?').get(carol).member_since).toBe(2);
    expect(await receive(env, {}, user, validateActivity(left))).toBe('duplicate');
    const queued = sqlite.prepare('SELECT m.activity_id FROM inbox_queue q JOIN messages m ON m.id=q.message_id ORDER BY q.cursor').all();
    expect(queued.map(row => row.activity_id)).toEqual([oldAdd.id, addedDave.id, left.id, laterNote.id]);
    await expect(checkSend(env, user, { noteId })).rejects.toMatchObject({ status: 409, code: 'membership_changed' });
  } finally {
    if (sqlite.isOpen) sqlite.close();
    rmSync(dir, { recursive: true, force: true });
  }
});
