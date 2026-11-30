use super::{id, string};
use crate::runtime::{err, iso_in, now, App};
use anyhow::Result;
use serde_json::{json, Value};
use url::Url;
use worker::{Headers, Method, Request, RequestInit};

const UNACKED:&str="q.user_id=?1 AND q.cursor>COALESCE((SELECT upto FROM consumers WHERE user_id=?1 AND consumer=?2),0) AND NOT EXISTS(SELECT 1 FROM consumer_acks a WHERE a.user_id=?1 AND a.consumer=?2 AND a.cursor=q.cursor)";

pub async fn decide(app: &App, user: i64, actor: &str) -> Result<String> {
    let parsed = Url::parse(actor)?;
    let host = &parsed[url::Position::BeforeHost..url::Position::AfterPort];
    let row=app.first("SELECT action FROM rules WHERE user_id=?1 AND subject IN (?2,?3) ORDER BY (subject=?2) DESC LIMIT 1",json!([user,actor,format!("domain:{host}")])).await?;
    Ok(row["action"].as_str().unwrap_or("request").into())
}
pub async fn counts(app: &App, user: i64, consumer: &str) -> Result<Value> {
    app.first(&format!("SELECT (SELECT COUNT(*) FROM inbox_queue q WHERE {UNACKED}) AS unread,(SELECT COUNT(*) FROM messages WHERE user_id=?1 AND direction='in' AND state='request') AS requests,(SELECT COALESCE(MAX(q.cursor),0) FROM inbox_queue q WHERE {UNACKED}) AS latestCursor"),json!([user,consumer])).await
}
pub async fn unread_messages(app: &App, user: i64) -> Result<i64> {
    Ok(app.first("SELECT count(*) AS n FROM messages WHERE user_id=? AND direction='in' AND type='Create' AND state='queued' AND read_at IS NULL",json!([user])).await?["n"].as_i64().unwrap_or(0))
}
pub async fn pull(app: &App, user: i64, consumer: &str, since: i64, limit: i64) -> Result<Value> {
    let since = since.max(0);
    let limit = if limit == 0 { 50 } else { limit.clamp(1, 100) };
    let rows=app.all(&format!("SELECT q.cursor,m.type,m.actor,m.thread,m.note_id,m.activity,m.gap_before,m.received_at FROM inbox_queue q JOIN messages m ON m.id=q.message_id WHERE {UNACKED} AND q.cursor>?3 ORDER BY q.cursor LIMIT ?4"),json!([user,consumer,since,limit+1])).await?;
    let mut items = vec![];
    for row in rows.iter().take(limit as usize) {
        let a: Value = serde_json::from_str(string(row, "activity"))?;
        items.push(json!({"cursor":row["cursor"],"kind":if row["type"]=="Create"{"message"}else{"membership"},"sender":row["actor"],"thread":row["thread"],"noteId":row["note_id"],
            "agent":a["object"]["am:agent"]==true,"receivedAt":row["received_at"],"gapBefore":row["gap_before"],"activity":a}));
    }
    Ok(
        json!({"nextCursor":items.last().and_then(|x|x["cursor"].as_i64()).unwrap_or(since),"more":rows.len()>limit as usize,"items":items}),
    )
}
pub async fn ack(app: &App, user: i64, consumer: &str, body: &Value) -> Result<Value> {
    let upto = body["upTo"].as_i64();
    if upto.is_none() && !body["ids"].is_array() {
        return Err(err(400, "bad_request", "give upTo or ids"));
    }
    let mut acked = 0;
    if let Some(target) = upto {
        let rows=app.batch(vec![
            (format!("SELECT COUNT(*) AS n FROM inbox_queue q WHERE {UNACKED} AND q.cursor<=?3"),json!([user,consumer,target])),
            ("INSERT INTO consumers(user_id,consumer,upto) SELECT ?1,?2,MIN(?3,COALESCE(MAX(cursor),0)) FROM inbox_queue WHERE user_id=?1 ON CONFLICT(user_id,consumer) DO UPDATE SET upto=MAX(upto,excluded.upto)".into(),json!([user,consumer,target])),
            ("DELETE FROM consumer_acks WHERE user_id=?1 AND consumer=?2 AND cursor<=(SELECT upto FROM consumers WHERE user_id=?1 AND consumer=?2)".into(),json!([user,consumer]))]).await?;
        acked += rows[0]["results"][0]["n"].as_i64().unwrap_or(0);
    }
    let ids: Vec<i64> = body["ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .take(500)
        .collect();
    if !ids.is_empty() {
        let result=app.run(&format!("INSERT OR IGNORE INTO consumer_acks(user_id,consumer,cursor) SELECT ?1,?2,q.cursor FROM inbox_queue q WHERE {UNACKED} AND q.cursor IN (SELECT value FROM json_each(?3))"),json!([user,consumer,json!(ids).to_string()])).await?;
        acked += result["meta"]["changes"].as_i64().unwrap_or(0);
    }
    Ok(json!({"acked":acked,"unread":counts(app,user,consumer).await?["unread"]}))
}
pub async fn list_requests(app: &App, user: i64, limit: i64) -> Result<Value> {
    let limit = if limit == 0 { 100 } else { limit.clamp(1, 100) };
    let rows=app.all("SELECT id,actor,thread,activity,received_at FROM messages WHERE user_id=? AND direction='in' AND state='request' ORDER BY id LIMIT ?",json!([user,limit+1])).await?;
    let mut items = vec![];
    for r in rows.iter().take(limit as usize) {
        items.push(json!({"id":r["id"],"sender":r["actor"],"thread":r["thread"],"receivedAt":r["received_at"],"activity":serde_json::from_str::<Value>(string(r,"activity"))?}));
    }
    Ok(json!({"items":items,"more":rows.len()>limit as usize}))
}
pub async fn set_rule(app: &App, user: i64, subject: &str, action: &str) -> Result<()> {
    let domain = subject.strip_prefix("domain:").filter(|s| {
        let (host, port) = s.split_once(':').map_or((*s, None), |(h, p)| (h, Some(p)));
        !host.is_empty()
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
            && port.is_none_or(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
    });
    if domain.is_none() && !super::is_url(app, subject) {
        return Err(err(
            400,
            "bad_request",
            "subject must be an actor URL or domain:host",
        ));
    }
    if !matches!(action, "allow" | "block") {
        return Err(err(400, "bad_request", "action must be allow or block"));
    }
    let subject = if domain.is_some() {
        subject.to_ascii_lowercase()
    } else {
        subject.to_owned()
    };
    app.run("INSERT INTO rules(user_id,subject,action,created_at) VALUES(?,?,?,?) ON CONFLICT(user_id,subject) DO UPDATE SET action=excluded.action",json!([user,subject,action,now()])).await?;
    Ok(())
}
pub async fn approve(app: &App, user: i64, actor: &str) -> Result<Value> {
    set_rule(app, user, actor, "allow").await?;
    let rows=app.batch(vec![
        ("INSERT INTO inbox_queue(user_id,message_id,created_at) SELECT user_id,id,? FROM messages WHERE user_id=? AND direction='in' AND state='request' AND actor=? ORDER BY id".into(),json!([now(),user,actor])),
        ("UPDATE messages SET state='queued' WHERE user_id=? AND direction='in' AND state='request' AND actor=?".into(),json!([user,actor]))]).await?;
    let moved = rows[1]["meta"]["changes"].as_i64().unwrap_or(0);
    if moved > 0 {
        ring_later(app, user)
    }
    Ok(json!({"moved":moved}))
}
pub async fn block(app: &App, user: i64, actor: &str) -> Result<Value> {
    set_rule(app, user, actor, "block").await?;
    let result=app.run("DELETE FROM messages WHERE user_id=? AND direction='in' AND state='request' AND actor=?",json!([user,actor])).await?;
    Ok(json!({"dropped":result["meta"]["changes"]}))
}
pub fn ring_later(app: &App, user: i64) {
    let a = app.clone();
    app.defer(async move {
        if let Err(e) = doorbell(&a, user, false, false).await {
            worker::console_error!("doorbell failed for {}: {}", user, e);
        }
    });
}
pub async fn doorbell(app: &App, user: i64, from_queue: bool, test: bool) -> Result<Option<u16>> {
    let u = app
        .first("SELECT * FROM users WHERE id=?", json!([user]))
        .await?;
    let Some(url) = u["doorbell_url"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let now_str = now();
    if !test {
        if from_queue {
            app.run(
                "UPDATE users SET doorbell_pending=0 WHERE id=?",
                json!([user]),
            )
            .await?;
        }
        let claim=app.run("UPDATE users SET doorbell_next_at=?1 WHERE id=?2 AND (?3=1 OR doorbell_next_at IS NULL OR doorbell_next_at<=?4)",json!([iso_in(30),user,if from_queue{1}else{0},now_str])).await?;
        if claim["meta"]["changes"] == 0 {
            let next=app.first("UPDATE users SET doorbell_pending=1 WHERE id=? AND doorbell_pending=0 RETURNING doorbell_next_at",json!([user])).await?;
            if let Some(when) = next["doorbell_next_at"].as_str() {
                let ms = chrono::DateTime::parse_from_rfc3339(when)?.timestamp_millis()
                    - chrono::DateTime::parse_from_rfc3339(&now_str)?.timestamp_millis();
                if let Err(e) = super::enqueue(
                    app,
                    json!({"kind":"doorbell","userId":user}),
                    Some(((ms + 999) / 1000).max(1) as u32),
                )
                .await
                {
                    app.run(
                        "UPDATE users SET doorbell_pending=0 WHERE id=?",
                        json!([user]),
                    )
                    .await?;
                    return Err(e);
                }
            }
            return Ok(None);
        }
    }
    let c=app.first("SELECT (SELECT count(*) FROM api_tokens WHERE user_id=?1) AS tokens,(SELECT COALESCE(MAX(n),0) FROM (SELECT (SELECT COUNT(*) FROM inbox_queue q WHERE q.user_id=t.user_id AND q.cursor>COALESCE((SELECT upto FROM consumers c WHERE c.user_id=t.user_id AND c.consumer='token:'||t.id),0) AND NOT EXISTS(SELECT 1 FROM consumer_acks a WHERE a.user_id=t.user_id AND a.consumer='token:'||t.id AND a.cursor=q.cursor)) AS n FROM api_tokens t WHERE t.user_id=?1)) AS unread,(SELECT COUNT(*) FROM messages WHERE user_id=?1 AND direction='in' AND state='request') AS requests",json!([user])).await?;
    let unread = if c["tokens"] == 0 {
        counts(app, user, "session").await?["unread"].clone()
    } else {
        c["unread"].clone()
    };
    let body = json!({"type":"agent-mail.doorbell","handle":format!("{}@{}",string(&u,"handle"),app.host()),"unread":unread,"requests":c["requests"],"at":now()});
    let headers = Headers::new();
    let extra: Value = serde_json::from_str(string(&u, "doorbell_extra")).unwrap_or_default();
    for (k, v) in extra.as_object().into_iter().flatten() {
        if let Some(v) = v.as_str() {
            headers.set(k, v)?;
        }
    }
    headers.set("content-type", "application/json")?;
    if let Some(v) = u["doorbell_value"].as_str().filter(|s| !s.is_empty()) {
        headers.set(u["doorbell_header"].as_str().unwrap_or("Authorization"), v)?;
    }
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(body.to_string().into()));
    let req = Request::new_with_init(url, &init)?;
    let result = super::federation::external_fetch(req, 10000).await;
    let status = result.map(|r| r.status_code()).unwrap_or(0);
    worker::console_log!("doorbell user {} -> {}", id(&u), status);
    Ok(Some(status))
}
