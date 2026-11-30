use super::{
    cfg,
    dom::*,
    me, render,
    settings::{chosen, ASKS, SCOPES},
    AGENT_FILE,
};
use anyhow::{anyhow, ensure, Result};
use mail_core::{
    check_key_file, decrypt_activity, decrypt_file, encrypt_file, new_key_file, seal_payloads,
};
use maud::html;
use serde_json::{json, Value};
use web_sys::Element;

async fn send(me: &Value, reply: bool) -> Result<()> {
    let text = val("message");
    ensure!(!text.trim().is_empty(), "Write a message first.");
    let target = if reply {
        json!({"threadId":query()["uri"]})
    } else {
        json!({"to":val("to").split(',').map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>()})
    };
    let prepared = post("/api/outbox/prepare", target).await?;
    let mut refs = Vec::new();
    let mut files = Vec::new();
    for file in file_list("files")? {
        let buf = bytes(file.array_buffer()).await?;
        let encrypted = encrypt_file(&buf)?;
        let data = js_sys::Uint8Array::from(encrypted.stored.as_slice());
        let up = read_json(
            request(
                "POST",
                "/api/attachments",
                Some(data.into()),
                "application/octet-stream",
            )
            .await?,
        )
        .await?;
        files.push(json!({"url":up["url"],"name":file.name(),"mediaType":if file.type_().is_empty(){"application/octet-stream".into()}else{file.type_()},"size":buf.len(),"key":encrypted.key,"iv":encrypted.iv}));
        refs.push(up);
    }
    let sub = val("subject");
    let payload = json!({"v":1,"content":text,"summary":(!sub.trim().is_empty()).then_some(sub.trim()),"attachments":files});
    let mut body = seal_payloads(&prepared, &payload)?;
    body["attachments"] = json!(refs);
    let result = post(&format!("/users/{}/outbox", s(&me["handle"])), body).await?;
    go(&format!("/thread?uri={}", encoded(s(&result["threadId"]))))
}
async fn add_agent(me: &Value) -> Result<()> {
    let name = val("agent-name");
    let hosted = checked("server-key");
    ensure!(
        hosted || checked("my-key") || checked("own-key"),
        "Choose a key for this agent."
    );
    if hosted && !confirm(&format!("Let this server read your mail for {name}? Incoming mail can be decrypted on this server until you revoke this agent.")){return Ok(())}
    let t=post("/api/tokens",json!({"label":name,"scopes":chosen("scope",SCOPES),"ask":chosen("ask",ASKS),"serverKey":hosted})).await?;
    let mut file = json!({"type":"agent-mail-agent","v":1,"url":cfg()["origin"],"token":t["token"],"name":name.trim(),"keys":[]});
    let result: Result<()> = async {
        let mut ks = vec![];
        if !hosted && checked("own-key") {
            let mut k = new_key_file(s(&me["address"]), s(&me["actor"]), "")?;
            let r = api(
                "PUT",
                "/api/keys/client",
                Some(json!({"publicKey":k["publicKey"],"label":name,"tokenId":t["id"]})),
            )
            .await?;
            k["keyId"] = r["keyId"].clone();
            ks.push(k);
        }
        if !hosted && checked("my-key") {
            ks.push(current_key(me).ok_or_else(|| anyhow!("Your current key is unavailable"))?);
        }
        file["keys"] = json!(ks);
        Ok(())
    }
    .await;
    if let Err(e) = result {
        api("DELETE", &format!("/api/tokens/{}", t["id"]), None).await?;
        return Err(e);
    }
    render().await?;
    let panel = html! {
        div."card ok" {
            @if hosted {
                p { "Connect your app to " (s(&cfg()["origin"])) "/mcp with this token." }
            } @else {
                p { "Download this file now. It contains the token and the agent’s private key." }
                button.primary type="button" data-action="download-agent" { "Download agent file" }
            }
            code.token { (s(&t["token"])) }
        }
    };
    if !hosted {
        AGENT_FILE.with(|v| *v.borrow_mut() = file);
    }
    el("agent-output")?.set_inner_html(&panel.into_string());
    Ok(())
}
pub async fn handle(action: &str, node: &Element) -> Result<()> {
    let user = me();
    let id = node.get_attribute("data-id").unwrap_or_default();
    match action {
        "login" | "signup" => {
            let mut b = json!({"email":val("email"),"password":val("password")});
            if action == "signup" {
                b["handle"] = json!(val("handle"));
                b["name"] = json!(val("name"));
            }
            post(&format!("/api/auth/{action}"), b).await?;
            go(&next_path())
        }
        "logout" => {
            post("/api/auth/logout", json!({})).await?;
            go("/login")
        }
        "new-key" => {
            let mut key = new_key_file(s(&user["address"]), s(&user["actor"]), "")?;
            let out = api(
                "PUT",
                "/api/keys/encryption",
                Some(json!({"publicKey":key["publicKey"]})),
            )
            .await?;
            key["keyId"] = out["keyId"].clone();
            save_key(&user, &key)?;
            let mut me = user;
            me["encKeys"] = json!([{"keyId":out["keyId"],"publicKey":key["publicKey"]}]);
            super::ME.with(|m| *m.borrow_mut() = me);
            el("key-ready")?.set_inner_html(&html! {
                div."card ok" {
                    p { "Keep a backup of your private key." }
                    button.primary type="button" data-action="download-key" { "Download key file" }
                    " "
                    button type="button" data-action="inbox" { "Go to inbox" }
                }
            }.into_string());
            Ok(())
        }
        "inbox" => go("/"),
        "import-key" => {
            let file = file_list("key-file")?
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("Choose a key file"))?;
            let key: Value = serde_json::from_slice(&bytes(file.array_buffer()).await?)?;
            check_key_file(&key)?;
            ensure!(
                list(&user["encKeys"])
                    .iter()
                    .any(|k| k["keyId"] == key["keyId"] && k["publicKey"] == key["publicKey"]),
                "This key file is not one of your published keys."
            );
            save_key(&user, &key)?;
            render().await
        }
        "download-key" => download(
            &format!("{}.agent-mail-key.json", s(&user["address"])),
            &serde_json::to_vec_pretty(
                &current_key(&user).ok_or_else(|| anyhow!("No key in this browser"))?,
            )?,
            "application/json",
        ),
        "compose" | "reply" => send(&user, action == "reply").await,
        "attachment" => {
            let f: Value =
                serde_json::from_str(&node.get_attribute("data-file").unwrap_or_default())?;
            let r: Value =
                serde_json::from_str(&node.get_attribute("data-ref").unwrap_or_default())?;
            let args = json!({"url":r["url"],"size":r["am:size"],"digest":r["am:digest"]});
            let resp = request(
                "POST",
                "/api/attachments/fetch",
                Some(args.to_string().into()),
                "application/json",
            )
            .await?;
            let stored = bytes(resp.array_buffer().map_err(js)?).await?;
            let plain = decrypt_file(&stored, s(&f["key"]), s(&f["iv"]))?;
            download(s(&f["name"]), &plain, s(&f["mediaType"]))
        }
        "add-member" | "remove-member" | "leave" => {
            if action == "leave" && !confirm("Leave this thread?") {
                return Ok(());
            }
            let mut b = json!({"uri":query()["uri"]});
            if action == "add-member" {
                b["add"] = json!([val("member").trim()])
            } else {
                b["remove"] = json!([if action == "leave" {
                    s(&user["actor"])
                } else {
                    &id
                }])
            }
            post("/api/threads/members", b).await?;
            if action == "leave" {
                go("/")
            } else {
                reload()
            }
        }
        "approve-sender" | "block-sender" => {
            let path = if action == "approve-sender" {
                "/api/requests/approve"
            } else {
                "/api/requests/block"
            };
            post(path, json!({"actor":id})).await?;
            render().await
        }
        "rule" => {
            let mut sub = val("rule-subject").trim().to_owned();
            if sub.contains('@') && !sub.contains('/') && !sub.starts_with("domain:") {
                sub = s(&post("/api/resolve", json!({"to":[sub]})).await?["actors"][0]["actor"])
                    .to_owned();
            }
            api(
                "PUT",
                "/api/rules",
                Some(json!({"subject":sub,"action":val("rule-action")})),
            )
            .await?;
            render().await
        }
        "remove-rule" => {
            api(
                "DELETE",
                &format!("/api/rules?subject={}", encoded(&id)),
                None,
            )
            .await?;
            render().await
        }
        "profile" => {
            let mut b = json!({"name":val("name"),"readReceipts":checked("receipts"),"doorbellUrl":val("doorbell-url"),"doorbellHeader":val("doorbell-header")});
            for (field, key) in [
                ("doorbell-value", "doorbellValue"),
                ("doorbell-extra", "doorbellExtra"),
            ] {
                let value = val(field);
                if !value.trim().is_empty() {
                    b[key] = json!(value)
                }
            }
            api("PUT", "/api/settings", Some(b)).await?;
            render().await
        }
        "clear-headers" => {
            api("PUT", "/api/settings", Some(json!({"doorbellExtra":""}))).await?;
            render().await
        }
        "ring" => {
            let r = post("/api/doorbell/test", json!({})).await?;
            node.set_text_content(Some(&format!("Test ring: HTTP {}", r["status"])));
            Ok(())
        }
        "agent" => add_agent(&user).await,
        "hosted-toggle" => {
            for k in ["my-key", "own-key"] {
                input(k)?.set_disabled(checked("server-key"))
            }
            Ok(())
        }
        "download-agent" => {
            let file = AGENT_FILE.with(|v| v.borrow().clone());
            ensure!(file.is_object(), "Agent file unavailable");
            let name = s(&file["name"])
                .to_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            download(
                &format!("{name}.agent-mail-agent.json"),
                &serde_json::to_vec_pretty(&file)?,
                "application/json",
            )
        }
        "revoke" => {
            if confirm(&format!(
                "Revoke {}? It stops working at once.",
                node.get_attribute("data-label").unwrap_or_default()
            )) {
                api("DELETE", &format!("/api/tokens/{id}"), None).await?;
                render().await?;
            }
            Ok(())
        }
        "approve" | "deny" => {
            let path = format!("/api/approvals/{id}");
            let mut body = json!({});
            if action == "approve" && node.get_attribute("data-kind").as_deref() == Some("send") {
                let activity =
                    serde_json::from_str(&node.get_attribute("data-activity").unwrap_or_default())?;
                let plaintext = decrypt_activity(&keys(&user), &activity)?;
                let prepared = post(&format!("{path}/prepare"), json!({})).await?;
                body = seal_payloads(&prepared, &plaintext)?;
            }
            let out = post(&format!("{path}/{action}"), body).await?;
            ensure!(
                out["status"] != "failed",
                "{}",
                out["result"]["detail"]
                    .as_str()
                    .unwrap_or("Approval failed")
            );
            render().await
        }
        "allow-app" | "deny-app" => {
            let yes = action == "allow-app";
            let hosted = yes && checked("server-key");
            if hosted
                && !confirm(&format!(
                    "Let this server read your mail for {}?",
                    node.get_attribute("data-label").unwrap_or_default()
                ))
            {
                return Ok(());
            }
            let r=post("/api/oauth/approve",json!({"allow":yes,"params":query(),"scopes":chosen("scope",SCOPES),"ask":chosen("ask",ASKS),"serverKey":hosted})).await?;
            go(r["redirect"]
                .as_str()
                .ok_or_else(|| anyhow!("Missing authorization redirect"))?)
        }
        _ => Err(anyhow!("Unknown action")),
    }
}
