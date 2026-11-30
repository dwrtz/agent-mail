use super::outbox::{stmt, Statement};
use crate::runtime::{now, App};
use anyhow::Result;
use serde_json::{json, Value};

/// Stable grant, incoming Note and caller-generated key for one intended reply.
#[derive(Clone)]
pub(super) struct ReplyOperation {
    pub token_id: i64,
    pub parent: String,
    pub key: String,
}

pub(super) async fn outcome(app: &App, user: i64, op: &ReplyOperation) -> Result<Option<Value>> {
    loop {
        let now = now();
        let row = app.first(
            "SELECT r.note_id, r.thread, r.approval_id, r.reason, r.status, r.result,
                r.status = 'pending_approval' AND a.status = 'pending' AND a.expires_at < ?5 AS past_due
             FROM reply_receipts r LEFT JOIN approvals a ON a.id = r.approval_id
             WHERE r.user_id = ?1 AND r.token_id = ?2 AND r.parent_note = ?3 AND r.reply_key = ?4",
            json!([user, op.token_id, op.parent, op.key, now])
        ).await?;
        if row.is_null() {
            return Ok(None);
        }
        let mut status = &row["status"];
        let expired = json!("expired");
        if row["past_due"] == 1 {
            let changed = app.run("UPDATE approvals SET status='expired', decided_at=?1 WHERE id=?2 AND status='pending' AND expires_at < ?1",
                json!([now, row["approval_id"]])).await?;
            if changed["meta"]["changes"] == 0 {
                continue;
            }
            status = &expired;
        }
        let mut result: Value = row["result"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        result["status"] = status.clone();
        result["noteId"] = row["note_id"].clone();
        result["threadId"] = row["thread"].clone();
        result["duplicate"] = json!(true);
        if !row["approval_id"].is_null() {
            result["approvalId"] = row["approval_id"].clone();
            result["reason"] = row["reason"].clone();
        }
        return Ok(Some(result));
    }
}

pub(super) async fn for_note(app: &App, user: i64, note: &str) -> Result<Option<ReplyOperation>> {
    let row = app.first(
        "SELECT reply_token_id AS token, in_reply_to AS parent, reply_key AS key FROM drafts
           WHERE user_id=?1 AND note_id=?2 AND reply_key IS NOT NULL
         UNION ALL SELECT token_id, parent_note, reply_key FROM reply_receipts WHERE user_id=?1 AND note_id=?2 LIMIT 1",
        json!([user, note])
    ).await?;
    Ok((!row.is_null()).then(|| ReplyOperation {
        token_id: row["token"].as_i64().unwrap_or_default(),
        parent: row["parent"].as_str().unwrap_or_default().into(),
        key: row["key"].as_str().unwrap_or_default().into(),
    }))
}

pub(super) fn commit(
    user: i64,
    op: &ReplyOperation,
    note: &str,
    thread: &str,
    result: &Value,
) -> Statement {
    stmt("INSERT INTO reply_receipts (user_id, token_id, parent_note, reply_key, note_id, thread, status, result)
         VALUES (?, ?, ?, ?, ?, ?, 'sent', ?)", json!([user, op.token_id, op.parent, op.key, note, thread, result.to_string()]))
}

pub(super) fn hold(
    user: i64,
    op: &ReplyOperation,
    note: &str,
    thread: &str,
    reason: &str,
) -> Statement {
    stmt("INSERT INTO reply_receipts (user_id, token_id, parent_note, reply_key, note_id, thread, status, approval_id, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending_approval',
           (SELECT id FROM approvals WHERE user_id=?1 AND token_id=?2 AND kind='send' AND ref=?5 ORDER BY id DESC LIMIT 1), ?7)",
         json!([user, op.token_id, op.parent, op.key, note, thread, reason]))
}

pub(super) fn complete(user: i64, note: &str, result: &Value) -> Statement {
    stmt("UPDATE reply_receipts SET status=CASE WHEN status='pending_approval' THEN 'sent' ELSE NULL END,
          result=? WHERE user_id=? AND note_id=?", json!([result.to_string(), user, note]))
}
