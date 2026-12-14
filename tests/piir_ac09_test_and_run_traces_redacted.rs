//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding PIIR-001) -- Given a tool published with
//! `pii: ["email"]`, When it runs through `host.tool.test` and `host.tool.run`
//! with tracing on, Then the stored call trace holds the masked request
//! argument and `[redacted:pii]` in the tails and the error, and no raw email.

use crate::ctrace;
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::json;

const EMAIL: &str = "a@b.io";

#[tokio::test]
async fn piir_ac09_test_and_run_traces_redacted() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;

    // Premise: an untagged tool's test and run traces hold the value.
    let base = piir::start().await;
    base.publish("leaky", piir::LEAKY_SOURCE, None).await.expect("publish untagged");
    base.warm("leaky").await;
    for verb in ["host.tool_test", "host.tool_run"] {
        let _ = base.client.tools_call(verb, json!({"name": "leaky", "args": {"email": EMAIL}})).await;
    }
    let untagged = base.query("SELECT request_json || char(10) || stdout_tail || char(10) || stderr_tail || char(10) || COALESCE(error_json, '') FROM call_traces");
    assert!(untagged.iter().any(|t| t.contains(EMAIL)), "premise: an untagged test/run trace holds the value: {untagged:#?}");

    let fx = piir::start().await;
    fx.publish("leaky", piir::LEAKY_SOURCE, Some(json!(["email"]))).await.expect("publish tagged");
    fx.warm("leaky").await;
    let warm_rows = fx.query("SELECT CAST(call_id AS TEXT) FROM call_traces").len();
    for verb in ["host.tool_test", "host.tool_run"] {
        let _ = fx.client.tools_call(verb, json!({"name": "leaky", "args": {"email": EMAIL}})).await;
    }
    let rows = fx.query("SELECT request_json || char(10) || stdout_tail || char(10) || stderr_tail || char(10) || COALESCE(error_json, '') FROM call_traces WHERE call_id IN (SELECT id FROM calls WHERE instr(tool_name, '__tool_test__.') = 1)");
    assert!(rows.len() >= 2, "both the test and the run wrote a trace (warm-up rows: {warm_rows}): {rows:#?}");
    for row in &rows {
        assert!(!row.contains(EMAIL), "no raw email in a test/run trace: {row}");
        assert!(row.contains(REDACTION), "a marker stands where the value was: {row}");
    }
    let all = fx.query("SELECT request_json FROM call_traces WHERE call_id IN (SELECT id FROM calls WHERE instr(tool_name, '__tool_test__.') = 1)");
    assert!(all.iter().all(|r| r.contains(r#""email":"***""#)), "the request argument is masked: {all:#?}");
}
