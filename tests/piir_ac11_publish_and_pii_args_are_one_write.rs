//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC3 follow-up (review finding PIIR-003) -- Given a republish that tags an
//! argument, When the tagged-list write fails, Then the whole publish rolls
//! back (no new version, the old spec and tagged list still stand); and a
//! successful publish stores spec and tagged list together.

use crate::common;
use common::TempDataDir;
use mcphost::db::Db;
use rusqlite::Connection;
use serde_json::json;

fn spec(note: &str) -> serde_json::Value {
    json!({"method": "POST", "url": "http://127.0.0.1:9/x", "note": note})
}

#[tokio::test]
async fn piir_ac11_publish_and_pii_args_are_one_write() {
    let dir = TempDataDir::new();
    let db = Db::open(&dir.0).expect("open db");
    db.migrate().await.expect("migrate");
    let (tenant_id, _ns) = {
        let key = mcphost::auth::generate_key();
        let ns = mcphost::auth::generate_namespace();
        let t = db
            .create_tenant("piir ac11".to_string(), ns.clone(), mcphost::auth::hash_key(&key), None)
            .await
            .expect("tenant");
        (t.id, ns)
    };

    // One call writes the specification and the tagged list.
    let v1 = db
        .upsert_tool_with_pii(tenant_id, "t".into(), "http".into(), spec("one"), 10, vec![], Some(vec!["email".into()]))
        .await
        .expect("publish 1");
    let row = db.get_tool(tenant_id, "t".into()).await.expect("get").expect("row");
    assert_eq!((row.current_version, row.pii_args.clone()), (v1, vec!["email".to_string()]));

    // `None` keeps the stored list; `Some([])` clears it.
    let v2 = db.upsert_tool_with_pii(tenant_id, "t".into(), "http".into(), spec("two"), 10, vec![], None).await.expect("publish 2");
    assert_eq!(db.get_tool(tenant_id, "t".into()).await.unwrap().unwrap().pii_args, vec!["email".to_string()]);
    assert!(v2 > v1);

    // Make the tagged-list write fail, from a second connection to the same file.
    let side = Connection::open(db.path()).expect("side connection");
    side.execute_batch(
        "CREATE TRIGGER piir_ac11_fail BEFORE UPDATE OF pii_args_json ON tools \
         WHEN NEW.pii_args_json IS NOT OLD.pii_args_json \
         BEGIN SELECT RAISE(ABORT, 'piir_ac11 forced failure'); END;",
    )
    .expect("trigger");
    let versions_before: i64 = side.query_row("SELECT COUNT(*) FROM tool_versions WHERE tenant_id = ?1", [tenant_id], |r| r.get(0)).unwrap();
    let failed = db
        .upsert_tool_with_pii(tenant_id, "t".into(), "http".into(), spec("three"), 10, vec![], Some(vec!["phone".into()]))
        .await;
    assert!(failed.is_err(), "the forced failure surfaces");
    let versions_after: i64 = side.query_row("SELECT COUNT(*) FROM tool_versions WHERE tenant_id = ?1", [tenant_id], |r| r.get(0)).unwrap();
    assert_eq!(versions_before, versions_after, "no new version row: the publish rolled back");
    let row = db.get_tool(tenant_id, "t".into()).await.unwrap().unwrap();
    assert_eq!(row.current_version, v2, "the callable version did not move");
    assert_eq!(row.spec, spec("two"), "the callable spec did not move");
    assert_eq!(row.pii_args, vec!["email".to_string()], "the tagged list did not move");
}
