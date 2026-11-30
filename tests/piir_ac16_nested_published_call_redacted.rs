//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding PIIR-RETEST-001, end to end) -- Given an
//! UNtagged python child that prints and raises on its `email` input and a
//! chain parent that forwards its own `email` to that child, When the parent
//! is tagged `pii: ["email"]` and called, Then the child really executes and
//! no sink of the child (trace, log, error summary) holds the raw value, and
//! the parent's own rows still redact after the child returns. The untagged
//! parent is the control: the same child persists the raw value.

use crate::ctrace;
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::json;

const EMAIL: &str = "nested.a@b.io";

/// `ok|error_summary` of every call row of the tool `local`.
fn call_rows(fx: &piir::Fixture, local: &str) -> Vec<String> {
    fx.query(&format!("SELECT ok || '|' || COALESCE(error_summary, '') FROM calls WHERE tool_name = '{local}'"))
}

async fn run(tag_parent: bool) -> piir::Fixture {
    let fx = piir::start_chain().await;
    fx.publish("child", piir::LEAKY_SOURCE, None).await.expect("publish untagged child");
    fx.publish_chain("parent", "child", tag_parent.then(|| json!(["email"]))).await.expect("publish parent");
    fx.warm("child").await;
    let err = fx.call("parent", json!({"email": EMAIL})).await.expect_err("the child raises, so the chain fails");
    // The caller-facing error is not redacted.
    assert!(err.message.contains(EMAIL), "caller-facing chain error: {err:?}");
    println!("piir_ac16 calls (tagged={tag_parent}): {:#?}", all_calls(&fx));
    fx
}

fn all_calls(fx: &piir::Fixture) -> Vec<String> {
    fx.query("SELECT tool_name || '|ok=' || ok || '|' || COALESCE(outcome, '') || '|step=' || COALESCE(step_tool, '') || '|' || COALESCE(error_summary, '') FROM calls ORDER BY id")
}

#[tokio::test]
async fn piir_ac16_tagged_parent_redacts_untagged_child_sinks() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;

    // Control: an untagged parent leaves the raw value in the child's sinks.
    let base = run(false).await;
    let child_calls = call_rows(&base, "child");
    assert!(
        child_calls.iter().any(|r| r.starts_with("0|") && r.contains(&format!("bad email {EMAIL}"))),
        "premise: the child call really ran with the nested value and failed on it: {child_calls:?}"
    );
    let held = base.sinks().holding(EMAIL);
    assert!(
        held.contains(&"CallTrace") || held.contains(&"ToolLog") || held.contains(&"CallErrorSummary"),
        "premise: with an untagged parent the child persists the raw value: {held:?}"
    );

    // Candidate: the tagged parent's set reaches the child.
    let fx = run(true).await;
    let child_calls = call_rows(&fx, "child");
    assert!(
        child_calls.iter().any(|r| r.starts_with("0|") && r.contains(&format!("bad email {REDACTION}"))),
        "the child call really ran with the nested value and failed on it: {child_calls:?}"
    );
    let parent_calls = call_rows(&fx, "parent");
    assert!(!parent_calls.is_empty(), "the parent call row exists: {parent_calls:?}");
    let sinks = fx.sinks();
    println!("piir_ac16: untagged parent held {held:?}; tagged parent holds {:?}", sinks.holding(EMAIL));
    assert!(sinks.holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {sinks:#?}");
    assert!(
        sinks.text_of("CallTrace").contains(REDACTION),
        "the child's trace shows the marker where the value was: {sinks:#?}"
    );
    // The parent's own rows stay redacted after the child returned.
    for row in parent_calls.iter().chain(child_calls.iter()) {
        assert!(!row.contains(EMAIL), "call row holds the raw value: {row}");
    }
    let parent_rows = fx.query("SELECT error_summary FROM calls WHERE error_summary IS NOT NULL AND tool_name = 'parent'");
    assert!(!parent_rows.is_empty() && parent_rows.iter().all(|r| !r.contains(EMAIL)), "parent error summary: {parent_rows:?}");
}
