//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding PIIR-002) -- Given a tool whose tagged
//! argument is a number that also appears as a JSON number in a stored error
//! (a source line), When the call fails, Then every persisted JSON column
//! still parses, the number is masked and the unrelated fields survive.

use crate::piir;
use crate::ctrace;

use mcphost::logsink::{LogSink, PiiSet, REDACTION};
use mcphost::sandbox;
use serde_json::{Value, json};

/// Raises on line 100, so a failed call stores `"line": 100` as a JSON number.
fn source_raising_on_line_100() -> String {
    let mut src = String::from("def main(args):\n");
    while src.matches('\n').count() < 99 {
        src.push_str("    pass\n");
    }
    src.push_str("    raise ValueError('boom')\n");
    src
}

#[test]
fn piir_ac10_value_level_redaction_keeps_documents_valid() {
    let set = PiiSet::from_args(&["n".to_string()], &json!({"n": 123}));
    for sink in LogSink::ALL {
        let out = sink.write_through_json_with(&set, r#"{"received":123,"detail":"keep","nested":{"k":[123,4567]}}"#);
        let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{sink}: {out}: {e}"));
        assert_eq!(v["received"], json!(REDACTION), "{out}");
        assert_eq!(v["detail"], json!("keep"), "{out}");
        assert_eq!(v["nested"]["k"][1], json!(4567), "{out}");
    }
}

#[tokio::test]
async fn piir_ac10_numeric_tag_leaves_every_persisted_json_column_parseable() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let _switch = ctrace::trace_switch().await;
    let props = json!({"n": {"type": "integer"}});
    let source = source_raising_on_line_100();

    let base = piir::start().await;
    base.publish_with_props("lined", &source, props.clone(), None).await.expect("publish untagged");
    base.warm("lined").await;
    base.call("lined", json!({"n": 100})).await.expect_err("raises");
    let baseline = base.query("SELECT error_json FROM call_traces WHERE error_json LIKE '%\"line\":100%'");
    assert!(!baseline.is_empty(), "premise: an untagged failure stores the line as a JSON number");

    let fx = piir::start().await;
    fx.publish_with_props("lined", &source, props, Some(json!(["n"]))).await.expect("publish tagged");
    fx.warm("lined").await;
    fx.call("lined", json!({"n": 100})).await.expect_err("raises");
    let run = fx.run_async("lined", json!({"n": 100})).await;
    assert_eq!(run["status"], json!("error"), "{run}");

    let columns = [
        ("call_traces.request_json", "SELECT request_json FROM call_traces"),
        ("call_traces.error_json", "SELECT error_json FROM call_traces WHERE error_json IS NOT NULL"),
        ("runs.error_data_json", "SELECT error_data_json FROM runs WHERE error_data_json IS NOT NULL"),
    ];
    for (name, sql) in columns {
        for text in fx.query(sql) {
            serde_json::from_str::<Value>(&text).unwrap_or_else(|e| panic!("{name} no longer parses ({e}): {text}"));
        }
    }
    // Only the calls that carried the tagged argument (the warm-up call carries none).
    let errors = fx.query("SELECT error_json FROM call_traces WHERE error_json IS NOT NULL AND request_json LIKE '%\"n\":\"***\"%'");
    assert!(!errors.is_empty(), "the failed call stored an error");
    for text in &errors {
        let v: Value = serde_json::from_str(text).expect("parses");
        assert_ne!(v["line"], json!(100), "the tagged number is masked: {text}");
        assert!(v["message"].as_str().unwrap_or("").contains("boom"), "unrelated fields survive: {text}");
    }
}
