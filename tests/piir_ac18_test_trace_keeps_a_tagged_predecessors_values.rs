//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review findings Sol PIIR-R6-001 / Claude R6-002) -- Given
//! an UNtagged chain parent whose first step is a published python
//! predecessor that prints and raises on its `email` input, and whose second
//! step reads `$.prev.result.x` (so `host.tool.test` dry-runs the
//! predecessor), When the predecessor is tagged `pii: ["email"]` and the
//! parent is tested with tracing on, Then the predecessor really executes and
//! the parent's stored test trace (request, stdout, stderr, error) and every
//! other sink hold no raw value: one redaction scope spans the test's
//! execution and its recording, so what the predecessor arms is still armed
//! when the trace is written. The untagged predecessor is the control: the
//! same test stores the raw value.
//!
//! `host.tool.run` has no route to a composed child: a chain does not
//! implement `tool_run` (`tool_run_unsupported`) and the run's context
//! carries no composition, so no child's tags can be learned there. That is
//! pinned below: the run is refused and no child output reaches its trace.

use crate::common::extract_structured;
use crate::ctrace;
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::{Value, json};

const EMAIL: &str = "dry.pred@b.io";
const READER_SOURCE: &str = "def main(args):\n    return {'ok': True}\n";

/// The parent's own `host.tool.test` trace rows, every text column joined.
fn parent_test_traces(fx: &piir::Fixture) -> Vec<String> {
    fx.query(
        "SELECT request_json || char(10) || stdout_tail || char(10) || stderr_tail || char(10) || COALESCE(error_json, '') \
         FROM call_traces WHERE call_id IN (SELECT id FROM calls WHERE tool_name = '__tool_test__.parent') ORDER BY call_id",
    )
}

/// A fixture holding the parent, its predecessor `child` (tagged or not) and
/// the untagged `reader` step, after one traced `host.tool.test` of the parent.
async fn tested(tag_child: bool) -> (piir::Fixture, Value) {
    let fx = piir::start_chain().await;
    fx.publish("child", piir::LEAKY_SOURCE, tag_child.then(|| json!(["email"]))).await.expect("publish child");
    fx.publish("reader", READER_SOURCE, None).await.expect("publish reader");
    fx.client
        .tools_call(
            "host.tool_publish",
            json!({
                "name": "parent",
                "kind": "chain",
                "spec": {"steps": [
                    {"tool": "child", "args": {"email": "$.input.email"}},
                    {"tool": "reader", "args": {"email": "$.prev.result.x"}},
                ]},
            }),
        )
        .await
        .expect("publish the untagged parent");
    fx.warm("child").await;
    let result = fx
        .client
        .tools_call("host.tool_test", json!({"name": "parent", "args": {"email": EMAIL}}))
        .await
        .map(|v| extract_structured(&v))
        .expect("host.tool_test answers");
    println!("piir_ac18 (child tagged={tag_child}): host.tool_test -> {result}");
    // The predecessor ran on the value: the caller-facing report is not redacted.
    assert!(
        result.to_string().contains(&format!("bad email {EMAIL}")),
        "the dry run executed the predecessor on the value: {result}"
    );
    println!("piir_ac18 (child tagged={tag_child}): parent test traces {:#?}", parent_test_traces(&fx));
    (fx, result)
}

#[tokio::test]
async fn piir_ac18_a_tagged_predecessor_redacts_the_untagged_parents_test_trace() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;

    // Control: an untagged predecessor, so nothing in the tree is tagged.
    let (base, _) = tested(false).await;
    let traces = parent_test_traces(&base);
    assert!(!traces.is_empty(), "premise: the parent's test wrote a trace");
    assert!(
        traces.iter().any(|t| t.contains(&format!("email={EMAIL}"))),
        "premise: the predecessor's stdout reached the parent's test trace raw: {traces:#?}"
    );
    let held = base.sinks().holding(EMAIL);
    println!("piir_ac18: untagged predecessor, sinks holding the value: {held:?}");
    assert!(held.contains(&"CallTrace"), "premise: the raw value is stored: {held:?}");

    // Candidate: the predecessor's tags stay armed through the recording.
    let (fx, _) = tested(true).await;
    let sinks = fx.sinks();
    println!("piir_ac18: tagged predecessor, sinks holding the value: {:?}", sinks.holding(EMAIL));
    assert!(sinks.holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {sinks:#?}");
    let traces = parent_test_traces(&fx);
    assert!(!traces.is_empty(), "the parent's test wrote a trace");
    assert!(
        traces.iter().any(|t| t.contains(&format!("email={REDACTION}"))),
        "the predecessor's stdout shows the marker where its value was: {traces:#?}"
    );
    let requests = fx.query(
        "SELECT request_json FROM call_traces WHERE call_id IN (SELECT id FROM calls WHERE tool_name = '__tool_test__.parent')",
    );
    assert!(requests.iter().all(|r| r.contains(r#""email":"***""#)), "the parent's request argument is masked: {requests:#?}");

    // `host.tool.run` cannot reach a composed child: refused before any step.
    let ran = fx.client.tools_call("host.tool_run", json!({"name": "parent", "args": {"email": EMAIL}})).await;
    let err = ran.expect_err("a chain does not implement host.tool.run");
    assert_eq!(err.error_code.as_deref(), Some("tool_run_unsupported"), "{err:?}");
    let tails = fx.query(
        "SELECT stdout_tail || stderr_tail FROM call_traces WHERE call_id IN \
         (SELECT id FROM calls WHERE tool_name = '__tool_test__.parent') ORDER BY call_id DESC LIMIT 1",
    );
    assert!(tails.iter().all(|t| !t.contains("email=") && !t.contains("err ")), "no child output in the run's trace: {tails:#?}");
}
