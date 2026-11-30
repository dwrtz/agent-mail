use anyhow::Result;
use mail_core::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../spec/test-vectors.json")).unwrap()
}
fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn opens_published_notes_and_attachment() -> Result<()> {
    let v = vectors();
    for h in [&v["hpke"], &v["agent_keys"]["copy"]] {
        let (note, actor) = field(h, "aad_utf8")?.split_once('\n').unwrap();
        let sk = hex(field(h, "recipient_private")?);
        let sealed = json!({"enc":h["enc_b64url"],"ct":h["ct_b64url"]});
        let p: Value = serde_json::from_str(field(h, "plaintext_utf8")?)?;
        assert_eq!(open_note(&sk, note, actor, &sealed)?, p);
        assert!(open_note(&sk, note, "https://other.example/user", &sealed).is_err());
    }
    let a = &v["attachment"];
    let bytes = hex(field(a, "stored_bytes")?);
    assert_eq!(content_digest(&bytes), a["digest"]);
    assert_eq!(
        decrypt_file(&bytes, field(a, "key_b64url")?, field(a, "iv_b64url")?)?,
        field(a, "plaintext_utf8")?.as_bytes()
    );
    let d = &v["rfc_vectors"]["rfc9530"];
    assert!(digest_matches(
        field(d, "Content-Digest")?,
        field(d, "body_utf8")?.as_bytes()
    ));
    Ok(())
}

#[test]
fn reproduces_wire_signatures_and_validates_the_fixtures() -> Result<()> {
    let v = vectors();
    let d = &v["signing_key_derivation"];
    let (sk, pk) = derive_signing_key(field(d, "SIGNING_SEED_b64url")?, field(d, "handle")?, 1)?;
    assert_eq!(sk.as_slice(), hex(field(d, "ed25519_private_seed")?));
    assert_eq!(pk.as_slice(), hex(field(d, "ed25519_public")?));
    assert_eq!(multikey_encode("ed25519", &pk)?, d["publicKeyMultibase"]);
    for (sig, nonce) in [
        ("signed_post", "bm9uY2UtMDAwMDAwMDAwMDAx"),
        ("signed_get", "bm9uY2UtMDAwMDAwMDAwMDAy"),
    ] {
        let s = &v[sig];
        let h: BTreeMap<String, String> = serde_json::from_value(s["headers"].clone())?;
        let method = field(s, "method")?;
        let url = field(s, "target_uri")?;
        let key = field(s, "keyid")?;
        let now = 1794880800;
        let (input, signature) = sign_request(
            method,
            url,
            &h,
            key,
            &hex(field(s, "signer_private_seed")?),
            now,
            nonce,
        )?;
        assert_eq!(input, h["Signature-Input"]);
        assert_eq!(signature, h["Signature"]);
        let pk = if sig == "signed_get" {
            hex(field(s, "signer_public")?)
        } else {
            pk.to_vec()
        };
        assert_eq!(signature_key(method, url, &h, now, false)?, key);
        assert_eq!(verify_request(method, url, &h, &pk, now + 10)?.nonce, nonce);
        assert_eq!(
            verify_request(method, url, &h, &pk, now + 400)
                .err()
                .unwrap()
                .downcast_ref::<ProtocolError>()
                .unwrap()
                .code,
            "signature_expired"
        );
        assert!(verify_request(method, "https://b.example/elsewhere", &h, &pk, now + 10).is_err());
    }
    validate_activity(
        &serde_json::from_str(field(&v["signed_post"], "body_utf8")?)?,
        false,
    )?;
    for name in ["add", "leave", "readd"] {
        validate_activity(&v["membership_order"][name], false)?
    }
    Ok(())
}

#[test]
fn every_individual_key_opens_only_its_bound_copy() -> Result<()> {
    let actor = "https://a.example/users/a";
    let note = "https://a.example/users/a/notes/1";
    let owner = new_key_file("a@a.example", actor, &format!("{actor}#enc-1"))?;
    let agent = new_key_file("a@a.example", actor, &format!("{actor}#agent"))?;
    check_key_file(&agent)?;
    let target = json!({"actor":actor,"keyId":owner["keyId"],"publicKey":owner["publicKey"],"alsoKeys":[{"keyId":agent["keyId"],"publicKey":agent["publicKey"]}]});
    let prepared = json!({"noteId":note,"recipients":[target],"self":target});
    let plain = json!({"v":1,"summary":null,"content":"a private message","attachments":[]});
    let body = seal_payloads(&prepared, &plain)?;
    for b in [&body["selfPayload"], &body["payloads"][0]] {
        let activity = json!({"object":{"id":note,"am:encrypted":b,"am:copies":b["copies"]}});
        for key in [&owner, &agent] {
            assert_eq!(
                decrypt_activity(std::slice::from_ref(key), &activity)?,
                plain
            )
        }
    }
    let seed = b64url(&[7; 32]);
    let wrapped = wrap_server_key(&seed, "id", &[11; 32])?;
    assert_eq!(unwrap_server_key(&seed, "id", &wrapped)?, vec![11; 32]);
    assert!(unwrap_server_key(&seed, "other", &wrapped).is_err());
    Ok(())
}

#[test]
fn wire_validation_preserves_profile_error_codes() -> Result<()> {
    let vectors = vectors();
    let parsed: Value = serde_json::from_str(field(&vectors["signed_post"], "body_utf8")?)?;
    let error_code = |v: &Value| {
        validate_activity(v, false)
            .unwrap_err()
            .downcast::<ProtocolError>()
            .unwrap()
            .code
    };
    for (pointer, value, code) in [
        ("/type", json!("Follow"), "unsupported_activity"),
        ("/id", json!("https://another.example/id"), "bad_activity"),
        (
            "/object/am:encrypted/aead",
            json!(3),
            "unsupported_encryption",
        ),
        ("/object/am:seq", Value::Null, "bad_activity"),
        (
            "/object/attachment/0/url",
            json!("https://another.example/file"),
            "bad_activity",
        ),
        (
            "/to",
            json!((0..50)
                .map(|i| format!("https://b.example/users/member{i}"))
                .collect::<Vec<_>>()),
            "group_too_large",
        ),
    ] {
        let mut changed = parsed.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        assert_eq!(error_code(&changed), code);
    }
    let mut activity = parsed;
    activity["object"] = vectors["agent_keys"]["note_object"].clone();
    validate_activity(&activity, false)?;
    let copy = activity["object"]["am:copies"][0].clone();
    activity["object"]["am:copies"] = json!(vec![copy; 5]);
    assert_eq!(error_code(&activity), "bad_activity");
    assert_eq!(error_code(&Value::Null), "bad_activity");
    assert_eq!(
        thread_creator("https://a.example/users/a/threads/t"),
        Some("https://a.example/users/a")
    );
    assert!(thread_creator("https://a.example/users/a").is_none());
    Ok(())
}

#[test]
fn keys_multicodecs_and_attachment_digest_match_the_published_values() -> Result<()> {
    let v = vectors();
    let x = &v["x25519_key"];
    let public = hex(field(x, "public")?);
    let encoded = field(x, "publicKeyMultibase")?;
    assert_eq!(multikey_encode("x25519", &public)?, encoded);
    assert_eq!(multikey_decode(encoded)?, ("x25519".into(), public.clone()));
    let key = json!({
        "type": "agent-mail-key", "v": 1, "actor": x["actor"], "keyId": x["keyId"],
        "privateKey": b64url(&hex(field(x,"private")?)), "publicKey": b64url(&public)
    });
    check_key_file(&key)?;
    let mut activity: Value = serde_json::from_str(field(&v["signed_post"], "body_utf8")?)?;
    activity["object"] = v["agent_keys"]["note_object"].clone();
    let plaintext: Value = serde_json::from_str(field(&v["hpke"], "plaintext_utf8")?)?;
    assert_eq!(decrypt_activity(&[key], &activity)?, plaintext);
    assert!(decrypt_activity(&[], &activity).is_err());
    let data = field(&v["signed_post"], "body_utf8")?.as_bytes();
    let digest = field(&v["signed_post"]["headers"], "Content-Digest")?;
    assert!(digest_matches(&format!("other=:AAAA:, {digest}"), data));
    assert!(!digest_matches(digest, b"another body"));
    Ok(())
}

#[test]
fn generates_published_webfinger_and_actor_documents() -> Result<()> {
    let v = vectors();
    let alice = "https://a.example/users/alice";
    assert_eq!(
        webfinger_jrd("alice", "a.example", alice),
        v["webfinger"]["response"]
    );
    for doc in [
        &v["actor"]["response"],
        &v["agent_keys"]["actor"]["response"],
        &v["agent_keys"]["actor_when_the_instance_holds_the_key"]["response"],
    ] {
        let ids = |field: &str| -> Vec<String> {
            doc[field]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        let extra = ids("am:alsoEncryptTo");
        let hosted = ids("am:serverKeys");
        let keys = ActorKeys {
            signing: doc["assertionMethod"].as_array().unwrap(),
            encryption: doc["keyAgreement"].as_array().unwrap(),
            also_encrypt_to: &extra,
            server_keys: &hosted,
        };
        assert_eq!(
            actor_document(
                field(doc, "id")?,
                field(doc, "preferredUsername")?,
                field(doc, "name")?,
                false,
                keys
            ),
            *doc
        );
    }
    Ok(())
}
