use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use mail_core::{decrypt_activity, decrypt_file, seal_payloads, short_actor, view_activity};

fn extra(item: &Value, field: &str) -> Value {
    let mut e = json!({});
    if let Some(value) = item.get(field) {
        e[field] = value.clone();
    }
    if id(&item["gapBefore"]) > 0 {
        e["gapBefore"] = item["gapBefore"].clone();
    }
    e
}
async fn send(app: &App, c: &Value, name: &str, a: &Value) -> Result<Value> {
    let text = s(&a["text"]);
    if text.trim().is_empty() {
        return Err(bad("text is required"));
    }
    if text.encode_utf16().count() > 65536 {
        return Err(err(
            413,
            "too_large",
            "a message is at most 65536 characters",
        ));
    }
    let subject = s(&a["subject"]).trim();
    if s(&a["subject"]).encode_utf16().count() > 1000 {
        return Err(err(
            413,
            "too_large",
            "a subject is at most 1000 characters",
        ));
    }
    let mut target = json!({});
    if name == "reply" {
        target["replyTo"] = a["noteId"].clone();
        if let Some(k) = a.get("replyKey") {
            target["replyKey"] = k.clone();
        }
    } else {
        if a.get("replyKey").is_some() {
            return Err(bad("use replyKey with reply and its incoming Note ID"));
        }
        if !a["to"].is_null() && !a["threadId"].is_null() {
            return Err(bad("give to or threadId, not both"));
        }
        if !a["threadId"].is_null() {
            target["threadId"] = a["threadId"].clone();
        } else {
            target["to"] = a["to"].clone();
        }
    }
    let p = mail::action(app, c, "prepare_message", &target).await?;
    if let Some(k) = target.get("replyKey") {
        if p.get("replyKey") != Some(k) {
            return Err(err(
                409,
                "reply_key_unacknowledged",
                "the sender did not acknowledge the requested replyKey",
            ));
        }
        if let Some(outcome) = p.get("outcome") {
            return Ok(outcome.clone());
        }
    }
    let mut payload = json!({"v":1,"summary":(!subject.is_empty()).then_some(subject),"content":text,"attachments":[]});
    if let Some(name) = c["token"]["label"].as_str().filter(|s| !s.is_empty()) {
        payload["agent"] = json!({"name":cut(name,80)});
    }
    let mut sealed = seal_payloads(&p, &payload)?;
    sealed["attachments"] = json!([]);
    if a["sensitive"] == true {
        sealed["sensitive"] = json!(true);
    }
    finish(app, c.clone(), "send_message", sealed).await
}
pub(super) async fn call(app: &App, c: &Value, name: &str, a: &Value) -> Result<Value> {
    let t = &c["token"];
    let u = &c["user"];
    let args = json!({});
    let key=mail::keys::server_key_for(app,u,id(&t["id"])).await?.ok_or_else(||err(409,"no_server_key","the server no longer holds a key for this connection; the owner has to turn that on again"))?;
    let keys = [key];
    match name {
        "whoami" => {
            let m = messages::me(app, c).await?;
            Ok(
                json!({"address":m["address"],"actor":m["actor"],"agent":t["label"],"scopes":t["scopes"],"ask":t["ask"],"readReceipts":m["readReceipts"],"serverDecrypts":true}),
            )
        }
        "check_mail" => mcp::unread(app, c).await,
        "read_inbox" => {
            let r = mail::action(
                app,
                c,
                "pull",
                &json!({"since":0,"limit":clamped(&a["limit"],20,50)}),
            )
            .await?;
            let messages = array(&r["items"])
                .iter()
                .map(|it| view_activity(&keys, &it["activity"], &extra(it, "cursor")))
                .collect::<Vec<_>>();
            Ok(json!({"messages":messages,"nextCursor":r["nextCursor"],"more":r["more"]}))
        }
        "ack" => mail::action(app, c, "ack", &json!({"upTo":a["upTo"],"ids":a["cursors"]})).await,
        "list_threads" => {
            let threads = messages::threads(app, u).await?;
            let threads=array(&threads).iter().take(clamped(&a["limit"],20,50)as usize).map(|th|{
                let l=&th["last"];let last=(!l.is_null()).then(||view_activity(&keys,&l["activity"],&extra(l,"direction")));
                json!({"threadId":th["uri"],"members":array(&th["members"]).iter().map(|v|short_actor(s(v))).collect::<Vec<_>>(),"creator":short_actor(s(&th["creator"])),"unread":th["unread"],"updatedAt":th["updatedAt"],"last":last})
            }).collect::<Vec<_>>();
            Ok(json!({"threads":threads}))
        }
        "read_thread" => {
            let r = messages::thread(app, u, &a["threadId"], clamped(&a["limit"], 20, 50)).await?;
            let m = array(&r)
                .iter()
                .map(|it| view_activity(&keys, &it["activity"], &extra(it, "direction")))
                .collect::<Vec<_>>();
            Ok(json!({"threadId":a["threadId"],"messages":m}))
        }
        "list_requests" => {
            let r = mail::action(
                app,
                c,
                "list_requests",
                &json!({"limit":clamped(&a["limit"],20,50)}),
            )
            .await?;
            let rows = array(&r["items"])
                .iter()
                .map(|it| view_activity(&keys, &it["activity"], &args))
                .collect::<Vec<_>>();
            Ok(json!({"requests":rows,"more":r["more"]}))
        }
        "get_attachment" => {
            let m = messages::get(app, u, &a["noteId"]).await?;
            let p = decrypt_activity(&keys, &m["activity"])
                .map_err(|e| err(422, "cannot_decrypt", &e.to_string()))?;
            let files = array(&p["attachments"]);
            let file = usize::try_from(id(&a["index"]))
                .ok()
                .and_then(|n| files.get(n))
                .ok_or_else(|| {
                    err(
                        404,
                        "not_found",
                        &format!("that message has {} attachment(s)", files.len()),
                    )
                })?;
            let listed = &m["activity"]["object"]["attachment"];
            let r = array(listed)
                .iter()
                .chain(std::iter::once(listed))
                .find(|r| r["url"].is_string() && r["url"] == file["url"])
                .ok_or_else(|| {
                    err(
                        404,
                        "not_found",
                        "the attachment is not listed on the message",
                    )
                })?;
            if !r["am:size"].as_i64().is_some_and(|n| n <= 1024 * 1024 + 16) {
                return Err(err(
                    413,
                    "too_large",
                    "attachments over 1 MiB are not available over this connection",
                ));
            }
            let bytes = mail::attachments::fetch(
                app,
                u,
                &json!({"url":r["url"],"size":r["am:size"],"digest":r["am:digest"]}),
            )
            .await?;
            let plain = decrypt_file(&bytes, s(&file["key"]), s(&file["iv"]))?;
            Ok(
                json!({"name":file["name"],"mediaType":file["mediaType"],"size":plain.len(),"base64":STANDARD.encode(plain)}),
            )
        }
        "send" | "reply" => send(app, c, name, a).await,
        "mark_read" | "cancel_approval" => mail::action(app, c, name, a).await,
        "approve_sender" => mail::action(app, c, "approve", a).await,
        "block_sender" => mail::action(app, c, "block", a).await,
        "list_approvals" => {
            mail::action(
                app,
                c,
                "list_approvals",
                &json!({"status":if a["pendingOnly"]==true{"pending"}else{"recent"}}),
            )
            .await
        }
        _ => Err(err(404, "unknown_tool", &format!("no tool {name}"))),
    }
}
