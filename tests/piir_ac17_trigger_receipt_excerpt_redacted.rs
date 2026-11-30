//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! Review finding PIIR-R5-002 -- Given a trigger on a tool tagged
//! `pii: ["email"]` whose result (an echo) or error (a python raise) carries
//! the trigger's `email`, When the trigger fires, Then the receipt's
//! `trigger_receipts.output_excerpt` holds the marker and neither the raw nor
//! the percent-encoded value. The untagged tools are the control: the same
//! receipts carry the raw value.

use crate::common::{McpClient, TempDataDir, TestServer, extract_structured, python_kind_registry, signup_and_make_pro};
use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::json;
use std::time::{Duration, Instant};

const EMAIL: &str = "trig.receipt@b.io";
const ENCODED: &str = "trig.receipt%40b.io";

async fn start() -> piir::Fixture {
    let envs = TempDataDir::new();
    let server = TestServer::start_with_kinds(python_kind_registry(&envs.0)).await;
    let (ns, key, _) = signup_and_make_pro(&server, "piir receipt tenant", "cus_piir_ac17").await;
    let client = McpClient::with_bearer(&server.base_url, &key);
    piir::Fixture::from_parts(server, client, ns, envs)
}

/// Sets a trigger on `tool`, fires it once and returns `status|output_excerpt`
/// of its receipt, read from the database file.
async fn fire_once(fx: &piir::Fixture, tool: &str) -> String {
    let set = extract_structured(
        &fx.client
            .tools_call("host.trigger.set", json!({"tool": tool, "schedule": "*/5 * * * *", "args": {"email": EMAIL}}))
            .await
            .expect("trigger.set"),
    );
    let trigger_id = set["id"].as_str().expect("trigger id").to_string();
    fx.client.tools_call("host.trigger.fire", json!({"id": trigger_id})).await.expect("trigger.fire");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let rows = fx.query(&format!(
            "SELECT status || '|' || output_excerpt FROM trigger_receipts WHERE trigger_id = '{trigger_id}'"
        ));
        if let Some(row) = rows.into_iter().next() {
            return row;
        }
        assert!(Instant::now() < deadline, "the receipt for {tool} never appeared");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `(echo receipt, python receipt)` for tools tagged or not.
async fn receipts(tagged: bool) -> (String, String) {
    let fx = start().await;
    let pii = tagged.then(|| json!(["email"]));
    let mut echo = json!({
        "name": "echoer",
        "kind": "echo",
        "spec": {"schema": {"type": "object", "properties": {"email": {"type": "string"}}}},
    });
    if let Some(pii) = &pii {
        echo["pii"] = pii.clone();
    }
    fx.client.tools_call("host.tool_publish", echo).await.expect("publish echoer");
    fx.publish("leaky", piir::LEAKY_SOURCE, pii).await.expect("publish leaky");
    fx.warm("leaky").await;
    let echoed = fire_once(&fx, "echoer").await;
    let raised = fire_once(&fx, "leaky").await;
    println!("piir_ac17 (tagged={tagged}): echo receipt {echoed:?}; python receipt {raised:?}");
    assert!(echoed.starts_with("done|"), "the echo run succeeded: {echoed}");
    assert!(!raised.starts_with("done|"), "the python run failed on the value: {raised}");
    (echoed, raised)
}

#[tokio::test]
async fn piir_ac17_a_tagged_value_never_reaches_a_trigger_receipt() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    // Control: untagged tools leave the raw value in both receipts.
    let (echoed, raised) = receipts(false).await;
    assert!(echoed.contains(EMAIL), "premise: the echo result reaches the receipt: {echoed}");
    assert!(raised.contains(&format!("bad email {EMAIL}")), "premise: the python error reaches the receipt: {raised}");

    let (echoed, raised) = receipts(true).await;
    for receipt in [&echoed, &raised] {
        assert!(!receipt.contains(EMAIL) && !receipt.contains(ENCODED), "the receipt holds the value: {receipt}");
        assert!(receipt.contains(REDACTION), "the receipt shows the marker: {receipt}");
    }
    assert!(raised.contains(&format!("bad email {REDACTION}")), "{raised}");
}
