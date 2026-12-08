//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! Review finding PIIR-R5-002 -- Given a trigger on a tool tagged
//! `pii: ["email"]` whose result (an echo) or error (an http upstream that
//! answers 500 echoing the request) carries the trigger's `email`, When the
//! trigger fires, Then the receipt's `trigger_receipts.output_excerpt` holds
//! the marker and neither the raw nor the percent-encoded value. The
//! untagged tools are the control: the same receipts carry the raw value.

use crate::common::{McpClient, TempDataDir, TestServer, extract_structured, http_kind_registry, signup_and_make_pro};
use crate::piir;

use mcphost::logsink::REDACTION;
use serde_json::json;
use std::time::{Duration, Instant};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const EMAIL: &str = "trig.receipt@b.io";
const ENCODED: &str = "trig.receipt%40b.io";

/// A 500 whose body repeats the request body and the value percent-encoded.
async fn echoing_upstream() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &Request| {
            let body = String::from_utf8_lossy(&req.body).to_string();
            ResponseTemplate::new(500).set_body_string(format!("upstream failed: request={body} query=email%3D{ENCODED}"))
        })
        .mount(&upstream)
        .await;
    upstream
}

async fn start() -> piir::Fixture {
    let server = TestServer::start_with_kinds(http_kind_registry()).await;
    let (ns, key, _) = signup_and_make_pro(&server, "piir receipt tenant", "cus_piir_ac17").await;
    let client = McpClient::with_bearer(&server.base_url, &key);
    piir::Fixture::from_parts(server, client, ns, TempDataDir::new())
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
    let deadline = Instant::now() + Duration::from_secs(30);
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

/// `(echo receipt, http receipt)` for tools tagged or not.
async fn receipts(url: &str, tagged: bool) -> (String, String) {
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
    fx.publish_http("upstream", url, pii).await.expect("publish upstream");
    let echoed = fire_once(&fx, "echoer").await;
    let failed = fire_once(&fx, "upstream").await;
    println!("piir_ac17 (tagged={tagged}): echo receipt {echoed:?}; http receipt {failed:?}");
    assert!(echoed.starts_with("done|"), "the echo run succeeded: {echoed}");
    assert!(!failed.starts_with("done|"), "the http run failed: {failed}");
    (echoed, failed)
}

#[tokio::test]
async fn piir_ac17_a_tagged_value_never_reaches_a_trigger_receipt() {
    let upstream = echoing_upstream().await;
    let url = format!("{}/echo", upstream.uri());

    // Control: untagged tools leave the value in both receipts.
    let (echoed, failed) = receipts(&url, false).await;
    assert!(echoed.contains(EMAIL), "premise: the echo result reaches the receipt: {echoed}");
    assert!(failed.contains(EMAIL), "premise: the upstream error reaches the receipt: {failed}");
    assert!(failed.contains(ENCODED), "premise: so does the percent-encoded form: {failed}");

    let (echoed, failed) = receipts(&url, true).await;
    for receipt in [&echoed, &failed] {
        assert!(!receipt.contains(EMAIL) && !receipt.contains(ENCODED), "the receipt holds the value: {receipt}");
        assert!(receipt.contains(REDACTION), "the receipt shows the marker: {receipt}");
    }
}
