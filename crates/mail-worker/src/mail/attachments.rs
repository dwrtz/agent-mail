use super::{federation, id, is_url, string};
use crate::runtime::{err, now, App};
use anyhow::Result;
use mail_core as core;
use serde_json::{json, Value};
use worker::{Request, Response};
const MAX: usize = 25 * 1024 * 1024;

pub async fn upload(app: &App, user: &Value, bytes: Vec<u8>) -> Result<Value> {
    if bytes.is_empty() {
        return Err(err(400, "bad_request", "empty file"));
    }
    if bytes.len() > MAX {
        return Err(err(413, "too_large", "attachments are at most 25 MiB"));
    }
    let key = hex::encode(core::random_bytes::<16>()?);
    let size = bytes.len();
    let digest = core::content_digest(&bytes);
    app.env
        .bucket("FILES")?
        .put(format!("att/{key}"), bytes)
        .http_metadata(worker::HttpMetadata {
            content_type: Some("application/octet-stream".into()),
            ..Default::default()
        })
        .execute()
        .await?;
    app.run(
        "INSERT INTO attachments(id,user_id,size,digest,created_at) VALUES(?,?,?,?,?)",
        json!([key, id(user), size, digest, now()]),
    )
    .await?;
    Ok(json!({"url":format!("{}/attachments/{key}",app.origin),"size":size,"digest":digest}))
}
pub async fn fetch(app: &App, user: &Value, body: &Value) -> Result<Vec<u8>> {
    let url = string(body, "url");
    if !is_url(app, url) || !body["size"].is_i64() || !body["digest"].is_string() {
        return Err(err(400, "bad_request", "url, size and digest are required"));
    }
    let size = body["size"].as_i64().unwrap_or(0);
    if !(1..=MAX as i64).contains(&size) {
        return Err(err(400, "bad_request", "size is out of range"));
    }
    let mut res = federation::signed_fetch(app, user, "GET", url, None).await?;
    if res.status_code() != 200 {
        return Err(err(
            502,
            "attachment_unavailable",
            &format!("the sender's instance answered {}", res.status_code()),
        ));
    }
    let mismatch = || {
        err(
            502,
            "attachment_mismatch",
            "size or digest does not match the message",
        )
    };
    let bytes = federation::bounded_bytes(&mut res, size as usize, mismatch).await?;
    if bytes.len() != size as usize || core::content_digest(&bytes) != body["digest"] {
        return Err(mismatch());
    }
    Ok(bytes)
}
pub async fn get(app: &App, req: &Request, key: &str, owner: Option<i64>) -> Result<Response> {
    let missing = || err(404, "not_found", "no such attachment");
    if key.len() != 32
        || !key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(missing());
    }
    let row = app
        .first(
            "SELECT user_id,size,digest FROM attachments WHERE id=?",
            json!([key]),
        )
        .await?;
    if row.is_null() {
        return Err(missing());
    }
    if owner != row["user_id"].as_i64() {
        if !req.headers().has("signature-input")? {
            return Err(err(401, "signature_missing", "signed GET required"));
        }
        let actor = federation::verify_signed(app, req).await?;
        if app
            .first(
                "SELECT 1 AS matched FROM attachment_grants WHERE attachment_id=? AND actor=?",
                json!([key, actor]),
            )
            .await?
            .is_null()
        {
            return Err(err(403, "forbidden", "this attachment was not sent to you"));
        }
    }
    let object = app
        .env
        .bucket("FILES")?
        .get(format!("att/{key}"))
        .execute()
        .await?
        .ok_or_else(missing)?;
    let mut res = Response::from_body(object.body().ok_or_else(missing)?.response_body()?)?;
    res.headers_mut()
        .set("content-type", "application/octet-stream")?;
    res.headers_mut()
        .set("content-length", &row["size"].to_string())?;
    res.headers_mut()
        .set("content-digest", string(&row, "digest"))?;
    Ok(res)
}
