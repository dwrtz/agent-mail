//! Outbound Notes and member changes. D1 batches own both the sender sequence and
//! the signed activity's deliveries, so an interrupted send can be recovered.
use super::{enqueue, federation, keys, membership, receipts};
use crate::runtime::{err, iso_in, now, App};
use anyhow::Result;
pub(super) use membership::{conflict, guard, Statement};
use receipts::ReplyOperation;
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn stmt(sql: &str, params: Value) -> Statement {
    (sql.to_owned(), params)
}
pub(super) fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
pub(super) fn id(v: &Value) -> i64 {
    v["id"].as_i64().unwrap_or_default()
}
pub(super) fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
pub(super) fn parsed(v: &Value) -> Result<Value> {
    Ok(serde_json::from_str(s(v))?)
}
pub(super) fn valid_url(app: &App, text: &str) -> bool {
    super::is_url(app, text)
}

const MAX_GROUP: usize = 50;
const MAX_BODY: usize = 256 * 1024;
const AS: &str = "https://www.w3.org/ns/activitystreams";
const AM: &str = "https://spekkr.com/dwrtz/agent-mail/ns#";
pub(super) const AUDIENCE: &str = "EXISTS (SELECT 1 FROM threads WHERE user_id = ?1 AND uri = ?2
    AND json_array_length(members) = json_array_length(?3)
    AND NOT EXISTS (SELECT value FROM json_each(members) EXCEPT SELECT value FROM json_each(?3)))";

pub(super) fn stale_audience() -> anyhow::Error {
    err(
        409,
        "membership_changed",
        "The thread members changed. Prepare a new message and review its recipients.",
    )
}
fn published(now: &str) -> String {
    format!(
        "{}Z",
        now.split('.').next().unwrap_or(now).trim_end_matches('Z')
    )
}
fn unique(me: &str, kind: &str) -> String {
    format!("{me}/{kind}/{}", uuid::Uuid::new_v4())
}
fn strings(v: &Value, detail: &str) -> Result<Vec<String>> {
    let a = v
        .as_array()
        .ok_or_else(|| err(400, "bad_request", detail))?;
    a.iter()
        .map(|x| {
            x.as_str()
                .map(str::to_owned)
                .ok_or_else(|| err(400, "bad_request", detail))
        })
        .collect()
}
pub async fn resolve_many(app: &App, to: &[String]) -> Result<Value> {
    if to.is_empty() {
        return Err(err(
            400,
            "bad_request",
            "to must list at least one handle or actor URL",
        ));
    }
    let mut out = Vec::with_capacity(to.len());
    for address in to {
        let doc = federation::resolve_address(app, address, 15_000).await?;
        let key = federation::enc_key_from_doc(&doc)?.unwrap_or(Value::Null);
        let url = worker::Url::parse(s(&doc["id"]))?;
        let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
        let username = s(&doc["preferredUsername"]);
        out.push(json!({"actor":doc["id"],"inbox":doc["inbox"],"handle":format!("{username}@{host}"),
            "name":doc["name"].as_str().unwrap_or(username),"keyId":key["keyId"],"publicKey":key["publicKey"],"alsoKeys":array(&key["also"])}));
    }
    Ok(json!(out))
}

async fn self_key(app: &App, user: &Value) -> Result<Value> {
    let actor = app.actor(s(&user["handle"]));
    let primary = keys::enc_keys(app, id(user)).await?;
    let key = primary
        .last()
        .ok_or_else(|| err(422, "no_encryption_key", "set up your encryption key first"))?;
    let clients = keys::client_keys(app, id(user)).await?;
    let as_key =
        |k: &Value| json!({"keyId":format!("{actor}#enc-{}",k["n"]), "publicKey":k["public_key"]});
    let mut result = as_key(key);
    result["actor"] = json!(actor);
    result["alsoKeys"] = json!(clients.iter().take(4).map(as_key).collect::<Vec<_>>());
    Ok(result)
}

fn public_recipient(r: &Value) -> Value {
    json!({"actor":r["actor"],"handle":r["handle"],"keyId":r["keyId"],"publicKey":r["publicKey"],"alsoKeys":r["alsoKeys"]})
}
fn stored_recipients(activity: &str, docs: &[Value]) -> String {
    json!({"activityId":activity,"recipients":docs.iter().map(|r|json!({
        "actor":r["actor"],"inbox":r["inbox"],"keyId":r["keyId"],
        "also":array(&r["alsoKeys"]).iter().map(|k|&k["keyId"]).collect::<Vec<_>>()
    })).collect::<Vec<_>>()})
    .to_string()
}
fn require_keys(docs: &[Value]) -> Result<()> {
    let missing: Vec<_> = docs
        .iter()
        .filter(|r| r["keyId"].is_null())
        .map(|r| s(&r["handle"]))
        .collect();
    if !missing.is_empty() {
        return Err(err(
            422,
            "no_encryption_key",
            &format!("{} has no encryption key", missing.join(", ")),
        ));
    }
    Ok(())
}

pub async fn prepare(app: &App, user: &Value, body: &Value, token: Option<i64>) -> Result<Value> {
    let uid = id(user);
    let op = if let Some(key) = body.get("replyKey") {
        let text = s(key);
        if text.is_empty()
            || text.len() > 128
            || !text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._~-".contains(&c))
            || !valid_url(app, s(&body["replyTo"]))
            || body.get("to").is_some()
            || body.get("threadId").is_some()
        {
            return Err(err(
                400,
                "bad_request",
                "Give replyTo and a replyKey of 1–128 ASCII letters, digits, or ._~-.",
            ));
        }
        let op = ReplyOperation {
            token_id: token.ok_or_else(|| {
                err(
                    403,
                    "connector_required",
                    "A keyed reply needs a connector token or OAuth grant.",
                )
            })?,
            parent: s(&body["replyTo"]).into(),
            key: text.into(),
        };
        if let Some(result) = receipts::outcome(app, uid, &op).await? {
            return Ok(json!({"replyKey":op.key,"outcome":result}));
        }
        Some(op)
    } else {
        None
    };
    let me = app.actor(s(&user["handle"]));
    let own_key = self_key(app, user).await?;
    let parent = body["replyTo"].as_str().filter(|t| !t.is_empty());
    let new_thread = parent.is_none() && s(&body["threadId"]).is_empty();
    let (thread, members, docs) = if new_thread {
        let addresses = strings(&body["to"], "to must list at least one handle or actor URL")?;
        let docs = resolve_many(app, &addresses).await?;
        let mut members = vec![me.clone()];
        for r in array(&docs) {
            let actor = s(&r["actor"]);
            if !members.iter().any(|s| s == actor) {
                members.push(actor.into())
            }
        }
        (unique(&me, "threads"), members, docs)
    } else {
        let thread = if let Some(p) = parent {
            let sql = if op.is_some() {
                "SELECT thread FROM messages WHERE user_id=? AND note_id=? AND direction='in' AND type='Create'"
            } else {
                "SELECT thread FROM messages WHERE user_id=? AND note_id=?"
            };
            let row = app.first(sql, json!([uid, p])).await?;
            row["thread"]
                .as_str()
                .ok_or_else(|| err(404, "not_found", "no such message"))?
                .to_owned()
        } else {
            s(&body["threadId"]).into()
        };
        let row = membership::get_thread(app, uid, &thread)
            .await?
            .ok_or_else(|| err(404, "not_found", "no such thread"))?;
        let members = strings(&row["list"], "invalid thread members")?;
        if !members.contains(&me) {
            return Err(err(
                403,
                "not_member",
                "you are no longer a member of this thread",
            ));
        }
        let addresses = members
            .iter()
            .filter(|m| *m != &me)
            .cloned()
            .collect::<Vec<_>>();
        let docs = resolve_many(app, &addresses).await?;
        (thread, members, docs)
    };
    if members.len() > MAX_GROUP {
        return Err(err(
            422,
            "group_too_large",
            "a thread has at most 50 members",
        ));
    }
    let mut seen = HashSet::from([me.as_str()]);
    let docs = array(&docs)
        .iter()
        .filter(|d| seen.insert(s(&d["actor"])))
        .cloned()
        .collect::<Vec<_>>();
    if docs.is_empty() {
        return Err(err(422, "unknown_recipient", "no recipients besides you"));
    }
    require_keys(&docs)?;
    let note = unique(&me, "notes");
    let activity = unique(&me, "activities");
    let last = app
        .first(
            "SELECT last FROM seqs WHERE user_id=? AND thread=? AND actor=?",
            json!([uid, thread, me]),
        )
        .await?;
    let seq = last["last"].as_i64().unwrap_or_default() + 1;
    app.run("INSERT INTO drafts (note_id,user_id,thread,in_reply_to,recipients,members,seq,new_thread,expires_at,reply_token_id,reply_key)
             VALUES(?,?,?,?,?,?,?,?,?,?,?)",json!([note,uid,thread,parent,stored_recipients(&activity,&docs),json!(members).to_string(),seq,
                 i64::from(new_thread),iso_in(3600),op.as_ref().map(|o|o.token_id),op.as_ref().map(|o|&o.key)])).await?;
    let mut result = json!({"noteId":note,"activityId":activity,"threadId":thread,"inReplyTo":parent,"seq":seq,"members":members,
        "recipients":docs.iter().map(public_recipient).collect::<Vec<_>>(),"self":own_key,
        "info":"agent-mail/0.1 note","aadFormat":"<noteId>\\n<recipient actor>","suite":{"kem":32,"kdf":1,"aead":1}});
    if let Some(op) = op {
        result["replyKey"] = json!(op.key)
    }
    Ok(result)
}

/// Every field here came from the stored draft or passed the ciphertext, audience and attachment checks.
pub(super) struct Checked {
    pub draft: Value,
    pub recipients: Vec<Value>,
    pub attachments: Vec<Value>,
    pub op: Option<ReplyOperation>,
    activity: String,
    payloads: Value,
    own: Value,
    audience: Vec<String>,
}
pub(super) enum Submission {
    Sent(Value),
    Ready(Checked),
}

fn b64(v: &Value, min: usize, max: usize) -> bool {
    v.as_str().is_some_and(|v| {
        (min..=max).contains(&v.len())
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}
fn block(p: &Value) -> bool {
    b64(&p["enc"], 43, 43) && b64(&p["ct"], 22, 200_000)
}
fn copies(p: &Value, allowed: &[Value]) -> bool {
    let Some(copies) = p.get("copies") else {
        return true;
    };
    let Some(copies) = copies.as_array() else {
        return false;
    };
    let mut keys = HashSet::new();
    copies.len() <= 4
        && copies
            .iter()
            .all(|c| block(c) && allowed.contains(&c["keyId"]) && keys.insert(s(&c["keyId"])))
}
async fn check_audience(app: &App, uid: i64, d: &Value) -> Result<()> {
    if d["new_thread"] != 1 {
        let matched = app
            .first(
                &format!("SELECT {AUDIENCE} AS matched"),
                json!([uid, d["thread"], d["members"]]),
            )
            .await?;
        if matched["matched"] != 1 {
            return Err(stale_audience());
        }
    }
    Ok(())
}

fn note_activity(
    me: &str,
    ck: &Checked,
    p: &Value,
    recipient: &str,
    seq: i64,
    date: &str,
    agent: bool,
) -> Value {
    let d = &ck.draft;
    let mut note = json!({"id":d["note_id"],"type":"Note","attributedTo":me,"to":ck.audience,"published":date,"context":d["thread"],
        "inReplyTo":d["in_reply_to"],"content":"This message is end-to-end encrypted.","am:seq":seq,
        "am:encrypted":{"kem":32,"kdf":1,"aead":1,"recipient":recipient,"keyId":p["keyId"],"enc":p["enc"],"ct":p["ct"]}});
    if agent {
        note["am:agent"] = json!(true)
    }
    if !array(&p["copies"]).is_empty() {
        note["am:copies"] = json!(array(&p["copies"])
            .iter()
            .map(|c| json!({"keyId":c["keyId"],"enc":c["enc"],"ct":c["ct"]}))
            .collect::<Vec<_>>());
    }
    if !ck.attachments.is_empty() {
        note["attachment"] = json!(ck.attachments.iter().map(|a| &a["ref"]).collect::<Vec<_>>())
    }
    json!({"@context":[AS,{"am":AM}],"id":ck.activity,"type":"Create","actor":me,"published":date,"to":ck.audience,"object":note})
}

pub(super) async fn check(app: &App, user: &Value, body: &Value) -> Result<Submission> {
    let uid = id(user);
    let me = app.actor(s(&user["handle"]));
    let d = app
        .first(
            "SELECT * FROM drafts WHERE note_id=? AND user_id=?",
            json!([s(&body["noteId"]), uid]),
        )
        .await?;
    if d.is_null() {
        return Err(err(404, "not_found", "no such draft; call prepare first"));
    }
    if let Some(mark) = d["sent_result"].as_str() {
        if mark.starts_with("sending:") {
            if mark > format!("sending:{}", iso_in(-60)).as_str() {
                return Err(err(
                    409,
                    "send_in_progress",
                    "this message is being sent; ask again in a moment",
                ));
            }
        } else {
            let mut result = parsed(&d["sent_result"])?;
            result["duplicate"] = json!(true);
            return Ok(Submission::Sent(result));
        }
    }
    if s(&d["expires_at"]) < now().as_str() {
        return Err(err(
            410,
            "draft_expired",
            "the draft expired; prepare again",
        ));
    }
    check_audience(app, uid, &d).await?;
    let stored = parsed(&d["recipients"])?;
    let recipients = array(&stored["recipients"]);
    let provided = body["payloads"]
        .as_array()
        .filter(|ps| ps.len() == recipients.len())
        .ok_or_else(|| err(400, "bad_request", "one payload per recipient is required"))?;
    let mut payloads = json!({});
    for p in provided {
        let Some(r) = recipients.iter().find(|r| r["actor"] == p["recipient"]) else {
            return Err(err(400, "bad_request", "bad payload recipient"));
        };
        let actor = s(&r["actor"]);
        if !block(p)
            || p["keyId"] != r["keyId"]
            || !copies(p, array(&r["also"]))
            || payloads.get(actor).is_some()
        {
            return Err(err(400, "bad_request", &format!("bad payload for {actor}")));
        }
        payloads[actor] = p.clone();
    }
    let own = &body["selfPayload"];
    let key = self_key(app, user).await?;
    if !block(own) || own["keyId"] != key["keyId"] {
        return Err(err(
            400,
            "bad_request",
            "selfPayload must be encrypted to your latest key",
        ));
    }
    let allowed = array(&key["alsoKeys"])
        .iter()
        .map(|k| k["keyId"].clone())
        .collect::<Vec<_>>();
    if !copies(own, &allowed) {
        return Err(err(
            400,
            "bad_request",
            "selfPayload copies must be sealed to your own client keys",
        ));
    }
    let mut attachments = Vec::new();
    if !body["attachments"].is_null() {
        let refs = body["attachments"]
            .as_array()
            .filter(|a| a.len() <= 10)
            .ok_or_else(|| err(400, "bad_request", "at most 10 attachments"))?;
        let prefix = format!("{}/attachments/", app.origin);
        for a in refs {
            let url = s(&a["url"]);
            let file = url
                .strip_prefix(&prefix)
                .and_then(|p| p.rsplit('/').next())
                .unwrap_or("");
            let row = app
                .first(
                    "SELECT size,digest FROM attachments WHERE id=? AND user_id=?",
                    json!([file, uid]),
                )
                .await?;
            if row.is_null() || row["size"] != a["size"] || row["digest"] != a["digest"] {
                return Err(err(400, "bad_request", "unknown attachment"));
            }
            attachments.push(json!({"id":file,"ref":{"type":"Document","url":url,"mediaType":"application/octet-stream","am:size":row["size"],"am:digest":row["digest"]}}));
        }
    }
    let op = d["reply_key"].as_str().map(|key| ReplyOperation {
        token_id: d["reply_token_id"].as_i64().unwrap_or_default(),
        parent: s(&d["in_reply_to"]).into(),
        key: key.into(),
    });
    let audience = strings(&parsed(&d["members"])?, "invalid stored members")?
        .into_iter()
        .filter(|m| m != &me)
        .collect();
    let ck = Checked {
        draft: d,
        activity: s(&stored["activityId"]).into(),
        recipients: recipients.to_vec(),
        attachments,
        op,
        payloads,
        own: own.clone(),
        audience,
    };
    for r in &ck.recipients {
        let actor = s(&r["actor"]);
        if note_activity(
            &me,
            &ck,
            &ck.payloads[actor],
            actor,
            9_007_199_254_740_991,
            "2026-01-01T00:00:00Z",
            true,
        )
        .to_string()
        .len()
            > MAX_BODY
        {
            return Err(err(413,"too_large",&format!("the message is too large to deliver to {actor}; shorten it or send the text as an attachment")));
        }
    }
    Ok(Submission::Ready(ck))
}

async fn wake(app: &App, results: &[Value], indexes: &[usize]) {
    for &index in indexes {
        for row in array(&results[index]["results"]) {
            let id = id(row);
            if let Err(e) = enqueue(app, json!({"kind":"deliver","id":id}), None).await {
                worker::console_log!("delivery {} will be requeued: {}", id, e);
            }
        }
    }
}

pub(super) async fn deliver(
    app: &App,
    user: &Value,
    ck: &Checked,
    agent: bool,
    allow_new: bool,
    approved: bool,
) -> Result<Value> {
    let uid = id(user);
    let me = app.actor(s(&user["handle"]));
    let d = &ck.draft;
    let note = s(&d["note_id"]);
    let thread = s(&d["thread"]);
    let op = ck.op.as_ref().filter(|_| !approved);
    let mark = op.is_none().then(|| format!("sending:{}", now()));
    if let Some(mark) = &mark {
        let claimed = app
            .run(
                "UPDATE drafts SET sent_result=? WHERE note_id=? AND user_id=?
            AND (sent_result IS NULL OR (sent_result LIKE 'sending:%' AND sent_result < ?))",
                json!([mark, note, uid, format!("sending:{}", iso_in(-60))]),
            )
            .await?;
        if claimed["meta"]["changes"] == 0 {
            return Err(err(
                409,
                "send_in_progress",
                "this message is already being sent",
            ));
        }
    }
    let result = json!({"status":"sent","noteId":note,"threadId":thread,"deliveries":ck.recipients.iter()
        .map(|r|json!({"target":r["actor"],"status":"queued"})).collect::<Vec<_>>()});
    let now = now();
    let date = published(&now);
    let make = |p: &Value, recipient: &str| {
        note_activity(&me, ck, p, recipient, 0, &date, agent).to_string()
    };
    let mut writes = Vec::new();
    if let Some(op) = op {
        writes.push(receipts::commit(uid, op, note, thread, &result))
    }
    if d["new_thread"] == 1 {
        writes.push(stmt(
            "INSERT INTO threads (user_id,uri,creator,members,member_since,created_at,updated_at)
            VALUES (?1,?2,?3,?4,(SELECT json_group_object(value,0) FROM json_each(?4)),?5,?5)",
            json!([uid, thread, me, d["members"], now]),
        ));
    } else {
        writes.push(guard(AUDIENCE, json!([uid, thread, d["members"]])));
        writes.push(stmt(
            "UPDATE threads SET updated_at=? WHERE user_id=? AND uri=?",
            json!([now, uid, thread]),
        ));
    }
    writes.push(stmt(
        "INSERT INTO seqs (user_id,thread,actor,last) VALUES (?,?,?,1)
        ON CONFLICT(user_id,thread,actor) DO UPDATE SET last=last+1",
        json!([uid, thread, me]),
    ));
    writes.push(stmt(r#"INSERT INTO messages (user_id,direction,activity_id,type,note_id,thread,actor,activity,published,state,received_at)
        SELECT user_id,'out',?1,'Create',?2,thread,actor,json_set(?3,'$.object."am:seq"',last),?4,'sent',?5
        FROM seqs WHERE user_id=?6 AND thread=?7 AND actor=?8"#,
        json!([ck.activity,note,make(&ck.own,&me),date,now,uid,thread,me])));
    if approved && ck.op.is_some() {
        writes.push(receipts::complete(uid, note, &result));
    }
    let mut delivery_ids = Vec::new();
    for r in &ck.recipients {
        let actor = s(&r["actor"]);
        delivery_ids.push(writes.len());
        writes.push(stmt(r#"INSERT INTO deliveries (user_id,message_id,target,inbox,body,status,updated_at)
            SELECT m.user_id,m.id,?3,?4,json_set(?5,'$.object."am:seq"',s.last),'queued',?6 FROM messages m
            JOIN seqs s ON s.user_id=m.user_id AND s.thread=m.thread AND s.actor=m.actor
            WHERE m.user_id=?1 AND m.direction='out' AND m.activity_id=?2 RETURNING id"#,
            json!([uid,ck.activity,actor,r["inbox"],make(&ck.payloads[actor],actor),now])));
        for a in &ck.attachments {
            writes.push(stmt(
                "INSERT OR IGNORE INTO attachment_grants (attachment_id,actor) VALUES (?,?)",
                json!([a["id"], actor]),
            ));
        }
        if allow_new {
            writes.push(stmt("INSERT OR IGNORE INTO rules(user_id,subject,action,created_at) VALUES (?,?,'allow',?)",json!([uid,actor,now])));
        }
    }
    writes.push(stmt(
        "UPDATE drafts SET sent_result=?,expires_at=? WHERE note_id=? AND sent_result IS ?",
        json!([result.to_string(), iso_in(3600), note, mark]),
    ));
    match app.batch(writes).await {
        Ok(results) => wake(app, &results, &delivery_ids).await,
        Err(e) => {
            if let Some(mark) = mark {
                let _ = app
                    .run(
                        "UPDATE drafts SET sent_result=NULL WHERE note_id=? AND sent_result=?",
                        json!([note, mark]),
                    )
                    .await;
            }
            return Err(if conflict(&e) { stale_audience() } else { e });
        }
    }
    Ok(result)
}

pub(super) async fn send(app: &App, user: &Value, body: &Value, approved: bool) -> Result<Value> {
    match check(app, user, body).await? {
        Submission::Sent(result) => Ok(result),
        Submission::Ready(ck) => deliver(app, user, &ck, approved, true, approved).await,
    }
}

pub(super) async fn refresh_draft(app: &App, user: &Value, note: &str) -> Result<Value> {
    let uid = id(user);
    let d = app
        .first(
            "SELECT * FROM drafts WHERE note_id=? AND user_id=?",
            json!([note, uid]),
        )
        .await?;
    if d.is_null() || s(&d["expires_at"]) < now().as_str() {
        return Err(err(410, "draft_expired", "the held message has expired"));
    }
    if d["sent_result"]
        .as_str()
        .is_some_and(|m| !m.starts_with("sending:"))
    {
        return Err(err(409, "already_sent", "this message was already sent"));
    }
    check_audience(app, uid, &d).await?;
    let stored = parsed(&d["recipients"])?;
    let addresses = array(&stored["recipients"])
        .iter()
        .map(|r| s(&r["actor"]).to_owned())
        .collect::<Vec<_>>();
    let docs = resolve_many(app, &addresses).await?;
    let docs = array(&docs);
    require_keys(docs)?;
    app.run(
        "UPDATE drafts SET recipients=? WHERE note_id=?",
        json!([stored_recipients(s(&stored["activityId"]), docs), note]),
    )
    .await?;
    Ok(
        json!({"noteId":note,"threadId":d["thread"],"seq":d["seq"],"recipients":docs.iter().map(public_recipient).collect::<Vec<_>>(),"self":self_key(app,user).await?}),
    )
}

pub async fn requeue_stale(app: &App) -> Result<()> {
    let rows=app.all("SELECT id FROM deliveries WHERE status='queued' AND attempts=0 AND updated_at < ? ORDER BY id LIMIT 50",json!([iso_in(-600)])).await?;
    for r in rows {
        app.run(
            "UPDATE deliveries SET updated_at=? WHERE id=?",
            json!([now(), r["id"]]),
        )
        .await?;
        enqueue(app, json!({"kind":"deliver","id":r["id"]}), None).await?;
    }
    Ok(())
}

struct Edit {
    adding: bool,
    actor: String,
}

async fn commit_edits(app: &App, uid: i64, me: &str, t: &Value, edits: &[Edit]) -> Result<Value> {
    let thread = &t["uri"];
    let last = app
        .first(
            "SELECT last FROM seqs WHERE user_id=? AND thread=? AND actor=?",
            json!([uid, thread, me]),
        )
        .await?["last"]
        .as_i64()
        .unwrap_or_default();
    let mut seq = last;
    let mut rev = t["membership_seq"].as_i64().unwrap_or_default();
    let mut members = strings(&t["list"], "invalid stored members")?;
    let mut generations = t["memberSince"].clone();
    let now = now();
    let date = published(&now);
    let mut writes=vec![guard("EXISTS (SELECT 1 FROM threads WHERE id=? AND members=? AND member_since=? AND membership_seq=?)
        AND COALESCE((SELECT last FROM seqs WHERE user_id=? AND thread=? AND actor=?),0)=?",json!([t["id"],t["members"],t["member_since"],rev,uid,thread,me,last]))];
    let mut delivery_ids = Vec::new();
    for edit in edits {
        let actor = &edit.actor;
        if members.contains(actor) == edit.adding {
            continue;
        }
        if edit.adding && members.len() >= MAX_GROUP {
            return Err(err(
                422,
                "group_too_large",
                "a thread has at most 50 members",
            ));
        }
        seq += 1;
        let admission = generations[actor.as_str()].as_i64().unwrap_or(0);
        let kind = if edit.adding {
            members.push(actor.clone());
            generations[actor.as_str()] = json!(seq);
            "Add"
        } else {
            members.retain(|a| a != actor);
            if let Some(g) = generations.as_object_mut() {
                g.remove(actor);
            }
            "Remove"
        };
        let mut to = members.clone();
        if !edit.adding {
            to.push(actor.clone())
        }
        to.retain(|a| a != me);
        let activity = unique(me, "activities");
        let creator = t["creator"] == me;
        let wire=json!({"@context":[AS,{"am":AM}],"id":activity,"type":kind,"actor":me,"object":actor,"target":thread,"to":to,"am:members":members,
            "am:seq":seq,"am:memberSince":if creator{generations.clone()}else{json!(admission)},"published":date}).to_string();
        if wire.len() > MAX_BODY {
            return Err(err(
                413,
                "too_large",
                "The membership update exceeds the inbox byte limit.",
            ));
        }
        if creator {
            rev = seq
        } else {
            writes.push(stmt("INSERT OR IGNORE INTO thread_leaves (user_id,thread,actor,member_since) VALUES (?,?,?,?)",json!([uid,thread,me,admission])));
        }
        writes.push(stmt("INSERT INTO messages(user_id,direction,activity_id,type,thread,actor,activity,published,state,received_at)
            VALUES (?,'out',?,?,?,?,?,?,'sent',?)",json!([uid,activity,kind,thread,me,wire,date,now])));
        if !to.is_empty() {
            delivery_ids.push(writes.len());
            writes.push(stmt("INSERT INTO deliveries(user_id,message_id,target,inbox,body,status,updated_at)
                SELECT m.user_id,m.id,j.value,'',m.activity,'queued',?1
                FROM messages m,json_each(?2) j WHERE m.user_id=?3 AND m.direction='out' AND m.activity_id=?4 RETURNING id",
                json!([now,json!(to).to_string(),uid,activity])));
        }
    }
    if seq != last {
        writes.push(stmt(
            "UPDATE threads SET members=?,member_since=?,membership_seq=?,updated_at=? WHERE id=?",
            json!([
                json!(members).to_string(),
                generations.to_string(),
                rev,
                now,
                t["id"]
            ]),
        ));
        writes.push(stmt(
            "INSERT INTO seqs (user_id,thread,actor,last) VALUES (?,?,?,?)
            ON CONFLICT(user_id,thread,actor) DO UPDATE SET last=excluded.last",
            json!([uid, thread, me, seq]),
        ));
        let results = app.batch(writes).await?;
        wake(app, &results, &delivery_ids).await;
    }
    Ok(json!({"members":members}))
}

async fn current_thread(app: &App, uid: i64, me: &str, uri: &str) -> Result<Value> {
    let row = membership::get_thread(app, uid, uri)
        .await?
        .ok_or_else(|| err(404, "not_found", "no such thread"))?;
    if !array(&row["list"]).iter().any(|m| m == me) {
        return Err(err(403, "not_member", "you are not a member"));
    }
    Ok(row)
}
pub(super) async fn change_members(app: &App, user: &Value, body: &Value) -> Result<Value> {
    let me = app.actor(s(&user["handle"]));
    let uid = id(user);
    let uri = s(&body["uri"]);
    let mut row = current_thread(app, uid, &me, uri).await?;
    let mut edits = Vec::new();
    for (field, adding) in [("add", true), ("remove", false)] {
        if body[field].is_null() {
            continue;
        }
        let addresses = strings(&body[field], "add and remove must be lists of addresses")?;
        if adding && !addresses.is_empty() && row["creator"] != me {
            return Err(err(
                403,
                "not_thread_owner",
                "only the creator can add members",
            ));
        }
        for address in addresses {
            let actor = if !adding && valid_url(app, &address) {
                address
            } else {
                s(&federation::resolve_address(app, &address, 3_600_000).await?["id"]).into()
            };
            if !adding && actor != me && row["creator"] != me {
                return Err(err(
                    403,
                    "not_thread_owner",
                    "only the creator can remove others",
                ));
            }
            edits.push(Edit { adding, actor })
        }
    }
    edits.sort_by_key(|e| !e.adding && e.actor == me);
    for _ in 0..4 {
        match commit_edits(app, uid, &me, &row, &edits).await {
            Err(e) if conflict(&e) => row = current_thread(app, uid, &me, uri).await?,
            result => return result,
        }
    }
    Err(err(
        409,
        "membership_changed",
        "Another membership change is in progress. Retry the requested change.",
    ))
}

pub async fn mark_read(app: &App, user: &Value, notes: &Value) -> Result<Value> {
    let notes = notes
        .as_array()
        .ok_or_else(|| err(400, "bad_request", "noteIds must be an array"))?;
    let me = app.actor(s(&user["handle"]));
    let uid = id(user);
    let (mut marked, mut receipts) = (0, 0);
    for n in notes.iter().take(200) {
        if !n.is_string() {
            continue;
        }
        let m=app.first("SELECT id,actor FROM messages WHERE user_id=? AND direction='in' AND note_id=? AND type='Create' AND read_at IS NULL",json!([uid,n])).await?;
        if m.is_null() {
            continue;
        }
        let mark = app
            .run(
                "UPDATE messages SET read_at=? WHERE id=? AND read_at IS NULL",
                json!([now(), m["id"]]),
            )
            .await?;
        if mark["meta"]["changes"] == 0 {
            continue;
        }
        marked += 1;
        if user["read_receipts"] == 1 {
            let Ok(doc) = federation::resolve_address(app, s(&m["actor"]), 3_600_000).await else {
                continue;
            };
            let act = json!({"@context":[AS,{"am":AM}],"id":unique(&me,"activities"),"type":"Read","actor":me,"object":n,"to":[m["actor"]],"published":published(&now())});
            let row=app.first("INSERT INTO deliveries(user_id,message_id,target,inbox,body,status,updated_at) VALUES (?,?,?,?,?,'queued',?) RETURNING id",
                json!([uid,m["id"],m["actor"],doc["inbox"],act.to_string(),now()])).await?;
            enqueue(app, json!({"kind":"deliver","id":row["id"]}), None).await?;
            receipts += 1;
        }
    }
    Ok(json!({"marked":marked,"receiptsSent":receipts}))
}

pub async fn deliver_one(app: &App, delivery: i64) -> Result<Option<u32>> {
    let d = app
        .first("SELECT * FROM deliveries WHERE id=?", json!([delivery]))
        .await?;
    if d["status"] != "queued" {
        return Ok(None);
    }
    let user = app
        .first("SELECT * FROM users WHERE id=?", json!([d["user_id"]]))
        .await?;
    if user.is_null() {
        return Ok(None);
    }
    let attempts = d["attempts"].as_u64().unwrap_or_default() + 1;
    let response = async {
        let mut inbox = s(&d["inbox"]).to_owned();
        if inbox.is_empty() {
            inbox = s(&federation::resolve_address(app, s(&d["target"]), 3_600_000).await?["inbox"])
                .into()
        }
        federation::signed_fetch(app, &user, "POST", &inbox, Some(s(&d["body"]))).await
    }
    .await;
    let (status, detail) = match response {
        Ok(mut res) => {
            let status = res.status_code();
            let detail = if status >= 300 {
                format!(
                    "{status} {}",
                    res.text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(300)
                        .collect::<String>()
                )
            } else {
                String::new()
            };
            (status, detail)
        }
        Err(e) => (0, e.to_string().chars().take(300).collect()),
    };
    if (200..300).contains(&status) {
        app.run("UPDATE deliveries SET status='delivered',attempts=?,last_error=NULL,updated_at=? WHERE id=?",json!([attempts,now(),delivery])).await?;
    } else if (status == 0 || status == 408 || status == 429 || status >= 500) && attempts < 8 {
        app.run(
            "UPDATE deliveries SET attempts=?,last_error=?,updated_at=? WHERE id=?",
            json!([attempts, detail, now(), delivery]),
        )
        .await?;
        return Ok(Some((30u32 << (attempts - 1)).min(3600)));
    } else {
        app.run(
            "UPDATE deliveries SET status='failed',attempts=?,last_error=?,updated_at=? WHERE id=?",
            json!([attempts, detail, now(), delivery]),
        )
        .await?;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outgoing_note_matches_the_signed_federation_vector() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../spec/test-vectors.json")).unwrap();
        let wire: Value = serde_json::from_str(s(&fixture["signed_post"]["body_utf8"])).unwrap();
        let note = &wire["object"];
        let actor = s(&wire["actor"]);
        let recipient = s(&wire["to"][0]);
        let checked = Checked {
            draft: json!({"note_id":note["id"],"thread":note["context"],"in_reply_to":note["inReplyTo"]}),
            recipients: Vec::new(),
            attachments: array(&note["attachment"])
                .iter()
                .map(|a| json!({"ref":a}))
                .collect(),
            op: Some(ReplyOperation {
                token_id: 7,
                parent: "parent".into(),
                key: "local-operation-key".into(),
            }),
            activity: s(&wire["id"]).into(),
            payloads: Value::Null,
            own: Value::Null,
            audience: vec![recipient.into()],
        };
        let result = note_activity(
            actor,
            &checked,
            &note["am:encrypted"],
            recipient,
            note["am:seq"].as_i64().unwrap(),
            s(&wire["published"]),
            false,
        );
        assert_eq!(result, wire);
    }

    #[test]
    fn copies_must_use_distinct_keys_listed_by_the_recipient() {
        let block = json!({"keyId":"device-1","enc":"a".repeat(43),"ct":"b".repeat(22)});
        let allowed = [json!("device-1")];
        assert!(copies(&json!({"copies":[block]}), &allowed));
        assert!(!copies(&json!({"copies":[block,block]}), &allowed));
        assert!(!copies(&json!({"copies":[block]}), &[]));
    }
}
