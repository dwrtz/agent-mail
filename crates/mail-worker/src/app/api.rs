use super::*;
use auth::{owner, scope};
use mail::keys::{client_keys, create_server_key, enc_keys, next_key_n};
use mail_core::{b64url, unb64url};

fn key_number(path: &str, prefix: &str) -> Option<i64> {
    path.strip_prefix(prefix)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()
}
fn header_name(v: &str) -> bool {
    (1..=64).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
fn extra_headers(text: &str, header: &str) -> Result<Value> {
    let mut headers = json!({});
    for line in text.lines().filter(|s| !s.trim().is_empty()) {
        let Some((k, v)) = line.split_once(':') else {
            return Err(bad("write one Name: value header per line"));
        };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        if !header_name(&k) {
            return Err(bad("header name: letters, digits and dashes"));
        }
        if [
            "content-type",
            "content-length",
            "host",
            "connection",
            "transfer-encoding",
            "cookie",
        ]
        .contains(&k.as_str())
            || k.eq_ignore_ascii_case(header)
        {
            return Err(bad(&format!("{k} cannot be set here")));
        }
        if v.is_empty() || v.len() > 2000 || v.contains(['\r', '\n']) {
            return Err(bad(&format!("header {k} needs a value")));
        }
        headers[k] = json!(v);
    }
    if headers.as_object().unwrap().len() > 5 {
        return Err(bad("at most 5 extra headers"));
    }
    Ok(headers)
}
async fn settings(app: &App, c: &Value, b: &Value) -> Result<Value> {
    let u = &c["user"];
    let user = &u["id"];
    let mut statements = Vec::new();
    let mut set = |key: &str, v: Value| {
        statements.push((
            format!("UPDATE users SET {key}=? WHERE id=?"),
            json!([v, user]),
        ))
    };
    if let Some(v) = b["name"].as_str() {
        set(
            "name",
            json!(if v.trim().is_empty() {
                s(&u["handle"]).into()
            } else {
                cut(v.trim(), 80)
            }),
        );
    }
    if let Some(v) = b["readReceipts"].as_bool() {
        set("read_receipts", json!(v as i64));
    }
    if let Some(v) = b["doorbellUrl"].as_str() {
        let v = v.trim();
        if !v.is_empty() && !valid_url(app, v) {
            return Err(bad("doorbell URL must be https"));
        }
        set("doorbell_url", json!((!v.is_empty()).then_some(v)));
    }
    let mut header = u["doorbell_header"].as_str().unwrap_or("Authorization");
    if let Some(v) = b["doorbellHeader"].as_str() {
        let v = v.trim().trim_end_matches(':').trim();
        if !v.is_empty() && !header_name(v) {
            return Err(bad("header name: letters, digits and dashes"));
        }
        header = if v.is_empty() { "Authorization" } else { v };
        set("doorbell_header", json!((!v.is_empty()).then_some(v)));
    }
    if let Some(v) = b["doorbellValue"].as_str() {
        let v = v.trim();
        let v = v
            .split_once(':')
            .filter(|(k, _)| k.eq_ignore_ascii_case(header))
            .map(|(_, v)| v.trim())
            .unwrap_or(v);
        set("doorbell_value", json!((!v.is_empty()).then_some(v)));
    }
    if let Some(v) = b["doorbellExtra"].as_str() {
        let h = extra_headers(v, header)?;
        set(
            "doorbell_extra",
            json!((h != json!({})).then(|| h.to_string())),
        );
    }
    if !statements.is_empty() {
        app.batch(statements).await?;
    }
    let mut c = c.clone();
    c["user"] = app
        .first("SELECT * FROM users WHERE id=?", json!([user]))
        .await?;
    Ok(json!({"user":messages::me(app,&c).await?}))
}
async fn add_key(app: &App, c: &Value, b: &Value, client: bool) -> Result<Value> {
    let u = &c["user"];
    let user = id(&u["id"]);
    let actor = app.actor(s(&u["handle"]));
    let raw = unb64url(s(&b["publicKey"])).map_err(|_| bad("publicKey must be base64url"))?;
    if raw.len() != 32 {
        return Err(bad("publicKey must be 32 bytes"));
    }
    let public = b64url(&raw);
    let rows = if client {
        client_keys(app, user).await?
    } else {
        enc_keys(app, user).await?
    };
    let result = |n: i64| {
        if client {
            json!({"n":n,"keyId":format!("{actor}#enc-{n}")})
        } else {
            json!({"keyId":format!("{actor}#enc-{n}")})
        }
    };
    if let Some(k) = rows.iter().find(|k| k["public_key"] == public) {
        return Ok(result(id(&k["n"])));
    }
    if client {
        if enc_keys(app, user)
            .await?
            .iter()
            .any(|k| k["public_key"] == public)
        {
            return Err(bad("that is one of your own keys"));
        }
        if rows.len() >= 4 {
            return Err(err(
                400,
                "too_many_keys",
                "at most 4 agent keys; remove one first",
            ));
        }
    }
    let n = next_key_n(app, user).await?;
    if client {
        let label = cut(s(&b["label"]).trim(), 60);
        let grant = (!b["tokenId"].is_null()).then(|| id(&b["tokenId"]));
        let inserted=app.run("INSERT INTO enc_keys (user_id,n,public_key,created_at,kind,label,token_id) SELECT ?1,?2,?3,?4,'client',?5,?6 WHERE (?6 IS NULL OR EXISTS (SELECT 1 FROM api_tokens WHERE user_id=?1 AND id=?6)) AND (SELECT COUNT(*) FROM enc_keys WHERE user_id=?1 AND kind='client')<4 AND NOT EXISTS (SELECT 1 FROM enc_keys WHERE user_id=?1 AND public_key=?3)",json!([user,n,public,now_iso(),(!label.is_empty()).then_some(label),grant])).await?;
        if changed(&inserted) == 0 {
            if let Some(k) = client_keys(app, user)
                .await?
                .iter()
                .find(|k| k["public_key"] == public)
            {
                return Ok(result(id(&k["n"])));
            }
            if client_keys(app, user).await?.len() >= 4 {
                return Err(err(
                    400,
                    "too_many_keys",
                    "at most 4 agent keys; remove one first",
                ));
            }
            return Err(bad("no such token or unavailable key"));
        }
    } else {
        app.run("INSERT INTO enc_keys (user_id,n,public_key,created_at,kind) SELECT ?1,?2,?3,?4,'primary' WHERE NOT EXISTS (SELECT 1 FROM enc_keys WHERE user_id=?1 AND kind='primary' AND public_key=?3)",json!([user,n,public,now_iso()])).await?;
        let k = app
            .first(
                "SELECT n FROM enc_keys WHERE user_id=? AND kind='primary' AND public_key=?",
                json!([user, public]),
            )
            .await?;
        return Ok(result(id(&k["n"])));
    }
    Ok(result(n))
}
pub(super) async fn handle(
    app: &App,
    req: &mut Request,
    c: &Value,
    path: &str,
) -> Result<Response> {
    let m = req.method();
    let q = query(&req.url()?);
    let u = &c["user"];
    let user = id(&u["id"]);
    if m == Method::Delete {
        if let Some(n) = key_number(path, "/api/keys/encryption/") {
            owner(c)?;
            let ks = enc_keys(app, user).await?;
            if ks.len() <= 1 {
                return Err(bad("cannot remove your only key"));
            }
            if ks.last().is_some_and(|k| k["n"] == n) {
                return Err(bad("cannot remove your newest key"));
            }
            app.run("DELETE FROM enc_keys WHERE user_id=?1 AND n=?2 AND kind='primary' AND n<(SELECT MAX(n) FROM enc_keys WHERE user_id=?1 AND kind='primary')",json!([user,n])).await?;
            return reply(json!({}));
        }
        if let Some(n) = key_number(path, "/api/keys/client/") {
            owner(c)?;
            app.run(
                "DELETE FROM enc_keys WHERE user_id=? AND n=? AND kind='client'",
                json!([user, n]),
            )
            .await?;
            return reply(json!({}));
        }
        if let Some(n) = key_number(path, "/api/tokens/") {
            owner(c)?;
            auth::revoke_token(app, user, n).await?;
            return reply(json!({}));
        }
    }
    if m == Method::Post {
        if let Some((n, action)) = path
            .strip_prefix("/api/approvals/")
            .and_then(|p| p.split_once('/'))
            .and_then(|(n, a)| Some((n.parse::<i64>().ok()?, a)))
        {
            if action == "cancel" {
                return reply(mail::action(app, c, "cancel_approval", &json!({"id":n})).await?);
            }
            owner(c)?;
            if action == "prepare" {
                return reply(mail::action(app, c, "prepare_approval", &json!({"id":n})).await?);
            }
            if matches!(action, "approve" | "deny") {
                let mut b = if action == "approve" {
                    req.json::<Value>().await.unwrap_or_else(|_| json!({}))
                } else {
                    json!({})
                };
                if !b.is_object() {
                    return Err(bad("body must be an object"));
                }
                b["id"] = json!(n);
                b["yes"] = json!(action == "approve");
                return reply(finish(app, c.clone(), "decide_approval", b).await?);
            }
        }
    }
    let result = match (m, path) {
        (Method::Get, "/api/me") => json!({"user":messages::me(app,c).await?}),
        (Method::Put, "/api/keys/encryption" | "/api/keys/client") => {
            owner(c)?;
            add_key(app, c, &body(req).await?, path.ends_with("/client")).await?
        }
        (Method::Put, "/api/settings") => {
            owner(c)?;
            settings(app, c, &body(req).await?).await?
        }
        (Method::Post, "/api/doorbell/test") => {
            owner(c)?;
            if s(&u["doorbell_url"]).is_empty() {
                return Err(bad("set a doorbell URL first"));
            }
            mail::action(app, c, "doorbell_test", &json!({})).await?
        }
        (Method::Get, "/api/tokens") => {
            owner(c)?;
            let keys = client_keys(app, user).await?;
            let actor = app.actor(s(&u["handle"]));
            let mut rows=app.all("SELECT id,label,kind,scopes,ask,created_at,last_used_at FROM api_tokens WHERE user_id=? ORDER BY id",json!([user])).await?;
            for t in &mut rows {
                let k = keys.iter().find(|k| k["token_id"] == t["id"]);
                t["scopes"] = json!(auth::pick(&t["scopes"], auth::SCOPES));
                t["ask"] = json!(auth::pick(&t["ask"], auth::ASKS));
                t["keyId"] = json!(k.map(|k| format!("{actor}#enc-{}", k["n"])));
                t["serverKey"] = json!(k.is_some_and(|k| k["hosted"] == 1));
            }
            json!({"tokens":rows})
        }
        (Method::Post, "/api/tokens") => {
            owner(c)?;
            let b = body(req).await?;
            let hosted = b["serverKey"] == true;
            if hosted && !server_keys(app) {
                return Err(err(
                    403,
                    "server_keys_disabled",
                    "this instance does not hold keys for connectors",
                ));
            }
            let mut t = auth::create_token(app, user, &b, None).await?;
            if hosted {
                let grant = id(&t["id"]);
                match create_server_key(app, u, grant, s(&b["label"])).await {
                    Ok(k) => t["serverKeyId"] = k["keyId"].clone(),
                    Err(e) => {
                        auth::revoke_token(app, user, grant).await?;
                        return Err(e);
                    }
                }
            }
            t
        }
        (Method::Put, "/api/rules") => {
            owner(c)?;
            mail::action(app, c, "set_rule", &body(req).await?).await?;
            json!({})
        }
        (Method::Delete, "/api/rules") => {
            owner(c)?;
            app.run(
                "DELETE FROM rules WHERE user_id=? AND subject=?",
                json!([user, s(&q["subject"])]),
            )
            .await?;
            json!({})
        }
        (Method::Get, "/api/oauth/client") => {
            owner(c)?;
            oauth::info(app, &q).await?
        }
        (Method::Post, "/api/oauth/approve") => {
            owner(c)?;
            oauth::approve(app, u, &body(req).await?).await?
        }
        (Method::Post, "/api/resolve") => {
            scope(c, "read")?;
            mail::action(app, c, "resolve", &body(req).await?).await?
        }
        (Method::Get, "/api/threads") => {
            scope(c, "read")?;
            messages::threads(app, u).await?
        }
        (Method::Get, "/api/threads/messages") => {
            scope(c, "read")?;
            messages::thread(app, u, &q["uri"], clamped(&q["limit"], 500, 500)).await?
        }
        (Method::Get, "/api/queue") => {
            scope(c, "read")?;
            mail::action(
                app,
                c,
                "pull",
                &json!({"since":id(&q["since"]),"limit":clamped(&q["limit"],50,100)}),
            )
            .await?
        }
        (Method::Post, "/api/queue/ack") => {
            scope(c, "read")?;
            mail::action(app, c, "ack", &body(req).await?).await?
        }
        (Method::Get, "/api/requests") => {
            scope(c, "read")?;
            mail::action(app, c, "list_requests", &json!({})).await?
        }
        (Method::Get, "/api/rules") => {
            scope(c, "read")?;
            json!(app.all("SELECT subject,action,created_at FROM rules WHERE user_id=? ORDER BY created_at",json!([user])).await?)
        }
        (Method::Post, "/api/messages/read") => {
            scope(c, "read")?;
            mail::action(app, c, "mark_read", &body(req).await?).await?
        }
        (Method::Get, "/api/approvals") => mail::action(app, c, "list_approvals", &q).await?,
        (Method::Post, "/api/attachments/fetch") => {
            scope(c, "read")?;
            return Ok(Response::from_bytes(
                mail::attachments::fetch(app, u, &body(req).await?).await?,
            )?);
        }
        (Method::Post, "/api/outbox/prepare") => {
            scope(c, "send")?;
            mail::action(app, c, "prepare_message", &body(req).await?).await?
        }
        (Method::Post, "/api/attachments") => {
            scope(c, "send")?;
            mail::attachments::upload(app, u, bounded(req, 25 * 1024 * 1024).await?).await?
        }
        (
            Method::Post,
            "/api/requests/approve" | "/api/requests/block" | "/api/threads/members",
        ) => {
            scope(c, "manage")?;
            let op = match path {
                "/api/requests/approve" => "approve",
                "/api/requests/block" => "block",
                _ => "change_members",
            };
            mail::action(app, c, op, &body(req).await?).await?
        }
        _ => return Err(err(404, "not_found", "no such route")),
    };
    reply(result)
}
