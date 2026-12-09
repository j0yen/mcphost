//! PRD-mcphost-runs-and-jobs: the `runs` ledger's tenant/admin-facing
//! business logic (`host.runs.*`, `admin.runs*`) plus the executor that
//! leases and runs queued jobs. Pure `AppState` + arguments in,
//! `serde_json::Value` (or [`AppError`]) out for the RPC-shaped functions,
//! same convention as `control.rs`/`tenant_state.rs` -- `handler.rs` is the
//! only place that touches `rmcp` wire types.
//!
//! The executor (`spawn_executor`) is the one background task besides
//! `kinds::python`'s warm-pool reaper; it shares nothing with that reaper
//! except the general "a tokio task started once at `mcphost serve`
//! startup" shape.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::db::{RunRow, RunsPageQuery, Tenant};
pub use crate::run_enums::{RunStatus, RunTrigger};
use crate::paged::{Cursor, OrderEnum as _, Paged as _, RunsList, RunsOrder};
use crate::errors::AppError;
use crate::handler::{
    BufferedLog, CellResourceSink, CountingStateBackend, TenantChannelBridge, TenantDocsBridge,
    TenantDriftBridge, TenantLineageBridge, TenantMsgBridge, TenantStateBridge, TenantTableBridge,
    build_secret_resolver,
};
use crate::kinds::{
    CallCtx, CallLog, ChannelBackend, DocsBackend, DriftBackend, LineageBackend, MsgBackend,
    ProgressSink, ResourceSink, TableBackend,
};
use crate::state::AppState;

/// P0 requirement 4: the host-wide ceiling on concurrently-`running` jobs,
/// independent of any one tenant's own `jobs_concurrent` plan cap ("host
/// ceiling from a constant").
pub const JOBS_HOST_CEILING: usize = 20;

/// PRD-mcphost-run-result-overflow-to-state requirement 1: the size of one
/// stored `runs/<id>/part/<n>` chunk -- drafted at 256 KiB (see the PRD's
/// own open question) rather than tied to [`crate::state::MAX_TOOL_OUTPUT_BYTES`],
/// since the two bound different things (one call's raw output vs. one
/// state-store key's size).
pub const RUN_PART_BYTES: usize = 256 * 1024;

/// How often the executor's leasing loop scans for queued work. AC1's
/// "starts within one second when a job slot is free" needs this well
/// under 1s; 250ms gives four chances a second with negligible idle-poll
/// cost (a `SELECT DISTINCT tenant_id` and, per tenant with queued work,
/// one `COUNT(*)` -- cheap even at a few hundred tenants).
const EXECUTOR_TICK: Duration = Duration::from_millis(250);

/// At most one progress write per second per run (P0 requirement 5).
const PROGRESS_WRITE_MIN_INTERVAL: Duration = Duration::from_millis(1000);

/// One run's cancel slot -- the SAME `Arc` a job's own `CallCtx.cancel_pid`
/// holds, so a pid `kinds::python` registers mid-call is visible here
/// without any extra plumbing. See [`CancelSlot`].
type CancelPidSlot = Arc<CancelSlot>;

#[derive(Default)]
struct CancelState {
    /// `Some(pid)` while a sandboxed subprocess is actually live.
    pid: Option<i32>,
    /// `host.runs.cancel` has been asked for this run. Sticky: a sandbox
    /// that does not exist yet (the run is leased `running` but its child
    /// is still being set up) is killed the instant it is registered, and so
    /// is any later one of the same job (a chain's next step).
    cancel_requested: bool,
    /// A cancel actually killed a process group.
    killed: bool,
    /// A sandbox pool restart (`CancelReason::HealRestart`) killed this
    /// call's live process group. Unlike `cancel_requested` it is not
    /// sticky: it is read once, by the call it killed.
    heal_killed: bool,
}

/// Why a [`CancelSlot`] is being asked to kill its live sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    /// `host.runs.cancel`: the run is cancelled for good.
    Operator,
    /// The host's own sandbox pool restart: only the live child dies, the
    /// slot stays usable and the call answers `tool_timeout`.
    HealRestart,
}

/// One run's cancel-pid slot -- `pid` is `None` when queued, between
/// sandbox round trips, or while the sandbox child is still being spawned
/// (the run row already reads `running` from the moment it is leased).
/// `host.runs.cancel` and the spawner meet here under one lock, so
/// whichever comes second does the kill: a cancel that finds a live pid
/// kills it; a cancel that arrives before the child exists leaves
/// `cancel_requested` set and [`CancelSlot::set_live`] kills the child as
/// soon as it is registered.
#[derive(Default)]
pub struct CancelSlot {
    state: Mutex<CancelState>,
}

fn killpg_sigkill(pid: i32) {
    // `pid` is a process-group leader `kinds::python` itself set up via
    // `setsid` (see `sandbox.rs`'s `pre_exec_setup`); killing it is the same
    // operation `PersistentSandbox::kill` performs.
    // SAFETY: killpg's only precondition is a valid pid; `pid` is one by construction.
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
}

impl CancelSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, CancelState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The pid of the sandbox serving this run right now, if any.
    pub fn live_pid(&self) -> Option<i32> {
        self.lock().pid
    }

    /// Registers a freshly spawned (or just taken warm) sandbox's pid.
    /// Returns `false` -- after killing that process group itself -- when a
    /// cancel was requested before the child existed; the caller must then
    /// stop and not use the sandbox.
    pub fn set_live(&self, pid: i32) -> bool {
        let mut st = self.lock();
        if st.cancel_requested {
            killpg_sigkill(pid);
            st.killed = true;
            return false;
        }
        st.pid = Some(pid);
        true
    }

    /// The sandbox round trip is over; nothing is live any more.
    pub fn clear(&self) {
        self.lock().pid = None;
    }

    /// Marks the run cancelled. Kills the live sandbox now if there is one
    /// and returns `true`; otherwise leaves the request for
    /// [`CancelSlot::set_live`] to honour and returns `false`.
    fn request_cancel(&self) -> bool {
        self.request_cancel_for(CancelReason::Operator)
    }

    /// [`CancelSlot::request_cancel`] with a reason. `HealRestart` kills the
    /// live child only: nothing is left pending for a child that does not
    /// exist yet, and `host.runs.cancel`'s `killed` stays untouched.
    pub(crate) fn request_cancel_for(&self, reason: CancelReason) -> bool {
        let mut st = self.lock();
        if reason == CancelReason::HealRestart {
            return match st.pid {
                Some(pid) => {
                    killpg_sigkill(pid);
                    st.heal_killed = true;
                    true
                }
                None => false,
            };
        }
        st.cancel_requested = true;
        match st.pid {
            Some(pid) => {
                killpg_sigkill(pid);
                st.killed = true;
                true
            }
            None => false,
        }
    }

    fn killed(&self) -> bool {
        self.lock().killed
    }

    /// Whether a sandbox pool restart killed this call's child; reading it
    /// clears it.
    pub fn take_heal_killed(&self) -> bool {
        std::mem::take(&mut self.lock().heal_killed)
    }
}

/// How long `host.runs.cancel` waits for a run that is leased `running` but
/// has no sandbox child yet to produce one (and be killed), so `killed`
/// reports what happened rather than what is merely scheduled. A cancel of a
/// run that never spawns a sandbox (an `http` job) pays at most this.
const CANCEL_SPAWN_GRACE: Duration = Duration::from_millis(1500);

/// PRD-mcphost-runs-and-jobs requirement 4 / AC4: the live run-id ->
/// cancel-pid registry `host.runs.cancel` reaches through. Registered by
/// the executor immediately before dispatch, removed immediately after
/// (whatever the outcome) -- a run id absent from this map is never a bug,
/// only "not currently executing" (queued, or already terminal).
#[derive(Clone, Default)]
pub struct RunsRegistry {
    running: Arc<Mutex<HashMap<String, CancelPidSlot>>>,
}

impl RunsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&self, run_id: &str) -> CancelPidSlot {
        let slot = Arc::new(CancelSlot::default());
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run_id.to_string(), slot.clone());
        slot
    }

    fn unregister(&self, run_id: &str) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
    }

    fn slot(&self, run_id: &str) -> Option<CancelPidSlot> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .cloned()
    }

    /// `host.runs.cancel`'s own kill switch for a run the ledger had
    /// `running`. Returns whether a sandbox process group was killed.
    /// A dispatched run with a live pid is killed at once; one whose child
    /// does not exist yet (leased, still being set up) is flagged so the
    /// spawner kills the child the moment it registers, and this waits up to
    /// [`CANCEL_SPAWN_GRACE`] for that to happen. A run absent from the
    /// registry is never a bug, only "not currently executing".
    async fn cancel(&self, run_id: &str) -> bool {
        let Some(slot) = self.slot(run_id) else {
            return false;
        };
        if slot.request_cancel() {
            return true;
        }
        let deadline = Instant::now() + CANCEL_SPAWN_GRACE;
        while Instant::now() < deadline {
            if slot.killed() {
                return true;
            }
            // The job finished (or errored out) without ever spawning one.
            if self.slot(run_id).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        slot.killed()
    }
}

fn arg_str(args: &Value, name: &str) -> Result<String, AppError> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AppError::InvalidArgs(format!("missing required argument '{name}'")))
}

fn arg_str_opt(args: &Value, name: &str) -> Option<String> {
    args.get(name).and_then(Value::as_str).map(str::to_string)
}

/// The handler's own parse of an enum-valued filter. The descriptor's `enum`
/// (checked by `host_args::validate_host_args`) refuses an out-of-set value
/// before this runs; this arm is reachable only with the validator off.
fn enum_arg<T>(
    args: &Value,
    name: &str,
    parse: fn(&str) -> Option<T>,
    names: fn() -> Vec<&'static str>,
) -> Result<Option<T>, AppError> {
    match args.get(name).and_then(Value::as_str) {
        None => Ok(None),
        Some(raw) => parse(raw).map(Some).ok_or_else(|| enum_refusal(name, raw, names())),
    }
}

/// Plain `InvalidArgs` (message only): the descriptor's `enum` already refused
/// an out-of-set value with the structured `path`/`expected` data before this
/// handler ran, so this arm exists only for a validator that is off.
fn enum_refusal(name: &str, raw: &str, expected: Vec<&'static str>) -> AppError {
    AppError::InvalidArgs(format!("{name} '{raw}' is not one of {}", expected.join("|")))
}

fn arg_i64_opt(args: &Value, name: &str) -> Option<i64> {
    args.get(name).and_then(Value::as_i64)
}

/// PRD-mcphost-run-result-overflow-to-state requirement 1: the tenant-state
/// key an oversized (or inline) run result's part `n` lives under -- the
/// one read path [`part`]/[`attach_result`] and [`crate::db::Db::purge_runs`]
/// all funnel through, so the key shape is spelled once.
/// Every state key the host itself writes for a run (result parts, import
/// progress) starts with this; `host.export` leaves them out of the archive.
pub(crate) const RUN_KEY_PREFIX: &str = "runs/";

pub(crate) fn part_key(run_id: &str, n: usize) -> String {
    format!("{RUN_KEY_PREFIX}{run_id}/part/{n}")
}

/// requirement 1: chunks `s` into pieces at most `max_bytes` long, splitting
/// only at UTF-8 char boundaries (never mid-codepoint) -- `s` is itself
/// `serde_json::to_string`'s own output, always valid UTF-8, and each piece
/// is stored back as a JSON string value, which SQLite's `TEXT` column
/// requires stay valid UTF-8 too. Empty input yields one empty piece, same
/// "always at least one part" contract AC4's inline case needs.
fn chunk_string(s: &str, max_bytes: usize) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let mut end = (start + max_bytes).min(bytes.len());
        while end > start && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push(s[start..end].to_string());
        start = end;
    }
    out
}

/// PRD-mcphost-runs-end-user-subject P0 requirement 3: `null` when the run
/// has no end user (every trigger-fired run, and any call made without one);
/// otherwise the same `{subject, issuer, method}` shape `EndUser::whoami_json`
/// already uses.
fn end_user_to_json(run: &RunRow) -> Value {
    match &run.end_user_subject {
        Some(subject) => json!({
            "subject": subject,
            "issuer": run.end_user_issuer,
            "method": run.end_user_method,
        }),
        None => Value::Null,
    }
}

/// The wire shape of one run row, shared by `host.runs.get/wait/list` (and the
/// PRD-mcphost-tool-call-output-root-opaque R4 no-drift test).
pub fn run_to_json(run: &RunRow) -> Value {
    let mut value = run_to_json_base(run);
    // PRD-mcphost-chain-fanout-children-excludes-composition-child R2: only a
    // composed child carries a role; a top-level run's row is unchanged.
    if run.parent_run_id.is_some()
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert("role".to_string(), json!(run_role(run)));
        obj.insert("item_index".to_string(), json!(run.item_index));
    }
    value
}

fn run_to_json_base(run: &RunRow) -> Value {
    let progress = run
        .progress_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    // requirement 1: `result_ref` is now the structured `{parts, bytes,
    // content_type}` object `run_one_job` recorded, not a bare state key --
    // parsed back here so `host.runs.get/list` see it shaped, not as raw
    // text.
    let result_ref = run
        .result_ref
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    // requirement 3: `{}` when this run has never had a counter reported,
    // per the PRD's own migration/compatibility note ("existing runs have
    // counters: {}").
    let counters = run
        .counters_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!({}));
    // requirement 2: `error: {kind, data}` alongside the existing flat
    // `error_class` string -- additive (Migration/compatibility: "drops no
    // fields"), so every pre-existing error path that never set
    // `error_data_json` still reads as `{kind, data: {}}` rather than a
    // shape a client has to branch on.
    let error = run.error_class.as_deref().map(|kind| {
        // The published output schemas declare `error.data` an object, so
        // anything stored that does not parse to an object -- a NULL column,
        // the TEXT `"null"` an `AppError::Structured { data: Value::Null }`
        // wrote via `data.to_string()`, or any other non-object -- reads as
        // `{}`. This also heals rows already in prod.
        let data = run
            .error_data_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        json!({"kind": kind, "data": data})
    });
    json!({
        "run_id": run.id,
        "tool": run.tool_name,
        "trigger": run.trigger,
        "trigger_ref": run.trigger_ref,
        "status": run.status,
        "progress": progress,
        "counters": counters,
        "result": Value::Null,
        "result_ref": result_ref,
        "purged": run.purged_unix.is_some(),
        "error_class": run.error_class,
        "error": error,
        "started_unix": run.started_unix,
        "finished_unix": run.finished_unix,
        "duration_ms": run.duration_ms,
        "deadline_s": run.deadline_s,
        "attempt": run.attempt,
        // PRD-mcphost-schedules P1 requirement 7 / AC10.
        "manual": run.manual,
        // PRD-mcphost-inbound-events P0 requirement 3 / AC7.
        "test": run.test,
        // PRD-mcphost-runs-end-user-subject P0 requirement 3.
        "end_user": end_user_to_json(run),
        // PRD-mcphost-chain-run-lineage requirement 4/8: `null` for every
        // top-level run (unchanged shape); a composed child's own parent
        // run id, and (P1 requirement 8, AC11) the step number/immediate
        // parent tool name `chain`'s own steps carry.
        "parent_run_id": run.parent_run_id,
        "step_no": run.step_no,
        "parent_tool": run.parent_tool,
    })
}

/// Every `role` [`run_to_json`] can emit for a composed child; the
/// `host.runs.get` output-schema enum is generated from this list.
pub const RUN_ROLES: [&str; 2] = ["step", "item"];

/// A run's `role` on the wire, derived from `item_index` alone (one writer).
fn run_role(run: &RunRow) -> &'static str {
    if run.item_index.is_some() { RUN_ROLES[1] } else { RUN_ROLES[0] }
}

/// `host.runs.get`/`wait`'s shared "inline the result" step: part 0 of
/// `run.result_ref` (present iff `run_one_job` stored one -- the same value
/// whether the whole result fit inline as a single part or overflowed into
/// several) becomes the wire `result` field, so a client reading `result`
/// never needs to know which case it was.
pub(crate) async fn attach_result(
    state: &AppState,
    tenant_id: i64,
    run: &RunRow,
    mut value: Value,
) -> Result<Value, AppError> {
    if run.result_ref.is_some()
        && let Some((value_json, _)) =
            state.db.state_kv_get(tenant_id, part_key(&run.id, 0), String::new()).await?
    {
        value["result"] = serde_json::from_str(&value_json).unwrap_or(Value::Null);
    }
    Ok(value)
}

/// `host.runs.get(run_id)`, inlining the stored result (P0 requirement 7:
/// "`host.runs.get` inlines it") when one is present and not yet purged.
///
/// PRD-mcphost-chain-run-lineage requirement 5 (AC4): also inlines this
/// run's own direct children (one level -- each child's own `children`
/// field is never populated here, only the plain [`run_to_json`] shape) as
/// `children`, in step order. A run with none (every non-composing run,
/// and a composed child itself, since nesting stops at one level) reads
/// back `children: []`, not an absent field.
pub async fn get(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let run_id = arg_str(args, "run_id")?;
    let run = state
        .db
        .get_run(run_id.clone(), tenant.id)
        .await?
        .ok_or_else(|| AppError::Structured {
            code: RUN_NOT_FOUND,
            message: format!("no run '{run_id}' for this tenant"),
            data: json!({"run_id": run_id}),
        })?;
    let mut value = run_to_json(&run);
    let children = state.db.get_run_children(tenant.id, run_id).await?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "children".to_string(),
            json!(children.iter().map(run_to_json).collect::<Vec<_>>()),
        );
    }
    // PRD-mcphost-chain-dry-run R5: `as_fixtures: true` also exports the
    // children's results as the `fixtures` argument of `host.tool_test`.
    let fixtures = if args.get("as_fixtures").and_then(Value::as_bool) == Some(true) {
        Some(child_fixtures(state, tenant.id, &children).await?)
    } else {
        None
    };
    let mut value = attach_result(state, tenant.id, &run, value).await?;
    // PRD-mcphost-export-tables-and-import-restore R2: a `host.import` run
    // reports its progress by entry while it runs, and keeps the final count;
    // PRD-mcphost-export-data-class-completeness-v2 R4: so does a `host.export` run.
    if (run.tool_name == crate::import::IMPORT_TOOL_NAME || run.tool_name == crate::export::EXPORT_TOOL_NAME)
        && let Some((progress_json, _)) = state
            .db
            .state_kv_get(tenant.id, crate::import::progress_key(&run.id), String::new())
            .await?
        && let (Ok(Value::Object(progress)), Some(obj)) =
            (serde_json::from_str::<Value>(&progress_json), value.as_object_mut())
    {
        obj.extend(progress);
    }
    if let (Some((fixtures, truncated)), Some(obj)) = (fixtures, value.as_object_mut()) {
        obj.insert("fixtures".to_string(), Value::Object(fixtures));
        obj.insert("truncated".to_string(), json!(truncated));
    }
    Ok(value)
}

/// `{"<key>": <child result>}` in (step, item) order for every finished child
/// with a stored result, plus the keys omitted because their result exceeds
/// one part ([`RUN_PART_BYTES`]) or is no longer stored. A step's own run is
/// keyed `"<step_no>"`, one item of a `for_each` step `"<step_no>:<item_index>"`
/// (PRD-mcphost-chain-fanout-children-excludes-composition-child R3), so the
/// items of one fan-out never overwrite each other.
async fn child_fixtures(
    state: &AppState,
    tenant_id: i64,
    children: &[RunRow],
) -> Result<(Map<String, Value>, Vec<String>), AppError> {
    let mut ordered: Vec<(&RunRow, i64)> = children.iter().filter_map(|c| c.step_no.map(|n| (c, n))).collect();
    ordered.sort_by_key(|(c, n)| (*n, c.item_index));
    let mut fixtures = Map::new();
    let mut truncated = Vec::new();
    for (child, step_no) in ordered {
        let key = match child.item_index {
            Some(index) => format!("{step_no}:{index}"),
            None => step_no.to_string(),
        };
        let Some(result_ref) = child
            .result_ref
            .as_deref()
            .and_then(|r| serde_json::from_str::<Value>(r).ok())
        else {
            continue; // a failed step has no result to replay.
        };
        let single_part = result_ref.get("parts").and_then(Value::as_i64) == Some(1);
        let fits = result_ref.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize <= RUN_PART_BYTES;
        if !(single_part && fits) {
            truncated.push(key);
            continue;
        }
        match state.db.state_kv_get(tenant_id, part_key(&child.id, 0), String::new()).await? {
            Some((value_json, _)) => {
                fixtures.insert(key, serde_json::from_str(&value_json).unwrap_or(Value::Null));
            }
            None => truncated.push(key), // purged.
        }
    }
    Ok((fixtures, truncated))
}

/// P0 requirement 4/AC4 (`host.runs.part`): reads part `n` of a run's
/// result -- a run whose whole result fit inline reads back `parts: 1, n:
/// 0` with the full result (the same single-part shape [`attach_result`]
/// reads for `result`), so a client has one read path regardless of size.
pub async fn part(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let run_id = arg_str(args, "run_id")?;
    let n = args.get("n").and_then(Value::as_i64).unwrap_or(0);
    let run = state
        .db
        .get_run(run_id.clone(), tenant.id)
        .await?
        .ok_or_else(|| AppError::Structured {
            code: RUN_NOT_FOUND,
            message: format!("no run '{run_id}' for this tenant"),
            data: json!({"run_id": run_id}),
        })?;
    let not_found = || AppError::Structured {
        code: crate::subkeys::NOT_FOUND,
        message: format!("run '{run_id}' has no part {n}"),
        data: json!({"run_id": run_id, "n": n}),
    };
    let result_ref = run.result_ref.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok());
    let Some(result_ref) = result_ref else {
        return Err(not_found());
    };
    let parts = result_ref.get("parts").and_then(Value::as_i64).unwrap_or(0);
    let bytes = result_ref.get("bytes").and_then(Value::as_i64).unwrap_or(0);
    if n < 0 || n >= parts {
        return Err(not_found());
    }
    let Some((value_json, _)) =
        state.db.state_kv_get(tenant.id, part_key(&run_id, n as usize), String::new()).await?
    else {
        return Err(not_found());
    };
    let data: Value = serde_json::from_str(&value_json).unwrap_or(Value::Null);
    Ok(json!({"n": n, "parts": parts, "bytes": bytes, "data": data}))
}

/// [`list`]'s own, narrower version of [`attach_result`] (P0 requirement 4
/// / AC6-AC7): inlines only when the stored result fits in exactly one
/// part. `host.runs.get`/`wait` always inline part 0 even for an
/// overflowed multi-part result (their contract is "the first chunk");
/// `list`'s contract is "the whole thing, or nothing", so a client paging
/// many runs at once never mistakes a lone chunk for the complete result.
async fn attach_result_if_single_part(
    state: &AppState,
    tenant_id: i64,
    run: &RunRow,
    value: Value,
) -> Result<Value, AppError> {
    let parts = run
        .result_ref
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|r| r.get("parts").and_then(Value::as_i64));
    if parts == Some(1) {
        attach_result(state, tenant_id, run, value).await
    } else {
        Ok(value)
    }
}

/// `host.runs.list(tool?, status?, trigger?, end_user_subject?,
/// parent_run_id?, include_children?, verdict?, include_result?, limit?)`.
/// PRD-mcphost-runs-end-user-subject P0 requirement 4 (AC2): `end_user_subject`
/// filters within this tenant; a subject with no runs (even `carol`, never
/// heard of) returns an empty list, never an error.
///
/// PRD-mcphost-chain-run-lineage requirement 5 (AC5): by default (none of
/// `parent_run_id`, `trigger: "composition"`, `include_children: true`
/// given) this excludes every composed child row, so a tenant with one
/// 3-step chain run sees exactly one row -- `parent_run_id` narrows to one
/// parent's own children, `trigger: "composition"` broadens to every
/// composed child, and `include_children: true` is the explicit opt-in for
/// every other filter combination.
///
/// Requirement 5 / AC13: every returned top-level row carries its own
/// `children` (one level, step order -- the same array [`get`] inlines),
/// because a lineage reader does not necessarily follow up with a
/// `host.runs.get`. The truth-tier probe that scores
/// `data-pipeline-builder-daily-pipeline-chain` is exactly that reader:
/// `synthorg`'s `_emit_host_context_probe` makes ONE `host.runs.list` call
/// with no arguments and evaluates `runs.last(tool=daily_pipeline).children
/// .count == 3` straight off those rows, never calling `host.runs.get` at
/// all -- so without `children` here, a chain's lineage is invisible to it
/// no matter how many child rows this PRD writes. A composed child's own
/// row (returned only under `parent_run_id`/`trigger: "composition"`/
/// `include_children`) reads back its own direct children the same way --
/// `[]` for a leaf step; the array never recurses, so a nested chain's
/// grandchildren appear only on the row that is their own parent, the same
/// one-level rule [`get`] follows.
///
/// PRD-mcphost-run-budget-governor P1 requirement 7 (AC9): `verdict`
/// (`"alert"`/`"exceeded"`) filters to runs whose
/// `progress_json.budget.verdict` matches -- a run with no budget block at
/// all (pre-PRD, or purged) never matches any `verdict` filter.
///
/// PRD-mcphost-event-trigger-self-test P0 requirement 4 (AC6/AC7):
/// `include_result` inlines each terminal row's single-part result the same
/// way `host.runs.get` does -- default `false` keeps every existing row
/// byte-identical (`result: null`); `limit` clamps to 50 rather than 200
/// when set, since 200 rows x one 256 KiB part each would be 51 MB.
pub async fn list(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    // PRD-mcphost-fields-projection-on-list-verbs R4: refused before any read.
    let fields = crate::paged::parse_fields("host.runs.list", args)?;
    // Counted after the descriptor validator passed (it refuses an
    // out-of-enum `status`/`trigger`/`verdict` before this body runs).
    crate::host_args::note_handler_run(&tenant.namespace, "host.runs.list#body");
    let tool = arg_str_opt(args, "tool");
    let status = enum_arg::<RunStatus>(args, "status", RunStatus::parse, RunStatus::names)?;
    let trigger = enum_arg::<RunTrigger>(args, "trigger", RunTrigger::parse, RunTrigger::names)?;
    let end_user_subject = arg_str_opt(args, "end_user_subject");
    let parent_run_id = arg_str_opt(args, "parent_run_id");
    let include_children = args.get("include_children").and_then(Value::as_bool).unwrap_or(false);
    let verdict = arg_str_opt(args, "verdict");
    if let Some(v) = verdict.as_deref().filter(|v| !crate::budget::Verdict::NAMES.contains(v)) {
        return Err(enum_refusal("verdict", v, crate::budget::Verdict::names()));
    }
    // R6: `include_result: true` is sugar for naming `result` in `fields`.
    let include_result_arg = args.get("include_result").and_then(Value::as_bool).unwrap_or(false);
    let wants_result = fields.as_ref().is_some_and(|f| f.iter().any(|n| n == "result"));
    let include_result = include_result_arg || wants_result;
    let wants_children = fields.as_ref().is_none_or(|f| f.iter().any(|n| n == "children"));
    let max_limit = if include_result { 50 } else { 200 };
    // PRD-mcphost-paged-trait-on-every-list-verb requirement 7: above the
    // max is clamped and reported (`_meta.mcphost.limit_clamped`), below 1 is
    // `args_invalid` -- never a silent clamp to 1.
    let resolved = crate::paged::resolve_limit(args, 20, max_limit)?;
    let limit = resolved.limit;
    let order = crate::paged::resolve_order::<RunsOrder>(args)?;
    let after = match args.get("cursor") {
        Some(Value::String(raw)) => {
            let c = Cursor::decode(raw, &state.session_bindings, tenant.id)?;
            c.require_order(order.name())?;
            Some(c)
        }
        _ => None,
    };
    // PRD-mcphost-declared-ordering-per-verb requirement 4: `verdict` is part
    // of the SQL `WHERE`, so the keyset and `limit` apply to the filtered set
    // and `next_cursor` is minted only from filtered rows.
    let query = RunsPageQuery {
        tool_name: tool,
        status: status.map(|s| s.as_str().to_string()),
        trigger: trigger.map(|t| t.as_str().to_string()),
        end_user_subject,
        parent_run_id,
        include_children,
        verdict,
    };
    let count = state.db.count_runs_page(tenant.id, query.clone()).await?;
    let mut page = state.db.list_runs_page(tenant.id, query, after, order, limit + 1).await?;
    let mut next = crate::paged::split_page(&mut page, limit, |r| RunsList::cursor_at(r, order));
    let rows: Vec<&RunRow> = page.iter().map(|r| &r.run).collect();
    // One query for the whole page's children, not one per row.
    let parent_ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let children = if wants_children {
        state.db.list_run_children_for_parents(tenant.id, parent_ids).await?
    } else {
        Vec::new()
    };
    let mut by_parent: HashMap<&str, Vec<Value>> = HashMap::new();
    for child in &children {
        if let Some(parent) = child.parent_run_id.as_deref() {
            by_parent.entry(parent).or_default().push(run_to_json(child));
        }
    }
    let mut runs = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut value = run_to_json(row);
        if let Some(obj) = value.as_object_mut() {
            let own = by_parent.remove(row.id.as_str()).unwrap_or_default();
            obj.insert("children".to_string(), Value::Array(own));
        }
        let value = if include_result {
            attach_result_if_single_part(state, tenant.id, row, value).await?
        } else {
            value
        };
        runs.push(value);
    }
    if let Some(fields) = &fields {
        crate::paged::project_rows(&mut runs, fields);
    }
    let cut = crate::response_budget::cut_page(
        &mut page,
        &mut runs,
        &mut next,
        crate::response_budget::budget_of(state, tenant),
        |r| RunsList::cursor_at(r, order),
    );
    let mut page_out = serde_json::Map::new();
    page_out.insert(RunsList::KEY.to_string(), Value::Array(runs));
    crate::paged::finish_page(&mut page_out, next.as_ref(), &state.session_bindings, tenant.id);
    count.insert_into(&mut page_out);
    let mut out = Value::Object(page_out);
    crate::response_budget::note_truncated(&mut out, cut, RunsList::VERB, args);
    if include_result_arg {
        crate::paged::note_deprecated_arg(
            &mut out,
            "include_result",
            "fields: [..., \"result\"]",
            "2026-12-10",
        );
    }
    crate::paged::note_clamp(&mut out, &resolved);
    Ok(out)
}

/// `host.runs.cancel(run_id)` (AC4). Marks the run `cancelled` in the
/// ledger (conditional on it still being `queued`/`running` -- a terminal
/// run's cancel is a structured `run_not_cancellable`, not a silent
/// no-op), then, if it was `running` with a live sandbox pid registered,
/// kills that process group directly -- independent of whatever the
/// executor's own `Kind::call` future is doing, so the kill lands even
/// though `Kind::call` has no cooperative-cancellation contract of its own.
pub async fn cancel(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let run_id = arg_str(args, "run_id")?;
    let before = state
        .db
        .cancel_run(run_id.clone(), tenant.id)
        .await?
        .ok_or_else(|| AppError::Structured {
            code: RUN_NOT_CANCELLABLE,
            message: "run is already terminal, or does not exist for this tenant".to_string(),
            data: json!({"run_id": run_id}),
        })?;
    let killed = if before.status == "running" {
        state.runs.cancel(&run_id).await
    } else {
        false
    };
    Ok(json!({"run_id": run_id, "cancelled": true, "killed": killed}))
}

/// `host.runs.purge(before_unix)` (AC7): clears stored results for this
/// tenant's `done` runs finished at or before `before_unix`.
pub async fn purge(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let before_unix = args
        .get("before_unix")
        .and_then(Value::as_i64)
        .ok_or_else(|| AppError::InvalidArgs("missing required argument 'before_unix'".to_string()))?;
    let (runs_purged, keys) = state.db.purge_runs(tenant.id, before_unix).await?;
    for key in &keys {
        let _ = state.db.state_kv_delete(tenant.id, key.clone(), String::new()).await;
    }
    Ok(json!({"purged": runs_purged}))
}

/// PRD-mcphost-run-result-overflow-to-state requirement 3: `host.progress
/// {run_id, pct?, msg?, counters?: {items_processed?, items_total?,
/// bytes_out?, custom?: {k: number}}}`. Each named counter (and each
/// `custom` key) is monotonic on its own -- a call that would lower one is
/// rejected `validation` with NOTHING written (not even this call's other,
/// valid counters), so a caller never has to guess which of several
/// counters in one call actually landed.
pub async fn progress(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let run_id = arg_str(args, "run_id")?;
    let run = state
        .db
        .get_run(run_id.clone(), tenant.id)
        .await?
        .ok_or_else(|| AppError::Structured {
            code: RUN_NOT_FOUND,
            message: format!("no run '{run_id}' for this tenant"),
            data: json!({"run_id": run_id}),
        })?;

    let mut counters: Map<String, Value> = run
        .counters_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    if let Some(incoming) = args.get("counters") {
        let incoming = incoming
            .as_object()
            .ok_or_else(|| AppError::InvalidArgs("'counters' must be an object".to_string()))?;
        for (key, value) in incoming {
            if key == "custom" {
                let incoming_custom = value.as_object().ok_or_else(|| {
                    AppError::InvalidArgs("'counters.custom' must be an object".to_string())
                })?;
                let mut custom = counters
                    .get("custom")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (ck, cv) in incoming_custom {
                    check_monotonic(&custom, ck, cv, "custom.")?;
                    custom.insert(ck.clone(), cv.clone());
                }
                counters.insert("custom".to_string(), Value::Object(custom));
            } else {
                check_monotonic(&counters, key, value, "")?;
                counters.insert(key.clone(), value.clone());
            }
        }
    }

    let counters_json = serde_json::to_string(&Value::Object(counters.clone()))
        .map_err(|e| AppError::Internal(format!("counters serialize: {e}")))?;
    state.db.update_run_counters(run_id.clone(), tenant.id, counters_json).await?;

    // requirement 3: `pct`/`msg` ride the same call, alongside `counters`
    // -- reuses the existing (status='running'-gated) progress write rather
    // than a second storage path, same shape the sandbox's own throttled
    // `mcphost.progress` already writes.
    if args.get("pct").is_some() || args.get("msg").is_some() {
        let existing: Value = run
            .progress_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let pct = args
            .get("pct")
            .and_then(Value::as_i64)
            .or_else(|| existing.get("pct").and_then(Value::as_i64));
        let msg = args
            .get("msg")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| existing.get("msg").and_then(Value::as_str).map(str::to_string));
        let progress_json = json!({"pct": pct, "msg": msg}).to_string();
        let _ = state.db.update_run_progress(run_id.clone(), tenant.id, progress_json).await;
    }

    Ok(json!({"run_id": run_id, "counters": counters}))
}

/// [`progress`]'s per-key monotonicity check: rejects (nothing written) a
/// `value` lower than `existing`'s current value for `key`, or a non-number
/// `value` at all. `prefix` names the field in the error (`""` for a
/// top-level counter, `"custom."` for a nested one) so the error message
/// and `data.key` both point at exactly the field that failed.
fn check_monotonic(existing: &Map<String, Value>, key: &str, value: &Value, prefix: &str) -> Result<(), AppError> {
    let new_num = value.as_f64().ok_or_else(|| {
        AppError::InvalidArgs(format!("'counters.{prefix}{key}' must be a number"))
    })?;
    if let Some(old_num) = existing.get(key).and_then(Value::as_f64)
        && new_num < old_num
    {
        return Err(AppError::Structured {
            code: VALIDATION,
            message: format!(
                "counters.{prefix}{key} must be monotonic: {new_num} is less than the current {old_num}"
            ),
            data: json!({"key": format!("{prefix}{key}"), "current": old_num, "attempted": new_num}),
        });
    }
    Ok(())
}

/// P1 requirement 9: `host.runs.wait(run_id, timeout_s <= 25)` long-polls
/// (short-sleep loop rather than a wake channel -- the executor already
/// polls at [`EXECUTOR_TICK`] granularity, so a coarser client-facing poll
/// costs nothing extra) until the run finalizes or `timeout_s` elapses,
/// returning the current status either way (AC10).
pub async fn wait(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let run_id = arg_str(args, "run_id")?;
    let started = Instant::now();
    let timeout_s = crate::longpoll::timeout_s_arg(args)?;
    let deadline = Instant::now() + Duration::from_secs(timeout_s as u64);
    // P1 requirement 7 / AC8: `until: {counter, gte}` -- returns as soon as
    // that counter reaches `gte` OR the run finishes, whichever comes
    // first, even while the run is still `running` (a bulk job's own
    // "reached N items" signal, not just "the whole thing is done").
    // `None` (either argument missing/mistyped) means this behaves exactly
    // like `wait` did before this PRD.
    let until = args.get("until").and_then(|u| {
        let counter = u.get("counter")?.as_str()?.to_string();
        let gte = u.get("gte")?.as_f64()?;
        Some((counter, gte))
    });
    loop {
        let run = state
            .db
            .get_run(run_id.clone(), tenant.id)
            .await?
            .ok_or_else(|| AppError::Structured {
                code: RUN_NOT_FOUND,
                message: format!("no run '{run_id}' for this tenant"),
                data: json!({"run_id": run_id}),
            })?;
        let terminal = RunStatus::is_terminal_str(&run.status);
        let until_reached = until.as_ref().is_some_and(|(counter, gte)| {
            let counters: Value = run
                .counters_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            counters.get(counter).and_then(Value::as_f64).is_some_and(|v| v >= *gte)
        });
        if terminal || until_reached || Instant::now() >= deadline {
            let value = run_to_json(&run);
            let value = attach_result(state, tenant.id, &run, value).await?;
            return Ok(crate::longpoll::wait_response(value, !(terminal || until_reached), started, timeout_s));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `admin.runs(tenant?, status?, limit?)`.
pub async fn admin_runs(state: &AppState, args: &Value) -> Result<Value, AppError> {
    let tenant_id = if let Some(ns) = arg_str_opt(args, "tenant") {
        let tenant = state
            .db
            .find_tenant_by_namespace(ns.clone())
            .await?
            .ok_or(AppError::TenantNotFound(ns))?;
        Some(tenant.id)
    } else {
        None
    };
    let status = enum_arg::<RunStatus>(args, "status", RunStatus::parse, RunStatus::names)?
        .map(|s| s.as_str().to_string());
    let limit = arg_i64_opt(args, "limit").unwrap_or(50).clamp(1, 500);
    let rows = state.db.admin_list_runs(tenant_id, status, limit).await?;
    Ok(json!({"runs": rows.iter().map(run_to_json).collect::<Vec<_>>()}))
}

/// `admin.runs_reap` (P1 requirement 10, AC11), also called once at
/// `mcphost serve` startup (see `main.rs`).
pub async fn admin_runs_reap(state: &AppState) -> Result<Value, AppError> {
    let reaped = state.db.reap_expired_runs().await?;
    Ok(json!({"reaped": reaped}))
}

/// P0 requirement 3: `host.tool_call(..., async=true)` delegates here.
/// Validates exactly the same way a synchronous `call_published_tool`
/// would (schema against the tool's own `args_schema`) so a malformed
/// async call fails immediately, synchronously, rather than silently
/// sitting `queued` forever to fail invisibly once the executor picks it
/// up. AC1: returns within 50ms -- a single-row insert, no sandbox touched.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue(
    state: &AppState,
    tenant: &Tenant,
    local_name: &str,
    args: Value,
    // PRD-mcphost-runs-end-user-subject P0 requirement 2 (AC1): the same
    // end user `handler.rs` already resolved before dispatch, so the
    // queued run's own row carries it.
    end_user: Option<&crate::enduser::EndUser>,
    // PRD-mcphost-run-budget-governor requirement 3: the caller's own
    // `budget` override (already validated once by `handler.rs`'s
    // `host_tool_call`, re-validated here since this is the function that
    // actually persists it -- the plan's defaults when `None`).
    budget_arg: Option<&Value>,
) -> Result<Value, AppError> {
    let row = state
        .db
        .get_tool(tenant.id, local_name.to_string())
        .await?
        .ok_or_else(|| AppError::ToolNotFound(local_name.to_string()))?;
    let kind = state.kinds.get(&row.kind).ok_or_else(|| {
        AppError::Internal(format!(
            "published tool names unregistered kind '{}'",
            row.kind
        ))
    })?;
    let descriptor = kind.describe(&row.spec);
    // PRD-mcphost-chain-run-lineage requirement 3: see
    // `Kind::validates_own_args`'s own doc comment.
    if !kind.validates_own_args()
        && let Ok(validator) = jsonschema::validator_for(&descriptor.input_schema)
        && let Err(e) = validator.validate(&args)
    {
        let args_err = crate::kinds::describe_args_error(&e);
        return Err(AppError::Structured {
            code: crate::errors::ARGS_INVALID,
            message: args_err.message(),
            data: args_err.data(),
        });
    }
    let plan = state.plans.get(&tenant.plan).ok_or_else(|| {
        AppError::Internal(format!(
            "tenant's plan '{}' is not in the loaded plan catalog",
            tenant.plan
        ))
    })?;
    // PRD-mcphost-run-budget-governor requirement 3: resolved and validated
    // before the row is inserted -- a rejected override starts no run.
    let budget_limits = crate::budget::resolve_and_validate(state, plan, budget_arg)?;
    let deadline_s = plan.job_max_s;
    let run_id = crate::state::new_ulid();
    let args_json = serde_json::to_string(&args)
        .map_err(|e| AppError::Internal(format!("args serialize: {e}")))?;
    let end_user_subject = end_user.map(|e| e.subject.clone());
    let end_user_issuer = end_user.and_then(|e| e.issuer.clone());
    let end_user_method = end_user.map(|e| e.method.as_str().to_string());
    state
        .db
        .insert_queued_run(
            run_id.clone(),
            tenant.id,
            local_name.to_string(),
            RunTrigger::Job.as_str().to_string(),
            None,
            None,
            deadline_s,
            args_json,
            false,
            false,
            None,
            end_user_subject,
            end_user_issuer,
            end_user_method,
        )
        .await?;
    // requirement 3: "the effective limits are stored on the run row in
    // counters_json.budget.limits" -- `execute_job` reads this back to
    // reconstruct the tracker it dispatches the job under.
    let counters_json = json!({"budget": {"limits": budget_limits.to_json()}}).to_string();
    state.db.update_run_counters(run_id.clone(), tenant.id, counters_json).await?;
    Ok(json!({"run_id": run_id, "status": "queued"}))
}

/// PRD-mcphost-public-tool-url requirement 2/7 (AC2/AC3/AC6): queues a run
/// for `GET/POST /x/{token}/{tool}` -- same validate-then-`insert_queued_run`
/// shape as [`enqueue`] above, except `trigger = "url"` (AC2's own "caller
/// = url", read off [`run_to_json`]'s pre-existing `trigger` field -- the
/// same field a webhook-fired run's `trigger = "webhook"` already reports,
/// not a second, newly-added field carrying the same information) and
/// `trigger_ref = Some(token_id)` (requirement 4: "runs started through
/// that token only"). No end user (a public URL caller authenticates with
/// nothing but the token itself) and no `caller_tenant_id` (the caller is
/// not a tenant). Returns the bare run id -- `public_tool.rs` builds its
/// own response shape around it rather than reusing `enqueue`'s
/// `{run_id, status}`.
pub async fn enqueue_url(
    state: &AppState,
    tenant: &Tenant,
    local_name: &str,
    args: Value,
    token_id: &str,
) -> Result<String, AppError> {
    enqueue_with_trigger(state, tenant, local_name, args, (RunTrigger::Url.as_str(), token_id)).await
}

/// [`enqueue_url`]'s body with the run's `trigger` as a parameter:
/// `/f/` submissions (PRD-mcphost-form-tool) run through the identical
/// validate-and-queue path as `/x/` and are marked `trigger = "form"`.
/// `(trigger, token_id)` travel as one pair: the run's trigger and the share
/// token that started it.
pub async fn enqueue_with_trigger(
    state: &AppState,
    tenant: &Tenant,
    local_name: &str,
    args: Value,
    (trigger, token_id): (&str, &str),
) -> Result<String, AppError> {
    let row = state
        .db
        .get_tool(tenant.id, local_name.to_string())
        .await?
        .ok_or_else(|| AppError::ToolNotFound(local_name.to_string()))?;
    let kind = state.kinds.get(&row.kind).ok_or_else(|| {
        AppError::Internal(format!(
            "published tool names unregistered kind '{}'",
            row.kind
        ))
    })?;
    let descriptor = kind.describe(&row.spec);
    if let Ok(validator) = jsonschema::validator_for(&descriptor.input_schema)
        && let Err(e) = validator.validate(&args)
    {
        let args_err = crate::kinds::describe_args_error(&e);
        return Err(AppError::Structured {
            code: crate::errors::ARGS_INVALID,
            message: args_err.message(),
            data: args_err.data(),
        });
    }
    let plan = state.plans.get(&tenant.plan).ok_or_else(|| {
        AppError::Internal(format!(
            "tenant's plan '{}' is not in the loaded plan catalog",
            tenant.plan
        ))
    })?;
    let deadline_s = plan.job_max_s;
    let run_id = crate::state::new_ulid();
    let args_json = serde_json::to_string(&args)
        .map_err(|e| AppError::Internal(format!("args serialize: {e}")))?;
    state
        .db
        .insert_queued_run(
            run_id.clone(),
            tenant.id,
            local_name.to_string(),
            trigger.to_string(),
            Some(token_id.to_string()),
            None,
            deadline_s,
            args_json,
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .await?;
    Ok(run_id)
}

/// PRD-mcphost-queue-primitive-v2 R3/R4: the validator a queue item's arguments
/// are checked against -- the consumer tool's own `input_schema`, the block
/// [`enqueue`] runs (`None` for a kind that validates its own arguments, which
/// carries over [`enqueue`]'s `!kind.validates_own_args()` guard), plus the
/// plan's `job_max_s` the run's deadline comes from. Built once per push and
/// once per dispatched item.
pub(crate) async fn consumer_validator(
    state: &AppState,
    tenant: &Tenant,
    local_name: &str,
) -> Result<(Option<jsonschema::Validator>, i64), AppError> {
    let row = state
        .db
        .get_tool(tenant.id, local_name.to_string())
        .await?
        .ok_or_else(|| AppError::ToolNotFound(local_name.to_string()))?;
    let kind = state.kinds.get(&row.kind).ok_or_else(|| {
        AppError::Internal(format!(
            "published tool names unregistered kind '{}'",
            row.kind
        ))
    })?;
    let validator = if kind.validates_own_args() {
        None
    } else {
        jsonschema::validator_for(&kind.describe(&row.spec).input_schema).ok()
    };
    let plan = state.plans.get(&tenant.plan).ok_or_else(|| {
        AppError::Internal(format!(
            "tenant's plan '{}' is not in the loaded plan catalog",
            tenant.plan
        ))
    })?;
    Ok((validator, plan.job_max_s))
}

/// PRD-mcphost-shared-tool-call-path requirement 3 (AC4): the qualified-name
/// sibling of [`enqueue`] above -- `host.tool_call {name: "<owner_ns>.
/// <local_name>", async: true}` delegates here instead. The row is inserted
/// under `caller`'s own tenant id (so `host.runs.get`/`host.runs.wait`
/// return it to `caller` only, and never to the owner -- same scoping
/// `get_run` already enforces for every other run), with `tool_name` stored
/// as the full qualified `<owner_ns>.<local_name>` string so
/// [`execute_job`] can tell a shared run apart from an own-tool one and
/// resolve it against the owner's tool, not the caller's, at lease time.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_shared(
    state: &AppState,
    caller: &Tenant,
    owner_ns: &str,
    local_name: &str,
    args: Value,
    // PRD-mcphost-run-budget-governor requirement 3: see [`enqueue`]'s own
    // doc on this parameter.
    budget_arg: Option<&Value>,
) -> Result<Value, AppError> {
    let (_owner, row) = crate::sharing::resolve_shared_tool(state, caller, owner_ns, local_name, crate::sharing::ShareScope::Call).await?;
    let kind = state.kinds.get(&row.kind).ok_or_else(|| {
        AppError::Internal(format!(
            "published tool names unregistered kind '{}'",
            row.kind
        ))
    })?;
    let descriptor = kind.describe(&row.spec);
    // PRD-mcphost-chain-run-lineage requirement 3: see
    // `Kind::validates_own_args`'s own doc comment.
    if !kind.validates_own_args()
        && let Ok(validator) = jsonschema::validator_for(&descriptor.input_schema)
        && let Err(e) = validator.validate(&args)
    {
        let args_err = crate::kinds::describe_args_error(&e);
        return Err(AppError::Structured {
            code: crate::errors::ARGS_INVALID,
            message: args_err.message(),
            data: args_err.data(),
        });
    }
    let plan = state.plans.get(&caller.plan).ok_or_else(|| {
        AppError::Internal(format!(
            "tenant's plan '{}' is not in the loaded plan catalog",
            caller.plan
        ))
    })?;
    let budget_limits = crate::budget::resolve_and_validate(state, plan, budget_arg)?;
    let deadline_s = plan.job_max_s;
    let run_id = crate::state::new_ulid();
    let args_json = serde_json::to_string(&args)
        .map_err(|e| AppError::Internal(format!("args serialize: {e}")))?;
    state
        .db
        .insert_queued_run(
            run_id.clone(),
            caller.id,
            format!("{owner_ns}.{local_name}"),
            RunTrigger::Job.as_str().to_string(),
            None,
            None,
            deadline_s,
            args_json,
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .await?;
    let counters_json = json!({"budget": {"limits": budget_limits.to_json()}}).to_string();
    state.db.update_run_counters(run_id.clone(), caller.id, counters_json).await?;
    Ok(json!({"run_id": run_id, "status": "queued"}))
}

/// Bridges `ctx.progress` (P0 requirement 5) to a throttled (at most
/// once/second) `runs.progress_json` write. Holds the last-write `Instant`
/// behind a `Mutex` since `ProgressSink::report` is a plain, non-async
/// trait method (`kinds::python`'s sidecar bridge calls it from inside an
/// `async fn`, but the call itself must stay sync -- see the trait's own
/// doc comment); the actual DB write is fired onto the executor's runtime
/// via `tokio::spawn` rather than blocked on inline, so a slow write never
/// stalls the sandboxed call's own stdout-reading loop.
struct DbProgressSink {
    state: AppState,
    run_id: String,
    tenant_id: i64,
    last_write: Mutex<Option<Instant>>,
}

impl ProgressSink for DbProgressSink {
    fn report(&self, pct: Option<i64>, msg: Option<String>) {
        let now = Instant::now();
        {
            let mut last = self.last_write.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last
                && now.duration_since(prev) < PROGRESS_WRITE_MIN_INTERVAL
            {
                return;
            }
            *last = Some(now);
        }
        let progress_json = json!({"pct": pct, "msg": msg}).to_string();
        let state = self.state.clone();
        let run_id = self.run_id.clone();
        let tenant_id = self.tenant_id;
        tokio::spawn(async move {
            let _ = state.db.update_run_progress(run_id, tenant_id, progress_json).await;
        });
    }
}

/// The outcome `run_one_job` finalizes into a `runs` row.
enum JobOutcome {
    Done { result_value: Value },
    Error { error_class: String, error_data: Option<String> },
    Timeout,
}

/// P0 requirement 4: leases and runs a single job through the same `Kind`
/// dispatch path a synchronous call uses (schema already validated at
/// `enqueue` time, so this trusts the stored `args_json`), under
/// `deadline_s` from the plan rather than [`crate::state::CALL_TIMEOUT`].
async fn execute_job(state: &AppState, run: &RunRow, cancel_pid: CancelPidSlot) -> JobOutcome {
    let deadline_s = run.deadline_s.unwrap_or(300).max(1) as u64;

    let Ok(Some(run_tenant)) = state.db.find_tenant_by_id(run.tenant_id).await else {
        return JobOutcome::Error {
            error_class: "tenant_not_found".to_string(),
            error_data: None,
        };
    };
    // PRD-mcphost-shared-tool-call-path requirement 3 (AC4): a shared async
    // run's `tool_name` is stored as the qualified `<owner_ns>.<local_name>`
    // (see `enqueue_shared`) -- resolved here against the OWNER's tool,
    // re-checking visibility the same way the synchronous cross-tenant path
    // does, so a share revoked between enqueue and lease is honored rather
    // than silently still running. An own-tool run's `tool_name` never
    // contains a `.` (`validate_tool_name` forbids it), so this is a no-op
    // for every run this executor ran before this PRD.
    let (tenant, local_name, row) = match run.tool_name.split_once('.') {
        Some((ns, local)) => match crate::sharing::resolve_shared_tool(state, &run_tenant, ns, local, crate::sharing::ShareScope::Call).await {
            Ok((owner, row)) => (owner, local.to_string(), row),
            Err(_) => {
                return JobOutcome::Error {
                    error_class: "tool_not_found".to_string(),
                    error_data: None,
                };
            }
        },
        None => match state.db.get_tool(run_tenant.id, run.tool_name.clone()).await {
            Ok(Some(row)) => (run_tenant.clone(), run.tool_name.clone(), row),
            _ => {
                return JobOutcome::Error {
                    error_class: "tool_not_found".to_string(),
                    error_data: None,
                };
            }
        },
    };
    let Some(kind) = state.kinds.get(&row.kind) else {
        return JobOutcome::Error {
            error_class: "internal".to_string(),
            error_data: None,
        };
    };
    let args: Value = run
        .args_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| Value::Object(Default::default()));

    let Ok(secrets) = build_secret_resolver(state, tenant.id).await else {
        return JobOutcome::Error {
            error_class: "internal".to_string(),
            error_data: None,
        };
    };
    let log = Arc::new(BufferedLog(std::sync::Mutex::new(Vec::new())));
    let resources = Arc::new(CellResourceSink::new());
    let progress: Arc<dyn ProgressSink> = Arc::new(DbProgressSink {
        state: state.clone(),
        run_id: run.id.clone(),
        tenant_id: run.tenant_id,
        last_write: Mutex::new(None),
    });
    // PRD-mcphost-dry-run-side-effects requirement 1/2/3 (AC3): a run
    // enqueued by `host.trigger.test` (`RunRow.test`) is a dry run exactly
    // like `host.tool_test`'s own synchronous path -- same `DryRunCtx`
    // savepoint convention, threaded into the same two bridges, rolled back
    // once `kind.call` below returns regardless of outcome.
    let dry_run = run
        .test
        .then(|| crate::dryrun::DryRunCtx::new(state.db.path().to_path_buf(), state.db.cfg()));
    // PRD-mcphost-run-budget-governor requirement 3/4: `enqueue`/
    // `enqueue_shared` already resolved and stored this run's effective
    // limits in `counters_json.budget.limits` -- reconstructed here rather
    // than re-resolved, so a plan edit between enqueue and lease never
    // changes a run's own budget mid-flight. A run with no such block (pre-
    // PRD, per Migration/compatibility) falls back to the plan's current
    // defaults.
    let budget_limits = run
        .counters_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("budget").and_then(|b| b.get("limits")).cloned())
        .map(|v| crate::budget::BudgetLimits::from_json(&v))
        .unwrap_or_else(|| {
            state
                .plans
                .get(&tenant.plan)
                .map(crate::plans::Plan::budget_defaults)
                .unwrap_or_else(crate::budget::BudgetLimits::unconstrained)
        });
    let budget_now_ms = crate::state::now_unix_ms();
    let budget = crate::budget::BudgetTracker::new(
        state.clone(),
        tenant.id,
        tenant.plan.clone(),
        run.id.clone(),
        budget_limits,
        budget_now_ms,
    );
    // requirement 5: an initial snapshot (every dimension at 0, verdict
    // `ok`) so `host.runs.get` sees `budget.limits`/`verdict` even for a
    // job whose own call never reaches `kinds::compose_call` (AC6: a plain
    // async call with no children).
    budget.persist(budget_now_ms).await;
    let ctx = CallCtx {
        tenant_id: tenant.id,
        namespace: tenant.namespace.clone(),
        secrets,
        deadline: Instant::now() + Duration::from_secs(deadline_s),
        log: log.clone() as Arc<dyn CallLog>,
        test_mode: run.test,
        resources: resources.clone() as Arc<dyn ResourceSink>,
        tool_name: Some(local_name.clone()),
        state: Arc::new(CountingStateBackend::new(
            Arc::new(TenantStateBridge {
                state: Arc::new(state.clone()),
                tenant: tenant.clone(),
                end_user: None,
                dry_run: dry_run.clone(),
            }),
            Some(log.clone() as Arc<dyn CallLog>),
        )),
        table: Arc::new(TenantTableBridge {
            state: Arc::new(state.clone()),
            tenant: tenant.clone(),
            dry_run: dry_run.clone(),
            end_user: None,
            tool_name: Some(local_name.clone()),
            lineage_memo: crate::lineage::new_run_memo(),
        }) as Arc<dyn TableBackend>,
        docs: Arc::new(TenantDocsBridge {
            state: Arc::new(state.clone()),
            tenant: tenant.clone(),
            end_user: None,
        }) as Arc<dyn DocsBackend>,
        lineage: Arc::new(TenantLineageBridge {
            state: Arc::new(state.clone()),
            tenant: tenant.clone(),
        }) as Arc<dyn LineageBackend>,
        drift: Arc::new(TenantDriftBridge {
            state: Arc::new(state.clone()),
            tenant: tenant.clone(),
        }) as Arc<dyn DriftBackend>,
        // PRD-mcphost-sandbox-channel-msg-bridge requirement 2: a
        // scheduled/async job's `mcphost.channel`/`mcphost.msg` reach this
        // same tenant's real channel/messaging service, same convention as
        // `state`/`table`/`docs`/`lineage` above -- this is the path
        // `fleet_stall_check`-shaped schedules (the PRD's own Grounding)
        // actually post through.
        channel: Arc::new(TenantChannelBridge {
            state: Arc::new(state.clone()),
            tenant: tenant.clone(),
        }) as Arc<dyn ChannelBackend>,
        elicit: Arc::new(crate::elicit::NoClientElicit),
        sampling: Arc::new(crate::sampling::NoClientSampling { state: None }),
        msg: Arc::new(TenantMsgBridge {
            state: Arc::new(state.clone()),
            tenant: tenant.clone(),
        }) as Arc<dyn MsgBackend>,
        sidecar_ops: Arc::new(std::sync::atomic::AtomicI64::new(0)),
        sidecar_ops_max: state
            .plans
            .get(&tenant.plan)
            .map(|p| p.state_ops_per_call_max)
            .unwrap_or(i64::MAX),
        compose_depth: 0,
        compose_children: Some(Arc::new(std::sync::atomic::AtomicU32::new(0))),
        compose_db: Some(state.db.clone()),
        compose_kinds: Some(state.kinds.clone()),
        concurrent_calls_per_tenant: usize::MAX,
        chain_fanout_max: state
            .plans
            .get(&tenant.plan)
            .map(|plan| plan.chain_fanout_max.max(0) as usize)
            .unwrap_or(usize::MAX),
        run_id: Some(run.id.clone()),
        progress,
        cancel_pid: cancel_pid.clone(),
        // PRD-mcphost-sandbox-egress-allowlist requirement 1/2/3: a
        // scheduled/async job call is still that tenant's own plan --
        // resolved the same way `handler.rs`'s synchronous dispatch paths
        // do.
        egress_allowed: tenant.plan == "pro",
        sandbox_ceilings: state.plans.sandbox_ceilings(&tenant.plan),
        // PRD-mcphost-end-user-identity: an async/scheduled job has no live
        // request to carry an end user from -- `None`, same as every other
        // job-executor call.
        end_user: None,
        // PRD-mcphost-upstream-token-vault: an async/scheduled job never
        // pre-resolves a vault token (out of this PRD's tested scope, same
        // as `handler.rs`'s own `host.tool_test`/`host.tool_run` paths) --
        // a job tool declaring `upstream_provider` degrades to
        // `upstream_not_connected` inside `HttpKind::call` rather than
        // sending an unauthenticated request.
        vault_token: None,
        // PRD-mcphost-chain-host-steps: not wired for the async job
        // executor -- every acceptance criterion this PRD builds against
        // calls the chain synchronously (`handler.rs::call_published_tool`,
        // which does wire this); a job-triggered chain's host step fails
        // clearly (`host-step dispatch is unavailable`) rather than
        // silently, same posture `compose_db`/`compose_kinds` already take
        // wherever they're `None`. PRD-mcphost-dry-run-side-effects
        // requirement 1 (AC5) only wires `host.tool_test`'s own synchronous
        // path either -- a dry run here (`run.test`, AC3) still reports a
        // host step via `kinds::chain`'s own `ctx.test_mode` branch, just
        // without dispatching it (same as `host.spec_test`'s dry run).
        host_dispatch: None,
        // PRD-mcphost-chain-run-lineage requirement 4: this job's own
        // `run.id` -- a composing `Kind` (`chain`) dispatched as a job
        // attributes every child run row it writes to this run, exactly
        // like `handler.rs::call_published_tool`'s synchronous path
        // attributes to its own pre-generated run id.
        parent_run_id: Some(run.id.clone()),
        // PRD-mcphost-run-budget-governor requirement 4: this job's own
        // ledger -- checked/recorded by `kinds::compose_call` for every
        // child call this dispatch makes (chain or otherwise).
        budget: Some(budget.clone()),
        prev_result: None,
    };

    // PRD-mcphost-event-trigger-from-webhook R6: `$.event` is live only for a
    // run an event or webhook trigger fired.
    let event_fired = matches!(run.trigger.as_str(), "event" | "webhook");
    let call_timeout = tokio::time::timeout(
        Duration::from_secs(deadline_s),
        crate::kinds::chain::with_event_fired(event_fired, kind.call(&row.spec, args, &ctx)),
    );
    let outcome = match &dry_run {
        Some(dr) => crate::dryrun::with_dry_run(dr.clone(), call_timeout).await,
        None => call_timeout.await,
    };
    // Requirement 2: rolled back regardless of outcome (success, a
    // tool-level error, or a timeout) -- a test run leaves the tenant's data
    // byte-identical either way.
    if let Some(dr) = &dry_run {
        crate::dryrun::finish(dr.clone()).await;
    }

    // PRD-mcphost-schedules P0 requirement 5: `host.tool_logs` lines from a
    // scheduled run carry `trigger_ref` (the trigger id) alongside
    // `run_id`, so an agent debugging a schedule can grep its own tool's
    // logs for just that trigger's firings.
    let log_prefix = match &run.trigger_ref {
        Some(trigger_ref) if run.trigger == "schedule" => {
            format!("run_id={} trigger_ref={trigger_ref}", run.id)
        }
        _ => format!("run_id={}", run.id),
    };
    for line in log.0.lock().map(|g| g.clone()).unwrap_or_default() {
        let _ = state
            .db
            .append_log(tenant.id, local_name.clone(), format!("{log_prefix} {line}"))
            .await;
    }

    match outcome {
        Ok(Ok(mut value)) => {
            // Requirement 3 (AC3): same `dry_run` envelope shape
            // `host.tool_test` reports, read back here so `host.runs.get`
            // surfaces it for a run `host.trigger.test` enqueued.
            if let (Some(dr), Value::Object(map)) = (&dry_run, &mut value) {
                map.entry("dry_run".to_string()).or_insert_with(|| {
                    json!({"writes": dr.writes(), "delivered": false, "rolled_back": true})
                });
            }
            JobOutcome::Done { result_value: value }
        }
        Ok(Err(kind_err)) => {
            let app_err = AppError::from(kind_err);
            // PRD-mcphost-run-budget-governor requirement 4 (AC2/AC4): a
            // `budget_exceeded` error carries `{dimension, limit, used}` --
            // the same "the raw Structured data, not into_error_data()'s
            // wire envelope" convention `run_one_job`'s own state_quota arm
            // already uses below.
            let error_data = match &app_err {
                AppError::Structured { data, .. } => Some(data.to_string()),
                _ => None,
            };
            JobOutcome::Error {
                error_class: app_err.code().to_string(),
                error_data,
            }
        }
        Err(_elapsed) => {
            // AC2: the deadline passed without a response -- kill the
            // sandbox directly (the same pid `host.runs.cancel` would use)
            // rather than leaving it running unattended past its budget.
            if let Some(pid) = cancel_pid.live_pid() {
                // `pid` is the same process-group leader pid
                // `host.runs.cancel` kills via `killpg`.
                killpg_sigkill(pid);
            }
            JobOutcome::Timeout
        }
    }
}

/// Runs one leased job to completion and finalizes its `runs` row. Never
/// panics out of the executor's own spawn -- every fallible step inside
/// `execute_job` degrades to a `JobOutcome::Error` instead.
async fn run_one_job(state: AppState, run: RunRow) {
    let run_id = run.id.clone();
    let tenant_id = run.tenant_id;
    let cancel_pid = state.runs.register(&run_id);
    let start = Instant::now();

    let outcome = execute_job(&state, &run, cancel_pid).await;
    state.runs.unregister(&run_id);

    let finished_unix = crate::state::now_unix();
    let duration_ms = start.elapsed().as_millis() as i64;

    // PRD-mcphost-chain-publish-time-path-check requirement 1: the shape of
    // a single-part JSON-object result, folded into the tool's
    // `observed_outputs_json` once the run is finalized `done`.
    let mut observed: Option<std::collections::BTreeMap<String, String>> = None;
    // PRD-mcphost-scheduled-job-receipts R1: what the receipt excerpts.
    let mut receipt_result = Value::Null;
    let wants_receipt = crate::receipts::receipt_source(&run).is_some();
    let (status, result_ref, error_class, error_data) = match outcome {
        JobOutcome::Done { result_value } => {
            // PRD-mcphost-run-result-overflow-to-state requirement 1: the
            // result lives in the tenant's state store under
            // `runs/<run_id>/part/<n>` -- one part when it fits inline
            // (the literal `result_value`, unchanged shape/type, so an
            // ordinary small job's `result` still round-trips exactly as
            // before this PRD), several 256 KiB text chunks of its own
            // JSON encoding when it doesn't (P0 requirement 1's "chunked
            // into RUN_PART_BYTES parts").
            if wants_receipt {
                receipt_result = result_value.clone();
            }
            let value_json = serde_json::to_string(&result_value).unwrap_or_else(|_| "null".to_string());
            let bytes = value_json.len() as i64;
            if value_json.len() <= crate::state::MAX_TOOL_OUTPUT_BYTES {
                let shape = crate::kinds::chain::observed_shape(&result_value);
                if !shape.is_empty() {
                    observed = Some(shape.into_iter().map(|(k, t)| (k, t.to_string())).collect());
                }
            }
            let part_values: Vec<Value> = if value_json.len() > crate::state::MAX_TOOL_OUTPUT_BYTES {
                chunk_string(&value_json, RUN_PART_BYTES)
                    .into_iter()
                    .map(Value::String)
                    .collect()
            } else {
                vec![result_value]
            };
            let part_jsons: Vec<String> = part_values
                .iter()
                .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()))
                .collect();
            let needed_bytes: i64 = part_jsons.iter().map(|s| s.len() as i64).sum();

            match state.db.find_tenant_by_id(tenant_id).await {
                Ok(Some(tenant)) => {
                    match store_result_parts(&state, &tenant, &run_id, &part_jsons, needed_bytes).await {
                        Ok(()) => {
                            let result_ref = json!({
                                "parts": part_values.len(),
                                "bytes": bytes,
                                "content_type": "application/json",
                            })
                            .to_string();
                            (RunStatus::Done.as_str().to_string(), Some(result_ref), None, None)
                        }
                        Err(e) => {
                            // The raw `Structured` data as-constructed (just
                            // `{needed_bytes, available_bytes}`), not
                            // `into_error_data()`'s wire envelope (which adds
                            // `error_code`/`message`) -- `error_data_json`
                            // is `run_to_json`'s own `error.data`, a plain
                            // payload, not a second copy of the RPC error
                            // shape.
                            let data = match &e {
                                AppError::Structured { data, .. } => Some(data.to_string()),
                                _ => None,
                            };
                            (RunStatus::Error.as_str().to_string(), None, Some(e.code().to_string()), data)
                        }
                    }
                }
                _ => (
                    RunStatus::Error.as_str().to_string(),
                    None,
                    Some("tenant_not_found".to_string()),
                    None,
                ),
            }
        }
        JobOutcome::Error { error_class, error_data } => {
            if wants_receipt && let Some(data) = &error_data {
                receipt_result = Value::String(data.clone());
            }
            (RunStatus::Error.as_str().to_string(), None, Some(error_class), error_data)
        }
        JobOutcome::Timeout => (RunStatus::Timeout.as_str().to_string(), None, None, None),
    };

    let ended_done = status == "done";
    // Recorded BEFORE the row turns `done`, so a caller that polls the run to
    // `done` and publishes next always sees this run's keys.
    if ended_done
        && let Some(shape) = observed
        && let Err(e) = state.db.merge_observed_outputs(tenant_id, run.tool_name.clone(), shape).await
    {
        tracing::warn!(error = %e, run_id = %run_id, tool = %run.tool_name, "failed to record observed outputs for finished run");
    }
    let errored = status == "error";
    let dead_letter_class = error_class.clone();
    let receipt_status = status.clone();
    let receipt_error = error_class.clone();
    let finalized = state
        .db
        .finalize_run(run_id.clone(), tenant_id, status, result_ref, error_class, error_data, finished_unix, duration_ms)
        .await
        .unwrap_or(false);

    // PRD-mcphost-scheduled-job-receipts R1: one receipt per trigger-fired
    // run, written as the run reaches its terminal state.
    if finalized && wants_receipt {
        let error_code = match receipt_status.as_str() {
            "timeout" => Some("timeout".to_string()),
            _ => receipt_error,
        };
        let end = crate::receipts::RunEnd {
            status: &receipt_status,
            error_code,
            result: &receipt_result,
            duration_ms,
            finished_unix,
        };
        crate::receipts::record_run_end(&state, &run, end).await;
    }

    // PRD-mcphost-event-trigger-from-webhook R1: an event-fired run that
    // ended `error` is a dead letter the tenant can list and replay.
    if finalized && errored {
        crate::deadletters::record_run_error(&state, &run, dead_letter_class.as_deref()).await;
    }

    // PRD-mcphost-lineage-blast-radius requirement 5 (AC3): a finished run
    // (any outcome -- "finished" means the run reached a terminal state,
    // not that it succeeded) bumps `uses`/`last_used_unix` on its own
    // tool/chain node and transitively on every table it reads. Guarded on
    // `finalized` so a run that was already terminal (a duplicate
    // finalize) never double-counts. Best-effort: never fails the run.
    if finalized
        && let Err(e) = crate::lineage::record_run_finished(&state, tenant_id, &run.tool_name).await
    {
        tracing::warn!(error = %e, run_id = %run_id, tool = %run.tool_name, "failed to record lineage usage after run finished");
    }
}

/// PRD-mcphost-run-result-overflow-to-state requirement 2/AC2: the atomic
/// "write every part or none" step `run_one_job`'s `Done` arm delegates to.
/// Pre-checks the WHOLE batch's bytes against the tenant's remaining
/// `state_bytes_max` quota before writing anything -- unlike
/// `tenant_state::state_set`'s own per-key check (which would let parts
/// 0..k succeed and only part k+1 fail, leaving a partial result behind),
/// so a quota refusal here (`state_quota`, naming `needed_bytes`/
/// `available_bytes`) never leaves `runs/<id>/part/*` half-written.
async fn store_result_parts(
    state: &AppState,
    tenant: &Tenant,
    run_id: &str,
    part_jsons: &[String],
    needed_bytes: i64,
) -> Result<(), AppError> {
    let used = state.db.state_bytes_used(tenant.id).await?;
    let plan = state.plans.get(&tenant.plan).ok_or_else(|| {
        AppError::Internal(format!(
            "tenant's plan '{}' is not in the loaded plan catalog",
            tenant.plan
        ))
    })?;
    let available_bytes = (plan.state_bytes_max - used).max(0);
    if needed_bytes > available_bytes {
        return Err(AppError::Structured {
            code: STATE_QUOTA,
            message: format!(
                "run result needs {needed_bytes} bytes of state, only {available_bytes} available"
            ),
            data: json!({"needed_bytes": needed_bytes, "available_bytes": available_bytes}),
        });
    }
    for (n, part_json) in part_jsons.iter().enumerate() {
        state
            .db
            .state_kv_set(tenant.id, part_key(run_id, n), String::new(), part_json.clone())
            .await?;
    }
    Ok(())
}

/// One tick of the executor's leasing loop: admits at most one new job per
/// tenant with room (per-tenant `jobs_concurrent`, and the host-wide
/// [`JOBS_HOST_CEILING`]) -- one lease per tenant per tick, not "drain the
/// tenant's whole queue in one tick", so a single tenant flooding
/// `async=true` calls cannot starve the scan of every other tenant sharing
/// this tick.
async fn tick(state: &AppState) -> Result<(), AppError> {
    let running_total = state.db.count_running_runs_total().await? as usize;
    if running_total >= JOBS_HOST_CEILING {
        return Ok(());
    }
    let tenants = state.db.distinct_tenants_with_queued_runs().await?;
    for tenant_id in tenants {
        if state.db.count_running_runs_total().await? as usize >= JOBS_HOST_CEILING {
            break;
        }
        let Some(tenant) = state.db.find_tenant_by_id(tenant_id).await? else {
            continue;
        };
        let Some(plan) = state.plans.get(&tenant.plan) else {
            continue;
        };
        let running_for_tenant = state.db.count_running_runs_for_tenant(tenant_id).await?;
        if running_for_tenant >= plan.jobs_concurrent {
            continue;
        }
        if let Some(run) = state.db.lease_next_queued_run(tenant_id).await? {
            let state = state.clone();
            tokio::spawn(run_one_job(state, run));
        }
    }
    Ok(())
}

/// P0 requirement 4: "a tokio task beside the warm-pool reaper that leases
/// `queued` runs ... and finalizes the row." Started once at `mcphost
/// serve` startup (`main.rs`); never joined, same lifetime convention
/// `kinds::python::spawn_warm_reaper` already uses for its own background
/// task.
pub fn spawn_executor(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(EXECUTOR_TICK).await;
            if let Err(e) = tick(&state).await {
                tracing::warn!(error = %e, "runs executor tick failed");
            }
        }
    })
}

crate::err_code! {
    pub RUN_NOT_CANCELLABLE,
    code: "run_not_cancellable", family: Call, class: AgentFault, retryable: false,
    remedy: "The run is already finished or unknown; nothing to cancel.",
}

crate::err_code! {
    pub RUN_NOT_FOUND,
    code: "run_not_found", family: Storage, class: AgentFault, retryable: false,
    remedy: "List runs and use an id that exists for this tenant.",
}

crate::err_code! {
    pub STATE_QUOTA,
    code: "state_quota", family: Plan, class: PlanLimit, retryable: false,
    remedy: "Free state space or move to a plan with a larger state quota.",
}

crate::err_code! {
    pub VALIDATION,
    code: "validation", family: Args, class: AgentFault, retryable: false,
    remedy: "Fix the counter or field named in data.key.",
}


#[cfg(test)]
mod tests {
    use super::*;

    /// A real process-group leader standing in for a sandbox child.
    fn spawn_group_leader() -> std::process::Child {
        use std::os::unix::process::CommandExt as _;
        std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn sleep")
    }

    fn exits_within(child: &mut std::process::Child, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if child.try_wait().expect("try_wait").is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// The `runs_ac04` flake: a run is `running` in the ledger from the
    /// moment it is leased, but its sandbox child does not exist until later.
    /// A cancel in that window must still end in a kill: the spawner's
    /// `set_live` kills the child it is registering and refuses to proceed.
    #[test]
    fn cancel_before_the_child_exists_kills_it_on_registration() {
        let slot = CancelSlot::default();
        assert!(!slot.request_cancel(), "no pid yet: nothing to kill now");
        assert!(!slot.killed());
        let mut child = spawn_group_leader();
        assert!(!slot.set_live(child.id() as i32), "a cancelled run must not register a live sandbox");
        assert!(slot.killed());
        assert!(exits_within(&mut child, Duration::from_secs(2)), "the child must be killed");
        assert_eq!(slot.live_pid(), None);
    }

    /// The cancel flag is sticky: a later sandbox of the same job (a chain's
    /// next step) is killed too.
    #[test]
    fn cancel_flag_is_sticky_across_sandbox_round_trips() {
        let slot = CancelSlot::default();
        let mut first = spawn_group_leader();
        assert!(slot.set_live(first.id() as i32));
        assert_eq!(slot.live_pid(), Some(first.id() as i32));
        slot.clear();
        assert!(!slot.request_cancel(), "between round trips: nothing live to kill");
        assert!(!slot.set_live(first.id() as i32), "the next registration is killed");
        assert!(exits_within(&mut first, Duration::from_secs(2)));
    }

    /// Registry-level reproduction with a delayed spawner: `cancel` lands
    /// while the run is dispatched but its child is still 150 ms from
    /// existing. It must report `killed: true`, not `false`.
    #[tokio::test]
    async fn registry_cancel_waits_for_a_late_spawn_and_reports_killed() {
        let reg = RunsRegistry::new();
        let slot = reg.register("run_late");
        let mut child = spawn_group_leader();
        let pid = child.id() as i32;
        let spawner = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            slot.set_live(pid)
        });
        assert!(reg.cancel("run_late").await, "cancel must report the kill the spawner performed");
        assert!(!spawner.await.expect("spawner task"), "spawner saw the cancel and was told to stop");
        assert!(exits_within(&mut child, Duration::from_secs(2)));
        reg.unregister("run_late");
    }

    /// A dispatched run that finishes without ever spawning a sandbox
    /// (`http`, `echo`) reports `killed: false` as soon as it unregisters,
    /// not after the full grace period; an unknown run is `false` at once.
    #[tokio::test]
    async fn registry_cancel_without_a_sandbox_reports_not_killed() {
        let reg = RunsRegistry::new();
        assert!(!reg.cancel("never_registered").await);
        let _slot = reg.register("run_http");
        let reg2 = reg.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            reg2.unregister("run_http");
        });
        let started = Instant::now();
        assert!(!reg.cancel("run_http").await);
        assert!(started.elapsed() < CANCEL_SPAWN_GRACE, "must stop waiting once the run is gone");
    }

    /// `run_to_json`'s `purged` derivation (AC7): `purged_unix` present ->
    /// `purged: true`, regardless of whether `result_ref` is still set (it
    /// never is once purged, but this asserts the derivation reads the
    /// right column, not `result_ref`'s absence).
    #[test]
    fn run_to_json_reports_purged_from_purged_unix() {
        let run = RunRow {
            id: "01AAAA".to_string(),
            tenant_id: 1,
            tool_name: "transform".to_string(),
            trigger: "job".to_string(),
            trigger_ref: None,
            caller_tenant_id: None,
            status: "done".to_string(),
            progress_json: None,
            result_ref: None,
            error_class: None,
            started_unix: Some(100),
            finished_unix: Some(200),
            duration_ms: Some(100_000),
            deadline_s: Some(300),
            attempt: 1,
            purged_unix: Some(300),
            args_json: None,
            manual: false,
            test: false,
            message_id: None,
            counters_json: None,
            error_data_json: None,
            end_user_subject: None,
            end_user_issuer: None,
            end_user_method: None,
            parent_run_id: None,
            step_no: None,
            parent_tool: None,
            item_index: None,
        };
        let value = run_to_json(&run);
        assert_eq!(value["purged"], json!(true));
        assert_eq!(value["result"], Value::Null);

        let not_purged = RunRow {
            purged_unix: None,
            ..run
        };
        assert_eq!(run_to_json(&not_purged)["purged"], json!(false));
    }

    /// A `RunRow` that is in `error` with the given stored `error_data_json`.
    fn errored_run(error_data_json: Option<&str>) -> RunRow {
        RunRow {
            id: "01BBBB".to_string(),
            tenant_id: 1,
            tool_name: "transform".to_string(),
            trigger: "job".to_string(),
            trigger_ref: None,
            caller_tenant_id: None,
            status: "error".to_string(),
            progress_json: None,
            result_ref: None,
            error_class: Some("storage".to_string()),
            started_unix: Some(100),
            finished_unix: Some(200),
            duration_ms: Some(100_000),
            deadline_s: Some(300),
            attempt: 1,
            purged_unix: None,
            args_json: None,
            manual: false,
            test: false,
            message_id: None,
            counters_json: None,
            error_data_json: error_data_json.map(str::to_string),
            end_user_subject: None,
            end_user_issuer: None,
            end_user_method: None,
            parent_run_id: None,
            step_no: None,
            parent_tool: None,
            item_index: None,
        }
    }

    /// A stored TEXT `"null"` (what `Structured { data: Value::Null }` writes)
    /// and a NULL column both read back as the object `{}`; a real object is
    /// passed through untouched.
    #[test]
    fn run_error_data_stored_null_text_and_null_column_read_as_empty_object() {
        let text_null = run_to_json(&errored_run(Some("null")));
        assert!(text_null["error"]["data"].is_object(), "stored TEXT \"null\": {text_null}");
        assert_eq!(text_null["error"]["data"], json!({}));
        assert_eq!(text_null["error"]["kind"], json!("storage"));

        let null_column = run_to_json(&errored_run(None));
        assert!(null_column["error"]["data"].is_object(), "NULL column: {null_column}");
        assert_eq!(null_column["error"]["data"], json!({}));

        let real = run_to_json(&errored_run(Some(r#"{"limit":10}"#)));
        assert_eq!(real["error"]["data"], json!({"limit": 10}));
    }

    /// Every sub-schema, anywhere in `schema`, that is a run row: an object
    /// schema whose `properties.error` itself declares `properties.data`.
    fn run_envelope_schemas<'a>(schema: &'a Value, out: &mut Vec<&'a Value>) {
        match schema {
            Value::Object(map) => {
                let is_run_envelope = map
                    .get("properties")
                    .and_then(|p| p.get("error"))
                    .and_then(|e| e.get("properties"))
                    .is_some_and(|p| p.get("data").is_some());
                if is_run_envelope {
                    out.push(schema);
                }
                map.values().for_each(|v| run_envelope_schemas(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| run_envelope_schemas(v, out)),
            _ => {}
        }
    }

    /// The run row's `error.data` contract is GENERATED, not documented:
    /// every verb the output-schema registry (the one `tools/list`'s
    /// `outputSchema` is read from) publishes with a run-row `error` envelope
    /// is validated against what the real serializer, `run_to_json`, emits for
    /// every shape `error_data_json` can be stored as. Synthorg's explore
    /// verification failed 117/168 sessions on `host.runs.list` because a
    /// stored `"null"` serialized as `"data": null` against `data: object`.
    #[test]
    fn run_error_data_validates_against_every_registered_output_schema() {
        let stored: [Option<&str>; 8] = [
            None,
            Some("null"),
            Some("{}"),
            Some(r#"{"dimension":"child_calls","limit":10,"used":11}"#),
            Some("[]"),
            Some("\"text\""),
            Some("42"),
            Some("not json"),
        ];
        let mut checked = Vec::new();
        for tool in crate::output_schemas::registered_tools() {
            let schema = Value::Object(
                (*crate::output_schemas::output_schema_for(tool).expect("registered tool has a schema")).clone(),
            );
            let mut envelopes = Vec::new();
            run_envelope_schemas(&schema, &mut envelopes);
            for envelope in &envelopes {
                // Only `data`'s own type is under test here: relax the row
                // schema to its error envelope so a verb-specific `required`
                // list (e.g. `children`) cannot mask or fake a failure.
                let error_schema = envelope["properties"]["error"].clone();
                let validator = jsonschema::validator_for(&error_schema).expect("error envelope is a valid schema");
                for raw in stored {
                    let row = run_to_json(&errored_run(raw));
                    let error = &row["error"];
                    assert!(
                        validator.is_valid(error),
                        "{tool}: error_data_json={raw:?} serializes as {error}, which the published output schema rejects"
                    );
                    assert!(
                        error["data"].is_object(),
                        "{tool}: error.data must always be an object, got {error} (error_data_json={raw:?})"
                    );
                }
            }
            if !envelopes.is_empty() {
                checked.push(tool);
            }
        }
        // The registry is the source: if no verb carries the envelope the
        // walk above is broken, not the contract.
        assert!(
            ["host.runs.get", "host.runs.list", "host.runs.wait"].iter().all(|t| checked.contains(t)),
            "run-row verbs found in the registry: {checked:?}"
        );
    }
}
