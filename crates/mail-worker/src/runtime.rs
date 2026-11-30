use anyhow::{anyhow, Result};
use chrono::{DateTime, SecondsFormat};
use serde_json::{json, Value};
use std::{fmt, future::Future, rc::Rc};
use wasm_bindgen::JsValue;
use worker::{
    Context, D1Database, D1PreparedStatement, D1Result, Env, Fetch, Request, Response,
    ScheduleContext,
};

#[derive(Clone)]
pub struct App {
    pub env: Env,
    pub origin: String,
    context: EventContext,
}
#[derive(Clone)]
enum EventContext {
    Request(Rc<Context>),
    Schedule(ScheduleContext),
}

impl App {
    pub fn new(env: Env, ctx: Context) -> Result<Self> {
        Self::with_context(env, EventContext::Request(Rc::new(ctx)))
    }
    pub fn scheduled(env: Env, ctx: ScheduleContext) -> Result<Self> {
        Self::with_context(env, EventContext::Schedule(ctx))
    }
    fn with_context(env: Env, context: EventContext) -> Result<Self> {
        let site = env.var("SITE_URL")?.to_string();
        let origin = url::Url::parse(&site)?.origin().ascii_serialization();
        Ok(Self {
            env,
            origin,
            context,
        })
    }
    pub fn var(&self, name: &str) -> String {
        self.env
            .var(name)
            .map(|v| v.to_string())
            .unwrap_or_default()
    }
    pub fn host(&self) -> String {
        self.origin
            .split_once("://")
            .map(|(_, host)| host)
            .unwrap_or_default()
            .to_owned()
    }
    pub fn actor(&self, handle: &str) -> String {
        format!("{}/users/{}", self.origin, handle)
    }
    pub fn defer(&self, task: impl Future<Output = ()> + 'static) {
        match &self.context {
            EventContext::Request(ctx) => ctx.wait_until(task),
            EventContext::Schedule(ctx) => ctx.wait_until(task),
        }
    }
    pub async fn fetch(&self, req: Request) -> Result<Response> {
        if req.url()?.origin().ascii_serialization() == self.origin {
            return Box::pin(crate::respond(self, req)).await;
        }
        let signal = web_sys::AbortSignal::timeout_with_u32(10_000).into();
        Ok(Fetch::Request(req).send_with_signal(&signal).await?)
    }
    pub async fn first(&self, sql: &str, params: Value) -> Result<Value> {
        let db = self.env.d1("DB")?;
        Ok(prepare(&db, sql, params)?
            .first(None)
            .await?
            .unwrap_or(Value::Null))
    }
    pub async fn all(&self, sql: &str, params: Value) -> Result<Vec<Value>> {
        let db = self.env.d1("DB")?;
        Ok(prepare(&db, sql, params)?.all().await?.results()?)
    }
    pub async fn run(&self, sql: &str, params: Value) -> Result<Value> {
        let db = self.env.d1("DB")?;
        // D1's all() also returns rows from INSERT ... RETURNING.
        result(prepare(&db, sql, params)?.all().await?)
    }
    pub async fn batch(&self, stmts: Vec<(String, Value)>) -> Result<Vec<Value>> {
        let db = self.env.d1("DB")?;
        let prepared = stmts
            .into_iter()
            .map(|(sql, p)| prepare(&db, &sql, p))
            .collect::<Result<_>>()?;
        db.batch(prepared).await?.into_iter().map(result).collect()
    }
}
fn prepare(db: &D1Database, sql: &str, params: Value) -> Result<D1PreparedStatement> {
    let values = params
        .as_array()
        .ok_or_else(|| anyhow!("D1 parameters must be an array"))?;
    let mut args = Vec::with_capacity(values.len());
    for v in values {
        args.push(match v {
            Value::Null => JsValue::NULL,
            Value::String(s) => JsValue::from_str(s),
            Value::Number(n) => {
                JsValue::from_f64(n.as_f64().ok_or_else(|| anyhow!("invalid number"))?)
            }
            Value::Bool(b) => JsValue::from_f64(u8::from(*b) as f64),
            _ => anyhow::bail!("unsupported SQL parameter"),
        })
    }
    let stmt = db.prepare(sql);
    Ok(if args.is_empty() {
        stmt
    } else {
        stmt.bind(&args)?
    })
}
fn result(r: D1Result) -> Result<Value> {
    anyhow::ensure!(
        r.success(),
        "{}",
        r.error().unwrap_or_else(|| "D1 query failed".into())
    );
    let m = r
        .meta()?
        .map(|m| (m.changes.unwrap_or(0), m.last_row_id.unwrap_or(0)))
        .unwrap_or_default();
    Ok(json!({"results": r.results::<Value>()?, "meta": {"changes":m.0,"last_row_id":m.1}}))
}
#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub code: String,
    pub detail: String,
    pub headers: Vec<(String, String)>,
}
impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::error::Error for HttpError {}
pub fn err(status: u16, code: &str, detail: &str) -> anyhow::Error {
    HttpError {
        status,
        code: code.into(),
        detail: detail.into(),
        headers: vec![],
    }
    .into()
}
pub fn err_with(status: u16, code: &str, detail: &str, name: &str, value: &str) -> anyhow::Error {
    HttpError {
        status,
        code: code.into(),
        detail: detail.into(),
        headers: vec![(name.into(), value.into())],
    }
    .into()
}
pub fn error_code(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<HttpError>().map(|e| e.code.as_str())
}
pub fn iso_in(seconds: i64) -> String {
    let ms = (js_sys::Date::now() as i64).saturating_add(seconds.saturating_mul(1000));
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub fn now() -> String {
    iso_in(0)
}
pub fn json(value: &Value, status: u16) -> Result<Response> {
    Ok(Response::from_json(value)?.with_status(status))
}
