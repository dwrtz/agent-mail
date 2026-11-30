use anyhow::Result;
use serde_json::Value;
use std::{collections::BTreeSet, fmt};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use url::Url;

#[derive(Debug)]
pub struct ProtocolError {
    pub code: &'static str,
    pub message: String,
}
impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ProtocolError {}
pub(crate) fn err(code: &'static str, msg: &str) -> anyhow::Error {
    ProtocolError {
        code,
        message: msg.into(),
    }
    .into()
}
pub fn is_url(s: &str, allow_local: bool) -> bool {
    s.len() <= 2048
        && Url::parse(s).is_ok_and(|u| {
            u.host().is_some()
                && (u.scheme() == "https"
                    || allow_local
                        && u.scheme() == "http"
                        && matches!(u.host_str(), Some("127.0.0.1" | "localhost")))
        })
}
pub fn thread_creator(thread: &str) -> Option<&str> {
    thread
        .split_once("/threads/")
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
}
pub fn validate_activity(a: &Value, local: bool) -> Result<()> {
    let bad = |s: &str| err("bad_activity", s);
    if !a.is_object() {
        return Err(bad("body must be a JSON object"));
    }
    let url = |v: &Value| v.as_str().is_some_and(|s| is_url(s, local));
    let same = |v: &Value| {
        url(v)
            && Url::parse(v.as_str().unwrap()).ok().map(|u| u.origin())
                == Url::parse(a["actor"].as_str().unwrap_or(""))
                    .ok()
                    .map(|u| u.origin())
    };
    let seq = |v: &Value| {
        v.as_u64()
            .is_some_and(|n| (1..=9_007_199_254_740_991).contains(&n))
    };
    let group = |v: &Value| -> Result<BTreeSet<String>> {
        let mut g = BTreeSet::new();
        for s in v.as_array().ok_or_else(|| bad("missing member list"))? {
            if !url(s) {
                return Err(bad("invalid actor URL"));
            }
            g.insert(s.as_str().unwrap().to_owned());
        }
        Ok(g)
    };
    let kind = a["type"].as_str().unwrap_or("");
    if !matches!(kind, "Create" | "Add" | "Remove" | "Read") {
        return Err(err("unsupported_activity", "unknown activity type"));
    }
    if !url(&a["actor"]) || !same(&a["id"]) {
        return Err(bad("invalid activity identifier or actor"));
    }
    let to = group(&a["to"])?;
    if to.is_empty() {
        return Err(bad("missing recipients"));
    }
    if to.len() + 1 > 50 {
        return Err(err("group_too_large", "too many recipients"));
    }
    if OffsetDateTime::parse(a["published"].as_str().unwrap_or(""), &Rfc3339).is_err() {
        return Err(bad("invalid publication time"));
    }
    if kind == "Read" {
        return if url(&a["object"]) {
            Ok(())
        } else {
            Err(bad("invalid Read object"))
        };
    }
    if kind != "Create" {
        let members = group(&a["am:members"])?;
        if members.len() > 50 {
            return Err(err("group_too_large", "too many members"));
        }
        if !url(&a["object"]) || !url(&a["target"]) || !seq(&a["am:seq"]) {
            return Err(bad("invalid group activity"));
        }
        if let Some(v) = a.get("am:memberSince") {
            let own = kind == "Remove"
                && a["actor"] == a["object"]
                && a["actor"].as_str() != thread_creator(a["target"].as_str().unwrap_or(""));
            if own {
                if v.as_u64().is_none_or(|i| i > 9_007_199_254_740_991) {
                    return Err(bad("invalid admission"));
                }
            } else {
                let map = v.as_object().ok_or_else(|| bad("missing admission map"))?;
                if map.len() != members.len()
                    || map.iter().any(|(k, n)| {
                        !members.contains(k)
                            || n.as_u64().is_none_or(|n| n > a["am:seq"].as_u64().unwrap())
                    })
                    || kind == "Add"
                        && v.get(a["object"].as_str().unwrap_or("")) != Some(&a["am:seq"])
                {
                    return Err(bad("invalid admission map"));
                }
            }
        }
        return Ok(());
    }
    let n = &a["object"];
    if n["type"] != "Note" {
        return Err(err("unsupported_activity", "Create must contain a Note"));
    }
    if !same(&n["id"])
        || n["attributedTo"] != a["actor"]
        || !url(&n["context"])
        || !n["inReplyTo"].is_null() && !url(&n["inReplyTo"])
        || !seq(&n["am:seq"])
    {
        return Err(bad("invalid Note addressing or sequence"));
    }
    let e = &n["am:encrypted"];
    if !e.is_object() {
        return Err(bad("missing encrypted Note"));
    }
    if e["kem"] != 32 || e["kdf"] != 1 || e["aead"] != 1 {
        return Err(err("unsupported_encryption", "unexpected HPKE suite"));
    }
    let block = |v: &Value| {
        let ok = |v: &Value, min, max| {
            v.as_str().is_some_and(|s| {
                (min..=max).contains(&s.len())
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
        };
        url(&v["keyId"]) && ok(&v["enc"], 43, 43) && ok(&v["ct"], 22, 200000)
    };
    if !url(&e["recipient"]) || !block(e) {
        return Err(bad("invalid encrypted Note block"));
    }
    if let Some(c) = n.get("am:copies") {
        if !c
            .as_array()
            .is_some_and(|l| l.len() <= 4 && l.iter().all(block))
        {
            return Err(bad("invalid encrypted copies"));
        }
    }
    if let Some(list) = n.get("attachment").filter(|x| !x.is_null()) {
        let list = list
            .as_array()
            .filter(|l| l.len() <= 10)
            .ok_or_else(|| bad("invalid attachments"))?;
        for r in list {
            let valid_digest = r["am:digest"]
                .as_str()
                .and_then(|s| s.strip_prefix("sha-256=:"))
                .and_then(|s| s.strip_suffix(':'))
                .is_some_and(|s| {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD
                        .decode(s)
                        .is_ok_and(|v| v.len() == 32)
                });
            if r["type"] != "Document"
                || !same(&r["url"])
                || !r["mediaType"].is_string()
                || !r["am:size"]
                    .as_u64()
                    .is_some_and(|n| (1..=25 * 1024 * 1024).contains(&n))
                || !valid_digest
            {
                return Err(bad("invalid attachment reference"));
            }
        }
    }
    Ok(())
}
