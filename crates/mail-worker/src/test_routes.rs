// Local conformance fixtures. Production never enables TEST_ROUTES.
use crate::runtime::{json, now, App};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use worker::{Method, Request, Response};

pub async fn route(app: &App, req: &mut Request, path: &str) -> Result<Option<Response>> {
    let r = match (req.method(), path) {
        (Method::Get, "/__test/probe") => {
            let id = format!("{}/__test/probe", app.origin);
            let key = app.var("TEST_PROBE_KEY");
            let keys = if key.is_empty() {
                json!([])
            } else {
                json!([{"id":format!("{id}#sig-1"),"type":"Multikey","controller":id,"publicKeyMultibase":key}])
            };
            let mut r = json(
                &json!({"@context":["https://www.w3.org/ns/activitystreams"],"id":id,"type":"Service","preferredUsername":"probe","inbox":format!("{id}/inbox"),"assertionMethod":keys,"keyAgreement":[]}),
                200,
            )?;
            r.headers_mut()
                .set("content-type", "application/activity+json")?;
            r
        }
        (Method::Get, "/__test/oauth-client") => json(
            &json!({"client_id":format!("{}/__test/oauth-client",app.origin),"client_name":"Metadata Test Client","redirect_uris":["http://localhost:9/callback"],"token_endpoint_auth_method":"none"}),
            200,
        )?,
        (Method::Post, "/__test/sink") => {
            let names = req
                .url()?
                .query_pairs()
                .find(|(k, _)| k == "header")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_else(|| "authorization".into());
            let mut headers = json!({});
            let mut first = None;
            for k in names
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
            {
                let v = req
                    .headers()
                    .get(&k)?
                    .map(|s| STANDARD.encode(Sha256::digest(s)));
                first.get_or_insert(v.clone());
                headers[k] = json!(v);
            }
            let rec = json!({"at":now(),"headerSha256":first.flatten(),"headers":headers,"contentType":req.headers().get("content-type")?,"body":req.text().await?});
            app.env
                .bucket("FILES")?
                .put(
                    format!("sink/{}-{}.json", js_sys::Date::now(), uuid::Uuid::new_v4()),
                    rec.to_string(),
                )
                .execute()
                .await?;
            json(&json!({"ok":true}), 200)?
        }
        (Method::Get | Method::Delete, "/__test/sink") => {
            let b = app.env.bucket("FILES")?;
            let objects = b.list().prefix("sink/").execute().await?.objects();
            let mut records = Vec::<Value>::new();
            for o in &objects {
                if req.method() == Method::Delete {
                    b.delete(o.key()).await?
                } else if let Some(obj) = b.get(o.key()).execute().await? {
                    if let Some(body) = obj.body() {
                        records.push(serde_json::from_str(&body.text().await?)?);
                    }
                }
            }
            json(
                &if req.method() == Method::Delete {
                    json!({"deleted":objects.len()})
                } else {
                    json!(records)
                },
                200,
            )?
        }
        _ => return Ok(None),
    };
    Ok(Some(r))
}
