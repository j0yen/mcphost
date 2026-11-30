//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding PIIR-R3-002) -- Given a tagged tool, When
//! it sends a message whose `dedupe_key` holds its tagged argument, to a
//! tagged recipient handle that is refused, and replies naming the tagged
//! value as `in_reply_to`, Then no text column of any message row holds the
//! raw value, and the dedupe key still dedupes: the same raw key resends to
//! the original message, a different tagged key does not.

use crate::common;
use common::TempDataDir;
use mcphost::db::Db;
use mcphost::logsink::{self, REDACTION};
use serde_json::json;

const EMAIL: &str = "zq7@pii-key.io";
const GHOST: &str = "ghost-zq7-handle";

/// Every text column of every message row, one string per row.
fn message_rows(db: &Db) -> Vec<String> {
    let conn = rusqlite::Connection::open(db.path()).expect("open db");
    let mut stmt = conn
        .prepare(
            "SELECT body || char(10) || COALESCE(data_json, '') || char(10) || COALESCE(dedupe_key, '') \
             || char(10) || COALESCE(refused_json, '') || char(10) || COALESCE(in_reply_to, '') FROM messages",
        )
        .expect("prepare");
    stmt.query_map([], |r| r.get::<_, String>(0)).expect("query").collect::<Result<Vec<_>, _>>().expect("rows")
}

async fn tenant(db: &Db, label: &str) -> mcphost::db::Tenant {
    db.create_tenant(
        label.to_string(),
        mcphost::auth::generate_namespace(),
        mcphost::auth::hash_key(&mcphost::auth::generate_key()),
        None,
    )
    .await
    .expect("tenant")
}

async fn send(db: &Db, from: &mcphost::db::Tenant, to: &str, key: &str) -> mcphost::db::SendOutcome {
    db.msg_send(
        from.clone(),
        None,
        vec![to.to_string(), GHOST.to_string()],
        None,
        "hello".to_string(),
        None,
        Some(key.to_string()),
        i64::MAX,
        false,
        i64::MAX,
    )
    .await
    .expect("send")
}

#[tokio::test]
async fn piir_ac15_message_key_refused_and_reply_columns_redacted() {
    // Premise: outside a tagged call the same send stores the raw values.
    let dir = TempDataDir::new();
    let db = Db::open(&dir.0).expect("open db");
    db.migrate().await.expect("migrate");
    let a = tenant(&db, "piir ac15 sender").await;
    let b = tenant(&db, "piir ac15 recipient").await;
    let plain = send(&db, &a, &b.namespace, &format!("order-{EMAIL}")).await;
    assert_eq!(plain.refused.len(), 1, "premise: the ghost handle is refused");
    let rows = message_rows(&db);
    assert!(rows.iter().any(|r| r.contains(EMAIL)), "premise: an untagged send stores the key: {rows:#?}");
    assert!(rows.iter().any(|r| r.contains(GHOST)), "premise: an untagged send stores the refused handle: {rows:#?}");

    let dir = TempDataDir::new();
    let db = Db::open(&dir.0).expect("open db");
    db.migrate().await.expect("migrate");
    let a = tenant(&db, "piir ac15 sender").await;
    let b = tenant(&db, "piir ac15 recipient").await;
    let names = ["email".to_string(), "to".to_string()];
    let (first, resend, other) = logsink::scoped(async {
        logsink::arm(&names, &json!({"email": EMAIL, "to": [GHOST], "other": "x"}));
        let first = send(&db, &a, &b.namespace, &format!("order-{EMAIL}")).await;
        let resend = send(&db, &a, &b.namespace, &format!("order-{EMAIL}")).await;
        logsink::arm(&["email2".to_string()], &json!({"email2": "other@pii-key.io"}));
        let other = send(&db, &a, &b.namespace, "order-other@pii-key.io").await;
        db.msg_reply(
            a.clone(),
            None,
            first.thread_id.clone(),
            "re".to_string(),
            None,
            Some(EMAIL.to_string()),
            None,
            i64::MAX,
        )
        .await
        .expect("reply");
        (first, resend, other)
    })
    .await;

    assert!(resend.deduped && resend.message_id == first.message_id, "the same raw tagged key still dedupes");
    assert!(!other.deduped && other.message_id != first.message_id, "a different tagged key is a new message");
    let rows = message_rows(&db);
    assert_eq!(rows.len(), 3, "two sends and one reply: {rows:#?}");
    for row in &rows {
        assert!(!row.contains(EMAIL) && !row.contains(GHOST) && !row.contains("other@pii-key.io"), "no raw tagged value: {row}");
    }
    assert!(rows.iter().all(|r| r.contains(REDACTION)), "a marker stands in every row: {rows:#?}");
}

/// Review finding PIIR-R4-001: the stored key form depends on the scope the
/// first send ran in, so a retry from the other scope must still find it.
#[tokio::test]
async fn piir_ac15_dedupe_holds_across_tagged_and_untagged_sends() {
    let dir = TempDataDir::new();
    let db = Db::open(&dir.0).expect("open db");
    db.migrate().await.expect("migrate");
    let a = tenant(&db, "piir ac15 cross sender").await;
    let b = tenant(&db, "piir ac15 cross recipient").await;
    let names = ["email".to_string()];
    let tagged_key = format!("order-{EMAIL}");
    let tagged = |key: String| {
        let (db, a, b, names) = (&db, &a, &b, &names);
        logsink::scoped(async move {
            logsink::arm(names, &json!({"email": EMAIL}));
            send(db, a, &b.namespace, &key).await
        })
    };

    // Tagged first, untagged retry of the same key.
    let first = tagged(tagged_key.clone()).await;
    assert!(!first.deduped);
    assert!(message_rows(&db).iter().all(|r| !r.contains(EMAIL)), "premise: the tagged send stored a digest");
    let retry = send(&db, &a, &b.namespace, &tagged_key).await;
    assert!(retry.deduped && retry.message_id == first.message_id, "an untagged retry finds the tagged send");

    // Untagged first, tagged retry of the same key.
    let plain_key = format!("invoice-{EMAIL}");
    let plain = send(&db, &a, &b.namespace, &plain_key).await;
    assert!(!plain.deduped);
    assert!(message_rows(&db).iter().any(|r| r.contains(&plain_key)), "premise: the untagged send stored the raw key");
    let retry = tagged(plain_key.clone()).await;
    assert!(retry.deduped && retry.message_id == plain.message_id, "a tagged retry finds the untagged send");

    // Different tagged keys stay apart; untagged dedupe is unchanged.
    let other = tagged(format!("refund-{EMAIL}")).await;
    assert!(!other.deduped && other.message_id != first.message_id && other.message_id != plain.message_id);
    let again = send(&db, &a, &b.namespace, "plain-key-1").await;
    let resend = send(&db, &a, &b.namespace, "plain-key-1").await;
    assert!(!again.deduped && resend.deduped && resend.message_id == again.message_id);
    assert_eq!(message_rows(&db).len(), 4, "four distinct sends, every retry deduped");
}
