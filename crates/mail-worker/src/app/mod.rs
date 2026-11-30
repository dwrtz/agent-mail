//! HTTP account administration, OAuth grants and the MCP connector.
mod api;
pub mod auth;
mod hosted;
mod mcp;
mod messages;
pub mod oauth;
use crate::mail;
use crate::runtime::{err, iso_in, now as now_iso, App};
use anyhow::Result;
use serde_json::{json, Value};
use worker::{Method, Request, Response};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn id(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str()?.parse().ok())
        .unwrap_or_default()
}
fn cut(v: &str, max: usize) -> String {
    v.chars().take(max).collect()
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn stored(v: &Value, fallback: Value) -> Value {
    v.as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(fallback)
}
fn clamped(v: &Value, default: i64, max: i64) -> i64 {
    let n = id(v);
    if n == 0 {
        default
    } else {
        n.clamp(1, max)
    }
}
fn server_keys(app: &App) -> bool {
    app.var("ALLOW_SERVER_KEYS") == "1"
}
fn bad(msg: &str) -> anyhow::Error {
    err(400, "bad_request", msg)
}
fn reply(v: Value) -> Result<Response> {
    crate::runtime::json(&v, 200)
}
async fn first(app: &App, sql: &str, args: Value) -> Result<Option<Value>> {
    let v = app.first(sql, args).await?;
    Ok((!v.is_null()).then_some(v))
}
fn changed(r: &Value) -> i64 {
    id(&r["meta"]["changes"])
}
fn valid_url(app: &App, v: &str) -> bool {
    v.len() <= 2048
        && url::Url::parse(v).ok().is_some_and(|u| {
            u.has_host()
                && (u.scheme() == "https"
                    || (u.scheme() == "http"
                        && app.var("ALLOW_HTTP_LOCALHOST") == "1"
                        && matches!(u.host_str(), Some("localhost" | "127.0.0.1"))))
        })
}
fn query(url: &url::Url) -> Value {
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), json!(value)))
        .collect()
}
async fn body(req: &mut Request) -> Result<Value> {
    req.json::<Value>()
        .await
        .map_err(|_| bad("body must be JSON"))
}
async fn bounded(req: &mut Request, max: usize) -> Result<Vec<u8>> {
    use futures_util::StreamExt;
    let too_large = || err(413, "too_large", "request body is too large");
    if req
        .headers()
        .get("content-length")?
        .and_then(|n| n.parse::<usize>().ok())
        .is_some_and(|n| n > max)
    {
        return Err(too_large());
    }
    let mut stream = req.stream()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.len() > max - bytes.len() {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
fn cors(mut r: Response) -> Result<Response> {
    for (name,value) in [("access-control-allow-origin","*"),("access-control-allow-methods","GET, POST, DELETE, OPTIONS"),("access-control-allow-headers","authorization, content-type, accept, mcp-session-id, mcp-protocol-version, last-event-id"),("access-control-expose-headers","mcp-session-id, www-authenticate"),("access-control-max-age","86400")]{r.headers_mut().set(name,value)?;}
    Ok(r)
}
pub async fn route(app: &App, req: &mut Request, path: &str) -> Result<Option<Response>> {
    if let Some(r) = oauth::route(app, req, path).await? {
        return Ok(Some(r));
    }
    if path == "/mcp" {
        let caller = if req
            .headers()
            .get("authorization")?
            .is_some_and(|a| a.starts_with("Bearer "))
        {
            auth::authenticate(app, req).await?
        } else {
            None
        };
        let r = if let Some(c) = caller.filter(|v| !v["token"].is_null()) {
            mcp::handle(app, req, &c).await?
        } else {
            let mut r = crate::runtime::json(
                &json!({"error":"unauthorized","detail":"Authorization: Bearer <connector token or OAuth access token> required"}),
                401,
            )?;
            r.headers_mut().set(
                "www-authenticate",
                &format!(
                    "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
                    app.origin
                ),
            )?;
            r
        };
        return Ok(Some(cors(r)?));
    }
    if req.method() == Method::Post {
        if let Some(handle) = path
            .strip_prefix("/users/")
            .and_then(|p| p.strip_suffix("/outbox"))
            .filter(|s| !s.is_empty() && !s.contains('/'))
        {
            let c = auth::require_caller(app, req).await?;
            if c["user"]["handle"] != handle {
                return Err(err(403, "forbidden", "not your outbox"));
            }
            auth::scope(&c, "send")?;
            let result = finish(app, c, "send_message", body(req).await?).await?;
            return Ok(Some(crate::runtime::json(&result, 202)?));
        }
    }
    if !path.starts_with("/api/") || path == "/api/config" {
        return Ok(None);
    }
    if req.method() == Method::Post
        && matches!(
            path,
            "/api/auth/login" | "/api/auth/signup" | "/api/auth/logout"
        )
    {
        let (cookie, r) = match path {
            "/api/auth/signup" => (
                auth::signup(app, &req.json().await.unwrap_or(Value::Null)).await?,
                json!({"ok":true}),
            ),
            "/api/auth/login" => (
                auth::login(app, &req.json().await.unwrap_or(Value::Null)).await?,
                json!({"ok":true}),
            ),
            _ => (auth::logout(app, req).await?, json!({})),
        };
        let mut r = reply(r)?;
        r.headers_mut().set("set-cookie", &cookie)?;
        return Ok(Some(r));
    }
    let c = auth::require_caller(app, req).await?;
    Ok(Some(api::handle(app, req, &c, path).await?))
}

// Keep already-started sends and approval decisions alive across a client disconnect.
async fn finish(app: &App, c: Value, name: &'static str, args: Value) -> Result<Value> {
    let (tx, rx) = futures_channel::oneshot::channel();
    let state = app.clone();
    app.defer(async move {
        let _ = tx.send(mail::action(&state, &c, name, &args).await);
    });
    rx.await?
}
