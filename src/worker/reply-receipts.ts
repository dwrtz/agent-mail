import { nowIso, parseJson, type Env } from './env';

export interface ReplyOperation { tokenId: number; parent: string; key: string }
interface Receipt {
  note_id: string; thread: string; approval_id: number | null;
  reason: string | null; status: string; result: string | null; past_due: number;
}

/** Look up the original submission, including after the draft and approval are cleaned up. */
export async function getReplyOutcome(env: Env, userId: number, op: ReplyOperation): Promise<Record<string, unknown> | null> {
  const now = nowIso();
  const r = await env.DB.prepare(`SELECT r.note_id, r.thread, r.approval_id, r.reason, r.status, r.result,
      r.status = 'pending_approval' AND a.status = 'pending' AND a.expires_at < ?5 AS past_due
    FROM reply_receipts r LEFT JOIN approvals a ON a.id = r.approval_id
    WHERE r.user_id = ?1 AND r.token_id = ?2 AND r.parent_note = ?3 AND r.reply_key = ?4`)
    .bind(userId, op.tokenId, op.parent, op.key, now).first<Receipt>();
  if (!r) return null;
  if (r.past_due) {
    // Make an observed expiration final even when cron has not run yet.
    const expired = await env.DB.prepare("UPDATE approvals SET status = 'expired', decided_at = ?1 WHERE id = ?2 AND status = 'pending' AND expires_at < ?1")
      .bind(now, r.approval_id).run();
    if (!expired.meta.changes) return getReplyOutcome(env, userId, op);
    r.status = 'expired';
  }
  return {
    ...parseJson<Record<string, unknown>>(r.result, {}), status: r.status, noteId: r.note_id, threadId: r.thread,
    ...(r.approval_id === null ? {} : { approvalId: r.approval_id, reason: r.reason }), duplicate: true,
  };
}

/** A raw send names only its draft. Retain the winning Note's grant binding after draft cleanup. */
export function replyOperationForNote(db: D1Database, userId: number, noteId: string) {
  return db.prepare(`SELECT reply_token_id AS tokenId, in_reply_to AS parent, reply_key AS key
      FROM drafts WHERE user_id = ?1 AND note_id = ?2 AND reply_key IS NOT NULL
    UNION ALL SELECT token_id AS tokenId, parent_note AS parent, reply_key AS key
      FROM reply_receipts WHERE user_id = ?1 AND note_id = ?2 LIMIT 1`)
    .bind(userId, noteId).first<ReplyOperation>();
}

export function commitReplyReceipt(db: D1Database, userId: number, op: ReplyOperation, noteId: string, threadId: string, result: Record<string, unknown>) {
  return db.prepare(`INSERT INTO reply_receipts (user_id, token_id, parent_note, reply_key, note_id, thread, status, result)
    VALUES (?, ?, ?, ?, ?, ?, 'sent', ?)`).bind(userId, op.tokenId, op.parent, op.key, noteId, threadId, JSON.stringify(result));
}

/** The approval inserted by this transaction is the newest for its draft and grant. */
export function commitHeldReply(db: D1Database, userId: number, op: ReplyOperation, noteId: string, threadId: string, reason: string) {
  return db.prepare(`INSERT INTO reply_receipts (user_id, token_id, parent_note, reply_key, note_id, thread, status, approval_id, reason)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending_approval',
      (SELECT id FROM approvals WHERE user_id = ?1 AND token_id = ?2 AND kind = 'send' AND ref = ?5 ORDER BY id DESC LIMIT 1), ?7)`)
    .bind(userId, op.tokenId, op.parent, op.key, noteId, threadId, reason);
}

export function completeApprovedReply(db: D1Database, userId: number, noteId: string, result: Record<string, unknown>) {
  // If a stale owner's claim lost to a terminal decision, the status constraint
  // aborts the delivery transaction. Unkeyed messages have no matching receipt.
  return db.prepare(`UPDATE reply_receipts SET status = CASE WHEN status = 'pending_approval' THEN 'sent' ELSE NULL END,
    result = ? WHERE user_id = ? AND note_id = ?`).bind(JSON.stringify(result), userId, noteId);
}
