mod app;
mod mail;
mod public;
mod runtime;
mod test_routes;

use anyhow::Result;
use runtime::{err, iso_in, json, now, App, HttpError};
use serde_json::{json, Value};
use worker::{
    event, Context, Env, MessageBatch, MessageExt, Method, QueueRetryOptionsBuilder, Request,
    Response, ScheduleContext, ScheduledEvent,
};

#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
    respond(&App::new(env, ctx)?, req).await
}

async fn respond(app: &App, mut req: Request) -> Result<Response> {
    let path = req.path();
    match route(app, &mut req, &path).await {
        Ok(resp) => Ok(resp),
        Err(error) => match error.downcast_ref::<HttpError>() {
            Some(e) => {
                let mut r = json(&json!({"error":e.code,"detail":e.detail}), e.status)?;
                for (k, v) in &e.headers {
                    r.headers_mut().set(k, v)?;
                }
                Ok(r)
            }
            None => {
                worker::console_error!("request {} failed: {}", path, error);
                json(&json!({"error":"internal","detail":"internal error"}), 500)
            }
        },
    }
}

async fn route(app: &App, req: &mut Request, path: &str) -> Result<Response> {
    let m = req.method();
    if app.var("TEST_ROUTES") == "1" && path.starts_with("/__test/") {
        if let Some(r) = test_routes::route(app, req, path).await? {
            return Ok(r);
        }
    }
    if m == Method::Options
        && (path == "/mcp" || path.starts_with("/oauth/") || path.starts_with("/.well-known/"))
    {
        let mut r = Response::empty()?.with_status(204);
        let h = r.headers_mut();
        h.set("access-control-allow-origin", "*")?;
        h.set(
            "access-control-allow-methods",
            if path == "/.well-known/webfinger" {
                "GET"
            } else {
                "GET, POST, DELETE, OPTIONS"
            },
        )?;
        h.set("access-control-allow-headers","authorization, content-type, accept, mcp-session-id, mcp-protocol-version, last-event-id")?;
        h.set(
            "access-control-expose-headers",
            "mcp-session-id, www-authenticate",
        )?;
        h.set("access-control-max-age", "86400")?;
        return Ok(r);
    }
    if (path.starts_with("/api/") || (path.starts_with("/users/") && path.ends_with("/outbox")))
        && matches!(
            m,
            Method::Post | Method::Put | Method::Patch | Method::Delete
        )
        && req.headers().has("cookie")?
        && !req
            .headers()
            .get("authorization")?
            .unwrap_or_default()
            .starts_with("Bearer ")
        && req.headers().get("origin")?.as_deref() != Some(app.origin.as_str())
    {
        return Err(err(403, "bad_origin", "Origin must be this site"));
    }
    if path == "/api/config" && m == Method::Get {
        return json(
            &json!({"host":app.host(),"origin":app.origin,"serverKeys":app.var("ALLOW_SERVER_KEYS")=="1"}),
            200,
        );
    }
    if let Some(r) = app::route(app, req, path).await? {
        return Ok(r);
    }
    if let Some(r) = mail::route(app, req, path).await? {
        return Ok(r);
    }
    if matches!(m, Method::Get | Method::Head) {
        if let Some(r) = public::route(app, req, path)? {
            return Ok(r);
        }
    }
    Err(err(404, "not_found", "no such route"))
}

#[event(queue)]
async fn queue(batch: MessageBatch<Value>, env: Env, ctx: Context) -> Result<()> {
    let app = App::new(env, ctx)?;
    for m in batch.messages()? {
        match mail::consume(&app, m.body()).await {
            Ok(Some(delay)) => m.retry_with_options(
                &QueueRetryOptionsBuilder::new()
                    .with_delay_seconds(delay)
                    .build(),
            ),
            Ok(None) => m.ack(),
            Err(e) => {
                worker::console_error!("queue processing failed: {}", e);
                m.retry()
            }
        }
    }
    Ok(())
}

#[event(scheduled)]
async fn scheduled(_event: ScheduledEvent, env: Env, ctx: ScheduleContext) {
    if let Err(e) = maintenance(env, ctx).await {
        worker::console_error!("scheduled maintenance failed: {}", e);
    }
}

async fn maintenance(env: Env, ctx: ScheduleContext) -> Result<()> {
    let app = App::scheduled(env, ctx)?;
    let n = now();
    let cutoff = iso_in(-90 * 86400);
    let stmts=vec![
        ("DELETE FROM nonces WHERE expires_at < ?",json!([n])),
        ("DELETE FROM sessions WHERE expires_at < ?",json!([n])),
        ("DELETE FROM drafts WHERE expires_at < ?",json!([n])),
        ("DELETE FROM rate WHERE minute < ?",json!([&iso_in(-120)[..16]])),
        ("DELETE FROM actor_cache WHERE fetched_at < ?",json!([iso_in(-86400)])),
        ("DELETE FROM mcp_sessions WHERE last_seen_at < ?",json!([iso_in(-86400)])),
        ("DELETE FROM oauth_codes WHERE expires_at < ?",json!([n])),
        ("DELETE FROM oauth_tokens WHERE refresh_expires_at < ?",json!([n])),
        ("DELETE FROM oauth_clients WHERE source='registered' AND client_id NOT IN (SELECT client_id FROM api_tokens WHERE client_id IS NOT NULL) AND ((fetched_at=created_at AND created_at < ?) OR fetched_at < ?)",json!([iso_in(-7*86400),cutoff])),
        ("UPDATE approvals SET status='expired',decided_at=? WHERE status='pending' AND expires_at < ?",json!([n,n])),
        ("DELETE FROM approvals WHERE status NOT IN ('pending','approving') AND created_at < ?",json!([cutoff])),
    ];
    app.batch(stmts.into_iter().map(|(q, p)| (q.to_owned(), p)).collect())
        .await?;
    mail::requeue_stale(&app).await?;
    app::oauth::end_dead_grants(&app).await
}
