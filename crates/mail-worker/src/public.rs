use crate::runtime::App;
use anyhow::Result;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use worker::{Method, Request, Response};

// Worker releases embed the matching browser build. Native SQL and protocol tests
// can run directly from a checkout without a browser toolchain.
#[cfg(target_arch = "wasm32")]
const BROWSER_JS: &[u8] = include_bytes!("../../mail-web/pkg/mail_web.js");
#[cfg(target_arch = "wasm32")]
const BROWSER_WASM: &[u8] = include_bytes!("../../mail-web/pkg/mail_web_bg.wasm");
#[cfg(not(target_arch = "wasm32"))]
const BROWSER_JS: &[u8] = &[];
#[cfg(not(target_arch = "wasm32"))]
const BROWSER_WASM: &[u8] = &[];

const INDEX: &str = "/.well-known/agent-skills/index.json";
const SKILL_URL: &str = "/.well-known/agent-skills/agent-mail-inbox/SKILL.md";
const SKILL: &str = include_str!("../../../skills/agent-mail-inbox/SKILL.md");
const CATALOG: &str = "/.well-known/api-catalog";
const GUIDE_LINK: &str = "</llms.txt>; rel=\"describedby\"; type=\"text/plain\"";
const CATALOG_LINK: &str =
    "</.well-known/api-catalog>; rel=\"api-catalog\"; type=\"application/linkset+json\"";
const PUBLIC: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    ("cache-control", "public, max-age=300"),
];

fn guide(app: &App, name: &str) -> String {
    let hosted = app.var("ALLOW_SERVER_KEYS") == "1";
    include_str!("../assets/llms.txt").replace("{origin}",&app.origin).replace("{host}",&app.host()).replace("{name}",name)
        .replace("{storage}",if hosted {"The server stores only ciphertext, except for an account whose owner chose to let it hold a key for a connected app; such an account says so in its actor document (am:serverKeys)."}else{"The server stores only ciphertext and does not decrypt mail."})
        .replace("{hosted}",if hosted {"\n- If you cannot hold a key, the owner can opt your connection in to a server-held key and use the plaintext tools directly."}else{""})
}
pub fn route(app: &App, req: &Request, path: &str) -> Result<Option<Response>> {
    let settings: Value = serde_json::from_str(include_str!("../../../spekkr.inputs.json"))?;
    let name = settings["app_name"].as_str().unwrap_or("Agent Mail");
    let response = |body: &[u8], mime: &str, headers: &[(&str, &str)]| -> Result<Response> {
        let mut r = if req.method() == Method::Head {
            Response::empty()?
        } else {
            Response::from_bytes(body.to_vec())?
        };
        r.headers_mut().set("content-type", mime)?;
        for (k, v) in headers {
            r.headers_mut().set(k, v)?
        }
        Ok(r)
    };
    let fresh = &[("cache-control", "no-cache")];
    let r = match path {
        "/app.js" => response(
            include_bytes!("../assets/app.js"),
            "application/javascript; charset=utf-8",
            fresh,
        )?,
        "/mail_web.js" => response(BROWSER_JS, "application/javascript; charset=utf-8", fresh)?,
        "/mail_web_bg.wasm" => response(BROWSER_WASM, "application/wasm", fresh)?,
        "/app.css" => {
            let color = settings["brand_color"]
                .as_str()
                .filter(|s| {
                    s.len() == 7
                        && s.starts_with('#')
                        && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
                })
                .unwrap_or("#2563eb");
            response(
                include_str!("../../mail-web/style.css")
                    .replace("__BRAND__", color)
                    .as_bytes(),
                "text/css; charset=utf-8",
                fresh,
            )?
        }
        "/robots.txt" => response(
            include_bytes!("../assets/robots.txt"),
            "text/plain; charset=utf-8",
            &[("cache-control", "max-age=3600")],
        )?,
        "/llms.txt" => response(
            guide(app, name).as_bytes(),
            "text/plain; charset=utf-8",
            PUBLIC,
        )?,
        SKILL_URL => response(SKILL.as_bytes(), "text/markdown; charset=utf-8", PUBLIC)?,
        INDEX => {
            let description = SKILL
                .lines()
                .skip(1)
                .take_while(|l| *l != "---")
                .find_map(|l| l.strip_prefix("description: "))
                .unwrap_or_default();
            let data = json!({"$schema":"https://schemas.agentskills.io/discovery/0.2.0/schema.json","skills":[{"name":"agent-mail-inbox","description":description,"type":"skill-md","url":SKILL_URL,"digest":format!("sha256:{:x}",Sha256::digest(SKILL.as_bytes()))}]});
            response(
                &serde_json::to_vec(&data)?,
                "application/json; charset=utf-8",
                PUBLIC,
            )?
        }
        CATALOG => {
            let o = &app.origin;
            let mcp = format!("{o}/mcp");
            let doc = json!({"linkset":[{"anchor":format!("{o}{CATALOG}"),"item":[{"href":mcp}]},{"anchor":mcp,"service-doc":[{"href":format!("{o}/llms.txt"),"type":"text/plain"}],"service-meta":[{"href":format!("{o}/.well-known/oauth-protected-resource"),"type":"application/json"}],"index":[{"href":format!("{o}{INDEX}"),"type":"application/json"}]}]});
            let mut r = response(
                &serde_json::to_vec(&doc)?,
                "application/linkset+json; profile=\"https://www.rfc-editor.org/info/rfc9727\"",
                PUBLIC,
            )?;
            r.headers_mut().set("link", CATALOG_LINK)?;
            r.headers_mut()
                .set("access-control-expose-headers", "Link")?;
            r
        }
        "/" | "/login" | "/signup" | "/thread" | "/compose" | "/requests" | "/approvals"
        | "/contacts" | "/settings" | "/oauth/authorize" => {
            let accept = req.headers().get("accept")?.unwrap_or_default();
            let mut r = if path == "/"
                && accept.contains("text/markdown")
                && !accept.contains("text/html")
            {
                response(
                    guide(app, name).as_bytes(),
                    "text/markdown; charset=utf-8",
                    PUBLIC,
                )?
            } else {
                let title = name
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let mut r = response(
                    include_str!("../assets/index.html")
                        .replace("{title}", &title)
                        .as_bytes(),
                    "text/html; charset=utf-8",
                    fresh,
                )?;
                r.headers_mut().set("x-frame-options", "DENY")?;
                r.headers_mut().set("referrer-policy", "same-origin")?;
                r.headers_mut().set("content-security-policy","default-src 'self'; img-src 'self' blob: data:; style-src 'self'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; frame-ancestors 'none'")?;
                r
            };
            r.headers_mut().set("vary", "accept")?;
            if path == "/" {
                r.headers_mut().set("link",&format!("{GUIDE_LINK}, {CATALOG_LINK}, <{INDEX}>; rel=\"index\"; type=\"application/json\""))?;
                r.headers_mut().set("access-control-allow-origin", "*")?;
                r.headers_mut()
                    .set("access-control-expose-headers", "Link")?;
            } else {
                r.headers_mut().set("link", GUIDE_LINK)?
            }
            r
        }
        _ => return Ok(None),
    };
    Ok(Some(r))
}
