use super::{attachments, id, inboxq, is_url, keys, membership, string};
use crate::runtime::{err, err_with, iso_in, now, App};
use anyhow::Result;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use mail_core as core;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use url::Url;
use worker::{
    Fetch, Headers, Method, Request, RequestInit, RequestRedirect, Response, ResponseBody,
};

pub async fn external_fetch(req: Request, timeout_ms: u32) -> Result<Response> {
    let signal = web_sys::AbortSignal::timeout_with_u32(timeout_ms).into();
    Ok(Fetch::Request(req).send_with_signal(&signal).await?)
}
async fn federated_fetch(app: &App, req: Request, timeout_ms: u32) -> Result<Response> {
    if req.url()?.origin().ascii_serialization() == app.origin {
        Box::pin(app.fetch(req)).await
    } else {
        external_fetch(req, timeout_ms).await
    }
}
pub async fn public_get(app: &App, url: &str, accept: &str, timeout_ms: u32) -> Result<Response> {
    let headers = Headers::new();
    headers.set("accept", accept)?;
    let mut init = RequestInit::new();
    init.with_headers(headers)
        .with_redirect(RequestRedirect::Manual);
    federated_fetch(app, Request::new_with_init(url, &init)?, timeout_ms).await
}
pub async fn bounded_bytes(
    res: &mut Response,
    limit: usize,
    error: impl Fn() -> anyhow::Error,
) -> Result<Vec<u8>> {
    if res
        .headers()
        .get("content-length")?
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|l| l > limit)
    {
        return Err(error());
    }
    match res.body() {
        ResponseBody::Empty => Ok(vec![]),
        ResponseBody::Body(bytes) => {
            if bytes.len() <= limit {
                Ok(bytes.clone())
            } else {
                Err(error())
            }
        }
        ResponseBody::Stream(_) => {
            let mut stream = res.stream()?;
            let mut bytes = vec![];
            while let Some(chunk) = stream.next().await {
                let c = chunk?;
                if c.len() > limit - bytes.len() {
                    return Err(error());
                }
                bytes.extend(c);
            }
            Ok(bytes)
        }
    }
}
pub async fn fetch_actor(app: &App, actor: &str, fresh: bool, max_age_ms: i64) -> Result<Value> {
    if !is_url(app, actor) {
        return Err(err(400, "bad_request", "actor must be an https URL"));
    }
    let cached = if fresh {
        Value::Null
    } else {
        app.first(
            "SELECT doc,fetched_at FROM actor_cache WHERE actor_id=?",
            json!([actor]),
        )
        .await?
    };
    let age = cached["fetched_at"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| Utc::now().timestamp_millis() - d.timestamp_millis())
        .unwrap_or(i64::MAX);
    if age < max_age_ms {
        return Ok(serde_json::from_str(string(&cached, "doc"))?);
    }
    let fetched = fetch_actor_now(app, actor).await;
    if fetched.is_err() && age < 3_600_000 {
        return Ok(serde_json::from_str(string(&cached, "doc"))?);
    }
    fetched
}
async fn fetch_actor_now(app: &App, actor: &str) -> Result<Value> {
    let mut res = public_get(app, actor, "application/activity+json", 5000)
        .await
        .map_err(|e| {
            err(
                502,
                "actor_unavailable",
                &format!("could not fetch {actor}: {e}"),
            )
        })?;
    if res.status_code() != 200 {
        return Err(err(
            502,
            "actor_unavailable",
            &format!("{actor} answered {}", res.status_code()),
        ));
    }
    let data = bounded_bytes(&mut res, 65536, || {
        err(502, "actor_unavailable", "actor document over 64 KiB")
    })
    .await?;
    let doc: Value = serde_json::from_slice(&data)
        .map_err(|_| err(502, "actor_unavailable", "actor document is not JSON"))?;
    if doc["id"] != actor || !is_url(app, string(&doc, "inbox")) {
        return Err(err(502, "actor_unavailable", "actor id or inbox mismatch"));
    }
    app.run("INSERT INTO actor_cache(actor_id,doc,fetched_at) VALUES(?,?,?) ON CONFLICT(actor_id) DO UPDATE SET doc=excluded.doc,fetched_at=excluded.fetched_at",json!([actor,doc.to_string(),now()])).await?;
    Ok(doc)
}
pub fn enc_key_from_doc(doc: &Value) -> Result<Option<Value>> {
    let keys: Vec<_> = doc["keyAgreement"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["controller"] == doc["id"] && x["id"].is_string())
        .collect();
    let decode = |entry: &Value| -> Option<String> {
        let (kind, raw) = core::multikey_decode(string(entry, "publicKeyMultibase")).ok()?;
        (kind == "x25519").then(|| core::b64url(&raw))
    };
    for primary in keys.iter().rev() {
        if let Some(pk) = decode(primary) {
            let mut also = vec![];
            for name in doc["am:alsoEncryptTo"].as_array().into_iter().flatten() {
                if name == &primary["id"] || also.iter().any(|k: &Value| &k["keyId"] == name) {
                    continue;
                }
                if let Some(other) = keys.iter().find(|k| &k["id"] == name) {
                    if let Some(other_pk) = decode(other) {
                        also.push(json!({"keyId":name,"publicKey":other_pk}));
                    }
                }
                if also.len() == 4 {
                    break;
                }
            }
            return Ok(Some(
                json!({"keyId":primary["id"],"publicKey":pk,"also":also}),
            ));
        }
    }
    Ok(None)
}
pub async fn resolve_address(app: &App, address: &str, max_age_ms: i64) -> Result<Value> {
    let t = address
        .trim()
        .strip_prefix("acct:")
        .unwrap_or(address.trim());
    let t = t.strip_prefix('@').unwrap_or(t);
    if is_url(app, t) {
        return fetch_actor(app, t, false, max_age_ms).await;
    }
    let bad = || {
        err(
            422,
            "unknown_recipient",
            &format!("{address} is not a handle or actor URL"),
        )
    };
    let (handle, host) = t.split_once('@').ok_or_else(bad)?;
    if handle.is_empty()
        || host.is_empty()
        || host.contains(['@', '/'])
        || t.chars().any(char::is_whitespace)
    {
        return Err(bad());
    }
    let mut wf = Url::parse(&format!("https://{host}/.well-known/webfinger")).map_err(|_| bad())?;
    if app.var("ALLOW_HTTP_LOCALHOST") == "1"
        && matches!(wf.host_str(), Some("localhost" | "127.0.0.1"))
    {
        wf.set_scheme("http").map_err(|_| bad())?
    }
    wf.query_pairs_mut()
        .append_pair("resource", &format!("acct:{handle}@{host}"));
    let mut r = public_get(app, wf.as_str(), "application/jrd+json", 5000)
        .await
        .map_err(|_| err(422, "unknown_recipient", "WebFinger lookup failed"))?;
    if r.status_code() != 200 {
        return Err(err(
            422,
            "unknown_recipient",
            &format!("{address}: WebFinger answered {}", r.status_code()),
        ));
    }
    let jrd: Value = serde_json::from_slice(
        &bounded_bytes(&mut r, 65536, || {
            err(
                422,
                "unknown_recipient",
                "WebFinger response exceeds 64 KiB",
            )
        })
        .await?,
    )
    .unwrap_or_default();
    let href = jrd["links"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|x| {
            x["rel"] == "self"
                && x["type"] == "application/activity+json"
                && is_url(app, string(x, "href"))
        })
        .and_then(|x| x["href"].as_str())
        .ok_or_else(|| {
            err(
                422,
                "unknown_recipient",
                &format!("{address}: no ActivityPub actor link"),
            )
        })?;
    fetch_actor(app, href, false, max_age_ms)
        .await
        .map_err(|e| err(422, "unknown_recipient", &format!("{address}: {e}")))
}
pub async fn signed_fetch(
    app: &App,
    user: &Value,
    method: &str,
    url: &str,
    body: Option<&str>,
) -> Result<Response> {
    let (kid, private, _) = keys::signing_key(app, user)?;
    let mut headers = BTreeMap::new();
    if method == "POST" {
        headers.insert("content-type".into(), "application/activity+json".into());
        headers.insert(
            "content-digest".into(),
            core::content_digest(body.unwrap_or("").as_bytes()),
        );
    }
    let nonce = core::b64url(&core::random_bytes::<16>()?);
    let (input, sig) = core::sign_request(
        method,
        url,
        &headers,
        &kid,
        &private,
        Utc::now().timestamp(),
        &nonce,
    )?;
    headers.insert("signature-input".into(), input);
    headers.insert("signature".into(), sig);
    let h = Headers::new();
    for (k, v) in headers {
        h.set(&k, &v)?;
    }
    let mut init = RequestInit::new();
    init.with_method(if method == "POST" {
        Method::Post
    } else {
        Method::Get
    })
    .with_headers(h)
    .with_redirect(RequestRedirect::Manual);
    if let Some(body) = body {
        init.with_body(Some(body.into()));
    }
    federated_fetch(app, Request::new_with_init(url, &init)?, 15000).await
}
fn signature_error(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<core::ProtocolError>() {
        Some(profile) => err(401, profile.code, &profile.message),
        None => err(401, "signature_invalid", &e.to_string()),
    }
}
pub async fn verify_signed(app: &App, req: &Request) -> Result<String> {
    let method = req.method().to_string();
    let url = req.url()?.to_string();
    let headers: BTreeMap<_, _> = req
        .headers()
        .entries()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();
    let ts = Utc::now().timestamp();
    let kid = core::signature_key(
        &method,
        &url,
        &headers,
        ts,
        app.var("ALLOW_HTTP_LOCALHOST") == "1",
    )
    .map_err(signature_error)?;
    let actor = kid.split('#').next().unwrap_or(&kid);
    for fresh in [false, true] {
        let result = async {
            let doc = fetch_actor(app, actor, fresh, 3_600_000)
                .await
                .map_err(|e| err(401, "key_unavailable", &e.to_string()))?;
            let pk = doc["assertionMethod"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|k| k["id"] == kid && k["controller"] == actor)
                .and_then(|k| core::multikey_decode(string(k, "publicKeyMultibase")).ok())
                .filter(|(kind, _)| kind == "ed25519")
                .ok_or_else(|| {
                    err(
                        401,
                        "key_unavailable",
                        "key is not an Ed25519 Multikey in the actor's assertionMethod",
                    )
                })?
                .1;
            core::verify_request(&method, &url, &headers, &pk, ts).map_err(signature_error)
        }
        .await;
        match result {
            Ok(verified) => {
                let r = app
                    .run(
                        "INSERT OR IGNORE INTO nonces(k,expires_at) VALUES(?,?)",
                        json!([
                            format!("{} {}", verified.key_id, verified.nonce),
                            iso_in(900)
                        ]),
                    )
                    .await?;
                if r["meta"]["changes"] == 0 {
                    return Err(err(401, "replayed_nonce", "nonce already used"));
                }
                return Ok(actor.to_string());
            }
            Err(e) if fresh => return Err(e),
            Err(_) => continue,
        }
    }
    unreachable!()
}
async fn inbox(app: &App, req: &mut Request, user: &Value) -> Result<Response> {
    let over = || err(413, "too_large", "body over 256 KiB");
    if req
        .headers()
        .get("content-length")?
        .and_then(|x| x.parse::<usize>().ok())
        .is_some_and(|l| l > 262144)
    {
        return Err(over());
    }
    let mut bytes = vec![];
    if req.inner().body().is_some() {
        let mut stream = req.stream()?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if chunk.len() > 262144 - bytes.len() {
                return Err(over());
            }
            bytes.extend(chunk);
        }
    }
    let media = req.headers().get("content-type")?.unwrap_or_default();
    if !matches!(
        media
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "application/activity+json" | "application/ld+json"
    ) {
        return Err(err(
            415,
            "unsupported_media_type",
            "use application/activity+json",
        ));
    }
    if !core::digest_matches(
        &req.headers().get("content-digest")?.unwrap_or_default(),
        &bytes,
    ) {
        return Err(err(
            400,
            "digest_mismatch",
            "Content-Digest sha-256 missing or wrong",
        ));
    }
    let actor = verify_signed(app, req).await?;
    let a: Value =
        serde_json::from_slice(&bytes).map_err(|_| err(400, "bad_activity", "body is not JSON"))?;
    core::validate_activity(&a, app.var("ALLOW_HTTP_LOCALHOST") == "1").map_err(|e| {
        match e.downcast_ref::<core::ProtocolError>() {
            Some(profile) => err(
                if profile.code == "bad_activity" {
                    400
                } else {
                    422
                },
                profile.code,
                &profile.message,
            ),
            None => err(400, "bad_activity", &e.to_string()),
        }
    })?;
    if a["actor"] != actor {
        return Err(err(
            403,
            "actor_mismatch",
            "the signing key belongs to another actor",
        ));
    }
    let me = app.actor(string(user, "handle"));
    if !a["to"]
        .as_array()
        .is_some_and(|l| l.iter().any(|x| x == &me))
        || a["type"] == "Create" && a["object"]["am:encrypted"]["recipient"] != me
    {
        return Err(err(
            422,
            "not_addressed",
            "this inbox's actor is not addressed",
        ));
    }
    let host = Url::parse(&actor)?;
    let host = &host[url::Position::BeforeHost..url::Position::AfterPort];
    let row=app.first("INSERT INTO rate(host,minute,n) VALUES(?,?,1) ON CONFLICT(host,minute) DO UPDATE SET n=n+1 RETURNING n",json!([host,&now()[..16]])).await?;
    if row["n"].as_i64().unwrap_or_default() > 120 {
        return Err(err_with(
            429,
            "rate_limited",
            "too many requests from your host",
            "retry-after",
            &(60 - Utc::now().timestamp().rem_euclid(60)).to_string(),
        ));
    }
    crate::runtime::json(&json!({"status":receive(app,user,&a).await?}), 202)
}
pub(crate) async fn receive(app: &App, user: &Value, a: &Value) -> Result<&'static str> {
    let uid = id(user);
    if a["type"] == "Read" {
        // json_patch with a single bound actor key preserves concurrent read receipts.
        app.run(
            r#"UPDATE messages SET read_by=json_patch(read_by,json_object(?3,?4))
          WHERE user_id=?1 AND direction='out' AND note_id=?2
          AND EXISTS (SELECT 1 FROM json_each(activity,'$.to') WHERE value=?3)
          AND NOT EXISTS (SELECT 1 FROM json_each(read_by) WHERE key=?3)"#,
            json!([uid, a["object"], a["actor"], a["published"]]),
        )
        .await?;
        return Ok("accepted");
    }
    for _ in 0..4 {
        match receive_thread(app, uid, a).await {
            Err(e) if membership::conflict(&e) => continue,
            r => return r,
        }
    }
    Err(err(
        503,
        "membership_busy",
        "thread state is changing; retry delivery",
    ))
}
async fn receive_thread(app: &App, uid: i64, a: &Value) -> Result<&'static str> {
    const SEEN: &str =
        "SELECT actor,type FROM messages WHERE user_id=? AND direction='in' AND activity_id=?";
    let note = a["type"] == "Create";
    let uri = if note {
        string(&a["object"], "context")
    } else {
        string(a, "target")
    };
    let actor = string(a, "actor");
    let t = membership::get_thread(app, uid, uri)
        .await?
        .unwrap_or_default();
    let creator = t["creator"].as_str().or_else(|| membership::creator(uri));
    let seen_params = json!([uid, a["id"]]);
    let prior = app.first(SEEN, seen_params.clone()).await?;
    if !note && prior["actor"] == actor && prior["type"] == a["type"] {
        return Ok("duplicate");
    }
    let has_actor = t["list"]
        .as_array()
        .is_some_and(|l| l.iter().any(|x| x == actor));
    if note {
        if !t.is_null() && !has_actor {
            return Err(err(
                403,
                "not_member",
                "you are not a member of this thread",
            ));
        }
    } else {
        let self_leave = a["type"] == "Remove" && a["object"] == actor;
        if !self_leave && Some(actor) != creator {
            return Err(err(
                403,
                "not_thread_owner",
                "only the thread creator may change members",
            ));
        }
        let revision = t["membership_seq"].as_i64().unwrap_or(0);
        if revision > 0
            && Some(actor) == creator
            && a["am:seq"].as_i64().unwrap_or(0) > revision
            && !has_actor
        {
            return Err(err(
                403,
                "not_member",
                "you are not a member of this thread",
            ));
        }
        let included = a["am:members"]
            .as_array()
            .is_some_and(|l| l.contains(&a["object"]));
        if included != (a["type"] == "Add") {
            return Err(err(
                400,
                "bad_activity",
                "am:members disagrees with the membership change",
            ));
        }
    }
    if !prior.is_null() {
        return Ok("duplicate");
    }
    let policy = inboxq::decide(app, uid, actor).await?;
    if policy == "block" {
        return Ok("accepted");
    }
    let state = if policy == "allow" {
        "queued"
    } else {
        "request"
    };
    let reqs="SELECT COUNT(*) AS n FROM messages WHERE user_id=? AND direction='in' AND state='request' AND actor=?";
    let now_str = now();
    let mut writes = vec![];
    if state == "request" {
        if app.first(reqs, json!([uid, actor])).await?["n"]
            .as_i64()
            .unwrap_or(0)
            >= 20
        {
            return Ok("accepted");
        }
        writes.push(membership::guard(
            &format!("({reqs})<20"),
            json!([uid, actor]),
        ));
    }
    writes.push(membership::guard(
        &format!("NOT EXISTS ({SEEN})"),
        seen_params,
    ));
    writes.push(if t.is_null(){membership::guard("NOT EXISTS(SELECT 1 FROM threads WHERE user_id=? AND uri=?)",json!([uid,uri]))}
        else{membership::guard("EXISTS(SELECT 1 FROM threads WHERE id=? AND membership_seq=? AND members=? AND member_since=?)",json!([t["id"],t["membership_seq"],t["members"],t["member_since"]]))});
    writes.extend(membership::record(uid, uri, &t, a, &now_str));
    let seq = if note {
        &a["object"]["am:seq"]
    } else {
        &a["am:seq"]
    };
    writes.push(("INSERT INTO messages(user_id,direction,activity_id,type,note_id,thread,actor,activity,published,state,gap_before,received_at)
      VALUES(?1,'in',?2,?3,?4,?5,?6,?7,?8,?9,MAX(0,?10-1-COALESCE((SELECT last FROM seqs WHERE user_id=?1 AND thread=?5 AND actor=?6),0)),?11)".into(),
        json!([uid,a["id"],a["type"],a["object"].get("id"),uri,actor,a.to_string(),a["published"],state,seq,now_str])));
    writes.push(("INSERT INTO seqs(user_id,thread,actor,last) VALUES(?,?,?,?) ON CONFLICT(user_id,thread,actor) DO UPDATE SET last=MAX(last,excluded.last)".into(),json!([uid,uri,actor,seq])));
    if state == "queued" {
        writes.push(("INSERT INTO inbox_queue(user_id,message_id,created_at) SELECT user_id,id,? FROM messages WHERE user_id=? AND direction='in' AND activity_id=?".into(),json!([now_str,uid,a["id"]])));
    }
    app.batch(writes).await?;
    inboxq::ring_later(app, uid);
    Ok("accepted")
}
fn document(value: &Value, status: u16, media: &str, cors: bool) -> Result<Response> {
    let mut r = crate::runtime::json(value, status)?;
    r.headers_mut().set("content-type", media)?;
    if cors {
        r.headers_mut().set("access-control-allow-origin", "*")?
    }
    Ok(r)
}
async fn webfinger(app: &App, req: &Request) -> Result<Response> {
    if req.method() == Method::Options {
        let mut r = Response::empty()?.with_status(204);
        r.headers_mut().set("access-control-allow-origin", "*")?;
        r.headers_mut().set("access-control-allow-methods", "GET")?;
        return Ok(r);
    }
    let url = req.url()?;
    let Some((_, resource)) = url
        .query_pairs()
        .find(|(k, _)| k == "resource")
        .filter(|(_, v)| !v.is_empty())
    else {
        return document(
            &json!({"error":"bad_request","detail":"resource is required"}),
            400,
            "application/json",
            true,
        );
    };
    let row = if let Some((name, host)) = resource
        .strip_prefix("acct:")
        .and_then(|s| s.split_once('@'))
    {
        if host.eq_ignore_ascii_case(&app.host()) {
            app.first(
                "SELECT handle FROM users WHERE handle=?",
                json!([name.to_lowercase()]),
            )
            .await?
        } else {
            Value::Null
        }
    } else if let Some(name) = resource.strip_prefix(&format!("{}/users/", app.origin)) {
        app.first("SELECT handle FROM users WHERE handle=?", json!([name]))
            .await?
    } else {
        Value::Null
    };
    if row.is_null() {
        return document(
            &json!({"error":"not_found","detail":"no such account here"}),
            404,
            "application/json",
            true,
        );
    }
    let name = string(&row, "handle");
    let actor = app.actor(name);
    document(
        &json!({"subject":format!("acct:{name}@{}",app.host()),"aliases":[actor],"links":[{"rel":"self","type":"application/activity+json","href":actor}]}),
        200,
        "application/jrd+json",
        true,
    )
}
pub async fn route(app: &App, req: &mut Request, path: &str) -> Result<Option<Response>> {
    if path == "/.well-known/webfinger" {
        return Ok(Some(webfinger(app, req).await?));
    }
    if let Some(att) = path
        .strip_prefix("/attachments/")
        .filter(|a| !a.is_empty() && !a.contains('/'))
    {
        if req.method() == Method::Get {
            let owner = if req.headers().has("signature-input")? {
                None
            } else {
                crate::app::auth::authenticate(app, req)
                    .await?
                    .and_then(|c| c["user"]["id"].as_i64())
            };
            return Ok(Some(attachments::get(app, req, att, owner).await?));
        }
        return Ok(None);
    }
    let Some(tail) = path.strip_prefix("/users/") else {
        return Ok(None);
    };
    let (name, sub) = tail.split_once('/').unwrap_or((tail, ""));
    if name.is_empty()
        || name.len() > 32
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        || !matches!(sub, "" | "outbox" | "inbox")
        || tail.ends_with('/')
    {
        return Ok(None);
    }
    if sub == "outbox" && req.method() == Method::Post {
        return Ok(None);
    }
    let method = req.method();
    if !matches!(
        (sub, &method),
        ("", Method::Get) | ("inbox", Method::Post) | ("outbox", Method::Get)
    ) {
        return Err(err(405, "method_not_allowed", "method not allowed"));
    }
    let user = app
        .first("SELECT * FROM users WHERE handle=?", json!([name]))
        .await?;
    if user.is_null() {
        return Err(err(404, "not_found", "no such actor"));
    }
    Ok(Some(match sub {
        "inbox" => inbox(app, req, &user).await?,
        "outbox" => document(
            &json!({"@context":"https://www.w3.org/ns/activitystreams","id":format!("{}/outbox",app.actor(name)),"type":"OrderedCollection","totalItems":0,"orderedItems":[]}),
            200,
            "application/activity+json",
            false,
        )?,
        _ => document(
            &keys::build_actor(app, &user).await?,
            200,
            "application/activity+json",
            true,
        )?,
    }))
}
