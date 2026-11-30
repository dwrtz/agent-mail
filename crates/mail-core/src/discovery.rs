use serde_json::{json, Value};

/// Describes the public keys as advertised in an Agent Mail actor document.
/// The last encryption key is the owner's current primary key.
pub struct ActorKeys<'a> {
    pub signing: &'a [Value],
    pub encryption: &'a [Value],
    pub also_encrypt_to: &'a [String],
    pub server_keys: &'a [String],
}

pub fn webfinger_jrd(handle: &str, host: &str, actor: &str) -> Value {
    json!({
        "subject": format!("acct:{handle}@{host}"),
        "aliases": [actor],
        "links": [{ "rel": "self", "type": "application/activity+json", "href": actor }]
    })
}

pub fn actor_document(
    actor: &str,
    handle: &str,
    name: &str,
    read_receipts: bool,
    keys: ActorKeys<'_>,
) -> Value {
    let mut doc = json!({
        "@context": [
            "https://www.w3.org/ns/activitystreams",
            "https://w3id.org/security/multikey/v1",
            {
                "am": "https://spekkr.com/dwrtz/agent-mail/ns#",
                "keyAgreement": { "@id": "https://w3id.org/security#keyAgreementMethod", "@type": "@id" }
            }
        ],
        "id": actor,
        "type": "Person",
        "preferredUsername": handle,
        "name": name,
        "inbox": format!("{actor}/inbox"),
        "outbox": format!("{actor}/outbox"),
        "assertionMethod": keys.signing,
        "keyAgreement": keys.encryption,
        "am:protocol": "agent-mail/0.1",
        "am:readReceipts": read_receipts
    });
    if !keys.also_encrypt_to.is_empty() {
        doc["am:alsoEncryptTo"] = json!(keys.also_encrypt_to);
    }
    if !keys.server_keys.is_empty() {
        doc["am:serverKeys"] = json!(keys.server_keys);
    }
    doc
}
