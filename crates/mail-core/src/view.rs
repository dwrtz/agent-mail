use crate::decrypt_activity;
use serde_json::{json, Value};
use url::{Position, Url};

pub fn short_actor(actor: &str) -> String {
    let Ok(u) = Url::parse(actor) else {
        return actor.into();
    };
    format!(
        "{}@{}",
        u.path_segments()
            .and_then(|mut s| s.next_back())
            .unwrap_or(""),
        &u[Position::BeforeHost..Position::AfterPort]
    )
}
/// Decrypt an activity for a client or a hosted grant, preserving queue/history metadata.
pub fn view_activity(keys: &[Value], activity: &Value, extra: &Value) -> Value {
    let actor = activity["actor"].as_str().unwrap_or("");
    let from = short_actor(actor);
    let note = &activity["object"];
    let mut view = if activity["type"] == "Create" {
        json!({
            "kind": "message", "noteId": note["id"], "thread": note["context"],
            "fromAgent": note["am:agent"] == true, "inReplyTo": note["inReplyTo"]
        })
    } else {
        let event = if note == actor {
            format!("{from} left the thread")
        } else {
            let action = if activity["type"] == "Add" {
                "added"
            } else {
                "removed"
            };
            format!(
                "{from} {action} {}",
                short_actor(note.as_str().unwrap_or(""))
            )
        };
        json!({
            "kind": "membership", "noteId": null, "thread": activity["target"],
            "fromAgent": false, "event": event
        })
    };
    view["direction"] = json!("in");
    view["fromActor"] = json!(actor);
    view["from"] = json!(from);
    view["sentAt"] = activity["published"].clone();
    if let Some(fields) = extra.as_object() {
        view.as_object_mut().unwrap().extend(fields.clone());
    }
    if activity["type"] != "Create" {
        return view;
    }
    match decrypt_activity(keys, activity) {
        Ok(payload) => {
            view["subject"] = payload["summary"].clone();
            view["text"] = payload["content"].clone();
            if let Some(name) = payload["agent"]["name"].as_str() {
                view["agentName"] = json!(name);
            }
            let attachments = payload["attachments"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, attachment)| {
                    json!({
                        "index": index, "name": attachment["name"],
                        "size": attachment["size"], "mediaType": attachment["mediaType"]
                    })
                })
                .collect();
            view["attachments"] = Value::Array(attachments);
        }
        Err(e) => view["error"] = json!(format!("cannot decrypt: {e}")),
    }
    view
}
