//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (`tools.test_verdict`) -- Given a `jq` tool tagged
//! `pii: ["email"]` whose result sets `verdict` to its `email` (and an `echo`
//! tool whose echoed arguments carry a `verdict` holding it), When
//! `host.tool.test` dry-runs it, Then `tools.test_verdict`
//! (`LogSink::TestVerdict`) holds neither the raw nor an encoded value while
//! the caller's result still carries it, and a tagged tool's host-given
//! `pass` is still stored as `pass`. The untagged tools are the control: the
//! same dry runs store the tool's verdict exactly as before the sink was
//! registered.

use crate::common::{McpClient, TempDataDir, TestServer, extract_structured, signup};
use crate::piir;

use mcphost::kinds::KindRegistry;
use mcphost::logsink::REDACTION;
use serde_json::{Value, json};

const EMAIL: &str = "verdict@b.io";

/// The forms of `value` a stored verdict must not hold: raw, and the two
/// percent encodings (`@` and `.` encoded).
fn forms(value: &str) -> [String; 3] {
    [value.to_string(), value.replace('@', "%40"), value.replace('@', "%40").replace('.', "%2E")]
}

/// A server with `echo` and the host-side kinds (`jq` among them): both
/// return the tool's own output as the dry run's result, so the tool sets
/// its own `verdict`. No sandbox needed.
async fn start() -> piir::Fixture {
    let mut kinds = KindRegistry::with_builtin();
    mcphost::kinds::register_host_side_kinds(&mut kinds);
    let server = TestServer::start_with_kinds(kinds).await;
    let (ns, key) = signup(&server.base_url, "piir verdict tenant").await;
    let client = McpClient::with_bearer(&server.base_url, &key);
    piir::Fixture::from_parts(server, client, ns, TempDataDir::new())
}

async fn publish(fx: &piir::Fixture, name: &str, kind: &str, spec: Value, tag: bool) {
    let mut args = json!({"name": name, "kind": kind, "spec": spec});
    if tag {
        args["pii"] = json!(["email"]);
    }
    let out = fx.client.tools_call("host.tool_publish", args).await.map(|v| extract_structured(&v));
    assert!(out.as_ref().is_ok_and(|v| v["ok"] != json!(false)), "publish {name}: {out:?}");
}

/// Publishes the three tools: `jq` setting `verdict` to its `email`, `echo`
/// echoing a `verdict` that holds it, and `jq` that sets no verdict (the
/// host's default `pass`).
async fn tools(fx: &piir::Fixture, tag: bool) {
    let email_schema = json!({"type": "object", "properties": {"email": {"type": "string"}}});
    publish(fx, "jqverdict", "jq", json!({"program": "{verdict: .email, seen: .email}", "args_schema": email_schema}), tag).await;
    let echo_schema = json!({"type": "object", "properties": {"email": {"type": "string"}, "verdict": {"type": "string"}}});
    publish(fx, "echoverdict", "echo", json!({"schema": echo_schema}), tag).await;
    publish(fx, "jqpass", "jq", json!({"program": "{seen: .email}", "args_schema": email_schema}), tag).await;
}

/// `host.tool.test` of `name`; the caller's result keeps the verdict the tool set.
async fn dry_run(fx: &piir::Fixture, name: &str, args: Value) -> Value {
    let out = fx.client.tools_call("host.tool_test", json!({"name": name, "args": args})).await.map(|v| extract_structured(&v));
    out.unwrap_or_else(|e| panic!("host.tool_test {name}: {e:?}"))
}

fn stored(fx: &piir::Fixture, name: &str) -> String {
    let rows = fx.query(&format!("SELECT test_verdict FROM tools WHERE name = '{name}' AND test_verdict IS NOT NULL"));
    assert_eq!(rows.len(), 1, "{name} has one stored verdict: {rows:?}");
    rows[0].clone()
}

async fn run_all(fx: &piir::Fixture) {
    let got = dry_run(fx, "jqverdict", json!({"email": EMAIL})).await;
    assert_eq!(got["verdict"], json!(EMAIL), "the caller's result keeps the tool's verdict: {got}");
    let got = dry_run(fx, "echoverdict", json!({"email": EMAIL, "verdict": format!("bad {EMAIL}")})).await;
    assert_eq!(got["verdict"], json!(format!("bad {EMAIL}")), "{got}");
    let got = dry_run(fx, "jqpass", json!({"email": EMAIL})).await;
    assert_eq!(got["verdict"], json!("pass"), "{got}");
}

#[tokio::test]
async fn piir_ac21_an_untagged_tool_stores_the_verdict_it_set() {
    let fx = start().await;
    tools(&fx, false).await;
    run_all(&fx).await;
    // The control: the dry run reaches the writer and the tool's verdict is
    // stored as it set it.
    assert_eq!(stored(&fx, "jqverdict"), EMAIL);
    assert_eq!(stored(&fx, "echoverdict"), format!("bad {EMAIL}"));
    assert_eq!(stored(&fx, "jqpass"), "pass");
    assert!(fx.sinks().holding(EMAIL).contains(&"TestVerdict"), "premise: the untagged dry run stores the value as its verdict");
}

#[tokio::test]
async fn piir_ac21_a_tagged_tool_set_verdict_is_redacted() {
    let fx = start().await;
    tools(&fx, true).await;
    run_all(&fx).await;
    let jq = stored(&fx, "jqverdict");
    let echo = stored(&fx, "echoverdict");
    println!("piir_ac21 (tagged): jqverdict={jq} echoverdict={echo}");
    for form in forms(EMAIL) {
        assert!(!jq.contains(&form) && !echo.contains(&form), "tools.test_verdict holds {form}: {jq} / {echo}");
    }
    assert_eq!(jq, REDACTION);
    assert_eq!(echo, format!("bad {REDACTION}"), "the text around the value survives");
    assert_eq!(stored(&fx, "jqpass"), "pass", "the host's own verdict is stored as is");
    let sinks = fx.sinks();
    assert!(sinks.holding(EMAIL).is_empty(), "no sink holds {EMAIL}: {sinks:#?}");
    assert!(sinks.text_of("TestVerdict").contains(REDACTION), "{sinks:#?}");
}
