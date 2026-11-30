use crate::dom::*;
use anyhow::Result;
use mail_core::{decrypt_activity, short_actor};
use maud::{html, Markup};
use serde_json::{json, Value};

pub fn brand() -> String {
    serde_json::from_str::<Value>(include_str!("../../../spekkr.inputs.json"))
        .ok()
        .and_then(|v| v["app_name"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "Agent Mail".into())
}
pub fn shell(me: &Value, title: &str, content: Markup) -> Markup {
    let path = win().location().pathname().unwrap_or_default();
    html! {
        div.layout {
            nav.side {
                div.brand { (brand()) }
                div.addr title="Your address" { (s(&me["address"])) }
                div.side-links {
                    @for (href, label, key) in {
                        [
                            ("/", "Inbox", "unreadMessages"),
                            ("/requests", "Requests", "requests"),
                            ("/approvals", "Approvals", "approvals"),
                            ("/compose", "Compose", ""),
                            ("/contacts", "Contacts", ""),
                            ("/settings", "Settings", ""),
                        ]
                    } {
                        a href=(href) class=[(if path == href { Some("active") } else { None })] {
                            (label)
                            @if let Some(n) = me[key].as_u64().filter(|n| *n > 0) {
                                span.count { (n) }
                            }
                        }
                    }
                    button.link type="button" data-action="logout" { "Sign out" }
                }
            }
            main {
                h1 { (title) }
                (content)
            }
        }
    }
}
pub fn auth(signup: bool) -> Markup {
    let action = if signup { "signup" } else { "login" };
    let next = win().location().search().unwrap_or_default();
    html! {
        div.center {
            form."card auth" data-submit=(action) {
                h1 { (brand()) }
                p.muted {
                    ({
                        if signup {
                            "Create your address on this instance."
                        } else {
                            "Sign in to your inbox."
                        }
                    })
                }
                label {
                    "Email"
                    input id="email" type="email" required autocomplete="email";
                }
                label {
                    "Password"
                    input
                        id="password"
                        type="password"
                        required
                        minlength=[(signup.then_some("10"))]
                        autocomplete=(if signup { "new-password" } else { "current-password" });
                }
                @if signup {
                    label {
                        "Handle"
                        div.handle {
                            input
                                id="handle"
                                required
                                pattern="[a-z0-9_]{1,32}"
                                autocomplete="username";
                            span { "@" (s(&crate::cfg()["host"])) }
                        }
                    }
                    label {
                        "Display name"
                        input id="name" autocomplete="name";
                    }
                }
                button.primary type="submit" { (if signup { "Create account" } else { "Sign in" }) }
                p {
                    @if signup {
                        "Have an account? "
                        a href=(format!("/login{next}")) { "Sign in" }
                    } @else {
                        "New here? "
                        a href=(format!("/signup{next}")) { "Create an account" }
                    }
                }
            }
        }
    }
}
pub fn setup(me: &Value) -> Markup {
    shell(
        me,
        "Set up encryption",
        html! {
            p {
                "Your private encryption key stays in this browser. Download a copy to read your messages on another device."
            }
            div.card {
                h2 {
                    ({
                        if list(&me["encKeys"]).is_empty() {
                            "Create a new key"
                        } else {
                            "This browser has no copy of your key"
                        }
                    })
                }
                @if !list(&me["encKeys"]).is_empty() {
                    p.muted {
                        "Import your existing key to read earlier messages. A new key will be used for future mail."
                    }
                }
                button.primary type="button" data-action="new-key" { "Create a new key" }
            }
            div.card {
                h2 { "Use an existing key file" }
                input
                    id="key-file"
                    type="file"
                    accept=".json,application/json"
                    aria-label="Key file"
                    data-change="import-key";
            }
            div id="key-ready" {}
        },
    )
}
fn others(thread: &Value, me: &Value) -> String {
    list(&thread["members"])
        .iter()
        .filter(|m| *m != &me["actor"])
        .map(|m| short_actor(s(m)))
        .collect::<Vec<_>>()
        .join(", ")
}
pub fn snippet(ks: &[Value], act: &Value) -> String {
    decrypt_activity(ks, act)
        .map(|p| {
            let text = s(&p["content"]);
            match p["summary"].as_str().filter(|s| !s.is_empty()) {
                Some(sub) => format!("{sub} - {text}"),
                None => text.to_owned(),
            }
        })
        .unwrap_or_else(|_| "(cannot decrypt)".into())
}
pub async fn inbox(me: &Value) -> Result<Markup> {
    let data = get("/api/threads").await?;
    let threads = list(&data);
    let ks = keys(me);
    Ok(shell(
        me,
        "Inbox",
        html! {
            @if threads.is_empty() {
                p."muted empty" { "No messages yet." }
            } @else {
                ul.threads {
                    @for t in threads {
                        li {
                            a href=(format!("/thread?uri={}", encoded(s(&t["uri"])))) {
                                span
                                    class=({
                                        if t["unread"].as_i64().unwrap_or_default() > 0
                                            || t["unread"] == true
                                        {
                                            "dot"
                                        } else {
                                            "dot off"
                                        }
                                    }) {}
                                span.who {
                                    span.who-names { (others(t, me)) }
                                    @if list(&t["members"]).len() > 2 {
                                        span.tag { (list(&t["members"]).len()) " people" }
                                    }
                                }
                                span.snippet {
                                    ({
                                        snippet(&ks, &t["last"]["activity"])
                                            .chars()
                                            .take(140)
                                            .collect::<String>()
                                    })
                                }
                                span.time { (when(&t["last"]["published"])) }
                            }
                        }
                    }
                }
            }
        },
    ))
}
pub fn compose(me: &Value) -> Markup {
    shell(
        me,
        "Compose",
        html! {
            form."card compose" data-submit="compose" {
                label {
                    "To"
                    input id="to" placeholder="alice@example.com, bob@example.org" required;
                }
                label {
                    "Subject"
                    input id="subject";
                }
                label {
                    "Message"
                    textarea id="message" rows="8" required {}
                }
                label {
                    "Attach files"
                    input type="file" id="files" multiple;
                }
                button.primary type="submit" { "Send" }
                p."muted small" { "Each recipient gets a copy encrypted in this browser." }
            }
        },
    )
}
pub async fn thread(me: &Value) -> Result<Markup> {
    let uri = s(&query()["uri"]).to_owned();
    let msgs = get(&format!("/api/threads/messages?uri={}", encoded(&uri))).await?;
    let threads = get("/api/threads").await?;
    let t = list(&threads)
        .iter()
        .find(|t| t["uri"] == uri)
        .cloned()
        .unwrap_or_default();
    let ks = keys(me);
    let member = includes(&t["members"], s(&me["actor"]));
    let creator = t["creator"] == me["actor"];
    let unread: Vec<_> = list(&msgs)
        .iter()
        .filter(|m| m["direction"] == "in" && m["type"] == "Create" && m["readAt"].is_null())
        .filter_map(|m| m["activity"]["object"]["id"].as_str())
        .collect();
    let messages = html! {
        div.messages {
            @for m in list(&msgs) {
                @let a = &m["activity"];
                @let out = m["direction"] == "out";
                @if let Some(n) = m["gapBefore"].as_u64().filter(|x| *x > 0) {
                    p.gap { (n) " earlier message(s) missing from " (short_actor(s(&m["actor"]))) }
                }
                @if m["type"] == "Add" || m["type"] == "Remove" {
                    p.event {
                        (short_actor(s(&a["actor"])))
                        " "
                        ({
                            if a["object"] == a["actor"] {
                                "left the thread".into()
                            } else {
                                format!(
                                    "{} {}",
                                    if a["type"] == "Add" { "added" } else { "removed" },
                                    short_actor(s(&a["object"])),
                                )
                            }
                        })
                    }
                } @else {
                    @let p = decrypt_activity(&ks, a).ok();
                    article class=(if out { "msg out" } else { "msg" }) {
                        header {
                            span {
                                strong { ({
                                    if out {
                                        "You".to_owned()
                                    } else {
                                        short_actor(s(&m["actor"]))
                                    }
                                }) }
                                @if a["object"]["am:agent"] == true {
                                    span."tag agent" {
                                        "agent"
                                        @if let Some(name) = p.as_ref().and_then(|p| p["agent"]["name"].as_str()) {
                                            " · "
                                            (name)
                                        }
                                    }
                                }
                            }
                            span.time { (when(&m["published"])) }
                        }
                        @if let Some(p) = p {
                            @if let Some(sub) = p["summary"].as_str() {
                                div.subject { (sub) }
                            }
                            div.text { (s(&p["content"])) }
                            @for file in list(&p["attachments"]) {
                                @if let Some(reference) = {
                                    list(&a["object"]["attachment"])
                                        .iter()
                                        .find(|r| r["url"] == file["url"])
                                } {
                                    button
                                        .att
                                        type="button"
                                        data-action="attachment"
                                        data-file=(file.to_string())
                                        data-ref=(reference.to_string())
                                    { "📎 " (s(&file["name"])) }
                                }
                            }
                        } @else {
                            p.muted { "(cannot decrypt with the keys in this browser)" }
                        }
                        @if out {
                            @let readers = m["readBy"]
                                .as_object()
                                .map(|r| {
                                    r.keys().map(|s| short_actor(s)).collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            @let ds = list(&m["deliveries"]);
                            @let failed = ds
                                .iter()
                                .filter(|x| x["status"] == "failed")
                                .map(|x| short_actor(s(&x["target"])))
                                .collect::<Vec<_>>();
                            footer {
                                @if !readers.is_empty() { "Read by " (readers.join(", ")) } @else if !failed.is_empty() {
                                    span.error { "Not delivered to " (failed.join(", ")) }
                                } @else if ds.iter().any(|d| d["status"] == "queued") { "Sending…" } @else {
                                    "Delivered"
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    if !unread.is_empty() {
        post("/api/messages/read", json!({"noteIds":unread})).await?;
    }
    let title = others(&t, me);
    Ok(shell(
        me,
        if title.is_empty() { "Thread" } else { &title },
        html! {
            div.thread {
                div {
                    (messages)
                    @if member {
                        form.reply data-submit="reply" {
                            textarea
                                id="message"
                                rows="3"
                                aria-label="Reply"
                                placeholder="Write a reply"
                                required {}
                            div.row {
                                input type="file" id="files" aria-label="Attach files" multiple;
                                button.primary type="submit" { "Send reply" }
                            }
                        }
                    } @else {
                        p.muted { "You are no longer a member of this thread." }
                    }
                }
                aside."card members" {
                    h2 { "Members (" (list(&t["members"]).len()) ")" }
                    ul {
                        @for m in list(&t["members"]) {
                            li {
                                (short_actor(s(m)))
                                @if m == &t["creator"] {
                                    span.tag { "creator" }
                                }
                                @if creator && m != &me["actor"] {
                                    button
                                        .link
                                        type="button"
                                        data-action="remove-member"
                                        data-id=(s(m))
                                    { "Remove" }
                                }
                            }
                        }
                    }
                    @if creator {
                        form.row data-submit="add-member" {
                            input
                                id="member"
                                aria-label="Add member"
                                placeholder="name@host"
                                required;
                            button type="submit" { "Add" }
                        }
                    }
                    @if member {
                        button.link type="button" data-action="leave" { "Leave thread" }
                    }
                }
            }
        },
    ))
}
pub async fn requests(me: &Value) -> Result<Markup> {
    let v = get("/api/requests").await?;
    let ks = keys(me);
    Ok(shell(
        me,
        "Requests",
        html! {
            p.muted { "Messages from people you have not approved yet." }
            @for r in list(&v["items"]) {
                div."card request" {
                    header {
                        strong { (short_actor(s(&r["sender"]))) }
                        span.time { (when(&r["receivedAt"])) }
                    }
                    p {
                        ({
                            if r["activity"]["type"] == "Create" {
                                snippet(&ks, &r["activity"])
                            } else {
                                "Changed a group thread".into()
                            }
                        })
                    }
                    div.row {
                        @for (action, label) in [("approve-sender", "Approve"), ("block-sender", "Block")] {
                            button type="button" data-action=(action) data-id=(s(&r["sender"])) {
                                (label)
                            }
                        }
                    }
                }
            }
            @if list(&v["items"]).is_empty() {
                p."muted empty" { "No requests." }
            }
        },
    ))
}
pub async fn contacts(me: &Value) -> Result<Markup> {
    let v = get("/api/rules").await?;
    Ok(shell(
        me,
        "Contacts",
        html! {
            p.muted {
                "Allowed senders go straight to your inbox. Messages from unknown senders go to Requests."
            }
            table {
                thead {
                    tr {
                        th { "Who" }
                        th { "Rule" }
                        th {}
                    }
                }
                tbody {
                    @for r in list(&v) {
                        tr {
                            td { (short_actor(s(&r["subject"]))) }
                            td { (s(&r["action"])) }
                            td {
                                button.link data-action="remove-rule" data-id=(s(&r["subject"])) {
                                    "Remove"
                                }
                            }
                        }
                    }
                }
            }
            h2 { "Add a rule" }
            form.row data-submit="rule" {
                input
                    id="rule-subject"
                    required
                    aria-label="Actor or domain"
                    placeholder="Address, actor URL or domain:host";
                select id="rule-action" aria-label="Action" {
                    option value="allow" { "Allow" }
                    option value="block" { "Block" }
                }
                button type="submit" { "Add rule" }
            }
        },
    ))
}
