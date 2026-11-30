use crate::runtime::{err, now, App};
use anyhow::Result;
use mail_core as core;
use serde_json::{json, Value};

pub async fn enc_keys(app: &App, user: i64) -> Result<Vec<Value>> {
    app.all(
        "SELECT n,public_key FROM enc_keys WHERE user_id=? AND kind='primary' ORDER BY n",
        json!([user]),
    )
    .await
}
pub async fn client_keys(app: &App, user: i64) -> Result<Vec<Value>> {
    app.all("SELECT n,public_key,label,token_id,hosted FROM enc_keys WHERE user_id=? AND kind='client' ORDER BY n",json!([user])).await
}
pub async fn next_key_n(app: &App, user: i64) -> Result<i64> {
    let row=app.first("UPDATE users SET key_seq=MAX(key_seq,(SELECT COALESCE(MAX(n),0) FROM enc_keys WHERE user_id=?1))+1 WHERE id=?1 RETURNING key_seq",json!([user])).await?;
    row["key_seq"]
        .as_i64()
        .ok_or_else(|| err(404, "not_found", "no such user"))
}
pub fn signing_key(app: &App, user: &Value) -> Result<(String, [u8; 32], [u8; 32])> {
    let handle = super::string(user, "handle");
    let version = user["sig_version"].as_u64().unwrap_or(1) as u32;
    let (secret, public) = core::derive_signing_key(&app.var("SIGNING_SEED"), handle, version)?;
    Ok((
        format!("{}#sig-{version}", app.actor(handle)),
        secret,
        public,
    ))
}
pub async fn create_server_key(app: &App, user: &Value, token: i64, label: &str) -> Result<Value> {
    if app.var("ALLOW_SERVER_KEYS") != "1" {
        return Err(err(
            403,
            "server_keys_disabled",
            "this instance does not hold keys for connectors",
        ));
    }
    let uid = super::id(user);
    if client_keys(app, uid).await?.len() >= 4 {
        return Err(err(
            400,
            "too_many_keys",
            "at most 4 agent keys; remove one first",
        ));
    }
    let n = next_key_n(app, uid).await?;
    let handle = super::string(user, "handle");
    let actor = app.actor(handle);
    let key_id = format!("{actor}#enc-{n}");
    let key = core::new_key_file(&format!("{handle}@{}", app.host()), &actor, &key_id)?;
    let private = core::unb64url(super::string(&key, "privateKey"))?;
    let wrapped = core::wrap_server_key(&app.var("SIGNING_SEED"), &key_id, &private)?;
    let label: String = label.chars().take(60).collect();
    let row=app.run("INSERT INTO enc_keys(user_id,n,public_key,created_at,kind,label,token_id,hosted,private_enc) SELECT ?1,?2,?3,?4,'client',nullif(?5,''),?6,1,?7 WHERE (SELECT COUNT(*) FROM enc_keys WHERE user_id=?1 AND kind='client')<4",json!([uid,n,key["publicKey"],now(),label,token,wrapped])).await?;
    if row["meta"]["changes"] == 0 {
        return Err(err(
            400,
            "too_many_keys",
            "at most 4 agent keys; remove one first",
        ));
    }
    Ok(json!({"n":n,"keyId":key_id}))
}
pub async fn server_key_for(app: &App, user: &Value, token: i64) -> Result<Option<Value>> {
    if app.var("ALLOW_SERVER_KEYS") != "1" {
        return Ok(None);
    }
    let row=app.first("SELECT n,public_key,private_enc FROM enc_keys WHERE user_id=? AND token_id=? AND kind='client' AND hosted=1 ORDER BY n DESC LIMIT 1",json!([super::id(user),token])).await?;
    let Some(wrapped) = row["private_enc"].as_str() else {
        return Ok(None);
    };
    let handle = super::string(user, "handle");
    let actor = app.actor(handle);
    let key_id = format!("{actor}#enc-{}", row["n"]);
    let private = core::unwrap_server_key(&app.var("SIGNING_SEED"), &key_id, wrapped)?;
    Ok(Some(
        json!({"type":"agent-mail-key","v":1,"address":format!("{handle}@{}",app.host()),"actor":actor,"keyId":key_id,"privateKey":core::b64url(&private),"publicKey":row["public_key"]}),
    ))
}
pub async fn build_actor(app: &App, user: &Value) -> Result<Value> {
    let handle = super::string(user, "handle");
    let actor = app.actor(handle);
    let uid = super::id(user);
    let (sid, _, pk) = signing_key(app, user)?;
    let signer = json!({"id":sid,"type":"Multikey","controller":actor,"publicKeyMultibase":core::multikey_encode("ed25519",&pk)?});
    let mut enc = vec![];
    let mut also = vec![];
    let mut hosted = vec![];
    let clients = client_keys(app, uid).await?;
    for row in clients
        .iter()
        .take(4)
        .chain(enc_keys(app, uid).await?.iter())
    {
        let kid = format!("{actor}#enc-{}", row["n"]);
        if row.get("hosted").is_some() {
            also.push(kid.clone());
            if row["hosted"] == 1 {
                hosted.push(kid.clone())
            }
        }
        let pk = core::unb64url(super::string(row, "public_key"))?;
        enc.push(json!({"id":kid,"type":"Multikey","controller":actor,"publicKeyMultibase":core::multikey_encode("x25519",&pk)?}));
    }
    let mut doc = json!({"@context":["https://www.w3.org/ns/activitystreams","https://w3id.org/security/multikey/v1",{"am":"https://spekkr.com/dwrtz/agent-mail/ns#","keyAgreement":{"@id":"https://w3id.org/security#keyAgreementMethod","@type":"@id"}}],
        "id":actor,"type":"Person","preferredUsername":handle,"name":user["name"],"inbox":format!("{actor}/inbox"),"outbox":format!("{actor}/outbox"),
        "assertionMethod":[signer],"keyAgreement":enc,"am:protocol":"agent-mail/0.1","am:readReceipts":user["read_receipts"]==1});
    if !also.is_empty() {
        doc["am:alsoEncryptTo"] = json!(also)
    }
    if !hosted.is_empty() {
        doc["am:serverKeys"] = json!(hosted)
    }
    Ok(doc)
}
