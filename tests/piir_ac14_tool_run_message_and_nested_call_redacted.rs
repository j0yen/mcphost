//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review findings PIIR-RETEST-001/002) -- Given a tagged
//! tool, When it sends its tagged argument in a message during
//! `host.tool.run`, Then no message row holds the raw value: the scope is
//! armed before the run executes. (The nested-call inheritance of PIIR-RETEST-001
//! is pinned by the `logsink` unit tests `a_nested_scope_*`, and a composed
//! chain child end to end by `piir_ac16_tagged_chain_child_redacts_untagged_parent`.
//! A chain's `host.tool_call` step does not dispatch today (`tool_not_found`),
//! so no end-to-end route re-enters a published call from a chain.)

use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::json;

const EMAIL: &str = "a@b.io";
const MSG_SOURCE: &str = "from mcphost import msg\ndef main(args):\n    msg.send(args['to'], {'note': args['email']})\n    return {'sent': True}\n";

#[tokio::test]
async fn piir_ac14_message_sent_during_tool_run_is_redacted() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let fx = piir::start().await;
    let (ns_b, _key_b) = crate::common::signup(&fx.server.base_url, "piir ac14 recipient").await;
    let props = json!({"email": {"type": "string"}, "to": {"type": "string"}});

    // Premise: an untagged tool's run stores the value in a message.
    fx.publish_with_props("sender_plain", MSG_SOURCE, props.clone(), None).await.expect("publish untagged");
    fx.warm("sender_plain").await;
    let _ = fx.client.tools_call("host.tool_run", json!({"name": "sender_plain", "args": {"email": EMAIL, "to": ns_b}})).await;
    let plain = fx.sinks().message;
    assert!(plain.iter().any(|m| m.contains(EMAIL)), "premise: an untagged run stores the value: {plain:#?}");

    let fx = piir::start().await;
    let (ns_b, _key_b) = crate::common::signup(&fx.server.base_url, "piir ac14 recipient").await;
    fx.publish_with_props("sender", MSG_SOURCE, props, Some(json!(["email"]))).await.expect("publish tagged");
    fx.warm("sender").await;
    let _ = fx.client.tools_call("host.tool_run", json!({"name": "sender", "args": {"email": EMAIL, "to": ns_b}})).await.expect("run");
    let rows = fx.sinks().message;
    assert!(!rows.is_empty(), "the run sent a message");
    for row in &rows {
        assert!(!row.contains(EMAIL), "no raw email in a message sent during host.tool.run: {row}");
    }
    assert!(rows.iter().any(|r| r.contains(REDACTION)), "a marker stands where the value was: {rows:#?}");
}
