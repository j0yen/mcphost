//! Business logic for `signup` and the `host.*` control plane. Pure
//! `AppState` + arguments in, `serde_json::Value` (or [`AppError`]) out —
//! `handler.rs` is the only place that touches `rmcp` wire types.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::auth::{generate_handoff_token, generate_key, hash_key};
use crate::db::{HandoffRedeemOutcome, LifecycleEvent, Tenant, WarnClaimToken};
use crate::errors::AppError;
use crate::kinds::{Kind, KindRegistry};
use crate::state::{
    AppState, CALL_TIMEOUT, HANDOFF_TOKEN_TTL_SECS, MAX_REQUEST_BODY_BYTES, MAX_SPEC_BYTES,
    MAX_TOOL_OUTPUT_BYTES, MAX_TOOLS_PER_TENANT, now_unix, validate_tool_name,
};

/// [`resolve_kind`]'s return type, factored out (clippy::type_complexity):
/// the resolved kind, plus `Some(matched alias)` only when [`resolve_kind`]
/// got there via the alias table rather than an exact registered name.
type ResolvedKind = (Arc<dyn Kind>, Option<&'static crate::kinds::aliases::KindAlias>);

/// PRD-mcphost-unknown-kind-routes-to-recipe requirement 1/3: resolves
/// `requested` against `kinds` -- an exact, registered kind name wins as
/// given (no alias lookup attempted, so a real kind's own name is never
/// shadowed by an alias); otherwise the alias table
/// (`kinds::aliases::find_alias`) maps a job-word onto its runtime kind.
/// `Ok`'s second element is `Some(matched alias)` only when an alias
/// fired -- `None` for a direct kind hit -- so a caller can tell
/// `resolved_from`/`recipe` apart from "no alias involved" without a
/// second lookup. `UnknownKind` names both the registered kinds and the
/// alias table so a caller has the same paths [`Self`] tried.
fn resolve_kind(kinds: &KindRegistry, requested: &str) -> Result<ResolvedKind, AppError> {
    if let Some(kind) = kinds.get(requested) {
        return Ok((kind, None));
    }
    if let Some(alias) = crate::kinds::aliases::find_alias(requested)
        && let Some(kind) = kinds.get(alias.kind)
    {
        return Ok((kind, Some(alias)));
    }
    Err(AppError::UnknownKind {
        requested: requested.to_string(),
        registered: kinds.names(),
        aliases: crate::kinds::aliases::alias_names(),
    })
}

/// `sandbox_api` for quickstart (anonymous index and tenant response alike):
/// the bridge modules plus `not_a_module`, from the configured public URL's
/// host -- the one source the http and python kinds also read.
fn sandbox_api_for(state: &AppState) -> Value {
    crate::kinds::python::build_sandbox_api_for_host(
        crate::kinds::python::BRIDGE_MODULES,
        &crate::kinds::http::own_domain_from_url(&state.public_url),
    )
}

/// PRD-mcphost-data-quota-in-every-response R1/R2: the full `data.quota`
/// object for `tenant` -- `None` when the plan is missing from the catalog.
pub async fn data_quota_for(state: &AppState, tenant: &Tenant) -> Result<Option<Value>, AppError> {
    let Some(plan) = state.plans.get(&tenant.plan) else {
        return Ok(None);
    };
    let usage = state.db.data_usage_at(tenant.id, crate::blobs::now(state)).await?;
    Ok(Some(crate::plans::DataQuota::render(plan, &usage)))
}

/// PRD-mcphost-publish-schema-from-registry requirement 4: the `limits`
/// object `host.quickstart` returns, factored out so the tenant-less index
/// (no `kind`, no tenant) reports the same constants; `plan_name` is the
/// tenant's plan, or `free` for a caller with no tenant.
fn quickstart_limits(state: &AppState, plan_name: &str) -> Value {
    // PRD-grand-loop-billing requirement "host.quickstart's limits object
    // reports the tenant's plan quotas": additive, best-effort -- a plan
    // name plans.toml no longer carries (should never happen; the plan
    // column and the catalog are both this host's own state) degrades to
    // omitting the block rather than failing an otherwise read-only call.
    let plan_limits = state.plans.get(plan_name).map(|plan| {
        // PRD-mcphost-plan-limits-generated: every numeric ceiling of the
        // plan struct, rendered by `Plan::ceilings_json` so a new field
        // appears here with no edit. `network_public` names the plan
        // `network: "public"`/`"egress"` needs (the same one
        // `network_policy::plan_required_fields` gates on).
        let mut limits = plan.ceilings_json();
        if let Some(obj) = limits.as_object_mut() {
            obj.insert("name".to_string(), json!(plan_name));
            obj.insert("network_public".to_string(), json!(crate::network_policy::EGRESS_PLAN));
        }
        limits
    });
    // PRD-mcphost-call-limits-honest requirement 5 / AC6: the six limits an
    // agent would set or read at call time, read straight from the same
    // constants/catalog entry the enforcement path reads -- never a
    // hand-copied number that can drift from what the code actually does.
    // A tenant's plan gone missing from the catalog (should never happen)
    // degrades to the `free` default, same as `plan_limits` above.
    let concurrent_calls_per_tenant = state
        .plans
        .get(plan_name)
        .map(|plan| plan.concurrent_calls_per_tenant)
        .unwrap_or(4);

    json!({
        "max_spec_bytes": MAX_SPEC_BYTES,
        "max_tools_per_tenant": MAX_TOOLS_PER_TENANT,
        "name_pattern": "^[a-z][a-z0-9_]{1,40}$",
        "plan": plan_limits,
        // Requirement 5 / AC6: named here, and in README/llms.txt, from
        // the exact same constants the enforcement path in
        // `handler.rs`/`kinds::python` reads -- see
        // `tests/limits_ac06_quickstart_docs_match_constants.rs`.
        // PRD-mcphost-ask-user-decision: the longest one host.msg.wait /
        // host.runs.wait / host.ask.wait call blocks -- the same constant
        // their clamps and descriptors read.
        "wait_max_s": crate::longpoll::WAIT_MAX_S,
        "wait_default_s": crate::longpoll::WAIT_DEFAULT_S,
        "call_timeout_default_s": CALL_TIMEOUT.as_secs(),
        "call_timeout_max_s": crate::kinds::python::MAX_TIMEOUT_S,
        "output_bytes_max": MAX_TOOL_OUTPUT_BYTES,
        "request_body_bytes_max": MAX_REQUEST_BODY_BYTES,
        "concurrent_calls_per_tenant": concurrent_calls_per_tenant,
        "concurrent_calls_host": crate::kinds::python::DEFAULT_MAX_CONCURRENT_CALLS,
        // PRD-mcphost-tool-call-host-verb-forward requirement P2: lets
        // synthorg (or any other reader of this response) assert that
        // a host verb sent through host.tool_call/host.tool_test is
        // forwarded rather than refused -- always true now that the
        // feature is unconditional, so this is a plain constant, not a
        // per-tenant/per-plan computed value.
        "forwarding": true,
        })
}

/// PRD-mcphost-tool-test-examples-from-schema R6 (AC7): the one sentence
/// `host.quickstart`'s `try_before_call` rows and `www/llms.txt` both carry;
/// `tests/exargs_ac07_*` asserts the two texts hold exactly this string.
pub const TRY_BEFORE_CALL_OMIT_ARGS: &str = "try_before_call: `args` may be omitted on host.tool_test -- the host then runs one example generated from the tool's own schema and returns it as `example_args`.";

/// The `try_before_call` table `host.quickstart` returns (PRD-mcphost-
/// surface-fluidity requirement 1), factored out so the no-`kind` index
/// builds the identical rows. `kind_name`/`example` pick the kind the
/// generic rows use; `tool_name` is the placeholder tool name.
fn quickstart_try_before_call(
    state: &AppState,
    kind_name: &str,
    example: &crate::kinds::KindExample,
    tool_name: &str,
) -> Vec<Value> {
    // PRD-mcphost-surface-fluidity requirement 1 (Goal 1, AC1): the one
    // place naming which of the four dry-run tools fits which case, each
    // row with the exact call an agent can make right now -- every dry-run
    // tool's own descriptor (handler.rs's `host_tools`) is now one sentence
    // plus a pointer here instead of re-explaining the other three.
    // `host.bridge_test` is `http`-kind-specific and `host.tool_run` is
    // `python`-kind-specific (see their own descriptions), so those two
    // rows use that kind's own example regardless of the `kind` this call
    // requested; `host.tool_test`/`host.spec_test` work for any kind, so
    // those two use the requested one, same as `steps` above.
    let mut try_before_call = vec![json!({
        "case": "a published tool, by name",
        "call": "host.tool_test",
        "arguments": {"name": tool_name, "args": example.call_args},
        "note": TRY_BEFORE_CALL_OMIT_ARGS,
    })];
    // PRD-mcphost-call-cost-estimate requirement 7: the free question to ask
    // before the first call that carries a budget or a large argument.
    try_before_call.push(json!({
        "case": "a published tool, will this call be admitted and what does it use",
        "call": "host.estimate",
        "arguments": {"name": tool_name, "args": example.call_args},
        "note": "free; same verdict as the real call",
    }));
    if let Some(http) = state.kinds.get("http") {
        let http_example = http.example();
        try_before_call.push(json!({
            "case": "an unpublished http spec, against its real upstream",
            "call": "host.bridge_test",
            "arguments": {"spec": http_example.spec, "args": http_example.call_args},
        }));
    }
    try_before_call.push(json!({
        "case": "an unpublished spec of any kind, with example invocations",
        "call": "host.spec_test",
        "arguments": {
            "kind": kind_name,
            "spec": example.spec,
            "invocations": [example.call_args],
        },
    }));
    if let Some(python) = state.kinds.get("python") {
        let python_example = python.example();
        // PRD-mcphost-tool-run-envelope requirement 3 / AC3: the case text
        // now names the standard envelope (`result.payload`) alongside the
        // run metadata, matching `TOOL_RUN_DESC` in `handler.rs`.
        // PRD-mcphost-sandbox-bridge-discoverability requirement 5 (AC5):
        // the one row a python-publishing agent reads before designing
        // around egress it doesn't have -- paired with `limits.plan.
        // network_public` above (the plan that lifts the default).
        try_before_call.push(json!({
            "case": "a published python tool, for result.payload plus stdout, stderr and exit code",
            "call": "host.tool_run",
            "arguments": {"name": tool_name, "args": python_example.call_args},
            "note": "network is off by default (network: \"none\"); network: \"public\" needs the \
                pro plan (limits.plan.network_public).",
        }));
    }

    try_before_call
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

/// One argument of the `signup` tool: the single source of truth the
/// `signup` descriptor's `properties`/`required` (`handler::signup_tool`),
/// the argument names [`signup`] reads, and the generated
/// `<!-- mcphost-signup-args -->` block in `plugin/skills/mcphost/SKILL.md`
/// and `www/skill.md` (`scripts/signup-args-doc-check.sh`) all derive from.
pub struct SignupArg {
    pub name: &'static str,
    /// JSON-schema `type`.
    pub ty: &'static str,
    pub required: bool,
    /// JSON-schema `pattern`, when the value is pattern-checked.
    pub pattern: Option<&'static str>,
    /// One line; the descriptor's `description` and the docs block's text.
    pub description: &'static str,
}

/// `signup`'s argument names, read by [`signup`] only through these.
pub const SIGNUP_ARG_NAME: &str = "name";
pub const SIGNUP_ARG_HANDOFF: &str = "handoff";
pub const SIGNUP_ARG_SOURCE: &str = "source";

/// Every argument [`signup`] accepts. Adding an argument means adding a row
/// here; the descriptor and the docs follow, and
/// `tests/ssd_ac01_signup_descriptor_matches_signup_args.rs` fails if the
/// handler reads a name that is not a row.
pub const SIGNUP_ARGS: &[SignupArg] = &[
    SignupArg {
        name: SIGNUP_ARG_NAME,
        ty: "string",
        required: true,
        pattern: None,
        description: "display name",
    },
    SignupArg {
        name: SIGNUP_ARG_HANDOFF,
        ty: "boolean",
        required: false,
        pattern: None,
        description: "Recommended: true to receive a handoff_token (redeem via host.redeem) instead of the raw key. Default false (raw key, unchanged).",
    },
    SignupArg {
        name: SIGNUP_ARG_SOURCE,
        ty: "string",
        required: false,
        pattern: Some(crate::state::SOURCE_PATTERN),
        description: "Optional attribution tag for this signup (1-64 chars matching the pattern), e.g. \"plugin\", \"www\", \"cli\", \"hn\"; omit for none. Stored as the tenant's signup_source and counted in the signup-source funnel. Attribution only: whether a signup is real or synthetic is decided by the harness header and fleet IP, never by this value. \"synthorg\" is reserved for the discovery-chain harness.",
    },
];

pub const SIGNUP_ARGS_DOCS_START: &str = "<!-- mcphost-signup-args:start -->";
pub const SIGNUP_ARGS_DOCS_END: &str = "<!-- mcphost-signup-args:end -->";

/// The marked block `plugin/skills/mcphost/SKILL.md` and `www/skill.md`
/// carry: one bullet per [`SIGNUP_ARGS`] row, so the skill text and the
/// descriptor list the same arguments because they read the same constant.
pub fn render_signup_args_block() -> String {
    let mut out = format!("{SIGNUP_ARGS_DOCS_START}\nThe `signup` arguments:\n\n");
    for a in SIGNUP_ARGS {
        let req = if a.required { "required" } else { "optional" };
        let pattern = a.pattern.map(|p| format!(", pattern `{p}`")).unwrap_or_default();
        out.push_str(&format!("- `{}` ({}, {req}{pattern}) -- {}\n", a.name, a.ty, a.description));
    }
    out.push_str(SIGNUP_ARGS_DOCS_END);
    out
}

/// PRD-mcphost-signup-kill-switch-and-source requirement 1 / AC3: `signup`'s
/// optional `source` argument -- absent or JSON `null` reads as `None`
/// (requirement 1: "absent means `signup_source = NULL`"), any other
/// non-string value is rejected the same as a string that fails
/// [`crate::state::is_valid_signup_source`], rather than silently treated
/// as absent -- unlike [`arg_bool`]'s handoff flag, a caller that sent a
/// malformed `source` needs to know it was rejected, not that it was
/// quietly dropped.
fn validate_source(args: &Value) -> Result<Option<String>, AppError> {
    let Some(value) = args.get(SIGNUP_ARG_SOURCE) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let raw = value
        .as_str()
        .ok_or_else(|| AppError::InvalidArgs("source: must be a string".to_string()))?;
    if crate::state::is_valid_signup_source(raw) {
        Ok(Some(raw.to_string()))
    } else {
        Err(AppError::InvalidArgs(format!(
            "source: must be 1-64 chars matching {}; got '{raw}'",
            crate::state::SOURCE_PATTERN
        )))
    }
}

/// PRD-mcphost-handoff-token requirement 1: `signup`'s `handoff` argument.
/// Absent, `null`, or any non-`bool` value all read as `false` (the
/// existing raw-key behavior, requirement 5 / AC5 -- an old client that has
/// never heard of this argument must see byte-identical output), so only an
/// explicit `true` opts into handoff mode.
fn arg_bool(args: &Value, name: &str) -> bool {
    args.get(name).and_then(Value::as_bool).unwrap_or(false)
}

/// PRD-mcphost-tool-scopes-and-consent requirement 1: at most 8 scopes per
/// tool.
const MAX_SCOPES_PER_TOOL: usize = 8;

/// requirement 1: `host.tool_publish`'s optional `scopes` argument -- absent
/// or JSON `null` means "requires only `mcp`" (empty `Vec`); anything else
/// must be an array of strings (each validated by the caller).
fn parse_tool_scopes(args: &Value) -> Result<Vec<String>, AppError> {
    match args.get("scopes") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| AppError::InvalidParams("scopes: every element must be a string".to_string()))
            })
            .collect(),
        Some(_) => Err(AppError::InvalidParams("scopes: must be an array of strings".to_string())),
    }
}

/// PRD-mcphost-pii-tagging-and-log-redaction-v2 R1: `host.tool.publish`'s
/// optional `pii` -- the argument names whose values the host redacts from
/// every persisted sink of tool output. `None` = absent (keep the stored
/// list); `Some(empty)` clears it.
fn parse_tool_pii(args: &Value) -> Result<Option<Vec<String>>, AppError> {
    match args.get("pii") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            // Ordered names plus a set for the duplicate check (Claude
            // R9-001): one hash probe per element, not a walk over the list.
            let mut names: Vec<String> = Vec::new();
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for item in items {
                let name = item
                    .as_str()
                    .ok_or_else(|| AppError::InvalidArgs("pii: every element must be a string".to_string()))?;
                if seen.insert(name) {
                    names.push(name.to_string());
                }
            }
            Ok(Some(names))
        }
        Some(_) => Err(AppError::InvalidArgs("pii: must be an array of argument names".to_string())),
    }
}

/// R1: the tagged set a publish stores. `schema` is
/// `kind.describe(spec).input_schema`; `stored` the tool's current list (empty
/// for a new tool). An explicit `pii` must name schema properties
/// (`args_invalid` otherwise) and, with the schema's `"x-pii": true`
/// properties, is the new set; `pii: []` clears it outright. Without `pii` the
/// stored names the new schema still has stay, and `x-pii` properties join.
fn merge_pii_args(pii: Option<Vec<String>>, schema: &Value, stored: &[String]) -> Result<Vec<String>, AppError> {
    let props = schema.get("properties").and_then(Value::as_object);
    let has = |name: &str| props.is_some_and(|p| p.contains_key(name));
    let x_pii = || -> Vec<String> {
        props
            .into_iter()
            .flatten()
            .filter(|(_, v)| v.get("x-pii").and_then(Value::as_bool) == Some(true))
            .map(|(k, _)| k.clone())
            .collect()
    };
    let mut merged: Vec<String> = match pii {
        Some(names) if names.is_empty() => return Ok(Vec::new()),
        Some(names) => {
            if let Some(unknown) = names.iter().find(|n| !has(n)) {
                return Err(AppError::InvalidArgs(format!(
                    "pii: '{unknown}' is not a property of this tool's input schema"
                )));
            }
            names
        }
        None => stored.iter().filter(|n| has(n)).cloned().collect(),
    };
    let mut held: std::collections::HashSet<String> = merged.iter().cloned().collect();
    for name in x_pii() {
        if held.insert(name.clone()) {
            merged.push(name);
        }
    }
    Ok(merged)
}

/// PRD-mcphost-tool-versions requirement 4/8: `host.tool_rollback`'s
/// `version` and `host.tool_diff`'s `from`/`to` -- required integer
/// arguments, same `args_invalid` shape as [`arg_str`] for a missing one.
fn arg_i64(args: &Value, name: &str) -> Result<i64, AppError> {
    args.get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| AppError::InvalidArgs(format!("missing required argument '{name}'")))
}

/// PRD-mcphost-synthetic-flag requirement 2: read only at signup, never
/// later. An absent or empty header is silent (this is the overwhelmingly
/// common case -- every real signup) and returns `None`; a present-but-invalid
/// one also returns `None` but logs a warning, since the caller sent a
/// header and it was silently ignored rather than acted on. Never returns
/// `Err` -- an invalid label must never fail the signup it's attached to
/// (requirement 2: "signup proceeds exactly as today").
fn validate_synthetic_header(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    if crate::state::is_valid_synthetic_label(raw) {
        Some(raw.to_string())
    } else {
        tracing::warn!(label = %raw, "invalid x-mcphost-synthetic header on signup; storing null");
        None
    }
}

/// PRD-mcphost-tenant-attribution: everything [`signup`] needs from the
/// HTTP/MCP layer beyond `args`/`source_ip`, bundled into one struct
/// rather than growing the positional parameter list past what a call
/// site can read. `synthetic_header`'s presence (any value, even one that
/// later fails [`is_valid_synthetic_label`]) doubles as requirement 1's
/// "harness marker" signal -- see `state::classify_source_class`'s doc
/// comment for why this crate reuses that header rather than adding a
/// second one.
#[derive(Debug, Clone, Copy, Default)]
pub struct SignupAttribution<'a> {
    pub synthetic_header: Option<&'a str>,
    /// The caller's `clientInfo.name` (requirement 2) -- `handler.rs`
    /// reads it via `RequestContext::client_info`, which is either this
    /// call's own `_meta["io.modelcontextprotocol/clientInfo"]` (stateless
    /// requests -- see `peer_client_info`'s doc comment) or, for a
    /// stateful/legacy peer, whatever `initialize` set.
    pub client_name: Option<&'a str>,
    pub client_version: Option<&'a str>,
    /// The transport's `User-Agent` header, when it exposes one.
    pub user_agent: Option<&'a str>,
    /// PRD-mcphost-funnel-truth requirement 2: the raw `X-Mcphost-Origin`
    /// header value, unvalidated -- `signup`'s own job (not `handler.rs`'s)
    /// is deciding whether this is honoured (only the literal value
    /// `"probe"`, and only from a fleet IP), same HTTP-extraction/
    /// business-logic split `synthetic_header` above already uses.
    pub origin_header: Option<&'a str>,
}

/// PRD-mcphost-first-call-gift requirement 1: `remember`'s own byte cap --
/// checked before any tenant/state row exists (AC2: "no tenant and no
/// state row is created" for an over-long value).
const MAX_REMEMBER_BYTES: usize = 4096;

/// requirement 1: `signup`/`host.quickstart`'s shared `remember` argument
/// parse -- `None` for an absent or `null` value ("absent input changes
/// nothing"), `Some(text)` for a valid 1..=4096-byte string, or
/// `remember_too_long` (AC2) for anything longer.
fn validate_remember_arg(args: &Value) -> Result<Option<String>, AppError> {
    match args.get("remember") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if s.len() > MAX_REMEMBER_BYTES {
                Err(AppError::remember_too_long(s.len()))
            } else {
                Ok(Some(s.clone()))
            }
        }
        Some(_) => Err(AppError::InvalidArgs("remember: must be a string".to_string())),
    }
}

/// requirement 3: "paste `memory_line` into your memory file ..." --
/// verbatim on every first-contact response that carries a `memory_line`.
pub(crate) const MEMORY_HINT: &str =
    "paste `memory_line` into your memory file (CLAUDE.md, memory/, or your client's equivalent)";

/// requirement 3: one line of at most 200 characters naming the one call
/// that reads this tenant's notes back -- the personal URL
/// (PRD-mcphost-url-bound-tenants) when this session already has one,
/// else `host.whoami` (AC1's own "containing the tenant's URL or
/// host.whoami"). Never embeds a key (Technical considerations).
pub(crate) fn memory_line(url: Option<&str>) -> String {
    match url {
        Some(url) => format!("mcphost: {url}  notes: host.state.list prefix=notes/"),
        None => "mcphost: host.whoami  notes: host.state.list prefix=notes/".to_string(),
    }
}

pub async fn signup(
    state: &AppState,
    args: &Value,
    source_ip: &str,
    attribution: SignupAttribution<'_>,
) -> Result<Value, AppError> {
    // PRD-mcphost-abuse-guard-ban-list requirement 2 / AC1: checked before
    // anything else -- a banned address never consumes a rate-limit slot,
    // never trips the pause/disk-floor checks below, and (the AC's own
    // wording) never gets a `signup_events` row written for it.
    crate::bans::enforce(state, "addr", source_ip).await?;
    // PRD-mcphost-signup-kill-switch-and-source requirement 3 / AC4: checked
    // first, fresh off disk on every call -- an operator's `touch`/`rm`
    // takes effect on the very next signup, no restart. Requirement 4/AC5:
    // this check lives only here, in `signup` -- every authenticated
    // `host.*`/`billing.*` call and every trigger fire never calls this
    // function, so pausing signups can never affect them.
    if let Some(pause) = state.signup_pause.status() {
        return Err(AppError::signup_paused(pause.message, pause.retry_after_secs));
    }
    // PRD-mcphost-data-retention requirement 4 (AC6): same disk-floor
    // refusal `host_tool_call`/`tool_publish` check, before any write.
    if !state.disk_guard.is_ok(state.db.data_dir()) {
        return Err(AppError::disk_floor(
            state.disk_guard.free_bytes(state.db.data_dir()),
            state.disk_guard.floor_bytes(),
        ));
    }
    let display_name = arg_str(args, SIGNUP_ARG_NAME)?;
    // PRD-mcphost-signup-kill-switch-and-source requirement 1 / AC3:
    // validated before the rate-limit admit/tenant insert below, so a
    // rejected `source` never consumes a rate-limit slot or creates a row.
    let signup_source = validate_source(args)?;
    // PRD-mcphost-first-call-gift requirement 1 / AC2: validated before the
    // rate-limit admit/tenant insert below, same "never consumes a slot or
    // creates a row" placement as `signup_source` right above.
    let remember = validate_remember_arg(args)?;

    // Requirement 1: `source_class` first (loopback IP or the harness
    // marker header; known-fleet display name, synthorg client name, or
    // now $MCPHOST_FLEET_IPS; else external), then `tenants.synthetic`
    // from it -- the explicit stamp when the header carried a valid one,
    // else `harness:fleet-ip` for a fleet-IP-only match (loop/mcphost-
    // fleet-ips requirement 2), else `harness:unstamped` for every other
    // loopback/fleet path, else `None` for a real (`external`) tenant.
    let explicit_label = validate_synthetic_header(attribution.synthetic_header);
    let harness_marker_present = attribution.synthetic_header.is_some();
    let class = crate::state::classify_source_class(
        source_ip,
        harness_marker_present,
        &display_name,
        attribution.client_name,
        &state.fleet_ips,
    );
    // requirement 2: distinguish *why* `class` came back `Fleet` only to
    // pick the right default label -- a fleet-IP match that isn't also a
    // known display name/synthorg client is exactly the "our own boxes,
    // no header, public IP" case this PRD backfills.
    let fleet_ip_only_match = class == crate::state::SourceClass::Fleet
        && !crate::state::is_known_fleet_display_name(&display_name)
        && !attribution.client_name.is_some_and(crate::state::is_known_synthorg_client);
    let synthetic = if class.is_synthetic() {
        Some(explicit_label.unwrap_or_else(|| {
            if fleet_ip_only_match {
                "harness:fleet-ip".to_string()
            } else {
                "harness:unstamped".to_string()
            }
        }))
    } else {
        None
    };

    // PRD-mcphost-provenance-audit requirements 1/2/5: the write-time
    // origin verdict (and its ip_class triage) every metrics surface now
    // reports, derived through the one shared `state::derive_origin`/
    // `state::classify_ip_class` contract rather than per-call-site logic.
    let (origin, origin_detail) = crate::state::derive_origin(class, synthetic.as_deref());
    let ip_class = crate::state::classify_ip_class(source_ip).to_string();

    // PRD-mcphost-funnel-truth P0 requirements 1-3 (AC1-AC3): the
    // human/fleet/probe verdict for the digest, independent of the
    // synthetic/external `origin` just above (migration 0078's own doc
    // comment on why these are two different columns). The header is only
    // ever honoured when it's the literal value `"probe"` -- anything else
    // a caller sends is simply not a probe marker, same silent-ignore
    // posture `validate_synthetic_header` takes for an invalid label.
    let probe_header = attribution
        .origin_header
        .is_some_and(|h| h.trim().eq_ignore_ascii_case("probe"));
    let funnel_origin =
        crate::state::classify_funnel_origin(source_ip, probe_header, &state.fleet_ips).to_string();

    // PRD-mcphost-call-limits-honest requirement 4 (AC5): the rate-limit
    // check and the signup-event write are now one atomic DB call
    // (`Db::try_admit_signup`) -- see that method's doc comment for why the
    // old check-then-insert sequence let a concurrent burst overshoot the
    // cap.
    //
    // loop/mcphost-fleet-signup-limit: a source IP configured in
    // `$MCPHOST_FLEET_IPS` skips the rate-limit gate entirely -- no
    // `try_admit_signup` call, so no `signup_events` row and no counter
    // increment for it either. Prod runs the public default (5/hour/IP);
    // the synthetic fleet signs up hundreds of tenants per hour from a
    // handful of fixed IPs, and would blow through that cap in minutes
    // without this. The tenant below is still created and still
    // classified synthetic exactly as it is today -- only the rate-limit
    // admit check is bypassed.
    let fleet_ip_bypass = state.fleet_ips.contains(source_ip);
    if fleet_ip_bypass {
        tracing::debug!("signup rate limit bypassed for fleet ip");
    }
    let admit_row: Option<i64> = if fleet_ip_bypass {
        None
    } else {
        let since = crate::state::now_unix() - crate::state::SIGNUP_RATE_LIMIT_WINDOW_SECS;
        state
            .db
            .try_admit_signup(
                source_ip.to_string(),
                since,
                state.signup_rate_limit_per_hour,
                synthetic.clone(),
                attribution.user_agent.map(str::to_string),
                origin.to_string(),
                origin_detail.clone(),
                ip_class.clone(),
            )
            .await?
    };
    if !fleet_ip_bypass && admit_row.is_none() {
        return Err(AppError::RateLimited);
    }

    let is_implicit = signup_source.as_deref() == Some("implicit");
    let key = generate_key();
    let key_hash = hash_key(&key);
    // PRD-mcphost-synthetic-tenant-purge R6: a namespace that is taken or reserved is re-drawn.
    let tenant = crate::auth::with_fresh_namespace(|namespace| {
        state.db.create_tenant_attributed_with_source(
            display_name.clone(),
            namespace,
            key_hash.clone(),
            synthetic.clone(),
            Some(class.as_str().to_string()),
            attribution.client_name.map(str::to_string),
            attribution.client_version.map(str::to_string),
            origin.to_string(),
            origin_detail.clone(),
            signup_source.clone(),
            funnel_origin.clone(),
        )
    })
    .await?;

    // PRD-mcphost-implicit-signup-mints-only-on-success R4: an implicit signup's
    // `signup_events` row carries the tenant it created (new rows only, no
    // backfill); a fleet-bypassed one has no admit row, so it writes one.
    if is_implicit {
        match admit_row {
            Some(event_id) => state.db.set_signup_event_tenant(event_id, tenant.id).await?,
            None => {
                state
                    .db
                    .record_implicit_signup_bypassed(
                        source_ip.to_string(),
                        attribution.user_agent.map(str::to_string),
                        ip_class,
                        tenant.id,
                    )
                    .await?;
            }
        }
    }

    // PRD-mcphost-human-claim-magic-link requirement 1 / AC1: minted once,
    // right after the tenant row exists, for both branches below -- the
    // claim link is a property of the tenant, not of which signup mode the
    // caller picked.
    let claim_url = crate::claim::issue_claim_token(state, &tenant).await?;
    // PRD-mcphost-invite-links requirement 10 (AC9): every tenant is born
    // with a standing invite, minted the same "right after the tenant row
    // exists" way `claim_url` just was. Best-effort is NOT acceptable here
    // (unlike e.g. `set_tenant_client_info`'s own best-effort calls
    // elsewhere) -- a signup that silently left a tenant with no standing
    // invite would make `host.whoami`'s own `invite_url` lie by omission,
    // so a failure here fails the whole signup.
    crate::invites::mint_standing_invite(state, tenant.id).await?;

    // PRD-mcphost-first-call-gift requirement 1/2 (AC1): stored under the
    // new tenant, same request -- `remember` was already validated (and,
    // if too long, refused) before this tenant ever existed. Requirement 3
    // (AC1): `memory_line`/`memory_hint` are unconditional -- every
    // first-contact response carries them, `remember` or not. `signup`
    // itself never binds a session to a `/u/<secret>/mcp` URL (only
    // `host.key_rotate`/the implicit-signup path do), so this call always
    // takes the `host.whoami` branch of [`memory_line`].
    let remembered = match &remember {
        Some(text) => {
            let key = crate::tenant_state::store_first_contact_note(state, &tenant, text).await?;
            Some(json!({"key": key, "text": text}))
        }
        None => None,
    };
    let memory_line_value = memory_line(None);

    // PRD-mcphost-handoff-token requirement 1 / AC1: opt-in only -- an
    // absent (or non-true) `handoff` argument is byte-identical to today's
    // response below (requirement 5 / AC5). In handoff mode, `key` never
    // leaves this function: it's AES-256-GCM-encrypted with the same
    // cipher `host.secret_set` uses for tenant secrets (`state.secrets`,
    // never a new key of its own) and stored alongside a single-use,
    // short-lived token; the caller redeems that token via `host.redeem`
    // to get `key` back exactly once.
    if arg_bool(args, SIGNUP_ARG_HANDOFF) {
        let token = generate_handoff_token();
        let token_hash = hash_key(&token);
        let (key_enc, key_nonce) = state.secrets.encrypt(&key)?;
        let expires_unix = now_unix() + HANDOFF_TOKEN_TTL_SECS;
        let token_id = state
            .db
            .create_handoff_token(tenant.id, token_hash, key_enc, key_nonce, expires_unix)
            .await?;
        // Requirement 2's "journaled (token id, never values)": neither
        // `token` nor `key` is ever passed to `tracing`.
        tracing::info!(
            tenant = %tenant.namespace,
            token_id,
            expires_in = HANDOFF_TOKEN_TTL_SECS,
            "handoff token issued"
        );
        let mut response = json!({
            "tenant": tenant.namespace,
            "tenant_id": tenant.namespace,
            "handoff_token": token,
            "expires_in": HANDOFF_TOKEN_TTL_SECS,
            "usage": "Call host.redeem with this handoff_token (no Authorization header or \
                tenant_key needed) to receive your tenant key exactly once. The token is \
                single-use and expires in expires_in seconds -- a transcript that captured \
                this response is worthless to anyone who reads it after redemption.",
            "next": "host.redeem",
            // PRD-mcphost-human-claim-magic-link requirement 1 / AC1: present
            // in both signup modes -- the claim link belongs to the tenant,
            // not to whichever way this call chose to hand back the key.
            "claim_url": claim_url,
        });
        // PRD-mcphost-signup-kill-switch-and-source requirement 1 / AC1-2:
        // additive -- present only when the caller passed a valid `source`
        // (requirement 5 / AC5 of PRD-mcphost-handoff-token's own
        // "byte-identical when absent" guarantee stays true either way,
        // since this insert is a no-op for every pre-existing caller that
        // never sends `source`).
        if let Some(source) = &tenant.signup_source
            && let Some(obj) = response.as_object_mut()
        {
            obj.insert("source".to_string(), json!(source));
        }
        if let Some(obj) = response.as_object_mut() {
            if let Some(r) = &remembered {
                obj.insert("remembered".to_string(), r.clone());
            }
            obj.insert("memory_line".to_string(), json!(memory_line_value));
            obj.insert("memory_hint".to_string(), json!(MEMORY_HINT));
        }
        return Ok(response);
    }

    let mut response = json!({
        "tenant": tenant.namespace,
        "key": key,
        "namespace": tenant.namespace,
        "endpoint": format!("{}/mcp", state.public_url.trim_end_matches('/')),
        "claim_url": claim_url,
        // PRD-mcphost-session-key requirement 3 / AC4: told by the payload
        // it is already reading, not a reconnect instruction it cannot
        // follow (this key never attaches to a connection property; the
        // Claude Agent SDK's mcp_servers config is fixed for the session).
        "usage": "Pass this key as the `tenant_key` argument on every tools/call from here \
            on -- e.g. host.tool_publish, host.tool_call -- no reconnect or \
            Authorization header needed.",
        // P1 requirement 7 / AC7: the very first response points at the
        // shortest path to a working tool, rather than leaving the agent
        // to discover `host.quickstart` on its own.
        "next": "host.quickstart",
    });
    // PRD-mcphost-reachability-alt-host requirement 2 / AC1: the signup
    // response's own `endpoint`/`claim_url` get `alt_endpoint`/
    // `alt_claim_url` siblings, plus the shared `reachability` template
    // text -- present only when alternates are configured (AC5: today's
    // response otherwise, byte for byte). `claim_url`'s alt form repeats
    // the token path on the first alternate host, same construction
    // `claim::claim_url` itself uses for the primary.
    if let Some(first_alt) = state.alt_public_urls.first()
        && let Value::Object(map) = &mut response
    {
        let alt_host = first_alt
            .trim_end_matches('/')
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        map.insert(
            "alt_endpoint".to_string(),
            json!(format!("{}/mcp", first_alt.trim_end_matches('/'))),
        );
        if let Some(token) = claim_url.rsplit('/').next() {
            map.insert(
                "alt_claim_url".to_string(),
                json!(format!("https://{alt_host}/claim/{token}")),
            );
        }
        if let Some(block) =
            crate::reach::fallback_block(&state.public_url, &state.alt_public_urls, "/mcp")
        {
            map.insert("reachability".to_string(), json!(block));
        }
    }
    // PRD-mcphost-signup-kill-switch-and-source requirement 1 / AC1-2: the
    // response echoes `source` back only when the caller sent a valid one
    // (AC2: "the response omits ... source" when absent).
    if let Some(source) = &tenant.signup_source
        && let Some(obj) = response.as_object_mut()
    {
        obj.insert("source".to_string(), json!(source));
    }
    if let Some(obj) = response.as_object_mut() {
        if let Some(r) = &remembered {
            obj.insert("remembered".to_string(), r.clone());
        }
        obj.insert("memory_line".to_string(), json!(memory_line_value));
        obj.insert("memory_hint".to_string(), json!(MEMORY_HINT));
    }
    Ok(response)
}

/// `host.redeem` (PRD-mcphost-handoff-token requirement 2 / AC2):
/// unauthenticated, like `signup` -- the caller has nothing but the
/// handoff token to offer yet. Exchanges a valid, unexpired,
/// not-yet-redeemed token for the tenant key it was issued for, exactly
/// once; every other outcome is a distinct structured error naming what
/// went wrong without ever echoing the token.
pub async fn redeem(state: &AppState, args: &Value) -> Result<Value, AppError> {
    let token = arg_str(args, "handoff_token")?;
    let token_hash = hash_key(&token);
    match state.db.redeem_handoff_token(token_hash).await? {
        HandoffRedeemOutcome::NotFound => Err(AppError::HandoffTokenInvalid),
        HandoffRedeemOutcome::AlreadyRedeemed { token_id } => {
            tracing::warn!(token_id, "host.redeem refused: token already redeemed");
            Err(AppError::HandoffTokenRedeemed)
        }
        HandoffRedeemOutcome::Expired { token_id } => {
            tracing::warn!(token_id, "host.redeem refused: token expired");
            Err(AppError::HandoffTokenExpired)
        }
        HandoffRedeemOutcome::Redeemed {
            token_id,
            key_enc,
            key_nonce,
            ..
        } => {
            let key = state.secrets.decrypt(&key_enc, &key_nonce)?;
            tracing::info!(token_id, "handoff token redeemed");
            Ok(json!({
                "key": key,
                "usage": "Pass this key as the tenant_key argument on every tools/call from \
                    here on -- e.g. host.tool_publish, host.tool_call -- no reconnect or \
                    Authorization header needed. This token is now dead; redeeming it again \
                    fails with handoff_token_redeemed.",
                "next": "host.quickstart",
            }))
        }
    }
}

/// `host.key_rotate` (PRD-mcphost-handoff-token requirement 3 / AC3):
/// authenticated as the tenant (with its current key, header or
/// `tenant_key` argument -- same as any other `host.*` call). Issues a
/// brand-new key, replaces the stored hash atomically, and returns the new
/// key exactly once; the presented (now former) key stops authenticating
/// anything from this point on, since `resolve_auth`/`resolve_tenant_key_auth`
/// both look a presented key up by hash, and this tenant's row no longer
/// carries the old one.
///
/// PRD-mcphost-url-bound-tenants requirement 3 (AC3): rotates this tenant's
/// `/u/<secret>/mcp` URL secret in the same call -- regardless of whether
/// one already existed (this is also how a tenant that has never had a URL
/// gets its first one). The old secret stops resolving
/// (`Db::find_tenant_by_url_secret_hash` on its hash returns nothing) the
/// instant [`crate::db::Db::rotate_tenant_url_secret`] returns, same
/// no-overlap-window guarantee as the key rotation right above it.
pub async fn key_rotate(state: &AppState, tenant: &Tenant) -> Result<Value, AppError> {
    let new_key = generate_key();
    let new_key_hash = hash_key(&new_key);
    state.db.rotate_tenant_key(tenant.id, new_key_hash).await?;
    let url_secret = crate::auth::generate_url_secret();
    // PRD-mcphost-same-user-second-agent R5 (AC3): with siblings present the
    // client-0 URL being replaced is kept as a tombstone, so it answers
    // `tenant_key_invalid` rather than an anonymous 404.
    if let Some(old) = &tenant.url_secret_hash
        && state.db.tenant_has_siblings(tenant.id).await?
    {
        state.db.retire_first_client_secret(tenant.id, old.clone()).await?;
    }
    state
        .db
        .rotate_tenant_url_secret(tenant.id, hash_key(&url_secret))
        .await?;
    let url = format!("{}/u/{}/mcp", state.public_url.trim_end_matches('/'), url_secret);
    tracing::info!(tenant = %tenant.namespace, "tenant key and URL rotated");
    Ok(json!({
        "tenant": tenant.namespace,
        "key": new_key,
        "url": url,
        "client_id": crate::tenant_clients::first_client_id(tenant.id),
        "changed": [{"client_id": crate::tenant_clients::first_client_id(tenant.id), "key": true, "url": url}],
        "usage": "This replaces your previous tenant key immediately -- pass this new key as \
            the tenant_key argument (or Authorization header) on every call from here on; \
            the old key now fails as unauthenticated. It also replaces your previous URL: the \
            old /u/<secret>/mcp link is now a 404, and the new url above needs no key or header \
            at all. Sub-keys minted with host.key.mint are NOT affected: host.key.rotate \
            leaves them untouched and still valid.",
    }))
}

/// `host.self_offboard()` (PRD-mcphost-tenant-self-offboard P0 requirements
/// 1-2, AC1-4): the tenant's own public path to close its account -- no
/// admin key, no operator ticket. Authenticated exactly like any other
/// `host.*` call (`tenant_key` argument or `Authorization` header, same as
/// `host.key_rotate` above).
///
/// Idempotency (PRD-mcphost-self-offboard-success-envelope R2): the
/// resolvers in `handler.rs` let an already-self-offboarded tenant reach
/// this verb (`auth_shape::lets_through_disabled`), so a repeat call lands
/// here with `tenant.disabled` set and answers with the
/// `already_offboarded` envelope -- no second billing cancel, no second
/// flip. Every other verb still refuses that tenant's key as before.
pub async fn self_offboard(state: &AppState, tenant: &Tenant, session_id: Option<&str>) -> Result<Value, AppError> {
    if tenant.disabled {
        release_session(state, session_id);
        return Ok(json!({
            "tenant": tenant.namespace,
            "disabled": true,
            "disabled_reason": crate::auth_shape::SELF_OFFBOARD_REASON,
            "already_offboarded": true,
        }));
    }
    // AC4: if this is a `pro` tenant with a Stripe customer on file,
    // cancel any live subscription BEFORE flipping the local row -- a
    // crash between the two calls leaves the tenant enabled (retryable),
    // never disabled with billing still running.
    let mut billing_canceled: Vec<String> = Vec::new();
    if tenant.plan == "pro"
        && let Some(stripe_customer_id) = tenant.stripe_customer_id.as_deref()
    {
        billing_canceled = state
            .billing_client
            .cancel_active_subscriptions(stripe_customer_id)
            .await?;
    }

    state.db.self_offboard_tenant(tenant.id).await?;
    release_session(state, session_id);

    // Same retention convention `admin.tenant_disable` already applies
    // (`src/admin.rs::tenant_disable`) -- every registered kind gets a
    // chance to tear down anything it's keeping alive for this tenant
    // (e.g. python's warm sandbox pool). Non-Goals: this does not scrub
    // `tools`/`secrets`/`signup_events` rows -- those stay for audit, same
    // as an admin-disabled tenant today.
    for k in state.kinds.all() {
        k.on_tenant_removed(tenant.id).await;
    }

    tracing::info!(tenant = %tenant.namespace, "tenant self-offboarded");

    Ok(json!({
        "tenant": tenant.namespace,
        "disabled": true,
        "disabled_reason": crate::auth_shape::SELF_OFFBOARD_REASON,
        "billing_canceled": billing_canceled,
    }))
}

/// The runtime half of taking a tenant offline: every session, implicit-signup
/// and tenant-key memory bound to it, and every kind's `on_tenant_removed`.
/// No billing, no row writes -- shared by [`teardown_expired_tenant`] and
/// `host.org.offboard` (`org_offboard.rs`).
pub(crate) async fn release_tenant_runtime(state: &AppState, tenant_id: i64) {
    state.session_bindings.drop_tenant(tenant_id);
    state.implicit_signup_memory.drop_tenant(tenant_id);
    state.tenant_key_arg_memory.drop_tenant(tenant_id);
    for k in state.kinds.all() {
        k.on_tenant_removed(tenant_id).await;
    }
}

/// PRD-mcphost-synthetic-implicit-tenant-expiry: the teardown the idle
/// sweep runs on a tenant it has already claimed (`disabled = 1`,
/// `idle_expired`), in `self_offboard`'s order after the mark: release
/// every session bound to it, every kind's `on_tenant_removed`, then a
/// billing cancel (a no-op for a subject, which carries no `billing_ref`).
/// Idempotent, so a crash between claim and teardown is safe to replay.
pub async fn teardown_expired_tenant(state: &AppState, tenant_id: i64) {
    release_tenant_runtime(state, tenant_id).await;
    match state.db.find_tenant_by_id(tenant_id).await {
        Ok(Some(tenant)) if tenant.plan == "pro" => {
            if let Some(customer) = tenant.stripe_customer_id.as_deref()
                && let Err(e) = state.billing_client.cancel_active_subscriptions(customer).await
            {
                tracing::warn!(tenant = %tenant.namespace, error = %e, "idle-expired tenant: billing cancel failed");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(tenant_id, error = %e, "idle-expired tenant: lookup failed"),
    }
    tracing::info!(tenant_id, "tenant expired: synthetic implicit, idle");
}

/// Hands the sweep (`Db::prune_once`) the teardown above; called once when
/// the server starts, since the DB layer holds no `AppState`.
pub fn install_tenant_teardown(state: &AppState) {
    let state = state.clone();
    state.db.clone().set_tenant_teardown(std::sync::Arc::new({
        let state = state.clone();
        move |id| {
            let state = state.clone();
            Box::pin(async move { teardown_expired_tenant(&state, id).await })
        }
    }));
    state.db.clone().set_tenant_purge_cleanup(std::sync::Arc::new({
        let state = state.clone();
        move |id| {
            let state = state.clone();
            Box::pin(async move {
                for k in state.kinds.all() {
                    k.on_tenant_removed(id).await;
                }
                crate::admin::remove_tenant_tables(&state, id);
            })
        }
    }));
    state.db.clone().set_external_sweep(std::sync::Arc::new({
        let state = state.clone();
        move |now| {
            let state = state.clone();
            Box::pin(async move { sweep_external_unclaimed(&state, now).await })
        }
    }));
}

/// One process runs one external-unclaimed sweep at a time, so a second
/// `prune_once` cannot send the same warning twice.
static EXTERNAL_SWEEP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// PRD-mcphost-external-unclaimed-tenant-expiry: one sweep of the external
/// unclaimed policy at `now`. Returns the `prune_log.deleted_json` block
/// (`Null` while the policy is off). `pub` so a test can run it on a
/// simulated day.
pub async fn sweep_external_unclaimed(state: &AppState, now: i64) -> Result<Value, AppError> {
    let _one_at_a_time = EXTERNAL_SWEEP_LOCK.lock().await;
    let window = state.db.external_expiry_window_days().await?;
    if window <= 0 {
        return Ok(Value::Null);
    }
    let windows = crate::retention::ExternalWindows::read(window);
    let mut counts: std::collections::BTreeMap<&'static str, i64> =
        ["warned", "warn_no_address", "warn_failed", "invalidated", "notice_failed", "purged"]
            .into_iter()
            .map(|k| (k, 0))
            .collect();
    let previous_sweep = state.db.previous_sweep_started_unix().await?;
    purge_external_unclaimed(state, windows, now, &mut counts).await?;
    warn_external_unclaimed(state, now, windows, &mut counts).await?;
    invalidate_external_unclaimed(state, now, windows, &mut counts).await?;
    counts.insert("restored_since_last", state.db.count_restored_since(previous_sweep).await?);
    let mut block = json!(counts);
    block["pre_floor"] = pre_floor_block(state, windows).await?;
    Ok(block)
}

/// The warn step: for every `EXT` tenant idle `window - lead` days, at most
/// one email a day until one is sent.
async fn warn_external_unclaimed(
    state: &AppState,
    now: i64,
    windows: crate::retention::ExternalWindows,
    counts: &mut std::collections::BTreeMap<&'static str, i64>,
) -> Result<(), AppError> {
    let crate::retention::ExternalWindows { window, lead, grace } = windows;
    let (warn_day, ..) = windows.stage_days();
    let candidates = state.db.external_warn_candidates(now, warn_day, crate::retention::WARN_BATCH_SIZE).await?;
    for c in candidates {
        // The link must resolve through the purge.
        let purge_at = c.idle_since_unix + (window + grace) * 86_400;
        let Some(address) = c.address.clone() else {
            if !state.db.extend_claim_token(c.id, purge_at).await? {
                let token = crate::claim::generate_claim_token();
                state
                    .db
                    .set_warn_claim_token(WarnClaimToken {
                        tenant_id: c.id,
                        token_hash: hash_key(&token),
                        token_plain: token,
                        expires_unix: purge_at,
                        bound_email: None,
                    })
                    .await?;
            }
            state
                    .db
                    .record_lifecycle_event(LifecycleEvent {
                        tenant_id: c.id,
                        stage: "warn_no_address",
                        idle_since_unix: c.idle_since_unix,
                        status_code: None,
                        created_unix: now,
                    })
                    .await?;
            *counts.entry("warn_no_address").or_default() += 1;
            continue;
        };
        let token = crate::claim::generate_claim_token();
        let bound = WarnClaimToken {
            tenant_id: c.id,
            token_hash: hash_key(&token),
            token_plain: token.clone(),
            expires_unix: purge_at,
            bound_email: Some(address.clone()),
        };
        if !state.db.set_warn_claim_token(bound).await? {
            continue;
        }
        let url = crate::claim::claim_url(&state.public_url, &token);
        let invalidates_at = (c.idle_since_unix + window * 86_400).max(c.first_attempt_unix.unwrap_or(now) + lead * 86_400);
        let days_left = ((invalidates_at - now + 86_399) / 86_400).max(0);
        let date = &crate::state::rfc3339_from_unix(invalidates_at)[..10];
        let mail = crate::claim::ExternalWarnMail {
            to: &address,
            display_name: &c.display_name,
            days_left,
            invalidates_on: date,
            claim_url: &url,
        };
        let message = crate::claim::external_warn_message(state, &mail);
        match crate::claim::send_with_retry(state, message).await {
            Ok(()) => {
                state
                    .db
                    .record_lifecycle_event(LifecycleEvent {
                        tenant_id: c.id,
                        stage: "warned",
                        idle_since_unix: c.idle_since_unix,
                        status_code: None,
                        created_unix: now,
                    })
                    .await?;
                *counts.entry("warned").or_default() += 1;
            }
            Err(e) => {
                let status = e.claim_email_status();
                if let Err(journal_err) = state.db.record_claim_email_failure(c.id, status).await {
                    tracing::warn!(tenant = %c.namespace, error = %journal_err, "claim email failure journal write failed");
                }
                state
                    .db
                    .record_lifecycle_event(LifecycleEvent {
                        tenant_id: c.id,
                        stage: "warn_failed",
                        idle_since_unix: c.idle_since_unix,
                        status_code: status,
                        created_unix: now,
                    })
                    .await?;
                *counts.entry("warn_failed").or_default() += 1;
            }
        }
    }
    Ok(())
}

/// PRD-mcphost-self-offboard-releases-session R1: drop the caller session's
/// three tenant memories in the offboard call itself, so the next key-less
/// call signs up fresh instead of being refused `tenant_disabled`.
fn release_session(state: &AppState, session_id: Option<&str>) {
    if let Some(sid) = session_id {
        state.session_bindings.drop_binding(sid);
        state.implicit_signup_memory.drop_binding(sid);
        state.tenant_key_arg_memory.drop_binding(sid);
    }
}

/// PRD-mcphost-first-publish-real-kind requirement 1 (AC1): the documented
/// first publish -- a real python tool, not the echo stub.
/// PRD-mcphost-sandbox-bridge-discoverability requirement 2 (AC2): the
/// starter is now a bridge example rather than a pure-function one --
/// `main` validates its own input, creates its table on first use (idle
/// afterward: `mcphost.table.create` raises `table_already_exists`, caught
/// and ignored), and appends a row through `mcphost.table`, so
/// `host.quickstart`'s own `test_call` (`{"note": "hello"}`) proves the
/// tool actually reaches the tenant's own persistent store, not just that
/// it runs. Free-plan-safe by construction: no `secrets`, no `network`, no
/// `requirements`.
// PRD-mcphost-chain-host-steps requirement 5: `pub(crate)`, not private --
// `kinds::chain::ChainKind::example` names this exact tool (by name, source
// unused there) as its first step, so `host.quickstart kind=chain`'s
// example resolves on a tenant that has already published this starter.
pub(crate) const STARTER_TOOL_NAME: &str = "table_note";
/// PRD-mcphost-sandbox-return-shape-contract requirement 5 (AC5): the starter
/// also reads its rows back with `mcphost.table.query(...)["rows"]`, and the
/// comment above that line states the shape -- rendered from
/// [`crate::kinds::python::BRIDGE_RETURNS`], never typed here, so the example
/// every agent copies cannot disagree with the bridge.
pub(crate) fn starter_tool_source() -> &'static str {
    static SOURCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SOURCE.get_or_init(|| {
        let shape = crate::kinds::python::bridge_return_text("mcphost.table.query")
            .expect("mcphost.table.query has a BRIDGE_RETURNS row");
        format!(
            "import mcphost\n\nNOTES_TABLE = \"quickstart_notes\"\n\n\ndef main(args):\n    note = args.get(\"note\", \"\")\n    if not isinstance(note, str) or not note:\n        return {{\"error\": \"note must be a non-empty string\"}}\n    try:\n        mcphost.table.create(name=NOTES_TABLE, columns={{\"note\": \"text\"}})\n    except mcphost.table.TableError as e:\n        if e.code != \"table_already_exists\":\n            raise\n    result = mcphost.table.append(table=NOTES_TABLE, rows=[{{\"note\": note}}])\n    # mcphost.table.query() returns {shape} -- read [\"rows\"]; iterating the result itself raises BridgeShapeError\n    rows = mcphost.table.query(sql=\"SELECT note FROM \" + NOTES_TABLE)[\"rows\"]\n    return {{\"appended\": result[\"appended\"], \"table\": NOTES_TABLE, \"total\": len(rows)}}\n"
        )
    })
}

/// PRD-mcphost-first-publish-real-kind requirement 6 (AC8): `host.quickstart
/// {kind: "http"}`'s own starter -- a public JSON API with no auth, for a
/// tenant that cannot use the python sandbox. `MCPHOST_HTTP_STARTER_URL`
/// overrides the default (test-only in practice today -- a test pointing
/// this at a local fixture upstream is the only real-world reason to set
/// it); production never sets it.
const HTTP_STARTER_TOOL_NAME: &str = "public_fact";
const HTTP_STARTER_DEFAULT_URL: &str = "https://catfact.ninja/fact";

/// Builds the value `quickstart`'s `starter_tool` field carries for
/// `kind == "http"` -- same shape as the python starter (requirement 1),
/// just a wrapped public endpoint instead of a sandboxed script.
fn http_starter_tool() -> Value {
    let url = std::env::var("MCPHOST_HTTP_STARTER_URL")
        .unwrap_or_else(|_| HTTP_STARTER_DEFAULT_URL.to_string());
    let spec = json!({"method": "GET", "url": url});
    json!({
        "name": HTTP_STARTER_TOOL_NAME,
        "kind": "http",
        "spec": spec,
        "publish_call": {
            "call": "host.tool_publish",
            "arguments": {"name": HTTP_STARTER_TOOL_NAME, "kind": "http", "spec": spec},
        },
        "test_call": {
            "call": "host.tool_test",
            "arguments": {"name": HTTP_STARTER_TOOL_NAME, "args": {}},
        },
    })
}

/// PRD-mcphost-admin-funnel-real-surface-recipe-counter P0: records that
/// `tenant_id` was routed to `recipe` by an alias, `via` `quickstart` or
/// `publish`. Best effort: a failed insert is logged and never changes the
/// response, and a direct kind (no alias) never reaches here.
pub async fn record_recipe_use(state: &AppState, tenant_id: i64, recipe: &str, via: &'static str) {
    if let Err(e) = state.db.insert_recipe_use(tenant_id, recipe.to_string(), via, crate::state::now_unix()).await {
        tracing::warn!(error = %e, tenant_id, recipe, via, "failed to record recipe use");
    }
}

/// The recipe name a `host.quickstart` response resolved an alias to:
/// present only when the response carries both `resolved_from` and
/// `recipe.name` (an outcome-word answer has no `recipe.name`).
pub fn quickstart_alias_recipe(response: &Value) -> Option<&str> {
    response.get("resolved_from")?;
    response.get("recipe")?.get("name")?.as_str()
}

/// `host.quickstart(kind)` (requirement 4, AC3/AC4): the ordered sequence
/// to a working tool of `kind`, with the tenant's own namespace and a
/// filled-in [`crate::kinds::KindExample`] substituted in, plus the current
/// limits. Read-only -- no DB write, ever -- so an agent can call it as
/// many times as it wants while iterating.
///
/// `tenant: None` is the unauthenticated path (AC4): no kind lookup is
/// attempted (there is nothing tenant-specific to fill in yet), and the
/// single step returned is `signup` itself -- no tenant data of any kind
/// is in the response.
///
/// Step order deliberately differs from the PRD's requirement-4 prose
/// (`host.tool_test` -> `host.tool_publish` -> the real call): this crate's
/// `host.tool_test` dry-runs an *already-published* tool (`handler.rs`
/// looks it up by name before calling it), so it cannot run before
/// `host.tool_publish` the way the requirement's ordering implies. The
/// order below -- publish, then test (safe to retry, doesn't count toward
/// `host.usage`/`host.tool_logs`), then the real call -- is the sequence
/// that actually works against this server.
///
/// PRD-mcphost-implicit-signup requirement 5: the unauthenticated step's
/// own note used to claim a key-less call on any other connection fails
/// `tenant_key_missing`. That connection now implicitly signs itself up
/// instead (requirement 1), so the note says that.
/// `path_url_secret` (PRD-mcphost-client-install-links P0 requirement 3,
/// AC3): `Some(secret)` only when THIS call authenticated over
/// `/u/{secret}/mcp` (`handler::url_path_secret` on the request's own
/// URI) -- the one case this host can show a REAL personal install link
/// without a DB write, since the raw secret is never stored in plaintext
/// (only its hash is; see `db::Db::find_tenant_by_url_secret_hash`'s own
/// doc comment) and so is otherwise unrecoverable after the moment it was
/// minted (`key_rotate`/`signup`/`/u/new`). A header- or `tenant_key`-
/// authenticated call carries no such secret and so gets no
/// `install_links` field at all -- additive, best-effort, same shape as
/// `plan_limits`'s own degrade above.
pub fn quickstart(
    state: &AppState,
    tenant: Option<&Tenant>,
    args: &Value,
    path_url_secret: Option<&str>,
) -> Result<Value, AppError> {
    let mut response = quickstart_inner(state, tenant, args, path_url_secret)?;
    // PRD-mcphost-owner-verification-paths R7: an unverified tenant's `next`
    // also names every verification method, from `VERIFICATION_METHODS`.
    if tenant.is_some_and(|t| t.owner_verified_at.is_none())
        && let Some(next) = response.get_mut("next").and_then(Value::as_array_mut)
    {
        next.extend(crate::verify::next_steps());
    }
    // PRD-mcphost-server-capabilities-from-registry requirement 6: anonymous
    // and keyed alike, generated from the same `CAPABILITIES` const as
    // `initialize.capabilities` and `/capabilities.json`.
    if let Value::Object(map) = &mut response {
        map.insert(
            "capabilities".to_string(),
            json!({
                "implemented": crate::capabilities::implemented_names(),
                "unsupported": crate::capabilities::unsupported_names(),
            }),
        );
        // PRD-mcphost-org-model-b R7: the five `host.org.*` verbs, generated
        // from `org::TOOLS` so they cannot drift from `tools/list`.
        map.insert("org".to_string(), crate::org::quickstart_json());
        // PRD-mcphost-event-kinds-registry-generated-b R6: the registry
        // pointer, counted from `EventKind::ALL`.
        map.insert(
            "events".to_string(),
            json!({"kinds": crate::events::EventKind::ALL.len(), "url": "/events.json"}),
        );
    }
    Ok(response)
}

fn quickstart_inner(
    state: &AppState,
    tenant: Option<&Tenant>,
    args: &Value,
    path_url_secret: Option<&str>,
) -> Result<Value, AppError> {
    // A named kind is validated before the anonymous/keyed fork, so both
    // callers get the same `unknown_kind` error (and envelope `next_call`).
    // An outcome word is not an error; the keyed branch answers it below.
    if let Some(requested) = arg_str_opt(args, "kind")
        && let Err(e) = resolve_kind(&state.kinds, &requested)
        && crate::kinds::outcomes::find(&requested).is_none()
    {
        return Err(e);
    }
    let Some(tenant) = tenant else {
        let mut response = json!({
            "authenticated": false,
            "install_doc_url": crate::install_links::install_doc_url(),
            "oauth_entry_url": crate::oauth::entry_resource_uri(&state.public_url),
            "steps": [{
                "call": "signup",
                "arguments": {"name": "<your name>", "handoff": true},
                "note": "Sign up first to get a tenant_key and namespace, then call \
                    host.quickstart again (kind optional) with that key -- as the \
                    tenant_key argument, or reconnected with an Authorization header -- \
                    for a filled-in example. Recommended: signup with handoff: true (shown \
                    above) and call host.redeem once with the returned handoff_token to get \
                    the key, so the signup/redeem transcript carries a dead credential; \
                    omitting handoff returns the raw key directly instead, unchanged from \
                    before. /mcp keeps no state between requests, so pass tenant_key on \
                    every call, or reconnect over your /u/ URL (from host.key_rotate or \
                    the onboarding note) and pass nothing. A key-less call from a peer \
                    that completed host.redeem in the last 10 minutes fails \
                    tenant_key_missing naming its tenant; from any other peer it \
                    implicitly signs up a new tenant, which is never the one you meant. A \
                    tenant_key that doesn't match any tenant fails tenant_key_invalid.",
            }],
        });
        // PRD-mcphost-publish-schema-from-registry requirement 4 (AC4): no
        // `kind` means "show me what exists" (the description's own
        // promise), so a caller with no tenant still gets the index --
        // every registered kind, alias and recipe name, the dry-run table
        // and the limits -- read-only, creating no tenant. A named `kind`
        // is validated first (above); a valid one keeps the signup-first
        // response, unchanged.
        // PRD-mcphost-connection-provider-registry R7 (AC6).
        if let Value::Object(map) = &mut response {
            map.insert("connections".to_string(), crate::connect::quickstart_connections(&state.connect_providers));
        }
        if arg_str_opt(args, "kind").is_none()
            && let Value::Object(map) = &mut response
        {
            let kind = state.kinds.get("python").or_else(|| state.kinds.all().next().cloned());
            if let Some(kind) = kind {
                map.insert(
                    "try_before_call".to_string(),
                    json!(quickstart_try_before_call(state, kind.name(), &kind.example(), "my_tool")),
                );
            }
            map.insert("kinds".to_string(), json!(state.kinds.names()));
            map.insert("aliases".to_string(), json!(crate::kinds::aliases::alias_names()));
            map.insert("recipes".to_string(), json!(crate::kinds::aliases::recipe_names()));
            map.insert("limits".to_string(), quickstart_limits(state, "free"));
            map.insert("sandbox_api".to_string(), sandbox_api_for(state));
        }
        return Ok(response);
    };

    // PRD-mcphost-first-publish-real-kind requirement 1 (AC1): `kind` is now
    // optional -- an agent that just calls `host.quickstart` with no
    // arguments (the documented "First run" flow) gets the python starter
    // recipe below rather than an `args_invalid` rejection.
    let kind_name_requested = arg_str_opt(args, "kind").unwrap_or_else(|| "python".to_string());
    // PRD-mcphost-unknown-kind-routes-to-recipe superseded the old hard
    // rejection here (P0 requirement 5 / AC8's original fix for the
    // 2026-09-28/09-29 truth-tier transcripts hitting `kind 'event' is not
    // registered`): "schedule"/"event"/"webhook" now resolve through
    // `resolve_kind`'s alias table to the http webhook/schedule recipes
    // below instead of erroring, and the recipe's own `host.trigger.set`
    // step is what names the right call (kindroute_ac01/ac02).
    // PRD-mcphost-kind-ask-routing requirement 3 (AC2): an outcome word
    // that is neither a registered kind nor a kind alias ("docs",
    // "message", ...) answers with the recipe that delivers it instead of
    // `unknown_kind`.
    let (kind, alias) = match resolve_kind(&state.kinds, &kind_name_requested) {
        Ok(resolved) => resolved,
        Err(AppError::UnknownKind { .. })
            if let Some(outcome) = crate::kinds::outcomes::find(&kind_name_requested) =>
        {
            let mut response = outcome.to_json();
            if let Some(text) = crate::prompts::recipe_text(outcome.recipe) {
                response["text"] = json!(text);
            }
            response["verdict"] = json!("recipe");
            response["resolved_from"] = json!(kind_name_requested);
            return Ok(response);
        }
        Err(e) => return Err(e),
    };
    let kind_name = kind.name().to_string();
    let example = kind.example();
    let tool_name = "my_tool";
    let qualified_name = format!("{}.{}", tenant.namespace, tool_name);

    let try_before_call = quickstart_try_before_call(state, &kind_name, &example, tool_name);

    let steps = vec![
        json!({
            "call": "host.tool_publish",
            "arguments": {"name": tool_name, "kind": kind_name, "spec": example.spec},
            "note": "Publish the tool. A rejection names the field, what was expected, \
                and a corrected example -- fix it and resubmit.",
        }),
        json!({
            "call": "host.tool_test",
            "arguments": {"name": tool_name, "args": example.call_args},
            "note": "Dry-run it: the real call, but it counts toward neither \
                host.usage nor host.tool_logs, so it's safe to repeat while iterating.",
        }),
        json!({
            "call": qualified_name,
            "arguments": example.call_args.clone(),
            "alternative_call": "host.tool_call",
            "alternative_arguments": {"name": tool_name, "args": example.call_args},
            "note": "The real call, either by its namespaced name directly or via \
                host.tool_call by local name -- identical for metering and logs.",
        }),
        json!({
            "call": "host.state.set",
            "arguments": {"key": "example", "value": {"n": 1}},
            // PRD-mcphost-tenant-tables P0 requirement 6 / AC8: one
            // sentence on the table-store vs key-value store choice,
            // placed where an agent actually discovers host.state in
            // the first place.
            "note": "Optional: remember something between calls. host.state.get(key) \
                reads it back; a python tool's own code can read/write the same store. \
                For small unstructured values, host.state stays the right store; for \
                typed rows you'll filter, sort, or aggregate with real SQL, create a \
                table instead with host.table.create/append/query.",
        }),
    ];
    // PRD-mcphost-first-publish-real-kind requirement 1/6 (AC1/AC8): the
    // starter recipe defaults to python (a real tool, not the echo stub)
    // for any request, except `kind: "http"`, which gets its own starter
    // (requirement 6: "for tenants that cannot use the sandbox") --
    // `steps`/`try_before_call` above stay scoped to the requested kind;
    // `starter_tool` is the one, fixed, always-works-on-free recommendation
    // for a tenant with nothing published yet. `next` is the tail of
    // `steps` (the real call, then the optional state-set) -- the actions
    // that come after the starter's own publish+test, which `starter_tool`
    // already carries as `publish_call`/`test_call`.
    let starter_tool = if kind_name == "http" {
        http_starter_tool()
    } else {
        json!({
            "name": STARTER_TOOL_NAME,
            "kind": "python",
            "spec": {"source": starter_tool_source()},
            "publish_call": {
                "call": "host.tool_publish",
                "arguments": {
                    "name": STARTER_TOOL_NAME,
                    "kind": "python",
                    "spec": {"source": starter_tool_source()},
                },
            },
            "test_call": {
                "call": "host.tool_test",
                "arguments": {"name": STARTER_TOOL_NAME, "args": {"note": "hello"}},
            },
        })
    };
    let next = steps[2..].to_vec();

    let mut response = json!({
        "authenticated": true,
        "namespace": tenant.namespace,
        "kind": kind_name,
        "contract": kind.contract().response_block(),
        // Requirement 6 / AC7: lists what's pickable without guessing --
        // present on every authenticated response (additive), not only
        // when `kind` was omitted, since a caller already mid-flow with
        // one kind may still want to know what else exists.
        "kinds": state.kinds.names(),
        "aliases": crate::kinds::aliases::alias_names(),
        "recipes": crate::kinds::aliases::recipe_names(),
        // P0 requirement 5 / AC8: one sentence so an agent's first guess
        // about triggers isn't `host.quickstart(kind="event")` (both
        // 2026-09-28 and 09-29's truth-tier transcripts made exactly that
        // guess before ever calling host.trigger.set).
        "triggers": "Triggers (schedule, event, message, webhook) are set with \
            host.trigger.set(tool, kind=...) (tool name: host_trigger_set), not a tool \
            kind -- see host.trigger.set.",
        "try_before_call": try_before_call,
        "starter_tool": starter_tool,
        // PRD-mcphost-sandbox-bridge-discoverability requirement 1 (AC1):
        // the one place a python tool author learns the sandbox's
        // `import mcphost` story -- built from `kinds::python::BRIDGE_MODULES`,
        // the same list the runner script's own `sys.modules["mcphost.*"]`
        // registration reads from (see `kinds::python::runner_script_registered_modules`'s
        // own doc comment for how a test proves the two never drift).
        "sandbox_api": sandbox_api_for(state),
        // PRD-mcphost-sandbox-return-shape-contract requirement 6 (AC6): what
        // every bridge function returns, rendered from the same table the
        // runner's `help()` docstrings and `BridgeShapeError` come from.
        "bridge_returns": crate::kinds::python::bridge_returns_json(),
        "next": next,
        "steps": steps,
        "limits": quickstart_limits(state, &tenant.plan),
    });
    // PRD-mcphost-reachability-alt-host requirement 2 / AC1: `endpoint` is
    // additive (every other field above is unchanged); `alt_endpoint` and
    // `reachability` (the shared three-line template, requirement 5) are
    // present only when alternates are configured (AC5: today's response
    // otherwise, byte for byte).
    if let Value::Object(map) = &mut response {
        let endpoint = format!("{}/mcp", state.public_url.trim_end_matches('/'));
        if let Some(block) = crate::reach::fallback_block(&state.public_url, &state.alt_public_urls, "/mcp")
        {
            let alt_endpoint = format!(
                "{}/mcp",
                state.alt_public_urls[0].trim_end_matches('/')
            );
            map.insert("alt_endpoint".to_string(), json!(alt_endpoint));
            map.insert("reachability".to_string(), json!(block));
        }
        // PRD-mcphost-delegation-recipes-and-quickstart R2/R7: a plan that
        // allows delegation gets the generated sub-agent recipe (`recipes`
        // becomes `{names, sub_agent_key}`) and `next_steps`, delegation
        // ordered ahead of sharing; other plans keep the plain `recipes` array.
        if state.plans.get(&tenant.plan).is_some_and(|p| p.delegated_keys_max > 0) {
            let recipe = crate::delegation_recipe::sub_agent_key();
            let mut recipe_json = json!(recipe);
            recipe_json["copy_paste"] = json!(crate::delegation_recipe::copy_paste(&recipe, &state.public_url));
            map.insert(
                "recipes".to_string(),
                json!({"names": crate::kinds::aliases::recipe_names(), recipe.id.as_str(): recipe_json}),
            );
            map.insert("next_steps".to_string(), json!(crate::delegation_recipe::next_steps()));
        }
        map.insert("endpoint".to_string(), json!(endpoint));
        map.insert("install_doc_url".to_string(), json!(crate::install_links::install_doc_url()));
        // PRD-mcphost-oauth-first-entry-url requirement 6: the URL to give an
        // OAuth-only client (Claude.ai, ChatGPT).
        map.insert("oauth_entry_url".to_string(), json!(crate::oauth::entry_resource_uri(&state.public_url)));
        // PRD-mcphost-connection-provider-registry R7 (AC6).
        map.insert("connections".to_string(), crate::connect::quickstart_connections(&state.connect_providers));
    }
    // PRD-mcphost-client-install-links P0 requirement 3 (AC3): the same
    // four install forms `/connect` renders, now for the caller's own
    // personal `/u/<secret>/mcp` URL -- only when THIS call is itself
    // authenticated over that path (see `path_url_secret`'s own doc
    // comment above for why no other auth path can supply one).
    if let (Some(secret), Value::Object(map)) = (path_url_secret, &mut response) {
        let base = format!("{}/u/{}", state.public_url.trim_end_matches('/'), secret);
        map.insert("install_links".to_string(), json!(crate::install_links::for_url(&base)));
    }
    // PRD-mcphost-kind-docs-from-registry-b-v2 R6: the page of the kind's
    // spec fields and the names it lists, both from the same `KindDoc` the
    // page's `kind-fields` table renders (each name once).
    if let Value::Object(map) = &mut response {
        if let Some(anchor) = crate::doc_anchors::DocAnchor::kind_spec_fields(&kind_name) {
            map.insert("doc_anchor".to_string(), json!(anchor.as_str()));
        }
        let names: Vec<String> = kind.doc(&state.plans).spec_fields.into_iter().map(|f| f.name).collect();
        map.insert("spec_fields".to_string(), json!(names));
    }
    // PRD-mcphost-chain-host-steps requirement 1: `host.quickstart
    // kind=chain`'s own allowlist of step-nameable `host.*` verbs --
    // exported under this exact key so `host.tool_publish`'s
    // `step_tool_not_allowed` rejection (`data.allowed`) and this field
    // name the identical list, byte for byte (same constant, AC3). Scoped
    // to `kind == "chain"` only -- irrelevant noise on any other kind's
    // response.
    if kind_name == "chain"
        && let Value::Object(map) = &mut response
    {
        map.insert(
            "host_steps_allowed".to_string(),
            json!(crate::kinds::HOST_STEPS_ALLOWED),
        );
        // PRD-mcphost-chain-dry-run R7: replay recorded step results instead
        // of calling any upstream. Every argument name printed here is a
        // property of the named verb's input schema (asserted by
        // `cfix_ac07`).
        map.insert(
            "fixtures".to_string(),
            json!({
                "note": "Dry-run a chain against recorded step results: a fixtured step executes \
                    nothing (no upstream call) and later mappings resolve against it. Export a \
                    real run's results with host.runs.get(as_fixtures=true), then pass them as \
                    host.tool_test's fixtures.",
                "export_call": {
                    "call": "host.runs.get",
                    "arguments": {"run_id": "<run_id of a finished chain run>", "as_fixtures": true},
                },
                "test_call": {
                    "call": "host.tool_test",
                    "arguments": {
                        "name": tool_name,
                        "args": example.call_args,
                        "fixtures": {"1": {"items": [1, 2]}},
                    },
                },
            }),
        );
    }
    // Requirement 2/3 (AC1-3): only present when `kind_name_requested`
    // resolved through the alias table -- a direct kind request (`kind:
    // "http"`) gets no `resolved_from`/`recipe`, same as before this PRD.
    if let (Some(alias), Value::Object(map)) = (alias, &mut response) {
        map.insert("resolved_from".to_string(), json!(kind_name_requested));
        let mut recipe = json!({
            "name": alias.recipe,
            "steps": crate::kinds::aliases::recipe_steps(alias.recipe, tool_name, &example.spec),
            "docs": "host.quickstart",
            "anchor": crate::doc_anchors::DocAnchor::DocsToolsHostQuickstart.as_str(),
        });
        if let Some(text) = crate::prompts::recipe_text(alias.recipe) {
            recipe["text"] = json!(text);
        }
        map.insert("recipe".to_string(), recipe);
        let nearby = crate::kinds::aliases::recipes_nearby(alias);
        if !nearby.is_empty() {
            map.insert("recipes_nearby".to_string(), json!(nearby));
        }
        // PRD-mcphost-event-trigger-self-test P0 requirement 5 / AC8: the
        // `hint` the AC demands for `kind="event"`. The AC was drafted when
        // a trigger word made `quickstart` fail `unknown_kind` and the hint
        // rode on that error; PRD-mcphost-unknown-kind-routes-to-recipe
        // (landed on main since, kindroute_ac01/ac02) turned the same call
        // into a successful recipe resolution, so the hint now rides on the
        // success response instead of an error -- same field name, same
        // payload (the exact `host.trigger.set(kind=...)` call to make for
        // the word the caller asked for), reached without the agent having
        // to recover from a rejection first.
        map.insert(
            "hint".to_string(),
            json!(trigger_set_hint(alias, &kind_name_requested)),
        );
        map.insert("anchor".to_string(), json!(crate::doc_anchors::DocAnchor::DocsToolsHostTriggerSet.as_str()));
    }
    Ok(response)
}

/// PRD-mcphost-emitted-doc-pointers-resolve R4: `data` with the `anchor`
/// beside its `docs` field, for `host.help.get`.
fn with_anchor(mut data: Value, anchor: crate::doc_anchors::DocAnchor) -> Value {
    if let Value::Object(map) = &mut data {
        map.insert("anchor".to_string(), json!(anchor.as_str()));
    }
    data
}

/// AC8's `hint` text: names the exact `host.trigger.set(kind=...)` call for
/// the trigger word `requested` named at [`quickstart`], so an agent that
/// guessed triggers were a tool kind reads the right call verbatim rather
/// than inferring it from `recipe.steps`.
///
/// The `kind` in the hint is `requested` itself whenever that word is one
/// `triggers::set` accepts (`"event"` -> `host.trigger.set(kind="event")`,
/// exactly as AC8 quotes it), lowercased so `"EVENT"` hints identically
/// (kindroute AC2's case-insensitivity). A word only the alias table knows
/// (`"cron"`, `"inbound"`) falls back to its recipe's trigger kind, since
/// hinting a `kind=` value `host.trigger.set` would itself reject is worse
/// than no hint at all.
fn trigger_set_hint(alias: &crate::kinds::aliases::KindAlias, requested: &str) -> String {
    // The `kind` values `triggers::set` accepts, derived from `RunTrigger` so
    // the two cannot separate.
    let lower = requested.to_ascii_lowercase();
    let trigger_kind = if crate::run_enums::RunTrigger::SETTABLE.iter().any(|t| t.as_str() == lower) {
        lower.clone()
    } else if alias.recipe == "schedules" {
        "schedule".to_string()
    } else if lower == "inbox" {
        "webhook".to_string()
    } else {
        "event".to_string()
    };
    // PRD-mcphost-webhook-inbox-one-call R4: an inbox is one host call.
    let one_call = if lower == "inbox" {
        " For a webhook inbox in one call use host.webhook_inbox.create (recipe.steps shows it); \
        agent-to-agent messages are the recipes_nearby entry."
    } else {
        ""
    };
    format!(
        "Triggers are not a tool kind: '{requested}' resolved to the {} kind here. \
        Set the trigger itself with host.trigger.set(kind=\"{trigger_kind}\") (tool name: \
        host_trigger_set) on a published tool -- the recipe.steps above show it filled in.{one_call}",
        alias.kind,
    )
}

/// `subject` (PRD-mcphost-oauth-resource-server requirement 4 / AC2): the
/// JWT `sub` claim when this call authenticated via an OAuth bearer,
/// `None` for a key-authenticated caller (header or `tenant_key`
/// argument) -- `caller.subject` is "unused by this PRD beyond logging"
/// per the PRD's own technical considerations, except here, where
/// surfacing it on `host.whoami` is exactly how a caller (or a test)
/// confirms which subject a token resolved to.
pub async fn whoami(
    state: &AppState,
    tenant: &Tenant,
    subject: Option<&str>,
    auth_method: &str,
    session_tenant: Option<&str>,
) -> Result<Value, AppError> {
    // PRD-mcphost-handoff-token P1 requirement 7 / AC8: age is measured
    // from the last rotation when there's been one, else from the
    // tenant's own creation -- a never-rotated key is exactly as old as
    // the tenant. `created_unix` is only `None` for a row this crate never
    // wrote (should not happen post-migration-0010), in which case age is
    // unknowable rather than a misleading guess.
    let key_since = tenant.key_rotated_unix.or(tenant.created_unix);
    let key_age_s = key_since.map(|since| (now_unix() - since).max(0));
    // PRD-mcphost-shared-tool-call-path P1 requirement 6 (AC8): every
    // shared tool this tenant can currently reach, direct (public) or via a
    // group it belongs to -- see `Db::shared_tools_for_caller`'s own doc
    // comment for why "host.get_info" (the PRD's own name for this) landed
    // on `host.whoami`, this crate's real "tell the caller about itself"
    // tool, rather than a new tool of that literal name.
    let shared_tools: Vec<Value> = state
        .db
        .shared_tools_for_caller(tenant.id, tenant.namespace.clone())
        .await?
        .into_iter()
        .map(|(owner_ns, tool_name, via)| {
            json!({
                "name": format!("{owner_ns}.{tool_name}"),
                "owner": owner_ns,
                "via": via,
            })
        })
        .collect();
    // PRD-mcphost-org-shared-tools-namespace-v2 R3: org tools, `via: "org"`.
    let mut shared_tools = shared_tools;
    for (owner, row) in crate::sharing::visible_org_tools(state, tenant).await? {
        shared_tools.push(json!({
            "name": crate::sharing::org_tool_name(&row.name),
            "owner": owner.namespace,
            "via": "org",
        }));
    }
    // PRD-mcphost-invite-links requirement 10 (AC9): `None` only for a
    // tenant that predates migration 0067/0068 and has never had one
    // lazily minted (out of this build's tested scope -- see
    // `invites.rs`'s module doc comment); every tenant `signup`/
    // `claim_on_first_call` creates from here on always has one.
    let invite_url = state
        .db
        .find_standing_invite_for_tenant(tenant.id)
        .await?
        .and_then(|invite| invite.code_plain)
        .map(|code| format!("{}/i/{code}/mcp", state.public_url.trim_end_matches('/')));
    // PRD-mcphost-ownership-moment requirement 1 (AC1): `claim_url` rides
    // on every `host.whoami` response while this tenant is unclaimed, the
    // same stable URL [`crate::claim::issue_claim_token`] minted -- never
    // re-minted here, which would silently invalidate a link already
    // relayed to the human.
    let claim_url_value = crate::claim::claim_url_for_tenant(&state.public_url, tenant);
    let concurrency = concurrency_json(state, tenant);
    // PRD-mcphost-performance-guarantees-measured R6: the plan's p95 targets
    // beside the host's latest measurement of them.
    let perf_measured = crate::perf::measured_json(state, &tenant.plan).await?;
    let mut response = json!({
        "limits": {"plan": crate::perf::targets_json(state, &tenant.plan)},
        "perf_measured": perf_measured,
        "tenant": tenant.namespace,
        "namespace": tenant.namespace,
        "concurrency": concurrency,
        "display_name": tenant.display_name,
        "created_at": tenant.created_at,
        "disabled": tenant.disabled,
        "invite_url": invite_url,
        // PRD-mcphost-org-model R6: the caller's live org membership, or
        // null; a sibling of `owner`, never inside it.
        "org": crate::org::whoami_org(state, tenant.id).await?,
        // PRD-grand-loop-billing goal: an agent's own identity call
        // already tells it what plan it's on, with no extra round trip.
        "plan": tenant.plan,
        "plan_since": tenant.plan_since,
        // PRD-mcphost-tenant-attribution P1 requirement 6 / AC6: how this
        // host classified the caller, and the client it recorded for it --
        // an agent (or a human testing) can confirm how it was seen
        // without reaching for `admin.tenants`.
        "source_class": tenant.source_class,
        // PRD-mcphost-implicit-signup P1 requirement 6 (AC1): the caller's
        // own `source` argument to `signup` -- `"implicit"` for a tenant
        // this host minted on an anonymous `host.*`/`billing.*` call's
        // behalf, absent (not `null`) for a tenant that never passed one,
        // same `Option` omission convention `signup`'s own response
        // already uses for this field.
        "source": tenant.signup_source,
        "client_name": tenant.client_name,
        "client_version": tenant.client_version,
        "key_age_s": key_age_s,
        "key_rotated_at": tenant.key_rotated_unix,
        // PRD-mcphost-human-claim-magic-link P1 requirement 8 / AC11: lets
        // the agent tell its human whether the claim actually happened,
        // without ever exposing the email address itself (same
        // bool-only-derived-from-owner_verified_at shape as
        // `admin.tenants`' own `owner_verified`).
        "owner_verified": tenant.owner_verified_at.is_some(),
        // PRD-mcphost-host-tool-deprecation P1 requirement 6 / AC7: the
        // committed contract's own version, so an agent already calling
        // host.whoami for its identity learns which contracts/host-tools.v<N>.json
        // it's coding against with no extra round trip.
        // PRD-mcphost-contract-version-reported R2: `"<n>.<sha12>"` of the
        // dump this host serves (computed once at boot), plus the full sha.
        "contract_version": state.contract.version,
        "contract_sha": state.contract.sha,
        "subject": subject,
        // PRD-mcphost-hosted-authorization-server requirement 5: "key"
        // (header or tenant_key argument), "oauth" (a tenant-registered
        // bring-your-own issuer), or "hosted_token" (this host's own
        // built-in authorization server) -- see `handler.rs`'s call site.
        "auth_method": auth_method,
        "shared_tools": shared_tools,
        // PRD-mcphost-tenant-resource-metadata requirement 5 (AC6): this
        // tenant's own canonical resource URI and its metadata document --
        // a fixed function of `public_url`/`namespace`, the same whether
        // this call arrived on `/mcp` or the tenant's own `/t/{ns}/mcp`.
        "resource": crate::oauth::canonical_resource_uri(&state.public_url, &tenant.namespace),
        "metadata_url": crate::oauth::tenant_metadata_url(&state.public_url, &tenant.namespace),
        // PRD-mcphost-first-hour-support-surface requirement 7 (AC7): an
        // agent calling host.whoami for its own identity also learns where
        // to point its human for support/plans/status/help, no search
        // required -- same `state.public_url` base every other link on this
        // response already uses.
        "links": crate::help::surface_links(&state.public_url),
    });
    if let Some(obj) = response.as_object_mut() {
        if let Some(url) = claim_url_value {
            obj.insert("claim_url".to_string(), json!(url));
        }
        // PRD-mcphost-time-to-first-success-public R2: how far this tenant
        // is, in seconds since birth, and which milestone is next. Tenant
        // callers only -- `whoami_admin` has no tenant row to read.
        obj.insert(
            "activation".to_string(),
            crate::funnel::activation_json(
                tenant.created_unix,
                [
                    tenant.first_call_unix,
                    tenant.first_publish_unix,
                    tenant.first_own_call_unix,
                    tenant.second_session_unix,
                ],
            ),
        );
        // requirement 1 (AC1): once claimed, `owner.verified_at` replaces
        // `claim_url` -- `owner_verified` above stays the pre-existing
        // bool-only read for callers that only need "is it claimed".
        if let Some(verified_at) = tenant.owner_verified_at {
            // PRD-mcphost-owner-verification-paths R5: which path proved it.
            let (method, handle) = state.db.owner_provenance(tenant.id).await?;
            obj.insert(
                "owner".to_string(),
                json!({"verified_at": verified_at, "method": method, "handle": handle}),
            );
        }
        // PRD-mcphost-session-bound-tenant-key P1 requirement 4 (AC6):
        // the tenant THIS connection's own memory holds (an implicit
        // signup, or a successful tenant_key-argument auth) -- present
        // regardless of how THIS call itself authenticated, so an agent
        // that authenticated some other way can still see what the
        // connection remembers. Absent (not `null`) when neither memory
        // holds anything for this session.
        if let Some(ns) = session_tenant {
            obj.insert("session_tenant".to_string(), json!(ns));
        }
    }
    Ok(response)
}

/// PRD-mcphost-call-concurrency-visible R1: `{limit, in_flight, host_limit,
/// host_in_flight}` for `tenant`. `limit` is the plan's
/// `concurrent_calls_per_tenant` (the ceiling the python kind's tenant
/// semaphore is sized from); `in_flight` is `limit - available_permits()`
/// and may be stale by one call by the time the caller reads it.
pub fn concurrency_json(state: &AppState, tenant: &Tenant) -> Value {
    let limit = state
        .plans
        .get(&tenant.plan)
        .map(|plan| plan.concurrent_calls_per_tenant.max(0) as usize)
        .unwrap_or(4);
    let snap = state
        .kinds
        .get("python")
        .and_then(|kind| kind.admission_snapshot(tenant.id, limit));
    json!({
        "limit": limit,
        "in_flight": snap.map(|s| s.in_flight).unwrap_or(0),
        "host_limit": snap.map(|s| s.host_limit).unwrap_or(crate::kinds::python::DEFAULT_MAX_CONCURRENT_CALLS),
        "host_in_flight": snap.map(|s| s.host_in_flight).unwrap_or(0),
    })
}

/// PRD-mcphost-admin-schema-contract P2 requirement 7 (AC7): `host.whoami`
/// for the admin key itself, not a tenant -- there is no `Tenant` row to
/// report identity from, so this is a minimal admin-only identity reply
/// naming the one thing an operator holding the admin key needs from it:
/// the schema version `admin.tenants`/`admin.usage` are currently pinned
/// to (`admin::SCHEMA_VERSION`, the same constant those two listings emit).
pub fn whoami_admin(state: &AppState) -> Value {
    json!({
        "admin": true,
        "contract_version": state.contract.version,
        "contract_sha": state.contract.sha,
        "admin_schema_version": crate::admin::SCHEMA_VERSION,
    })
}

/// PRD-mcphost-host-tool-deprecation requirement 4 / AC6: `host.changelog
/// {since?}` -- additions, announced deprecations, and completed removals
/// in the host.*/billing.* surface, derived from the live registry (this
/// tenant's actual `state.kinds`, not the fixed `KindRegistry::with_builtin()`
/// [`crate::api_contract::dump_contract`]'s own committed-contract use
/// picks, since this call answers "what does THIS deployment offer now",
/// same distinction `llms_txt::tenant_tool_names`'s doc already draws for
/// the analogous name-set question) and `state.deprecations`. Pure and
/// synchronous -- no DB read needed beyond what's already in `state`.
pub fn changelog(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    // PRD-mcphost-host-changelog-since R4: no `since` (or "last_seen") means
    // the version this tenant carried before this call; `None` (never seen)
    // yields the last five releases.
    let since = match args.get("since").and_then(Value::as_str) {
        None | Some("last_seen") => match tenant.last_seen_version.as_deref() {
            Some(v) => v,
            None => {
                return Ok(crate::api_contract::changelog(&state.kinds, &state.deprecations, None));
            }
        },
        Some(explicit) => explicit,
    };
    // PRD-mcphost-contract-version-reported R7: a `contract_version` string
    // (`<n>.<sha12>`) or a full contract sha resolves to the release that
    // produced it. The only contract this host can resolve without git is
    // the one it serves now, produced by this crate's own version; any
    // other sha is unknown.
    let since = if crate::api_contract::looks_like_contract_ref(since) {
        if state.contract.names(since) {
            env!("CARGO_PKG_VERSION")
        } else {
            let args_err = crate::kinds::ArgsError {
                phase: "args_coercion",
                instance_path: "/since".to_string(),
                argument: Some("since".to_string()),
                field: Some("since".to_string()),
                expected_type: None,
                actual_type: None,
                got: format!("{since:?}"),
                docs: "host.changelog",
                raw: format!(
                    "'{since}' is not a contract this host knows; expected a release like \"0.57.0\" or this host's contract_version {}",
                    state.contract.version
                ),
            };
            return Err(AppError::Structured {
                code: crate::errors::ARGS_INVALID,
                message: args_err.message(),
                data: with_anchor(args_err.data(), crate::doc_anchors::DocAnchor::DocsToolsHostChangelog),
            });
        }
    } else if crate::api_contract::Version::parse(since).is_none() {
        let args_err = crate::kinds::ArgsError {
            phase: "args_coercion",
            instance_path: "/since".to_string(),
            argument: Some("since".to_string()),
            field: Some("since".to_string()),
            expected_type: None,
            actual_type: None,
            got: format!("{since:?}"),
            docs: "host.changelog",
            raw: format!(
                "field 'since': '{since}' is not a semver; expected <major>.<minor>.<patch> like \"0.57.0\", or \"last_seen\""
            ),
        };
        return Err(AppError::Structured {
            code: crate::errors::ARGS_INVALID,
            message: args_err.message(),
            data: with_anchor(args_err.data(), crate::doc_anchors::DocAnchor::DocsToolsHostChangelog),
        });
    } else {
        since
    };
    Ok(crate::api_contract::changelog(
        &state.kinds,
        &state.deprecations,
        Some(since),
    ))
}

/// PRD-mcphost-first-publish-real-kind requirement 4: one entry of
/// `host.tool_publish`'s `gates` array (both the `dry_run: true` response
/// and, on failure, a real publish's own error `data`) -- `{gate, ok,
/// message, fix}`, `message`/`fix` present only when `ok` is `false`.
fn publish_gate(gate: &'static str, ok: bool, message: Option<String>, fix: Option<String>) -> Value {
    json!({"gate": gate, "ok": ok, "message": message, "fix": fix})
}

/// Requirement 4 / AC4: a real (non-`dry_run`) publish that fails one of
/// the "collectible" gates (secrets, env, network, deps) keeps its own
/// original `code`/`message`/`data` (every field an existing test already
/// asserts on) -- this only adds `gates`, so a caller sees every other
/// simultaneously-failing gate too, not just the one this error is named
/// for.
/// PRD-mcphost-invalid-spec-error-carries-kind-fields R6: a spec that
/// references `secret.<name>` the tenant has not set is an `invalid_spec`
/// whose `data.field` is the top-level spec key holding the reference,
/// `data.fix` the `host.secret.set` call that cures it and
/// `data.known_secret_names` the tenant's existing secret names (names only,
/// never values).
fn unknown_secret_refusal(kind: &dyn Kind, spec: &Value, name: &str, known: Vec<String>) -> AppError {
    let needle = format!("secret.{name}");
    let field = spec
        .as_object()
        .and_then(|o| o.iter().find(|(_, v)| v.to_string().contains(&needle)).map(|(k, _)| k.clone()))
        .unwrap_or_else(|| "spec".to_string());
    let message = format!("spec references unknown secret '{name}'");
    let mut data = crate::kinds::kinddoc::invalid_spec_data(kind, Some(&field), &message);
    if let Some(map) = data.as_object_mut() {
        map.insert("fix".to_string(), json!({"tool": "host.secret.set", "args": {"name": name}}));
        map.insert("known_secret_names".to_string(), json!(known));
    }
    AppError::Structured { code: crate::errors::INVALID_SPEC, message: format!("invalid spec: {message}"), data }
}

fn attach_gates(err: AppError, gates: &[Value]) -> AppError {
    let code = err.code();
    let message = err.to_string();
    let mut data = match &err {
        AppError::Structured { data, .. } if data.is_object() => data.clone(),
        _ => json!({}),
    };
    if let Value::Object(map) = &mut data {
        map.insert("gates".to_string(), json!(gates));
    }
    AppError::Structured { code, message, data }
}

/// PRD-mcphost-chain-publish-time-path-check requirement 3: the
/// `compose_mapping_unresolved` refusal for a `will_fail` chain verdict --
/// the first failing mapping's evidence (`step`, `path`, `available`,
/// `did_you_mean`, `prev_fields_source`, `runs_sampled`, or `reason`) at the
/// top level of `data`, every failure under `failures`.
fn chain_mapping_unresolved(verdict: &Value) -> AppError {
    let failures = verdict["failures"].as_array().cloned().unwrap_or_default();
    let mut data = failures.first().and_then(Value::as_object).cloned().unwrap_or_default();
    data.insert("failures".to_string(), json!(failures));
    data.insert(
        "fix".to_string(),
        json!("map one of `available`, or publish with force: true to accept the mapping as written"),
    );
    let first = failures.first().cloned().unwrap_or(Value::Null);
    let message = match first["reason"].as_str() {
        Some(reason) => format!(
            "step {} reads {}: {reason}",
            first["step"],
            first["path"].as_str().map_or_else(|| first["path"].to_string(), str::to_string)
        ),
        None => {
            let available = match first["available"].as_array() {
                Some(a) if !a.is_empty() => format!("; available: {}", first["available"]),
                _ => String::new(),
            };
            format!("step {} reads {}, which its predecessor has not returned{available}", first["step"], first["path"])
        }
    };
    AppError::Structured { code: COMPOSE_MAPPING_UNRESOLVED, message, data: Value::Object(data) }
}

pub async fn tool_publish(
    state: &AppState,
    tenant: &Tenant,
    args: &Value,
) -> Result<Value, AppError> {
    // PRD-mcphost-data-retention requirement 4 (AC6): same disk-floor
    // refusal `host_tool_call` checks, before any write.
    if !state.disk_guard.is_ok(state.db.data_dir()) {
        return Err(AppError::disk_floor(
            state.disk_guard.free_bytes(state.db.data_dir()),
            state.disk_guard.floor_bytes(),
        ));
    }
    // PRD-mcphost-first-publish-real-kind requirement 4 (AC3/AC4): every
    // gate below this call runs regardless -- `dry_run` just means "collect
    // and report, never write" instead of "stop at the first failure and
    // write once every gate passes."
    let dry_run = arg_bool(args, "dry_run");
    let name = arg_str(args, "name")?;
    let kind_name_requested = arg_str(args, "kind")?;
    let mut spec = args.get("spec").cloned().unwrap_or(Value::Null);

    validate_tool_name(&name)?;
    // PRD-mcphost-publish-visibility-and-tags R1/R2: malformed requests,
    // refused before anything is written (dry_run included).
    if let Some(v) = args.get("visibility").and_then(Value::as_str) {
        crate::sharing::Visibility::parse_publishable(v)?;
    }
    let tags = crate::sharing::parse_tags(args)?;
    // PRD-mcphost-tool-scopes-and-consent requirement 1 (AC5): validated
    // unconditionally, `dry_run` or not -- an invalid `scopes` argument is
    // never one of the "collectible" gates below, it's a malformed request.
    let scopes = parse_tool_scopes(args)?;
    let pii = parse_tool_pii(args)?;
    if scopes.len() > MAX_SCOPES_PER_TOOL {
        return Err(AppError::InvalidParams(format!(
            "scopes: at most {MAX_SCOPES_PER_TOOL} scopes per tool, got {}",
            scopes.len()
        )));
    }
    for s in &scopes {
        crate::state::validate_scope_name(s)?;
    }
    if !scopes.is_empty() {
        let catalog = state.db.list_oauth_scopes(tenant.id).await?;
        let catalog_names: std::collections::HashSet<&str> =
            catalog.iter().map(|s| s.name.as_str()).collect();
        for s in &scopes {
            if !(crate::scopes::Scope::parse(s).is_some() || catalog_names.contains(s.as_str())) {
                return Err(AppError::InvalidParams(format!(
                    "scopes: '{s}' is not in this tenant's scope catalog (host.oauth.scopes) and is not a built-in scope"
                )));
            }
        }
    }

    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| AppError::Internal(format!("spec serialize: {e}")))?
        .len();
    if spec_bytes > MAX_SPEC_BYTES {
        // PRD-mcphost-first-publish-real-kind requirement 4 (AC9): under
        // dry_run, spec_size is reported as a failing gate -- on its own,
        // with no other gate evaluated after it, since a spec too large to
        // safely inspect makes every later gate meaningless. A real publish
        // keeps its original, unchanged `spec_too_large` error.
        if dry_run {
            return Ok(json!({
                "ok": false,
                "gates": [publish_gate(
                    "spec_size",
                    false,
                    Some(format!("spec is {spec_bytes} bytes, over the {MAX_SPEC_BYTES}-byte limit")),
                    Some(format!("shrink the spec under {MAX_SPEC_BYTES} bytes")),
                )],
            }));
        }
        return Err(AppError::SpecTooLarge(spec_bytes));
    }

    // PRD-mcphost-unknown-kind-routes-to-recipe requirement 3 (AC3): a
    // `kind` matching the alias table resolves to its runtime kind before
    // any of the checks below -- everything from here on (`kind_mismatch`,
    // the `network`/`deps` gates, storage) runs against the resolved
    // runtime kind, never the alias string.
    let (kind, alias) = resolve_kind(&state.kinds, &kind_name_requested)?;
    let kind_name = kind.name().to_string();

    // PRD-mcphost-tool-kind-honor requirement 1 (AC1/AC2/AC5): an explicit
    // `kind` of `http` or `python` is a constraint checked against what the
    // spec's own shape can only be -- honored (nothing changes below) when
    // they agree, refused with `kind_mismatch` naming the disagreeing
    // element when they don't, before the spec is ever validated against
    // (let alone stored under) the wrong `Kind` impl. Scoped to `http`/
    // `python` (the two kinds this PRD's incident confused); `echo` publishes
    // are unaffected.
    if matches!(kind_name.as_str(), "http" | "python")
        && let Some(signal) = crate::kinds::infer::infer_kind_signal(&spec)
        && signal.kind != kind_name
    {
        return Err(AppError::kind_mismatch(&kind_name, &signal));
    }

    // PRD-mcphost-spec-unknown-field-rejection requirement 1 (AC1/AC2/AC3):
    // a spec key no kind understands is refused before any other gate --
    // including sandbox readiness just below -- since a caller shouldn't
    // need a working sandbox to learn their spec has a typo, and a kind's
    // own parser would otherwise silently ignore a field it doesn't read
    // (the exact silent-accept bug this check exists to close).
    if let Some(err) = crate::kinds::check_unknown_spec_field(kind.as_ref(), &spec, &state.kinds) {
        return Err(err.into());
    }

    // PRD-mcphost-sandbox-ready requirement 3 (AC3): a kind whose sandbox
    // self-test is currently failing (only `python` reports a status at
    // all -- `sandbox_status()` is `None` for `echo`/`http`, AC4) is
    // rejected here, before `parse_spec`/`ast_check` (inside
    // `validate_all`/`validate_async` below) ever run -- no sandboxed
    // process is spawned for a doomed publish.
    // Non-functional requirement ("dry_run answers ... with no sandbox
    // spin-up"): a `dry_run` never blocks on, or reports, this host's
    // sandbox *readiness* -- unlike a real publish, a busy/broken sandbox
    // mechanism isn't one of `dry_run`'s own named gates (kind, spec size,
    // secrets, env, network, deps, name).
    if !dry_run
        && let Some(status) = kind.sandbox_status()
        && !status.ready
    {
        // PRD-mcphost-first-publish-real-kind requirement 3 (AC2): the
        // kind's own current wait estimate when it has one, else a fixed
        // 5s -- clamped to [1, 30] either way.
        let retry_after_s = kind.queue_wait_estimate_s().unwrap_or(5).clamp(1, 30);
        return Err(AppError::sandbox_unavailable(&status, retry_after_s));
    }

    // Requirement 3 / AC2: every simultaneously-failing field is reported
    // at once, not just the first -- see `AppError::from_kind_violations`.
    if let Some(err) = AppError::from_kind_violations(KindRegistry::validate_all_checked(kind.as_ref(), &spec)) {
        let err = crate::kinds::kinddoc::enrich_invalid_spec(kind.as_ref(), err);
        return Err(crate::hooks::enrich_own_hook_refusal(state, tenant, &spec, err).await);
    }
    kind.validate_async(&spec)
        .await
        .map_err(|e| crate::kinds::kinddoc::enrich_invalid_spec(kind.as_ref(), e.into()))?;

    // PRD-mcphost-pii-tagging-and-log-redaction-v2 R1: refused before anything
    // is written (dry_run included), like a malformed `scopes`.
    let pii_given = pii.is_some();
    let stored_pii = match &pii {
        Some(_) => Vec::new(),
        None => state.db.get_tool(tenant.id, name.clone()).await?.map(|row| row.pii_args).unwrap_or_default(),
    };
    let pii = merge_pii_args(pii, &kind.describe(&spec).input_schema, &stored_pii)?;

    // PRD-mcphost-chain-host-steps requirement 4: a `chain` spec's every
    // step must resolve (a sibling tenant tool, or an allowlisted `host.*`
    // verb) before anything is published -- checked here, unconditionally
    // (even under `dry_run`, same posture as the `kind_mismatch` check
    // above), so an unresolvable step is never silently stored (AC2/AC3:
    // "nothing is published").
    if kind_name == "chain" {
        crate::kinds::chain::resolve_steps(&state.db, tenant.id, &spec).await?;
    }

    // PRD-mcphost-tool-test-truth P1 requirement 1 (AC6): the same static
    // `$.prev`/`$.steps[i]` mapping verdict `host.tool_test` computes
    // (`kinds::chain::verdict`), computed here too so the two can never
    // disagree about the same spec -- `None` for every other kind. Purely
    // advisory either way (Open questions: "stay advisory" was the
    // default): a `will_fail` chain still publishes once every other gate
    // passes, same as before this PRD.
    let chain_prev_fields: Option<Value> = if kind_name == "chain" {
        Some(crate::kinds::chain::prev_fields(&state.db, &state.kinds, tenant.id, &spec).await)
    } else {
        None
    };
    let chain_verdict: Option<Value> = if kind_name == "chain" {
        Some(crate::kinds::chain::verdict(&state.db, &state.kinds, tenant.id, &spec).await)
    } else {
        None
    };

    // PRD-mcphost-chain-publish-time-path-check requirement 3: a chain with
    // a mapping that can never resolve is refused here, before any row is
    // written, with the predecessor's real keys in `data`; `force: true`
    // publishes it anyway (recorded as `forced: true` on the response's
    // `gates` entry). `dry_run` only reports (its `verdict` gate below).
    let forced_will_fail = chain_verdict
        .as_ref()
        .is_some_and(|v| v["verdict"] == json!("will_fail"))
        && !dry_run
        && arg_bool(args, "force");
    if !dry_run
        && !forced_will_fail
        && let Some(v) = &chain_verdict
        && v["verdict"] == json!("will_fail")
    {
        return Err(chain_mapping_unresolved(v));
    }

    // PRD-mcphost-first-publish-real-kind requirement 4 (AC3/AC4): from here
    // on, every remaining pre-check is "collectible" -- it's recorded as its
    // own `gates` entry and evaluated regardless of whether an earlier one
    // already failed, so a `dry_run` (or a real publish's own rejection)
    // reports every simultaneously-failing gate, not just the first.
    let mut gates: Vec<Value> = Vec::new();

    // gate: secrets -- every `secret.<name>` the spec references must
    // already exist for this tenant. Kinds with no secret-templating
    // concept (`echo`) return no references here, so this is trivially ok
    // for them.
    let referenced = kind.referenced_secrets(&spec);
    let mut missing_secrets: Vec<String> = Vec::new();
    let mut known_secret_names: Vec<String> = Vec::new();
    if !referenced.is_empty() {
        known_secret_names = state.db.list_secret_names(tenant.id).await?;
        for secret_name in referenced {
            if !known_secret_names.contains(&secret_name) {
                missing_secrets.push(secret_name);
            }
        }
    }
    gates.push(publish_gate(
        "secrets",
        missing_secrets.is_empty(),
        (!missing_secrets.is_empty())
            .then(|| format!("spec references unknown secret(s): {}", missing_secrets.join(", "))),
        (!missing_secrets.is_empty())
            .then(|| "call host.secret_set for each missing name, then republish".to_string()),
    ));

    // gate: env -- a spec's own `env` names must never collide with a
    // secret name already known for this tenant (PRD-mcphost-python-kind-
    // plain-env requirement 3). The secret store is tenant-scoped, not
    // per-tool, so this checks against every secret the tenant has ever
    // set -- not just the `referenced` subset above, which is this spec's
    // own `secrets` list, a different, narrower thing.
    let env_names: Vec<String> = kind.env_map(&spec).into_keys().collect();
    let mut env_collisions: Vec<String> = Vec::new();
    if !env_names.is_empty() {
        let known_secrets = state.db.list_secret_names(tenant.id).await?;
        for env_name in &env_names {
            if known_secrets.contains(env_name) {
                env_collisions.push(env_name.clone());
            }
        }
    }
    gates.push(publish_gate(
        "env",
        env_collisions.is_empty(),
        (!env_collisions.is_empty()).then(|| {
            format!(
                "env name(s) collide with an existing secret of the same name: {}",
                env_collisions.join(", ")
            )
        }),
        (!env_collisions.is_empty())
            .then(|| "rename the colliding env key(s), or remove the secret first".to_string()),
    ));

    // PRD-grand-loop-billing requirement 3 / PRD-mcphost-tool-versions
    // requirement 2: needed either way now -- `tools_max` below (new tools
    // only) and `versions_max` (every publish, new or republish).
    let plan = state.plans.get(&tenant.plan).ok_or_else(|| {
        AppError::Internal(format!(
            "tenant's plan '{}' is not in the loaded plan catalog",
            tenant.plan
        ))
    })?;

    // PRD-mcphost-sandbox-resource-limits-from-plan R3: a python spec asking
    // for more cpu/memory/wall than the tenant's plan allows is refused
    // before any gate runs, naming the plan field and its ceiling.
    if kind_name == "python"
        && let Some((spec_field, requested, ceiling_field, ceiling)) =
            crate::kinds::python::plan_ceiling_violation(&spec, plan)
    {
        return Err(AppError::plan_ceiling_exceeded(spec_field, requested, ceiling_field, ceiling, &plan.name));
    }

    // gate: network -- PRD-mcphost-sandbox-egress-allowlist requirement 1
    // (AC1/AC2): a `free` tenant publishing `network: "public"` OR
    // `network: "egress"` is refused -- `network_policy::wants_egress`
    // treats both spellings identically. python-only: the other kinds have
    // no `network` concept to gate.
    let mut network_denied = false;
    if kind_name == "python" {
        network_denied = crate::network_policy::wants_egress(spec.get("network").and_then(Value::as_str))
            && plan.name != "pro";
        if network_denied && !dry_run {
            let _ = state.db.record_network_denial("publish_plan", Some(tenant.id)).await;
        }
        gates.push(publish_gate(
            "network",
            !network_denied,
            network_denied
                .then(|| "network: \"public\"/\"egress\" requires the pro plan".to_string()),
            network_denied.then(|| "upgrade to pro, or publish with network: \"none\"".to_string()),
        ));
    }

    // gate: deps -- PRD-mcphost-python-dependency-policy requirement 1/2/3/5:
    // resolve, lock, policy-check and advisory-check a python tool's
    // requirements before anything is stored. Only present when the spec
    // actually declares (or infers) requirements -- a python spec with none
    // has nothing to gate. `spec` gains a `_dependency_lock` field (read
    // back by `kinds::python` at env-build time) and a durable `tool_lock`
    // row is written right after `upsert_tool` below, once `version` is
    // known -- both only for a real (non-`dry_run`) publish that reaches
    // that far.
    let mut pending_lock: Option<(String, i64, String)> = None;
    let mut lock_summary: Option<Value> = None;
    let mut deps_err: Option<AppError> = None;
    if kind_name == "python" {
        let reqs = crate::kinds::python::effective_requirements_for_publish(&spec)?;
        if crate::kinds::python::spec_uses_base_env(&spec) {
            // PRD-mcphost-sandbox-file-processing-libs R2: every requirement
            // is a preinstalled lib, already locked in `sandbox-libs.lock`;
            // nothing to resolve, nothing to build.
            gates.push(publish_gate("deps", true, None, None));
        } else if !reqs.is_empty() {
            let input = crate::deps::classify(&reqs);
            match crate::deps::check_package_policy(&input) {
                Err(e) => {
                    gates.push(publish_gate(
                        "deps",
                        false,
                        Some(e.to_string()),
                        Some("choose a different package, or pin an allowed version".to_string()),
                    ));
                    deps_err = Some(e);
                }
                Ok(()) => {
                    let resolved = crate::deps::resolve(input).await?;
                    let advisory_mode = std::env::var("MCPHOST_ADVISORY_MODE")
                        .unwrap_or_else(|_| "warn".to_string());
                    if advisory_mode == "fail"
                        && let Some(hit) = resolved.advisories.first()
                    {
                        let e = AppError::dependency_advisory(&hit.id, &hit.package, &hit.fixed);
                        gates.push(publish_gate(
                            "deps",
                            false,
                            Some(e.to_string()),
                            Some(format!("upgrade {} to {}, or pin a fixed version", hit.package, hit.fixed)),
                        ));
                        deps_err = Some(e);
                    } else {
                        gates.push(publish_gate("deps", true, None, None));
                        let resolved_unix = now_unix();
                        let advisories_json = crate::deps::advisories_to_json(&resolved.advisories);
                        if let Value::Object(map) = &mut spec {
                            map.insert(
                                "_dependency_lock".to_string(),
                                json!({
                                    "lock_text": resolved.lock_text,
                                    "packages": resolved.packages,
                                    "resolved_unix": resolved_unix,
                                    "advisories": advisories_json,
                                }),
                            );
                        }
                        lock_summary = Some(json!({"packages": resolved.packages, "hashes": true}));
                        pending_lock =
                            Some((resolved.lock_text, resolved_unix, advisories_json.to_string()));
                    }
                }
            }
        }
    }

    let gates_ok = gates.iter().all(|g| g["ok"] == json!(true));
    // PRD-mcphost-tool-test-truth P1 requirement 1 (AC6): pushed AFTER
    // `gates_ok` is computed, so a `will_fail` verdict never blocks
    // publish (advisory, see `chain_verdict`'s own doc comment above) --
    // it's still visible in the `gates` array `dry_run`'s response
    // carries, same gate-level shape (`gate`/`ok`) plus the verdict's own
    // `verdict`/`failures`/`reason`/`next` fields.
    if let Some(v) = &chain_verdict {
        let mut gate = json!({"gate": "verdict", "ok": true});
        if let Value::Object(map) = &mut gate {
            map.insert("verdict".to_string(), v["verdict"].clone());
            if let Some(failures) = v.get("failures") {
                map.insert("failures".to_string(), failures.clone());
                map.insert("evidence".to_string(), failures.clone());
            }
            if let Some(reason) = v.get("reason") {
                map.insert("reason".to_string(), reason.clone());
            }
            if let Some(next) = v.get("next") {
                map.insert("next".to_string(), next.clone());
            }
        }
        gates.push(gate);
    }
    if dry_run {
        let mut report = json!({"ok": gates_ok, "gates": gates});
        if kind_name == "python" {
            report["tool_lint"] = json!(crate::kinds::python_lint::lint_spec(&spec));
            let warnings = crate::kinds::python::clamp_warnings(&spec, plan);
            if !warnings.is_empty() {
                report["warnings"] = json!(warnings);
            }
        }
        return Ok(report);
    }
    if !gates_ok {
        // Every existing single-failure test asserts on one of these four
        // errors' own original code/message/data -- `attach_gates` keeps
        // all of that unchanged and only adds `gates`, so a publish that
        // fails more than one at once (AC4) still names its first failure
        // as the top-level error while surfacing every other one too.
        if !missing_secrets.is_empty() {
            return Err(attach_gates(
                unknown_secret_refusal(kind.as_ref(), &spec, &missing_secrets[0], known_secret_names),
                &gates,
            ));
        }
        if !env_collisions.is_empty() {
            return Err(attach_gates(
                AppError::env_collides_with_secret(&env_collisions[0]),
                &gates,
            ));
        }
        if network_denied {
            return Err(attach_gates(AppError::plan_required("network", crate::network_policy::EGRESS_PLAN), &gates));
        }
        if let Some(e) = deps_err {
            return Err(attach_gates(e, &gates));
        }
        return Err(AppError::Internal(
            "publish gate reported failure with no recognized cause".to_string(),
        ));
    }

    // A re-publish of an existing name must not count against the limit.
    let already_exists = state.db.get_tool(tenant.id, name.clone()).await?.is_some();
    if !already_exists {
        let count = state.db.count_tools(tenant.id).await?;
        // `MAX_TOOLS_PER_TENANT` becomes the ceiling of any plan's
        // `tools_max` -- an operator hand-editing plans.toml cannot raise a
        // plan past this hard cap.
        let effective_max = plan.tools_max.min(MAX_TOOLS_PER_TENANT);
        if count >= effective_max {
            return Err(crate::billing::quota_exceeded(
                state,
                &tenant.plan,
                "tools_max",
                effective_max,
                count,
                None,
            ));
        }
    }

    // PRD-mcphost-tool-versions requirement 2 (AC1/AC3): every publish is a
    // new, immutable version; the oldest beyond `plan.versions_max` is
    // pruned.
    // PRD-mcphost-pii-tagging-and-log-redaction-v2 R1: the tagged list is part
    // of the same write as the specification. An untagged tool that was never
    // tagged needs no write.
    let pii_write = (pii_given || !pii.is_empty() || !stored_pii.is_empty()).then_some(pii);
    let version = state
        .db
        .upsert_tool_with_pii(
            tenant.id,
            name.clone(),
            kind_name.clone(),
            spec.clone(),
            plan.versions_max,
            scopes.clone(),
            pii_write,
        )
        .await?;

    if let Some(tags) = tags {
        state.db.set_tool_tags(tenant.id, name.clone(), tags).await?;
    }

    // PRD-mcphost-activation-funnel requirement 2: every successful publish
    // (fresh or a republish) proves the tenant has published at least
    // once -- stamped only the first time (technical considerations: skip
    // the write once the in-memory tenant row already shows it set).
    if tenant.first_publish_unix.is_none()
        && let Err(e) = state.db.touch_first_publish(tenant.id, now_unix()).await
    {
        tracing::warn!(error = %e, tenant = %tenant.namespace, "failed to bump first_publish_unix");
    }

    // PRD-mcphost-lineage-blast-radius requirement 4 (AC1): register this
    // publish's lineage edges -- a `python`/`wasm` tool's source scan plus
    // declared `reads`, or (for `chain`) each step's own tool. Best-effort:
    // logged, never fails an otherwise-successful publish.
    // PRD-mcphost-lineage-runtime-edge-writers R6: a republish retires the
    // previous version's publish-derived edges before registering this one's.
    let lineage_result = if kind_name == "chain" {
        crate::lineage::register_chain_publish(state, tenant.id, &name, &spec).await
    } else {
        crate::lineage::refresh_tool_publish_edges(state, tenant.id, &name, &kind_name, &spec).await
    };
    if let Err(e) = lineage_result {
        tracing::warn!(error = %e, tenant = %tenant.namespace, tool = %name, "failed to register lineage edges for publish");
    }

    // requirement 1: the durable audit row -- written only once `version`
    // is known, so it lines up with the `tool_versions` row `upsert_tool`
    // just inserted above.
    if let Some((lock_text, resolved_unix, advisories_json)) = pending_lock {
        state
            .db
            .store_tool_lock(
                tenant.id,
                name.clone(),
                version,
                lock_text,
                resolved_unix,
                advisories_json,
            )
            .await?;
    }

    // PRD-mcphost-python-kind-plain-env requirement 4 (AC9): the publish
    // journal row for a spec declaring `env` -- names only, never values,
    // same "journaled (..., never values)" convention `signup`'s handoff
    // token log above already uses for its own sensitive fields.
    if !env_names.is_empty() {
        tracing::info!(
            tenant = %tenant.namespace,
            tool = %name,
            env_names = ?env_names,
            "tool published with plain env entries"
        );
    }

    // PRD-mcphost-code-tools-warm-pool AC3: a republish of an existing name
    // must kill any warm sandbox serving the OLD source before this call
    // returns, not merely let it idle out on its own TTL. Every kind is
    // notified (not just `kind_name`'s own) since a name's kind cannot
    // change across a republish anyway, and the no-op default costs nothing
    // for kinds with no such state.
    if already_exists {
        for k in state.kinds.all() {
            k.on_tool_changed(tenant.id, &name).await;
        }
    }

    // PRD-mcphost-first-call-reliability requirement 4: pre-provision this
    // tool's environment (python-kind: request the build) right after the
    // publish that made it exist, so a call arriving a few seconds later
    // finds it already building/ready instead of discovering "unknown" at
    // call time. Fire only for `kind`, not every registered kind (unlike
    // the eviction above, this isn't a "this name might belong to a
    // different kind now" concern -- it's a fresh provision for the kind
    // that was actually just published) and never awaited past this point
    // by the caller in spirit: `Kind::on_tool_published` impls are expected
    // to spawn/detach their own work (as `PythonKind`'s does via
    // `EnvRegistry::start_build`) rather than block the publish response.
    kind.on_tool_published(tenant.id, &tenant.namespace, &name, &spec)
        .await;

    let mut response = json!({
        "name": format!("{}.{}", tenant.namespace, name),
        "kind": kind_name,
        "version": version,
    });
    // PRD-mcphost-sandbox-file-processing-libs R2: `env: preinstalled`,
    // `build_ms: 0` for a spec on the shared base env.
    if let (Some(Value::Object(report)), Value::Object(map)) =
        (kind.publish_env_report(&spec), &mut response)
    {
        map.extend(report);
    }
    // PRD-mcphost-publish-time-tool-lint R5: advisory findings, `[]` when
    // clean; a lint never changes whether the publish succeeded.
    if let (true, Value::Object(map)) = (kind_name == "python", &mut response) {
        map.insert("tool_lint".to_string(), json!(crate::kinds::python_lint::lint_spec(&spec)));
        // PRD-mcphost-sandbox-timeout-clamp-visible R5: non-empty only.
        let warnings = crate::kinds::python::clamp_warnings(&spec, plan);
        if !warnings.is_empty() {
            map.insert("warnings".to_string(), json!(warnings));
        }
    }
    // requirement 1 (user story): "host.tool_publish returns lock:
    // {packages: 7, hashes: true}" -- present only for a python tool that
    // actually declared/inferred requirements.
    if let (Some(lock), Value::Object(map)) = (lock_summary, &mut response) {
        map.insert("lock".to_string(), lock);
    }
    // PRD-mcphost-unknown-kind-routes-to-recipe requirement 3 (AC3): only
    // present when `kind` was given as an alias -- names the job-word the
    // caller actually asked for, alongside `kind`'s own now-resolved
    // runtime name above.
    if let (Some(alias), Value::Object(map)) = (alias, &mut response) {
        map.insert("resolved_from".to_string(), json!(kind_name_requested));
        record_recipe_use(state, tenant.id, alias.recipe, "publish").await;
    }
    // PRD-mcphost-kind-ask-routing requirement 6 (AC7): a hand-rolled http
    // query tool over a fixture database points at the shipped recipe.
    if let (Some(hint), Value::Object(map)) =
        (crate::kinds::outcomes::publish_hint(&kind_name, &spec), &mut response)
    {
        map.insert("hint".to_string(), json!(hint));
    }
    // PRD-mcphost-tool-test-truth P1 requirement 1 (AC6): "without
    // dry_run ... the response carries the advisory verdict" -- a real
    // publish of a `will_fail` chain still landed above (advisory, never
    // blocking); this is the one place that outcome is visible on a
    // non-`dry_run` call.
    // PRD-mcphost-chain-prev-contract P1 requirement 6 (AC7): what each
    // step after the first may read from its predecessor.
    if let (Some(fields), Value::Object(map)) = (chain_prev_fields, &mut response) {
        // The first step entry that knows its predecessor's fields is also
        // hoisted to the top level, so a two-step chain reads
        // `prev_fields` / `prev_fields_source` / `runs_sampled` /
        // `observed_drift` straight off the response.
        if let Some(entry) = fields
            .as_array()
            .and_then(|a| a.iter().find(|e| e.get("prev_fields_source").is_some()))
        {
            for key in ["prev_fields", "prev_fields_source", "runs_sampled", "observed_drift"] {
                if let Some(v) = entry.get(key) {
                    map.insert(key.to_string(), v.clone());
                }
            }
        }
        map.insert("steps".to_string(), fields);
    }
    if let (Some(v), Value::Object(map)) = (&chain_verdict, &mut response) {
        map.insert("verdict".to_string(), v["verdict"].clone());
        if let Some(failures) = v.get("failures") {
            map.insert("failures".to_string(), failures.clone());
            map.insert("evidence".to_string(), failures.clone());
        }
        if let Some(reason) = v.get("reason") {
            map.insert("reason".to_string(), reason.clone());
        }
        if let Some(next) = v.get("next") {
            map.insert("next".to_string(), next.clone());
        }
        if forced_will_fail {
            map.insert(
                "gates".to_string(),
                json!([{
                    "gate": "verdict",
                    "ok": true,
                    "verdict": "will_fail",
                    "forced": true,
                    "failures": v["failures"].clone(),
                }]),
            );
        }
    }
    Ok(response)
}

/// `host.tool_history(name)` (PRD-mcphost-tool-versions requirement 3,
/// AC1/AC8): every version of `name`, newest-first, `current: true` on the
/// one `tools.current_version` points at. `tool_not_found` for an unknown
/// (or removed -- AC8) name, checked directly against `tools` rather than
/// inferred from an empty version list.
pub async fn tool_history(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let name = arg_str(args, "name")?;
    let tool = state
        .db
        .get_tool(tenant.id, name.clone())
        .await?
        .ok_or_else(|| AppError::ToolNotFound(name.clone()))?;
    let versions = state.db.list_tool_versions(tenant.id, name.clone()).await?;
    let versions: Vec<Value> = versions
        .into_iter()
        .map(|v| {
            json!({
                "version": v.version,
                "created": v.created_at,
                "source_sha256": v.source_sha256,
                "current": v.version == tool.current_version,
            })
        })
        .collect();
    Ok(json!({
        "name": format!("{}.{}", tenant.namespace, name),
        "versions": versions,
    }))
}

/// `host.tool_rollback(name, version)` (requirement 4, AC2/AC4): moves
/// `current_version` to `version` and notifies every `Kind` (same
/// "eviction cost is a no-op for a kind with no such state" convention
/// `tool_remove`/republish already use) so the next unpinned call sees it.
pub async fn tool_rollback(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let name = arg_str(args, "name")?;
    let version = arg_i64(args, "version")?;
    match state.db.rollback_tool_version(tenant.id, name.clone(), version).await? {
        crate::db::RollbackOutcome::NotFound => Err(AppError::ToolNotFound(name)),
        crate::db::RollbackOutcome::OutOfRange { min, max } => {
            Err(AppError::VersionNotFound { requested: version, min, max })
        }
        crate::db::RollbackOutcome::Ok { .. } => {
            for k in state.kinds.all() {
                k.on_tool_changed(tenant.id, &name).await;
            }
            // PRD-mcphost-lineage-runtime-edge-writers R6: the restored
            // version's reads replace the replaced version's. Best-effort,
            // like the publish-time registration.
            if let Ok(Some(row)) = state.db.get_tool(tenant.id, name.clone()).await
                && let Err(e) =
                    crate::lineage::refresh_tool_publish_edges(state, tenant.id, &name, &row.kind, &row.spec).await
            {
                tracing::warn!(error = %e, tenant = %tenant.namespace, tool = %name, "failed to re-derive lineage edges after rollback");
            }
            Ok(json!({
                "name": format!("{}.{}", tenant.namespace, name),
                "version": version,
            }))
        }
    }
}

/// `host.tool_diff(name, from, to)` (requirement 8, P2/AC9): a unified diff
/// between two versions' own stored spec (pretty-printed JSON, since a spec
/// isn't always just a `source` string -- `echo`/`http` specs have no such
/// field at all).
pub async fn tool_diff(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let name = arg_str(args, "name")?;
    let from = arg_i64(args, "from")?;
    let to = arg_i64(args, "to")?;
    state
        .db
        .get_tool(tenant.id, name.clone())
        .await?
        .ok_or_else(|| AppError::ToolNotFound(name.clone()))?;
    let range = state.db.tool_version_range(tenant.id, name.clone()).await?;
    let (min, max) = range.unwrap_or((1, 1));
    let from_row = state
        .db
        .get_tool_version(tenant.id, name.clone(), from)
        .await?
        .ok_or(AppError::VersionNotFound { requested: from, min, max })?;
    let to_row = state
        .db
        .get_tool_version(tenant.id, name.clone(), to)
        .await?
        .ok_or(AppError::VersionNotFound { requested: to, min, max })?;
    let from_text = serde_json::to_string_pretty(&from_row.spec).unwrap_or_default();
    let to_text = serde_json::to_string_pretty(&to_row.spec).unwrap_or_default();
    let diff = crate::difftext::unified_diff(
        &from_text,
        &to_text,
        &format!("v{from}"),
        &format!("v{to}"),
    );
    Ok(json!({
        "name": format!("{}.{}", tenant.namespace, name),
        "from": from,
        "to": to,
        "diff": diff,
    }))
}

pub async fn tool_list(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    // PRD-mcphost-fields-projection-on-list-verbs R4: validated before any read.
    let fields = crate::paged::parse_fields("host.tool.list", args)?;
    let limit = match args.get("limit").filter(|v| !v.is_null()) {
        Some(_) => Some(crate::paged::resolve_limit(args, 1000, 1000)?),
        None => None,
    };
    let rows = state.db.list_tools(tenant.id).await?;
    // PRD-mcphost-python-dependency-policy requirement 6 (AC8): read fresh
    // from `tool_lock`, not the tool's immutable stored `spec` -- a daily
    // re-audit updates this count in place, with no republish, so this
    // must see that update on the very next `host.tool_list` (see
    // `deps::reaudit_once`).
    let advisory_counts = state
        .db
        .current_tool_lock_advisory_counts_for_tenant(tenant.id)
        .await?;
    let forked = state.db.forked_from_map(tenant.id).await?;
    let tools: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            // PRD-mcphost-python-kind-plain-env requirement 5 (AC7): this
            // is the "descriptor surface that returns a tool's parsed
            // spec" for a caller wanting to know a tool's env map --
            // `host.tool_list` already loads each row's full `spec`, so
            // this is a plain, additive read of it via the kind's own
            // `env_map`, empty (never omitted) for a kind or spec with
            // none.
            let env = state
                .kinds
                .get(&row.kind)
                .map(|kind| kind.env_map(&row.spec))
                .unwrap_or_default();
            // requirement 6 (AC8): 0 for a tool with no stored lock (not
            // `python`, or `python` with no requirements) -- never omitted.
            let advisories = advisory_counts.get(&row.name).copied().unwrap_or(0);
            let mut entry = json!({
                "name": format!("{}.{}", tenant.namespace, row.name),
                "kind": row.kind,
                "created_at": row.created_at,
                // PRD-mcphost-sharing requirement 1/AC9: an owner sees its
                // own tool's share state directly here -- `unshared_by` is
                // `"admin"` only when `admin.tool_unshare` (not the owner's
                // own `host.tool_unshare`) most recently forced it private.
                "visibility": row.visibility,
                "tags": row.tags,
                "tested_version": row.tested_version,
                "stale_test": row.tested_version != Some(row.current_version),
                "share_description": row.share_description,
                "unshared_by": row.unshared_by,
                "env": env,
                "advisories": advisories,
                // PRD-mcphost-shared-tool-spec-readback requirement 1/9
                // (AC2/AC9): the owner's own view of its share's spec-
                // exposure state -- `exposed_at`/`spec_reads` are `null`/`0`
                // until the owner's first `expose_spec: true` share,
                // never omitted either side of that.
                "expose_spec": row.expose_spec,
                "exposed_at": row.spec_exposed_unix.map(crate::state::rfc3339_from_unix),
                "spec_reads": row.spec_reads,
                // PRD-mcphost-tool-scopes-and-consent requirement 1: empty
                // means the tool requires only `mcp`, never omitted.
                "scopes": row.scopes,
                // PRD-mcphost-pii-tagging-and-log-redaction-v2 R1: the argument
                // names the host redacts from every persisted sink; `[]` when untagged.
                "pii_args": row.pii_args,
                // PRD-mcphost-scoped-tool-share R6: the `<owner>.<tool>` a fork
                // was copied from, `null` on a tool that is not a fork (never
                // omitted: the row keys and FIELDS are one set).
                "forked_from": forked.get(&row.name),
            });
            // PRD-mcphost-first-publish-real-kind requirement 5 (AC5):
            // `stub: true` on an echo-kind tool, absent (not `false`) for
            // every other kind -- same derivation as `tools/list`'s own
            // `_meta.stub`.
            if row.kind == "echo"
                && let Value::Object(map) = &mut entry
            {
                map.insert("stub".to_string(), json!(true));
            }
            entry
        })
        .collect();
    let mut tools = tools;
    let mut truncated = false;
    if let Some(rl) = &limit
        && tools.len() as i64 > rl.limit
    {
        tools.truncate(rl.limit as usize);
        truncated = true;
    }
    let mut out = json!({ "tools": tools });
    if truncated {
        out["truncated"] = json!(true);
    }
    if let Some(fields) = &fields {
        crate::paged::project_page(&mut out, "tools", fields);
    }
    if let Some(rl) = &limit {
        crate::paged::note_clamp(&mut out, rl);
    }
    Ok(out)
}

pub async fn tool_remove(
    state: &AppState,
    tenant: &Tenant,
    args: &Value,
) -> Result<Value, AppError> {
    let name = arg_str(args, "name")?;
    let removed = state.db.remove_tool(tenant.id, name.clone()).await?;
    if !removed {
        return Err(AppError::ToolNotFound(name));
    }
    // PRD-mcphost-code-tools-warm-pool AC3: same "killed before the
    // operation returns" guarantee as a republish, for an outright removal.
    for k in state.kinds.all() {
        k.on_tool_changed(tenant.id, &name).await;
    }
    // PRD-mcphost-schedules P0 requirement 1 / AC7: a tool remove disables
    // (never deletes -- `host.trigger.list` still shows the history) every
    // trigger set on it, reporting how many.
    let triggers_disabled = state.db.disable_triggers_for_tool(tenant.id, name.clone()).await?;
    // PRD-mcphost-lineage-runtime-edge-writers R6: a removed tool leaves no
    // edge in the tenant's graph, runtime edges included. Best-effort.
    if let Err(e) = crate::lineage::forget_tool(state, tenant.id, &name).await {
        tracing::warn!(error = %e, tenant = %tenant.namespace, tool = %name, "failed to drop lineage edges for removed tool");
    }
    Ok(json!({ "removed": name, "triggers_disabled": triggers_disabled }))
}

pub async fn tool_logs(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    let name = arg_str(args, "name")?;
    // PRD-mcphost-tool-test AC12: `host.spec_test`'s invocations are logged
    // under a per-kind synthetic bucket name (`__spec_test__.<kind>`),
    // never a `tools` row -- accept that bucket here too (for a currently
    // registered kind) so a tenant can read test-invocation logs back
    // through this same RPC rather than needing a second one. A tenant's
    // own published tool still satisfies the lookup on its own terms
    // either way, so this is purely additive.
    let is_test_bucket = name
        .strip_prefix("__spec_test__.")
        .is_some_and(|kind| state.kinds.get(kind).is_some());
    if !is_test_bucket && state.db.get_tool(tenant.id, name.clone()).await?.is_none() {
        return Err(AppError::ToolNotFound(name));
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(20)
        .clamp(1, 1000);
    let lines = state.db.tail_logs(tenant.id, name.clone(), limit).await?;
    Ok(json!({ "name": name, "lines": lines }))
}

/// PRD-mcphost-shared-tool-caller-usage requirement 2 (AC1/AC2/AC4/AC5/AC8):
/// the `by` breakdown path. `window` defaults to `"1d"` here (rather than
/// the legacy per-tenant `usage`'s `"24h"`) since every acceptance
/// criterion names day-granular windows and this is a wholly new response
/// shape with no pre-existing default to preserve.
/// The `by` values `host.usage` accepts; the descriptor's `by.enum`.
pub const USAGE_BY: &[&str] = &["tool", "caller", "end_user", "key"];

async fn usage_breakdown(state: &AppState, tenant: &Tenant, args: &Value, by: String) -> Result<Value, AppError> {
    if !USAGE_BY.contains(&by.as_str()) {
        return Err(AppError::InvalidArgs(format!(
            "by must be 'tool', 'caller', 'end_user', or 'key', got '{by}'"
        )));
    }
    let tool = arg_str_opt(args, "tool");
    let window = arg_str_opt(args, "window").unwrap_or_else(|| "1d".to_string());
    let secs = crate::state::parse_window_secs(&window);
    let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(1000).clamp(1, 1000);
    let cursor = arg_str_opt(args, "cursor");

    // PRD-mcphost-acting-for-in-ledger-and-audit R4: per delegated key.
    if by == "key" {
        let rows = state.db.usage_by_key(tenant.id, tool, secs).await?;
        return Ok(json!({
            "window": window,
            "by": by,
            "rows": rows.iter().take(limit as usize).map(|r| json!({
                "key": r.label,
                "label": r.label,
                "calls": r.calls,
                "errors": r.errors,
                "duration_ms": r.duration_ms,
                "bytes": r.bytes,
            })).collect::<Vec<_>>(),
            "cursor": Value::Null,
        }));
    }

    // Requirement 2: "by: 'caller' is valid only for shared tools" (AC4) --
    // checked here, before any aggregation runs, so a validation mistake
    // never depends on how much data happens to already exist.
    if by == "caller" {
        let name = tool.clone().ok_or_else(|| {
            AppError::InvalidArgs("by: 'caller' requires 'tool'".to_string())
        })?;
        let row = state
            .db
            .get_tool(tenant.id, name.clone())
            .await?
            .ok_or_else(|| AppError::ToolNotFound(name.clone()))?;
        if row.visibility == "private" {
            return Err(AppError::InvalidArgs(format!(
                "by: 'caller' requires tool '{name}' to be shared (visibility is 'private'); \
                 share it first with host.tool_share"
            )));
        }
    }

    let result = state
        .db
        .usage_breakdown(tenant.id, tool, by.clone(), secs, limit, cursor)
        .await?;
    Ok(json!({
        "window": window,
        "by": by,
        "rows": result.rows.iter().map(|r| json!({
            "key": r.key,
            "calls": r.calls,
            "errors": r.errors,
            "p95_ms": r.p95_ms,
            "bytes_out": r.bytes_out,
        })).collect::<Vec<_>>(),
        "cursor": result.next_cursor,
    }))
}

// ---- next-hint (PRD-mcphost-one-next-tool requirement 4) -------------------

/// Requirement 4: a static table keyed on the tool the tenant just
/// successfully called -- the chosen tool is never the one just called
/// (none of these entries map a tool to itself) and the caller
/// (`handler::maybe_attach_next_hint`) separately skips a chosen tool the
/// tenant has already used. `host.tool_share`'s own entry is
/// `host.msg.send`: `PRD-mcphost-invite-links` (the drafted
/// `host.invite.create` alternative) has not landed in this crate.
///
/// Requirement 6: every `why` here is one sentence, well under 120
/// characters, and names no internal identifier (tenant namespace, tool
/// spec field, error code).
const NEXT_HINT_TABLE: &[(&str, &str, &str)] = &[
    ("host.tool_publish", "host.tool_call", "Call it to see your new tool run for real."),
    (
        "host.tool_call",
        "host.tool_share",
        "Share it so a teammate or another tenant can call it too.",
    ),
    (
        "host.state.set",
        "host.trigger.set",
        "Run it automatically on a schedule instead of calling it by hand.",
    ),
    (
        "host.state.get",
        "host.table.create",
        "Store rows in a real table instead of loose key-value state.",
    ),
    (
        "host.state.list",
        "host.table.create",
        "Store rows in a real table instead of loose key-value state.",
    ),
    (
        "host.tool_share",
        "host.msg.send",
        "Message another agent now that you have something to share.",
    ),
    (
        "host.trigger.set",
        "host.runs.list",
        "See every run this schedule has kicked off.",
    ),
];

/// Requirement 4's own fallback: "any tool not in the table maps to
/// host.quickstart".
const NEXT_HINT_DEFAULT: (&str, &str) = ("host.quickstart", "See a filled-in example for your next tool.");

/// The `{tool, why}` pair for a tool that just succeeded -- pure, no I/O,
/// so `handler::maybe_attach_next_hint` can call it before deciding
/// whether the tenant's distinct-tool count and already-used set allow it
/// through.
pub fn next_hint_for(called: &str) -> (&'static str, &'static str) {
    NEXT_HINT_TABLE
        .iter()
        .find(|(from, _, _)| *from == called)
        .map(|(_, tool, why)| (*tool, *why))
        .unwrap_or(NEXT_HINT_DEFAULT)
}

/// PRD-mcphost-tool-call-host-verb-forward requirement 1 (AC6): every
/// `(from, tool, why)` row [`next_hint_for`] can return, for the
/// hint-parity test -- `next_hint_for` only ever answers one `called` at a
/// time, so a test that must walk every `tool` this host can ever suggest
/// needs the whole table, not a lookup.
pub fn next_hint_table() -> &'static [(&'static str, &'static str, &'static str)] {
    NEXT_HINT_TABLE
}

pub async fn usage(state: &AppState, tenant: &Tenant, args: &Value) -> Result<Value, AppError> {
    // AC6: `by` omitted keeps the pre-PRD per-tenant shape byte for byte --
    // every field below this point is unchanged from before this PRD.
    if let Some(by) = arg_str_opt(args, "by") {
        return usage_breakdown(state, tenant, args, by).await;
    }
    let window = arg_str_opt(args, "window").unwrap_or_else(|| "24h".to_string());
    let secs = crate::state::parse_window_secs(&window);
    let stats = state.db.usage(tenant.id, secs).await?;
    // PRD-mcphost-tenant-state requirement 5 / AC7: cumulative, not
    // windowed -- `state_bytes_used` sums the tenant's whole store right
    // now, the same total `admin.tenants`' own `state_bytes` (requirement
    // 8, P1) will report.
    let state_bytes = state.db.state_bytes_used(tenant.id).await?;
    // PRD-mcphost-run-result-overflow-to-state requirement 5 / AC6: the
    // slice of `state_bytes` above that's run-result parts, reported
    // separately so a `host.runs.purge` is visible here without also
    // moving the rest of a tenant's own state.
    let run_results_bytes = state.db.run_results_bytes(tenant.id).await?;
    // PRD-mcphost-sharing requirement 3 (AC5): `calls_by_others` (owner
    // side, keyed by caller namespace) and `calls_to_shared` (caller
    // side) -- windowed the same as every other figure in this response.
    let calls_by_others = state.db.calls_by_others(tenant.id, secs).await?;
    let calls_by_others: serde_json::Map<String, Value> = calls_by_others
        .into_iter()
        .map(|(ns, n)| (ns, json!(n)))
        .collect();
    let calls_to_shared = state.db.calls_to_shared(tenant.id, secs).await?;
    // PRD-mcphost-runs-and-jobs P0 requirement 7: `host.usage` gains
    // `jobs: {done, error, timeout, seconds}` -- same window as everything
    // else in this response.
    let jobs = state.db.jobs_usage(tenant.id, secs).await?;
    // PRD-mcphost-schedules P0 requirement 5: `host.usage` counts scheduled
    // runs the same window every other figure here uses.
    let scheduled = state.db.scheduled_usage(tenant.id, secs).await?;
    // PRD-mcphost-data-retention P1 requirement 5 (AC8): the retention
    // windows every tenant's data is subject to -- host-wide, not
    // per-tenant, since retention is a host policy (requirement 1).
    let retention_windows = state.db.retention_windows().await?;
    let retention_days: serde_json::Map<String, Value> = retention_windows
        .into_iter()
        .map(|(table, days)| (table, json!(days)))
        .collect();
    // PRD-mcphost-one-next-tool requirement 9 (AC9): a fixed 7-day window,
    // independent of this response's own `window`/`by` argument -- the AC's
    // own example ("Given seven days in which 10 hints were shown...")
    // pins this to a constant lookback, not whatever window the caller asked
    // the rest of the response to use.
    let (hints_shown_7d, hints_followed_7d) =
        state.db.hints_usage(tenant.id, now_unix() - 7 * 24 * 3600).await?;
    // PRD-mcphost-invite-links requirement 12 (AC11): a fixed 7-day
    // lookback, independent of this response's own `window`, same
    // "own constant window regardless of the rest of the response"
    // convention `hints_shown_7d`/`hints_followed_7d` above already use.
    let invites_usage = state.db.invites_usage_7d(tenant.id).await?;
    // PRD-mcphost-first-call-gift requirement 7 (AC7): host-wide, not
    // per-tenant -- same "a per-tenant call surfaces one host-wide
    // aggregate" shape `invites_usage_7d`'s own `k` above already uses.
    let (first_contact_total_7d, first_contact_with_note_7d) =
        state.db.first_contact_remember_counts_7d().await?;
    let remember_rate_7d = if first_contact_total_7d > 0 {
        first_contact_with_note_7d as f64 / first_contact_total_7d as f64
    } else {
        0.0
    };
    // PRD-mcphost-resume-tool R7.
    let resume_usage = crate::resume::usage_block(state, tenant.id, now_unix()).await?;
    let quota = data_quota_for(state, tenant).await?;
    // PRD-mcphost-usage-in-every-response R3: the same block every
    // successful result's `_meta.usage` carries, from the same function.
    let plan = crate::usage::plan_usage_snapshot(state, tenant, None).await?.to_json();
    // PRD-mcphost-sampling-from-tools R4: tokens `mcphost.sampling.ask` has
    // spent on the client's model since UTC midnight (counts only).
    let sampling_tokens_today = state
        .db
        .sampling_tokens_on(tenant.id, crate::state::utc_midnight_unix(now_unix()))
        .await?;
    Ok(json!({
        "window": window,
        "quota": quota,
        "plan": plan,
        "sampling_tokens_today": sampling_tokens_today,
        "calls": stats.calls,
        "errors": stats.errors,
        "p50_ms": stats.p50_ms,
        "p95_ms": stats.p95_ms,
        "state_bytes": state_bytes,
        "run_results_bytes": run_results_bytes,
        // PRD-mcphost-call-limits-honest AC8: `Db::usage` already counts
        // this from `error_class = "capacity"`; this handler just wasn't
        // forwarding it into the response envelope.
        "capacity_refusals": stats.capacity_refusals,
        // PRD-mcphost-call-cost-estimate requirement 6: dry runs
        // (`host.tool_call dry_run` / `host.estimate`) in this window --
        // counted apart from `calls`, which they never touch.
        "estimates": state.estimates.count(tenant.id, secs),
        // PRD-mcphost-refused-calls-write-ledger-row requirement 6.
        "refused": {"total": stats.refused_total, "by_code": stats.refused_by_code},
        "calls_by_others": calls_by_others,
        "calls_to_shared": calls_to_shared,
        "jobs": {
            "done": jobs.done,
            "error": jobs.error,
            "timeout": jobs.timeout,
            "cancelled": jobs.cancelled,
            "seconds": jobs.seconds,
        },
        // PRD-mcphost-schedules P0 requirement 5.
        "scheduled": {
            "done": scheduled.done,
            "error": scheduled.error,
            "timeout": scheduled.timeout,
            "cancelled": scheduled.cancelled,
            "skipped": scheduled.skipped,
            "seconds": scheduled.seconds,
        },
        "retention_days": retention_days,
        "hints": {
            "shown_7d": hints_shown_7d,
            "followed_7d": hints_followed_7d,
        },
        "invites": {
            "sent_7d": invites_usage.sent_7d,
            "accepted_7d": invites_usage.accepted_7d,
            "k": invites_usage.k,
        },
        "first_contact": {
            "remember_rate_7d": remember_rate_7d,
        },
        "resume": resume_usage,
    }))
}

pub async fn secret_set(
    state: &AppState,
    tenant: &Tenant,
    args: &Value,
) -> Result<Value, AppError> {
    let name = arg_str(args, "name")?;
    let value = arg_str(args, "value")?;
    // PRD-mcphost-secret-non-exfiltration-proof R1: `hosts` binds the secret
    // to the hosts it may be sent to; omitted keeps an existing binding,
    // `[]` clears it.
    let hosts: Option<Vec<String>> = match args.get("hosts") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let raw = item.as_str().unwrap_or_default();
                out.push(crate::leakguard::normalize_host(raw).ok_or_else(|| {
                    AppError::InvalidArgs(format!(
                        "hosts: '{raw}' is not a bare hostname (no scheme, port or path)"
                    ))
                })?);
            }
            Some(out)
        }
        Some(_) => return Err(AppError::InvalidArgs("hosts: must be an array of hostnames".into())),
    };

    // PRD-mcphost-end-user-identity requirement 2: the reserved secret name
    // `assertion_secret_rotate` alone writes to -- a tenant setting this
    // name directly would let it choose (and therefore know) its own
    // assertion secret, defeating "the secret value appears in neither
    // logs nor host.secret_list output" (AC11: only a rotation the host
    // itself generated is ever trustworthy as unguessable).
    if name == crate::enduser::ASSERTION_SECRET_NAME {
        return Err(AppError::InvalidArgs(format!(
            "name: '{name}' is reserved; use host.enduser.assertion_secret_rotate instead"
        )));
    }

    // PRD-mcphost-python-kind-plain-env requirement 3 (AC4), the symmetric
    // direction of `tool_publish`'s own env/secret collision check above: a
    // new secret name must not collide with any of this tenant's
    // already-published tools' `env` entries. Secrets are tenant-scoped
    // (not per-tool), so every one of this tenant's tools needs checking,
    // not just whichever tool happens to reference this secret name.
    let tools = state.db.list_tools(tenant.id).await?;
    for row in &tools {
        if let Some(kind) = state.kinds.get(&row.kind)
            && kind.env_map(&row.spec).contains_key(&name)
        {
            return Err(AppError::secret_collides_with_env(&name));
        }
    }

    // PRD-grand-loop-billing requirement 3: `secrets_max` enforcement,
    // same shape as `tool_publish`'s `tools_max` check above. A re-set of
    // an existing secret name must not count against the limit, same
    // rationale as a tool republish.
    let already_exists = state.db.list_secret_names(tenant.id).await?.contains(&name);
    if !already_exists {
        let plan = state.plans.get(&tenant.plan).ok_or_else(|| {
            AppError::Internal(format!(
                "tenant's plan '{}' is not in the loaded plan catalog",
                tenant.plan
            ))
        })?;
        let count = state.db.count_secrets(tenant.id).await?;
        if count >= plan.secrets_max {
            return Err(crate::billing::quota_exceeded(
                state,
                &tenant.plan,
                "secrets_max",
                plan.secrets_max,
                count,
                None,
            ));
        }
    }

    let (ct, nonce) = state.secrets.encrypt(&value)?;
    state
        .db
        .upsert_secret(tenant.id, name.clone(), ct, nonce)
        .await?;
    if let Some(hosts) = hosts {
        let stored = (!hosts.is_empty()).then_some(hosts);
        state.db.set_secret_hosts(tenant.id, name.clone(), stored).await?;
    }
    let bound = state.db.secret_hosts(tenant.id).await?.remove(&name);
    Ok(json!({ "name": name, "set": true, "hosts": bound.clone().unwrap_or_default(), "bound": bound.is_some() }))
}

pub async fn secret_list(state: &AppState, tenant: &Tenant) -> Result<Value, AppError> {
    let names = state.db.list_secret_names(tenant.id).await?;
    let bindings = state.db.secret_hosts(tenant.id).await?;
    // PRD-mcphost-secret-non-exfiltration-proof R1: `secrets` rows carry the
    // binding next to the name; `names` stays for existing readers.
    let secrets: Vec<Value> = names
        .iter()
        .map(|n| {
            let hosts = bindings.get(n).cloned().unwrap_or_default();
            json!({"name": n, "hosts": hosts, "bound": bindings.contains_key(n)})
        })
        .collect();
    Ok(json!({ "names": names, "secrets": secrets }))
}

/// AC19 / requirement 15: publish this tenant's `server.json` to the
/// configured registry API and serve it locally at
/// `/.well-known/mcp/<namespace>/server.json`. Refuses with a distinct
/// error when the feature flag is off (`AppError::RegistryDisabled`) or
/// this tenant's domain namespace has not been admin-verified
/// (`AppError::NamespaceUnverified`); a non-2xx from the registry API
/// propagates as `AppError::RegistryRejected`, which does NOT leave a
/// stale document being served (the DB write only happens after the
/// registry itself accepts it).
pub async fn registry_publish(
    state: &AppState,
    tenant: &Tenant,
    _args: &Value,
) -> Result<Value, AppError> {
    let registry = state.registry.as_ref().ok_or(AppError::RegistryDisabled)?;
    if !tenant.namespace_verified {
        return Err(AppError::NamespaceUnverified);
    }
    let domain_namespace = tenant
        .registry_namespace
        .clone()
        .ok_or(AppError::NamespaceUnverified)?;

    let endpoint_url = format!("{}/mcp", state.public_url.trim_end_matches('/'));
    let document =
        crate::registry::build_server_json(&domain_namespace, &tenant.display_name, &endpoint_url);

    let publish_url = format!("{}/v0/publish", registry.base_url.trim_end_matches('/'));
    let resp = state
        .http_client
        .post(&publish_url)
        .json(&document)
        .send()
        .await
        .map_err(|e| AppError::RegistryRejected(format!("request to registry API failed: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(AppError::RegistryRejected(format!(
            "registry API returned HTTP {status}"
        )));
    }

    state
        .db
        .upsert_registry_document(tenant.id, tenant.namespace.clone(), document.clone())
        .await?;

    Ok(json!({
        "namespace": tenant.namespace,
        "domain_namespace": domain_namespace,
        "well_known_url": format!(
            "{}/.well-known/mcp/{}/server.json",
            state.public_url.trim_end_matches('/'),
            tenant.namespace,
        ),
        "server_json": document,
        "registry_status": status.as_u16(),
    }))
}

crate::err_code! {
    pub COMPOSE_MAPPING_UNRESOLVED,
    code: "compose_mapping_unresolved", family: Compose, class: AgentFault, retryable: false,
    remedy: "Fix the mapping path named in data.field so it resolves against the inputs.",
}


/// The invalidation step: phase 1 marks, the teardown runs, phase 2 makes the
/// reason terminal and journals it, then one notice goes to the warn address.
async fn invalidate_external_unclaimed(
    state: &AppState,
    now: i64,
    windows: crate::retention::ExternalWindows,
    counts: &mut std::collections::BTreeMap<&'static str, i64>,
) -> Result<(), AppError> {
    let ids = state.db.mark_external_expiring(now, windows, crate::retention::EXPIRE_BATCH_SIZE).await?;
    state.db.run_external_phase_hook(&ids).await;
    for id in ids {
        teardown_expired_tenant(state, id).await;
        match state.db.finish_external_invalidation(id, now).await? {
            crate::db::InvalidationOutcome::Expired { idle_since_unix } => {
                *counts.entry("invalidated").or_default() += 1;
                send_invalidation_notice(state, (id, idle_since_unix), now, windows, counts).await?;
            }
            crate::db::InvalidationOutcome::ClaimedMeanwhile => {
                *counts.entry("claimed_during_invalidation").or_default() += 1;
            }
            crate::db::InvalidationOutcome::Gone => {}
        }
    }
    Ok(())
}

/// The notice: same address rule as the warn, the claim link kept valid
/// through the purge, never a credential. A double failure is journaled and
/// never blocks the invalidation.
async fn send_invalidation_notice(
    state: &AppState,
    (tenant_id, idle_since): (i64, i64),
    now: i64,
    windows: crate::retention::ExternalWindows,
    counts: &mut std::collections::BTreeMap<&'static str, i64>,
) -> Result<(), AppError> {
    let Some(address) = state.db.external_notice_address(tenant_id).await? else {
        return Ok(());
    };
    let purge_at = idle_since + (windows.window + windows.grace) * 86_400;
    if !state.db.extend_claim_token(tenant_id, purge_at).await? {
        let token = crate::claim::generate_claim_token();
        let fresh = WarnClaimToken {
            tenant_id,
            token_hash: hash_key(&token),
            token_plain: token,
            expires_unix: purge_at,
            bound_email: Some(address.clone()),
        };
        state.db.set_warn_claim_token(fresh).await?;
    }
    let Some(tenant) = state.db.find_tenant_by_id(tenant_id).await? else {
        return Ok(());
    };
    let Some(claim_url) = crate::claim::claim_url_for_tenant(&state.public_url, &tenant) else {
        return Ok(());
    };
    let purge_on = &crate::state::rfc3339_from_unix(purge_at)[..10];
    let mail = crate::claim::ExternalNoticeMail {
        to: &address,
        display_name: &tenant.display_name,
        purge_on,
        claim_url: &claim_url,
    };
    let message = crate::claim::external_notice_message(state, &mail);
    if let Err(e) = crate::claim::send_with_retry(state, message).await {
        let status = e.claim_email_status();
        if let Err(journal_err) = state.db.record_claim_email_failure(tenant_id, status).await {
            tracing::warn!(tenant = %tenant.namespace, error = %journal_err, "claim email failure journal write failed");
        }
        let event = LifecycleEvent {
            tenant_id,
            stage: "notice_failed",
            idle_since_unix: idle_since,
            status_code: status,
            created_unix: now,
        };
        state.db.record_lifecycle_event(event).await?;
        *counts.entry("notice_failed").or_default() += 1;
    }
    Ok(())
}

/// The purge step: tenants invalidated at least `grace` days ago and still
/// disabled go through `delete_tenant`'s body, journaled as
/// `tenant_purge_expired` in `admin_events` (which survives the cascade).
async fn purge_external_unclaimed(
    state: &AppState,
    windows: crate::retention::ExternalWindows,
    now: i64,
    counts: &mut std::collections::BTreeMap<&'static str, i64>,
) -> Result<(), AppError> {
    let due = state.db.external_purge_candidates(now, windows.grace, crate::retention::EXPIRE_BATCH_SIZE).await?;
    for namespace in due {
        let Some((deleted, _)) = state.db.delete_tenant_as(namespace, crate::retention::PURGE_ACTION).await? else {
            continue;
        };
        for k in state.kinds.all() {
            k.on_tenant_removed(deleted.id).await;
        }
        crate::admin::remove_tenant_tables(state, deleted.id);
        *counts.entry("purged").or_default() += 1;
    }
    Ok(())
}

/// The pre-floor backlog block: `count` and the three due stamps on every
/// sweep, plus the `dry_run` list (first 200 rows, never a key, secret or
/// address) on the first sweep that logs this policy.
async fn pre_floor_block(state: &AppState, windows: crate::retention::ExternalWindows) -> Result<Value, AppError> {
    let first = !state.db.external_block_logged().await?;
    let limit = if first { crate::retention::PRE_FLOOR_DRY_RUN_LIMIT as i64 } else { 0 };
    let pre = state.db.external_pre_floor(limit).await?;
    let (warn_day, expire_day, purge_day) = windows.stage_days();
    let mut block = json!({
        "count": pre.count,
        "warn_due_unix": pre.floor_unix + warn_day * 86_400,
        "invalidate_due_unix": pre.floor_unix + expire_day * 86_400,
        "purge_due_unix": pre.floor_unix + purge_day * 86_400,
    });
    if first {
        block["dry_run"] = pre
            .rows
            .iter()
            .map(|r| {
                json!({
                    "tenant_id": r.tenant_id,
                    "display_name": r.display_name,
                    "created_unix": r.created_unix,
                    "last_seen_unix": r.last_seen_unix,
                })
            })
            .collect();
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_header_validation() {
        assert_eq!(validate_synthetic_header(None), None);
        assert_eq!(validate_synthetic_header(Some("")), None);
        assert_eq!(
            validate_synthetic_header(Some("synthorg:run-a")),
            Some("synthorg:run-a".to_string())
        );
        assert_eq!(validate_synthetic_header(Some("operator")), Some("operator".to_string()));
        // Invalid input degrades to null (and logs a warning -- see the
        // integration test AC3 for the warning itself), never an error.
        assert_eq!(validate_synthetic_header(Some("Bad Label!")), None);
        assert_eq!(validate_synthetic_header(Some(" ")), None);
    }
}
