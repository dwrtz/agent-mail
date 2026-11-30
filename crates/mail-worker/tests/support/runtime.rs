//! Native D1 adapter. Each dispatched D1 operation yields, and a batch takes one SQLite transaction.
use anyhow::{anyhow, bail, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{
    params_from_iter,
    types::{Value as SqlValue, ValueRef},
    Connection,
};
use serde_json::{json, Value};
use std::{cell::RefCell, future::Future, path::Path, rc::Rc};
use worker::{Request, Response};
pub const MIGRATIONS: [&str; 4] = [
    include_str!("../../../../migrations/0001_init.sql"),
    include_str!("../../../../migrations/0002_agents.sql"),
    include_str!("../../../../migrations/0003_membership.sql"),
    include_str!("../../../../migrations/0004_reply_receipts.sql"),
];
#[derive(Clone)]
pub struct Env;
pub struct Queue;
impl Env {
    pub fn queue(&self, _: &str) -> Result<Queue> {
        Ok(Queue)
    }
    pub fn bucket(&self, _: &str) -> Result<worker::Bucket> {
        bail!("R2 unavailable in database test")
    }
}
impl Queue {
    pub async fn send<T>(&self, _: T) -> Result<()> {
        Ok(())
    }
}
type BeforeBatch = Option<(&'static str, Box<dyn FnOnce(&Connection) -> Result<()>>)>;
#[derive(Clone)]
pub struct App {
    pub origin: String,
    pub env: Env,
    db: Rc<RefCell<Connection>>,
    before: Rc<RefCell<BeforeBatch>>,
}
impl App {
    pub fn open(path: Option<&Path>, migrations: &[&str]) -> Result<Self> {
        let db = match path {
            Some(p) => Connection::open(p)?,
            None => Connection::open_in_memory()?,
        };
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        for sql in migrations {
            db.execute_batch(sql)?;
        }
        Ok(Self {
            origin: "https://b.example".into(),
            env: Env,
            db: Rc::new(RefCell::new(db)),
            before: Default::default(),
        })
    }
    pub fn exec(&self, sql: &str) -> Result<()> {
        Ok(self.db.borrow().execute_batch(sql)?)
    }
    pub fn before_batch(
        &self,
        needle: &'static str,
        hook: impl FnOnce(&Connection) -> Result<()> + 'static,
    ) {
        *self.before.borrow_mut() = Some((needle, Box::new(hook)));
    }
    pub fn actor(&self, handle: &str) -> String {
        format!("{}/users/{handle}", self.origin)
    }
    pub fn host(&self) -> String {
        "b.example".into()
    }
    pub fn var(&self, _: &str) -> String {
        String::new()
    }
    pub fn defer(&self, _: impl Future<Output = ()> + 'static) {}
    pub async fn fetch(&self, _: Request) -> Result<Response> {
        bail!("unexpected fetch")
    }
    pub async fn run(&self, sql: &str, params: Value) -> Result<Value> {
        tokio::task::yield_now().await;
        execute(&self.db.borrow(), sql, &params)
    }
    pub async fn first(&self, sql: &str, p: Value) -> Result<Value> {
        Ok(self.run(sql, p).await?["results"][0].clone())
    }
    pub async fn all(&self, sql: &str, p: Value) -> Result<Vec<Value>> {
        Ok(self.run(sql, p).await?["results"]
            .as_array()
            .unwrap()
            .clone())
    }
    pub async fn batch(&self, items: Vec<(String, Value)>) -> Result<Vec<Value>> {
        tokio::task::yield_now().await;
        let mut db = self.db.borrow_mut();
        let mut hook = self.before.borrow_mut();
        if hook
            .as_ref()
            .is_some_and(|(needle, _)| items.iter().any(|(sql, _)| sql.contains(needle)))
        {
            let (_, run) = hook.take().unwrap();
            run(&db)?;
        }
        let tx = db.transaction()?;
        let output = items
            .into_iter()
            .map(|(sql, p)| execute(&tx, &sql, &p))
            .collect::<Result<_>>()?;
        tx.commit()?;
        Ok(output)
    }
}
fn execute(db: &Connection, sql: &str, params: &Value) -> Result<Value> {
    let values = params
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            Ok(match v {
                Value::Null => SqlValue::Null,
                Value::String(s) => SqlValue::Text(s.clone()),
                Value::Bool(b) => SqlValue::Integer(*b as i64),
                Value::Number(n) => {
                    if let Some(n) = n.as_i64() {
                        SqlValue::Integer(n)
                    } else {
                        SqlValue::Real(n.as_f64().unwrap())
                    }
                }
                _ => bail!("unexpected D1 parameter"),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut stmt = db.prepare(sql)?;
    let cols = stmt
        .column_names()
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut results = vec![];
    while let Some(row) = rows.next()? {
        let mut value = json!({});
        for (i, col) in cols.iter().enumerate() {
            value[col] = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Text(s) => json!(std::str::from_utf8(s)?),
                ValueRef::Blob(_) => bail!("unexpected SQL blob"),
            }
        }
        results.push(value);
    }
    Ok(
        json!({"results":results,"meta":{"changes":db.changes(),"last_row_id":db.last_insert_rowid()}}),
    )
}
#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub code: String,
    pub detail: String,
}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::error::Error for HttpError {}
pub fn err(status: u16, code: &str, detail: &str) -> anyhow::Error {
    anyhow!(HttpError {
        status,
        code: code.into(),
        detail: detail.into()
    })
}
pub fn error_code(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<HttpError>().map(|e| e.code.as_str())
}
pub fn err_with(status: u16, code: &str, detail: &str, _: &str, _: &str) -> anyhow::Error {
    err(status, code, detail)
}
pub fn now() -> String {
    iso_in(0)
}
pub fn iso_in(seconds: i64) -> String {
    (Utc::now() + chrono::Duration::seconds(seconds)).to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub fn json(v: &Value, status: u16) -> Result<Response> {
    Ok(Response::from_json(v)?.with_status(status))
}
