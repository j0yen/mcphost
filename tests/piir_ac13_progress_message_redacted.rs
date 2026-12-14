//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! AC2 follow-up (review finding F3) -- Given a tool tagged `pii: ["email"]`
//! that reports progress with its email in the message, When it runs as an
//! async run, Then `runs.progress_json` holds `[redacted:pii]` and no email.

use crate::piir;

use mcphost::logsink::REDACTION;
use mcphost::sandbox;
use serde_json::json;
use std::time::{Duration, Instant};

const EMAIL: &str = "a@b.io";
const SOURCE: &str = "import time, mcphost\ndef main(args):\n    mcphost.progress(50, 'working on ' + args['email'])\n    time.sleep(3)\n    return {'ok': True}\n";

#[tokio::test]
async fn piir_ac13_progress_message_redacted() {
    if sandbox::require_user_namespaces_or_ci_skip() {
        println!("{} (CI)", sandbox::USERNS_SKIP_MARKER);
        return;
    }
    let fx = piir::start().await;
    fx.publish("prog", SOURCE, Some(json!(["email"]))).await.expect("publish tagged");
    fx.warm("prog").await;
    let queued = common_enqueue(&fx).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = fx.query("SELECT progress_json FROM runs WHERE progress_json IS NOT NULL");
        if rows.iter().any(|r| r.contains("working on")) {
            for r in &rows {
                assert!(!r.contains(EMAIL), "progress_json holds no email: {r}");
                assert!(r.contains(REDACTION), "progress_json shows the marker: {r}");
            }
            return;
        }
        assert!(Instant::now() < deadline, "progress never persisted for run {queued}: {rows:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn common_enqueue(fx: &piir::Fixture) -> String {
    let queued = crate::common::extract_structured(
        &fx.client.tools_call("host.tool_call", json!({"name": "prog", "args": {"email": EMAIL}, "async": true})).await.expect("enqueue"),
    );
    queued["run_id"].as_str().expect("run_id").to_string()
}
