//! PRD-mcphost-queue-primitive-v2
//! AC1 follow-up (P0) -- Given a queue with `concurrency: 2` under a plan with
//! `jobs_concurrent: 1`, When the first item's run has ended but no tick has yet
//! settled that item, and a tick's claim then starts the second item, Then
//! `host.queue.stats` never shows `running` above the plan's `jobs_concurrent`:
//! the first item is `done` in the same transaction that starts the second.
//! (The race: `queue_reconcile` ran, the run ended, the claim then saw a free
//! tenant slot while the finished item still read `running`; it showed up as
//! `running 2 passed the cap 1` in `qprim_ac01_*` on a loaded CI shard.)

use crate::qprim;
use mcphost::db::queues::{Claim, QueueRun};
use qprim::{NO_TASKS, any_object, call, publish_consumer, rig, stats};
use serde_json::json;

#[tokio::test]
async fn qprim_ac09_an_ended_item_is_settled_by_the_claim_that_reuses_its_slot() {
    let rig = rig(NO_TASKS, |catalog| qprim::free_plan(catalog, |p| p.jobs_concurrent = 1)).await;
    publish_consumer(&rig.client, "sleeper", any_object(), 0).await;
    call(&rig.client, "host.queue.create", json!({"name": "crawl", "consumer_tool": "sleeper", "concurrency": 2})).await;
    call(&rig.client, "host.queue.push", json!({"name": "crawl", "items": [{"n": 1}, {"n": 2}]})).await;

    let tenant = rig.state.db.find_tenant_by_namespace(rig.ns.clone()).await.expect("tenant lookup").expect("tenant");
    let queue = rig.state.db.queue_get(tenant.id, "crawl".to_string()).await.expect("queue lookup").expect("queue");
    let rows = rig.item_rows("crawl").await;
    assert_eq!(rows.len(), 2);
    let run = |id: &str| QueueRun { run_id: id.to_string(), tool_name: "sleeper".to_string(), args_json: "{}".to_string(), deadline_s: 30 };

    let first = rig.state.db.queue_claim_and_start(rows[0].id, queue.clone(), 1, run("run_first")).await.expect("claim first");
    assert!(matches!(first, Claim::Started));
    // The tenant's one slot is taken: the second item has no room yet.
    let blocked = rig.state.db.queue_claim_and_start(rows[1].id, queue.clone(), 1, run("run_second")).await.expect("claim second");
    assert!(matches!(blocked, Claim::NoRoom), "the one slot is in use");

    // The first run ends; no tick has settled its item.
    let ended = rig.state.db.finalize_run("run_first".to_string(), tenant.id, "done".to_string(), None, None, None, 1, 1).await.expect("finalize");
    assert!(ended, "the first run ended");
    assert_eq!(stats(&rig.client, "crawl").await["running"], json!(1), "before the claim the finished item still reads running");

    let second = rig.state.db.queue_claim_and_start(rows[1].id, queue, 1, run("run_second")).await.expect("claim second again");
    assert!(matches!(second, Claim::Started), "the freed slot is reusable");
    let s = stats(&rig.client, "crawl").await;
    assert_eq!((s["running"].clone(), s["done"].clone()), (json!(1), json!(1)), "running never passes jobs_concurrent 1: {s}");
}
