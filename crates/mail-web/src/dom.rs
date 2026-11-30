use anyhow::{anyhow, Result};
use js_sys::{Array, Uint8Array};
use serde_json::{json, Value};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    Blob, BlobPropertyBag, Document, Element, File, HtmlAnchorElement, HtmlInputElement,
    RequestInit, Response, Window,
};

pub fn js(e: JsValue) -> anyhow::Error {
    anyhow!(
        "{}",
        e.as_string()
            .or_else(|| js_sys::Reflect::get(&e, &"message".into())
                .ok()?
                .as_string())
            .unwrap_or_else(|| "Browser operation failed".into())
    )
}
pub fn win() -> Window {
    web_sys::window().expect("browser window")
}
pub fn doc() -> Document {
    win().document().expect("browser document")
}
pub fn el(id: &str) -> Result<Element> {
    doc()
        .get_element_by_id(id)
        .ok_or_else(|| anyhow!("Missing field {id}"))
}
pub fn input(id: &str) -> Result<HtmlInputElement> {
    el(id)?
        .dyn_into()
        .map_err(|_| anyhow!("Invalid input {id}"))
}
pub fn val(id: &str) -> String {
    el(id)
        .ok()
        .and_then(|e| js_sys::Reflect::get(&e, &"value".into()).ok()?.as_string())
        .unwrap_or_default()
}
pub fn checked(id: &str) -> bool {
    input(id).map(|i| i.checked()).unwrap_or(false)
}
pub fn file_list(id: &str) -> Result<Vec<File>> {
    let l = input(id)?
        .files()
        .ok_or_else(|| anyhow!("No file selected"))?;
    Ok((0..l.length()).filter_map(|i| l.get(i)).collect())
}
pub async fn bytes(p: js_sys::Promise) -> Result<Vec<u8>> {
    Ok(Uint8Array::new(&JsFuture::from(p).await.map_err(js)?).to_vec())
}
pub fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
pub fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
pub fn includes(v: &Value, s: &str) -> bool {
    list(v).iter().any(|x| x == s)
}
pub fn when(value: &Value) -> String {
    let Some(iso) = value.as_str().filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let date = js_sys::Date::new(&iso.into());
    if !date.get_time().is_finite() {
        return iso.to_owned();
    }
    let locale = win().navigator().language().unwrap_or_else(|| "en".into());
    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&options, &"timeStyle".into(), &"short".into());
    if date.to_date_string() != js_sys::Date::new_0().to_date_string() {
        let _ = js_sys::Reflect::set(&options, &"dateStyle".into(), &"short".into());
    }
    date.to_locale_string(&locale, &options).into()
}
pub fn encoded(v: &str) -> String {
    js_sys::encode_uri_component(v)
        .as_string()
        .unwrap_or_default()
}
pub fn query() -> Value {
    let q = win().location().search().unwrap_or_default();
    Value::Object(
        url::form_urlencoded::parse(q.trim_start_matches('?').as_bytes())
            .map(|(k, v)| (k.into_owned(), json!(v)))
            .collect(),
    )
}
pub fn go(path: &str) -> Result<()> {
    win().location().assign(path).map_err(js)
}
pub fn reload() -> Result<()> {
    win().location().reload().map_err(js)
}
pub fn next_path() -> String {
    let q = query();
    let n = s(&q["next"]);
    if n.starts_with('/')
        && !n.starts_with("//")
        && !n.contains('\\')
        && !n.chars().any(char::is_control)
    {
        n.into()
    } else {
        "/".into()
    }
}
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    detail: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::error::Error for ApiError {}

pub async fn request(
    method: &str,
    path: &str,
    body: Option<JsValue>,
    mime: &str,
) -> Result<Response> {
    let init = RequestInit::new();
    init.set_method(method);
    if let Some(b) = body {
        init.set_body(&b);
        let h = web_sys::Headers::new().map_err(js)?;
        h.set("content-type", mime).map_err(js)?;
        init.set_headers(&h);
    }
    let res: Response = JsFuture::from(win().fetch_with_str_and_init(path, &init))
        .await
        .map_err(js)?
        .dyn_into()
        .map_err(js)?;
    if !res.ok() {
        let status = res.status();
        let text = JsFuture::from(res.text().map_err(js)?)
            .await
            .map_err(js)?
            .as_string()
            .unwrap_or_default();
        let error: Value = serde_json::from_str(&text).unwrap_or_default();
        let detail = error["detail"]
            .as_str()
            .or(error["error"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Request failed (HTTP {status})"));
        return Err(ApiError { status, detail }.into());
    }
    Ok(res)
}
pub async fn read_json(r: Response) -> Result<Value> {
    let text = JsFuture::from(r.text().map_err(js)?)
        .await
        .map_err(js)?
        .as_string()
        .unwrap_or_default();
    Ok(serde_json::from_str(&text)?)
}
pub async fn api(method: &str, path: &str, body: Option<Value>) -> Result<Value> {
    read_json(
        request(
            method,
            path,
            body.map(|b| b.to_string().into()),
            "application/json",
        )
        .await?,
    )
    .await
}
pub async fn get(path: &str) -> Result<Value> {
    api("GET", path, None).await
}
pub async fn post(path: &str, body: Value) -> Result<Value> {
    api("POST", path, Some(body)).await
}

pub fn keys(me: &Value) -> Vec<Value> {
    let name = format!("am.keys:{}", s(&me["actor"]));
    win()
        .local_storage()
        .ok()
        .flatten()
        .and_then(|st| st.get_item(&name).ok().flatten())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
pub fn save_key(me: &Value, k: &Value) -> Result<()> {
    let mut ks = keys(me);
    ks.retain(|x| x["keyId"] != k["keyId"]);
    ks.push(k.clone());
    let store = win()
        .local_storage()
        .map_err(js)?
        .ok_or_else(|| anyhow!("Browser storage unavailable"))?;
    store
        .set_item(
            &format!("am.keys:{}", s(&me["actor"])),
            &serde_json::to_string(&ks)?,
        )
        .map_err(js)
}
pub fn current_key(me: &Value) -> Option<Value> {
    let current = list(&me["encKeys"]).last()?;
    keys(me)
        .into_iter()
        .find(|k| k["keyId"] == current["keyId"] && k["publicKey"] == current["publicKey"])
}
pub fn download(name: &str, bytes: &[u8], mime: &str) -> Result<()> {
    let opts = BlobPropertyBag::new();
    opts.set_type(mime);
    let parts = Array::new();
    parts.push(&Uint8Array::from(bytes));
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(js)?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(js)?;
    let a: HtmlAnchorElement = doc()
        .create_element("a")
        .map_err(js)?
        .dyn_into()
        .map_err(|_| anyhow!("download unavailable"))?;
    a.set_href(&url);
    a.set_download(name);
    doc().body().unwrap().append_child(&a).map_err(js)?;
    a.click();
    a.remove();
    // The browser consumes the object URL asynchronously after the click.
    let cleanup = wasm_bindgen::closure::Closure::once_into_js(move || {
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    win()
        .set_timeout_with_callback_and_timeout_and_arguments_0(cleanup.unchecked_ref(), 1000)
        .map_err(js)?;
    Ok(())
}
pub fn confirm(prompt: &str) -> bool {
    win().confirm_with_message(prompt).unwrap_or(false)
}
