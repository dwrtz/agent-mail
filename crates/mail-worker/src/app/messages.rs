use super::*;
use crate::mail::keys::{client_keys, enc_keys};

pub(super) async fn me(app: &App, c: &Value) -> Result<Value> {
    let u = &c["user"];
    let user = id(&u["id"]);
    let actor = app.actor(s(&u["handle"]));
    let agent = !c["token"].is_null();
    let public = |k: &Value| json!({"n":k["n"],"keyId":format!("{actor}#enc-{}",k["n"]),"publicKey":k["public_key"]});
    let keys = enc_keys(app, user)
        .await?
        .iter()
        .map(&public)
        .collect::<Vec<_>>();
    let clients = client_keys(app, user)
        .await?
        .iter()
        .map(|k| {
            let mut p = public(k);
            if !agent {
                p["label"] = k["label"].clone();
                p["tokenId"] = k["token_id"].clone();
                p["serverKey"] = json!(k["hosted"] == 1);
            }
            p
        })
        .collect::<Vec<_>>();
    let mut m = mail::action(app, c, "counts", &json!({})).await?;
    let values = json!({"handle":u["handle"],"name":u["name"],"actor":actor,"address":format!("{}@{}",s(&u["handle"]),app.host()),"readReceipts":u["read_receipts"]==1,"encKeys":keys,"clientKeys":clients,"unreadMessages":mail::action(app,c,"unread_messages",&json!({})).await?,"approvals":mail::action(app,c,"pending_approvals",&json!({})).await?});
    for (k, v) in values.as_object().unwrap() {
        m[k] = v.clone();
    }
    if agent {
        let t = &c["token"];
        m["token"] =
            json!({"label":t["label"],"scopes":t["scopes"],"ask":t["ask"],"serverKey":t["hosted"]});
    } else {
        m["email"] = u["email"].clone();
        let extra = stored(&u["doorbell_extra"], json!({}));
        m["doorbell"] = json!({"url":s(&u["doorbell_url"]),"header":u["doorbell_header"].as_str().unwrap_or("Authorization"),"valueSet":!s(&u["doorbell_value"]).is_empty(),"extra":extra.as_object().into_iter().flat_map(|o|o.keys()).collect::<Vec<_>>()});
    }
    Ok(m)
}

pub(super) async fn threads(app: &App, u: &Value) -> Result<Value> {
    let rows=app.all("SELECT t.uri,t.creator,t.members,t.updated_at,
        (SELECT COUNT(*) FROM messages m WHERE m.user_id=t.user_id AND m.thread=t.uri AND m.direction='in' AND m.type='Create' AND m.state='queued' AND m.read_at IS NULL) AS unread,
        m.direction,m.activity,m.published FROM threads t JOIN messages m ON m.id=(SELECT MAX(last.id) FROM messages last WHERE last.user_id=t.user_id AND last.thread=t.uri AND last.type='Create' AND (last.direction='out' OR last.state='queued')) WHERE t.user_id=? ORDER BY t.updated_at DESC LIMIT 200",json!([u["id"]])).await?;
    Ok(rows.iter().map(|r|json!({"uri":r["uri"],"creator":r["creator"],"members":stored(&r["members"],json!([])),"updatedAt":r["updated_at"],"unread":r["unread"],"last":{"direction":r["direction"],"published":r["published"],"activity":stored(&r["activity"],Value::Null)}})).collect())
}
pub(super) async fn thread(app: &App, u: &Value, uri: &Value, limit: i64) -> Result<Value> {
    let rows=app.all("SELECT id,direction,type,actor,activity,published,gap_before,read_at,read_by FROM messages WHERE user_id=? AND thread=? AND (direction='out' OR state='queued') ORDER BY published DESC,id DESC LIMIT ?",json!([u["id"],uri,limit.clamp(1,500)])).await?;
    let mut output = Vec::new();
    for r in rows.iter().rev() {
        let mut m = json!({"id":r["id"],"direction":r["direction"],"type":r["type"],"actor":r["actor"],"activity":stored(&r["activity"],Value::Null),"published":r["published"],"gapBefore":r["gap_before"],"readAt":r["read_at"],"readBy":stored(&r["read_by"],json!({}))});
        if r["direction"] == "out" {
            m["deliveries"]=json!(app.all("SELECT target,status,attempts,last_error FROM deliveries WHERE message_id=? AND user_id=?",json!([r["id"],u["id"]])).await?);
        }
        output.push(m);
    }
    Ok(json!(output))
}
pub(super) async fn get(app: &App, u: &Value, note: &Value) -> Result<Value> {
    let r=first(app,"SELECT id,direction,type,actor,thread,activity,published,read_at FROM messages WHERE user_id=? AND note_id=? AND (direction='out' OR state='queued')",json!([u["id"],note])).await?.ok_or_else(||err(404,"not_found","no such message"))?;
    Ok(
        json!({"id":r["id"],"direction":r["direction"],"type":r["type"],"actor":r["actor"],"thread":r["thread"],"activity":stored(&r["activity"],Value::Null),"published":r["published"],"readAt":r["read_at"]}),
    )
}
