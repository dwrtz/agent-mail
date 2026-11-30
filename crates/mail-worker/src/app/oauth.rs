use super::auth::{create_token, hash, pick, random, revoke_token, ASKS, DEFAULT_ASK, SCOPES};
use super::*;
use crate::mail::keys::create_server_key;
use mail_core::b64url;
use sha2::{Digest, Sha256};
use url::Url;

const ACCESS: i64 = 3600;
const REFRESH: i64 = 90 * 86400;

fn response(v: Value, status: u16) -> Result<Response> {
    let mut r = crate::runtime::json(&v, status)?;
    r.headers_mut().set("cache-control", "no-store")?;
    cors(r)
}
fn failure(code: &str, message: &str) -> Result<Response> {
    response(json!({"error":code,"error_description":message}), 400)
}
pub(super) async fn route(app: &App, req: &mut Request, path: &str) -> Result<Option<Response>> {
    let o = &app.origin;
    let r = match path {
        "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp" => {
            cors(reply(
                json!({"resource":format!("{o}/mcp"),"authorization_servers":[o],"scopes_supported":SCOPES,"bearer_methods_supported":["header"],"resource_name":"Agent Mail"}),
            )?)?
        }
        "/.well-known/oauth-authorization-server"
        | "/.well-known/oauth-authorization-server/mcp" => cors(reply(
            json!({"issuer":o,"authorization_endpoint":format!("{o}/oauth/authorize"),"token_endpoint":format!("{o}/oauth/token"),"registration_endpoint":format!("{o}/oauth/register"),"response_types_supported":["code"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["none"],"scopes_supported":SCOPES,"client_id_metadata_document_supported":true,"authorization_response_iss_parameter_supported":true,"revocation_endpoint":format!("{o}/oauth/revoke"),"revocation_endpoint_auth_methods_supported":["none"]}),
        )?)?,
        "/oauth/register" if req.method() == Method::Post => register(app, req).await?,
        "/oauth/token" if req.method() == Method::Post => token(app, req).await?,
        "/oauth/revoke" if req.method() == Method::Post => {
            if let Ok(p) = parameters(req).await {
                if let Some(t) = p["token"].as_str().filter(|t| !t.is_empty()) {
                    if let Some(row) = first(
                        app,
                        "SELECT token_id FROM oauth_tokens WHERE access_hash=?1 OR refresh_hash=?1",
                        json!([hash(t)]),
                    )
                    .await?
                    {
                        end_grant(app, id(&row["token_id"])).await?;
                    }
                }
            }
            response(json!({}), 200)?
        }
        _ => return Ok(None),
    };
    Ok(Some(r))
}
async fn parameters(req: &mut Request) -> Result<Value> {
    let bytes = bounded(req, 16384).await?;
    if req
        .headers()
        .get("content-type")?
        .unwrap_or_default()
        .contains("application/json")
    {
        let v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        Ok(v.as_object()
            .into_iter()
            .flatten()
            .filter(|(_, v)| v.is_string())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    } else {
        Ok(url::form_urlencoded::parse(&bytes)
            .map(|(k, v)| (k.into_owned(), json!(v)))
            .collect())
    }
}

async fn end_grant(app: &App, id_: i64) -> Result<()> {
    if let Some(r) = first(
        app,
        "SELECT user_id FROM api_tokens WHERE id=? AND kind='oauth'",
        json!([id_]),
    )
    .await?
    {
        revoke_token(app, id(&r["user_id"]), id_).await?;
    }
    Ok(())
}
pub async fn end_dead_grants(app: &App) -> Result<()> {
    let rows=app.all("SELECT t.id FROM api_tokens t WHERE t.kind='oauth' AND t.created_at<? AND NOT EXISTS(SELECT 1 FROM oauth_tokens o WHERE o.token_id=t.id AND o.rotated_at IS NULL AND o.refresh_expires_at>?) LIMIT 50",json!([iso_in(-600),now_iso()])).await?;
    for r in rows {
        end_grant(app, id(&r["id"])).await?;
    }
    Ok(())
}
fn loopback(u: &Url) -> bool {
    matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}
fn valid_redirect(v: &str) -> bool {
    if v.len() > 2000 {
        return false;
    }
    Url::parse(v).ok().is_some_and(|u| {
        u.fragment().is_none()
            && !matches!(
                u.scheme(),
                "javascript" | "vbscript" | "data" | "file" | "about" | "blob" | "ws" | "wss"
            )
            && (u.scheme() != "http" || loopback(&u))
    })
}
fn redirect_matches(registered: &str, asked: &str) -> bool {
    if registered == asked {
        return true;
    }
    let (Ok(mut a), Ok(mut b)) = (Url::parse(registered), Url::parse(asked)) else {
        return false;
    };
    if a.scheme() != "http" || b.scheme() != "http" || !loopback(&a) || !loopback(&b) {
        return false;
    }
    a.set_port(None).is_ok() && b.set_port(None).is_ok() && a == b
}
fn clean_name(v: &Value, fallback: &str) -> String {
    let clean = s(v)
        .chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect::<String>();
    if clean.trim().is_empty() {
        fallback.into()
    } else {
        cut(clean.trim(), 80)
    }
}
async fn register(app: &App, req: &mut Request) -> Result<Response> {
    let Ok(bytes) = bounded(req, 16384).await else {
        return failure("invalid_client_metadata", "registration body is too large");
    };
    let b: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let uris = array(&b["redirect_uris"]);
    if !(1..=10).contains(&uris.len()) {
        return failure(
            "invalid_redirect_uri",
            "redirect_uris must list 1 to 10 URIs",
        );
    }
    if !uris.iter().all(|v| valid_redirect(s(v))) {
        return failure("invalid_redirect_uri","each redirect URI must be https, http on loopback, or an app scheme, without a fragment");
    }
    if b.get("token_endpoint_auth_method")
        .is_some_and(|v| !v.is_null() && v != "none")
    {
        return failure(
            "invalid_client_metadata",
            "only public clients (token_endpoint_auth_method none) are supported",
        );
    }
    let client = format!("amc_{}", b64url(&random(18)?));
    let name = clean_name(&b["client_name"], "MCP client");
    let now = now_iso();
    app.run("INSERT INTO oauth_clients (client_id,name,redirect_uris,source,created_at,fetched_at) VALUES (?,?,?,'registered',?,?)",json!([client,name,b["redirect_uris"].to_string(),now,now])).await?;
    response(
        json!({"client_id":client,"client_name":name,"redirect_uris":uris,"token_endpoint_auth_method":"none","grant_types":["authorization_code","refresh_token"],"response_types":["code"],"client_id_issued_at":chrono::Utc::now().timestamp()}),
        201,
    )
}
async fn metadata(app: &App, uri: &str) -> Result<Value> {
    let mut r = mail::federation::public_get(app, uri, "application/json", 5000).await?;
    anyhow::ensure!(r.status_code() == 200, "metadata unavailable");
    let bytes =
        mail::federation::bounded_bytes(&mut r, 65_536, || anyhow::anyhow!("metadata too large"))
            .await?;
    Ok(serde_json::from_slice(&bytes)?)
}
async fn client(app: &App, uri: &str) -> Result<Value> {
    if uri.is_empty() || uri.len() > 2000 {
        return Ok(Value::Null);
    }
    let row=app.first("SELECT client_id,name,redirect_uris,source,fetched_at FROM oauth_clients WHERE client_id=?",json!([uri])).await?;
    let cached = if row.is_null() {
        Value::Null
    } else {
        json!({"client_id":row["client_id"],"name":row["name"],"redirect_uris":stored(&row["redirect_uris"],json!([]))})
    };
    if row["source"] == "registered" || s(&row["fetched_at"]) > iso_in(-86400).as_str() {
        return Ok(cached);
    }
    if !valid_url(app, uri) {
        return Ok(cached);
    }
    let url = Url::parse(uri)?;
    if url.path() == "/" {
        return Ok(cached);
    }
    let doc = metadata(app, uri).await.unwrap_or_default();
    if doc["client_id"] != uri
        || !doc["redirect_uris"].is_array()
        || array(&doc["redirect_uris"]).len() > 10
        || !array(&doc["redirect_uris"])
            .iter()
            .all(|v| valid_redirect(s(v)))
    {
        return Ok(cached);
    }
    let name = clean_name(&doc["client_name"], url.host_str().unwrap_or(uri));
    let now = now_iso();
    app.run("INSERT INTO oauth_clients (client_id,name,redirect_uris,source,created_at,fetched_at) VALUES (?,?,?,'metadata',?,?) ON CONFLICT(client_id) DO UPDATE SET name=excluded.name,redirect_uris=excluded.redirect_uris,fetched_at=excluded.fetched_at",json!([uri,name,doc["redirect_uris"].to_string(),now,now])).await?;
    Ok(json!({"client_id":uri,"name":name,"redirect_uris":doc["redirect_uris"]}))
}
async fn touch(app: &App, client: &Value) -> Result<()> {
    app.run(
        "UPDATE oauth_clients SET fetched_at=? WHERE client_id=? AND source='registered'",
        json!([now_iso(), client]),
    )
    .await?;
    Ok(())
}
async fn auth_request(app: &App, p: &Value) -> Result<Value> {
    let c = client(app, s(&p["client_id"])).await?;
    let fail = |m: &str| err(400, "invalid_request", m);
    if c.is_null() {
        return Err(fail(
            "Unknown client. The app that sent you here is not registered with this instance.",
        ));
    }
    let uris = array(&c["redirect_uris"]);
    let mut redirect = s(&p["redirect_uri"]);
    if redirect.is_empty() && uris.len() == 1 {
        redirect = s(&uris[0])
    }
    if !valid_redirect(redirect) || !uris.iter().any(|v| redirect_matches(s(v), redirect)) {
        return Err(fail("The redirect address does not belong to this app."));
    }
    if p["response_type"] != "code" {
        return Err(fail("Only response_type=code is supported."));
    }
    let challenge = s(&p["code_challenge"]);
    if challenge.len() != 43
        || !challenge
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        || p["code_challenge_method"] != "S256"
    {
        return Err(fail("PKCE with code_challenge_method=S256 is required."));
    }
    if let Some(resource) = p["resource"].as_str().filter(|v| !v.is_empty()) {
        if Url::parse(resource)
            .ok()
            .map(|v| v.origin().ascii_serialization())
            != Some(app.origin.clone())
        {
            return Err(err(
                400,
                "invalid_target",
                "This instance only issues tokens for its own MCP endpoint.",
            ));
        }
    }
    touch(app, &c["client_id"]).await?;
    let mut scopes = pick(&p["scope"], SCOPES);
    if scopes.is_empty() {
        scopes = SCOPES.to_vec();
    }
    let u = Url::parse(redirect)?;
    let host = if u.has_host() {
        u[url::Position::BeforeHost..url::Position::AfterPort].to_owned()
    } else {
        format!("{}:", u.scheme())
    };
    Ok(
        json!({"clientId":c["client_id"],"name":c["name"],"redirectUri":redirect,"redirectHost":host,"state":cut(s(&p["state"]),2000),"scopes":scopes,"defaultAsk":DEFAULT_ASK,"resource":format!("{}/mcp",app.origin),"serverKeys":server_keys(app)}),
    )
}
pub(super) async fn info(app: &App, p: &Value) -> Result<Value> {
    auth_request(app, p).await
}
pub(super) async fn approve(app: &App, user: &Value, b: &Value) -> Result<Value> {
    let r = auth_request(app, &b["params"]).await?;
    let mut back = Url::parse(s(&r["redirectUri"]))?;
    let mut query = back
        .query_pairs()
        .filter(|(k, _)| !matches!(k.as_ref(), "state" | "iss" | "code" | "error"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<Vec<_>>();
    if !s(&r["state"]).is_empty() {
        query.push(("state".into(), s(&r["state"]).into()));
    }
    query.push(("iss".into(), app.origin.clone()));
    if b["allow"] != true {
        query.push(("error".into(), "access_denied".into()));
    } else {
        let wanted = pick(&r["scopes"], SCOPES);
        let scopes = match b.get("scopes") {
            None => wanted.clone(),
            Some(v) => pick(v, &wanted),
        };
        if scopes.is_empty() {
            return Err(bad("allow at least one scope"));
        }
        let ask = match b.get("ask") {
            Some(v) => pick(v, ASKS),
            None => DEFAULT_ASK.to_vec(),
        };
        let hosted = b["serverKey"] == true;
        if hosted && !server_keys(app) {
            return Err(err(
                403,
                "server_keys_disabled",
                "this instance does not hold keys for connectors",
            ));
        }
        let code = format!("amz_{}", b64url(&random(32)?));
        app.run("INSERT INTO oauth_codes (code_hash,user_id,client_id,client_name,redirect_uri,challenge,scopes,ask,expires_at,hosted) VALUES (?,?,?,?,?,?,?,?,?,?)",
            json!([hash(&code),user["id"],r["clientId"],r["name"],r["redirectUri"],b["params"]["code_challenge"],scopes.join(" "),ask.join(" "),iso_in(300),hosted as i64])).await?;
        query.push(("code".into(), code));
    }
    back.query_pairs_mut().clear().extend_pairs(query);
    Ok(json!({"redirect":back.as_str()}))
}
async fn issue(app: &App, grant: i64, client_id: &Value) -> Result<Response> {
    let access = format!("amo_{}", b64url(&random(32)?));
    let refresh = format!("amr_{}", b64url(&random(32)?));
    let Some(g) = first(
        app,
        "SELECT scopes FROM api_tokens WHERE id=? AND kind='oauth' AND client_id=?",
        json!([grant, client_id]),
    )
    .await?
    else {
        return failure("invalid_grant", "access was revoked");
    };
    let r=app.run("INSERT INTO oauth_tokens (access_hash,refresh_hash,token_id,client_id,access_expires_at,refresh_expires_at) SELECT ?1,?2,t.id,?4,?5,?6 FROM api_tokens t WHERE t.id=?3 AND t.kind='oauth' AND t.client_id=?4",json!([hash(&access),hash(&refresh),grant,client_id,iso_in(ACCESS),iso_in(REFRESH)])).await?;
    if changed(&r) == 0 {
        return failure("invalid_grant", "access was revoked");
    }
    let mut r = response(
        json!({"access_token":access,"token_type":"Bearer","expires_in":ACCESS,"refresh_token":refresh,"scope":g["scopes"]}),
        200,
    )?;
    r.headers_mut().set("pragma", "no-cache")?;
    Ok(r)
}
async fn token(app: &App, req: &mut Request) -> Result<Response> {
    let Ok(p) = parameters(req).await else {
        return failure("invalid_request", "body is too large");
    };
    match s(&p["grant_type"]) {
        "authorization_code" => {
            let verifier = s(&p["code_verifier"]);
            if s(&p["code"]).is_empty() || verifier.is_empty() {
                return failure("invalid_request", "code and code_verifier are required");
            }
            let c = app
                .first(
                    "DELETE FROM oauth_codes WHERE code_hash=? RETURNING *",
                    json!([hash(s(&p["code"]))]),
                )
                .await?;
            if c.is_null() || s(&c["expires_at"]) < now_iso().as_str() {
                return failure(
                    "invalid_grant",
                    "the authorization code is unknown, used or expired",
                );
            }
            if p["client_id"] != c["client_id"] {
                return failure("invalid_grant", "the code was issued to another client");
            }
            if !s(&p["redirect_uri"]).is_empty()
                && !redirect_matches(s(&c["redirect_uri"]), s(&p["redirect_uri"]))
            {
                return failure(
                    "invalid_grant",
                    "redirect_uri does not match the authorization request",
                );
            }
            if !(43..=128).contains(&verifier.len())
                || !verifier
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._~-".contains(&c))
                || b64url(&Sha256::digest(verifier.as_bytes())) != s(&c["challenge"])
            {
                return failure(
                    "invalid_grant",
                    "code_verifier does not match the code challenge",
                );
            }
            let user = id(&c["user_id"]);
            let grant = create_token(
                app,
                user,
                &json!({"label":c["client_name"],"scopes":c["scopes"],"ask":c["ask"]}),
                Some(s(&c["client_id"])),
            )
            .await?;
            let token = id(&grant["id"]);
            if c["hosted"] == 1 {
                let owner = app
                    .first("SELECT * FROM users WHERE id=?", json!([user]))
                    .await?;
                if let Err(e) = create_server_key(app, &owner, token, s(&c["client_name"])).await {
                    revoke_token(app, user, token).await?;
                    let reason = e
                        .downcast_ref::<crate::runtime::HttpError>()
                        .map(|e| e.detail.as_str())
                        .unwrap_or("could not set up the connection");
                    return failure("access_denied", reason);
                }
            }
            let result = async {
                touch(app, &c["client_id"]).await?;
                issue(app, token, &c["client_id"]).await
            }
            .await;
            if result.is_err() {
                revoke_token(app, user, token).await?;
            }
            result
        }
        "refresh_token" => {
            if s(&p["refresh_token"]).is_empty() {
                return failure("invalid_request", "refresh_token is required");
            }
            let h = hash(s(&p["refresh_token"]));
            let r=app.first("SELECT token_id,client_id,refresh_expires_at,rotated_at FROM oauth_tokens WHERE refresh_hash=?",json!([h])).await?;
            if r.is_null() || s(&r["refresh_expires_at"]) < now_iso().as_str() {
                return failure("invalid_grant", "the refresh token is unknown or expired");
            }
            if !s(&p["client_id"]).is_empty() && p["client_id"] != r["client_id"] {
                return failure(
                    "invalid_grant",
                    "the refresh token was issued to another client",
                );
            }
            let now = now_iso();
            let changed=changed(&app.run("UPDATE oauth_tokens SET rotated_at=?1,access_expires_at=?1 WHERE refresh_hash=?2 AND rotated_at IS NULL",json!([now,h])).await?);
            if changed == 0 {
                end_grant(app, id(&r["token_id"])).await?;
                return failure(
                    "invalid_grant",
                    "the refresh token was already used; connect the app again",
                );
            }
            touch(app, &r["client_id"]).await?;
            issue(app, id(&r["token_id"]), &r["client_id"]).await
        }
        _ => failure(
            "unsupported_grant_type",
            "use authorization_code or refresh_token",
        ),
    }
}
