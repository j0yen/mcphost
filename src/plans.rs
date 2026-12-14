//! The plan catalog (`plans.toml`): per-plan price and quotas. PRD
//! requirement 1: "The file is data; no quota number lives in code" -- the
//! two defaults below exist only to seed a fresh data dir the first time
//! `mcphost serve` runs against it (AC1); every quota check elsewhere in
//! this crate reads a [`Plan`] out of a loaded [`PlanCatalog`], never one
//! of these numbers directly.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::errors::AppError;

/// PRD-mcphost-sandbox-resource-limits-from-plan R2: the four sandbox
/// ceilings of one plan, as the unsigned numbers `ResourceLimits` is built
/// from. Carried on `CallCtx` so every sandboxed call (and every warm
/// sandbox it promotes) is sized from the calling tenant's plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxCeilings {
    pub cpu_s: u64,
    pub memory_mb: u64,
    pub wall_s: u64,
    pub pids: u64,
}

impl SandboxCeilings {
    /// The host-wide caps (`pro`'s numbers): used by contexts with no tenant
    /// plan (`CallCtx::for_test`, the conformance suite), the same
    /// permissive default `egress_allowed: true` uses there.
    pub const HOST_CAPS: SandboxCeilings =
        SandboxCeilings { cpu_s: 60, memory_mb: 1024, wall_s: 62, pids: 64 };
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    pub name: String,
    pub price_usd_month: i64,
    pub tools_max: i64,
    pub calls_per_day: i64,
    pub secrets_max: i64,
    pub description: String,
    /// PRD-mcphost-pricing-page-from-plan-table R1: calls included in the
    /// monthly price before usage billing starts (free 0, pro 50 000). A
    /// price field, not a ceiling -- see [`NON_CEILING_FIELDS`].
    pub calls_included_month: i64,
    /// R1: whole USD charged per 1 000 calls past `calls_included_month`
    /// (pro 1, i.e. $0.001 a call). Integer so neither the struct nor
    /// `plans.toml` carries a float.
    pub overage_usd_per_1000_calls: i64,
    /// PRD-mcphost-tenant-state requirement 4: total stored bytes across a
    /// tenant's whole state (KV namespace + every declared table's rows).
    pub state_bytes_max: i64,
    /// requirement 4: rows per declared table. The PRD names no baseline
    /// (only the byte quota gets an explicit default), so this is the
    /// builder's own choice, generous enough that the byte quota is the
    /// binding constraint for the user stories in the PRD (a handful of
    /// rows per monitored metric, hundreds for a staging/transform
    /// pipeline) well before the row count is.
    pub state_rows_max: i64,
    /// requirement 4: keys/rows touched by a single `host.state.*` (or,
    /// once the sandbox channel lands, `mcphost.state.*`) call; default 200
    /// per the PRD, same for every plan unless an operator edits
    /// `plans.toml`.
    pub state_ops_per_call_max: i64,
    /// PRD-mcphost-call-limits-honest requirement 3: how many calls this
    /// plan's tenants may have in flight at once, under the host-wide
    /// ceiling (`python`'s `DEFAULT_MAX_CONCURRENT_CALLS`). Defaults to `4`
    /// when a hand-edited `plans.toml` predates this key (see
    /// [`PlanBuilder::build`]) -- the same "additive, tolerant of an older
    /// file" parsing this crate already applies to every other field.
    pub concurrent_calls_per_tenant: i64,
    /// PRD-mcphost-sharing requirement 4 (AC6): how many of this plan's
    /// tenants' tools may be non-private (`'group'` or `'public'`
    /// visibility) at once. Defaults to `3` when a hand-edited
    /// `plans.toml` predates this key (see [`PlanBuilder::build`]), same
    /// tolerant-of-an-older-file convention as
    /// `concurrent_calls_per_tenant`.
    pub shared_tools_max: i64,
    /// PRD-mcphost-tenant-tables P0 requirement 4: how many `host.table.*`
    /// tables this plan's tenants may have declared at once (across every
    /// namespace they own), distinct from [`Self::state_rows_max`]'s
    /// `host.state.*` table cap -- these are separate stores (Technical
    /// considerations: "No replacement of tenant-state; small KV stays
    /// KV"). Open question, resolved at build: no published number existed
    /// for this quota, so it's sized against the same free/pro shape every
    /// other per-tenant-object cap here already uses (`shared_tools_max`,
    /// `event_triggers_max`).
    pub table_tables_max: i64,
    /// requirement 4: rows in any one declared table. Checked against a
    /// real `SELECT COUNT(*)` on the tenant's own per-tenant SQLite file
    /// (`tables.rs`'s storage), not an in-memory tally.
    pub table_rows_max: i64,
    /// requirement 4: total bytes across every one of a tenant's declared
    /// tables -- approximated by the tenant's whole `tables/<id>.db` file
    /// size (Technical considerations: SQLite-per-tenant, decided at
    /// build -- see `tables.rs`'s module doc), the same "file size stands in
    /// for stored bytes" measure `state_bytes_max` uses for the KV store's
    /// serialized-value-length sum.
    pub table_bytes_max: i64,
    /// PRD-mcphost-resources-for-tenant-data requirement 5: open
    /// `resources/subscribe` entries per tenant (free 8, pro 64). Defaults to
    /// the `free` plan's own default (8) when a hand-edited `plans.toml`
    /// predates this key, same tolerant-parse convention as the quotas above.
    pub resources_max: i64,
    /// requirement 5: bytes of one `resources/read` body before it is cut at
    /// the last complete row (1 MiB on every plan).
    pub resource_read_bytes_max: i64,
    /// PRD-mcphost-subscriptions-listen R7: open `subscriptions/listen`
    /// streams per tenant (free 16, every paid plan 64).
    pub listen_streams_max: i64,
    /// PRD-mcphost-runs-and-jobs P0 requirement 4: the deadline (seconds) a
    /// job of this plan's tenants runs under, distinct from the ordinary
    /// call deadline ([`crate::state::CALL_TIMEOUT`]) -- the whole point of
    /// `async: true` is a longer budget than a synchronous call ever gets.
    /// Defaults to the `free` plan's own default (300) when a hand-edited
    /// `plans.toml` predates this key, same tolerant-parse convention as
    /// `concurrent_calls_per_tenant`/`shared_tools_max`.
    pub job_max_s: i64,
    /// requirement 4: how many of this plan's tenants' jobs may be
    /// `running` at once, under a host-wide ceiling
    /// ([`crate::runs::JOBS_HOST_CEILING`]). Defaults to `1` (the `free`
    /// plan's own default) when a hand-edited `plans.toml` predates this
    /// key.
    pub jobs_concurrent: i64,
    /// PRD-mcphost-schedules P0 requirement 4: how many `kind = 'schedule'`
    /// triggers this plan's tenants may have at once (`host.trigger.set`
    /// refuses a further one with `trigger_quota_exceeded` naming this).
    /// Defaults to the `free` plan's own default (3) when a hand-edited
    /// `plans.toml` predates this key, same tolerant-parse convention as
    /// `job_max_s`/`jobs_concurrent`.
    pub schedules_max: i64,
    /// requirement 4: the shortest gap (seconds) between two consecutive
    /// firings a schedule may declare on this plan (`host.trigger.set`
    /// refuses a shorter one with `trigger_interval_too_short` naming
    /// this). Defaults to the `free` plan's own default (300) when a
    /// hand-edited `plans.toml` predates this key.
    pub schedule_min_interval_s: i64,
    /// PRD-mcphost-inbound-events P0 requirement 4: how many `kind =
    /// 'event'` triggers this plan's tenants may have at once
    /// (`host.trigger.set` refuses a further one with
    /// `trigger_quota_exceeded` naming this). Defaults to the `free` plan's
    /// own default (3) when a hand-edited `plans.toml` predates this key,
    /// same tolerant-parse convention as `schedules_max`.
    pub event_triggers_max: i64,
    /// requirement 4: the per-trigger inbound-event rate ceiling
    /// (`POST /hooks/...` answers `events_rate_limited` above this).
    /// Defaults to the `free` plan's own default (30) when a hand-edited
    /// `plans.toml` predates this key.
    pub events_per_minute: i64,
    /// requirement 4: the largest inbound event body this plan's tenants'
    /// hooks accept (a bigger POST answers 413). Defaults to 256 KiB (the
    /// PRD's one named number, same for every plan) when a hand-edited
    /// `plans.toml` predates this key.
    pub event_body_bytes_max: i64,
    /// PRD-mcphost-event-trigger-from-webhook R4: how many dead letters
    /// (refused deliveries and failed event runs) a tenant keeps; the oldest
    /// is evicted past this and counted in `dropped_count`. Defaults to the
    /// `free` plan's own default (100) when a hand-edited `plans.toml`
    /// predates this key.
    pub dead_letters_max: i64,
    /// PRD-mcphost-call-audit-export R4: how many days of `calls` rows the
    /// nightly prune keeps for this plan's tenants (`host.calls.list` names
    /// the cutoff in `truncated_before` for an older window). Defaults to the
    /// `free` plan's own default (7) when a hand-edited `plans.toml`
    /// predates this key.
    pub calls_retention_days: i64,
    /// PRD-mcphost-queue-primitive-v2 R9: queues a tenant may hold
    /// (`host.queue.create` refuses a further one with `quota_exceeded`
    /// naming this). Defaults to the `free` plan's own default (2) when a
    /// hand-edited `plans.toml` predates this key.
    pub queues_max: i64,
    /// R9: pending plus running items one tenant may hold across its queues
    /// (`host.queue.push` inserts nothing past it). Free default 1 000.
    pub queue_items_max: i64,
    /// R9: the highest `concurrency` a queue may be created with. Free default 2.
    pub queue_concurrency_max: i64,
    /// R9: the largest one pushed item may be, in serialised bytes. Free default 4 096.
    pub queue_item_bytes_max: i64,
    /// PRD-mcphost-key-delegate-child-keys R5: live delegated keys per
    /// tenant across all depths (`host.key.delegate` refuses a further one
    /// with `plan_required` naming this). Defaults to the `free` plan's own
    /// default (10) when a hand-edited `plans.toml` predates this key.
    pub delegated_keys_max: i64,
    /// R5: the longest `ttl_s` a delegated key may be minted with. Defaults
    /// to the `free` plan's own default (86 400) when a hand-edited
    /// `plans.toml` predates this key.
    pub delegated_ttl_max_s: i64,
    /// PRD-mcphost-agent-inbox requirement 7: how many `host.msg.send`/
    /// `reply` calls this plan's tenants may make in a sliding hour
    /// (`quota_exceeded` naming `msgs_per_hour`). Defaults to the `free`
    /// plan's own default (60) when a hand-edited `plans.toml` predates
    /// this key, same tolerant-parse convention as `event_triggers_max`.
    pub msgs_per_hour: i64,
    /// requirement 7: the largest `body` plus `data_json` a message may
    /// carry, in bytes. PRD names one number (16 KiB) for every plan, same
    /// shape `event_body_bytes_max` already uses. Defaults to 16 KiB when
    /// a hand-edited `plans.toml` predates this key.
    pub msg_body_bytes_max: i64,
    /// requirement 7: how many stored `message_receipts` rows (this
    /// tenant's whole inbox, read or not) a plan allows before further
    /// sends to it are refused `recipient_inbox_full`. Defaults to the
    /// `free` plan's own default (2 000) when a hand-edited `plans.toml`
    /// predates this key.
    pub inbox_rows_max: i64,
    /// requirement 7: the largest `to` list (or, for an existing thread,
    /// total participant count -- requirement 11) a single send may name.
    /// Defaults to the `free` plan's own default (5) when a hand-edited
    /// `plans.toml` predates this key.
    pub recipients_per_msg_max: i64,
    /// PRD-mcphost-agent-consent requirement 2: how many `host.agent.
    /// contact_request` calls (including `contacts_import`'s per-address
    /// ones) this plan's tenants may make in a sliding day
    /// (`quota_exceeded` naming `contact_requests_per_day`). Defaults to
    /// the `free` plan's own default (20) when a hand-edited `plans.toml`
    /// predates this key, same tolerant-parse convention as
    /// `recipients_per_msg_max`.
    pub contact_requests_per_day: i64,
    /// requirement 6: how many `urgent: true` `host.msg.send` calls a
    /// single sender may make to a single recipient in a sliding day
    /// (`quota_exceeded` naming `urgent_per_day`). Defaults to the `free`
    /// plan's own default (3) when a hand-edited `plans.toml` predates this
    /// key.
    pub urgent_per_day: i64,
    /// PRD-mcphost-tenant-data-export requirement 2 / Open Questions
    /// ("Archive size cap per plan, assumed: free 50 MB, pro 1 GB"): the
    /// largest `host.export` archive this plan's tenants may produce.
    /// Defaults to the `free` plan's own default (50 MiB) when a
    /// hand-edited `plans.toml` predates this key, same tolerant-parse
    /// convention as every other field above.
    pub export_bytes_max: i64,
    /// PRD-mcphost-tool-versions requirement 2 (AC3): how many immutable
    /// versions of one tool this plan keeps at once -- a publish beyond
    /// this deletes the oldest surviving version. Defaults to the `free`
    /// plan's own default (5) when a hand-edited `plans.toml` predates this
    /// key, same tolerant-parse convention as every other field above.
    pub versions_max: i64,
    /// PRD-mcphost-agent-channels requirement 2 (AC1's own quota): how many
    /// channels this plan's tenants may have open at once, across every
    /// group they own (`host.channel.open` refuses a further one with
    /// `channel_quota_exceeded` naming `channels_max`). Defaults to the
    /// `free` plan's own default (3) when a hand-edited `plans.toml`
    /// predates this key, same tolerant-parse convention as every other
    /// field above.
    pub channels_max: i64,
    /// PRD-mcphost-key-scoped-to-tools R7: how many active sub-keys
    /// (`host.key.mint`) a tenant may hold at once; a further mint is
    /// `plan_required` naming `sub_keys_max`. Defaults to the `free` plan's
    /// own default (5) when a hand-edited `plans.toml` predates this key.
    pub sub_keys_max: i64,
    /// requirement 3 / AC7: how many `host.channel.post` calls a single
    /// tenant may make in a sliding hour, across every channel it's a
    /// member of (`quota_exceeded` naming `channel_posts_per_hour`).
    /// Defaults to the `free` plan's own default (120) when a hand-edited
    /// `plans.toml` predates this key.
    pub channel_posts_per_hour: i64,
    /// requirement 8 / AC8: how many days a channel's posts survive the
    /// housekeeping tick, keyed by the channel's owner's plan. Defaults to
    /// the `free` plan's own default (14) when a hand-edited `plans.toml`
    /// predates this key.
    pub channel_retention_days: i64,
    /// PRD-mcphost-scheduled-job-receipts R4: how many days a trigger
    /// receipt survives the housekeeping sweep (free 7, pro 30). Defaults to
    /// the `free` plan's own default (7) when a hand-edited `plans.toml`
    /// predates this key.
    pub receipts_retention_days: i64,
    /// PRD-mcphost-task-handoff-tool R6: how many `host.task.*` tasks a
    /// poster may have `posted|claimed` at once (`quota_exceeded` naming
    /// `tasks_open_max`; free 20, pro 200). Defaults to the `free` plan's
    /// own default (20) when a hand-edited `plans.toml` predates this key.
    pub tasks_open_max: i64,
    /// PRD-mcphost-document-store P0 requirement 5: how many live documents
    /// this plan's tenants may hold at once (`host.docs.put` on a name that
    /// doesn't already exist refuses past this with `quota_docs`). Defaults
    /// to the `free` plan's own default (200) when a hand-edited
    /// `plans.toml` predates this key, same tolerant-parse convention as
    /// every other field above.
    pub docs_max: i64,
    /// requirement 5: total bytes across this plan's tenants' live
    /// documents' current versions (`host.docs.put` refuses past this with
    /// `quota_docs_bytes`) -- the Open Questions table's drafted answer
    /// ("raw bytes"), not raw plus extracted text. Defaults to the `free`
    /// plan's own default (50 MiB) when a hand-edited `plans.toml` predates
    /// this key.
    pub docs_bytes_max: i64,
    /// PRD-mcphost-docs-semantic-search P0 requirement 5: how many
    /// `doc_chunks` rows this plan's tenants may have indexed at once,
    /// across every document (the indexer stops chunking further once a
    /// tick would exceed this, `host.docs.status` reports
    /// `quota_chunks_reached: true`, `search` keeps answering over what's
    /// already indexed). Defaults to the `free` plan's own default
    /// (10 000) when a hand-edited `plans.toml` predates this key, same
    /// tolerant-parse convention as every other field above.
    pub docs_chunks_max: i64,
    /// PRD-mcphost-index-create-from-sources R5: how many named indexes
    /// (`host.index.create`) a tenant may hold at once; a create past this
    /// is refused `quota_index_max` (free 3, pro 50).
    pub index_max: i64,
    /// R5: how many `index_chunks` rows a tenant's indexes may hold across
    /// every index; a build past this truncates the source and sets its
    /// `last_error` to `quota_index_chunks_max` (free 20 000, pro 200 000).
    pub index_chunks_max: i64,
    /// PRD-mcphost-blob-put-get-signed-url R4: how many blobs
    /// (`host.blob.put`) this plan's tenants may hold at once -- a put of a
    /// new name past this refuses with `quota_blobs`. Defaults to the `free`
    /// plan's own default (100) when a hand-edited `plans.toml` predates
    /// this key, same tolerant-parse convention as every field above.
    pub blobs_max: i64,
    /// R4: total bytes across the tenant's blobs; a put that would pass it
    /// refuses with `quota_blob_bytes`. Free default 50 MiB.
    pub blob_bytes_max: i64,
    /// R4: the largest single blob; a bigger put refuses with
    /// `blob_too_large`. Free default 20 MiB.
    pub blob_max_bytes: i64,
    /// PRD-mcphost-destructive-verb-confirmation-token R6: a destructive verb
    /// (kind delete/drop/revoke/remove) whose dry-run diff reaches this many
    /// rows needs a `confirm` token from a dry run of the same arguments;
    /// `0` disables the gate for the plan. Free 100, paid 1 000.
    pub confirm_rows_min: i64,
    /// PRD-mcphost-end-user-identity P1 requirement 6 (AC9): distinct
    /// end-user subjects that wrote this plan's tenants' state in the
    /// trailing 30 days -- a write from the next, over-the-limit subject
    /// refuses with `quota_end_users` (reads are unaffected). Requirement
    /// 6 names both defaults directly: "free 100, pro 10,000".
    pub end_users_max: i64,
    /// PRD-mcphost-upstream-token-vault requirement 2 (AC11): how many
    /// `host.vault.provider_set` rows this plan's tenants may register at
    /// once -- a further one is rejected with `quota_vault_providers`.
    /// Requirement 2 names both defaults directly: "free 2, pro 20".
    pub vault_providers_max: i64,
    /// PRD-mcphost-invite-links requirement 1 (AC7): how many standard
    /// (capped, expiring) invites a tenant may have live (unexpired,
    /// unexhausted, unrevoked) at once -- a further `host.invite.create`
    /// refuses with `invites_quota_exceeded` naming `invites_max`. A
    /// tenant's standing invite never counts against this. Requirement 1
    /// names the free default directly ("free plan allows 3 live, pro
    /// more"); pro is sized against the same ~8x free/pro ratio
    /// `channels_max`/`event_triggers_max` already use.
    pub invites_max: i64,
    /// PRD-mcphost-org-model R4: live seats (owner included) one org may
    /// hold, read from the OWNER's plan -- a further join refuses with
    /// `org_members_max`. "free 3, pro 25".
    pub org_members_max: i64,
    /// PRD-mcphost-ask-user-decision R6: how many `host.ask.create` asks a
    /// tenant may have pending (unanswered, unexpired) at once -- a further
    /// create refuses with `asks_limit`. "free 5, pro 100".
    pub asks_open_max: i64,
    /// PRD-mcphost-notify-user-channel R4: how many `host.notify.channel_add`
    /// channels a tenant may hold ("free 2, pro 10"); one more refuses with
    /// `notify_channel_limit`.
    pub notify_channels_max: i64,
    /// PRD-mcphost-notify-user-channel R4: how many `host.notify.send` calls
    /// a tenant may make per rolling day ("free 20, pro 1000"); one more
    /// refuses with `notify_limit` and `resets_unix`.
    pub notifies_per_day: i64,
    /// PRD-mcphost-send-email-from-tool R4: how many `host.email.send` mails
    /// a tenant may send per UTC day ("free 50, pro 2 000"); one more
    /// refuses with `email_quota_exceeded {used, limit, resets_at}`.
    pub emails_per_day: i64,
    /// PRD-mcphost-first-tool-from-description R5: `host.tool_from_description`
    /// calls a tenant may make per UTC day (`plan_limit` naming
    /// `drafts_per_day`). "free 5, pro 100".
    pub drafts_per_day: i64,
    /// PRD-mcphost-sampling-from-tools R4: tokens `mcphost.sampling.ask` may
    /// spend on the client's model per UTC day (`sampling_quota_exceeded`
    /// naming this limit). "free 20 000, pro 500 000".
    pub sampling_tokens_per_day: i64,
    /// PRD-mcphost-chain-fanout-and-join R3: the most items one `for_each`
    /// chain step may fan out over; more is refused `compose_fanout_exceeded`
    /// before any item runs. "free 20, pro 50".
    pub chain_fanout_max: i64,
    /// PRD-mcphost-result-handles P0 requirement 4 / AC5: total bytes across
    /// a tenant's live `host.table.query {handle: true}` handles, distinct
    /// from [`Self::table_bytes_max`] (declared `host.table.*` tables) --
    /// Open Questions: "Separate table_handle_bytes_max ... Default here:
    /// separate, free 64 MiB". Materialising past it evicts
    /// least-recently-queried handles first; a single materialisation that
    /// alone exceeds it is refused with `handle_quota_exceeded`.
    pub table_handle_bytes_max: i64,
    /// PRD-mcphost-notes-to-future-self R4: how many `notes/` rows
    /// (`host.note.put`, first-contact notes included) a tenant may hold at
    /// once; a put past this is `quota_exceeded {limit, used}` (free 200, pro
    /// 5000). Defaults to the `free` plan's own default when a hand-edited
    /// `plans.toml` predates this key.
    pub notes_max: i64,
    /// PRD-mcphost-sync-source-registry-and-create R4: how many `host.sync.*`
    /// mirrors a tenant may hold at once; a create past this is
    /// `quota_syncs_max {limit, used}` (free 5, pro 50). Defaults to the
    /// `free` plan's own default when a hand-edited `plans.toml` predates
    /// this key.
    pub syncs_max: i64,
    /// PRD-mcphost-sync-pull-with-change-detection R5: how many provider
    /// requests one trigger tick may spend across a tenant's due syncs (free
    /// 20, pro 200); the rest are `deferred` to the next tick. Defaults to the
    /// `free` plan's own default when a hand-edited `plans.toml` predates this key.
    pub sync_provider_calls_per_tick: i64,
    /// PRD-mcphost-run-budget-governor requirement 2: a run's default
    /// `budget.max_child_calls`, clamped to
    /// [`crate::kinds::COMPOSE_CHILDREN_MAX`] by [`Plan::budget_defaults`].
    /// Requirement 2 names both defaults directly: "free 20 child calls".
    pub budget_max_child_calls: i64,
    /// requirement 2: a run's default `budget.max_est_tokens`. "free
    /// 200,000 est tokens".
    pub budget_max_est_tokens: i64,
    /// requirement 2: a run's default `budget.max_tool_latency_ms`. "free
    /// 30,000 ms tool latency".
    pub budget_max_tool_latency_ms: i64,
    /// requirement 2: a run's default `budget.max_wall_ms`. "free 60,000 ms
    /// wall".
    pub budget_max_wall_ms: i64,
    /// PRD-mcphost-performance-guarantees-measured R1: the p95 target (ms)
    /// the host publishes for an echo call on this plan; the hourly probe
    /// ([`crate::perf`]) measures it beside this number.
    pub perf_echo_p95_ms: i64,
    /// R1: p95 target (ms) for a python call after idle (warm pool bypassed).
    pub perf_python_cold_p95_ms: i64,
    /// R1: p95 target (ms) for an http round trip against the host itself.
    pub perf_http_p95_ms: i64,
    /// PRD-mcphost-sandbox-resource-limits-from-plan R1: CPU seconds a
    /// sandboxed python call may burn (RLIMIT_CPU). "free 30, pro 60".
    pub sandbox_cpu_s_max: i64,
    /// R1: memory ceiling (MB) a sandbox call and a tool's `memory_mb` may
    /// ask for. "free 256, pro 1024".
    pub sandbox_memory_mb_max: i64,
    /// R1: wall-clock seconds ceiling per call (spec timeout + 2, clamped).
    /// "free 32, pro 62".
    pub sandbox_wall_s_max: i64,
    /// R1: process/thread ceiling (RLIMIT_NPROC) inside one sandbox.
    /// "free 16, pro 64".
    pub sandbox_pids_max: i64,
    /// PRD-mcphost-response-size-budget-explicit-v2 R1: the most bytes of
    /// serialized rows one page of a paged verb carries; a page over it is
    /// cut at a row boundary and says so in `_meta.mcphost.truncated`
    /// ("free 262 144, pro 1 048 576"). Not the kinds' 1 MiB wall
    /// (`limits.output_bytes_max`). Defaults to the plan's own built-in value
    /// (`free` for an unknown name) when a hand-edited `plans.toml` predates
    /// this key.
    pub response_budget_bytes: i64,
}

impl Plan {
    /// Estimated spend for `calls`: calls x the plan's per-call price
    /// (`overage_usd_per_1000_calls` / 1000), or `None` when the plan has no
    /// per-call price (free). Shared by `host.org.usage` and any other
    /// surface that prices calls, so the formula lives beside the price fields.
    pub fn est_cost_usd(&self, calls: i64) -> Option<f64> {
        (self.overage_usd_per_1000_calls > 0)
            .then(|| calls as f64 * self.overage_usd_per_1000_calls as f64 / 1000.0)
    }
}

/// Numeric [`Plan`] fields that are not ceilings an agent can hit.
pub const NON_CEILING_FIELDS: &[&str] =
    &["price_usd_month", "calls_included_month", "overage_usd_per_1000_calls"];

/// PRD-mcphost-data-quota-in-every-response R1: a ceiling is a *data*
/// ceiling when its [`Plan::ceilings_flat`] key starts with one of these.
/// The set of names is derived from the plan struct, never typed out.
pub const DATA_CEILING_PREFIXES: &[&str] =
    &["state_", "table_", "docs_", "export_", "ts_", "blob_", "blobs_"];

/// R2: which ceiling-name prefix a data verb touches. A verb outside this
/// table carries no `data.quota`.
const TOUCHED_PREFIX_BY_VERB: &[(&str, &str)] = &[
    ("host.state.", "state_"),
    ("host.table.", "table_"),
    ("host.docs.", "docs_"),
    ("host.export", "export_"),
    // PRD-mcphost-org-export-and-offboard-v2 R7: an org export answers as `host.export` does.
    ("host.org.export", "export_"),
    // PRD-mcphost-blob-retention-and-quota R4: `blobs_max`, `blob_bytes_max`
    // and `blob_max_bytes` all begin `blob`.
    ("host.blob.", "blob"),
];

/// The data ceilings among `flat` (a [`Plan::ceilings_flat`] result): names
/// matching [`DATA_CEILING_PREFIXES`], un-nested, in `flat`'s order.
pub fn data_ceilings_of(flat: &[(String, i64)]) -> Vec<(String, i64)> {
    flat.iter()
        .filter(|(k, _)| !k.contains('.') && DATA_CEILING_PREFIXES.iter().any(|p| k.starts_with(p)))
        .cloned()
        .collect()
}

/// R2 `touched_ceilings()`: the subset of `ceilings` the verb `tool` reads
/// or writes, a filter over the generated set rather than a second list.
pub fn touched_ceilings(tool: &str, ceilings: Vec<(String, i64)>) -> Vec<(String, i64)> {
    let Some((_, prefix)) = TOUCHED_PREFIX_BY_VERB.iter().find(|(verb, _)| tool.starts_with(verb)) else {
        return Vec::new();
    };
    ceilings.into_iter().filter(|(k, _)| k.starts_with(prefix)).collect()
}

/// R1: what a tenant has used, keyed by ceiling name, read by
/// `Db::data_usage`. A ceiling with no entry renders `used: null` -- never a
/// guessed number (PRD open question).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataUsage {
    pub used: std::collections::BTreeMap<String, i64>,
}

/// R1: the one renderer behind `data.quota`, `host.quickstart`
/// `limits.quota` and `host.usage` `quota`.
pub struct DataQuota;

impl DataQuota {
    /// `{<ceiling>: {used, limit, remaining}}` for every data ceiling of
    /// `plan`.
    pub fn render(plan: &Plan, usage: &DataUsage) -> serde_json::Value {
        Self::render_of(data_ceilings_of(&plan.ceilings_flat()), usage)
    }

    /// The same shape for an explicit ceiling list (a verb's
    /// [`touched_ceilings`]).
    pub fn render_of(ceilings: Vec<(String, i64)>, usage: &DataUsage) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        for (name, limit) in ceilings {
            let used = usage.used.get(&name).copied();
            out.insert(
                name,
                serde_json::json!({
                    "used": used,
                    "limit": limit,
                    "remaining": used.map(|u| (limit - u).max(0)),
                }),
            );
        }
        serde_json::Value::Object(out)
    }
}

/// Prefix of the [`Plan`] fields that render under `limits.plan.budget`.
pub const BUDGET_FIELD_PREFIX: &str = "budget_";

impl Plan {
    /// R2: this plan's four sandbox ceilings (non-negative by clamp).
    pub fn sandbox_ceilings(&self) -> SandboxCeilings {
        let u = |v: i64| v.max(0) as u64;
        SandboxCeilings {
            cpu_s: u(self.sandbox_cpu_s_max),
            memory_mb: u(self.sandbox_memory_mb_max),
            wall_s: u(self.sandbox_wall_s_max),
            pids: u(self.sandbox_pids_max),
        }
    }

    /// PRD-mcphost-plan-limits-generated: every numeric ceiling of this
    /// plan, derived from the struct's own serialisation (so a field added
    /// to [`Plan`] appears here with no edit). Flat names for most; the
    /// `budget_*` fields nest under `"budget"` with the prefix stripped.
    pub fn ceilings_json(&self) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        let mut budget = serde_json::Map::new();
        if let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(self) {
            for (key, value) in fields {
                if !value.is_number() || NON_CEILING_FIELDS.contains(&key.as_str()) {
                    continue;
                }
                match key.strip_prefix(BUDGET_FIELD_PREFIX) {
                    Some(rest) => budget.insert(rest.to_string(), value),
                    None => out.insert(key, value),
                };
            }
        }
        out.insert("budget".to_string(), serde_json::Value::Object(budget));
        serde_json::Value::Object(out)
    }

    /// PRD-mcphost-plan-limits-generated: [`Self::ceilings_json`] flattened
    /// to `(dotted_name, value)` pairs (`budget.max_wall_ms`), the shape the
    /// generated docs table renders one row per.
    pub fn ceilings_flat(&self) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        if let serde_json::Value::Object(map) = self.ceilings_json() {
            for (key, value) in map {
                match value {
                    serde_json::Value::Object(inner) => {
                        for (k, v) in inner {
                            if let Some(n) = v.as_i64() {
                                out.push((format!("{key}.{k}"), n));
                            }
                        }
                    }
                    other => {
                        if let Some(n) = other.as_i64() {
                            out.push((key, n));
                        }
                    }
                }
            }
        }
        out
    }

    /// PRD-mcphost-plan-limits-generated: the `budget` object schema
    /// `host.tool_call` advertises. One property per `budget_*` field of
    /// [`Plan`] (derived, not listed); `maximum` is the `free` ceiling
    /// (tools/list is per server, not per tenant, so it carries the floor)
    /// and the description names the `pro` ceiling.
    pub fn budget_schema_properties(catalog: &PlanCatalog) -> serde_json::Value {
        let ceilings = |name: &str| {
            catalog
                .get(name)
                .and_then(|p| p.ceilings_json().get("budget").cloned())
                .and_then(|b| b.as_object().cloned())
                .unwrap_or_default()
        };
        let free = ceilings("free");
        let pro = ceilings("pro");
        let mut props = serde_json::Map::new();
        for (field, free_max) in &free {
            let pro_max = pro.get(field).cloned().unwrap_or_else(|| free_max.clone());
            props.insert(
                field.clone(),
                serde_json::json!({
                    "type": "integer",
                    "minimum": 1,
                    "maximum": free_max,
                    "description": format!(
                        "Free-plan ceiling {free_max}; pro ceiling {pro_max}. Maximum shown is \
                         the free floor -- see host.quickstart limits.plan.budget for your plan."
                    ),
                }),
            );
        }
        serde_json::Value::Object(props)
    }

    /// requirement 2/3: this plan's default [`crate::budget::BudgetLimits`]
    /// -- `max_child_calls` never exceeds
    /// [`crate::kinds::COMPOSE_CHILDREN_MAX`], even for a hand-edited
    /// `plans.toml` that names a higher one.
    pub fn budget_defaults(&self) -> crate::budget::BudgetLimits {
        crate::budget::BudgetLimits {
            max_child_calls: Some(
                self.budget_max_child_calls.min(crate::kinds::COMPOSE_CHILDREN_MAX as i64),
            ),
            max_est_tokens: Some(self.budget_max_est_tokens),
            max_tool_latency_ms: Some(self.budget_max_tool_latency_ms),
            max_wall_ms: Some(self.budget_max_wall_ms),
            alert_fraction: crate::budget::DEFAULT_ALERT_FRACTION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanCatalog {
    pub plans: Vec<Plan>,
}

/// requirement 2: one `(plan_name, defaulted_field_names)` entry per plan
/// that had at least one quota filled in from [`PlanCatalog::default_catalog`]
/// rather than named on disk -- [`PlanCatalog::from_toml`]'s own report,
/// aliased since clippy's `type_complexity` flags the bare nested type.
pub type DefaultedFieldsReport = Vec<(String, Vec<String>)>;

impl PlanCatalog {
    /// PRD-mcphost-metered-overage requirement 55: the published-numbers
    /// alignment (decided 2026-09-06) -- `free` (0, 50, 500, 2) and `pro`
    /// (19, 50, 100000, 20, with 50,000 calls/month included before usage
    /// billing) -- price_usd_month, tools_max, calls_per_day, secrets_max.
    /// mcphost-1 already carries this catalog as a hand-placed
    /// `plans.toml`, which [`Self::load_or_init`] honors over these
    /// defaults; this is only what seeds a *fresh* data dir (AC13).
    pub fn default_catalog() -> Self {
        Self {
            plans: vec![
                Plan {
                    name: "free".to_string(),
                    price_usd_month: 0,
                    tools_max: 50,
                    calls_per_day: 500,
                    secrets_max: 2,
                    description: "Free early access. No card required.".to_string(),
                    calls_included_month: 0,
                    overage_usd_per_1000_calls: 0,
                    // PRD-mcphost-tenant-state requirement 4: "free 5 MiB".
                    state_bytes_max: 5 * 1024 * 1024,
                    state_rows_max: 10_000,
                    state_ops_per_call_max: 200,
                    concurrent_calls_per_tenant: 4,
                    // PRD-mcphost-sharing requirement 4 (AC6): "free 3".
                    shared_tools_max: 3,
                    // PRD-mcphost-tenant-tables open question, resolved at
                    // build: "free 5 tables, 5,000 rows/table, 10 MiB total".
                    table_tables_max: 5,
                    table_rows_max: 5_000,
                    table_bytes_max: 10 * 1024 * 1024,
                    resources_max: 8,
                    resource_read_bytes_max: 1_048_576,
                    listen_streams_max: 16,
                    // PRD-mcphost-runs-and-jobs open question, resolved at
                    // build: "free job_max_s 300 and jobs_concurrent 1".
                    job_max_s: 300,
                    jobs_concurrent: 1,
                    // PRD-mcphost-schedules open question, resolved at
                    // build: "free 3 schedules, 5-minute minimum".
                    schedules_max: 3,
                    schedule_min_interval_s: 300,
                    // PRD-mcphost-inbound-events open question, resolved at
                    // build: "free 3 event triggers, 30 events/minute".
                    event_triggers_max: 3,
                    events_per_minute: 30,
                    event_body_bytes_max: 256 * 1024,
                    dead_letters_max: 100,
                    // PRD-mcphost-call-audit-export R4: "Free 7, Pro 90".
                    calls_retention_days: 7,
                    // PRD-mcphost-queue-primitive-v2 R9: "free 2, pro 20" queues,
                    // "free 1 000, pro 50 000" items, "free 2, pro 10" concurrency,
                    // "free 4 096, pro 65 536" bytes per item.
                    queues_max: 2,
                    queue_items_max: 1_000,
                    queue_concurrency_max: 2,
                    queue_item_bytes_max: 4_096,
                    // PRD-mcphost-key-delegate-child-keys R5: "Free 10,
                    // Pro 200" keys; "Free 86400, Pro 2592000" seconds.
                    delegated_keys_max: 10,
                    delegated_ttl_max_s: 86_400,
                    // PRD-mcphost-agent-inbox requirement 7: "free plan's
                    // msgs_per_hour is 60"; "free 2 000" inbox rows; "5"
                    // recipients per message.
                    msgs_per_hour: 60,
                    msg_body_bytes_max: 16 * 1024,
                    inbox_rows_max: 2_000,
                    recipients_per_msg_max: 5,
                    // PRD-mcphost-agent-consent requirement 2: "free plan's
                    // contact_requests_per_day is 20"; requirement 6:
                    // "free plan's urgent_per_day is 3".
                    contact_requests_per_day: 20,
                    urgent_per_day: 3,
                    // PRD-mcphost-tenant-data-export Open Questions:
                    // "free 50 MB".
                    export_bytes_max: 50 * 1024 * 1024,
                    // PRD-mcphost-tool-versions requirement 2: "free keeps 5
                    // versions".
                    versions_max: 5,
                    // PRD-mcphost-agent-channels open questions, resolved
                    // at build: "free channels_max 3, channel_posts_per_hour
                    // 120, channel_retention_days 14".
                    channels_max: 3,
                    sub_keys_max: 5,
                    channel_posts_per_hour: 120,
                    channel_retention_days: 14,
                    receipts_retention_days: 7,
                    tasks_open_max: 20,
                    // PRD-mcphost-document-store P0 requirement 5: "free
                    // 200" documents, "free 50 MiB".
                    docs_max: 200,
                    docs_bytes_max: 50 * 1024 * 1024,
                    // PRD-mcphost-docs-semantic-search P0 requirement 5:
                    // "docs_chunks_max (free 10 000, pro 50 000)".
                    docs_chunks_max: 10_000,
                    index_max: 3,
                    index_chunks_max: 20_000,
                    // PRD-mcphost-blob-put-get-signed-url R4: "free 100 /
                    // 50 MiB / 20 MiB".
                    blobs_max: 100,
                    blob_bytes_max: 50 * 1024 * 1024,
                    blob_max_bytes: 20 * 1024 * 1024,
                    confirm_rows_min: 100,
                    // PRD-mcphost-end-user-identity P1 requirement 6:
                    // "free 100" distinct end users.
                    end_users_max: 100,
                    // PRD-mcphost-upstream-token-vault requirement 2:
                    // "free 2" vault providers.
                    vault_providers_max: 2,
                    // PRD-mcphost-invite-links requirement 1: "free plan
                    // allows 3 live".
                    invites_max: 3,
                    org_members_max: 3,
                    asks_open_max: 5,
                    notify_channels_max: 2,
                    notifies_per_day: 20,
                    emails_per_day: 50,
                    drafts_per_day: 5,
                    sampling_tokens_per_day: 20_000,
                    chain_fanout_max: 20,
                    // PRD-mcphost-result-handles Open Questions: "free 64
                    // MiB" of live query-result handles.
                    table_handle_bytes_max: 64 * 1024 * 1024,
                    notes_max: 200,
                    syncs_max: 5,
                    sync_provider_calls_per_tick: 20,
                    // PRD-mcphost-run-budget-governor requirement 2: "free:
                    // 20 child calls, 200,000 est tokens, 30,000 ms tool
                    // latency, 60,000 ms wall".
                    budget_max_child_calls: 20,
                    budget_max_est_tokens: 200_000,
                    budget_max_tool_latency_ms: 30_000,
                    budget_max_wall_ms: 60_000,
                    perf_echo_p95_ms: 150,
                    perf_python_cold_p95_ms: 1500,
                    perf_http_p95_ms: 800,
                    // PRD-mcphost-sandbox-resource-limits-from-plan R1.
                    sandbox_cpu_s_max: 30,
                    sandbox_memory_mb_max: 256,
                    sandbox_wall_s_max: 32,
                    sandbox_pids_max: 16,
                    // PRD-mcphost-response-size-budget-explicit-v2 R1.
                    response_budget_bytes: 256 * 1024,
                },
                Plan {
                    name: "pro".to_string(),
                    price_usd_month: 19,
                    tools_max: 50,
                    calls_per_day: 100_000,
                    secrets_max: 20,
                    description: "Pro: a monthly price with calls included, then usage-billed."
                        .to_string(),
                    calls_included_month: 50_000,
                    overage_usd_per_1000_calls: 1,
                    // PRD-mcphost-tenant-state requirement 4: "pro 200 MiB".
                    state_bytes_max: 200 * 1024 * 1024,
                    state_rows_max: 100_000,
                    state_ops_per_call_max: 200,
                    concurrent_calls_per_tenant: 10,
                    // PRD-mcphost-sharing requirement 4: "pro 50".
                    shared_tools_max: 50,
                    // PRD-mcphost-tenant-tables open question, resolved at
                    // build: "pro 50 tables, 200,000 rows/table, 500 MiB
                    // total" -- same free/pro scaling shape as every other
                    // quota in this catalog.
                    table_tables_max: 50,
                    table_rows_max: 200_000,
                    table_bytes_max: 500 * 1024 * 1024,
                    resources_max: 64,
                    resource_read_bytes_max: 1_048_576,
                    listen_streams_max: 64,
                    // PRD-mcphost-runs-and-jobs: pro gets a longer deadline
                    // and more concurrent jobs than free, same free/pro
                    // scaling shape as every other quota above.
                    job_max_s: 900,
                    jobs_concurrent: 3,
                    // PRD-mcphost-schedules requirement 4: "pro 25
                    // schedules, 1-minute minimum".
                    schedules_max: 25,
                    schedule_min_interval_s: 60,
                    // PRD-mcphost-inbound-events requirement 4: "pro 25
                    // event triggers, 300 events/minute".
                    event_triggers_max: 25,
                    events_per_minute: 300,
                    event_body_bytes_max: 256 * 1024,
                    dead_letters_max: 1_000,
                    calls_retention_days: 90,
                    queues_max: 20,
                    queue_items_max: 50_000,
                    queue_concurrency_max: 10,
                    queue_item_bytes_max: 65_536,
                    delegated_keys_max: 200,
                    delegated_ttl_max_s: 2_592_000,
                    // PRD-mcphost-agent-inbox: pro gets a higher hourly
                    // send rate, inbox capacity and recipient cap than
                    // free, same free/pro scaling shape as every other
                    // quota above; open question with no published pro
                    // number, sized against the ~16x-40x ratio the rest of
                    // this catalog already uses.
                    msgs_per_hour: 2_000,
                    msg_body_bytes_max: 16 * 1024,
                    inbox_rows_max: 20_000,
                    recipients_per_msg_max: 20,
                    // PRD-mcphost-agent-consent: open question, no
                    // published pro number for either -- sized against the
                    // same free/pro ratio `msgs_per_hour` already uses
                    // (free 60 -> pro 2,000, ~33x): free 20 -> pro 500
                    // (~25x) for contact_requests_per_day, free 3 -> pro
                    // 100 (~33x) for urgent_per_day.
                    contact_requests_per_day: 500,
                    urgent_per_day: 100,
                    // PRD-mcphost-tenant-data-export Open Questions:
                    // "pro 1 GB".
                    export_bytes_max: 1024 * 1024 * 1024,
                    // PRD-mcphost-tool-versions requirement 2: "pro keeps 20
                    // versions".
                    versions_max: 20,
                    // PRD-mcphost-agent-channels: pro gets a higher channel
                    // cap, post rate and retention window than free, same
                    // free/pro scaling shape as every other quota above --
                    // open question, no published pro number, sized against
                    // the ~16x-33x ratio the rest of this catalog uses.
                    channels_max: 25,
                    sub_keys_max: 100,
                    channel_posts_per_hour: 2_000,
                    channel_retention_days: 90,
                    receipts_retention_days: 30,
                    tasks_open_max: 200,
                    // PRD-mcphost-document-store P0 requirement 5: "pro
                    // 20,000" documents, "pro 5 GiB".
                    docs_max: 20_000,
                    docs_bytes_max: 5 * 1024 * 1024 * 1024,
                    // PRD-mcphost-docs-semantic-search P0 requirement 5:
                    // "docs_chunks_max (free 10 000, pro 50 000)".
                    docs_chunks_max: 50_000,
                    index_max: 50,
                    index_chunks_max: 200_000,
                    // R4: "pro 10 000 / 2 GiB / 200 MiB".
                    blobs_max: 10_000,
                    blob_bytes_max: 2 * 1024 * 1024 * 1024,
                    blob_max_bytes: 200 * 1024 * 1024,
                    confirm_rows_min: 1_000,
                    // PRD-mcphost-end-user-identity P1 requirement 6:
                    // "pro 10,000" distinct end users.
                    end_users_max: 10_000,
                    // PRD-mcphost-upstream-token-vault requirement 2:
                    // "pro 20" vault providers.
                    vault_providers_max: 20,
                    // PRD-mcphost-invite-links requirement 1: "pro more" --
                    // open question, no published pro number, sized against
                    // the ~8x free/pro ratio `channels_max` already uses.
                    invites_max: 25,
                    org_members_max: 25,
                    asks_open_max: 100,
                    notify_channels_max: 10,
                    notifies_per_day: 1000,
                    emails_per_day: 2_000,
                    drafts_per_day: 100,
                    sampling_tokens_per_day: 500_000,
                    chain_fanout_max: 50,
                    // PRD-mcphost-result-handles: no published pro number
                    // -- sized against the same ~8x free/pro ratio
                    // `table_bytes_max` uses (10 MiB -> 500 MiB is 50x, but
                    // handles are short-lived scratch space, not a
                    // tenant's declared tables, so an 8x bump to 512 MiB
                    // is plenty of headroom without matching that ratio).
                    table_handle_bytes_max: 512 * 1024 * 1024,
                    notes_max: 5_000,
                    syncs_max: 50,
                    sync_provider_calls_per_tick: 200,
                    // PRD-mcphost-run-budget-governor requirement 2: "pro:
                    // 50 child calls, 2,000,000 est tokens, 120,000 ms tool
                    // latency, 600,000 ms wall".
                    budget_max_child_calls: 50,
                    budget_max_est_tokens: 2_000_000,
                    budget_max_tool_latency_ms: 120_000,
                    budget_max_wall_ms: 600_000,
                    perf_echo_p95_ms: 100,
                    perf_python_cold_p95_ms: 800,
                    perf_http_p95_ms: 500,
                    // PRD-mcphost-sandbox-resource-limits-from-plan R1.
                    sandbox_cpu_s_max: 60,
                    sandbox_memory_mb_max: 1024,
                    sandbox_wall_s_max: 62,
                    sandbox_pids_max: 64,
                    response_budget_bytes: 1024 * 1024,
                },
            ],
        }
    }

    pub fn get(&self, name: &str) -> Option<&Plan> {
        self.plans.iter().find(|p| p.name == name)
    }

    /// R2: `name`'s sandbox ceilings; an unknown plan name gets the
    /// `free` row's (the catalog's own default for an unrecognized name).
    pub fn sandbox_ceilings(&self, name: &str) -> SandboxCeilings {
        self.get(name)
            .or_else(|| self.get("free"))
            .map(Plan::sandbox_ceilings)
            .unwrap_or(SandboxCeilings::HOST_CAPS)
    }

    /// `$MCPHOST_PLANS_PATH`, defaulting to `<data_dir>/plans.toml`
    /// (requirement 1).
    pub fn path_from_env(data_dir: &Path) -> PathBuf {
        std::env::var("MCPHOST_PLANS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.join("plans.toml"))
    }

    /// AC1: if `path` doesn't exist yet, write [`Self::default_catalog`]
    /// there (so an operator can find and hand-edit it) and return it;
    /// otherwise parse whatever is already on disk.
    pub fn load_or_init(path: &Path) -> Result<Self, AppError> {
        if !path.exists() {
            let catalog = Self::default_catalog();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| AppError::Storage(format!("plans.toml directory: {e}")))?;
            }
            std::fs::write(path, catalog.to_toml())
                .map_err(|e| AppError::Storage(format!("write plans.toml: {e}")))?;
            return Ok(catalog);
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| AppError::Storage(format!("read plans.toml: {e}")))?;
        let (catalog, defaulted) = Self::from_toml(&text)?;
        // requirement 2: one INFO line per plan that had at least one
        // field filled in; a `plans.toml` naming every field (AC5) logs
        // nothing.
        for (plan, fields) in &defaulted {
            tracing::info!("plans.toml: plan={plan} defaulted=[{}]", fields.join(", "));
        }
        Ok(catalog)
    }

    /// A minimal, hand-written serializer for this crate's one fixed plan
    /// shape (an array of `[[plan]]` tables, string/integer fields only) --
    /// see [`Self::from_toml`]'s doc comment for why this isn't a general
    /// TOML writer (this crate has no `toml` dependency, the same
    /// rationale as `state::rfc3339_from_unix`'s hand-rolled calendar
    /// math).
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        for p in &self.plans {
            out.push_str("[[plan]]\n");
            out.push_str(&format!("name = {:?}\n", p.name));
            out.push_str(&format!("price_usd_month = {}\n", p.price_usd_month));
            out.push_str(&format!("tools_max = {}\n", p.tools_max));
            out.push_str(&format!("calls_per_day = {}\n", p.calls_per_day));
            out.push_str(&format!("secrets_max = {}\n", p.secrets_max));
            out.push_str(&format!("description = {:?}\n", p.description));
            out.push_str(&format!("calls_included_month = {}\n", p.calls_included_month));
            out.push_str(&format!(
                "overage_usd_per_1000_calls = {}\n",
                p.overage_usd_per_1000_calls
            ));
            out.push_str(&format!("state_bytes_max = {}\n", p.state_bytes_max));
            out.push_str(&format!("state_rows_max = {}\n", p.state_rows_max));
            out.push_str(&format!(
                "state_ops_per_call_max = {}\n",
                p.state_ops_per_call_max
            ));
            out.push_str(&format!(
                "concurrent_calls_per_tenant = {}\n",
                p.concurrent_calls_per_tenant
            ));
            out.push_str(&format!("shared_tools_max = {}\n", p.shared_tools_max));
            out.push_str(&format!("table_tables_max = {}\n", p.table_tables_max));
            out.push_str(&format!("table_rows_max = {}\n", p.table_rows_max));
            out.push_str(&format!("table_bytes_max = {}\n", p.table_bytes_max));
            out.push_str(&format!("resources_max = {}\n", p.resources_max));
            out.push_str(&format!("resource_read_bytes_max = {}\n", p.resource_read_bytes_max));
            out.push_str(&format!("listen_streams_max = {}\n", p.listen_streams_max));
            out.push_str(&format!("job_max_s = {}\n", p.job_max_s));
            out.push_str(&format!("jobs_concurrent = {}\n", p.jobs_concurrent));
            out.push_str(&format!("schedules_max = {}\n", p.schedules_max));
            out.push_str(&format!(
                "schedule_min_interval_s = {}\n",
                p.schedule_min_interval_s
            ));
            out.push_str(&format!("event_triggers_max = {}\n", p.event_triggers_max));
            out.push_str(&format!("events_per_minute = {}\n", p.events_per_minute));
            out.push_str(&format!(
                "event_body_bytes_max = {}\n",
                p.event_body_bytes_max
            ));
            out.push_str(&format!("dead_letters_max = {}\n", p.dead_letters_max));
            out.push_str(&format!("calls_retention_days = {}\n", p.calls_retention_days));
            out.push_str(&format!("queues_max = {}\n", p.queues_max));
            out.push_str(&format!("queue_items_max = {}\n", p.queue_items_max));
            out.push_str(&format!("queue_concurrency_max = {}\n", p.queue_concurrency_max));
            out.push_str(&format!("queue_item_bytes_max = {}\n", p.queue_item_bytes_max));
            out.push_str(&format!("delegated_keys_max = {}\n", p.delegated_keys_max));
            out.push_str(&format!("delegated_ttl_max_s = {}\n", p.delegated_ttl_max_s));
            out.push_str(&format!("msgs_per_hour = {}\n", p.msgs_per_hour));
            out.push_str(&format!("msg_body_bytes_max = {}\n", p.msg_body_bytes_max));
            out.push_str(&format!("inbox_rows_max = {}\n", p.inbox_rows_max));
            out.push_str(&format!(
                "recipients_per_msg_max = {}\n",
                p.recipients_per_msg_max
            ));
            out.push_str(&format!(
                "contact_requests_per_day = {}\n",
                p.contact_requests_per_day
            ));
            out.push_str(&format!("urgent_per_day = {}\n", p.urgent_per_day));
            out.push_str(&format!("export_bytes_max = {}\n", p.export_bytes_max));
            out.push_str(&format!("versions_max = {}\n", p.versions_max));
            out.push_str(&format!("channels_max = {}\n", p.channels_max));
            out.push_str(&format!("sub_keys_max = {}\n", p.sub_keys_max));
            out.push_str(&format!(
                "channel_posts_per_hour = {}\n",
                p.channel_posts_per_hour
            ));
            out.push_str(&format!(
                "channel_retention_days = {}\n",
                p.channel_retention_days
            ));
            out.push_str(&format!(
                "receipts_retention_days = {}\n",
                p.receipts_retention_days
            ));
            out.push_str(&format!("tasks_open_max = {}\n", p.tasks_open_max));
            out.push_str(&format!("docs_max = {}\n", p.docs_max));
            out.push_str(&format!("docs_bytes_max = {}\n", p.docs_bytes_max));
            out.push_str(&format!("docs_chunks_max = {}\n", p.docs_chunks_max));
            out.push_str(&format!("index_max = {}\n", p.index_max));
            out.push_str(&format!("index_chunks_max = {}\n", p.index_chunks_max));
            out.push_str(&format!("blobs_max = {}\n", p.blobs_max));
            out.push_str(&format!("blob_bytes_max = {}\n", p.blob_bytes_max));
            out.push_str(&format!("blob_max_bytes = {}\n", p.blob_max_bytes));
            out.push_str(&format!("confirm_rows_min = {}\n", p.confirm_rows_min));
            out.push_str(&format!("end_users_max = {}\n", p.end_users_max));
            out.push_str(&format!(
                "vault_providers_max = {}\n",
                p.vault_providers_max
            ));
            out.push_str(&format!("invites_max = {}\n", p.invites_max));
            out.push_str(&format!("org_members_max = {}\n", p.org_members_max));
            out.push_str(&format!("asks_open_max = {}\n", p.asks_open_max));
            out.push_str(&format!("notify_channels_max = {}\n", p.notify_channels_max));
            out.push_str(&format!("notifies_per_day = {}\n", p.notifies_per_day));
            out.push_str(&format!("emails_per_day = {}\n", p.emails_per_day));
            out.push_str(&format!("drafts_per_day = {}\n", p.drafts_per_day));
            out.push_str(&format!("sampling_tokens_per_day = {}\n", p.sampling_tokens_per_day));
            out.push_str(&format!("chain_fanout_max = {}\n", p.chain_fanout_max));
            out.push_str(&format!(
                "table_handle_bytes_max = {}\n",
                p.table_handle_bytes_max
            ));
            out.push_str(&format!("notes_max = {}\n", p.notes_max));
            out.push_str(&format!("syncs_max = {}\n", p.syncs_max));
            out.push_str(&format!("sync_provider_calls_per_tick = {}\n", p.sync_provider_calls_per_tick));
            out.push_str(&format!(
                "budget_max_child_calls = {}\n",
                p.budget_max_child_calls
            ));
            out.push_str(&format!(
                "budget_max_est_tokens = {}\n",
                p.budget_max_est_tokens
            ));
            out.push_str(&format!(
                "budget_max_tool_latency_ms = {}\n",
                p.budget_max_tool_latency_ms
            ));
            out.push_str(&format!("budget_max_wall_ms = {}\n", p.budget_max_wall_ms));
            out.push_str(&format!("perf_echo_p95_ms = {}\n", p.perf_echo_p95_ms));
            out.push_str(&format!(
                "perf_python_cold_p95_ms = {}\n",
                p.perf_python_cold_p95_ms
            ));
            out.push_str(&format!("perf_http_p95_ms = {}\n", p.perf_http_p95_ms));
            out.push_str(&format!("sandbox_cpu_s_max = {}\n", p.sandbox_cpu_s_max));
            out.push_str(&format!("sandbox_memory_mb_max = {}\n", p.sandbox_memory_mb_max));
            out.push_str(&format!("sandbox_wall_s_max = {}\n", p.sandbox_wall_s_max));
            out.push_str(&format!("sandbox_pids_max = {}\n", p.sandbox_pids_max));
            out.push_str(&format!("response_budget_bytes = {}\n", p.response_budget_bytes));
            out.push('\n');
        }
        out
    }

    /// Parses exactly the shape [`Self::to_toml`] writes: one or more
    /// `[[plan]]` tables, each a run of `key = value` lines (a
    /// double-quoted string or a bare integer), blank lines and `#`
    /// comments ignored. An operator who hand-edits `plans.toml` (Open
    /// Questions: "confirm or change in plans.toml before the first
    /// listing") must stick to this shape -- this is not a general TOML
    /// parser, deliberately, to avoid a new dependency for a file this
    /// crate itself writes the only complex form of.
    pub fn from_toml(text: &str) -> Result<(Self, DefaultedFieldsReport), AppError> {
        let defaults = Self::default_catalog();
        let mut plans = Vec::new();
        let mut defaulted_report = Vec::new();
        let mut current: Option<PlanBuilder> = None;
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line == "[[plan]]" {
                if let Some(builder) = current.take() {
                    plans.push(Self::finalize_plan(builder, &defaults, &mut defaulted_report)?);
                }
                current = Some(PlanBuilder::default());
                continue;
            }
            let Some(builder) = current.as_mut() else {
                continue; // ignore stray lines before the first table
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            let str_value = || value.trim_matches('"').to_string();
            let int_value = || value.parse::<i64>().unwrap_or(0);
            match key {
                "name" => builder.name = Some(str_value()),
                "price_usd_month" => builder.price_usd_month = Some(int_value()),
                "tools_max" => builder.tools_max = Some(int_value()),
                "calls_per_day" => builder.calls_per_day = Some(int_value()),
                "secrets_max" => builder.secrets_max = Some(int_value()),
                "description" => builder.description = Some(str_value()),
                "calls_included_month" => builder.calls_included_month = Some(int_value()),
                "overage_usd_per_1000_calls" => {
                    builder.overage_usd_per_1000_calls = Some(int_value())
                }
                "state_bytes_max" => builder.state_bytes_max = Some(int_value()),
                "state_rows_max" => builder.state_rows_max = Some(int_value()),
                "state_ops_per_call_max" => builder.state_ops_per_call_max = Some(int_value()),
                "concurrent_calls_per_tenant" => {
                    builder.concurrent_calls_per_tenant = Some(int_value())
                }
                "shared_tools_max" => builder.shared_tools_max = Some(int_value()),
                "table_tables_max" => builder.table_tables_max = Some(int_value()),
                "table_rows_max" => builder.table_rows_max = Some(int_value()),
                "table_bytes_max" => builder.table_bytes_max = Some(int_value()),
                "resources_max" => builder.resources_max = Some(int_value()),
                "resource_read_bytes_max" => builder.resource_read_bytes_max = Some(int_value()),
                "listen_streams_max" => builder.listen_streams_max = Some(int_value()),
                "job_max_s" => builder.job_max_s = Some(int_value()),
                "jobs_concurrent" => builder.jobs_concurrent = Some(int_value()),
                "schedules_max" => builder.schedules_max = Some(int_value()),
                "schedule_min_interval_s" => {
                    builder.schedule_min_interval_s = Some(int_value())
                }
                "event_triggers_max" => builder.event_triggers_max = Some(int_value()),
                "events_per_minute" => builder.events_per_minute = Some(int_value()),
                "event_body_bytes_max" => builder.event_body_bytes_max = Some(int_value()),
                "dead_letters_max" => builder.dead_letters_max = Some(int_value()),
                "calls_retention_days" => builder.calls_retention_days = Some(int_value()),
                "queues_max" => builder.queues_max = Some(int_value()),
                "queue_items_max" => builder.queue_items_max = Some(int_value()),
                "queue_concurrency_max" => builder.queue_concurrency_max = Some(int_value()),
                "queue_item_bytes_max" => builder.queue_item_bytes_max = Some(int_value()),
                "delegated_keys_max" => builder.delegated_keys_max = Some(int_value()),
                "delegated_ttl_max_s" => builder.delegated_ttl_max_s = Some(int_value()),
                "msgs_per_hour" => builder.msgs_per_hour = Some(int_value()),
                "msg_body_bytes_max" => builder.msg_body_bytes_max = Some(int_value()),
                "inbox_rows_max" => builder.inbox_rows_max = Some(int_value()),
                "recipients_per_msg_max" => builder.recipients_per_msg_max = Some(int_value()),
                "contact_requests_per_day" => builder.contact_requests_per_day = Some(int_value()),
                "urgent_per_day" => builder.urgent_per_day = Some(int_value()),
                "export_bytes_max" => builder.export_bytes_max = Some(int_value()),
                "versions_max" => builder.versions_max = Some(int_value()),
                "channels_max" => builder.channels_max = Some(int_value()),
                "sub_keys_max" => builder.sub_keys_max = Some(int_value()),
                "channel_posts_per_hour" => builder.channel_posts_per_hour = Some(int_value()),
                "channel_retention_days" => builder.channel_retention_days = Some(int_value()),
                "receipts_retention_days" => builder.receipts_retention_days = Some(int_value()),
                "tasks_open_max" => builder.tasks_open_max = Some(int_value()),
                "docs_max" => builder.docs_max = Some(int_value()),
                "docs_bytes_max" => builder.docs_bytes_max = Some(int_value()),
                "docs_chunks_max" => builder.docs_chunks_max = Some(int_value()),
                "index_max" => builder.index_max = Some(int_value()),
                "index_chunks_max" => builder.index_chunks_max = Some(int_value()),
                "blobs_max" => builder.blobs_max = Some(int_value()),
                "blob_bytes_max" => builder.blob_bytes_max = Some(int_value()),
                "blob_max_bytes" => builder.blob_max_bytes = Some(int_value()),
                "confirm_rows_min" => builder.confirm_rows_min = Some(int_value()),
                "end_users_max" => builder.end_users_max = Some(int_value()),
                "vault_providers_max" => builder.vault_providers_max = Some(int_value()),
                "invites_max" => builder.invites_max = Some(int_value()),
                "org_members_max" => builder.org_members_max = Some(int_value()),
                "asks_open_max" => builder.asks_open_max = Some(int_value()),
                "notify_channels_max" => builder.notify_channels_max = Some(int_value()),
                "notifies_per_day" => builder.notifies_per_day = Some(int_value()),
                "emails_per_day" => builder.emails_per_day = Some(int_value()),
                "drafts_per_day" => builder.drafts_per_day = Some(int_value()),
                "sampling_tokens_per_day" => builder.sampling_tokens_per_day = Some(int_value()),
                "chain_fanout_max" => builder.chain_fanout_max = Some(int_value()),
                "table_handle_bytes_max" => builder.table_handle_bytes_max = Some(int_value()),
                "notes_max" => builder.notes_max = Some(int_value()),
                "syncs_max" => builder.syncs_max = Some(int_value()),
                "sync_provider_calls_per_tick" => builder.sync_provider_calls_per_tick = Some(int_value()),
                "budget_max_child_calls" => builder.budget_max_child_calls = Some(int_value()),
                "budget_max_est_tokens" => builder.budget_max_est_tokens = Some(int_value()),
                "budget_max_tool_latency_ms" => {
                    builder.budget_max_tool_latency_ms = Some(int_value())
                }
                "budget_max_wall_ms" => builder.budget_max_wall_ms = Some(int_value()),
                "perf_echo_p95_ms" => builder.perf_echo_p95_ms = Some(int_value()),
                "perf_python_cold_p95_ms" => builder.perf_python_cold_p95_ms = Some(int_value()),
                "perf_http_p95_ms" => builder.perf_http_p95_ms = Some(int_value()),
                "sandbox_cpu_s_max" => builder.sandbox_cpu_s_max = Some(int_value()),
                "sandbox_memory_mb_max" => builder.sandbox_memory_mb_max = Some(int_value()),
                "sandbox_wall_s_max" => builder.sandbox_wall_s_max = Some(int_value()),
                "sandbox_pids_max" => builder.sandbox_pids_max = Some(int_value()),
                "response_budget_bytes" => builder.response_budget_bytes = Some(int_value()),
                _ => {}
            }
        }
        if let Some(builder) = current.take() {
            plans.push(Self::finalize_plan(builder, &defaults, &mut defaulted_report)?);
        }
        if plans.is_empty() {
            return Err(AppError::Storage(
                "plans.toml has no [[plan]] entries".to_string(),
            ));
        }
        Ok((Self { plans }, defaulted_report))
    }

    /// requirement 1: looks up `builder`'s own default row by name (`free`
    /// for a name absent from [`Self::default_catalog`], e.g. AC3's `team`)
    /// and hands it to [`PlanBuilder::build`]; requirement 2: records this
    /// plan's defaulted field names in `report` when it defaulted any.
    fn finalize_plan(
        builder: PlanBuilder,
        defaults: &Self,
        report: &mut DefaultedFieldsReport,
    ) -> Result<Plan, AppError> {
        let default_name = builder.name.as_deref().unwrap_or("free");
        let default_plan = defaults
            .get(default_name)
            .or_else(|| defaults.get("free"))
            .expect("default_catalog always has a free plan");
        let (plan, defaulted) = builder.build(default_plan)?;
        if !defaulted.is_empty() {
            report.push((plan.name.clone(), defaulted));
        }
        Ok(plan)
    }
}

#[derive(Default)]
struct PlanBuilder {
    name: Option<String>,
    price_usd_month: Option<i64>,
    tools_max: Option<i64>,
    calls_per_day: Option<i64>,
    secrets_max: Option<i64>,
    description: Option<String>,
    calls_included_month: Option<i64>,
    overage_usd_per_1000_calls: Option<i64>,
    state_bytes_max: Option<i64>,
    state_rows_max: Option<i64>,
    state_ops_per_call_max: Option<i64>,
    concurrent_calls_per_tenant: Option<i64>,
    shared_tools_max: Option<i64>,
    table_tables_max: Option<i64>,
    table_rows_max: Option<i64>,
    table_bytes_max: Option<i64>,
    resources_max: Option<i64>,
    resource_read_bytes_max: Option<i64>,
    listen_streams_max: Option<i64>,
    job_max_s: Option<i64>,
    jobs_concurrent: Option<i64>,
    schedules_max: Option<i64>,
    schedule_min_interval_s: Option<i64>,
    event_triggers_max: Option<i64>,
    events_per_minute: Option<i64>,
    event_body_bytes_max: Option<i64>,
    dead_letters_max: Option<i64>,
    calls_retention_days: Option<i64>,
    queues_max: Option<i64>,
    queue_items_max: Option<i64>,
    queue_concurrency_max: Option<i64>,
    queue_item_bytes_max: Option<i64>,
    delegated_keys_max: Option<i64>,
    delegated_ttl_max_s: Option<i64>,
    msgs_per_hour: Option<i64>,
    msg_body_bytes_max: Option<i64>,
    inbox_rows_max: Option<i64>,
    recipients_per_msg_max: Option<i64>,
    contact_requests_per_day: Option<i64>,
    urgent_per_day: Option<i64>,
    export_bytes_max: Option<i64>,
    versions_max: Option<i64>,
    channels_max: Option<i64>,
    sub_keys_max: Option<i64>,
    channel_posts_per_hour: Option<i64>,
    channel_retention_days: Option<i64>,
    receipts_retention_days: Option<i64>,
    tasks_open_max: Option<i64>,
    docs_max: Option<i64>,
    docs_bytes_max: Option<i64>,
    docs_chunks_max: Option<i64>,
    index_max: Option<i64>,
    index_chunks_max: Option<i64>,
    blobs_max: Option<i64>,
    blob_bytes_max: Option<i64>,
    blob_max_bytes: Option<i64>,
    confirm_rows_min: Option<i64>,
    end_users_max: Option<i64>,
    vault_providers_max: Option<i64>,
    invites_max: Option<i64>,
    org_members_max: Option<i64>,
    asks_open_max: Option<i64>,
    notify_channels_max: Option<i64>,
    notifies_per_day: Option<i64>,
    emails_per_day: Option<i64>,
    drafts_per_day: Option<i64>,
    sampling_tokens_per_day: Option<i64>,
    chain_fanout_max: Option<i64>,
    table_handle_bytes_max: Option<i64>,
    notes_max: Option<i64>,
    syncs_max: Option<i64>,
    sync_provider_calls_per_tick: Option<i64>,
    budget_max_child_calls: Option<i64>,
    budget_max_est_tokens: Option<i64>,
    budget_max_tool_latency_ms: Option<i64>,
    budget_max_wall_ms: Option<i64>,
    perf_echo_p95_ms: Option<i64>,
    perf_python_cold_p95_ms: Option<i64>,
    perf_http_p95_ms: Option<i64>,
    sandbox_cpu_s_max: Option<i64>,
    sandbox_memory_mb_max: Option<i64>,
    sandbox_wall_s_max: Option<i64>,
    sandbox_pids_max: Option<i64>,
    response_budget_bytes: Option<i64>,
}

impl PlanBuilder {
    /// PRD-mcphost-plan-catalog-state-quota-defaults requirement 1: every
    /// `Option<i64>` quota absent from the on-disk file is filled from
    /// `defaults` -- the loading plan's own row in
    /// [`PlanCatalog::default_catalog`] (already resolved by name, `free`
    /// for an unrecognized one, by [`PlanCatalog::finalize_plan`]) -- never
    /// a literal duplicated here. Returns the built [`Plan`] alongside the
    /// list of field names this call defaulted, in field order, for
    /// [`PlanCatalog::from_toml`] to report (requirement 2).
    fn build(self, defaults: &Plan) -> Result<(Plan, Vec<String>), AppError> {
        let name = self
            .name
            .ok_or_else(|| AppError::Storage("plans.toml: a [[plan]] is missing name".into()))?;
        let mut defaulted = Vec::new();
        macro_rules! quota {
            ($field:ident) => {{
                if self.$field.is_none() {
                    defaulted.push(stringify!($field).to_string());
                }
                self.$field.unwrap_or(defaults.$field)
            }};
        }
        let plan = Plan {
            name,
            price_usd_month: quota!(price_usd_month),
            tools_max: quota!(tools_max),
            calls_per_day: quota!(calls_per_day),
            secrets_max: quota!(secrets_max),
            description: self.description.unwrap_or_else(|| defaults.description.clone()),
            calls_included_month: quota!(calls_included_month),
            overage_usd_per_1000_calls: quota!(overage_usd_per_1000_calls),
            state_bytes_max: quota!(state_bytes_max),
            state_rows_max: quota!(state_rows_max),
            state_ops_per_call_max: quota!(state_ops_per_call_max),
            concurrent_calls_per_tenant: quota!(concurrent_calls_per_tenant),
            shared_tools_max: quota!(shared_tools_max),
            table_tables_max: quota!(table_tables_max),
            table_rows_max: quota!(table_rows_max),
            table_bytes_max: quota!(table_bytes_max),
            resources_max: quota!(resources_max),
            resource_read_bytes_max: quota!(resource_read_bytes_max),
            listen_streams_max: quota!(listen_streams_max),
            job_max_s: quota!(job_max_s),
            jobs_concurrent: quota!(jobs_concurrent),
            schedules_max: quota!(schedules_max),
            schedule_min_interval_s: quota!(schedule_min_interval_s),
            event_triggers_max: quota!(event_triggers_max),
            events_per_minute: quota!(events_per_minute),
            event_body_bytes_max: quota!(event_body_bytes_max),
            dead_letters_max: quota!(dead_letters_max),
            calls_retention_days: quota!(calls_retention_days),
            queues_max: quota!(queues_max),
            queue_items_max: quota!(queue_items_max),
            queue_concurrency_max: quota!(queue_concurrency_max),
            queue_item_bytes_max: quota!(queue_item_bytes_max),
            delegated_keys_max: quota!(delegated_keys_max),
            delegated_ttl_max_s: quota!(delegated_ttl_max_s),
            msgs_per_hour: quota!(msgs_per_hour),
            msg_body_bytes_max: quota!(msg_body_bytes_max),
            inbox_rows_max: quota!(inbox_rows_max),
            recipients_per_msg_max: quota!(recipients_per_msg_max),
            contact_requests_per_day: quota!(contact_requests_per_day),
            urgent_per_day: quota!(urgent_per_day),
            export_bytes_max: quota!(export_bytes_max),
            versions_max: quota!(versions_max),
            channels_max: quota!(channels_max),
            sub_keys_max: quota!(sub_keys_max),
            channel_posts_per_hour: quota!(channel_posts_per_hour),
            channel_retention_days: quota!(channel_retention_days),
            receipts_retention_days: quota!(receipts_retention_days),
            tasks_open_max: quota!(tasks_open_max),
            docs_max: quota!(docs_max),
            docs_bytes_max: quota!(docs_bytes_max),
            docs_chunks_max: quota!(docs_chunks_max),
            index_max: quota!(index_max),
            index_chunks_max: quota!(index_chunks_max),
            blobs_max: quota!(blobs_max),
            blob_bytes_max: quota!(blob_bytes_max),
            blob_max_bytes: quota!(blob_max_bytes),
            confirm_rows_min: quota!(confirm_rows_min),
            end_users_max: quota!(end_users_max),
            vault_providers_max: quota!(vault_providers_max),
            invites_max: quota!(invites_max),
            org_members_max: quota!(org_members_max),
            asks_open_max: quota!(asks_open_max),
            notify_channels_max: quota!(notify_channels_max),
            notifies_per_day: quota!(notifies_per_day),
            emails_per_day: quota!(emails_per_day),
            drafts_per_day: quota!(drafts_per_day),
            sampling_tokens_per_day: quota!(sampling_tokens_per_day),
            chain_fanout_max: quota!(chain_fanout_max),
            table_handle_bytes_max: quota!(table_handle_bytes_max),
            notes_max: quota!(notes_max),
            syncs_max: quota!(syncs_max),
            sync_provider_calls_per_tick: quota!(sync_provider_calls_per_tick),
            budget_max_child_calls: quota!(budget_max_child_calls),
            budget_max_est_tokens: quota!(budget_max_est_tokens),
            budget_max_tool_latency_ms: quota!(budget_max_tool_latency_ms),
            budget_max_wall_ms: quota!(budget_max_wall_ms),
            perf_echo_p95_ms: quota!(perf_echo_p95_ms),
            perf_python_cold_p95_ms: quota!(perf_python_cold_p95_ms),
            perf_http_p95_ms: quota!(perf_http_p95_ms),
            sandbox_cpu_s_max: quota!(sandbox_cpu_s_max),
            sandbox_memory_mb_max: quota!(sandbox_memory_mb_max),
            sandbox_wall_s_max: quota!(sandbox_wall_s_max),
            sandbox_pids_max: quota!(sandbox_pids_max),
            response_budget_bytes: quota!(response_budget_bytes),
        };
        Ok((plan, defaulted))
    }
}

/// The validator's registration for what `plans` owns (R3): a call's `budget`
/// above the CALLER'S plan ceiling is refused `budget_ceiling_exceeded` (with
/// `ceiling`/`requested`/`see`) by the dispatch, and a larger plan's caller may
/// send what the default catalog's published `maximum` documents as the free
/// ceiling -- so the schema's `maximum` under `/budget` is not enforced
/// by the descriptor validator.
pub const ARG_OWNERS: &[crate::host_args::ArgOwner] = &[crate::host_args::ArgOwner {
    applies: |tool| matches!(tool.replace('_', ".").as_str(), "host.tool.call" | "host.estimate"),
    path: "/budget",
    keywords: &["maximum", "type", "minimum"],
    codes: &["budget_ceiling_exceeded", "args_invalid"],
}];

#[cfg(test)]
mod tests {
    use super::*;

    /// PRD-mcphost-metered-overage AC13: the published-numbers alignment,
    /// not grand-loop-billing's original defaults.
    #[test]
    fn default_catalog_has_free_and_pro_with_documented_values() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.price_usd_month, 0);
        assert_eq!(free.tools_max, 50);
        assert_eq!(free.calls_per_day, 500);
        assert_eq!(free.secrets_max, 2);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.price_usd_month, 19);
        assert_eq!(pro.tools_max, 50);
        assert_eq!(pro.calls_per_day, 100_000);
        assert_eq!(pro.secrets_max, 20);
        assert_eq!(pro.calls_included_month, 50_000);
        assert_eq!(pro.overage_usd_per_1000_calls, 1);
    }

    /// PRD-mcphost-tenant-state requirement 4: "free 5 MiB, pro 200 MiB
    /// by default".
    #[test]
    fn default_catalog_has_state_quotas() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.state_bytes_max, 5 * 1024 * 1024);
        assert_eq!(free.state_ops_per_call_max, 200);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.state_bytes_max, 200 * 1024 * 1024);
        assert_eq!(pro.state_ops_per_call_max, 200);
        assert!(pro.state_rows_max > free.state_rows_max);
    }

    /// PRD-mcphost-runs-and-jobs open question, resolved at build: "free
    /// job_max_s 300 and jobs_concurrent 1".
    #[test]
    fn default_catalog_has_job_quotas() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.job_max_s, 300);
        assert_eq!(free.jobs_concurrent, 1);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.job_max_s, 900);
        assert_eq!(pro.jobs_concurrent, 3);
        assert!(pro.job_max_s > free.job_max_s);
        assert!(pro.jobs_concurrent > free.jobs_concurrent);
    }

    /// PRD-mcphost-schedules open question, resolved at build: "free 3
    /// schedules / 300s minimum, pro 25 schedules / 60s minimum".
    #[test]
    fn default_catalog_has_schedule_quotas() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.schedules_max, 3);
        assert_eq!(free.schedule_min_interval_s, 300);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.schedules_max, 25);
        assert_eq!(pro.schedule_min_interval_s, 60);
        assert!(pro.schedules_max > free.schedules_max);
        assert!(pro.schedule_min_interval_s < free.schedule_min_interval_s);
    }

    /// PRD-mcphost-inbound-events requirement 4: "free 3 event triggers / 30
    /// events per minute, pro 25 event triggers / 300 events per minute,
    /// 256 KiB body cap on both".
    #[test]
    fn default_catalog_has_event_quotas() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.event_triggers_max, 3);
        assert_eq!(free.events_per_minute, 30);
        assert_eq!(free.event_body_bytes_max, 256 * 1024);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.event_triggers_max, 25);
        assert_eq!(pro.events_per_minute, 300);
        assert_eq!(pro.event_body_bytes_max, 256 * 1024);
        assert!(pro.event_triggers_max > free.event_triggers_max);
        assert!(pro.events_per_minute > free.events_per_minute);
    }

    /// PRD-mcphost-tenant-tables open question, resolved at build: "free 5
    /// tables / 5,000 rows / 10 MiB, pro 50 tables / 200,000 rows / 500 MiB".
    #[test]
    fn default_catalog_has_table_quotas() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.table_tables_max, 5);
        assert_eq!(free.table_rows_max, 5_000);
        assert_eq!(free.table_bytes_max, 10 * 1024 * 1024);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.table_tables_max, 50);
        assert_eq!(pro.table_rows_max, 200_000);
        assert_eq!(pro.table_bytes_max, 500 * 1024 * 1024);
        assert!(pro.table_tables_max > free.table_tables_max);
        assert!(pro.table_bytes_max > free.table_bytes_max);
    }

    /// PRD-mcphost-run-budget-governor requirement 2: "free: 20 child
    /// calls, 200,000 est tokens, 30,000 ms tool latency, 60,000 ms wall;
    /// pro: 50, 2,000,000, 120,000, 600,000."
    #[test]
    fn default_catalog_has_budget_quotas() {
        let catalog = PlanCatalog::default_catalog();
        let free = catalog.get("free").expect("free plan");
        assert_eq!(free.budget_max_child_calls, 20);
        assert_eq!(free.budget_max_est_tokens, 200_000);
        assert_eq!(free.budget_max_tool_latency_ms, 30_000);
        assert_eq!(free.budget_max_wall_ms, 60_000);
        let pro = catalog.get("pro").expect("pro plan");
        assert_eq!(pro.budget_max_child_calls, 50);
        assert_eq!(pro.budget_max_est_tokens, 2_000_000);
        assert_eq!(pro.budget_max_tool_latency_ms, 120_000);
        assert_eq!(pro.budget_max_wall_ms, 600_000);
    }

    /// requirement 2: `max_child_calls` never exceeds
    /// `COMPOSE_CHILDREN_MAX`, even for a hand-edited `plans.toml` naming a
    /// higher one.
    #[test]
    fn budget_defaults_clamps_max_child_calls_to_compose_children_max() {
        let mut plan = PlanCatalog::default_catalog().plans.remove(0);
        plan.budget_max_child_calls = 999;
        let limits = plan.budget_defaults();
        assert_eq!(
            limits.max_child_calls,
            Some(crate::kinds::COMPOSE_CHILDREN_MAX as i64)
        );
    }

    #[test]
    fn round_trips_through_toml() {
        let catalog = PlanCatalog::default_catalog();
        let text = catalog.to_toml();
        let (parsed, defaulted) = PlanCatalog::from_toml(&text).expect("parse own output");
        assert_eq!(parsed, catalog);
        assert!(defaulted.is_empty(), "a full file must default nothing: {defaulted:?}");
    }

    #[test]
    fn load_or_init_writes_defaults_when_absent() {
        let dir = std::env::temp_dir().join(format!("mcphost-plans-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plans.toml");
        let _ = std::fs::remove_file(&path);

        let catalog = PlanCatalog::load_or_init(&path).expect("load_or_init");
        assert!(path.exists());
        assert_eq!(catalog, PlanCatalog::default_catalog());

        // Second call reads the file back rather than rewriting it.
        let reloaded = PlanCatalog::load_or_init(&path).expect("reload");
        assert_eq!(reloaded, catalog);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_lines_and_comments_are_ignored() {
        let text = "\
# a comment
[[plan]]
name = \"free\"
price_usd_month = 0
tools_max = 3
calls_per_day = 500
secrets_max = 2
description = \"Free tier\"
state_bytes_max = 1048576
state_rows_max = 100
state_ops_per_call_max = 50
made_up_key = \"ignored\"
";
        let (catalog, _defaulted) = PlanCatalog::from_toml(text).expect("parse");
        assert_eq!(catalog.plans.len(), 1);
        assert_eq!(catalog.plans[0].name, "free");
    }
}
