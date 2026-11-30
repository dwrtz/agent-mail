//! Federated mail, local mailboxes, approval policy and durable delivery.
mod approvals;
pub mod attachments;
pub mod federation;
mod inboxq;
pub mod keys;
mod membership;
mod outbox;
mod receipts;

use crate::runtime::{err, App};
use anyhow::Result;
use serde_json::{json, Value};

pub use federation::route;
pub use outbox::requeue_stale;
fn id(v: &Value) -> i64 {
    v["id"].as_i64().unwrap_or_default()
}
fn string<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
fn is_url(app: &App, s: &str) -> bool {
    mail_core::is_url(s, app.var("ALLOW_HTTP_LOCALHOST") == "1")
}
pub async fn enqueue(app: &App, body: Value, delay: Option<u32>) -> Result<()> {
    let queue = app.env.queue("DELIVERY")?;
    let builder = worker::MessageBuilder::new(body);
    let msg = match delay {
        Some(d) => builder.delay_seconds(d),
        None => builder,
    };
    queue.send(msg.build()).await?;
    Ok(())
}
pub async fn consume(app: &App, msg: &Value) -> Result<Option<u32>> {
    if msg["kind"] == "doorbell" {
        inboxq::doorbell(app, msg["userId"].as_i64().unwrap_or_default(), true, false).await?;
        Ok(None)
    } else {
        outbox::deliver_one(app, id(msg)).await
    }
}

/// The owner API and both MCP transports share the same policy checks and D1 transactions.
pub async fn action(app: &App, c: &Value, name: &str, a: &Value) -> Result<Value> {
    let user = &c["user"];
    let uid = id(user);
    let token = c["token"]["id"].as_i64();
    let consumer = token
        .map(|n| format!("token:{n}"))
        .unwrap_or_else(|| "session".into());
    let required = match name {
        "resolve" | "pull" | "ack" | "list_requests" | "mark_read" => Some("read"),
        "prepare_message" | "send_message" => Some("send"),
        "approve" | "block" | "change_members" => Some("manage"),
        _ => None,
    };
    if let Some(scope) = required {
        if token.is_some()
            && !c["token"]["scopes"]
                .as_array()
                .is_some_and(|l| l.iter().any(|x| x == scope))
        {
            return Err(err(
                403,
                "insufficient_scope",
                &format!("this token does not have the {scope} scope"),
            ));
        }
    }
    if token.is_some()
        && matches!(
            name,
            "set_rule" | "doorbell_test" | "prepare_approval" | "decide_approval"
        )
    {
        return Err(err(
            403,
            "session_required",
            "only the owner, signed in to the web app, can do this",
        ));
    }
    let n = a["id"].as_i64().unwrap_or_default();
    let actor = string(a, "actor");
    match name {
        "pull" => {
            inboxq::pull(
                app,
                uid,
                &consumer,
                a["since"].as_i64().unwrap_or(0),
                a["limit"].as_i64().unwrap_or(50),
            )
            .await
        }
        "ack" => inboxq::ack(app, uid, &consumer, a).await,
        "counts" => inboxq::counts(app, uid, &consumer).await,
        "unread_messages" => Ok(json!(inboxq::unread_messages(app, uid).await?)),
        "list_requests" => {
            inboxq::list_requests(app, uid, a["limit"].as_i64().unwrap_or(100)).await
        }
        "set_rule" => {
            inboxq::set_rule(app, uid, string(a, "subject"), string(a, "action")).await?;
            Ok(json!({}))
        }
        "doorbell_test" => {
            if user["doorbell_url"].as_str().unwrap_or_default().is_empty() {
                return Err(err(400, "bad_request", "set a doorbell URL first"));
            }
            Ok(json!({"status":inboxq::doorbell(app,uid,false,true).await?}))
        }
        "resolve" => {
            let to: Vec<String> = serde_json::from_value(a["to"].clone()).map_err(|_| {
                err(
                    400,
                    "bad_request",
                    "to must list at least one handle or actor URL",
                )
            })?;
            Ok(json!({"actors":outbox::resolve_many(app,&to).await?}))
        }
        "mark_read" => outbox::mark_read(app, user, &a["noteIds"]).await,
        "prepare_message" => outbox::prepare(app, user, a, token).await,
        "send_message" => approvals::gated_send(app, c, a).await,
        "approve" => approvals::gated_approve(app, c, actor).await,
        "block" => approvals::gated_block(app, c, actor).await,
        "change_members" => {
            let mut body = a.clone();
            if a.get("threadId").is_some() {
                body["uri"] = a["threadId"].clone();
            }
            approvals::gated_members(app, c, &body).await
        }
        "list_approvals" => approvals::list_approvals(app, c, string(a, "status")).await,
        "cancel_approval" => approvals::cancel_approval(app, c, n).await,
        "pending_approvals" => Ok(json!(approvals::pending_approvals(app, uid, token).await?)),
        "prepare_approval" => approvals::prepare_approval(app, user, n).await,
        "decide_approval" => approvals::decide_approval(app, user, n, a["yes"] == true, a).await,
        _ => Err(err(404, "unknown_tool", &format!("no mail action {name}"))),
    }
}
