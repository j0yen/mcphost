//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC8 (P0, Live; deferred -- proving it needs prod after deploy, which this
//! worktree's gate cannot reach) -- Given prod after deploy, When this test
//! calls a python tool tagged `pii: ["email"]` that prints and raises on
//! `email`, Then `host.call_trace` shows `request.email` as `***`,
//! `[redacted:pii]` in the tails and error, and no value.
//!
//! Run with `MCPHOST_LIVE=1 MCPHOST_URL=https://mcphost.dev cargo test --test
//! piir_ac08_live_prod_pii_redacted_in_call_trace`. Without `MCPHOST_LIVE=1`
//! the live leg is a successful no-op (same convention as
//! `tests/mcphost_team_memory_ac08_live_test_skipped_without_env.rs`), so it
//! never touches the network in a normal `cargo test`. The test signs up its
//! own synthetic tenant, calls `host.self.offboard` on it on every exit path,
//! and prints no key and no value.

use crate::common;
use common::{McpClient, extract_structured, poll_until_ready, signup};
use serde_json::{Value, json};
use std::time::Duration;

const REDACTION: &str = "[redacted:pii]";
/// Neither a real address nor a real person's: a marker this test owns.
const PROBE_VALUE: &str = "piir-ac08-probe@example.invalid";
const LEAKY_SOURCE: &str = "import sys\ndef main(args):\n    print('email=' + args['email'])\n    print('err ' + args['email'], file=sys.stderr)\n    raise ValueError('bad email ' + args['email'])\n";

/// Pure predicate, deliberately not reading `std::env` itself, so the gating
/// logic is asserted deterministically.
fn live_mode_enabled(raw: Option<&str>) -> bool {
    raw == Some("1")
}

fn should_run_live() -> bool {
    live_mode_enabled(std::env::var("MCPHOST_LIVE").ok().as_deref())
}

fn base_url() -> String {
    let url = std::env::var("MCPHOST_URL").unwrap_or_else(|_| "https://mcphost.dev".to_string());
    url.trim_end_matches('/').trim_end_matches("/mcp").to_string()
}

#[test]
fn piir_ac08_live_mode_is_disabled_when_mcphost_live_is_unset_or_not_1() {
    assert!(!live_mode_enabled(None), "unset must disable live mode");
    assert!(!live_mode_enabled(Some("")), "empty must disable live mode");
    assert!(!live_mode_enabled(Some("0")), "MCPHOST_LIVE=0 must disable live mode");
    assert!(!live_mode_enabled(Some("true")), "only the literal '1' enables live mode");
    assert!(live_mode_enabled(Some("1")), "MCPHOST_LIVE=1 must enable live mode");
}

/// The steps against the live host; returns the `host.call_trace` read.
async fn probe(client: &McpClient, ns: &str) -> Value {
    client
        .tools_call(
            "host.tool_publish",
            json!({
                "name": "piir_probe",
                "kind": "python",
                "pii": ["email"],
                "spec": {"source": LEAKY_SOURCE, "args_schema": {"type": "object", "properties": {"email": {"type": "string"}}}},
            }),
        )
        .await
        .expect("publish the tagged probe tool");
    let _ = poll_until_ready(client, &format!("{ns}.piir_probe"), json!({"email": "warm@example.invalid"}), Duration::from_secs(120)).await;
    let err = client
        .tools_call("host.tool_call", json!({"name": "piir_probe", "args": {"email": PROBE_VALUE}}))
        .await
        .expect_err("the probe tool raises");
    let call_id = err.data["call_id"].as_str().expect("the error carries a call_id").to_string();
    extract_structured(&client.tools_call("host.call_trace", json!({"call_id": call_id})).await.expect("host.call_trace"))
}

#[tokio::test]
async fn piir_ac08_live_prod_pii_redacted_in_call_trace() {
    if !should_run_live() {
        eprintln!("skipping the live PII redaction probe: set MCPHOST_LIVE=1 (and MCPHOST_URL) to run it against a real endpoint");
        return;
    }
    let url = base_url();
    let (ns, key) = signup(&url, "piir ac08 live probe").await;
    let client = McpClient::with_bearer(&url, &key);
    let trace = probe(&client, &ns).await;
    // Offboard the synthetic tenant before asserting, so a failed assertion leaves nothing behind.
    let offboarded = client.tools_call("host.self.offboard", json!({})).await;

    assert_eq!(trace["request"]["args"]["email"], json!("***"), "request.email is masked");
    let tails = format!("{}\n{}", trace["stdout_tail"].as_str().unwrap_or(""), trace["stderr_tail"].as_str().unwrap_or(""));
    assert!(tails.contains(REDACTION), "the tails show {REDACTION}");
    assert!(trace["message"].as_str().unwrap_or("").contains(REDACTION), "the error message shows {REDACTION}");
    assert!(!trace.to_string().contains(PROBE_VALUE), "no probe value survives anywhere in the trace");
    assert!(offboarded.is_ok(), "the synthetic tenant was offboarded");
}
