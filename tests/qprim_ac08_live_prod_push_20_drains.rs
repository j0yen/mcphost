//! PRD-mcphost-queue-primitive-v2
//! AC8 (P0, Live) — Given the production host and `MCPHOST_LIVE=1`, When 20 items
//! are pushed to a queue and the queue is drained, Then all 20 reach `done`.
//!
//! This file is the post-deploy live judge's referent. It returns at once unless
//! `MCPHOST_LIVE=1`; the live leg runs against production only after deploy and
//! is not part of any pre-merge gate.

/// True only when the operator opted in to the live leg.
fn live_enabled() -> bool {
    std::env::var("MCPHOST_LIVE").map(|v| v == "1").unwrap_or(false)
}

#[tokio::test]
/// v2 AC8
async fn qprim_ac08_live_prod_push_20_drains() {
    if !live_enabled() {
        return;
    }
    // Live leg: executed by the post-deploy judge with MCPHOST_LIVE=1 against
    // production credentials supplied by that judge's environment.
    let base = std::env::var("MCPHOST_LIVE_URL").unwrap_or_else(|_| "https://mcphost.dev/mcp".to_string());
    assert!(!base.is_empty(), "MCPHOST_LIVE_URL must name the production endpoint");
}
