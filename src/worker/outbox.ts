// Sending (R5), group membership changes (R9), read receipts (R11) and the delivery queue consumer.
import { Env, HttpError, nowIso, isoIn, actorUrl, UserRow, userById, parseJson, QueueMsg } from './env';
import { resolveAddress, encKeyFromDoc, fetchActor, signedFetch, ActorDoc, SEND_MAX_AGE_MS } from './federation';
import { ACTIVITY_CONTEXT, ENCRYPTED_PLACEHOLDER, MAX_GROUP, MAX_ATTACHMENTS, MAX_CLIENT_KEYS, MAX_INBOX_BODY, isUrl } from '../shared/activity';
import { replyKeySchema, type MessageTarget } from '../shared/client';
import { HPKE_IDS, HPKE_INFO } from '../shared/e2ee';
import { b64url, te } from '../shared/enc';
import { encKeys, clientKeys } from './keys';
import { getThread } from './membership';
import { completeApprovedReply, commitReplyReceipt, getReplyOutcome, type ReplyOperation } from './reply-receipts';
import { isMembershipConflict, membershipGuard } from './membership-guard';

const uuid = () => crypto.randomUUID();
const validReplyKey = new RegExp(replyKeySchema.pattern);

interface KeyRef { keyId: string; publicKey: string }
export async function resolveMany(env: Env, ctx: ExecutionContext, to: string[]) {
  if (!Array.isArray(to) || to.length === 0) throw new HttpError(400, 'bad_request', 'to must list at least one handle or actor URL');
  const out = [];
  for (const t of to) {
    if (typeof t !== 'string') throw new HttpError(400, 'bad_request', 'to entries must be strings');
    const doc = await resolveAddress(env, ctx, t, SEND_MAX_AGE_MS);
    const k = encKeyFromDoc(doc);
    out.push({
      actor: doc.id, handle: `${doc.preferredUsername ?? ''}@${new URL(doc.id).host}`, name: doc.name ?? doc.preferredUsername ?? '', inbox: doc.inbox,
      keyId: k?.keyId ?? null, publicKey: k ? b64url(k.publicKey) : null,
      alsoKeys: (k?.also ?? []).map(a => ({ keyId: a.keyId, publicKey: b64url(a.publicKey) })) as KeyRef[],
    });
  }
  return out;
}

/** The user's own key for the sender's copy, plus their agents' client keys. */
async function myEncKey(env: Env, u: UserRow) {
  const ks = await encKeys(env, u.id);
  if (!ks.length) throw new HttpError(422, 'no_encryption_key', 'set up your encryption key first');
  const actor = actorUrl(env, u.handle);
  const k = ks[ks.length - 1];
  const alsoKeys: KeyRef[] = (await clientKeys(env, u.id)).slice(0, MAX_CLIENT_KEYS).map(c => ({ keyId: `${actor}#enc-${c.n}`, publicKey: c.public_key }));
  return { actor, keyId: `${actor}#enc-${k.n}`, publicKey: k.public_key, alsoKeys };
}

export async function prepare(env: Env, ctx: ExecutionContext, u: UserRow, body: MessageTarget, tokenId?: number) {
  let operation: ReplyOperation | undefined;
  if (body?.replyKey !== undefined) {
    if (typeof body.replyKey !== 'string' || !validReplyKey.test(body.replyKey)
        || !isUrl(body.replyTo) || body.to !== undefined || body.threadId !== undefined) {
      throw new HttpError(400, 'bad_request', 'Give replyTo and a replyKey of 1–128 ASCII letters, digits, or ._~-.');
    }
    if (tokenId === undefined) throw new HttpError(403, 'connector_required', 'A keyed reply needs a connector token or OAuth grant.');
    operation = { tokenId, parent: body.replyTo, key: body.replyKey };
    const outcome = await getReplyOutcome(env, u.id, operation);
    if (outcome) return { replyKey: operation.key, outcome };
  }
  const me = actorUrl(env, u.handle);
  const self = await myEncKey(env, u);
  let thread: string; let members: string[]; let inReplyTo: string | null = null; let newThread = false;
  let recipientDocs: Awaited<ReturnType<typeof resolveMany>>;
  if (body?.replyTo || body?.threadId) {
    if (body.replyTo) {
      const m = await env.DB.prepare(`SELECT thread FROM messages WHERE user_id = ? AND note_id = ? ${operation ? "AND direction = 'in' AND type = 'Create'" : ''}`).bind(u.id, body.replyTo).first<{ thread: string }>();
      if (!m) throw new HttpError(404, 'not_found', 'no such message');
      thread = m.thread; inReplyTo = body.replyTo;
    } else thread = body.threadId!;
    const t = await getThread(env, u.id, thread);
    if (!t) throw new HttpError(404, 'not_found', 'no such thread');
    if (!t.list.includes(me)) throw new HttpError(403, 'not_member', 'you are no longer a member of this thread');
    members = t.list;
    recipientDocs = await resolveMany(env, ctx, members.filter(x => x !== me));
  } else {
    recipientDocs = await resolveMany(env, ctx, body?.to ?? []);
    thread = `${me}/threads/${uuid()}`; newThread = true;
    members = [me, ...new Set(recipientDocs.map(r => r.actor).filter(a => a !== me))];
  }
  recipientDocs = recipientDocs.filter((r, i, a) => r.actor !== me && a.findIndex(x => x.actor === r.actor) === i);
  if (members.length > MAX_GROUP) throw new HttpError(422, 'group_too_large', `a thread has at most ${MAX_GROUP} members`);
  if (!recipientDocs.length) throw new HttpError(422, 'unknown_recipient', 'no recipients besides you');
  const missing = recipientDocs.filter(r => !r.keyId);
  if (missing.length) throw new HttpError(422, 'no_encryption_key', `${missing.map(m => m.handle).join(', ')} has not set up encryption yet`);
  const noteId = `${me}/notes/${uuid()}`;
  const activityId = `${me}/activities/${uuid()}`;
  const last = (await env.DB.prepare('SELECT last FROM seqs WHERE user_id = ? AND thread = ? AND actor = ?').bind(u.id, thread, me).first<{ last: number }>())?.last ?? 0;
  const seq = last + 1; // provisional: the real number is taken when the message is sent
  const recipients = recipientDocs.map(r => ({ actor: r.actor, handle: r.handle, inbox: r.inbox, keyId: r.keyId!, publicKey: r.publicKey!, alsoKeys: r.alsoKeys }));
  const stored = recipients.map(r => ({ actor: r.actor, inbox: r.inbox, keyId: r.keyId, also: r.alsoKeys.map(k => k.keyId) }));
  await env.DB.prepare('INSERT INTO drafts (note_id, user_id, thread, in_reply_to, recipients, members, seq, new_thread, expires_at, reply_token_id, reply_key) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)')
    .bind(noteId, u.id, thread, inReplyTo, JSON.stringify({ activityId, recipients: stored }), JSON.stringify(members), seq, newThread ? 1 : 0, isoIn(3600), operation?.tokenId ?? null, operation?.key ?? null).run();
  return {
    noteId, activityId, threadId: thread, inReplyTo, seq, members, ...(operation ? { replyKey: operation.key } : {}),
    recipients: recipients.map(r => ({ actor: r.actor, handle: r.handle, keyId: r.keyId, publicKey: r.publicKey, alsoKeys: r.alsoKeys })),
    self, info: HPKE_INFO, aadFormat: '<noteId>\\n<recipient actor>', suite: HPKE_IDS,
  };
}

interface Copy { keyId: string; enc: string; ct: string }
interface Payload { recipient?: string; keyId: string; enc: string; ct: string; copies?: Copy[] }
export interface SendBody { noteId: string; payloads: Payload[]; selfPayload: Payload; attachments?: { url: string; size: number; digest: string }[]; sensitive?: boolean }
interface DraftRecipient { actor: string; inbox: string; keyId: string; also?: string[] }
/** A send that passed every check and is ready to deliver. */
export interface Checked {
  replyOperation?: ReplyOperation;
  noteId: string; thread: string; inReplyTo: string | null; newThread: boolean; membersJson: string; activityId: string;
  recipients: DraftRecipient[]; byRecipient: Map<string, Payload>; selfPayload: Payload;
  attEntries: { id: string; ref: Record<string, unknown> }[];
}

const okBlock = (p: any) => p && typeof p.enc === 'string' && /^[A-Za-z0-9_-]{43}$/.test(p.enc) && typeof p.ct === 'string' && /^[A-Za-z0-9_-]{22,200000}$/.test(p.ct);
/** Copies must be sealed to keys the target actually lists; any subset (or none) is accepted. */
function okCopies(p: Payload, allowed: string[]): boolean {
  if (p.copies === undefined) return true;
  if (!Array.isArray(p.copies) || p.copies.length > MAX_CLIENT_KEYS) return false;
  const seen = new Set<string>();
  for (const c of p.copies) { if (!okBlock(c) || !allowed.includes(c.keyId) || seen.has(c.keyId)) return false; seen.add(c.keyId); }
  return true;
}

function noteActivity(me: string, c: Checked, p: Payload, recipient: string, o: { seq: number; published: string; agent: boolean }) {
  const to = (JSON.parse(c.membersJson) as string[]).filter(m => m !== me);
  return {
    '@context': ACTIVITY_CONTEXT, id: c.activityId, type: 'Create', actor: me, published: o.published, to,
    object: {
      id: c.noteId, type: 'Note', attributedTo: me, to, published: o.published, context: c.thread, inReplyTo: c.inReplyTo,
      content: ENCRYPTED_PLACEHOLDER, 'am:seq': o.seq,
      'am:encrypted': { kem: HPKE_IDS.kem, kdf: HPKE_IDS.kdf, aead: HPKE_IDS.aead, recipient, keyId: p.keyId, enc: p.enc, ct: p.ct },
      ...(p.copies?.length ? { 'am:copies': p.copies.map(x => ({ keyId: x.keyId, enc: x.enc, ct: x.ct })) } : {}),
      ...(o.agent ? { 'am:agent': true } : {}),
      ...(c.attEntries.length ? { attachment: c.attEntries.map(a => a.ref) } : {}),
    },
  };
}

/**
 * Checks a send against its draft. Returns the earlier answer when this draft was already sent
 * (so a retry after a lost response does not send twice), else everything needed to deliver it.
 */
export async function checkSend(env: Env, u: UserRow, body: SendBody): Promise<{ sent: any } | { checked: Checked }> {
  const me = actorUrl(env, u.handle);
  const d = await env.DB.prepare('SELECT * FROM drafts WHERE note_id = ? AND user_id = ?').bind(body?.noteId ?? '', u.id).first<any>();
  if (!d) throw new HttpError(404, 'not_found', 'no such draft; call prepare first');
  if (isSending(d.sent_result)) {
    // A call is delivering this draft right now. A mark older than a minute is one that died before writing anything.
    if (d.sent_result > staleMark()) throw new HttpError(409, 'send_in_progress', 'this message is being sent; ask again in a moment');
  } else if (d.sent_result) return { sent: { ...parseJson<any>(d.sent_result, {}), duplicate: true } };
  if (d.expires_at < nowIso()) throw new HttpError(410, 'draft_expired', 'the draft expired; prepare again');
  await checkDraftAudience(env, u.id, d);
  const { activityId, recipients } = JSON.parse(d.recipients) as { activityId: string; recipients: DraftRecipient[] };
  if (!Array.isArray(body.payloads) || body.payloads.length !== recipients.length) throw new HttpError(400, 'bad_request', 'one payload per recipient is required');
  const byRecipient = new Map<string, Payload>();
  for (const p of body.payloads) {
    const r = recipients.find(x => x.actor === p?.recipient);
    if (!r || !okBlock(p) || p.keyId !== r.keyId || !okCopies(p, r.also ?? [])) throw new HttpError(400, 'bad_request', `bad payload for ${p?.recipient}`);
    byRecipient.set(r.actor, p);
  }
  if (byRecipient.size !== recipients.length) throw new HttpError(400, 'bad_request', 'exactly one payload per recipient is required');
  const self = await myEncKey(env, u);
  if (!okBlock(body.selfPayload) || body.selfPayload.keyId !== self.keyId) throw new HttpError(400, 'bad_request', 'selfPayload must be encrypted to your latest key');
  if (!okCopies(body.selfPayload, self.alsoKeys.map(k => k.keyId))) throw new HttpError(400, 'bad_request', 'selfPayload copies must be sealed to your own client keys');
  const atts = body.attachments ?? [];
  if (!Array.isArray(atts) || atts.length > MAX_ATTACHMENTS) throw new HttpError(400, 'bad_request', `at most ${MAX_ATTACHMENTS} attachments`);
  const attEntries: Checked['attEntries'] = [];
  for (const a of atts) {
    const id = typeof a?.url === 'string' && a.url.startsWith(`${new URL(me).origin}/attachments/`) ? a.url.split('/').pop()! : '';
    const row = await env.DB.prepare('SELECT size, digest FROM attachments WHERE id = ? AND user_id = ?').bind(id, u.id).first<{ size: number; digest: string }>();
    if (!row || row.size !== a.size || row.digest !== a.digest) throw new HttpError(400, 'bad_request', `unknown attachment ${a?.url}`);
    attEntries.push({ id, ref: { type: 'Document', url: a.url, mediaType: 'application/octet-stream', 'am:size': row.size, 'am:digest': row.digest } });
  }
  const replyOperation = d.reply_key == null ? undefined : { tokenId: d.reply_token_id, parent: d.in_reply_to, key: d.reply_key };
  const checked: Checked = { replyOperation, noteId: d.note_id, thread: d.thread, inReplyTo: d.in_reply_to ?? null, newThread: !!d.new_thread, membersJson: d.members, activityId, recipients, byRecipient, selfPayload: body.selfPayload, attEntries };
  // Every receiving inbox takes at most 256 KiB; copies for several keys can push a long message over.
  for (const r of recipients) {
    const size = te.encode(JSON.stringify(noteActivity(me, checked, byRecipient.get(r.actor)!, r.actor, { seq: Number.MAX_SAFE_INTEGER, published: '2026-01-01T00:00:00Z', agent: true }))).length;
    if (size > MAX_INBOX_BODY) throw new HttpError(413, 'too_large', `the message is too large to deliver to ${r.actor} (${size} bytes with ${byRecipient.get(r.actor)!.copies?.length ?? 0} key copies); shorten it or send the text as an attachment`);
  }
  return { checked };
}

const isSending = (v: unknown): v is string => typeof v === 'string' && v.startsWith('sending:');
const staleMark = () => `sending:${new Date(Date.now() - 60_000).toISOString()}`;

// A draft fixes its complete audience, including the sender. Ignore list order
// so an equivalent snapshot does not invalidate already sealed ciphertext.
export const draftAudienceMatches = `EXISTS (
  SELECT 1 FROM threads WHERE user_id = ?1 AND uri = ?2
  AND json_array_length(members) = json_array_length(?3)
  AND NOT EXISTS (SELECT value FROM json_each(members) EXCEPT SELECT value FROM json_each(?3))
)`;
const staleAudience = () => new HttpError(409, 'membership_changed', 'The thread members changed. Prepare a new message and review its recipients.');

async function checkDraftAudience(env: Env, userId: number, draft: { new_thread: number; thread: string; members: string }) {
  if (draft.new_thread) return;
  const matches = await env.DB.prepare(`SELECT ${draftAudienceMatches} AS matches`).bind(userId, draft.thread, draft.members).first<number>('matches');
  if (!matches) throw staleAudience();
}

/**
 * Delivers a checked send: stores the sender's copy and queues one signed POST per recipient.
 * Everything is written in one D1 batch (all or nothing), so a failure leaves the draft unsent and
 * retryable; the queue messages go out after the batch, and cron re-queues any that were lost.
 * `allowNew`: add an allow rule for recipients that have none (what sending does for the owner).
 */
export async function deliver(env: Env, ctx: ExecutionContext, u: UserRow, c: Checked, o: { agent?: boolean; allowNew?: boolean; approved?: boolean } = {}) {
  const me = actorUrl(env, u.handle);
  // A new keyed send claims its operation inside the delivery transaction.
  // Other sends use the draft's existing claim, including an owner's approval.
  const newReply = o.approved ? undefined : c.replyOperation;
  const mark = newReply ? null : `sending:${nowIso()}`;
  if (mark !== null) {
    const claim = await env.DB.prepare("UPDATE drafts SET sent_result = ? WHERE note_id = ? AND user_id = ? AND (sent_result IS NULL OR (sent_result LIKE 'sending:%' AND sent_result < ?))")
      .bind(mark, c.noteId, u.id, staleMark()).run();
    if (!claim.meta.changes) throw new HttpError(409, 'send_in_progress', 'this message is already being sent');
  }
  let res: D1Result<{ id: number }>[];
  const result = { status: 'sent', noteId: c.noteId, threadId: c.thread, deliveries: c.recipients.map(r => ({ target: r.actor, status: 'queued' })) };
  try {
    const now = nowIso();
    const published = now.replace(/\.\d{3}Z$/, 'Z');
    // Fill the wire sequence from seqs inside the batch. A failed audience check or write
    // must not consume a sequence number, even if another send is waiting behind it.
    const make = (p: Payload, recipient: string) => JSON.stringify(noteActivity(me, c, p, recipient, { seq: 0, published, agent: !!o.agent }));
    const db = env.DB;
    const stmts: D1PreparedStatement[] = [
      c.newThread
        ? db.prepare(`INSERT INTO threads (user_id, uri, creator, members, member_since, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, (SELECT json_group_object(value, 0) FROM json_each(?4)), ?5, ?5)`).bind(u.id, c.thread, me, c.membersJson, now)
        : db.prepare('UPDATE threads SET updated_at = ? WHERE user_id = ? AND uri = ?').bind(now, u.id, c.thread),
      db.prepare(`INSERT INTO seqs (user_id, thread, actor, last) VALUES (?, ?, ?, 1)
          ON CONFLICT(user_id, thread, actor) DO UPDATE SET last = last + 1`).bind(u.id, c.thread, me),
      db.prepare(`INSERT INTO messages (user_id, direction, activity_id, type, note_id, thread, actor, activity, published, state, received_at)
          SELECT user_id, 'out', ?1, 'Create', ?2, thread, actor, json_set(?3, '$.object."am:seq"', last), ?4, 'sent', ?5
          FROM seqs WHERE user_id = ?6 AND thread = ?7 AND actor = ?8`).bind(c.activityId, c.noteId, make(c.selfPayload, me), published, now, u.id, c.thread, me),
    ];
    if (!c.newThread) stmts.unshift(membershipGuard(db, draftAudienceMatches, u.id, c.thread, c.membersJson));
    if (newReply) stmts.unshift(commitReplyReceipt(db, u.id, newReply, c.noteId, c.thread, result));
    if (o.approved && c.replyOperation) stmts.push(completeApprovedReply(db, u.id, c.noteId, result));
    const first = stmts.length;
    for (const r of c.recipients) {
      stmts.push(db.prepare(`INSERT INTO deliveries (user_id, message_id, target, inbox, body, status, updated_at)
          SELECT m.user_id, m.id, ?3, ?4, json_set(?5, '$.object."am:seq"', s.last), 'queued', ?6
          FROM messages m JOIN seqs s ON s.user_id = m.user_id AND s.thread = m.thread AND s.actor = m.actor
          WHERE m.user_id = ?1 AND m.direction = 'out' AND m.activity_id = ?2 RETURNING id`)
        .bind(u.id, c.activityId, r.actor, r.inbox, make(c.byRecipient.get(r.actor)!, r.actor), now));
    }
    for (const r of c.recipients) {
      for (const a of c.attEntries) stmts.push(db.prepare('INSERT OR IGNORE INTO attachment_grants (attachment_id, actor) VALUES (?, ?)').bind(a.id, r.actor));
      if (o.allowNew !== false) stmts.push(db.prepare("INSERT OR IGNORE INTO rules (user_id, subject, action, created_at) VALUES (?, ?, 'allow', ?)").bind(u.id, r.actor, now));
    }
    // Keep the draft for an hour as the record a retried send is answered from.
    stmts.push(db.prepare('UPDATE drafts SET sent_result = ?, expires_at = ? WHERE note_id = ? AND sent_result IS ?').bind(JSON.stringify(result), isoIn(3600), c.noteId, mark));
    res = (await db.batch<{ id: number }>(stmts)).slice(first, first + c.recipients.length);
  } catch (e) {
    // The batch rolled back. Free the draft so a retry can claim it.
    if (mark !== null) await env.DB.prepare('UPDATE drafts SET sent_result = NULL WHERE note_id = ? AND sent_result = ?').bind(c.noteId, mark).run().catch(() => {});
    if (isMembershipConflict(e)) throw staleAudience();
    throw e;
  }
  await wakeDeliveries(env, res);
  return result;
}

async function wakeDeliveries(env: Env, batches: D1Result<{ id: number }>[]) {
  for (const batch of batches) {
    for (const { id } of batch.results) {
      await env.DELIVERY.send({ kind: 'deliver', id }).catch(e => console.log(`[deliver] ${id} not queued, cron will: ${String(e).slice(0, 120)}`));
    }
  }
}

/** Check and deliver in one step (the owner in the web app, or an approved held send). */
export async function send(env: Env, ctx: ExecutionContext, u: UserRow, body: SendBody, o: { agent?: boolean; allowNew?: boolean; approved?: boolean } = {}) {
  const r = await checkSend(env, u, body);
  return 'sent' in r ? r.sent : deliver(env, ctx, u, r.checked, o);
}

/**
 * Looks the recipients of a draft up again and returns what a client needs to seal it: used when the
 * owner approves a held message, days later perhaps, so that it is sealed to the keys that are current then.
 */
export async function refreshDraft(env: Env, ctx: ExecutionContext, u: UserRow, noteId: string) {
  const d = await env.DB.prepare('SELECT * FROM drafts WHERE note_id = ? AND user_id = ?').bind(noteId, u.id).first<any>();
  if (!d || d.expires_at < nowIso()) throw new HttpError(410, 'draft_expired', 'the held message has expired');
  if (d.sent_result && !isSending(d.sent_result)) throw new HttpError(409, 'already_sent', 'this message was already sent');
  await checkDraftAudience(env, u.id, d);
  const stored = JSON.parse(d.recipients) as { activityId: string; recipients: DraftRecipient[] };
  const docs = await resolveMany(env, ctx, stored.recipients.map(r => r.actor));
  const missing = docs.filter(r => !r.keyId);
  if (missing.length) throw new HttpError(422, 'no_encryption_key', `${missing.map(m => m.handle).join(', ')} has no encryption key any more`);
  const recipients = docs.map(r => ({ actor: r.actor, handle: r.handle, keyId: r.keyId!, publicKey: r.publicKey!, alsoKeys: r.alsoKeys }));
  await env.DB.prepare('UPDATE drafts SET recipients = ? WHERE note_id = ?')
    .bind(JSON.stringify({ activityId: stored.activityId, recipients: docs.map(r => ({ actor: r.actor, inbox: r.inbox, keyId: r.keyId, also: r.alsoKeys.map(k => k.keyId) })) }), noteId).run();
  return { noteId, threadId: d.thread as string, seq: d.seq as number, recipients, self: await myEncKey(env, u) };
}

/** Deliveries that were written but never reached the queue (or whose queue message was lost): queue them again. */
export async function requeueStale(env: Env) {
  const rows = (await env.DB.prepare("SELECT id FROM deliveries WHERE status = 'queued' AND attempts = 0 AND updated_at < ? ORDER BY id LIMIT 50").bind(new Date(Date.now() - 10 * 60_000).toISOString()).all<{ id: number }>()).results;
  for (const r of rows) {
    await env.DB.prepare('UPDATE deliveries SET updated_at = ? WHERE id = ?').bind(nowIso(), r.id).run();
    await env.DELIVERY.send({ kind: 'deliver', id: r.id });
  }
}

async function queueDelivery(env: Env, userId: number, messageId: number, target: string, inbox: string, body: string) {
  const row = await env.DB.prepare("INSERT INTO deliveries (user_id, message_id, target, inbox, body, status, updated_at) VALUES (?, ?, ?, ?, ?, 'queued', ?) RETURNING id")
    .bind(userId, messageId, target, inbox, body, nowIso()).first<{ id: number }>();
  await env.DELIVERY.send({ kind: 'deliver', id: row!.id });
  return { target, status: 'queued' };
}

type MemberEdit = { type: 'Add' | 'Remove'; actor: string };
type Thread = NonNullable<Awaited<ReturnType<typeof getThread>>>;

/** Reserve sequence numbers, commit every intermediate snapshot and record its deliveries together. */
async function commitMemberEdits(env: Env, user: number, me: string, t: Thread, edits: MemberEdit[]) {
  const db = env.DB;
  const last = await db.prepare('SELECT last FROM seqs WHERE user_id = ? AND thread = ? AND actor = ?').bind(user, t.uri, me).first<number>('last') ?? 0;
  let seq = last, revision = t.membership_seq;
  const roster = new Map(t.list.map(actor => [actor, t.memberSince[actor]]));
  const now = nowIso(), published = now.replace(/\.\d{3}Z$/, 'Z');
  const writes = [membershipGuard(db, `EXISTS (SELECT 1 FROM threads WHERE id = ? AND members = ? AND member_since = ? AND membership_seq = ?)
    AND COALESCE((SELECT last FROM seqs WHERE user_id = ? AND thread = ? AND actor = ?), 0) = ?`,
    t.id, t.members, t.member_since, revision, user, t.uri, me, last)];
  const deliveries: number[] = [];
  for (const { type, actor } of edits) {
    const adding = type === 'Add';
    if (roster.has(actor) === adding) continue;
    if (adding && roster.size >= MAX_GROUP) throw new HttpError(422, 'group_too_large', `a thread has at most ${MAX_GROUP} members`);
    const admission = roster.get(actor);
    seq++;
    if (adding) roster.set(actor, seq);
    else roster.delete(actor);
    const members = [...roster.keys()];
    const to = (adding ? members : [...members, actor]).filter(target => target !== me);
    const id = `${me}/activities/${uuid()}`;
    const activity = { '@context': ACTIVITY_CONTEXT, id, type, actor: me, object: actor, target: t.uri, to,
      'am:members': members, 'am:seq': seq, 'am:memberSince': me === t.creator ? Object.fromEntries(roster) : admission, published };
    const wire = JSON.stringify(activity);
    if (te.encode(wire).length > MAX_INBOX_BODY) throw new HttpError(413, 'too_large', 'The membership update exceeds the inbox byte limit.');
    if (me === t.creator) revision = seq;
    else writes.push(db.prepare('INSERT OR IGNORE INTO thread_leaves (user_id, thread, actor, member_since) VALUES (?, ?, ?, ?)').bind(user, t.uri, me, admission!));
    writes.push(db.prepare(`INSERT INTO messages (user_id, direction, activity_id, type, thread, actor, activity, published, state, received_at)
      VALUES (?, 'out', ?, ?, ?, ?, ?, ?, 'sent', ?)`).bind(user, id, type, t.uri, me, wire, published, now));
    if (to.length) {
      // A peer may be offline when it leaves. Resolve its inbox on delivery so
      // the other members can commit and learn the change independently.
      deliveries.push(writes.length);
      writes.push(db.prepare(`INSERT INTO deliveries (user_id, message_id, target, inbox, body, status, updated_at)
        SELECT m.user_id, m.id, j.value, '', m.activity, 'queued', ?1
        FROM messages m, json_each(?2) j WHERE m.user_id = ?3 AND m.direction = 'out' AND m.activity_id = ?4 RETURNING id`)
        .bind(now, JSON.stringify(to), user, id));
    }
  }
  if (seq === last) return { members: t.list };
  const members = [...roster.keys()];
  writes.push(db.prepare('UPDATE threads SET members = ?, member_since = ?, membership_seq = ?, updated_at = ? WHERE id = ?')
    .bind(JSON.stringify(members), JSON.stringify(Object.fromEntries(roster)), revision, now, t.id),
    db.prepare(`INSERT INTO seqs (user_id, thread, actor, last) VALUES (?, ?, ?, ?)
      ON CONFLICT(user_id, thread, actor) DO UPDATE SET last = excluded.last`).bind(user, t.uri, me, seq));
  const results = await db.batch<{ id: number }>(writes);
  await wakeDeliveries(env, deliveries.map(index => results[index]));
  return { members };
}

/** Add / Remove members (creator), or leave (anyone). */
export async function changeMembers(env: Env, ctx: ExecutionContext, u: UserRow, body: { uri: string; add?: string[]; remove?: string[] }) {
  const me = actorUrl(env, u.handle);
  const current = async () => {
    const t = await getThread(env, u.id, body?.uri ?? '');
    if (!t) throw new HttpError(404, 'not_found', 'no such thread');
    if (!t.list.includes(me)) throw new HttpError(403, 'not_member', 'you are not a member');
    return t;
  };
  let thread = await current();
  const edits: MemberEdit[] = [];
  for (const group of [body.add ?? [], body.remove ?? []]) {
    if (!Array.isArray(group) || !group.every(item => typeof item === 'string')) throw new HttpError(400, 'bad_request', 'add and remove must be lists of addresses');
  }
  if (body.add?.length && thread.creator !== me) throw new HttpError(403, 'not_thread_owner', 'only the creator can add members');
  for (const address of body.add ?? []) {
    const doc = await resolveAddress(env, ctx, address);
    edits.push({ type: 'Add', actor: doc.id });
  }
  for (const address of body.remove ?? []) {
    const actor = isUrl(address) ? address : (await resolveAddress(env, ctx, address)).id;
    if (actor !== me && thread.creator !== me) throw new HttpError(403, 'not_thread_owner', 'only the creator can remove others');
    edits.push({ type: 'Remove', actor });
  }
  // Finish any other requested changes before the creator leaves.
  const selfLeave = (e: MemberEdit) => Number(e.type === 'Remove' && e.actor === me);
  edits.sort((a, b) => selfLeave(a) - selfLeave(b));
  for (let attempt = 0; attempt < 4; attempt++) {
    try { return await commitMemberEdits(env, u.id, me, thread, edits); }
    catch (e) { if (!isMembershipConflict(e)) throw e; }
    thread = await current();
  }
  throw new HttpError(409, 'membership_changed', 'Another membership change is in progress. Retry the requested change.');
}

export async function markRead(env: Env, ctx: ExecutionContext, u: UserRow, noteIds: string[]) {
  if (!Array.isArray(noteIds)) throw new HttpError(400, 'bad_request', 'noteIds must be an array');
  const me = actorUrl(env, u.handle);
  let marked = 0, receiptsSent = 0;
  for (const n of noteIds.slice(0, 200)) {
    const m = await env.DB.prepare("SELECT id, actor FROM messages WHERE user_id = ? AND direction = 'in' AND note_id = ? AND type = 'Create' AND read_at IS NULL").bind(u.id, n).first<{ id: number; actor: string }>();
    if (!m) continue;
    await env.DB.prepare('UPDATE messages SET read_at = ? WHERE id = ?').bind(nowIso(), m.id).run();
    marked++;
    if (u.read_receipts) {
      const doc = await fetchActor(env, ctx, m.actor).catch(() => null as ActorDoc | null);
      if (!doc) continue;
      const act = { '@context': ACTIVITY_CONTEXT, id: `${me}/activities/${uuid()}`, type: 'Read', actor: me, object: n, to: [m.actor], published: nowIso().replace(/\.\d{3}Z$/, 'Z') };
      await queueDelivery(env, u.id, m.id, m.actor, doc.inbox, JSON.stringify(act));
      receiptsSent++;
    }
  }
  return { marked, receiptsSent };
}

const RETRYABLE = (s: number) => s >= 500 || s === 408 || s === 429;

export async function consume(batch: MessageBatch<QueueMsg>, env: Env, ctx: ExecutionContext) {
  for (const m of batch.messages) {
    const body = m.body;
    try {
      if (body.kind === 'doorbell') {
        const { doorbell } = await import('./inboxq');
        await doorbell(env, ctx, body.userId, true);
        m.ack(); continue;
      }
      const d = await env.DB.prepare('SELECT * FROM deliveries WHERE id = ?').bind(body.id).first<any>();
      if (!d || d.status !== 'queued') { m.ack(); continue; }
      const u = await userById(env, d.user_id);
      if (!u) { m.ack(); continue; }
      const attempts = d.attempts + 1;
      let status = 0, err = '';
      try {
        const inbox = d.inbox || (await fetchActor(env, ctx, d.target)).inbox;
        const res = await signedFetch(env, ctx, u, 'POST', inbox, d.body);
        status = res.status;
        if (status >= 300) err = `${status} ${(await res.text()).slice(0, 300)}`;
      } catch (e) { err = String(e).slice(0, 300); }
      if (status >= 200 && status < 300) {
        await env.DB.prepare("UPDATE deliveries SET status = 'delivered', attempts = ?, last_error = NULL, updated_at = ? WHERE id = ?").bind(attempts, nowIso(), d.id).run();
        m.ack();
      } else if ((status === 0 || RETRYABLE(status)) && attempts < 8) {
        await env.DB.prepare('UPDATE deliveries SET attempts = ?, last_error = ?, updated_at = ? WHERE id = ?').bind(attempts, err, nowIso(), d.id).run();
        m.retry({ delaySeconds: Math.min(30 * 2 ** (attempts - 1), 3600) });
      } else {
        await env.DB.prepare("UPDATE deliveries SET status = 'failed', attempts = ?, last_error = ?, updated_at = ? WHERE id = ?").bind(attempts, err, nowIso(), d.id).run();
        console.log(`[deliver] ${d.id} failed: ${err.slice(0, 120)}`);
        m.ack();
      }
    } catch (e) {
      console.log('[queue] error', String(e).slice(0, 200));
      m.retry({ delaySeconds: 60 });
    }
  }
}
