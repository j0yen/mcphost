//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding Sol PIIR-R11-001) -- Given a python tool
//! tagged `pii: ["email"]` that returns its `email` as a top-level key and as
//! a nested key, When it finishes as an async run (and as a chain step),
//! Then `tools.observed_outputs_json` (`LogSink::ObservedOutputs`) holds
//! neither the raw nor an encoded value, the names around it survive, and
//! the caller's `result` still carries the value as its keys. The untagged
//! tool is the control: the same runs store the returned names exactly as
//! before the sink was registered.

use crate::ctrace;
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::{Value, json};

const EMAIL: &str = "keyed@b.io";
const OTHER: &str = "other.keyed@d.io";

/// Returns its `email` as a top-level key and as a key of `nested`.
const KEYER_SOURCE: &str =
    "def main(args):\n    e = args['email']\n    return {e: True, 'nested': {e: 1, 'kept': 'x'}, 'plain': 'x'}\n";

/// The forms of `value` a stored name must not hold: raw, and the two
/// percent encodings (`@` and `.` encoded).
fn forms(value: &str) -> [String; 3] {
    [value.to_string(), value.replace('@', "%40"), value.replace('@', "%40").replace('.', "%2E")]
}

/// The tool's stored `observed_outputs_json`, parsed.
fn observed(fx: &piir::Fixture, tool: &str) -> Value {
    let rows = fx.query(&format!("SELECT observed_outputs_json FROM tools WHERE name = '{tool}' AND observed_outputs_json IS NOT NULL"));
    assert_eq!(rows.len(), 1, "{tool} has one observed_outputs_json: {rows:?}");
    serde_json::from_str(&rows[0]).unwrap_or_else(|e| panic!("observed_outputs_json parses: {e}: {rows:?}"))
}

/// The key map a finished run of [`KEYER_SOURCE`] records, its returned
/// value standing in for `email` as written.
fn keys_for(name: &str) -> Value {
    let pairs = [(name.to_string(), "boolean"), ("nested".to_string(), "object"), (format!("nested.{name}"), "number"), ("nested.kept".to_string(), "string"), ("plain".to_string(), "string")];
    Value::Object(pairs.into_iter().map(|(k, t)| (k, json!(t))).collect())
}

async fn keyer(tag: bool) -> piir::Fixture {
    let fx = piir::start().await;
    fx.publish("keyer", KEYER_SOURCE, tag.then(|| json!(["email"]))).await.expect("publish keyer");
    fx.warm("keyer").await;
    fx
}

/// The finished run: done, and its caller-facing `result` keyed by `email`.
async fn run_done(fx: &piir::Fixture, email: &str) {
    let run = fx.run_async("keyer", json!({"email": email})).await;
    assert_eq!(run["status"], json!("done"), "{run}");
    assert_eq!(run["result"][email], json!(true), "the caller's result keeps the value as a key: {run}");
    assert_eq!(run["result"]["nested"][email], json!(1), "and as a nested key: {run}");
}

#[tokio::test]
async fn piir_ac20_an_untagged_tool_stores_its_returned_names_as_before() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;
    let fx = keyer(false).await;
    run_done(&fx, EMAIL).await;
    run_done(&fx, OTHER).await;

    // The control: the run reaches the writer and the name is stored raw,
    // exactly the map the writer stored before the sink was registered
    // (the union of both runs' shapes).
    let got = observed(&fx, "keyer");
    println!("piir_ac20 (untagged): {got}");
    let mut want = keys_for(EMAIL);
    want.as_object_mut().expect("object").extend(keys_for(OTHER).as_object().expect("object").clone());
    assert_eq!(got["keys"], want, "{got}");
    assert_eq!(got["runs_sampled"], json!(2), "{got}");
    assert!(fx.sinks().holding(EMAIL).contains(&"ObservedOutputs"), "premise: the untagged run stores the value as a name");
}

#[tokio::test]
async fn piir_ac20_a_tagged_value_returned_as_a_key_is_redacted() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;
    let fx = keyer(true).await;
    run_done(&fx, EMAIL).await;

    let got = observed(&fx, "keyer");
    println!("piir_ac20 (tagged): {got}");
    let text = got.to_string();
    for form in forms(EMAIL) {
        assert!(!text.contains(&form), "observed_outputs_json holds {form}: {text}");
    }
    // The names around the value survive; the value is the marker.
    assert_eq!(got["keys"], keys_for(REDACTION), "{got}");
    assert!(fx.sinks().holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {:#?}", fx.sinks());

    // A second run with another value adds no name: both values are the
    // one marker, so the stored names stay bounded.
    run_done(&fx, OTHER).await;
    let got = observed(&fx, "keyer");
    let text = got.to_string();
    for form in forms(EMAIL).iter().chain(forms(OTHER).iter()) {
        assert!(!text.contains(form.as_str()), "observed_outputs_json holds {form}: {text}");
    }
    assert_eq!(got["keys"], keys_for(REDACTION), "{got}");
    assert_eq!(got["runs_sampled"], json!(2), "{got}");
}

#[tokio::test]
async fn piir_ac20_a_tagged_chain_step_returning_its_value_as_a_key_is_redacted() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;
    for tag in [false, true] {
        let fx = piir::start_chain().await;
        fx.publish("keyer", KEYER_SOURCE, tag.then(|| json!(["email"]))).await.expect("publish keyer");
        fx.publish_chain("parent", "keyer", None).await.expect("publish the untagged parent");
        fx.warm("keyer").await;
        let out = fx.call("parent", json!({"email": EMAIL})).await.expect("the chain runs");
        assert!(out.to_string().contains(EMAIL), "the caller's result carries the value: {out}");

        // The step's finished child run records the step tool's names
        // (`kinds::compose_dispatch`).
        let got = observed(&fx, "keyer");
        println!("piir_ac20 (chain step tagged={tag}): {got}");
        if tag {
            let text = got.to_string();
            for form in forms(EMAIL) {
                assert!(!text.contains(&form), "observed_outputs_json holds {form}: {text}");
            }
            assert_eq!(got["keys"], keys_for(REDACTION), "{got}");
        } else {
            assert_eq!(got["keys"], keys_for(EMAIL), "the control stores the name raw: {got}");
        }
    }
}
