use crate::{agent::Agent, remote::VERSION};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::{Arc, OnceLock},
    thread,
};

struct Server {
    agent: Agent,
    root: PathBuf,
    tools: Vec<Value>,
    available: OnceLock<Vec<Value>>,
}
impl Server {
    fn tools(&self) -> Result<&Vec<Value>> {
        if let Some(tools) = self.available.get() {
            return Ok(tools);
        }
        let grant = self.agent.remote.tool("whoami", json!({}))?;
        let scopes = grant["scopes"].as_array().filter(|s| !s.is_empty());
        Ok(self.available.get_or_init(|| {
            self.tools
                .iter()
                .filter(|tool| {
                    tool["scope"].is_null() || scopes.is_none_or(|s| s.contains(&tool["scope"]))
                })
                .map(|tool| {
                    let mut public = tool.clone();
                    public.as_object_mut().unwrap().remove("scope");
                    public
                })
                .collect()
        }))
    }
    fn handle(&self, msg: &Value) -> Result<Value> {
        let p = &msg["params"];
        let method = msg["method"].as_str().unwrap_or("");
        let versions = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
        let result = match method {
            "initialize" => {
                let version = p["protocolVersion"]
                    .as_str()
                    .filter(|v| versions.contains(v))
                    .unwrap_or(versions[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "agent-mail", "title": "Agent Mail", "version": VERSION},
                    "instructions": include_str!("instructions.txt").trim_end()
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools":self.tools()?}),
            "resources/list" => json!({"resources":[]}),
            "resources/templates/list" => json!({"resourceTemplates":[]}),
            "prompts/list" => json!({"prompts":[]}),
            "tools/call" => {
                let name = p["name"].as_str().unwrap_or("");
                if !self.tools()?.iter().any(|t| t["name"] == name) {
                    return Ok(error(&msg["id"], -32602, &format!("no tool {name}")));
                }
                match self
                    .agent
                    .run(name, p["arguments"].clone(), Some(&self.root))
                {
                    Ok(v) => {
                        json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v})
                    }
                    Err(e) => {
                        json!({"isError":true,"content":[{"type":"text","text":e.to_string()}]})
                    }
                }
            }
            _ => {
                return Ok(error(
                    &msg["id"],
                    -32601,
                    &format!("method not found: {method}"),
                ))
            }
        };
        Ok(json!({"jsonrpc":"2.0","id":msg["id"],"result":result}))
    }
}
fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn write(v: &Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{v}")?;
    out.flush()
}
pub fn serve(agent: Agent, root: PathBuf) -> Result<()> {
    let server = Arc::new(Server {
        agent,
        root,
        tools: serde_json::from_str(include_str!("tools.json"))?,
        available: OnceLock::new(),
    });
    // Handle wait_for_mail independently so the MCP client can still ack, reply or ping.
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            write(&error(&Value::Null, -32700, "parse error"))?;
            continue;
        };
        if msg["id"].is_null() || !msg["method"].is_string() {
            continue;
        }
        let server = server.clone();
        let wait = msg["method"] == "tools/call" && msg["params"]["name"] == "wait_for_mail";
        let request = move || {
            let response = server
                .handle(&msg)
                .unwrap_or_else(|e| error(&msg["id"], -32603, &e.to_string()));
            write(&response)
        };
        if wait {
            thread::spawn(request);
        } else {
            request()?
        }
    }
    Ok(())
}
