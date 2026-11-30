use anyhow::{anyhow, bail, ensure, Context, Result};
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    redirect::Policy,
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex, Once,
    },
    thread,
    time::Duration,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub struct Remote {
    pub base: String,
    token: String,
    client: Client,
    next: AtomicU64,
    session: Mutex<Option<String>>,
    connect: Mutex<()>,
    stream: Once,
    changes: (Mutex<u64>, Condvar),
}
impl Remote {
    pub fn new(base: String, token: String) -> Result<Arc<Self>> {
        let url = reqwest::Url::parse(&base)?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "invalid instance URL"
        );
        Ok(Arc::new(Self {
            base: base.trim_end_matches('/').into(),
            token,
            client: Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            session: Mutex::new(None),
            connect: Mutex::new(()),
            next: AtomicU64::new(1),
            stream: Once::new(),
            changes: (Mutex::new(0), Condvar::new()),
        }))
    }
    pub fn post(&self, path: &str) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(60))
    }
    fn request(&self, method: &str, params: Value, id: Option<u64>) -> Result<Response> {
        let mut msg = json!({"jsonrpc":"2.0","method":method,"params":params});
        if let Some(id) = id {
            msg["id"] = json!(id)
        }
        let mut req = self
            .post("/mcp")
            .header("Accept", "application/json, text/event-stream");
        if let Some(s) = self.session.lock().unwrap().clone() {
            req = req.header("mcp-session-id", s)
        }
        Ok(req.json(&msg).send()?)
    }
    fn call(&self, method: &str, params: Value) -> Result<(u16, Value)> {
        let res = self.request(
            method,
            params,
            Some(self.next.fetch_add(1, Ordering::Relaxed)),
        )?;
        let status = res.status().as_u16();
        if method == "initialize" && res.status().is_success() {
            *self.session.lock().unwrap() = Some(
                res.headers()
                    .get("mcp-session-id")
                    .context("server did not issue an MCP session")?
                    .to_str()?
                    .into(),
            );
        }
        Ok((status, res.json().unwrap_or(Value::Null)))
    }
    fn result(method: &str, status: u16, v: Value) -> Result<Value> {
        if !(200..300).contains(&status) || v.get("error").is_some() {
            bail!("MCP {method}: {status} {}", v.get("error").unwrap_or(&v))
        }
        v.get("result").cloned().context("missing MCP result")
    }
    pub fn init(&self) -> Result<()> {
        let _guard = self.connect.lock().unwrap();
        if self.session.lock().unwrap().is_some() {
            return Ok(());
        }
        let (status,v)=self.call("initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"agent-mail-cli","version":VERSION}}))?;
        Self::result("initialize", status, v)?;
        let res = self
            .request("notifications/initialized", json!({}), None)?
            .error_for_status();
        if let Err(e) = res {
            *self.session.lock().unwrap() = None;
            return Err(e.into());
        }
        Ok(())
    }
    pub fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.init()?;
        let sid = self.session.lock().unwrap().clone();
        let (mut status, mut data) = self.call(method, params.clone())?;
        if status == 404 && data["error"]["code"] == -32001 {
            {
                let mut s = self.session.lock().unwrap();
                if *s == sid {
                    *s = None
                }
            }
            self.init()?;
            (status, data) = self.call(method, params)?;
        }
        Self::result(method, status, data)
    }
    pub fn tool(&self, name: &str, args: Value) -> Result<Value> {
        let v = self.rpc("tools/call", json!({"name":name,"arguments":args}))?;
        if v["isError"] == true {
            return Err(anyhow!(
                "{name}: {}",
                v["content"][0]["text"].as_str().unwrap_or("tool failed")
            ));
        }
        match v.get("structuredContent") {
            Some(r) => Ok(r.clone()),
            None => Ok(serde_json::from_str(
                v["content"][0]["text"]
                    .as_str()
                    .context("missing tool result")?,
            )?),
        }
    }
    pub fn counts(&self) -> Result<Value> {
        let result = self.rpc("resources/read", json!({"uri":"inbox://unread"}))?;
        Ok(serde_json::from_str(
            result["contents"][0]["text"]
                .as_str()
                .context("missing unread resource")?,
        )?)
    }
    pub fn generation(&self) -> u64 {
        *self.changes.0.lock().unwrap()
    }
    pub fn wait_after(&self, generation: u64, duration: Duration) {
        let _guard = self
            .changes
            .1
            .wait_timeout_while(self.changes.0.lock().unwrap(), duration, |g| {
                *g == generation
            })
            .unwrap();
    }
    fn notify(&self) {
        *self.changes.0.lock().unwrap() += 1;
        self.changes.1.notify_all()
    }
    pub fn listen(self: &Arc<Self>) {
        self.stream.call_once(|| {
            let weak = Arc::downgrade(self);
            thread::spawn(move || {
                while let Some(remote) = weak.upgrade() {
                    let _ = remote.stream_once();
                    thread::sleep(Duration::from_secs(1));
                    remote.notify();
                }
            });
        });
    }
    fn stream_once(&self) -> Result<()> {
        self.rpc("resources/subscribe", json!({"uri":"inbox://unread"}))?;
        let session = self
            .session
            .lock()
            .unwrap()
            .clone()
            .context("missing MCP session")?;
        let resp = self
            .client
            .get(format!("{}/mcp", self.base))
            .bearer_auth(&self.token)
            .header("accept", "text/event-stream")
            .header("mcp-session-id", session)
            .send()?
            .error_for_status()?;
        // Count again once the stream is established in case mail arrived during connection.
        self.notify();
        let mut data = String::new();
        for line in BufReader::new(resp).lines() {
            let line = line?;
            if line.is_empty() {
                if serde_json::from_str::<Value>(&data)
                    .is_ok_and(|v| v["method"] == "notifications/resources/updated")
                {
                    self.notify()
                }
                data.clear();
            } else if let Some(part) = line.strip_prefix("data:") {
                data.push_str(part.trim_start());
                data.push('\n')
            }
            if data.len() > 64 * 1024 {
                bail!("oversized event")
            }
        }
        Ok(())
    }
}
