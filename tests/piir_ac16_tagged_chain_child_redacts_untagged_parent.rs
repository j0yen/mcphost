//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding PIIR-R5-003) -- Given an UNtagged chain
//! parent whose one step is a published python child that prints and raises
//! on its `email` input, When the child is tagged `pii: ["email"]` and the
//! parent is called (sync, then async), Then the child really executes and no
//! sink holds the raw value: the child's tagged values join the call's set
//! when the step resolves it and stay armed while the parent persists the
//! child's error (its trace, error summary, run error). The untagged child is
//! the control: the same calls persist the raw value.

use crate::ctrace;
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::{Value, json};

const EMAIL: &str = "chain.child@b.io";

/// The sync error the caller saw and the async run's `host.runs.get`.
async fn run(tag_child: bool) -> (piir::Fixture, Value) {
    let fx = piir::start_chain().await;
    fx.publish("child", piir::LEAKY_SOURCE, tag_child.then(|| json!(["email"]))).await.expect("publish child");
    fx.publish_chain("parent", "child", None).await.expect("publish the untagged parent");
    fx.warm("child").await;
    let err = fx.call("parent", json!({"email": EMAIL})).await.expect_err("the child raises, so the chain fails");
    // The child step ran with the value: the caller-facing error is not redacted.
    assert!(err.message.starts_with("step 1 ('child'): "), "the failing step is the child: {err:?}");
    assert!(err.message.contains(&format!("bad email {EMAIL}")), "the child ran on the value: {err:?}");
    let queued = fx.run_async("parent", json!({"email": EMAIL})).await;
    assert_eq!(queued["status"], "error", "the async chain ran and failed on the child: {queued}");
    println!(
        "piir_ac16 (child tagged={tag_child}): calls {:#?}",
        fx.query("SELECT tool_name || '|ok=' || ok || '|' || COALESCE(error_summary, '') FROM calls ORDER BY id")
    );
    (fx, queued)
}

fn parent_rows(fx: &piir::Fixture) -> Vec<String> {
    fx.query("SELECT COALESCE(error_summary, '') FROM calls WHERE tool_name = 'parent'")
}

#[tokio::test]
async fn piir_ac16_a_tagged_chain_child_redacts_the_untagged_parent() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;

    // Control: an untagged child, so nothing in the tree is tagged.
    let (base, _) = run(false).await;
    let held = base.sinks().holding(EMAIL);
    println!("piir_ac16: untagged child, sinks holding the value: {held:?}");
    assert!(
        parent_rows(&base).iter().any(|r| r.contains(&format!("bad email {EMAIL}"))),
        "premise: the parent's error summary carries the child's raw value: {:?}",
        parent_rows(&base)
    );
    assert!(held.contains(&"RunError"), "premise: the async parent's run error carries the raw value: {held:?}");

    // Candidate: the tagged child's value is redacted wherever the parent persists it.
    let (fx, _) = run(true).await;
    let sinks = fx.sinks();
    println!("piir_ac16: tagged child, sinks holding the value: {:?}", sinks.holding(EMAIL));
    assert!(sinks.holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {sinks:#?}");
    let rows = parent_rows(&fx);
    assert!(
        rows.iter().any(|r| r.contains(&format!("bad email {REDACTION}"))),
        "the parent's error summary shows the marker where the child's value was: {rows:?}"
    );
    assert!(sinks.text_of("RunError").contains(REDACTION), "the async run error shows the marker: {sinks:#?}");
    assert!(sinks.text_of("CallTrace").contains(REDACTION), "the parent's trace shows the marker: {sinks:#?}");
}
