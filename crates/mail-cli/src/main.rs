mod agent;
mod files;
mod remote;
mod stdio;

use agent::Agent;
use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use std::{env, fs, path::PathBuf, process::Command, time::Duration};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

fn flag(args: &mut Vec<String>, name: &str) -> bool {
    if let Some(i) = args.iter().position(|a| a == name) {
        args.remove(i);
        true
    } else {
        false
    }
}
fn values(args: &mut Vec<String>, name: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    while let Some(i) = args.iter().position(|a| a == name) {
        ensure!(i + 1 < args.len(), "{name} requires a value");
        args.remove(i);
        out.push(args.remove(i))
    }
    Ok(out)
}
fn value(args: &mut Vec<String>, name: &str) -> Result<Option<String>> {
    let mut v = values(args, name)?;
    ensure!(v.len() <= 1, "give {name} only once");
    Ok(v.pop())
}
fn number(args: &mut Vec<String>, name: &str, default: u64) -> Result<u64> {
    Ok(value(args, name)?
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(default))
}
fn first<'a>(v: &'a [String], i: usize, name: &str) -> Result<&'a str> {
    v.get(i)
        .map(String::as_str)
        .with_context(|| format!("missing {name}"))
}
fn reply_key(args: &mut Vec<String>) -> Result<Option<String>> {
    let mut key = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--reply-key" || args[i].starts_with("--reply-key=") {
            ensure!(key.is_none(), "give --reply-key only once");
            let flag = args.remove(i);
            let val = if flag == "--reply-key" {
                ensure!(
                    args.get(i).is_some_and(|x| !matches!(
                        x.as_str(),
                        "--attach" | "--sensitive" | "--reply-key"
                    ) && !x.starts_with("--reply-key=")),
                    "--reply-key requires one key"
                );
                args.remove(i)
            } else {
                flag["--reply-key=".len()..].into()
            };
            ensure!(!val.is_empty(), "--reply-key requires one key");
            key = Some(val)
        } else {
            i += 1
        }
    }
    Ok(key)
}
fn run() -> Result<()> {
    let mut argv = env::args().skip(1);
    let cmd = argv.next().unwrap_or_default();
    let mut args: Vec<String> = argv.collect();
    if matches!(cmd.as_str(), "" | "help" | "-h" | "--help") {
        print!("{}", include_str!("usage.txt"));
        return Ok(());
    }
    if matches!(cmd.as_str(), "--version" | "-V") {
        println!("{}", remote::VERSION);
        return Ok(());
    }
    let agent = Agent::from_env()?;
    if cmd == "mcp" {
        return stdio::serve(
            agent,
            PathBuf::from(
                env::var_os("AGENT_MAIL_FILES")
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "agent-mail-files".into()),
            ),
        );
    }
    let output = match cmd.as_str() {
        "whoami" => agent.run("whoami", json!({}), None)?,
        "pull" => {
            let since = number(&mut args, "--since", 0)?;
            let limit = number(&mut args, "--limit", 50)?;
            agent.read_raw(false, json!({ "since": since, "limit": limit }))?
        }
        "requests" => agent.read_raw(true, json!({}))?,
        "ack" => {
            let cursor = first(&args, 0, "cursor")?.parse::<u64>()?;
            agent.run("ack", json!({ "upTo": cursor }), None)?
        }
        "threads" => agent.run("list_threads", json!({}), None)?,
        "thread" => {
            let limit = number(&mut args, "--limit", 50)?;
            let id = first(&args, 0, "thread ID")?;
            agent.run(
                "read_thread",
                json!({ "threadId": id, "limit": limit }),
                None,
            )?
        }
        "send" | "reply" => {
            let key = reply_key(&mut args)?;
            let mut message = if cmd == "send" {
                ensure!(
                    key.is_none(),
                    "use --reply-key with reply and its incoming Note ID"
                );
                let to = value(&mut args, "--to")?.context("--to is required")?;
                let addresses: Vec<_> = to
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                let subject = value(&mut args, "--subject")?;
                json!({ "to": addresses, "subject": subject })
            } else {
                ensure!(!args.is_empty(), "missing note ID");
                let mut message = json!({ "noteId": args.remove(0) });
                if let Some(key) = key {
                    message["replyKey"] = json!(key);
                }
                message
            };
            message["attach"] = json!(values(&mut args, "--attach")?);
            message["sensitive"] = json!(flag(&mut args, "--sensitive"));
            message["text"] = json!(args.join(" "));
            agent.run(&cmd, message, None)?
        }
        "approve" | "block" => agent
            .remote
            .tool(&cmd, json!({ "actor": first(&args, 0, "actor")? }))?,
        "members" => {
            let add = values(&mut args, "--add")?;
            let remove = values(&mut args, "--remove")?;
            let thread_id = first(&args, 0, "thread ID")?;
            agent.remote.tool(
                "change_members",
                json!({ "threadId": thread_id, "add": add, "remove": remove }),
            )?
        }
        "approvals" => {
            let pending = flag(&mut args, "--pending");
            agent.run("list_approvals", json!({ "pendingOnly": pending }), None)?
        }
        "read" => agent.run("mark_read", json!({ "noteIds": args }), None)?,
        "save" => {
            let id = first(&args, 0, "note ID")?;
            let index = first(&args, 1, "index")?.parse::<u64>()?;
            let path = first(&args, 2, "path")?;
            agent.run(
                "save_attachment",
                json!({ "noteId": id, "index": index, "path": path }),
                None,
            )?
        }
        "attachment" => {
            ensure!(
                args.len() == 6,
                "attachment requires URL SIZE DIGEST KEY IV PATH"
            );
            let reference =
                json!({ "url": args[0], "size": args[1].parse::<u64>()?, "digest": args[2] });
            let keys = json!({ "key": args[3], "iv": args[4] });
            let bytes = agent.fetch_attachment(&reference, &keys)?;
            fs::write(&args[5], &bytes)?;
            println!("wrote {} bytes to {}", bytes.len(), args[5]);
            return Ok(());
        }
        "watch" => {
            let exec = value(&mut args, "--exec")?;
            let once = flag(&mut args, "--once");
            let interval = Duration::from_secs(number(&mut args, "--interval", 60)?.max(5));
            agent.watch(once, interval, None, |counts| {
                if let Some(cmd) = &exec {
                    #[cfg(windows)]
                    let (shell, flag) = ("cmd", "/C");
                    #[cfg(not(windows))]
                    let (shell, flag) = ("sh", "-c");
                    let result = Command::new(shell)
                        .args([flag, cmd])
                        .env("AGENT_MAIL_UNREAD", counts["unread"].to_string())
                        .env("AGENT_MAIL_REQUESTS", counts["requests"].to_string())
                        .status();
                    if let Err(error) = result {
                        eprintln!("watch: {error}");
                    }
                } else {
                    let mut line = counts.clone();
                    line["at"] = json!(OffsetDateTime::now_utc().format(&Rfc3339)?);
                    println!("{line}");
                }
                Ok(())
            })?;
            return Ok(());
        }
        _ => bail!("unknown command {cmd}\n{}", include_str!("usage.txt")),
    };
    if matches!(
        cmd.as_str(),
        "whoami" | "pull" | "threads" | "thread" | "requests" | "approvals"
    ) {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{output}");
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("agent-mail: {e:#}");
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use super::reply_key;
    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn takes_one_reply_key_without_consuming_note_or_message() {
        let mut argv = args(&["note", "--reply-key", "--valid-key", "message"]);
        assert_eq!(
            reply_key(&mut argv).unwrap().as_deref(),
            Some("--valid-key")
        );
        assert_eq!(argv, args(&["note", "message"]));
        for invalid in [
            args(&["--reply-key"]),
            args(&["--reply-key", "--sensitive"]),
            args(&["--reply-key=a", "--reply-key", "b"]),
            args(&["--reply-key="]),
        ] {
            assert!(reply_key(&mut invalid.clone()).is_err())
        }
    }
}
