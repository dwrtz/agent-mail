use crate::{
    cfg,
    dom::*,
    screens::{brand, shell},
};
use anyhow::Result;
use mail_core::{decrypt_activity, short_actor};
use maud::{html, Markup};
use serde_json::{json, Value};

pub const SCOPES: &[(&str, &str)] = &[
    ("read", "Read mail"),
    ("send", "Send and reply"),
    ("manage", "Approve or block senders, change group members"),
];
pub const ASKS: &[(&str, &str)] = &[
    ("first_contact", "Messaging someone new"),
    ("policy", "Approving or blocking a sender"),
    ("members", "Changing group members"),
    ("all_sends", "Every message"),
];
fn checks(legend: &str, kind: &str, items: &[(&str, &str)], allowed: &Value, on: &Value) -> Markup {
    html! {
        fieldset.checks {
            legend { (legend) }
            @for &(key, label) in items {
                @if allowed.is_null() || includes(allowed, key) {
                    label.switch {
                        input type="checkbox" id=(format!("{kind}-{key}")) checked[includes(on, key)];
                        " "
                        (label)
                    }
                }
            }
        }
    }
}
pub fn chosen(kind: &str, items: &[(&str, &str)]) -> Vec<String> {
    items
        .iter()
        .filter(|(key, _)| checked(&format!("{kind}-{key}")))
        .map(|(k, _)| (*k).to_owned())
        .collect()
}
pub async fn settings(me: &Value) -> Result<Markup> {
    let ts = get("/api/tokens").await?;
    let d = &me["doorbell"];
    let ks = keys(me);
    Ok(shell(
        me,
        "Settings",
        html! {
            form.card data-submit="profile" {
                h2 { "Profile" }
                p { "Your address: "strong { (s(&me["address"])) } }
                label {
                    "Display name"
                    input id="name" value=(s(&me["name"]));
                }
                label.switch {
                    input
                        id="receipts"
                        role="switch"
                        type="checkbox"
                        checked[me["readReceipts"] == true];
                    " Send read receipts"
                }
                h2 { "Doorbell" }
                p."muted small" { "Wake an agent with a content-free POST when new mail arrives." }
                label {
                    "Doorbell URL"
                    input id="doorbell-url" value=(s(&d["url"]));
                }
                label {
                    "Header name"
                    input id="doorbell-header" value=(s(&d["header"]));
                }
                label {
                    "Header value"
                    input
                        id="doorbell-value"
                        type="password"
                        placeholder=({
                            if d["valueSet"] == true {
                                "Set. Leave blank to keep."
                            } else {
                                "Not set"
                            }
                        });
                }
                label {
                    "Extra headers"
                    textarea id="doorbell-extra" rows="2" placeholder="One Name: value per line" {}
                }
                @if !list(&d["extra"]).is_empty() {
                    p."muted small" {
                        "Configured headers: "
                        ({
                            list(&d["extra"])
                                .iter()
                                .map(s)
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                    }
                    button.link type="button" data-action="clear-headers" { "Remove extra headers" }
                }
                div.row {
                    button.primary type="submit" { "Save" }
                    @if !s(&d["url"]).is_empty() {
                        button type="button" data-action="ring" { "Send test ring" }
                    }
                }
            }
            div.card {
                h2 { "Encryption keys" }
                ul {
                    @for k in list(&me["encKeys"]) {
                        li {
                            (s(&k["keyId"]).rsplit('#').next().unwrap_or_default())
                            ({
                                if ks.iter().any(|x| x["keyId"] == k["keyId"]) {
                                    " · in this browser"
                                } else {
                                    " · not in this browser"
                                }
                            })
                        }
                    }
                }
                button type="button" data-action="download-key" { "Download key file" }
            }
            div.card {
                h2 { "Agents" }
                p."muted small" {
                    "You choose what each agent may do and when it must ask for approval."
                }
                @if list(&ts["tokens"]).is_empty() {
                    p.muted { "No agents yet." }
                }
                ul.agents {
                    @for t in list(&ts["tokens"]) {
                        li.agent {
                            div {
                                strong { (s(&t["label"])) }
                                @if t["kind"] == "oauth" {
                                    span.tag { "connected app" }
                                }
                                @if let Some(id) = t["keyId"].as_str() {
                                    span.tag { (id.rsplit('#').next().unwrap_or_default()) }
                                }
                                @if t["serverKey"] == true {
                                    span."tag warn" { "server decrypts" }
                                }
                                button
                                    .link
                                    type="button"
                                    data-action="revoke"
                                    data-id=(t["id"])
                                    data-label=(s(&t["label"]))
                                { "Revoke" }
                            }
                            div."muted small" {
                                ({
                                    SCOPES
                                        .iter()
                                        .filter(|(k, _)| includes(&t["scopes"], k))
                                        .map(|(_, s)| *s)
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                                " · "
                                ({
                                    if list(&t["ask"]).is_empty() {
                                        "Never asks".to_owned()
                                    } else {
                                        format!(
                                            "Asks before {}",
                                            ASKS
                                                .iter()
                                                .filter(|(k, _)| includes(&t["ask"], k))
                                                .map(|(_, s)| s.to_lowercase())
                                                .collect::<Vec<_>>()
                                                .join(", "),
                                        )
                                    }
                                })
                            }
                        }
                    }
                }
                h2 { "Add an agent" }
                form.agent-form data-submit="agent" {
                    label {
                        "Agent name"
                        input id="agent-name" required;
                    }
                    ({
                        checks(
                            "It may",
                            "scope",
                            SCOPES,
                            &Value::Null,
                            &json!(["read", "send"]),
                        )
                    })
                    ({
                        checks(
                            "It asks you first before",
                            "ask",
                            ASKS,
                            &Value::Null,
                            &json!(["first_contact", "policy", "members"]),
                        )
                    })
                    fieldset.checks {
                        legend { "Encryption" }
                        label.switch {
                            input id="own-key" type="checkbox" checked;
                            " Give it its own key for future mail"
                        }
                        label.switch {
                            input id="my-key" type="checkbox";
                            " Also give it my key to read older mail"
                        }
                        @if cfg()["serverKeys"] == true {
                            label."switch warn" {
                                input id="server-key" type="checkbox" data-change="hosted-toggle";
                                " Let this server decrypt for it instead. The server can read incoming mail until this agent is revoked."
                            }
                        }
                    }
                    button.primary type="submit" { "Add agent" }
                }
                div id="agent-output" {}
            }
        },
    ))
}
pub fn reason(code: &str) -> &'static str {
    match code {
        "first_contact" => {
            "This would be the first message to someone you have not written to before."
        }
        "agent_flagged" => "The agent marked this message as sensitive.",
        "all_sends" => "This agent asks before every message.",
        "policy" => "Letting people in, or shutting them out, is yours to decide.",
        "members" => "This agent asks before changing who is in a thread.",
        _ => "",
    }
}
pub async fn approvals(me: &Value) -> Result<Markup> {
    let v = get("/api/approvals").await?;
    let items = list(&v["items"]);
    let ks = keys(me);
    Ok(shell(
        me,
        "Approvals",
        html! {
            @if !items.iter().any(|a| a["status"] == "pending") {
                p."muted empty" { "Nothing is waiting for you." }
            }
            @for a in items.iter().filter(|a| a["status"] == "pending") {
                @let subject = &a["subject"];
                @let p = decrypt_activity(&ks, &a["activity"]).ok();
                div."card approval" {
                    header {
                        strong { (s(&a["agent"])) }
                        span.time { (when(&a["createdAt"])) }
                    }
                    @match s(&a["kind"]) {
                        "send" => {
                            p {
                                ({
                                    if subject["newThread"] == true {
                                        "New message to "
                                    } else {
                                        "Reply to "
                                    }
                                })
                                ({
                                    list(&subject["to"])
                                        .iter()
                                        .map(|x| short_actor(s(x)))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                            }
                            div."msg preview" {
                                @if let Some(p) = &p {
                                    div.subject { (s(&p["summary"])) }
                                    div.text { (s(&p["content"])) }
                                    @for f in list(&p["attachments"]) {
                                        span.att { (s(&f["name"])) }
                                    }
                                } @else {
                                    p.muted { "This browser cannot decrypt this message." }
                                }
                            }
                        }
                        "members" => {
                            p { "Change thread members" }
                            @for k in ["add", "remove"] {
                                @for m in list(&subject[k]) {
                                    p { (k) " " (short_actor(s(m))) }
                                }
                            }
                        }
                        kind => {
                            p { (kind) " " (short_actor(s(&subject["actor"]))) }
                        }
                    }
                    p."muted small" { (reason(s(&a["reason"]))) }
                    div.row {
                        button
                            .primary
                            type="button"
                            data-action="approve"
                            data-id=(a["id"])
                            data-kind=(s(&a["kind"]))
                            data-activity=(a["activity"].to_string())
                            disabled[a["kind"] == "send" && p.is_none()]
                        { "Approve" }
                        button type="button" data-action="deny" data-id=(a["id"]) { "Deny" }
                    }
                }
            }
            @if items.iter().any(|a| a["status"] != "pending") {
                h2 { "Recently decided" }
                table {
                    tbody {
                        @for a in items.iter().filter(|a| a["status"] != "pending") {
                            tr {
                                td { (s(&a["agent"])) }
                                td { (s(&a["kind"])) }
                                td { (s(&a["status"])) }
                                td { (when(&a["decidedAt"])) }
                            }
                        }
                    }
                }
            }
        },
    ))
}
pub async fn consent() -> Result<Markup> {
    let q = win().location().search().map_err(js)?;
    let info = match get(&format!("/api/oauth/client{q}")).await {
        Ok(v) => v,
        Err(e) => {
            return Ok(html! {
                div.center {
                    div."card auth" {
                        h1 { (brand()) }
                        p.error { "This sign-in request cannot be used." }
                        p { (e.to_string()) }
                    }
                }
            })
        }
    };
    let scopes = json!(list(&info["scopes"])
        .iter()
        .filter(|x| *x != "manage")
        .collect::<Vec<_>>());
    Ok(html! {
        div.center {
            div."card auth consent" {
                h1 { (brand()) }
                p {
                    strong { (s(&info["name"])) }
                    " wants to connect to the inbox of "strong
                    { (s(&crate::me()["address"])) }
                    "."
                }
                p."muted small" { "You will be sent back to " (s(&info["redirectHost"])) "." }
                (checks("Let it", "scope", SCOPES, &info["scopes"], &scopes))
                ({
                    checks(
                        "It asks you first before",
                        "ask",
                        ASKS,
                        &Value::Null,
                        &info["defaultAsk"],
                    )
                })
                @if info["serverKeys"] == true {
                    fieldset.checks {
                        legend { "Reading mail" }
                        label."switch warn" {
                            input id="server-key" type="checkbox";
                            " Let this server decrypt for it. The server can read incoming mail until you revoke the app."
                        }
                    }
                }
                div.row {
                    button
                        .primary
                        type="button"
                        data-action="allow-app"
                        data-label=(s(&info["name"]))
                    { "Allow" }
                    button type="button" data-action="deny-app" { "Deny" }
                }
            }
        }
    })
}
