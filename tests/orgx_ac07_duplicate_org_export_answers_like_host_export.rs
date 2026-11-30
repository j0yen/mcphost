//! PRD-mcphost-org-export-and-offboard-v2
//! AC7 — Given an org export already running, When the owner calls
//! `host.org.export` again, Then the answer is, field for field, what
//! `host.export` answers for its own duplicate on the same tree, and names the
//! running `run_id`.

use crate::common;
use common::TestServer;
use common::orgx::fixture_org;
use mcphost::export::{EXPORT_TOOL_NAME, ORG_EXPORT_TOOL_NAME};
use serde_json::json;

#[tokio::test]
async fn orgx_ac07() {
    let server = TestServer::start().await;
    let fx = fixture_org(&server, "acme", 1, 1).await;
    let owner = server.state.db.find_tenant_by_namespace(fx.owner_ns.clone()).await.expect("find").expect("owner");

    // One org export and one tenant export, each already running for the owner.
    let (org_run, tenant_run) = ("01ORGXAC07ORGEXPORTRUN000", "01ORGXAC07TENANTEXPORTRUN0");
    for (run, tool) in [(org_run, ORG_EXPORT_TOOL_NAME), (tenant_run, EXPORT_TOOL_NAME)] {
        server.state.db.start_export_run(owner.id, run.to_string(), tool.to_string(), 300, "{}".to_string()).await.expect("start run");
    }
    let runs_before: i64 = rusqlite::Connection::open(server.data_dir.0.join("mcphost.db"))
        .expect("raw db")
        .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
        .expect("count");

    // `host.export`'s duplicate is the typed `export_in_progress` refusal
    // (PRD-mcphost-export-data-class-completeness-v2 AC4); `host.org.export`
    // answers the same way for its own running run.
    let org_dup = fx.owner.tools_call("host.org.export", json!({})).await.expect_err("org export duplicate is refused");
    let own_dup = fx.owner.tools_call("host.export", json!({})).await.expect_err("host.export duplicate is refused");

    assert_eq!(org_dup.error_code.as_deref(), Some("export_in_progress"), "{org_dup:?}");
    assert_eq!(own_dup.error_code.as_deref(), Some("export_in_progress"), "{own_dup:?}");
    assert_eq!(org_dup.data["run_id"], json!(org_run), "names the running org export: {org_dup:?}");
    assert_eq!(own_dup.data["run_id"], json!(tenant_run), "{own_dup:?}");
    // Field for field the same answer once each names its own running run.
    let with_run = |e: &common::RpcError, run: &str| {
        let mut data = e.data.clone();
        data["started_unix"] = json!("<t>");
        data["request_id"] = json!("<req>");
        json!({"error_code": e.error_code, "message": e.message, "data": data}).to_string().replace(run, "<running>")
    };
    assert_eq!(with_run(&org_dup, org_run), with_run(&own_dup, tenant_run), "same fields and values as host.export's duplicate");
    assert_eq!(org_dup.data["entries_done"], json!(0));

    let runs_after: i64 = rusqlite::Connection::open(server.data_dir.0.join("mcphost.db"))
        .expect("raw db")
        .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
        .expect("count");
    assert_eq!(runs_after, runs_before, "a duplicate starts no second job");
}
