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
             || char(10) || COALESCE(dedupe_key_digest, '') || char(10) || COALESCE(refused_json, '') \
             || char(10) || COALESCE(in_reply_to, '') FROM messages",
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

/// `outcome` is a new message delivered to `to`: not deduped, with a receipt.
fn delivered_new(db: &Db, outcome: &mcphost::db::SendOutcome, to: &mcphost::db::Tenant) {
    assert!(!outcome.deduped, "a new message, not a dedupe hit: {}", outcome.message_id);
    assert_eq!(outcome.delivered_to, vec![to.namespace.clone()], "{}", outcome.message_id);
    let conn = rusqlite::Connection::open(db.path()).expect("open db");
    let receipts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM message_receipts WHERE message_id = ?1 AND tenant_id = ?2",
            rusqlite::params![outcome.message_id, to.id],
            |r| r.get(0),
        )
        .expect("receipts");
    assert_eq!(receipts, 1, "the recipient holds the message: {}", outcome.message_id);
}

/// Sol R9-001: a raw key and a digest are stored apart, so a raw key that
/// spells another key's digest is a key of its own, as on main: two
/// untagged sends keyed `digest_key("invoice")` and `"invoice"` are two
/// messages, both delivered, in either order; so are a tagged send and a
/// later untagged send keyed with its literal digest. The known-bad control
/// (either form matched in either column) dedupes the second send of each.
#[tokio::test]
async fn piir_ac15_a_raw_key_spelling_a_digest_is_its_own_key() {
    let dir = TempDataDir::new();
    let db = Db::open(&dir.0).expect("open db");
    db.migrate().await.expect("migrate");
    let a = tenant(&db, "piir ac15 alias sender").await;
    let b = tenant(&db, "piir ac15 alias recipient").await;

    // Untagged: the digest spelled out first, then the key it digests.
    let spelled = send(&db, &a, &b.namespace, &logsink::digest_key("invoice")).await;
    delivered_new(&db, &spelled, &b);
    let plain = send(&db, &a, &b.namespace, "invoice").await;
    delivered_new(&db, &plain, &b);
    assert_ne!(plain.message_id, spelled.message_id);
    // ... and the other way round.
    let plain = send(&db, &a, &b.namespace, "receipt").await;
    delivered_new(&db, &plain, &b);
    let spelled = send(&db, &a, &b.namespace, &logsink::digest_key("receipt")).await;
    delivered_new(&db, &spelled, &b);
    assert_ne!(plain.message_id, spelled.message_id);
    // Untagged dedupe is unchanged: each raw key resends to its own message.
    let resend = send(&db, &a, &b.namespace, &logsink::digest_key("receipt")).await;
    assert!(resend.deduped && resend.message_id == spelled.message_id, "{}", resend.message_id);
    let resend = send(&db, &a, &b.namespace, "invoice").await;
    assert!(resend.deduped, "{}", resend.message_id);

    // Tagged first, then an untagged send keyed with its literal digest.
    let names = ["email".to_string()];
    let tagged_key = format!("order-{EMAIL}");
    let tagged = logsink::scoped(async {
        logsink::arm(&names, &json!({"email": EMAIL}));
        send(&db, &a, &b.namespace, &tagged_key).await
    })
    .await;
    delivered_new(&db, &tagged, &b);
    let spelled = send(&db, &a, &b.namespace, &logsink::digest_key(&tagged_key)).await;
    delivered_new(&db, &spelled, &b);
    assert_ne!(spelled.message_id, tagged.message_id);
    // The tagged key itself still dedupes from either scope.
    let retry = send(&db, &a, &b.namespace, &tagged_key).await;
    assert!(retry.deduped && retry.message_id == tagged.message_id, "{}", retry.message_id);
    assert_eq!(message_rows(&db).len(), 6, "six distinct sends");
}

/// A database migrated by the unreleased draft of 0143 (no
/// `messages.dedupe_key_digest`) gains the column and its index on the next
/// migrate, and a tagged key then dedupes there.
#[tokio::test]
async fn piir_ac15_a_draft_0143_database_gains_the_digest_column() {
    let dir = TempDataDir::new();
    let db = Db::open(&dir.0).expect("open db");
    db.migrate().await.expect("migrate");
    {
        let conn = rusqlite::Connection::open(db.path()).expect("open db");
        conn.execute_batch("DROP INDEX idx_messages_dedupe_key_digest; ALTER TABLE messages DROP COLUMN dedupe_key_digest;")
            .expect("premise: the draft schema");
    }
    db.migrate().await.expect("migrate again");
    let conn = rusqlite::Connection::open(db.path()).expect("open db");
    let has = |sql: &str| conn.prepare(sql).expect("prepare").exists([]).expect("query");
    assert!(has("SELECT 1 FROM pragma_table_info('messages') WHERE name = 'dedupe_key_digest'"));
    assert!(has("SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_messages_dedupe_key_digest'"));
    let a = tenant(&db, "piir ac15 draft sender").await;
    let b = tenant(&db, "piir ac15 draft recipient").await;
    let key = format!("order-{EMAIL}");
    let (first, resend) = logsink::scoped(async {
        logsink::arm(&["email".to_string()], &json!({"email": EMAIL}));
        (send(&db, &a, &b.namespace, &key).await, send(&db, &a, &b.namespace, &key).await)
    })
    .await;
    assert!(!first.deduped && resend.deduped && resend.message_id == first.message_id);
}
