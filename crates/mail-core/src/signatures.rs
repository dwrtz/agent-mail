use crate::{is_url, protocol::err};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sfv::{BareItem, InnerList, Item, ListEntry, Parser, SerializeValue};
use std::collections::BTreeMap;
use url::Url;

type Headers = BTreeMap<String, String>;
pub struct Verified {
    pub key_id: String,
    pub nonce: String,
    pub created: i64,
    pub expires: i64,
}
fn invalid(s: &str) -> anyhow::Error {
    err("signature_invalid", s)
}
fn header<'a>(headers: &'a Headers, k: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(k))
        .map(|(_, v)| v.trim())
}
fn components(method: &str) -> &'static [&'static str] {
    if method.eq_ignore_ascii_case("GET") {
        &["@method", "@target-uri"]
    } else {
        &["@method", "@target-uri", "content-type", "content-digest"]
    }
}
fn base(method: &str, url: &str, headers: &Headers, list: &InnerList) -> Result<String> {
    let parsed = Url::parse(url).map_err(|_| invalid("invalid target URI"))?;
    let mut lines = Vec::new();
    for i in &list.items {
        let name = i
            .bare_item
            .as_str()
            .ok_or_else(|| invalid("component must be a string"))?;
        if !i.params.is_empty() {
            return Err(invalid("parameterized component unsupported"));
        }
        let value = match name {
            "@method" => method.to_ascii_uppercase(),
            "@target-uri" => url.into(),
            "@scheme" => parsed.scheme().into(),
            "@path" => parsed.path().into(),
            "@authority" => parsed[url::Position::BeforeHost..url::Position::AfterPort].into(),
            "@query" => format!("?{}", parsed.query().unwrap_or("")),
            _ if name.starts_with('@') => return Err(invalid("unknown derived component")),
            _ => header(headers, name)
                .ok_or_else(|| invalid("missing covered header"))?
                .to_string(),
        };
        lines.push(format!("\"{name}\": {value}"));
    }
    let params = vec![ListEntry::InnerList(list.clone())]
        .serialize_value()
        .map_err(|_| invalid("invalid signature parameters"))?;
    lines.push(format!("\"@signature-params\": {params}"));
    Ok(lines.join("\n"))
}
pub fn sign_request(
    method: &str,
    url: &str,
    headers: &Headers,
    key_id: &str,
    private: &[u8],
    created: i64,
    nonce: &str,
) -> Result<(String, String)> {
    let mut list = InnerList::new(
        components(method)
            .iter()
            .map(|c| Item::new(BareItem::String(c.to_string())))
            .collect(),
    );
    for (k, v) in [
        ("created", BareItem::Integer(created)),
        ("expires", BareItem::Integer(created + 300)),
        ("nonce", BareItem::String(nonce.into())),
        ("keyid", BareItem::String(key_id.into())),
        ("alg", BareItem::String("ed25519".into())),
        ("tag", BareItem::String("agent-mail".into())),
    ] {
        list.params.insert(k.into(), v);
    }
    let bytes = base(method, url, headers, &list)?;
    let sig = SigningKey::from_bytes(
        private
            .try_into()
            .map_err(|_| invalid("invalid signing seed"))?,
    )
    .sign(bytes.as_bytes());
    Ok((
        format!(
            "am={}",
            vec![ListEntry::InnerList(list)]
                .serialize_value()
                .map_err(|_| invalid("invalid signature parameters"))?
        ),
        format!("am=:{}:", STANDARD.encode(sig.to_bytes())),
    ))
}
fn parse(headers: &Headers) -> Result<(InnerList, Signature)> {
    let dict = |h: &str| -> Result<sfv::Dictionary> {
        let value = header(headers, h)
            .ok_or_else(|| err("signature_missing", "signature headers required"))?;
        Parser::parse_dictionary(value.as_bytes())
            .map_err(|_| invalid("malformed signature dictionary"))
    };
    let sigs = dict("signature")?;
    for (label, v) in dict("signature-input")? {
        if let ListEntry::InnerList(list) = v {
            if list.params.get("tag").and_then(BareItem::as_str) != Some("agent-mail") {
                continue;
            }
            let Some(ListEntry::Item(item)) = sigs.get(&label) else {
                return Err(invalid("missing labeled signature"));
            };
            let BareItem::ByteSeq(bytes) = &item.bare_item else {
                return Err(invalid("expected signature bytes"));
            };
            return Ok((
                list,
                Signature::from_slice(bytes)
                    .map_err(|_| invalid("invalid Ed25519 signature length"))?,
            ));
        }
    }
    Err(err("signature_missing", "no signature tagged agent-mail"))
}
pub fn parse_signature_key(h: &Headers) -> Result<String> {
    parse(h)?
        .0
        .params
        .get("keyid")
        .and_then(BareItem::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid("missing keyid"))
}
fn profile(list: &InnerList, method: &str, now: i64, local: bool) -> Result<Verified> {
    if components(method)
        .iter()
        .any(|c| !list.items.iter().any(|i| i.bare_item.as_str() == Some(*c)))
    {
        return Err(invalid("missing required signature component"));
    }
    let p = &list.params;
    let time = |k: &str| {
        p.get(k)
            .and_then(BareItem::as_int)
            .ok_or_else(|| invalid("missing signature time"))
    };
    let created = time("created")?;
    let expires = time("expires")?;
    let key_id = p
        .get("keyid")
        .and_then(BareItem::as_str)
        .filter(|s| is_url(s, local))
        .ok_or_else(|| invalid("invalid keyid"))?;
    let nonce = p
        .get("nonce")
        .and_then(BareItem::as_str)
        .filter(|s| (16..=64).contains(&s.len()))
        .ok_or_else(|| invalid("invalid signature nonce"))?;
    if p.get("alg").is_some_and(|v| v.as_str() != Some("ed25519")) {
        return Err(invalid("unsupported signature algorithm"));
    }
    if now.abs_diff(created) > 300 || expires <= now {
        return Err(err(
            "signature_expired",
            "signature is outside its validity window",
        ));
    }
    if expires < created || expires - created > 300 {
        return Err(invalid("invalid signature lifetime"));
    }
    Ok(Verified {
        key_id: key_id.into(),
        nonce: nonce.into(),
        created,
        expires,
    })
}
pub fn signature_key(
    method: &str,
    url: &str,
    headers: &Headers,
    now: i64,
    allow_local: bool,
) -> Result<String> {
    let (l, _) = parse(headers)?;
    let v = profile(&l, method, now, allow_local)?;
    base(method, url, headers, &l)?;
    Ok(v.key_id)
}
pub fn verify_request(
    method: &str,
    url: &str,
    headers: &Headers,
    public: &[u8],
    now: i64,
) -> Result<Verified> {
    let (list, sig) = parse(headers)?;
    let v = profile(&list, method, now, true)?;
    let key = VerifyingKey::from_bytes(
        public
            .try_into()
            .map_err(|_| invalid("invalid signing key"))?,
    )
    .map_err(|_| invalid("invalid signing key"))?;
    key.verify_strict(base(method, url, headers, &list)?.as_bytes(), &sig)
        .map_err(|_| invalid("signature does not verify"))?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{field, unb64url};
    use serde_json::Value;
    #[test]
    fn rfc9421_appendix_b26_signature() -> Result<()> {
        let vectors: Value = serde_json::from_str(include_str!("../../../spec/test-vectors.json"))?;
        let v = &vectors["rfc_vectors"]["rfc9421_b26"];
        let params = r#"("date" "@method" "@path" "@authority" "content-type" "content-length");created=1618884473;keyid="test-key-ed25519""#;
        let list = Parser::parse_list(params.as_bytes()).unwrap();
        let ListEntry::InnerList(l) = &list[0] else {
            unreachable!()
        };
        let headers = Headers::from([
            ("date".into(), "Tue, 20 Apr 2021 02:07:55 GMT".into()),
            ("content-length".into(), "18".into()),
            ("content-type".into(), "application/json".into()),
        ]);
        let text = base("POST", "https://example.com/foo", &headers, l)?;
        assert_eq!(text, v["signature_base"]);
        let key =
            SigningKey::from_bytes(&unb64url(field(v, "private_d_b64url")?)?.try_into().unwrap());
        let sig = key.sign(text.as_bytes());
        assert_eq!(
            format!("sig-b26=:{}:", STANDARD.encode(sig.to_bytes())),
            v["Signature"]
        );
        Ok(())
    }
}
