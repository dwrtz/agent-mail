use super::*;
use crate::runtime::HttpError;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{sync::OnceLock, time::Duration};

const UNREAD: &str = "inbox://unread";
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
fn description(c: &Value) -> &'static Value {
    static RAW: OnceLock<Value> = OnceLock::new();
    static HOSTED: OnceLock<Value> = OnceLock::new();
    if c["token"]["hosted"] == true {
        HOSTED.get_or_init(|| {
            serde_json::from_str(include_str!("hosted-tools.json"))
                .expect("hosted tool definitions")
        })
    } else {
        RAW.get_or_init(|| {
            serde_json::from_str(include_str!("raw-tools.json")).expect("raw tool definitions")
        })
    }
}
fn rpc(id: &Value, result: Value) -> Result<Response> {
    reply(json!({"jsonrpc":"2.0","id":id,"result":result}))
}
fn error(id: &Value, code: i64, msg: &str, status: u16) -> Result<Response> {
    crate::runtime::json(
        &json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}}),
        status,
    )
}
pub(super) async fn unread(app: &App, c: &Value) -> Result<Value> {
    let mut r = mail::action(app, c, "counts", &json!({})).await?;
    r["pendingApprovals"] = mail::action(app, c, "pending_approvals", &json!({})).await?;
    Ok(r)
}
async fn session(app: &App, c: &Value, req: &Request) -> Result<Option<Value>> {
    let Some(sid) = req.headers().get("mcp-session-id")? else {
        return Ok(None);
    };
    first(
        app,
        "UPDATE mcp_sessions SET last_seen_at=? WHERE id=? AND user_id=? RETURNING id,subscribed",
        json!([now_iso(), sid, c["user"]["id"]]),
    )
    .await
}
async fn call(app: &App, c: &Value, name: &str, a: &Value) -> Result<Value> {
    let tool = array(&description(c)["tools"])
        .iter()
        .find(|t| t["name"] == name)
        .ok_or_else(|| err(404, "unknown_tool", &format!("no tool {name}")))?;
    if let Some(scope) = tool["scope"].as_str() {
        auth::scope(c, scope)?;
    }
    if c["token"]["hosted"] == true {
        return hosted::call(app, c, name, a).await;
    }
    let u = &c["user"];
    match name {
        "whoami" => {
            let m = messages::me(app, c).await?;
            let t = &c["token"];
            Ok(
                json!({"address":m["address"],"actor":m["actor"],"encKeyId":array(&m["encKeys"]).last().map(|k|&k["keyId"]),"clientKeyIds":array(&m["clientKeys"]).iter().map(|k|&k["keyId"]).collect::<Vec<_>>(),"readReceipts":m["readReceipts"],"agent":t["label"],"scopes":t["scopes"],"ask":t["ask"]}),
            )
        }
        "list_threads" => Ok(json!({"threads":messages::threads(app,u).await?})),
        "thread_messages" => Ok(
            json!({"threadId":a["threadId"],"messages":messages::thread(app,u,&a["threadId"],clamped(&a["limit"],50,500)).await?}),
        ),
        "get_message" => messages::get(app, u, &a["noteId"]).await,
        "fetch_attachment" => {
            if id(&a["size"]) > 5 * 1024 * 1024 {
                return Err(err(
                    413,
                    "too_large",
                    "use POST /api/attachments/fetch for files over 5 MiB",
                ));
            }
            Ok(json!({"base64":STANDARD.encode(mail::attachments::fetch(app,u,a).await?)}))
        }
        "upload_attachment" => {
            let encoded = a["base64"]
                .as_str()
                .filter(|s| s.len() <= 7_000_000)
                .ok_or_else(|| {
                    err(
                        413,
                        "too_large",
                        "use POST /api/attachments for files over 5 MiB",
                    )
                })?;
            let bytes = STANDARD
                .decode(encoded)
                .map_err(|_| bad("base64 is not valid"))?;
            mail::attachments::upload(app, u, bytes).await
        }
        "send_message" => finish(app, c.clone(), "send_message", a.clone()).await,
        _ => mail::action(app, c, name, a).await,
    }
}
pub(super) async fn handle(app: &App, req: &mut Request, c: &Value) -> Result<Response> {
    match req.method() {
        Method::Delete => {
            if let Some(sid) = req.headers().get("mcp-session-id")? {
                app.run(
                    "DELETE FROM mcp_sessions WHERE id=? AND user_id=?",
                    json!([sid, c["user"]["id"]]),
                )
                .await?;
            }
            return Ok(Response::empty()?.with_status(204));
        }
        Method::Get
            if req
                .headers()
                .get("accept")?
                .unwrap_or_default()
                .contains("text/event-stream") =>
        {
            let Some(sess) = session(app, c, req).await? else {
                return error(
                    &Value::Null,
                    -32001,
                    "unknown or missing Mcp-Session-Id",
                    404,
                );
            };
            return stream(app, c, &sess).await;
        }
        Method::Post => {}
        _ => {
            let mut r =
                Response::ok("Use POST, or GET with Accept: text/event-stream")?.with_status(405);
            r.headers_mut().set("allow", "GET, POST, DELETE")?;
            return Ok(r);
        }
    }
    let msg: Value = match req.json().await {
        Ok(v) => v,
        Err(_) => return error(&Value::Null, -32700, "parse error", 400),
    };
    let id = &msg["id"];
    let p = &msg["params"];
    if msg.is_array() {
        return error(id, -32600, "batches are not supported", 400);
    }
    if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() {
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return Ok(Response::empty()?.with_status(202));
        }
        return error(id, -32600, "invalid request", 400);
    }
    let method = s(&msg["method"]);
    if method == "initialize" {
        let sid = uuid::Uuid::new_v4().to_string();
        app.run("INSERT INTO mcp_sessions (id,user_id,subscribed,created_at,last_seen_at) VALUES (?1,?2,0,?3,?3)",json!([sid,c["user"]["id"],now_iso()])).await?;
        let protocol = VERSIONS
            .iter()
            .find(|v| **v == p["protocolVersion"])
            .unwrap_or(&VERSIONS[0]);
        let mut r = rpc(
            id,
            json!({"protocolVersion":protocol,"capabilities":{"tools":{"listChanged":false},"resources":{"subscribe":true,"listChanged":false}},"serverInfo":{"name":"agent-mail","title":"Agent Mail","version":env!("CARGO_PKG_VERSION")},"instructions":description(c)["instructions"]}),
        )?;
        r.headers_mut().set("mcp-session-id", &sid)?;
        return Ok(r);
    }
    let Some(sess) = session(app, c, req).await? else {
        return error(
            id,
            -32001,
            "unknown or missing Mcp-Session-Id; initialize first",
            404,
        );
    };
    if id.is_null() {
        return Ok(Response::empty()?.with_status(202));
    }
    let r = match method {
        "ping" => json!({}),
        "tools/list" => {
            let tools = array(&description(c)["tools"])
                .iter()
                .filter(|t| {
                    t["scope"]
                        .as_str()
                        .is_none_or(|v| auth::scope(c, v).is_ok())
                })
                .map(|v| {
                    let mut t = v.clone();
                    t.as_object_mut().unwrap().remove("scope");
                    t
                })
                .collect::<Vec<_>>();
            json!({"tools":tools})
        }
        "tools/call" => match call(app, c, s(&p["name"]), &p["arguments"]).await {
            Ok(v) => {
                json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v})
            }
            Err(e) => match e.downcast_ref::<HttpError>() {
                Some(e) if e.code == "unknown_tool" => return error(id, -32602, &e.detail, 200),
                Some(e) => {
                    json!({"content":[{"type":"text","text":json!({"error":e.code,"detail":e.detail}).to_string()}],"isError":true})
                }
                None => return Err(e),
            },
        },
        "resources/list" => {
            json!({"resources":[{"uri":UNREAD,"name":"Unread inbox","description":"Unread count and latest unacked cursor for this agent, pending requests, and approvals still waiting for the owner.","mimeType":"application/json"}]})
        }
        "resources/templates/list" => json!({"resourceTemplates":[]}),
        "resources/read" | "resources/subscribe" | "resources/unsubscribe" => {
            if p["uri"] != UNREAD {
                return error(id, -32002, "resource not found", 200);
            }
            if method == "resources/read" {
                json!({"contents":[{"uri":UNREAD,"mimeType":"application/json","text":unread(app,c).await?.to_string()}]})
            } else {
                app.run(
                    "UPDATE mcp_sessions SET subscribed=? WHERE id=?",
                    json!([(method == "resources/subscribe") as i64, sess["id"]]),
                )
                .await?;
                json!({})
            }
        }
        "prompts/list" => json!({"prompts":[]}),
        _ => return error(id, -32601, &format!("method not found: {method}"), 200),
    };
    rpc(id, r)
}
const POLL:&str="SELECT (SELECT subscribed FROM mcp_sessions WHERE id=?3) AS subscribed,
    (SELECT COUNT(*) FROM messages WHERE user_id=?1 AND direction='in' AND state='request') AS requests,
    (SELECT COALESCE(MAX(q.cursor),0) FROM inbox_queue q WHERE q.user_id=?1 AND q.cursor>COALESCE((SELECT upto FROM consumers WHERE user_id=?1 AND consumer=?2),0) AND NOT EXISTS(SELECT 1 FROM consumer_acks a WHERE a.user_id=?1 AND a.consumer=?2 AND a.cursor=q.cursor)) AS latest,
    (SELECT COUNT(*) FROM approvals WHERE user_id=?1 AND (?4 IS NULL OR token_id=?4) AND status IN ('pending','approving')) AS waiting";
fn snapshot(r: &Value) -> [i64; 3] {
    [id(&r["latest"]), id(&r["requests"]), id(&r["waiting"])]
}
async fn stream(app: &App, c: &Value, session: &Value) -> Result<Response> {
    let seconds = app
        .var("STREAM_SECONDS")
        .parse::<i64>()
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(600)
        .clamp(10, 600);
    let sid = s(&session["id"]);
    let params = json!([c["user"]["id"], auth::consumer(c), sid, c["token"]["id"]]);
    let initial = snapshot(&app.first(POLL, params.clone()).await?);
    let start = js_sys::Date::now() as i64;
    let state = (app.clone(), params, initial, start, true);
    let stream = futures_util::stream::unfold(
        state,
        move |(app, params, mut previous, mut last_ping, first)| async move {
            let chunk = if first {
                ": connected\n\n"
            } else {
                loop {
                    worker::Delay::from(Duration::from_secs(2)).await;
                    let now = js_sys::Date::now() as i64;
                    if now >= start + 1000 * seconds {
                        return None;
                    }
                    let r = app.first(POLL, params.clone()).await.ok()?;
                    if r["subscribed"].is_null() {
                        return None;
                    }
                    let next = snapshot(&r);
                    let notify = previous != next && r["subscribed"] == 1;
                    previous = next;
                    if notify {
                        break "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/resources/updated\",\"params\":{\"uri\":\"inbox://unread\"}}\n\n";
                    }
                    if now - last_ping >= 15_000 {
                        last_ping = now;
                        break ": keepalive\n\n";
                    }
                }
            };
            Some((
                Ok::<Vec<u8>, worker::Error>(chunk.as_bytes().to_vec()),
                (app, params, previous, last_ping, false),
            ))
        },
    );
    let mut r = Response::from_stream(stream)?;
    r.headers_mut().set("content-type", "text/event-stream")?;
    r.headers_mut().set("cache-control", "no-cache")?;
    r.headers_mut().set("mcp-session-id", sid)?;
    Ok(r)
}
