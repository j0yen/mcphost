//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC6 follow-up (review finding Sol PIIR-R6-002) -- Given a tool tagged
//! `pii: ["email"]` that prints and raises `{{ secret.<email> }}` (secret
//! placeholder syntax around its tagged value), When it runs through
//! `host.tool.call` (sync and async), `host.tool.test` and `host.tool.run`
//! with tracing on, Then no sink holds the raw value: placeholder-shaped
//! text spares only its fixed syntax, never the name. A genuine placeholder
//! the secret redaction generated (an argument equal to a tenant secret's
//! value) is stored whole. The untagged tool is the control: the same calls
//! store the raw value.

use crate::ctrace;
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::json;

const EMAIL: &str = "holder@b.io";
const SECRET_VALUE: &str = "hunter2-placeholder-secret";
const SOURCE: &str = "import sys\ndef main(args):\n    p = '{{ secret.' + args['email'] + ' }}'\n    print('out ' + p + ' q=' + args['q'])\n    print('err ' + p, file=sys.stderr)\n    raise ValueError('bad ' + p)\n";

async fn exercise(tag: bool) -> piir::Fixture {
    let fx = piir::start().await;
    fx.client
        .tools_call("host.secret_set", json!({"name": "TOKEN", "value": SECRET_VALUE}))
        .await
        .expect("host.secret_set");
    let props = json!({"email": {"type": "string"}, "q": {"type": "string"}});
    fx.publish_with_props("holder", SOURCE, props, tag.then(|| json!(["email"]))).await.expect("publish");
    fx.warm("holder").await;
    let args = json!({"email": EMAIL, "q": SECRET_VALUE});
    let err = fx.call("holder", args.clone()).await.expect_err("the tool raises");
    assert!(err.message.contains(&format!("{{{{ secret.{EMAIL} }}}}")), "the tool ran on the value: {err:?}");
    let queued = fx.run_async("holder", args.clone()).await;
    assert_eq!(queued["status"], "error", "the async run ran and failed: {queued}");
    for verb in ["host.tool_test", "host.tool_run"] {
        let _ = fx.client.tools_call(verb, json!({"name": "holder", "args": args})).await;
    }
    fx
}

#[tokio::test]
async fn piir_ac19_a_tagged_value_inside_placeholder_syntax_is_redacted() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;

    // Control: untagged, the placeholder-shaped text keeps the value.
    let base = exercise(false).await;
    let held = base.sinks().holding(EMAIL);
    println!("piir_ac19: untagged, sinks holding the value: {held:?}");
    assert!(held.contains(&"CallTrace") && held.contains(&"CallErrorSummary"), "premise: the raw value is stored: {held:?}");

    let fx = exercise(true).await;
    let sinks = fx.sinks();
    println!("piir_ac19: tagged, sinks holding the value: {:?}", sinks.holding(EMAIL));
    assert!(sinks.holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {sinks:#?}");
    let traces = sinks.text_of("CallTrace");
    assert!(traces.contains(&format!("out {REDACTION}")), "the marker stands where the placeholder-shaped value was: {traces}");
    // The secret redaction's own placeholder for a non-tagged secret survives the PII pass.
    assert!(traces.contains("{{ secret.TOKEN }}"), "the generated placeholder is stored whole: {traces}");
    assert!(!traces.contains(SECRET_VALUE), "the secret value is never stored: {traces}");
}
