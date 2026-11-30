import { Env, parseJson } from './env';
import { Inbound, threadCreator } from '../shared/activity';

interface ThreadRow {
  id: number; uri: string; creator: string | null; members: string;
  membership_seq: number; member_since: string;
}
export async function getThread(env: Env, userId: number, uri: string) {
  const t = await env.DB.prepare('SELECT id, uri, creator, members, membership_seq, member_since FROM threads WHERE user_id = ? AND uri = ?')
    .bind(userId, uri).first<ThreadRow>();
  if (!t) return null;
  const list = parseJson<string[]>(t.members, []);
  const stored = parseJson<Record<string, number>>(t.member_since, {});
  return { ...t, list, memberSince: Object.fromEntries(list.map(actor => [actor, stored[actor] ?? 0])) as Record<string, number> };
}
type Thread = Awaited<ReturnType<typeof getThread>>;
type Membership = Extract<Inbound, { type: 'Add' | 'Remove' }>;

/** Compute the recipient's effective roster inside the transaction. Even a
 * leave received before the first snapshot suppresses exactly its own admission. */
function storeRoster(db: D1Database, user: number, uri: string, creator: string | null, members: string[],
  generations: Record<string, number>, revision: number, now: string) {
  return db.prepare(`WITH candidates AS (
    SELECT m.value AS actor, COALESCE(g.value, (
      SELECT max(l.member_since) FROM thread_leaves l
      WHERE l.user_id = ?1 AND l.thread = ?2 AND l.actor = m.value AND l.member_since <= ?6
    ), 0) AS generation
    FROM json_each(?4) m LEFT JOIN json_each(?5) g ON g.key = m.value
    ORDER BY m.key
  )
  INSERT INTO threads (user_id, uri, creator, members, member_since, membership_seq, created_at, updated_at)
  SELECT ?1, ?2, ?3, json_group_array(actor), json_group_object(actor, generation), ?6, ?7, ?7 FROM candidates c
  WHERE NOT EXISTS (SELECT 1 FROM thread_leaves l
    WHERE l.user_id = ?1 AND l.thread = ?2 AND l.actor = c.actor AND l.member_since = c.generation)
  ON CONFLICT(user_id, uri) DO UPDATE SET members = excluded.members, member_since = excluded.member_since,
    membership_seq = excluded.membership_seq, updated_at = excluded.updated_at`)
    .bind(user, uri, creator, JSON.stringify(members), JSON.stringify(generations), revision, now);
}

export function recordRoster(db: D1Database, user: number, uri: string, thread: Thread,
  act: Membership | Extract<Inbound, { type: 'Create' }>, now: string): D1PreparedStatement[] {
  const creator = thread?.creator ?? threadCreator(uri);
  if (act.type === 'Create') {
    if (thread) return [db.prepare('UPDATE threads SET updated_at = ? WHERE id = ?').bind(now, thread.id)];
    // A provisional roster has revision zero; the SQL can match only a
    // tombstone for generation zero, never one for a later admission.
    return [storeRoster(db, user, uri, creator, [...new Set([act.actor, ...act.to])], {}, 0, now)];
  }
  const since = act.raw['am:memberSince'];
  if (act.actor === creator) {
    if (thread && act.seq <= thread.membership_seq) return [];
    // Legacy full lists omit join generations. Preserve known admissions and
    // treat only an explicit Add of this actor as a fresh one.
    const generations = since ?? { ...thread?.memberSince, ...(act.type === 'Add' ? { [act.object]: act.seq } : {}) };
    return [storeRoster(db, user, uri, creator, [...new Set(act.members)], generations, act.seq, now)];
  }
  // Authority for changing someone else's membership was checked by receive().
  const generation: number = since ?? thread?.memberSince[act.actor] ?? 0;
  const writes = [db.prepare('INSERT OR IGNORE INTO thread_leaves (user_id, thread, actor, member_since) VALUES (?, ?, ?, ?)')
    .bind(user, uri, act.actor, generation)];
  if (thread && thread.memberSince[act.actor] === generation) {
    const members = thread.list.filter(actor => actor !== act.actor);
    const remaining = Object.fromEntries(members.map(actor => [actor, thread.memberSince[actor]]));
    writes.push(db.prepare('UPDATE threads SET members = ?, member_since = ?, updated_at = ? WHERE id = ?')
      .bind(JSON.stringify(members), JSON.stringify(remaining), now, thread.id));
  }
  return writes;
}
