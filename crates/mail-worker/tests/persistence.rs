//! Runs the production Rust receive, send, grant and approval code against SQLite and the shipped migrations.
#![cfg(not(target_arch = "wasm32"))]
#![allow(dead_code)]
#[path = "../src/app/mod.rs"]
mod app;
#[allow(unused_imports)] // The harness calls the Rust mail operations directly.
#[path = "../src/mail/mod.rs"]
mod mail;
#[path = "support/runtime.rs"]
mod runtime;

use anyhow::Result;
use runtime::{now, App, MIGRATIONS};
use serde_json::{json, Value};
use std::{future::Future, sync::LazyLock};

const ALICE: &str = "https://a.example/users/alice";
const BOB: &str = "https://b.example/users/bob";
const CAROL: &str = "https://c.example/users/carol";
const DAVE: &str = "https://d.example/users/dave";
static VECTORS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../spec/test-vectors.json")).unwrap()
});
fn initial() -> Value {
    serde_json::from_str(VECTORS["signed_post"]["body_utf8"].as_str().unwrap()).unwrap()
}
fn thread() -> String {
    initial()["object"]["context"].as_str().unwrap().to_owned()
}
fn user() -> Value {
    json!({"id":1,"handle":"bob"})
}
fn caller() -> Value {
    json!({"user":user(),"via":"token","token":{"id":1,"label":"worker","scopes":["read","send","manage"],"ask":[]}})
}
fn owner() -> Value {
    json!({"user":user(),"via":"session"})
}
fn run(task: impl Future<Output = Result<()>>) {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(task)
        .unwrap()
}
fn error(e: &anyhow::Error) -> &str {
    runtime::error_code(e).unwrap_or_default()
}
async fn deliver(app: &App, a: &Value) -> Result<&'static str> {
    mail_core::validate_activity(a, false)?;
    mail::federation::receive(app, &user(), a).await
}
async fn members(app: &App) -> Result<Value> {
    let row = app
        .first(
            "SELECT members FROM threads WHERE user_id=1 AND uri=?",
            json!([thread()]),
        )
        .await?;
    Ok(match row["members"].as_str() {
        Some(s) => serde_json::from_str(s)?,
        None => Value::Null,
    })
}
fn roster(mut v: Value) -> Value {
    if let Some(l) = v.as_array_mut() {
        l.sort_by_key(Value::to_string)
    }
    v
}
fn event(
    actor: &str,
    kind: &str,
    subject: &str,
    seq: i64,
    members: &[&str],
    generation: Option<Value>,
) -> Value {
    let mut to = members.to_vec();
    if kind == "Remove" && !to.contains(&subject) {
        to.push(subject)
    }
    to.retain(|v| *v != actor);
    let mut e = json!({"id":format!("{actor}/activities/{seq}"),"actor":actor,"type":kind,"target":thread(),"object":subject,"to":to,"published":"2026-11-17T00:00:00Z","am:seq":seq,"am:members":members});
    if let Some(g) = generation {
        e["am:memberSince"] = g;
    }
    e
}
fn add(seq: i64, tagged: bool) -> Value {
    event(
        ALICE,
        "Add",
        CAROL,
        seq,
        &[ALICE, BOB, CAROL],
        tagged.then(|| json!({(ALICE):0,(BOB):0,(CAROL):seq})),
    )
}
fn remove(seq: i64, tagged: bool) -> Value {
    event(
        ALICE,
        "Remove",
        CAROL,
        seq,
        &[ALICE, BOB],
        tagged.then(|| json!({(ALICE):0,(BOB):0})),
    )
}
fn leave(seq: i64, tag: Option<i64>) -> Value {
    event(
        CAROL,
        "Remove",
        CAROL,
        seq,
        &[ALICE, BOB],
        tag.map(Value::from),
    )
}
async fn seed(app: &App) -> Result<()> {
    app.exec("INSERT INTO users(id,handle,email,name,pw_hash,pw_salt,created_at) VALUES(1,'bob','bob@example.test','Bob','','','2026-11-17')")?;
    for actor in [ALICE, CAROL] {
        app.run(
            "INSERT INTO rules VALUES(1,?,'allow','2026-11-17')",
            json!([actor]),
        )
        .await?;
    }
    Ok(())
}
async fn setup() -> Result<App> {
    let app = App::open(None, &MIGRATIONS)?;
    seed(&app).await?;
    Ok(app)
}
async fn sender(app: &App) -> Result<()> {
    deliver(app, &initial()).await?;
    app.exec("INSERT INTO api_tokens(id,user_id,label,token_hash,created_at) VALUES(1,1,'worker','hash','2026-11-17')")?;
    let public = mail_core::b64url(&hex::decode(
        VECTORS["x25519_key"]["public"].as_str().unwrap(),
    )?);
    app.run(
        "INSERT INTO enc_keys(user_id,n,public_key,created_at) VALUES(1,1,?,?)",
        json!([public, now()]),
    )
    .await?;
    app.run(
        "INSERT INTO actor_cache VALUES(?,?,?)",
        json!([ALICE, VECTORS["actor"]["response"].to_string(), now()]),
    )
    .await?;
    Ok(())
}
fn target(key: &str) -> Value {
    json!({"replyTo":initial()["object"]["id"],"replyKey":key})
}
async fn draft(app: &App, target: &Value, body: &str, sensitive: bool) -> Result<Value> {
    let p = mail::action(app, &caller(), "prepare_message", target).await?;
    let mut sealed = mail_core::seal_payloads(
        &p,
        &json!({"v":1,"summary":null,"content":body,"attachments":[]}),
    )?;
    sealed["sensitive"] = json!(sensitive);
    Ok(sealed)
}
async fn send(app: &App, body: &Value) -> Result<Value> {
    mail::action(app, &caller(), "send_message", body).await
}
async fn recover(app: &App, key: &str) -> Result<Value> {
    Ok(mail::action(app, &caller(), "prepare_message", &target(key)).await?["outcome"].clone())
}
async fn n(app: &App, sql: &str) -> Result<i64> {
    Ok(app.first(sql, json!([])).await?["n"].as_i64().unwrap())
}

#[test]
fn late_creator_snapshots_and_duplicates() {
    run(async {
        for tagged in [true, false] {
            let app = setup().await?;
            deliver(&app, &initial()).await?;
            let added = add(2, tagged);
            deliver(&app, &remove(3, tagged)).await?;
            deliver(&app, &added).await?;
            assert_eq!(roster(members(&app).await?), roster(json!([ALICE, BOB])));
            assert_eq!(deliver(&app, &added).await?, "duplicate");
            assert_eq!(n(&app, "SELECT COUNT(*) AS n FROM inbox_queue").await?, 3);
        }
        Ok(())
    })
}
#[test]
fn overlapping_deliveries_and_delayed_membership_after_note() {
    run(async {
        let app = setup().await?;
        deliver(&app, &initial()).await?;
        let (added, removed) = (add(2, true), remove(3, true));
        futures_util::future::try_join(deliver(&app, &added), deliver(&app, &removed)).await?;
        assert_eq!(roster(members(&app).await?), roster(json!([ALICE, BOB])));
        let fresh = setup().await?;
        deliver(&fresh, &initial()).await?;
        let mut note = initial();
        note["id"] = json!(format!("{ALICE}/activities/later"));
        note["object"]["id"] = json!(format!("{ALICE}/notes/later"));
        note["object"]["am:seq"] = json!(3);
        deliver(&fresh, &note).await?;
        deliver(&fresh, &added).await?;
        assert_eq!(
            roster(members(&fresh).await?),
            roster(json!([ALICE, BOB, CAROL]))
        );
        Ok(())
    })
}
#[test]
fn leave_before_thread_and_before_rejoin() {
    run(async {
        let app = setup().await?;
        let order = &VECTORS["membership_order"];
        deliver(&app, &initial()).await?;
        for name in ["add", "readd", "leave"] {
            deliver(&app, &order[name]).await?;
        }
        assert_eq!(
            roster(members(&app).await?),
            roster(json!([ALICE, BOB, CAROL]))
        );
        let current = leave(2, order["readd"]["am:seq"].as_i64());
        deliver(&app, &current).await?;
        assert_eq!(roster(members(&app).await?), roster(json!([ALICE, BOB])));
        assert_eq!(deliver(&app, &current).await?, "duplicate");
        let fresh = setup().await?;
        deliver(&fresh, &leave(1, Some(2))).await?;
        assert!(members(&fresh).await?.is_null());
        deliver(&fresh, &add(2, true)).await?;
        assert_eq!(roster(members(&fresh).await?), roster(json!([ALICE, BOB])));
        deliver(&fresh, &add(4, true)).await?;
        assert_eq!(
            roster(members(&fresh).await?),
            roster(json!([ALICE, BOB, CAROL]))
        );
        Ok(())
    })
}
#[test]
fn independent_joins_and_tagged_or_legacy_leaves() {
    run(async {
        for (tagged, leave_first) in [(true, true), (true, false), (false, false)] {
            let app = setup().await?;
            deliver(&app, &initial()).await?;
            deliver(&app, &add(2, tagged)).await?;
            let join = event(
                ALICE,
                "Add",
                DAVE,
                3,
                &[ALICE, BOB, CAROL, DAVE],
                tagged.then(|| json!({(ALICE):0,(BOB):0,(CAROL):2,(DAVE):3})),
            );
            let old = leave(1, tagged.then_some(2));
            let events = if leave_first {
                [old, join]
            } else {
                [join, old]
            };
            for e in events {
                deliver(&app, &e).await?;
            }
            assert_eq!(
                roster(members(&app).await?),
                roster(json!([ALICE, BOB, DAVE]))
            );
        }
        Ok(())
    })
}
#[test]
fn commit_rechecks_roster_and_rolls_back_every_effect() {
    run(async {
        for keyed in [true, false] {
            let app = setup().await?;
            sender(&app).await?;
            app.run("INSERT INTO seqs VALUES (1,?,?,5)", json!([thread(), BOB]))
                .await?;
            let to = if keyed {
                target("agenda")
            } else {
                json!({"threadId":thread()})
            };
            let mut body = draft(&app, &to, "Review the agenda.", false).await?;
            let file = "0123456789abcdeffedcba9876543210";
            let digest = mail_core::content_digest(b"encrypted");
            app.run(
                "INSERT INTO attachments (id,user_id,size,digest,created_at) VALUES(?,1,9,?,?)",
                json!([file, digest, now()]),
            )
            .await?;
            body["attachments"] = json!([{"url":format!("https://b.example/attachments/{file}"),"digest":digest,"size":9}]);
            app.before_batch("INSERT INTO deliveries", |db| {
                db.execute(
                    "UPDATE threads SET members=?",
                    [json!([ALICE, BOB, CAROL]).to_string()],
                )?;
                db.execute("DELETE FROM rules WHERE subject=?", [ALICE])?;
                Ok(())
            });
            assert_eq!(
                error(&send(&app, &body).await.unwrap_err()),
                "membership_changed"
            );
            for query in [
                "SELECT COUNT(*) AS n FROM messages WHERE direction='out'",
                "SELECT COUNT(*) AS n FROM deliveries",
                "SELECT COUNT(*) AS n FROM reply_receipts",
                "SELECT COUNT(*) AS n FROM attachment_grants",
                "SELECT COUNT(*) AS n FROM rules WHERE subject='https://a.example/users/alice'",
            ] {
                assert_eq!(n(&app, query).await?, 0, "{query}")
            }
            assert!(app
                .first(
                    "SELECT sent_result FROM drafts WHERE note_id=?",
                    json!([body["noteId"]])
                )
                .await?["sent_result"]
                .is_null());
            assert_eq!(
                app.first(
                    "SELECT last FROM seqs WHERE user_id=1 AND thread=? AND actor=?",
                    json!([thread(), BOB])
                )
                .await?["last"],
                5
            );
        }
        Ok(())
    })
}
#[test]
fn oversized_membership_edit_is_rejected_before_writing() {
    run(async {
        let app = setup().await?;
        let uri = format!("{BOB}/threads/project");
        let peers = (0..48)
            .map(|i| format!("https://peers.example/users/{i}/{}", "a".repeat(1950)))
            .collect::<Vec<_>>();
        let roster = std::iter::once(BOB.to_owned())
            .chain(peers.clone())
            .collect::<Vec<_>>();
        app.run("INSERT INTO threads(user_id,uri,creator,members,created_at,updated_at) VALUES(1,?,?,?,'2026','2026')",json!([uri,BOB,json!(roster).to_string()])).await?;
        let before = n(&app, "SELECT total_changes() AS n").await?;
        assert_eq!(
            error(
                &mail::action(
                    &app,
                    &owner(),
                    "change_members",
                    &json!({"uri":uri,"remove":[peers[0]]})
                )
                .await
                .unwrap_err()
            ),
            "too_large"
        );
        assert_eq!(n(&app, "SELECT total_changes() AS n").await?, before);
        Ok(())
    })
}

#[test]
fn concurrent_held_replies_preserve_first_ciphertext_and_handle_direct_send_races() {
    run(async {
        let app = setup().await?;
        sender(&app).await?;
        for (key, hold_first, hold_second) in [
            ("held", true, true),
            ("direct", false, false),
            ("mixed", false, true),
        ] {
            let t = target(key);
            let (b1, b2) = futures_util::future::try_join(
                draft(&app, &t, "one", hold_first),
                draft(&app, &t, "two", hold_second),
            )
            .await?;
            assert_ne!(b1["noteId"], b2["noteId"]);
            let (r1, r2) = futures_util::future::try_join(send(&app, &b1), send(&app, &b2)).await?;
            let (winner, replay) = if r1["duplicate"] == true {
                (r2, r1)
            } else {
                (r1, r2)
            };
            assert!(winner.get("duplicate").is_none());
            assert_eq!(replay["duplicate"], true);
            assert_eq!(winner["noteId"], replay["noteId"]);
            assert_eq!(winner["status"], replay["status"]);
            assert_eq!(recover(&app, key).await?, replay);
            let winning_body = if winner["noteId"] == b1["noteId"] {
                b1
            } else {
                b2
            };
            if winner["status"] == "pending_approval" {
                let held = app
                    .first(
                        "SELECT payload FROM approvals WHERE id=?",
                        json!([winner["approvalId"]]),
                    )
                    .await?;
                assert_eq!(winner["approvalId"], replay["approvalId"]);
                assert_eq!(
                    serde_json::from_str::<Value>(held["payload"].as_str().unwrap())?
                        ["selfPayload"],
                    winning_body["selfPayload"]
                );
            } else {
                assert_eq!(winner["status"], "sent");
                let delivered=app.all("SELECT body FROM deliveries WHERE message_id=(SELECT id FROM messages WHERE note_id=? AND direction='out')",json!([winner["noteId"]])).await?;
                assert_eq!(delivered.len(), 1);
                assert_eq!(
                    serde_json::from_str::<Value>(delivered[0]["body"].as_str().unwrap())?
                        ["object"]["am:encrypted"]["ct"],
                    winning_body["payloads"][0]["ct"]
                );
            }
        }
        assert_eq!(
            n(&app, "SELECT COUNT(*) AS n FROM reply_receipts").await?,
            3
        );
        Ok(())
    })
}

#[test]
fn decided_receipt_survives_approval_and_draft_cleanup() {
    run(async {
        for status in ["denied", "cancelled", "failed", "sent"] {
            let app = setup().await?;
            sender(&app).await?;
            let body = draft(&app, &target("stable"), "hello", true).await?;
            let held = send(&app, &body).await?;
            let aid = &held["approvalId"];
            if status == "cancelled" {
                mail::action(&app, &caller(), "cancel_approval", &json!({"id":aid})).await?;
            } else {
                if status == "failed" {
                    app.run(
                        "UPDATE threads SET members=?",
                        json!([json!([BOB]).to_string()]),
                    )
                    .await?;
                }
                let mut decision = body.clone();
                decision["id"] = aid.clone();
                decision["yes"] = json!(status != "denied");
                let result = mail::action(&app, &owner(), "decide_approval", &decision).await?;
                assert_eq!(
                    result["status"],
                    if status == "sent" { "approved" } else { status }
                );
            }
            app.exec("DELETE FROM drafts;DELETE FROM approvals")?;
            let r = recover(&app, "stable").await?;
            assert_eq!(r["noteId"], body["noteId"]);
            assert_eq!(r["threadId"], thread());
            assert_eq!(r["approvalId"], *aid);
            assert_eq!(r["status"], status);
            assert_eq!(r["duplicate"], true);
            assert_eq!(send(&app, &json!({"noteId":body["noteId"]})).await?, r);
            if status == "failed" {
                assert_eq!(r["error"], "membership_changed")
            }
            if status == "sent" {
                assert_eq!(r["deliveries"], json!([{"target":ALICE,"status":"queued"}]))
            }
            assert!(!r
                .to_string()
                .contains(body["selfPayload"]["ct"].as_str().unwrap()));
        }
        Ok(())
    })
}
#[test]
fn pending_expiry_and_grant_isolation() {
    run(async {
        let app = setup().await?;
        sender(&app).await?;
        let mut other = caller();
        other["token"]["id"] = json!(2);
        let body = draft(&app, &target("stable"), "hello", true).await?;
        for unauthorized in [other.clone(), owner()] {
            let e = mail::action(&app, &unauthorized, "send_message", &body)
                .await
                .unwrap_err();
            assert_eq!(e.downcast_ref::<runtime::HttpError>().unwrap().status, 403);
        }
        let held = send(&app, &body).await?;
        app.exec(
            "DELETE FROM drafts;UPDATE approvals SET status='approving',expires_at='2000-01-01'",
        )?;
        assert_eq!(recover(&app, "stable").await?["status"], "pending_approval");
        assert_eq!(
            error(
                &mail::action(&app, &other, "send_message", &body)
                    .await
                    .unwrap_err()
            ),
            "forbidden"
        );
        app.exec("UPDATE approvals SET status='pending'")?;
        assert_eq!(recover(&app, "stable").await?["status"], "expired");
        assert_eq!(
            app.first("SELECT status FROM approvals", json!([])).await?["status"],
            "expired"
        );
        app.exec("DELETE FROM approvals")?;
        assert_eq!(
            recover(&app, "stable").await?["approvalId"],
            held["approvalId"]
        );
        let next = draft(&app, &target("follow-up"), "later", true).await?;
        let held = send(&app, &next).await?;
        app::auth::revoke_token(&app, 1, 1).await?;
        assert_eq!(
            n(&app, "SELECT COUNT(*) AS n FROM reply_receipts").await?,
            0
        );
        assert_eq!(
            app.first(
                "SELECT status FROM approvals WHERE id=?",
                json!([held["approvalId"]])
            )
            .await?["status"],
            "cancelled"
        );
        Ok(())
    })
}

#[test]
fn migrating_a_populated_inbox_preserves_its_history_queue_and_stale_draft() {
    run(async {
        let db = tempfile::NamedTempFile::new()?;
        let app = App::open(Some(db.path()), &MIGRATIONS[..2])?;
        seed(&app).await?;
        app.run("INSERT INTO threads(user_id,uri,creator,members,created_at,updated_at) VALUES(1,?,?,?,'2026','2026')",json!([thread(),ALICE,json!([ALICE,BOB,DAVE]).to_string()])).await?;
        let mut latest = initial();
        latest["object"]["am:seq"] = json!(7);
        let old_add = add(2, false);
        let dave = event(ALICE, "Add", DAVE, 3, &[ALICE, BOB, CAROL, DAVE], None);
        let departed = leave(1, None);
        let events = [old_add, dave, departed.clone(), latest];
        for event in &events {
            let row=app.first("INSERT INTO messages(user_id,direction,activity_id,type,note_id,thread,actor,activity,published,state,received_at) VALUES(1,'in',?,?,?,?,?,?,?,'queued',?) RETURNING id",
            json!([event["id"],event["type"],event["object"].get("id"),thread(),event["actor"],event.to_string(),now(),now()])).await?;
            app.run(
                "INSERT INTO inbox_queue(user_id,message_id,created_at) VALUES(1,?,?)",
                json!([row["id"], now()]),
            )
            .await?;
        }
        app.run("INSERT INTO seqs VALUES(1,?,?,7)", json!([thread(), ALICE]))
            .await?;
        let note = format!("{BOB}/notes/draft");
        let recipients=[ALICE,CAROL,DAVE].iter().map(|a|json!({"actor":a,"inbox":format!("{a}/inbox"),"keyId":format!("{a}#enc-1"),"also":[]})).collect::<Vec<_>>();
        app.run("INSERT INTO drafts(note_id,user_id,thread,recipients,members,seq,new_thread,expires_at) VALUES(?,1,?,?,?,1,0,'9999-01-01')",json!([note,thread(),json!({"activityId":format!("{BOB}/activities/draft"),"recipients":recipients}).to_string(),json!([ALICE,BOB,CAROL,DAVE]).to_string()])).await?;
        for m in &MIGRATIONS[2..] {
            app.exec(m)?;
        }
        drop(app);
        let app = App::open(Some(db.path()), &[])?;
        let state = app
            .first(
                "SELECT members,member_since,membership_seq FROM threads WHERE uri=?",
                json!([thread()]),
            )
            .await?;
        assert_eq!(members(&app).await?, json!([ALICE, BOB, DAVE]));
        assert_eq!(state["membership_seq"], 3);
        assert_eq!(
            serde_json::from_str::<Value>(state["member_since"].as_str().unwrap())?,
            json!({(ALICE):0,(BOB):0,(DAVE):3})
        );
        assert_eq!(
            app.first(
                "SELECT member_since FROM thread_leaves WHERE actor=?",
                json!([CAROL])
            )
            .await?["member_since"],
            2
        );
        assert_eq!(deliver(&app, &departed).await?, "duplicate");
        let queued=app.all("SELECT m.activity_id FROM messages m JOIN inbox_queue q ON q.message_id=m.id ORDER BY q.cursor",json!([])).await?;
        assert_eq!(
            queued.iter().map(|r| &r["activity_id"]).collect::<Vec<_>>(),
            events.iter().map(|e| &e["id"]).collect::<Vec<_>>()
        );
        assert_eq!(
            error(
                &mail::action(&app, &owner(), "send_message", &json!({"noteId":note}))
                    .await
                    .unwrap_err()
            ),
            "membership_changed"
        );
        Ok(())
    })
}
