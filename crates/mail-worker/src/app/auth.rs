use super::*;
use mail_core::{b64url, unb64url};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use wasm_bindgen::prelude::*;

pub(super) const SCOPES: &[&str] = &["read", "send", "manage"];
pub(super) const ASKS: &[&str] = &["first_contact", "policy", "members", "all_sends"];
pub(super) const DEFAULT_ASK: &[&str] = &["first_contact", "policy", "members"];

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_namespace = ["crypto", "subtle"], js_name = importKey)]
    async fn import_key(
        format: &str,
        bytes: &[u8],
        algorithm: &str,
        extractable: bool,
        usage: &js_sys::Array,
    ) -> std::result::Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_namespace = ["crypto", "subtle"], js_name = deriveBits)]
    async fn derive_bits(
        algorithm: &js_sys::Object,
        key: &JsValue,
        bits: u32,
    ) -> std::result::Result<JsValue, JsValue>;
}

// Keep the original PBKDF2 parameters and use the platform implementation, as on the web.
async fn password_hash(password: &str, salt: &[u8]) -> Result<Vec<u8>> {
    let usage = js_sys::Array::of1(&"deriveBits".into());
    let fail = |_| anyhow::anyhow!("password hashing failed");
    let key = import_key("raw", password.as_bytes(), "PBKDF2", false, &usage)
        .await
        .map_err(fail)?;
    let p = js_sys::Object::new();
    for (key, value) in [
        ("name", "PBKDF2".into()),
        ("hash", "SHA-256".into()),
        ("iterations", 100_000u32.into()),
        ("salt", js_sys::Uint8Array::from(salt).into()),
    ] {
        js_sys::Reflect::set(&p, &key.into(), &value).map_err(fail)?;
    }
    Ok(js_sys::Uint8Array::new(&derive_bits(&p, &key, 256).await.map_err(fail)?).to_vec())
}

pub(super) fn random(n: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0; n];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("random source: {e}"))?;
    Ok(bytes)
}
pub(super) fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}
pub(super) fn pick<'a>(v: &Value, allowed: &[&'a str]) -> Vec<&'a str> {
    allowed
        .iter()
        .copied()
        .filter(|s| match v {
            Value::Array(a) => a.iter().any(|v| v.as_str() == Some(s)),
            Value::String(t) => t
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|v| v == *s),
            _ => false,
        })
        .collect()
}
pub(super) fn allowed_email(app: &App, email: &str) -> bool {
    let allowed = app.var("ALLOWED_EMAILS");
    let mut list = allowed
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .peekable();
    list.peek().is_none() || list.any(|v| v.eq_ignore_ascii_case(email.trim()))
}
pub(super) fn cookie(app: &App, token: &str, seconds: i64) -> String {
    let secure = if app.origin.starts_with("https:") {
        "; Secure"
    } else {
        ""
    };
    format!("am_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={seconds}{secure}")
}
fn session_cookie(req: &Request) -> Result<Option<String>> {
    let cookies = req.headers().get("cookie")?.unwrap_or_default();
    Ok(cookies
        .split(';')
        .map(str::trim)
        .find_map(|s| s.strip_prefix("am_session="))
        .filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
        .map(str::to_owned))
}
async fn new_session(app: &App, user: &Value) -> Result<String> {
    let token = b64url(&random(32)?);
    let age = 30 * 86400;
    app.run(
        "INSERT INTO sessions (token_hash,user_id,expires_at) VALUES (?,?,?)",
        json!([hash(&token), user, iso_in(age)]),
    )
    .await?;
    Ok(cookie(app, &token, age))
}
pub(super) async fn signup(app: &App, b: &Value) -> Result<String> {
    let email = s(&b["email"]).trim();
    let password = s(&b["password"]);
    let handle = s(&b["handle"]).trim().to_ascii_lowercase();
    let name = cut(s(&b["name"]).trim(), 80);
    let (local, domain) = email.split_once('@').unwrap_or_default();
    if local.is_empty()
        || domain.contains('@')
        || !domain
            .rsplit_once('.')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
        || email.chars().any(char::is_whitespace)
    {
        return Err(bad("enter a valid email"));
    }
    if !allowed_email(app, email) {
        return Err(err(403, "email_not_allowed", "This instance is private."));
    }
    if app.var("ALLOW_SIGNUP") == "0" {
        return Err(err(
            403,
            "signup_closed",
            "Sign-up is closed on this instance.",
        ));
    }
    if password.encode_utf16().count() < 10 {
        return Err(bad("password must be at least 10 characters"));
    }
    if !(1..=32).contains(&handle.len())
        || !handle
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return Err(bad("handle: 1-32 of a-z, 0-9, _"));
    }
    let salt = random(16)?;
    let derived = password_hash(password, &salt).await?;
    let row=first(app,"INSERT OR IGNORE INTO users (handle,email,name,pw_hash,pw_salt,created_at) VALUES (?,?,?,?,?,?) RETURNING id",
        json!([handle,email,if name.is_empty(){&handle}else{&name},b64url(&derived),b64url(&salt),now_iso()])).await?
        .ok_or_else(||err(409,"taken","that handle or email is already used"))?;
    new_session(app, &row["id"]).await
}
pub(super) async fn login(app: &App, b: &Value) -> Result<String> {
    let email = s(&b["email"]).trim();
    if !allowed_email(app, email) {
        return Err(err(403, "email_not_allowed", "This instance is private."));
    }
    let user = first(
        app,
        "SELECT id,pw_hash,pw_salt FROM users WHERE email=?",
        json!([email]),
    )
    .await?
    .unwrap_or(Value::Null);
    let salt = if user.is_null() {
        vec![0; 16]
    } else {
        unb64url(s(&user["pw_salt"]))?
    };
    let actual = password_hash(s(&b["password"]), &salt).await?;
    if user.is_null() || !bool::from(actual.as_slice().ct_eq(&unb64url(s(&user["pw_hash"]))?)) {
        return Err(err(401, "bad_credentials", "wrong email or password"));
    }
    new_session(app, &user["id"]).await
}
pub(super) async fn logout(app: &App, req: &Request) -> Result<String> {
    if let Some(token) = session_cookie(req)? {
        app.run(
            "DELETE FROM sessions WHERE token_hash=?",
            json!([hash(&token)]),
        )
        .await?;
    }
    Ok(cookie(app, "", 0))
}

pub async fn authenticate(app: &App, req: &Request) -> Result<Option<Value>> {
    let authorization = req.headers().get("authorization")?.unwrap_or_default();
    let mut caller;
    let user_id;
    if let Some(bearer) = authorization.strip_prefix("Bearer ") {
        let h = hash(bearer.trim());
        let cols="t.id,t.user_id,t.label,t.kind,t.scopes,t.ask, EXISTS(SELECT 1 FROM enc_keys e WHERE e.token_id=t.id AND e.kind='client' AND e.hosted=1) AS hosted";
        let mut t = first(
            app,
            &format!("SELECT {cols} FROM api_tokens t WHERE t.token_hash=? AND t.kind='token'"),
            json!([h]),
        )
        .await?;
        if t.is_none() {
            t=first(app,&format!("SELECT {cols} FROM oauth_tokens o JOIN api_tokens t ON t.id=o.token_id AND t.kind='oauth' AND t.client_id=o.client_id WHERE o.access_hash=? AND o.access_expires_at>? AND o.rotated_at IS NULL"),json!([h,now_iso()])).await?;
        }
        let Some(t) = t else { return Ok(None) };
        app.run(
            "UPDATE api_tokens SET last_used_at=? WHERE id=?",
            json!([now_iso(), t["id"]]),
        )
        .await?;
        user_id = t["user_id"].clone();
        caller = json!({"via":"token","token":{"id":t["id"],"label":t["label"],"kind":t["kind"],"scopes":pick(&t["scopes"],SCOPES),"ask":pick(&t["ask"],ASKS),"hosted":t["hosted"]==1 && server_keys(app)}});
    } else {
        let Some(token) = session_cookie(req)? else {
            return Ok(None);
        };
        let Some(session) = first(
            app,
            "SELECT user_id FROM sessions WHERE token_hash=? AND expires_at>?",
            json!([hash(&token), now_iso()]),
        )
        .await?
        else {
            return Ok(None);
        };
        user_id = session["user_id"].clone();
        caller = json!({"via":"session"});
    }
    let Some(user) = first(app, "SELECT * FROM users WHERE id=?", json!([user_id])).await? else {
        return Ok(None);
    };
    if !allowed_email(app, s(&user["email"])) {
        return Ok(None);
    }
    caller["user"] = user;
    Ok(Some(caller))
}
pub async fn require_caller(app: &App, req: &Request) -> Result<Value> {
    authenticate(app, req)
        .await?
        .ok_or_else(|| err(401, "unauthorized", "sign in or send a connector token"))
}
pub(super) fn owner(c: &Value) -> Result<()> {
    if c["via"] != "session" {
        return Err(err(
            403,
            "session_required",
            "only the owner, signed in to the web app, can do this",
        ));
    }
    Ok(())
}
pub(super) fn scope(c: &Value, scope: &str) -> Result<()> {
    if !c["token"].is_null() && !array(&c["token"]["scopes"]).iter().any(|v| v == scope) {
        return Err(err(
            403,
            "insufficient_scope",
            &format!("this token does not have the {scope} scope"),
        ));
    }
    Ok(())
}
pub(super) fn consumer(c: &Value) -> String {
    c["token"]["id"]
        .as_i64()
        .map(|n| format!("token:{n}"))
        .unwrap_or_else(|| "session".into())
}

pub(super) async fn create_token(
    app: &App,
    user: i64,
    o: &Value,
    client_id: Option<&str>,
) -> Result<Value> {
    let scopes = match o.get("scopes") {
        Some(v) => pick(v, SCOPES),
        None => SCOPES.to_vec(),
    };
    if scopes.is_empty() {
        return Err(bad(
            "scopes must include at least one of read, send, manage",
        ));
    }
    let ask = match o.get("ask") {
        Some(v) => pick(v, ASKS),
        None => DEFAULT_ASK.to_vec(),
    };
    let kind = if client_id.is_some() {
        "oauth"
    } else {
        "token"
    };
    let (token, hash) = if client_id.is_some() {
        (None, format!("oauth:{}", b64url(&random(18)?)))
    } else {
        let t = format!("am_{}", b64url(&random(32)?));
        let h = hash(&t);
        (Some(t), h)
    };
    let label = s(&o["label"]);
    let label = if !label.is_empty() {
        cut(label, 60)
    } else if client_id.is_some() {
        "connector".into()
    } else {
        "agent".into()
    };
    app.batch(vec![
        ("INSERT INTO api_tokens (user_id,label,token_hash,created_at,scopes,ask,kind,client_id) VALUES (?,?,?,?,?,?,?,?)".into(),json!([user,label,hash,now_iso(),scopes.join(" "),ask.join(" "),kind,client_id])),
        ("INSERT INTO consumers (user_id,consumer,upto) SELECT ?1,'token:'||id,(SELECT COALESCE(MAX(cursor),0) FROM inbox_queue WHERE user_id=?1) FROM api_tokens WHERE token_hash=?2".into(),json!([user,hash]))
    ]).await?;
    let row = first(
        app,
        "SELECT id FROM api_tokens WHERE token_hash=?",
        json!([hash]),
    )
    .await?
    .ok_or_else(|| err(401, "unauthorized", "grant was revoked"))?;
    Ok(json!({"id":row["id"],"token":token,"scopes":scopes,"ask":ask}))
}
pub(crate) async fn revoke_token(app: &App, user: i64, id: i64) -> Result<()> {
    if first(
        app,
        "SELECT id FROM api_tokens WHERE id=? AND user_id=?",
        json!([id, user]),
    )
    .await?
    .is_none()
    {
        return Ok(());
    }
    let position = format!("token:{id}");
    app.batch(vec![
        ("DELETE FROM api_tokens WHERE id=? AND user_id=?".into(),json!([id,user])),
        ("DELETE FROM oauth_tokens WHERE token_id=?".into(),json!([id])),
        ("DELETE FROM enc_keys WHERE user_id=? AND kind='client' AND token_id=?".into(),json!([user,id])),
        ("DELETE FROM consumers WHERE user_id=? AND consumer=?".into(),json!([user,position])),
        ("DELETE FROM consumer_acks WHERE user_id=? AND consumer=?".into(),json!([user,position])),
        ("UPDATE approvals SET status='cancelled',decided_at=? WHERE user_id=? AND token_id=? AND status='pending'".into(),json!([now_iso(),user,id]))
    ]).await?;
    Ok(())
}
