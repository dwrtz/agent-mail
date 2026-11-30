//! Agent policy gates and owner decisions. Held messages are sealed again by the
//! owner's client before their recipient ciphertext is delivered.
use super::{
    inboxq,
    outbox::{self, array, id, s, stmt, Statement, Submission},
    receipts,
};
use crate::runtime::{err, error_code, iso_in, now, App};
use anyhow::Result;
use receipts::ReplyOperation;
use serde_json::{json, Value};

const HOLD: i64 = 7 * 86400;

fn has(v: &Value, key: &str) -> bool {
    array(v).iter().any(|v| v == key)
}
fn scope(c: &Value, key: &str) -> Result<()> {
    if !c["token"].is_null() && !has(&c["token"]["scopes"], key) {
        return Err(err(
            403,
            "insufficient_scope",
            &format!("this token does not have the {key} scope"),
        ));
    }
    Ok(())
}
fn held(id: &Value, reason: &str, note: Option<(&Value, &Value)>) -> Value {
    let mut result = json!({"status":"pending_approval","approvalId":id,"reason":reason,
        "detail":"Held for the owner to approve in the web app. Do not retry: it is carried out when they approve. list_approvals shows the outcome."});
    if let Some((n, t)) = note {
        result["noteId"] = n.clone();
        result["threadId"] = t.clone();
    }
    result
}
struct Hold<'a> {
    kind: &'a str,
    reason: &'a str,
    target: &'a str,
    subject: Value,
    payload: Value,
}
impl Hold<'_> {
    fn insert(&self, c: &Value, expires: &str) -> Statement {
        stmt("INSERT INTO approvals (user_id,token_id,agent,kind,reason,ref,subject,payload,created_at,expires_at)
            VALUES (?,?,?,?,?,?,?,?,?,?) RETURNING id",
            json!([id(&c["user"]),id(&c["token"]),c["token"]["label"],self.kind,self.reason,self.target,self.subject.to_string(),
            self.payload.to_string(),now(),expires]))
    }
    async fn save(&self, app: &App, c: &Value, note: Option<(&Value, &Value)>) -> Result<Value> {
        let prior=app.first("SELECT id,reason FROM approvals WHERE user_id=? AND kind=? AND ref=? AND token_id=? AND status='pending' AND payload=?",
            json!([id(&c["user"]),self.kind,self.target,id(&c["token"]),self.payload.to_string()])).await?;
        if !prior.is_null() {
            return Ok(held(&prior["id"], s(&prior["reason"]), note));
        }
        let (sql, params) = self.insert(c, &iso_in(HOLD));
        let row = app.first(&sql, params).await?;
        Ok(held(&row["id"], self.reason, note))
    }
}

pub async fn gated_send(app: &App, c: &Value, body: &Value) -> Result<Value> {
    scope(c, "send")?;
    let user = &c["user"];
    let uid = id(user);
    let op = receipts::for_note(app, uid, s(&body["noteId"])).await?;
    if let Some(op) = &op {
        if c["token"]["id"].as_i64() != Some(op.token_id) {
            return Err(err(
                403,
                "forbidden",
                "Only the connector that prepared this reply can submit it.",
            ));
        }
        if let Some(result) = receipts::outcome(app, uid, op).await? {
            return Ok(result);
        }
    }
    if c["token"].is_null() {
        return outbox::send(app, user, body, false).await;
    }
    match submit(app, c, body, op.as_ref()).await {
        Err(e) if op.is_some() => {
            if let Some(result) = receipts::outcome(app, uid, op.as_ref().unwrap()).await? {
                return Ok(result);
            }
            Err(if outbox::conflict(&e) {
                outbox::stale_audience()
            } else {
                e
            })
        }
        other => other,
    }
}

async fn submit(app: &App, c: &Value, body: &Value, op: Option<&ReplyOperation>) -> Result<Value> {
    let user = &c["user"];
    let uid = id(user);
    let token = &c["token"];
    let ck = match outbox::check(app, user, body).await? {
        Submission::Sent(result) => {
            if let Some(op) = op {
                if let Some(prior) = receipts::outcome(app, uid, op).await? {
                    return Ok(prior);
                }
            }
            return Ok(result);
        }
        Submission::Ready(ck) => ck,
    };
    let d = &ck.draft;
    let note = Some((&d["note_id"], &d["thread"]));
    if op.is_none() {
        let prior=app.first("SELECT id,reason,status FROM approvals WHERE user_id=? AND kind='send' AND ref=? ORDER BY id DESC LIMIT 1",json!([uid,d["note_id"]])).await?;
        if !prior.is_null() {
            return Ok(if matches!(s(&prior["status"]), "pending" | "approving") {
                held(&prior["id"], s(&prior["reason"]), note)
            } else {
                json!({"status":prior["status"],"approvalId":prior["id"],"noteId":d["note_id"],"threadId":d["thread"],
                    "detail":"The owner did not approve this message. Prepare a new one only if they ask for it."})
            });
        }
    }
    let mut strangers = Vec::new();
    let mut to = Vec::new();
    for r in &ck.recipients {
        let actor = s(&r["actor"]);
        to.push(actor);
        if inboxq::decide(app, uid, actor).await? != "allow" {
            strangers.push(actor)
        }
    }
    let ask = &token["ask"];
    let reason = if body["sensitive"] == true {
        "agent_flagged"
    } else if has(ask, "all_sends") {
        "all_sends"
    } else if has(ask, "first_contact") && !strangers.is_empty() {
        "first_contact"
    } else {
        return outbox::deliver(
            app,
            user,
            &ck,
            true,
            has(&token["scopes"], "manage") && !has(ask, "policy"),
            false,
        )
        .await;
    };
    let request = Hold {
        kind: "send",
        reason,
        target: s(&d["note_id"]),
        subject: json!({"to":to,"newContacts":strangers,"thread":d["thread"],"newThread":d["new_thread"]==1,"inReplyTo":d["in_reply_to"],"attachments":ck.attachments.len()}),
        payload: json!({"noteId":d["note_id"],"payloads":body["payloads"],"selfPayload":body["selfPayload"],"attachments":array(&body["attachments"])}),
    };
    let expires = iso_in(HOLD);
    let extend = stmt(
        "UPDATE drafts SET expires_at=? WHERE note_id=?",
        json!([expires, d["note_id"]]),
    );
    if let Some(op) = op {
        let batches = app
            .batch(vec![
                outbox::guard(outbox::AUDIENCE, json!([uid, d["thread"], d["members"]])),
                extend,
                request.insert(c, &expires),
                receipts::hold(uid, op, s(&d["note_id"]), s(&d["thread"]), reason),
            ])
            .await?;
        Ok(held(&batches[2]["results"][0]["id"], reason, note))
    } else {
        app.run(&extend.0, extend.1).await?;
        request.save(app, c, note).await
    }
}

async fn policy(app: &App, c: &Value, actor: &str, approve: bool) -> Result<Value> {
    let uid = id(&c["user"]);
    if !c["token"].is_null() {
        scope(c, "manage")?;
        if !outbox::valid_url(app, actor) {
            return Err(err(400, "bad_request", "actor must be an actor URL"));
        }
        if has(&c["token"]["ask"], "policy") {
            let waiting=app.first("SELECT count(*) AS n FROM messages WHERE user_id=? AND direction='in' AND state='request' AND actor=?",json!([uid,actor])).await?;
            return Hold {
                kind: if approve { "approve" } else { "block" },
                reason: "policy",
                target: actor,
                subject: json!({"actor":actor,"pendingRequests":waiting["n"]}),
                payload: json!({"actor":actor}),
            }
            .save(app, c, None)
            .await;
        }
    }
    if approve {
        inboxq::approve(app, uid, actor).await
    } else {
        inboxq::block(app, uid, actor).await
    }
}
pub async fn gated_approve(app: &App, c: &Value, actor: &str) -> Result<Value> {
    policy(app, c, actor, true).await
}
pub async fn gated_block(app: &App, c: &Value, actor: &str) -> Result<Value> {
    policy(app, c, actor, false).await
}
pub async fn gated_members(app: &App, c: &Value, body: &Value) -> Result<Value> {
    scope(c, "manage")?;
    if c["token"].is_null() || !has(&c["token"]["ask"], "members") {
        return outbox::change_members(app, &c["user"], body).await;
    }
    let uri = s(&body["uri"]);
    let strings = |v: &Value| {
        array(v)
            .iter()
            .filter_map(Value::as_str)
            .take(50)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let add = strings(&body["add"]);
    let remove = strings(&body["remove"]);
    if !outbox::valid_url(app, uri) || (add.is_empty() && remove.is_empty()) {
        return Err(err(400, "bad_request", "give uri and add or remove"));
    }
    Hold {
        kind: "members",
        reason: "members",
        target: uri,
        subject: json!({"thread":uri,"add":add,"remove":remove}),
        payload: json!({"uri":uri,"add":add,"remove":remove}),
    }
    .save(app, c, None)
    .await
}

fn decode(v: &Value, fallback: Value) -> Value {
    v.as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(fallback)
}
pub async fn list_approvals(app: &App, c: &Value, status: &str) -> Result<Value> {
    let uid = id(&c["user"]);
    let token = &c["token"]["id"];
    let (predicate, args) = if status == "pending" {
        ("status IN ('pending','approving')", json!([uid, token]))
    } else {
        (
            "(status IN ('pending','approving') OR created_at > ?3)",
            json!([uid, token, iso_in(-HOLD)]),
        )
    };
    let rows=app.all(&format!("SELECT * FROM approvals WHERE user_id=?1 AND (?2 IS NULL OR token_id=?2) AND {predicate} ORDER BY id DESC LIMIT 100"),args).await?;
    let me = app.actor(s(&c["user"]["handle"]));
    let items=rows.iter().map(|r|{
        let status=if r["status"]=="approving"{"pending"}else{s(&r["status"])};
        let mut item=json!({"id":r["id"],"agent":r["agent"],"kind":r["kind"],"reason":r["reason"],"status":status,"subject":decode(&r["subject"],json!({})),
            "createdAt":r["created_at"],"decidedAt":r["decided_at"],"expiresAt":r["expires_at"],"result":decode(&r["result"],Value::Null)});
        if token.is_null() && r["kind"]=="send" && status=="pending"{
            let p=decode(&r["payload"],Value::Null); let own=&p["selfPayload"];
            if !own.is_null(){
                let mut object=json!({"id":p["noteId"],"type":"Note","am:encrypted":{"recipient":me,"keyId":own["keyId"],"enc":own["enc"],"ct":own["ct"]}});
                if !array(&own["copies"]).is_empty(){object["am:copies"]=own["copies"].clone()}
                item["activity"]=json!({"type":"Create","actor":me,"object":object})
            }
        }
        item
    }).collect::<Vec<_>>();
    Ok(json!({"items":items}))
}

pub async fn pending_approvals(app: &App, uid: i64, token: Option<i64>) -> Result<i64> {
    Ok(app.first("SELECT count(*) AS n FROM approvals WHERE user_id=?1 AND (?2 IS NULL OR token_id=?2) AND status IN ('pending','approving')",
        json!([uid,token])).await?["n"].as_i64().unwrap_or_default())
}

pub async fn prepare_approval(app: &App, user: &Value, approval: i64) -> Result<Value> {
    let row = app
        .first(
            "SELECT ref,kind,status FROM approvals WHERE id=? AND user_id=?",
            json!([approval, id(user)]),
        )
        .await?;
    if row.is_null() {
        return Err(err(404, "not_found", "no such approval"));
    }
    if row["kind"] != "send" {
        return Err(err(
            400,
            "bad_request",
            "only a held message needs preparing",
        ));
    }
    if row["status"] != "pending" {
        return Err(err(
            409,
            "already_decided",
            &format!("this was already {}", s(&row["status"])),
        ));
    }
    match outbox::refresh_draft(app, user, s(&row["ref"])).await {
        Err(e) if error_code(&e) == Some("membership_changed") => {
            app.run("UPDATE approvals SET status='failed',result=?,decided_at=? WHERE id=? AND user_id=? AND status='pending'",
                json!([json!({"error":"membership_changed","detail":e.to_string()}).to_string(),now(),approval,id(user)])).await?;
            Err(e)
        }
        result => result,
    }
}

async fn current(app: &App, approval: i64) -> Result<Value> {
    let row = app
        .first(
            "SELECT status,result FROM approvals WHERE id=?",
            json!([approval]),
        )
        .await?;
    if row.is_null() {
        return Err(err(404, "not_found", "no such approval"));
    }
    Ok(json!({"id":approval,"status":row["status"],"result":decode(&row["result"],Value::Null)}))
}
async fn finish(
    app: &App,
    approval: i64,
    claim: &str,
    status: &str,
    result: Value,
) -> Result<Value> {
    let updated=app.run("UPDATE approvals SET status=?,result=?,decided_at=? WHERE id=? AND status='approving' AND decided_at=?",
        json!([status,result.to_string(),now(),approval,claim])).await?;
    if updated["meta"]["changes"] == 0 {
        return current(app, approval).await;
    }
    Ok(json!({"id":approval,"status":status,"result":result}))
}

pub async fn decide_approval(
    app: &App,
    user: &Value,
    approval: i64,
    yes: bool,
    sealed: &Value,
) -> Result<Value> {
    let uid = id(user);
    let row = app
        .first(
            "SELECT * FROM approvals WHERE id=? AND user_id=?",
            json!([approval, uid]),
        )
        .await?;
    if row.is_null() {
        return Err(err(404, "not_found", "no such approval"));
    }
    let claim = now();
    if row["status"] == "pending" && s(&row["expires_at"]) < claim.as_str() {
        app.run(
            "UPDATE approvals SET status='expired',decided_at=? WHERE id=? AND status='pending'",
            json!([claim, approval]),
        )
        .await?;
        return Err(err(410, "approval_expired", "this request expired"));
    }
    if yes
        && row["kind"] == "send"
        && (!sealed["payloads"].is_array() || !sealed["selfPayload"].is_object())
    {
        return Err(err(400,"reseal_required","approving a message needs payloads and selfPayload sealed by the owner (POST /api/approvals/<id>/prepare gives the keys)"));
    }
    let claimed=app.run("UPDATE approvals SET status=?,decided_at=? WHERE id=? AND (status='pending' OR (status='approving' AND decided_at < ?))",
        json!([if yes{"approving"}else{"denied"},claim,approval,iso_in(-120)])).await?;
    if claimed["meta"]["changes"] == 0 {
        return Err(err(
            409,
            "already_decided",
            &format!("this was already {}", s(&row["status"])),
        ));
    }
    if !yes {
        return Ok(json!({"id":approval,"status":"denied","result":null}));
    }
    let p = decode(&row["payload"], json!({}));
    let result=match s(&row["kind"]){
        "send"=>outbox::send(app,user,&json!({"noteId":p["noteId"],"payloads":sealed["payloads"],"selfPayload":sealed["selfPayload"],"attachments":array(&p["attachments"])}),true).await,
        "approve"=>inboxq::approve(app,uid,s(&p["actor"])).await,
        "block"=>inboxq::block(app,uid,s(&p["actor"])).await,
        "members"=>outbox::change_members(app,user,&p).await,
        _=>Err(anyhow::anyhow!("unknown approval kind")),
    };
    match result {
        Ok(value) => finish(app, approval, &claim, "approved", value).await,
        Err(e) => {
            let code = error_code(&e);
            if row["kind"] == "send"
                && matches!(
                    code,
                    Some("bad_request" | "send_in_progress" | "too_large" | "no_encryption_key")
                )
            {
                let released=app.run("UPDATE approvals SET status='pending',decided_at=NULL WHERE id=? AND status='approving' AND decided_at=?",
                    json!([approval,claim])).await?;
                if released["meta"]["changes"] == 0 {
                    return current(app, approval).await;
                }
                return Err(e);
            }
            if let Some(code) = code {
                finish(
                    app,
                    approval,
                    &claim,
                    "failed",
                    json!({"error":code,"detail":e.to_string()}),
                )
                .await
            } else {
                finish(
                    app,
                    approval,
                    &claim,
                    "failed",
                    json!({"error":"internal","detail":"internal error"}),
                )
                .await?;
                Err(e)
            }
        }
    }
}

pub async fn cancel_approval(app: &App, c: &Value, approval: i64) -> Result<Value> {
    let result=app.run("UPDATE approvals SET status='cancelled',decided_at=? WHERE id=? AND user_id=? AND (?4 IS NULL OR token_id=?4) AND status='pending'",
        json!([now(),approval,id(&c["user"]),c["token"]["id"]])).await?;
    if result["meta"]["changes"] == 0 {
        return Err(err(404, "not_found", "no pending approval with that id"));
    }
    Ok(json!({"id":approval,"status":"cancelled"}))
}
