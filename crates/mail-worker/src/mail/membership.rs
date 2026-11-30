use crate::runtime::App;
use anyhow::Result;
use serde_json::{json, Value};

pub type Statement = (String, Value);

pub fn guard(condition: &str, parameters: Value) -> Statement {
    (format!("INSERT INTO membership_preconditions (matched) SELECT 0 WHERE ({condition}) IS NOT TRUE"), parameters)
}

pub fn conflict(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.to_string()
            .contains("CHECK constraint failed: membership_changed")
    })
}

pub use mail_core::thread_creator as creator;

pub async fn get_thread(app: &App, user: i64, uri: &str) -> Result<Option<Value>> {
    let mut t = app.first("SELECT id,uri,creator,members,membership_seq,member_since FROM threads WHERE user_id=? AND uri=?", json!([user,uri])).await?;
    if t.is_null() {
        return Ok(None);
    }
    let list: Vec<String> = serde_json::from_str(t["members"].as_str().unwrap_or("[]"))?;
    let saved: Value = serde_json::from_str(t["member_since"].as_str().unwrap_or("{}"))?;
    let mut gens = json!({});
    for member in &list {
        gens[member] = json!(saved[member].as_i64().unwrap_or(0));
    }
    t["list"] = json!(list);
    t["memberSince"] = gens;
    Ok(Some(t))
}

fn store(
    user: i64,
    uri: &str,
    creator: Option<&str>,
    members: &Value,
    generations: &Value,
    revision: i64,
    now: &str,
) -> Statement {
    (r#"WITH candidates AS (
      SELECT m.value AS actor, COALESCE(g.value, (
        SELECT max(l.member_since) FROM thread_leaves l WHERE l.user_id=?1 AND l.thread=?2 AND l.actor=m.value AND l.member_since<=?6
      ),0) AS generation FROM json_each(?4) m LEFT JOIN json_each(?5) g ON g.key=m.value ORDER BY m.key)
      INSERT INTO threads (user_id,uri,creator,members,member_since,membership_seq,created_at,updated_at)
      SELECT ?1,?2,?3,json_group_array(actor),json_group_object(actor,generation),?6,?7,?7 FROM candidates c
      WHERE NOT EXISTS (SELECT 1 FROM thread_leaves l WHERE l.user_id=?1 AND l.thread=?2 AND l.actor=c.actor AND l.member_since=c.generation)
      ON CONFLICT(user_id,uri) DO UPDATE SET members=excluded.members,member_since=excluded.member_since,membership_seq=excluded.membership_seq,updated_at=excluded.updated_at"#.into(),
      json!([user,uri,creator,members.to_string(),generations.to_string(),revision,now]))
}

pub fn record(user: i64, uri: &str, t: &Value, a: &Value, now: &str) -> Vec<Statement> {
    let creator = t["creator"].as_str().or_else(|| creator(uri));
    let actor = a["actor"].as_str().unwrap_or_default();
    if a["type"] == "Create" {
        if !t.is_null() {
            return vec![(
                "UPDATE threads SET updated_at=? WHERE id=?".into(),
                json!([now, t["id"]]),
            )];
        }
        let mut list = vec![a["actor"].clone()];
        for member in a["to"].as_array().into_iter().flatten() {
            if !list.contains(member) {
                list.push(member.clone())
            }
        }
        return vec![store(user, uri, creator, &json!(list), &json!({}), 0, now)];
    }
    let seq = a["am:seq"].as_i64().unwrap_or(0);
    if Some(actor) == creator {
        if !t.is_null() && seq <= t["membership_seq"].as_i64().unwrap_or(0) {
            return vec![];
        }
        let gens = a.get("am:memberSince").cloned().unwrap_or_else(|| {
            let mut known = t.get("memberSince").cloned().unwrap_or_else(|| json!({}));
            if a["type"] == "Add" {
                known[a["object"].as_str().unwrap_or_default()] = json!(seq)
            }
            known
        });
        let mut list = vec![];
        for member in a["am:members"].as_array().into_iter().flatten() {
            if !list.contains(member) {
                list.push(member.clone())
            }
        }
        return vec![store(user, uri, creator, &json!(list), &gens, seq, now)];
    }
    let admission = a["am:memberSince"]
        .as_i64()
        .or_else(|| t["memberSince"][actor].as_i64())
        .unwrap_or(0);
    let mut writes = vec![(
        "INSERT OR IGNORE INTO thread_leaves (user_id,thread,actor,member_since) VALUES(?,?,?,?)"
            .into(),
        json!([user, uri, actor, admission]),
    )];
    if t["memberSince"][actor].as_i64() == Some(admission) {
        let list: Vec<_> = t["list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m.as_str() != Some(actor))
            .collect();
        let mut gens = t["memberSince"].clone();
        if let Some(map) = gens.as_object_mut() {
            map.remove(actor);
        }
        writes.push((
            "UPDATE threads SET members=?,member_since=?,updated_at=? WHERE id=?".into(),
            json!([json!(list).to_string(), gens.to_string(), now, t["id"]]),
        ));
    }
    writes
}
