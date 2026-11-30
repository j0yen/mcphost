//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 -- Given the same tool published with `pii: ["email"]`, When called, and
//! called again as an async run, Then every sink of `LogSink` shows
//! `[redacted:pii]` where the untagged call held `a@b.io`, none holds
//! `a@b.io`, the caller's `result` still contains it, and a `host.call_trace`
//! replay refuses naming `email`.

use crate::ctrace;
use crate::piir;

use mcphost::logsink::{LogSink, REDACTION};
use mcphost::sandbox;
use serde_json::json;

const EMAIL: &str = "a@b.io";

/// Prints the value and returns it: a tool whose `result` carries the tagged value.
const ECHO_SOURCE: &str = "import sys\ndef main(args):\n    print('email=' + args['email'])\n    print('err ' + args['email'], file=sys.stderr)\n    return {'echo': args['email']}\n";

#[tokio::test]
async fn piir_ac02_tagged_value_redacted_in_every_sink() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;

    // The untagged baseline: which sinks hold the value without a tag.
    let base = piir::start().await;
    base.publish("leaky", piir::LEAKY_SOURCE, None).await.expect("publish untagged");
    base.warm("leaky").await;
    base.call("leaky", json!({"email": EMAIL})).await.expect_err("raises");
    let baseline = base.sinks().holding(EMAIL);
    assert!(!baseline.is_empty(), "premise: the untagged call persists the value somewhere");

    let fx = piir::start().await;
    let published = fx.publish("leaky", piir::LEAKY_SOURCE, Some(json!(["email"]))).await.expect("publish tagged");
    assert_eq!(published["name"], json!(format!("{}.leaky", fx.ns)), "{published}");
    fx.publish("echoer", ECHO_SOURCE, Some(json!(["email"]))).await.expect("publish tagged echoer");
    fx.warm("leaky").await;
    fx.warm("echoer").await;

    // A synchronous call: the caller's error still carries the value.
    let err = fx.call("leaky", json!({"email": EMAIL})).await.expect_err("raises");
    assert!(err.message.contains(EMAIL), "the caller-facing error is not redacted: {}", err.message);
    let call_id = err.data["call_id"].as_str().expect("call_id").to_string();
    // ... and so does a returned `result`.
    let echoed = fx.call("echoer", json!({"email": EMAIL})).await.expect("echoer returns");
    assert_eq!(echoed["echo"], json!(EMAIL), "the caller's result still contains the value: {echoed}");

    // An async run of the raising tool.
    let run = fx.run_async("leaky", json!({"email": EMAIL})).await;
    assert_eq!(run["status"], json!("error"), "{run}");

    let sinks = fx.sinks();
    println!("piir_ac02: untagged baseline held {baseline:?}; tagged holds {:?}", sinks.holding(EMAIL));
    assert!(sinks.holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {sinks:#?}");
    for name in &baseline {
        assert!(sinks.text_of(name).contains(REDACTION), "{name} shows {REDACTION} where the untagged call held the value: {sinks:#?}");
    }
    // Every sink of the registry is one the test reads.
    let read: Vec<&str> = sinks.named().iter().map(|(n, _)| *n).collect();
    assert_eq!(read, LogSink::names(), "the fixture reads exactly the registry's sinks");
    // The async run's error data is a sink of its own.
    assert!(sinks.text_of("RunError").contains(REDACTION), "runs.error_data_json: {sinks:#?}");

    // The trace API shows the masked request and the marker in the tails.
    let trace = fx.call_trace(&call_id).await.expect("host.call_trace");
    assert_eq!(trace["request"]["args"]["email"], json!("***"), "{trace}");
    assert!(trace["stdout_tail"].as_str().unwrap_or("").contains(&format!("email={REDACTION}")), "{trace}");
    assert!(trace["stderr_tail"].as_str().unwrap_or("").contains(REDACTION), "{trace}");

    // A replay cannot restore the value, and says which argument.
    let refused = fx
        .client
        .tools_call("host.call_trace", json!({"call_id": call_id, "replay": {"args": {"note": "x"}}}))
        .await
        .expect_err("a tagged value cannot be replayed");
    assert_eq!(refused.error_code.as_deref(), Some("replay_needs_secret"), "{refused:?}");
    assert_eq!(refused.data["key"], json!("email"), "the refusal names the argument: {refused:?}");
}

/// Counts its optional tagged `emails`; runs fine on its defaults.
const COUNT_SOURCE: &str = "def main(args):\n    return {'n': len(args.get('emails') or [])}\n";

/// Sol/Claude R7-002: a call tagging more than `MAX_PII_LEAVES` distinct
/// values overflows its set, and its stored request keeps the `{tool, args}`
/// shape, so a replay without the arguments still refuses with
/// `replay_needs_secret` and the tool is not run (on the defaults of its
/// optional argument). The known-bad control (request stored as a bare
/// marker string) replays with empty arguments and runs the tool.
#[tokio::test]
async fn piir_ac02_an_overflowed_set_still_refuses_replay() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;
    let fx = piir::start().await;
    let props = json!({"emails": {"type": "array", "items": {"type": "string"}}, "note": {"type": "string"}});
    fx.publish_with_props("counter", COUNT_SOURCE, props, Some(json!(["emails"]))).await.expect("publish tagged counter");
    let fqn = format!("{}.counter", fx.ns);
    let _ = crate::common::poll_until_ready(&fx.client, &fqn, json!({}), std::time::Duration::from_secs(90)).await;

    let emails: Vec<String> = (0..=mcphost::logsink::MAX_PII_LEAVES).map(|i| format!("person{i}@example.com")).collect();
    let result = fx.call("counter", json!({"emails": emails, "note": "keep"})).await.expect("the call runs");
    assert_eq!(result["n"], json!(emails.len()), "the caller's result is unchanged: {result}");
    let call_id = result["call_id"].as_str().expect("call_id").to_string();
    let sample = emails[emails.len() - 1].as_str();
    assert!(fx.sinks().holding(sample).is_empty(), "no sink holds a tagged value");

    let tested = || fx.query("SELECT CAST(id AS TEXT) FROM calls WHERE instr(tool_name, '__tool_test__') = 1").len();
    let before = tested();
    let refused = fx
        .client
        .tools_call("host.call_trace", json!({"call_id": call_id, "replay": {}}))
        .await
        .expect_err("an overflowed request cannot be replayed without its arguments");
    assert_eq!(refused.error_code.as_deref(), Some("replay_needs_secret"), "{refused:?}");
    assert_eq!(tested(), before, "the tool was not run by the refused replay");
    let trace = fx.call_trace(&call_id).await.expect("host.call_trace");
    assert!(trace["request"].is_object() && trace["request"]["args"].is_object(), "the stored request keeps its shape: {trace}");
}

/// Claude R8-002: tagged values equal to the stored request's own `args`
/// and `tool` keys leave those keys as they are (they are the trace's
/// syntax, not tool data), so the stored request keeps its shape, the
/// `host.call_trace` output still has its `request.args`, and a replay of it
/// refuses with `replay_needs_secret` without running the tool. The
/// known-bad control (the keys redacted as in any JSON column) stores the
/// request without `args`.
#[tokio::test]
async fn piir_ac02_a_tagged_value_naming_the_args_key_still_refuses_replay() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;
    let fx = piir::start().await;
    let props = json!({"emails": {"type": "array", "items": {"type": "string"}}, "note": {"type": "string"}});
    fx.publish_with_props("counter", COUNT_SOURCE, props, Some(json!(["emails"]))).await.expect("publish tagged counter");
    let fqn = format!("{}.counter", fx.ns);
    let _ = crate::common::poll_until_ready(&fx.client, &fqn, json!({}), std::time::Duration::from_secs(90)).await;

    let result = fx.call("counter", json!({"emails": ["args", "tool"], "note": "keep"})).await.expect("the call runs");
    assert_eq!(result["n"], json!(2), "the caller's result is unchanged: {result}");
    let call_id = result["call_id"].as_str().expect("call_id").to_string();
    let trace = fx.call_trace(&call_id).await.expect("host.call_trace");
    assert_eq!(trace["request"]["args"], json!({"emails": "***", "note": "keep"}), "the stored request keeps its shape: {trace}");
    assert!(trace["request"]["tool"].is_string(), "{trace}");

    let tested = || fx.query("SELECT CAST(id AS TEXT) FROM calls WHERE instr(tool_name, '__tool_test__') = 1").len();
    let before = tested();
    let refused = fx
        .client
        .tools_call("host.call_trace", json!({"call_id": call_id, "replay": {}}))
        .await
        .expect_err("a tagged argument cannot be replayed");
    assert_eq!(refused.error_code.as_deref(), Some("replay_needs_secret"), "{refused:?}");
    assert_eq!(refused.data["key"], json!("emails"), "{refused:?}");
    assert_eq!(tested(), before, "the tool was not run by the refused replay");
}
