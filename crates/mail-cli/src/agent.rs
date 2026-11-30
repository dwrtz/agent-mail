use crate::{
    files::{read_attachment, write_attachment, Files},
    remote::Remote,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use mail_core::{
    check_key_file, content_digest, decrypt_activity, decrypt_file, encrypt_file, field,
    seal_payloads, short_actor, view_activity,
};
use serde_json::{json, Value};
use std::{
    env, fs,
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub struct Agent {
    pub remote: Arc<Remote>,
    keys: Vec<Value>,
    name: Option<String>,
}
fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}
fn inline(s: &str) -> bool {
    s.trim_start().starts_with(['[', '{'])
}
fn load(s: &str) -> Result<Value> {
    if inline(s) {
        Ok(serde_json::from_str(s)?)
    } else {
        Ok(serde_json::from_slice(&fs::read(s.trim())?)?)
    }
}
pub fn array(v: &Value) -> Result<&Vec<Value>> {
    v.as_array().context("expected array")
}
fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}
impl Agent {
    pub fn from_env() -> Result<Self> {
        let (base, token, keys, name) = if let Some(v) = setting("AGENT_MAIL_CONFIG") {
            let f = load(&v).context("AGENT_MAIL_CONFIG")?;
            ensure!(
                f["type"] == "agent-mail-agent",
                "AGENT_MAIL_CONFIG is not an agent file"
            );
            (
                field(&f, "url")?.to_owned(),
                field(&f, "token")?.to_owned(),
                array(&f["keys"])?.clone(),
                f["name"].as_str().map(str::to_owned),
            )
        } else {
            let mut keys = Vec::new();
            if let Some(k) = setting("AGENT_MAIL_KEY") {
                if inline(&k) {
                    let val = load(&k)?;
                    if let Some(a) = val.as_array() {
                        keys = a.clone()
                    } else {
                        keys.push(val)
                    }
                } else {
                    for f in k.split(',').filter(|s| !s.trim().is_empty()) {
                        keys.push(load(f).context("AGENT_MAIL_KEY")?)
                    }
                }
            }
            let required =
                || anyhow!("set AGENT_MAIL_CONFIG, or AGENT_MAIL_URL and AGENT_MAIL_TOKEN");
            (
                setting("AGENT_MAIL_URL").ok_or_else(required)?,
                setting("AGENT_MAIL_TOKEN").ok_or_else(required)?,
                keys,
                None,
            )
        };
        for key in &keys {
            check_key_file(key)?
        }
        Ok(Self {
            remote: Remote::new(base, token)?,
            keys,
            name: setting("AGENT_MAIL_NAME").or(name),
        })
    }
    fn decrypted(&self, act: &Value) -> Value {
        decrypt_activity(&self.keys, act).unwrap_or_else(|e| json!({"error":e.to_string()}))
    }
    fn view(&self, m: &Value) -> Value {
        let mut extra = json!({});
        for k in ["direction", "cursor", "gapBefore"] {
            if let Some(v) = m
                .get(k)
                .filter(|x| !(x.is_null() || k == "gapBefore" && **x == 0))
            {
                extra[k] = v.clone()
            }
        }
        view_activity(&self.keys, &m["activity"], &extra)
    }
    pub fn read_raw(&self, requests: bool, args: Value) -> Result<Value> {
        let mut r = self
            .remote
            .tool(if requests { "list_requests" } else { "pull" }, args)?;
        for item in r["items"].as_array_mut().context("missing items")? {
            if item["kind"] == "message" || item["activity"]["type"] == "Create" {
                item["decrypted"] = self.decrypted(&item["activity"])
            }
        }
        Ok(r)
    }
    pub fn send(&self, target: Value, msg: &Value, dir: Option<&Path>) -> Result<Value> {
        if let Some(key) = target.get("replyKey") {
            ensure!(
                target["replyTo"].is_string()
                    && key.as_str().is_some_and(|s| (1..=128).contains(&s.len())
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))),
                "replyKey must use 1–128 URL-safe characters with an incoming Note ID"
            );
        }
        let prepared = self.remote.tool("prepare_message", target.clone())?;
        if let Some(k) = target.get("replyKey") {
            ensure!(
                prepared.get("replyKey") == Some(k),
                "the instance did not acknowledge the requested replyKey"
            )
        }
        if let Some(outcome) = prepared.get("outcome") {
            ensure!(
                target.get("replyKey").is_some() && outcome.is_object(),
                "unexpected reply outcome"
            );
            return Ok(outcome.clone());
        }
        let paths = msg
            .get("attach")
            .map(array)
            .transpose()?
            .into_iter()
            .flatten();
        let mut sealed_files = Vec::new();
        let mut refs = Vec::new();
        let mut files = None;
        for p in paths {
            if files.is_none() {
                files = dir.map(Files::confined).transpose()?;
            }
            let path = Path::new(p.as_str().context("attachment path must be a string")?);
            let bytes = read_attachment(path, files.as_ref())?;
            let encrypted = encrypt_file(&bytes)?;
            let stored_size = encrypted.stored.len();
            let up: Value = self
                .remote
                .post("/api/attachments")
                .header("content-type", "application/octet-stream")
                .body(encrypted.stored)
                .send()?
                .error_for_status()?
                .json()?;
            ensure!(
                up["digest"] == encrypted.digest && up["size"].as_u64() == Some(stored_size as u64),
                "upload returned unexpected ciphertext size or digest"
            );
            sealed_files.push(json!({"url":field(&up,"url")?,"name":path.file_name().context("missing file name")?.to_string_lossy(),"size":bytes.len(),"mediaType":"application/octet-stream","key":encrypted.key,"iv":encrypted.iv}));
            refs.push(up);
        }
        let mut payload = json!({"v":1,"summary":msg["subject"].as_str().map(str::trim).filter(|s|!s.is_empty()),"content":field(msg,"text")?,"attachments":sealed_files});
        if let Some(n) = &self.name {
            payload["agent"] = json!({"name":n.chars().take(80).collect::<String>()})
        }
        let mut body = seal_payloads(&prepared, &payload)?;
        body["attachments"] = json!(refs);
        if msg["sensitive"] == true {
            body["sensitive"] = json!(true)
        }
        for i in 0..3 {
            match self.remote.tool("send_message", body.clone()) {
                Ok(r) => return Ok(r),
                Err(e) => {
                    let m = e.to_string();
                    let transient = e.downcast_ref::<reqwest::Error>().is_some_and(|e| {
                        e.is_connect() || e.is_timeout() || e.is_body() || e.is_request()
                    }) || m.starts_with("MCP tools/call: 5")
                        || m.contains("send_in_progress");
                    if i == 2 || !transient {
                        return Err(e);
                    }
                    thread::sleep(Duration::from_millis(600 * (i + 1)))
                }
            }
        }
        unreachable!()
    }
    pub fn fetch_attachment(&self, r: &Value, key: &Value) -> Result<Vec<u8>> {
        let size = r["size"]
            .as_u64()
            .filter(|n| *n <= 25 * 1024 * 1024)
            .context("invalid attachment size")?;
        let stored = if size <= 5 * 1024 * 1024 {
            let v = self.remote.tool("fetch_attachment", r.clone())?;
            STANDARD.decode(field(&v, "base64")?)?
        } else {
            use std::io::Read;
            let mut bytes = Vec::new();
            self.remote
                .post("/api/attachments/fetch")
                .json(r)
                .send()?
                .error_for_status()?
                .take(size + 1)
                .read_to_end(&mut bytes)?;
            bytes
        };
        ensure!(
            size == stored.len() as u64 && r["digest"] == content_digest(&stored),
            "attachment size or digest does not match"
        );
        decrypt_file(&stored, field(key, "key")?, field(key, "iv")?)
    }
    fn save(&self, args: &Value, dir: Option<&Path>) -> Result<Value> {
        let path = Path::new(field(args, "path")?);
        let files = dir.map(Files::confined).transpose()?;
        if let Some(d) = &files {
            d.check(path)?
        }
        let m = self
            .remote
            .tool("get_message", json!({"noteId":field(args,"noteId")?}))?;
        let p = decrypt_activity(&self.keys, &m["activity"])?;
        let idx = args
            .get("index")
            .map(|v| v.as_u64().context("invalid attachment index"))
            .transpose()?
            .unwrap_or(0) as usize;
        let a = array(&p["attachments"])?
            .get(idx)
            .context("attachment index out of bounds")?;
        let r = array(&m["activity"]["object"]["attachment"])?
            .iter()
            .find(|x| x["url"] == a["url"])
            .context("attachment is not listed on the message")?;
        let plain = self.fetch_attachment(
            &json!({"url":r["url"],"size":r["am:size"],"digest":r["am:digest"]}),
            a,
        )?;
        write_attachment(path, &plain, files.as_ref())?;
        Ok(json!({"saved":path,"name":a["name"],"bytes":plain.len()}))
    }
    pub fn run(&self, name: &str, args: Value, dir: Option<&Path>) -> Result<Value> {
        let r = &self.remote;
        let limit = args["limit"].as_u64().unwrap_or(50);
        Ok(match name {
            "whoami" | "mark_read" => r.tool(name, args)?,
            "check_mail" => r.counts()?,
            "read_inbox" => {
                let p = r.tool("pull", json!({"since":0,"limit":limit}))?;
                json!({"messages":array(&p["items"])?.iter().map(|m|self.view(m)).collect::<Vec<_>>(),"more":p["more"],"nextCursor":p["nextCursor"]})
            }
            "ack" => {
                let mut op = json!({});
                if let Some(n) = args.get("upTo") {
                    op["upTo"] = n.clone()
                }
                if let Some(a) = args.get("cursors") {
                    op["ids"] = a.clone()
                }
                r.tool("ack", op)?
            }
            "list_threads" => {
                let p = r.tool("list_threads", json!({}))?;
                let mut threads = Vec::new();
                for t in array(&p["threads"])?.iter().take(limit as usize) {
                    threads.push(json!({"threadId":t["uri"],"updatedAt":t["updatedAt"],"members":array(&t["members"])?.iter().filter_map(Value::as_str).map(short_actor).collect::<Vec<_>>(),
                        "creator":short_actor(t["creator"].as_str().unwrap_or("")),"unread":t["unread"],"last":t.get("last").filter(|v|!v.is_null()).map(|m|self.view(m))}));
                }
                json!({"threads":threads})
            }
            "read_thread" => {
                let tid = field(&args, "threadId")?;
                let p = r.tool("thread_messages", json!({"threadId":tid,"limit":limit}))?;
                json!({"threadId":tid,"messages":array(&p["messages"])?.iter().map(|m|self.view(m)).collect::<Vec<_>>()})
            }
            "list_requests" => {
                let p = r.tool("list_requests", json!({}))?;
                json!({"requests":array(&p["items"])?.iter().map(|m|view_activity(&self.keys,&m["activity"],&Value::Null)).collect::<Vec<_>>()})
            }
            "save_attachment" => self.save(&args, dir)?,
            "send" | "reply" => {
                let target = if name == "reply" {
                    let mut t = json!({"replyTo":field(&args,"noteId")?});
                    if let Some(k) = args.get("replyKey") {
                        t["replyKey"] = k.clone()
                    }
                    t
                } else {
                    ensure!(
                        args.get("replyKey").is_none(),
                        "use replyKey with reply and its incoming Note ID"
                    );
                    match (args.get("threadId"), args.get("to")) {
                        (Some(t), None) => json!({"threadId":t}),
                        (None, Some(to)) => json!({"to":to}),
                        _ => bail!("give to or threadId"),
                    }
                };
                self.send(target, &args, dir)?
            }
            "approve_sender" | "block_sender" => r.tool(
                if name == "approve_sender" {
                    "approve"
                } else {
                    "block"
                },
                args,
            )?,
            "list_approvals" => r.tool(
                "list_approvals",
                json!({"status":if args["pendingOnly"]==true{"pending"}else{"recent"}}),
            )?,
            "wait_for_mail" => self.watch(
                true,
                Duration::from_secs(30),
                Some(Duration::from_secs(
                    args["timeoutSeconds"]
                        .as_u64()
                        .unwrap_or(300)
                        .clamp(1, 3600),
                )),
                |_| Ok(()),
            )?,
            _ => bail!("unknown tool: {name}"),
        })
    }
    pub fn watch(
        &self,
        once: bool,
        interval: Duration,
        timeout: Option<Duration>,
        mut on_mail: impl FnMut(&Value) -> Result<()>,
    ) -> Result<Value> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut last = json!({"unread":0,"latestCursor":0,"requests":0,"pendingApprovals":self.remote.counts()?["pendingApprovals"]});
        self.remote.listen();
        loop {
            let generation = self.remote.generation();
            let mut c = self.remote.counts()?;
            if number(&c, "unread") > 0
                && number(&c, "latestCursor") > number(&last, "latestCursor")
                || number(&c, "requests") > number(&last, "requests")
                || number(&c, "pendingApprovals") < number(&last, "pendingApprovals")
            {
                on_mail(&c)?;
                if once {
                    return Ok(c);
                }
            }
            let mut wait = interval;
            if let Some(end) = deadline {
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    c["timedOut"] = json!(true);
                    return Ok(c);
                }
                wait = wait.min(remaining)
            }
            last = c;
            self.remote.wait_after(generation, wait)
        }
    }
}
