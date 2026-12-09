//! PRD-mcphost-queue-primitive-v2
//! AC8 (P0, Live) -- Given a tenant on the host named by `MCPHOST_URL` (default
//! `https://mcphost.dev`) and `MCPHOST_LIVE=1`, When a consumer tool is
//! published, a queue is created over it, exactly 20 items are pushed and the
//! queue is drained, Then `host.queue.stats` reaches `done == 20` and
//! `state == "drained"`, and the queue and tool are removed afterwards.
//!
//! The live leg runs only when `MCPHOST_LIVE` is exactly `1` (key from
//! `MCPHOST_LIVE_KEY`, a synthetic test tenant's bearer key, never printed).
//! Unset, `0` or any other value: zero requests. The leg itself is proven here
//! against an in-test protocol stub on loopback (success, a stats that never
//! reaches `done == 20`, and the zero-request gate); the stub never stands in
//! for production and this file never contacts it unless the operator opts in.
//! This file uses its own minimal JSON-RPC client, not `common::McpClient`, so a
//! stub's answers are never recorded under `target/outsch`.

use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ITEMS: usize = 20;

/// Pure gate: the live leg is on only for the literal `1`.
fn live_mode_enabled(raw: Option<&str>) -> bool {
    raw == Some("1")
}

/// A minimal stateless streamable-HTTP MCP caller.
struct Rpc {
    http: reqwest::Client,
    url: String,
    key: String,
    next_id: u64,
}

impl Rpc {
    fn new(base: &str, key: &str) -> Self {
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/mcp").unwrap_or(base);
        Self { http: reqwest::Client::new(), url: format!("{base}/mcp"), key: key.to_string(), next_id: 1 }
    }

    /// One `tools/call`; `Ok(structured result)` or `Err(text)`.
    async fn call(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": tool, "arguments": args,
            "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                      "io.modelcontextprotocol/clientCapabilities": {},
                      "io.modelcontextprotocol/clientInfo": {"name": "qprim-ac08-live", "version": "0.1.0"}}}});
        let mut req = self
            .http
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", "tools/call")
            .header("Mcp-Name", tool)
            .header("Authorization", format!("Bearer {}", self.key))
            .json(&body);
        if !(self.url.starts_with("http://127.0.0.1") || self.url.starts_with("http://localhost")) {
            req = req.header("x-mcphost-synthetic", "harness:mcphost-test");
        }
        let resp = req.send().await.map_err(|e| format!("{tool}: send: {e}"))?;
        let sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.starts_with("text/event-stream"));
        let text = resp.text().await.map_err(|e| format!("{tool}: read: {e}"))?;
        let msg: Value = if sse {
            let data = text.split("\n\n").filter_map(|b| b.lines().find_map(|l| l.strip_prefix("data:"))).map(str::trim).filter(|d| !d.is_empty()).last();
            serde_json::from_str(data.ok_or_else(|| format!("{tool}: empty SSE body"))?).map_err(|e| format!("{tool}: SSE json: {e}"))?
        } else {
            serde_json::from_str(&text).map_err(|e| format!("{tool}: json: {e}"))?
        };
        if let Some(err) = msg.get("error") {
            return Err(format!("{tool}: {err}"));
        }
        let result = msg.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(format!("{tool}: tool error {result}"));
        }
        if let Some(sc) = result.get("structuredContent") {
            return Ok(sc.clone());
        }
        let first = result.get("content").and_then(Value::as_array).and_then(|c| c.first()).and_then(|c| c.get("text")).and_then(Value::as_str);
        Ok(first.and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null))
    }
}

/// The leg: publish, create, push exactly 20, drain, poll until done=20 and
/// drained, then (always) remove the queue and the tool. Returns the leg's
/// error, else the cleanup's.
async fn live_leg(rpc: &mut Rpc, tag: &str, wait: Duration) -> Result<Value, String> {
    let (tool, queue) = (format!("qprim_live_tool_{tag}"), format!("qprim_live_q_{tag}"));
    let leg = leg_steps(rpc, &tool, &queue, wait).await;
    let q = rpc.call("host.queue.delete", json!({"name": queue})).await;
    let t = rpc.call("host.tool_remove", json!({"name": tool})).await;
    let last = leg?;
    q.map_err(|e| format!("cleanup: {e}"))?;
    t.map_err(|e| format!("cleanup: {e}"))?;
    Ok(last)
}

async fn leg_steps(rpc: &mut Rpc, tool: &str, queue: &str, wait: Duration) -> Result<Value, String> {
    rpc.call("host.tool_publish", json!({"name": tool, "kind": "echo", "spec": {"schema": {"type": "object"}}})).await?;
    rpc.call("host.queue.create", json!({"name": queue, "consumer_tool": tool})).await?;
    let items: Vec<Value> = (0..ITEMS).map(|i| json!({"n": i})).collect();
    assert_eq!(items.len(), ITEMS);
    rpc.call("host.queue.push", json!({"name": queue, "items": items})).await?;
    rpc.call("host.queue.drain", json!({"name": queue})).await?;
    let deadline = Instant::now() + wait;
    loop {
        let s = rpc.call("host.queue.stats", json!({"name": queue})).await?;
        if s["done"].as_u64() == Some(ITEMS as u64) && s["state"] == json!("drained") {
            return Ok(s);
        }
        if Instant::now() >= deadline {
            return Err(format!("queue {queue} never reached done={ITEMS} state=drained: {s}"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `None` (and no request at all) unless `raw_live` is `1`.
async fn run_if_live(raw_live: Option<&str>, base: &str, key: &str, tag: &str, wait: Duration) -> Option<Result<Value, String>> {
    if !live_mode_enabled(raw_live) {
        return None;
    }
    let mut rpc = Rpc::new(base, key);
    Some(live_leg(&mut rpc, tag, wait).await)
}

#[tokio::test]
/// v2 AC8 -- the real leg; a successful no-op without `MCPHOST_LIVE=1`.
async fn qprim_ac08_live_prod_push_20_drains() {
    let raw = std::env::var("MCPHOST_LIVE").ok();
    if !live_mode_enabled(raw.as_deref()) {
        return;
    }
    let base = std::env::var("MCPHOST_URL").unwrap_or_else(|_| "https://mcphost.dev".to_string());
    let key = std::env::var("MCPHOST_LIVE_KEY").expect("MCPHOST_LIVE=1 needs MCPHOST_LIVE_KEY, a synthetic test tenant's key");
    let tag = format!("{}_{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()));
    let out = run_if_live(raw.as_deref(), &base, &key, &tag, Duration::from_secs(120)).await.expect("live mode is on");
    let stats = out.unwrap_or_else(|e| panic!("live leg failed: {e}"));
    assert_eq!(stats["done"], json!(ITEMS), "{stats}");
}

// ---- loopback protocol stub (never production) ----

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Completes,
    NeverCompletes,
}

struct Stub {
    mode: Mode,
    calls: Vec<(String, Value)>,
    drained: bool,
    done: u64,
}

type Shared = Arc<Mutex<Stub>>;

async fn handle(axum::extract::State(st): axum::extract::State<Shared>, axum::Json(body): axum::Json<Value>) -> axum::Json<Value> {
    let id = body["id"].clone();
    let tool = body["params"]["name"].as_str().unwrap_or_default().to_string();
    let args = body["params"]["arguments"].clone();
    let mut s = st.lock().unwrap();
    s.calls.push((tool.clone(), args));
    let out = match tool.as_str() {
        "host.queue.drain" => {
            s.drained = true;
            json!({"state": "draining"})
        }
        "host.queue.stats" => {
            if s.drained && s.mode == Mode::Completes {
                s.done = (s.done + 5).min(ITEMS as u64);
            } else if s.drained {
                s.done = 3;
            }
            let state = if !s.drained { "active" } else if s.done == ITEMS as u64 { "drained" } else { "draining" };
            json!({"pending": ITEMS as u64 - s.done, "running": 0, "done": s.done, "failed": 0, "state": state})
        }
        _ => json!({"ok": true}),
    };
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": {"structuredContent": out}}))
}

async fn stub(mode: Mode) -> (String, Shared) {
    let st: Shared = Arc::new(Mutex::new(Stub { mode, calls: Vec::new(), drained: false, done: 0 }));
    let app = axum::Router::new().route("/mcp", axum::routing::post(handle)).with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, st)
}

fn names(st: &Shared) -> Vec<String> {
    st.lock().unwrap().calls.iter().map(|(t, _)| t.clone()).collect()
}

#[test]
fn qprim_ac08_only_the_literal_one_enables_the_live_leg() {
    assert!(!live_mode_enabled(None) && !live_mode_enabled(Some("")) && !live_mode_enabled(Some("0")));
    assert!(!live_mode_enabled(Some("true")) && !live_mode_enabled(Some("yes")) && !live_mode_enabled(Some("11")));
    assert!(live_mode_enabled(Some("1")));
}

#[tokio::test]
async fn qprim_ac08_unset_zero_or_other_makes_zero_requests() {
    let (base, st) = stub(Mode::Completes).await;
    for raw in [None, Some(""), Some("0"), Some("true"), Some("yes"), Some("2")] {
        // The wait is bound outside the assertion: the timing lint refuses a
        // wall-clock token inside an `assert!` argument.
        let wait = Duration::from_secs(1);
        let out = run_if_live(raw, &base, "k", "t", wait).await;
        assert!(out.is_none(), "{raw:?}");
    }
    assert!(st.lock().unwrap().calls.is_empty(), "a request was made with the leg off");
}

#[tokio::test]
async fn qprim_ac08_the_live_leg_publishes_pushes_exactly_20_drains_polls_and_cleans_up() {
    let (base, st) = stub(Mode::Completes).await;
    let stats = run_if_live(Some("1"), &base, "k", "ok", Duration::from_secs(10)).await.expect("on").expect("leg passes");
    assert_eq!(stats["done"], json!(20));
    assert_eq!(stats["state"], json!("drained"));
    let n = names(&st);
    assert_eq!(&n[..4], ["host.tool_publish", "host.queue.create", "host.queue.push", "host.queue.drain"]);
    assert!(n.iter().filter(|t| *t == "host.queue.stats").count() >= 2, "polled until done: {n:?}");
    assert_eq!(&n[n.len() - 2..], ["host.queue.delete", "host.tool_remove"], "cleanup last: {n:?}");
    let s = st.lock().unwrap();
    let pushes: Vec<&Value> = s.calls.iter().filter(|(t, _)| t == "host.queue.push").map(|(_, a)| a).collect();
    assert_eq!(pushes.len(), 1, "one push call");
    assert_eq!(pushes[0]["items"].as_array().map(Vec::len), Some(20), "exactly 20 items");
    let consumer = s.calls.iter().find(|(t, _)| t == "host.queue.create").map(|(_, a)| a["consumer_tool"].clone());
    let published = s.calls.iter().find(|(t, _)| t == "host.tool_publish").map(|(_, a)| a["name"].clone());
    assert_eq!(consumer, published, "the queue consumes the published tool");
}

#[tokio::test]
async fn qprim_ac08_stats_that_never_reach_done_20_fail_the_leg_and_still_clean_up() {
    let (base, st) = stub(Mode::NeverCompletes).await;
    let err = run_if_live(Some("1"), &base, "k", "bad", Duration::from_millis(600)).await.expect("on").expect_err("must fail");
    assert!(err.contains("never reached done=20 state=drained"), "{err}");
    let n = names(&st);
    assert_eq!(&n[n.len() - 2..], ["host.queue.delete", "host.tool_remove"], "cleanup still runs: {n:?}");
}
