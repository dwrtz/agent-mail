mod actions;
mod dom;
mod screens;
mod settings;
use anyhow::Result;
use dom::*;
use maud::html;
use serde_json::Value;
use std::cell::RefCell;
use wasm_bindgen::{prelude::*, JsCast};
use web_sys::{Element, Event};

thread_local! {
    static ME:RefCell<Value>=const{RefCell::new(Value::Null)};
    static CFG:RefCell<Value>=const{RefCell::new(Value::Null)};
    static AGENT_FILE:RefCell<Value>=const{RefCell::new(Value::Null)};
}
fn me() -> Value {
    ME.with(|m| m.borrow().clone())
}
fn cfg() -> Value {
    CFG.with(|m| m.borrow().clone())
}
fn show_error(e: anyhow::Error) {
    let node = el("error").or_else(|_| el("app"));
    if let Ok(node) = node {
        node.set_text_content(Some(&e.to_string()))
    }
}
#[wasm_bindgen(start)]
pub fn start() -> std::result::Result<(), JsValue> {
    for (event, attr) in [
        ("submit", "data-submit"),
        ("click", "data-action"),
        ("change", "data-change"),
    ] {
        let handler = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
            let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            let Ok(Some(node)) = target.closest(&format!("[{attr}]")) else {
                return;
            };
            let Some(action) = node.get_attribute(attr) else {
                return;
            };
            ev.prevent_default();
            let button = if attr == "data-submit" {
                node.query_selector("button[type=submit]").ok().flatten()
            } else {
                Some(node.clone())
            };
            if let Some(b) = &button {
                if b.has_attribute("disabled") {
                    return;
                }
                let _ = b.set_attribute("disabled", "");
            }
            if let Ok(e) = el("error") {
                e.set_text_content(None)
            }
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(e) = actions::handle(&action, &node).await {
                    show_error(e)
                }
                if let Some(b) = button {
                    let _ = b.remove_attribute("disabled");
                }
            });
        });
        doc().add_event_listener_with_callback(event, handler.as_ref().unchecked_ref())?;
        handler.forget();
    }
    wasm_bindgen_futures::spawn_local(async {
        if let Err(e) = render().await {
            show_error(e)
        }
    });
    Ok(())
}
async fn render() -> Result<()> {
    let path = win().location().pathname().map_err(js)?;
    let c = get("/api/config").await?;
    CFG.with(|v| *v.borrow_mut() = c);
    let content = if path == "/login" || path == "/signup" {
        screens::auth(path == "/signup")
    } else {
        let response = get("/api/me").await;
        let user = match response {
            Ok(v) => v["user"].clone(),
            Err(e)
                if e.downcast_ref::<ApiError>()
                    .is_some_and(|err| err.status == 401) =>
            {
                let uri = format!("{path}{}", win().location().search().map_err(js)?);
                let to = if uri == "/" {
                    "/login".into()
                } else {
                    format!("/login?next={}", encoded(&uri))
                };
                win().location().replace(&to).map_err(js)?;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        ME.with(|v| *v.borrow_mut() = user.clone());
        if path == "/oauth/authorize" {
            settings::consent().await?
        } else if current_key(&user).is_none() {
            screens::setup(&user)
        } else {
            match path.as_str() {
                "/thread" => screens::thread(&user).await?,
                "/compose" => screens::compose(&user),
                "/requests" => screens::requests(&user).await?,
                "/contacts" => screens::contacts(&user).await?,
                "/approvals" => settings::approvals(&user).await?,
                "/settings" => settings::settings(&user).await?,
                _ => screens::inbox(&user).await?,
            }
        }
    };
    el("app")?.set_inner_html(
        &html! {
            (content)
            p.error id="error" role="alert" {}
        }
        .into_string(),
    );
    Ok(())
}
