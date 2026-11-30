//! Tool execution kinds: the `Kind` trait and its registry.
//!
//! `mcphost` publishes tools of a *kind* (`echo` is the reference
//! implementation shipped here; REST-wrapper and code kinds are separate
//! PRDs that extend this crate's registry via `build_into`). A `Kind` knows
//! how to validate a tenant-supplied `spec`, describe the tool it produces
//! for `tools/list`, and execute a call against it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsonschema::error::{TypeKind, ValidationErrorKind};
use serde_json::{Map, Value, json};

use crate::budget::Verdict;
use contract::codes;

pub mod aliases;
pub mod chain;
pub mod conformance;
pub mod contract;
pub mod docs;
pub mod echo;
pub mod example;
pub mod http;
pub mod kinddoc;
pub mod outcomes;
pub mod infer;
pub mod jq;
pub mod js;
pub mod python;
pub mod python_lint;
pub mod secretenv;
pub mod wasm;

/// Error returned by a [`Kind`]'s methods. Distinct from the JSON-RPC error
/// the host ultimately answers with; `mcphost::errors` maps this onto that.
#[derive(Debug, thiserror::Error, Clone)]
pub enum KindError {
    #[error("invalid spec: {0}")]
    InvalidSpec(String),
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("execution failed: {0}")]
    Exec(String),
    /// A kind-specific structured error carrying a stable, machine-readable
    /// `code` its own PRD/acceptance criteria name directly (e.g.
    /// `host_not_allowed`, `upstream_status`, `template_error`) rather than
    /// this crate's generic `invalid_spec`/`args_invalid`/`internal`
    /// taxonomy. `data` is merged into the JSON-RPC error's `data` field
    /// (alongside `error_code`) so a caller can match extra fields like
    /// `retry_after_s` or `status` without parsing prose. The `http` kind
    /// (`mcphost::kinds::http`) is this variant's first user.
    #[error("{message}")]
    Structured {
        code: &'static str,
        message: String,
        data: Value,
    },
}

impl KindError {
    /// A [`KindError::Structured`] with no extra `data` fields beyond
    /// `error_code`.
    pub fn structured(code: &'static str, message: impl Into<String>) -> Self {
        Self::Structured {
            code,
            message: message.into(),
            data: Value::Null,
        }
    }

    /// A [`KindError::Structured`] carrying extra `data` fields (must be a
    /// JSON object; merged into the error's `data` alongside `error_code`).
    pub fn structured_with(code: &'static str, message: impl Into<String>, data: Value) -> Self {
        Self::Structured {
            code,
            message: message.into(),
            data,
        }
    }
}

/// JSON type name for a [`Value`], in the same vocabulary JSON Schema's
/// `type` keyword uses (`"integer"` distinct from `"number"`, matching
/// [`jsonschema`]'s own [`jsonschema::primitive_type::PrimitiveType`]
/// naming) -- so an `args_coercion` error's `actual_type` and
/// `expected_type` are directly comparable strings.
fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// JSON type name for a [`Value`] in plain JSON's own six-type vocabulary
/// (PRD-mcphost-spec-output-paths requirement 1's `got`) -- unlike
/// [`json_type_name`] above, every number is just `"number"`; JSON itself
/// has no separate "integer" type (that's a JSON-*Schema* distinction this
/// PRD's structured `invalid_spec.got` deliberately doesn't make, since
/// AC2's example -- `outputs.a: 5` -- names `got` as `"number"`, not
/// `"integer"`).
fn plain_json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// PRD-mcphost-python-kind-runtime requirement 1/AC3: the host's only
/// argument-type check across every kind is [`jsonschema`] validation at
/// call time -- there is no separate coercion step anywhere in this crate
/// (a kind's own module doc may say "schema-driven argument coercion", but
/// that always turns out to mean *schema inference*, never runtime type
/// coercion; args reach a kind's `call` exactly as the caller sent them).
/// This validation gate is therefore the `args_coercion` phase the AC
/// names: a call whose arguments don't match the published `args_schema`
/// fails here, before any kind-specific work (a sandbox spawn, an upstream
/// HTTP request, ...) even starts. Shared by every call site that runs
/// this same "validate args against the tool's schema" check --
/// `handler.rs`'s three `tools/call` pre-checks (which run ahead of
/// `Kind::call` for every kind, python included) and `kinds::python`'s own
/// `call`/`tool_run` (kept for direct `Kind::call` callers that bypass
/// `handler.rs`, e.g. the conformance suite) -- so every one of them
/// reports the same shape instead of `handler.rs`'s callers getting a bare
/// `e.to_string()` while python's direct callers got the full structure.
///
/// Names the failing top-level argument (the first JSON-pointer path
/// segment) and both types when the failure is a `type` mismatch; other
/// schema violations (pattern, enum, range, ...) still get `phase` +
/// `argument` but no `expected_type`/`actual_type`, since those keywords
/// don't name a single expected JSON type.
pub fn describe_args_error(err: &jsonschema::ValidationError<'_>) -> ArgsError {
    let path = err.instance_path.as_str();
    let mut segments = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty());
    let argument = segments.next().map(str::to_string);
    let field = path
        .trim_start_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let (expected_type, actual_type) = if let ValidationErrorKind::Type { kind } = &err.kind {
        let expected = match kind {
            TypeKind::Single(t) => t.to_string(),
            TypeKind::Multiple(bitmap) => (*bitmap)
                .into_iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(" or "),
        };
        (Some(expected), Some(json_type_name(&err.instance).to_string()))
    } else {
        (None, None)
    };
    ArgsError {
        phase: "args_coercion",
        instance_path: path.to_string(),
        argument,
        field,
        expected_type,
        actual_type,
        got: excerpt_of(&err.instance),
        docs: "host.tool_test",
        raw: err.to_string(),
    }
}

/// Longest `got` excerpt, in chars, before the trailing `…`.
const ARGS_GOT_MAX_CHARS: usize = 40;

fn excerpt_of(v: &Value) -> String {
    let text = serde_json::to_string(v).unwrap_or_default();
    if text.chars().count() > ARGS_GOT_MAX_CHARS {
        let head: String = text.chars().take(ARGS_GOT_MAX_CHARS).collect();
        format!("{head}…")
    } else {
        text
    }
}

/// One schema-invalid-argument failure: the single value both the wire
/// `data` ([`Serialize`]) and the human `message` ([`Self::message`]) are
/// rendered from, so the two cannot drift. `raw` is jsonschema's own text
/// and is never serialized.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ArgsError {
    pub phase: &'static str,
    pub instance_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_type: Option<String>,
    pub got: String,
    pub docs: &'static str,
    #[serde(skip)]
    pub raw: String,
}

impl ArgsError {
    /// The human message: names the field path, and for a `type` mismatch
    /// both types, the received excerpt and that nothing is coerced.
    pub fn message(&self) -> String {
        let dotted = self.instance_path.trim_start_matches('/').replace('/', ".");
        let prefix = if dotted.is_empty() {
            "args".to_string()
        } else {
            format!("args.{dotted}")
        };
        match (&self.expected_type, &self.actual_type) {
            (Some(expected), Some(actual)) => {
                let article = if expected.starts_with(['a', 'e', 'i', 'o', 'u']) {
                    "an"
                } else {
                    "a"
                };
                format!(
                    "{prefix}: expected {expected}, got {actual} ({got}); no coercion is applied — send {article} {expected} or change the schema",
                    got = self.got
                )
            }
            _ => format!("{prefix}: {}; see {}", self.raw, self.docs),
        }
    }

    /// The wire `data` object.
    pub fn data(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// PRD-mcphost-tool-test AC7: `host.spec_test` refuses a request naming more
/// than this many example invocations, before any of them run.
pub const MAX_TEST_INVOCATIONS: usize = 5;

/// PRD-mcphost-tool-test AC2: a `host.spec_test` invocation's exception
/// traceback is bounded to this many bytes (tail-capped, same convention as
/// `python::TOOL_RUN_CAP_BYTES`) so a runaway recursive traceback can't blow
/// up the JSON-RPC response.
pub const TEST_TRACEBACK_CAP_BYTES: usize = 8 * 1024;

/// Turns a per-invocation [`KindError`] from [`Kind::call`] into
/// `host.spec_test`'s per-invocation error detail (PRD-mcphost-tool-test
/// AC2): exception class and a bounded traceback excerpt when the kind's
/// own error carries them (today only `python`, via
/// `KindError::Structured { code: tool_exception, data, .. }` --
/// `kinds::python::map_envelope_error`), else just the error's own code and
/// message, so `echo`/`http` failures still report something rather than a
/// missing field.
pub fn describe_test_failure(err: &KindError) -> Value {
    match err {
        KindError::Structured {
            code,
            message,
            data,
        } => {
            let mut out = json!({"code": code, "message": message});
            if let Some(obj) = out.as_object_mut() {
                if let Some(exception_class) = data.get("exception_class") {
                    obj.insert("exception_class".to_string(), exception_class.clone());
                }
                if let Some(tb) = data.get("traceback").and_then(Value::as_str)
                    && !tb.is_empty()
                {
                    obj.insert(
                        "traceback".to_string(),
                        json!(python::cap_str_bytes(tb, TEST_TRACEBACK_CAP_BYTES)),
                    );
                }
            }
            out
        }
        KindError::InvalidArgs(m) => json!({"code": "args_invalid", "message": m}),
        KindError::InvalidSpec(m) => json!({"code": "invalid_spec", "message": m}),
        KindError::Exec(m) => json!({"code": "exec_error", "message": m}),
    }
}

/// `host.spec_test`'s shared execution core (PRD-mcphost-tool-test AC8): runs
/// each of `invocations` through the exact same [`Kind::call`] entry point a
/// published call dispatches to via `handler::call_published_tool` -- not a
/// second, weaker profile -- under the same per-call `timeout`. `ctx_factory`
/// builds a fresh [`CallCtx`] per invocation (so each gets its own deadline);
/// callers should set `test_mode: true` on it so a kind that renders a
/// request (`http`) echoes it back same as `host.tool_test`/`host.bridge_test`.
///
/// A per-invocation failure (an exception, an upstream error, a timeout) is
/// captured as `{"ok": false, ...}` in that invocation's own slot (AC2) --
/// it never aborts the remaining invocations, and this function itself never
/// returns an `Err`: the caller's overall JSON-RPC call succeeds regardless
/// of how many invocations failed.
pub async fn run_spec_test(
    kind: &Arc<dyn Kind>,
    spec: &Value,
    invocations: &[Value],
    timeout: Duration,
    mut ctx_factory: impl FnMut() -> CallCtx,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(invocations.len());
    for args in invocations {
        let ctx = ctx_factory();
        let start = Instant::now();
        let outcome = tokio::time::timeout(timeout, kind.call(spec, args.clone(), &ctx)).await;
        let duration_ms = start.elapsed().as_millis() as i64;
        out.push(match outcome {
            Ok(Ok(output)) => json!({"ok": true, "output": output, "duration_ms": duration_ms}),
            Ok(Err(e)) => {
                let mut v = json!({"ok": false, "duration_ms": duration_ms});
                if let (Some(obj), Value::Object(err_fields)) =
                    (v.as_object_mut(), describe_test_failure(&e))
                {
                    obj.extend(err_fields);
                }
                v
            }
            Err(_elapsed) => json!({
                "ok": false,
                "duration_ms": duration_ms,
                "code": "call_timeout",
                "message": format!(
                    "invocation exceeded the {}s deadline",
                    timeout.as_secs()
                ),
            }),
        });
    }
    out
}

// ---- result envelope contract (PRD-mcphost-result-envelope-contract) ------
//
// A spec that declares `outputs` (field names its tool promises to emit)
// gets those fields promoted to `result.payload.<field>` regardless of kind
// or how deep the tool's own response nests them -- the class of defect the
// PRD's Problem statement measured: a working tool scored half-credit
// because its judge's gold check looked for a field at a path the tool
// never populated.

/// One level of common API-response wrapping a declared field is searched
/// under, beyond the source object's own top level (requirement 2, `http`).
pub(crate) const ENVELOPE_WRAPPER_KEYS: [&str; 3] = ["data", "result", "response"];

/// Finds `field` in `source`: at its top level, or nested one level inside
/// `wrapper_keys` -- `Some(&ENVELOPE_WRAPPER_KEYS)` for requirement 2's
/// `http` promotion (`data`/`result`/`response` only, an upstream REST
/// response's own common shapes), `None` for requirement 3's `python`
/// promotion (any single nested object key -- AC2's own example wraps
/// `diagnosis` in `analysis`, a key with no fixed name to enumerate, since
/// a python tool's return shape is the tool author's own code, not a
/// third-party API's). `None` (not found) when the field is at neither
/// depth.
fn find_declared_field<'a>(
    source: &'a Value,
    field: &str,
    wrapper_keys: Option<&[&str]>,
) -> Option<&'a Value> {
    let obj = source.as_object()?;
    if let Some(v) = obj.get(field) {
        return Some(v);
    }
    match wrapper_keys {
        Some(keys) => {
            for wrapper in keys {
                if let Some(v) = obj
                    .get(*wrapper)
                    .and_then(|w| w.as_object())
                    .and_then(|w| w.get(field))
                {
                    return Some(v);
                }
            }
        }
        None => {
            for wrapper_val in obj.values() {
                if let Some(v) = wrapper_val.as_object().and_then(|w| w.get(field)) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Requirement 2, AC1: promotes every `declared` field found in `source` --
/// at its top level or nested one level inside `data`/`result`/`response`
/// -- into `payload`, skipping any field already present there (a tool that
/// already places a field correctly is unchanged -- Migration/compatibility:
/// additive, existing nested shapes stay). A no-op when `declared` is
/// empty, so a tool with no declared outputs sees no envelope changes at
/// all. Used by the `http` kind, whose body is a third-party upstream's own
/// response shape (see [`find_declared_field`]'s doc for why `python` uses
/// [`promote_declared_outputs_any_wrapper`] instead).
pub fn promote_declared_outputs(payload: &mut Map<String, Value>, source: &Value, declared: &[String]) {
    promote_declared_outputs_with(payload, source, declared, Some(&ENVELOPE_WRAPPER_KEYS));
}

/// Requirement 3, AC2: same as [`promote_declared_outputs`], but searches
/// one level deep under *any* key, not just `data`/`result`/`response` --
/// the `python` kind's tool code returns its own shape, so there is no
/// fixed set of "common wrapper" names to check.
pub fn promote_declared_outputs_any_wrapper(
    payload: &mut Map<String, Value>,
    source: &Value,
    declared: &[String],
) {
    promote_declared_outputs_with(payload, source, declared, None);
}

fn promote_declared_outputs_with(
    payload: &mut Map<String, Value>,
    source: &Value,
    declared: &[String],
    wrapper_keys: Option<&[&str]>,
) {
    for field in declared {
        if payload.contains_key(field) {
            continue;
        }
        if let Some(v) = find_declared_field(source, field, wrapper_keys) {
            payload.insert(field.clone(), v.clone());
        }
    }
}

/// Requirement 4: `host.tool_test`'s per-declared-field report -- which
/// fields the contract path (`result.payload.<field>`) actually carries
/// after a real call, and which are missing (the defect that docks a
/// caller's judge half-credit, per the Problem statement). `payload` is
/// whatever [`Kind::payload_from_call_result`] located, `None` when this
/// kind's result had no `payload` at all. Returns `None` when `declared` is
/// empty -- a tool with no declared outputs gets no envelope section.
///
/// `missing` itself stays the plain list of field names it always was
/// (PRD-mcphost-spec-output-paths requirement 9: every existing
/// `tests/envelope_ac*.rs` assertion on that shape keeps passing unchanged).
/// The same PRD's requirement 5 -- telling the publisher *where* a missing
/// field was actually seen -- is additive: `missing_detail` carries one
/// entry per missing field, `{"name", "path"}` when that entry declared an
/// explicit path (the path that was tried and came up empty), or
/// `{"name", "seen_at"}` (up to three candidate paths, omitted entirely when
/// none are found) for a bare-name entry, searched via
/// [`find_seen_at`] against `seen_at_source` -- the un-promoted body
/// ([`Kind::source_for_output_search`]), not `payload`, so a hint like
/// `$.json.ingestion_status` isn't itself dulled by the same wrapper-search
/// depth limit that missed the field in the first place.
pub fn envelope_report(
    declared: &[OutputDecl],
    payload: Option<&Value>,
    seen_at_source: Option<&Value>,
) -> Option<Value> {
    if declared.is_empty() {
        return None;
    }
    let mut found = Vec::new();
    let mut missing = Vec::new();
    let mut missing_detail = Vec::new();
    for decl in declared {
        let present = payload
            .and_then(|p| p.as_object())
            .is_some_and(|p| p.contains_key(&decl.name));
        if present {
            found.push(decl.name.clone());
        } else {
            missing.push(decl.name.clone());
            let mut detail = json!({"name": decl.name});
            if let Some(obj) = detail.as_object_mut() {
                match &decl.path {
                    Some(path) => {
                        obj.insert("path".to_string(), json!(path.as_str()));
                    }
                    None => {
                        if let Some(source) = seen_at_source {
                            let hints = find_seen_at(source, &decl.name, 3, 3);
                            if !hints.is_empty() {
                                obj.insert("seen_at".to_string(), json!(hints));
                            }
                        }
                    }
                }
            }
            missing_detail.push(detail);
        }
    }
    let green = missing.is_empty();
    Some(json!({
        "declared": declared.iter().map(|d| d.name.clone()).collect::<Vec<_>>(),
        "found_at_contract_path": found,
        "missing": missing,
        "missing_detail": missing_detail,
        "green": green,
    }))
}

// ---- declared-output paths (PRD-mcphost-spec-output-paths) ----------------
//
// `outputs` may name a plain field (promoted via the wrapper search above,
// unchanged -- non-goal 2) or pair a field with a `Path` saying exactly
// where to read it from the upstream/return body, closing the class of
// defect where a declared field sits one key deeper than the wrapper search
// looks (the map form the Problem statement's recorded sessions reached for
// on their own).

/// One `outputs` entry, normalized from either wire form (a bare name in a
/// list, or a name/path pair in a map) by [`normalize_outputs`]. `path` is
/// `None` for a list entry -- it keeps today's wrapper-search promotion
/// (requirement 2); `Some` for a map entry -- requirement 4 reads exactly
/// that path from the source body instead of searching.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputDecl {
    pub name: String,
    pub path: Option<Path>,
}

/// One segment of a [`Path`]: a dotted object key or a bracketed array
/// index.
#[derive(Debug, Clone, PartialEq)]
enum PathSegment {
    Key(String),
    Index(usize),
}

/// A parsed `$.a.b[0].c`-style path (requirement 3): `$` followed by zero or
/// more `.<key>` / `[<uint>]` segments. Deliberately not a general JSONPath
/// engine (non-goal 1) -- [`Path::parse`] rejects a wildcard, filter, or
/// recursive-descent expression by name rather than silently misreading it.
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    raw: String,
    segments: Vec<PathSegment>,
}

/// Why a candidate path string was rejected (requirement 3 / AC8): named
/// separately from a generic "malformed" so the error message can say
/// exactly which unsupported JSONPath feature was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathParseError {
    Wildcard,
    Filter,
    RecursiveDescent,
    Malformed,
}

impl PathParseError {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            PathParseError::Wildcard => "uses a wildcard",
            PathParseError::Filter => "uses a filter expression",
            PathParseError::RecursiveDescent => "uses recursive descent",
            PathParseError::Malformed => "is not a valid path",
        }
    }
}

impl Path {
    /// Requirement 3: parses `raw` as `$` followed by zero or more
    /// `.<key>` / `[<uint>]` segments. A key is restricted to
    /// alphanumeric/`_`/`-` (every recorded fixture's field names, and every
    /// JSON object key this crate's own kinds produce, fit that set); a
    /// bracketed segment must be a non-negative integer. Anything else --
    /// `[*]`, `.*`, `[?...]`, `..` (recursive descent), or a string that
    /// doesn't start with `$` -- is rejected with the specific reason AC8
    /// wants named.
    /// PRD-mcphost-composition requirement 4: `chain`'s step-argument
    /// mapping paths (`$.prev.result.payload.x`, `$.steps[i]...`,
    /// `$.input.x`) use this exact grammar, so `chain.rs` parses them with
    /// this same `Path::parse` rather than a second implementation.
    /// `pub(crate)` rather than private for that reason.
    pub(crate) fn parse(raw: &str) -> Result<Path, PathParseError> {
        let rest = raw.strip_prefix('$').ok_or(PathParseError::Malformed)?;
        if rest.contains("[*]") || rest.contains(".*") {
            return Err(PathParseError::Wildcard);
        }
        if rest.contains("[?") {
            return Err(PathParseError::Filter);
        }
        if rest.contains("..") {
            return Err(PathParseError::RecursiveDescent);
        }
        let bytes = rest.as_bytes();
        let mut i = 0;
        let mut segments = Vec::new();
        while i < bytes.len() {
            match bytes[i] {
                b'.' => {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                        i += 1;
                    }
                    let key = &rest[start..i];
                    if key.is_empty()
                        || !key
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        return Err(PathParseError::Malformed);
                    }
                    segments.push(PathSegment::Key(key.to_string()));
                }
                b'[' => {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b']' {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err(PathParseError::Malformed);
                    }
                    let idx: usize = rest[start..i]
                        .parse()
                        .map_err(|_| PathParseError::Malformed)?;
                    segments.push(PathSegment::Index(idx));
                    i += 1;
                }
                _ => return Err(PathParseError::Malformed),
            }
        }
        Ok(Path {
            raw: raw.to_string(),
            segments,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Requirement 4: walks `source` by this path's segments, returning
    /// `None` (rather than an error) the moment a segment doesn't resolve --
    /// the caller (http's `call`, [`envelope_report`]'s `missing` detail)
    /// treats "not found" as the ordinary, expected outcome of a path the
    /// upstream didn't populate this time.
    pub fn resolve<'a>(&self, source: &'a Value) -> Option<&'a Value> {
        let mut cur = source;
        for seg in &self.segments {
            cur = match seg {
                PathSegment::Key(k) => cur.as_object()?.get(k)?,
                PathSegment::Index(i) => cur.as_array()?.get(*i)?,
            };
        }
        Some(cur)
    }
}

// ---- result envelope: declared outputs (shared by every kind) -------------

/// Requirement 3: promotes `declared` output fields into `result.payload`
/// for a python tool's own returned value -- the same contract `http`'s
/// `call` applies to its response body (requirement 2), but starting from a
/// value that (unlike `http`'s always-object body) may be a bare
/// scalar/list/string. A no-op (returns `value` unchanged) when `declared`
/// is empty, so a tool with no declared outputs sees no envelope changes at
/// all (Migration/compatibility: additive).
///
/// AC2: an object return gets `payload` alongside its existing top-level
/// fields, mirroring the whole value plus any promoted (nested-one-level)
/// field -- same shape `http`'s `body`+`payload` pair already has.
///
/// AC3: a bare scalar/list has no object keys to search, so the whole
/// value is promoted to the *first* declared field, with a structured
/// `_envelope_warning` naming the scalar promotion rather than silently
/// guessing which declared field the raw value represents.
///
/// PRD-mcphost-surface-fluidity requirement 5 (Goal 4, AC6): `declared`'s
/// own `path` (when an entry came from the map form) is now read here, not
/// just parsed -- [`apply_output_decls`] resolves it directly against
/// the tool's return value, the same grammar and the same envelope report
/// (`host.tool_test`'s `found_at_contract_path`/`missing`) `http`'s `call`
/// already gets from it (closes mcphost-spec-output-paths requirement 7,
/// whose non-goal 3 deferred exactly this). A bare-name entry (`path: None`)
/// is unaffected -- it still falls through to the same any-wrapper search
/// `apply_output_decls` runs for a path-less declaration, identical to
/// [`super::promote_declared_outputs_any_wrapper`]'s old behavior.
pub fn apply_declared_outputs(value: Value, declared: &[OutputDecl]) -> Value {
    if declared.is_empty() {
        return value;
    }
    let names: Vec<String> = declared.iter().map(|d| d.name.clone()).collect();
    match value {
        Value::Object(obj) => {
            let source = Value::Object(obj.clone());
            let mut payload_map = obj.clone();
            apply_output_decls(&mut payload_map, &source, declared, None);
            let mut out = obj;
            out.insert("payload".to_string(), Value::Object(payload_map));
            Value::Object(out)
        }
        other => {
            let first = names[0].clone();
            let type_name = plain_json_type_name(&other);
            let mut payload_map = Map::new();
            payload_map.insert(first.clone(), other.clone());
            payload_map.insert(
                "_envelope_warning".to_string(),
                json!(format!(
                    "tool returned a bare {type_name} but declares outputs {names:?}; the \
                     whole value was promoted to '{first}' since there are no object keys to \
                     match the rest against -- return an object with matching keys instead"
                )),
            );
            json!({"value": other, "payload": Value::Object(payload_map)})
        }
    }
}

// ---- unknown spec field rejection (PRD-mcphost-spec-unknown-field-rejection) ---
//
// `host.tool_publish`/`host.spec_test` both call [`check_unknown_spec_field`]
// right before `Kind::validate_all`, so a spec key no kind understands is
// refused before any parsing, gating, or storage happens -- the silent
// no-op (`write_table` on a python spec) this PRD exists to close.

/// Spec fields accepted on every kind's spec regardless of its own
/// [`Kind::known_spec_fields`] -- `reads: [table, ...]`
/// (`lineage::register_tool_publish`) is read directly off the raw spec by
/// every kind, not owned by any one kind's own parser, so it would
/// otherwise look "unknown" on every kind it's used with.
///
/// `outputs` is universal because the result-envelope projection
/// ([`apply_declared_outputs`]) is kind-independent: every kind's call
/// result carries `result.payload.<field>` for each declared field. The
/// server's MCP `instructions` sentence about it is rendered from this list
/// by [`outputs_envelope_instruction`], never hand-written, so the text
/// cannot name a spec field a kind refuses.
pub const UNIVERSAL_SPEC_FIELDS: &[&str] = &[DESCRIPTION_FIELD, OUTPUTS_FIELD, "reads", "ui"];

/// The spec field that carries a published tool's `tools/list` description.
/// Universal so a spec written for the python kind (which reads it itself)
/// publishes unchanged on every kind.
pub const DESCRIPTION_FIELD: &str = "description";

/// `descriptor.description` replaced by the spec's own non-empty
/// `description` string -- for kinds that do not read the field themselves
/// (a kind listing it in [`Kind::known_spec_fields`] keeps its own handling).
pub fn apply_spec_description(kind: &dyn Kind, spec: &Value, descriptor: &mut ToolDescriptor) {
    if kind.known_spec_fields().contains(&DESCRIPTION_FIELD) {
        return;
    }
    if let Some(text) = spec.get(DESCRIPTION_FIELD).and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        descriptor.description = text.to_string();
    }
}

/// The spec field that declares a tool's `result.payload.<field>` names.
pub const OUTPUTS_FIELD: &str = "outputs";

/// Every registered kind (sorted by name) whose accepted spec-field set --
/// [`Kind::known_spec_fields`] plus [`UNIVERSAL_SPEC_FIELDS`], exactly what
/// [`check_unknown_spec_field`] accepts -- contains `field`.
pub fn kinds_accepting_spec_field(registry: &KindRegistry, field: &str) -> Vec<&'static str> {
    let universal = UNIVERSAL_SPEC_FIELDS.contains(&field);
    registry
        .all()
        .filter(|k| universal || k.known_spec_fields().contains(&field))
        .map(|k| k.name())
        .collect()
}

/// The `outputs` entry of `spec`, normalized: empty when absent, the
/// [`normalize_outputs`] shape error when malformed. Shared by every kind
/// that has no spec struct of its own to carry the field (`echo`, `chain`).
pub fn spec_declared_outputs(spec: &Value) -> Result<Vec<OutputDecl>, KindError> {
    match spec.get(OUTPUTS_FIELD) {
        None => Ok(Vec::new()),
        Some(value) => normalize_outputs(value),
    }
}

/// The "Result envelope contract" sentence of the server's MCP
/// `instructions`, GENERATED from the kind registry: the spec field name is
/// [`OUTPUTS_FIELD`] and the claimed scope ("for every kind", or the exact
/// kind list when a kind refuses the field) is computed from
/// [`kinds_accepting_spec_field`] (when it is not every kind, the exact kind
/// list is named), so the text and the registry cannot disagree (the `outputs`-rejected-on-echo incident).
pub fn outputs_envelope_instruction(registry: &KindRegistry) -> String {
    let accepting = kinds_accepting_spec_field(registry, OUTPUTS_FIELD);
    let every = accepting.len() == registry.all().count();
    let scope = if every {
        // No kind list on the happy path: instructions must never steer to
        // `echo` (tests/firstpub_ac06), and "every" is what the registry says.
        "for every kind".to_string()
    } else {
        format!("for these kinds only ({})", accepting.join(", "))
    };
    format!(
        "Result envelope contract: when a spec declares `{OUTPUTS_FIELD}` (field names its tool \
         emits, or a map from field name to the exact `$.a.b[0].c`-style path to read it from), \
         each is readable at `result.payload.<field>` {scope}, regardless of how deep the \
         tool's own response nests it -- run `host.tool_test` before publishing to see which \
         declared fields your implementation buries. "
    )
}

/// Requirement 1's Levenshtein `did_you_mean`: the single nearest field in
/// `known` within [`MAX_DID_YOU_MEAN_SPEC_FIELD_DISTANCE`] edits, nearest
/// first (ties broken by `known`'s own order) -- `None` when nothing is
/// close enough to be worth suggesting.
const MAX_DID_YOU_MEAN_SPEC_FIELD_DISTANCE: usize = 2;

fn nearest_known_field(field: &str, known: &[&'static str]) -> Option<&'static str> {
    known
        .iter()
        .map(|k| (crate::errors::levenshtein(field, k), *k))
        .filter(|(d, _)| *d <= MAX_DID_YOU_MEAN_SPEC_FIELD_DISTANCE)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

/// Requirement 1 (AC1/AC2/AC3): the first top-level key in `spec` that
/// isn't in `kind.known_spec_fields()` (and isn't a
/// [`UNIVERSAL_SPEC_FIELDS`] entry) fails `unknown_spec_field`, naming the
/// field, this kind's own known fields (`data.known`), which OTHER
/// registered kinds accept it (`data.valid_for`, requirement 5 -- omitted
/// when none do), and a Levenshtein near-miss (`data.did_you_mean`,
/// omitted when none is close enough). `None` when every key is known, or
/// when `spec` isn't a JSON object at all (that shape failure is each
/// kind's own `validate`/`validate_all` to report, not this check's).
/// Keys are walked in `spec`'s own serialized order (`serde_json::Map`
/// without the `preserve_order` feature sorts keys), so "the first
/// unknown" is deterministic even though it isn't necessarily the order
/// the caller wrote them in.
pub fn check_unknown_spec_field(kind: &dyn Kind, spec: &Value, registry: &KindRegistry) -> Option<KindError> {
    let obj = spec.as_object()?;
    let known = kind.known_spec_fields();
    // PRD-mcphost-publish-schema-from-registry requirement 3: the list
    // this rejection names is the same set `host.tool_publish`'s per-kind
    // schema branch publishes as `properties` -- `known_spec_fields()` plus
    // `UNIVERSAL_SPEC_FIELDS`, sorted -- so client and server never differ.
    let mut listed: Vec<&'static str> = known.to_vec();
    for universal in UNIVERSAL_SPEC_FIELDS {
        if !listed.contains(universal) {
            listed.push(universal);
        }
    }
    listed.sort_unstable();
    for key in obj.keys() {
        let key = key.as_str();
        if known.contains(&key) || UNIVERSAL_SPEC_FIELDS.contains(&key) {
            continue;
        }
        let valid_for: Vec<&'static str> = registry
            .all()
            .filter(|k| k.name() != kind.name())
            .filter(|k| k.known_spec_fields().contains(&key))
            .map(|k| k.name())
            .collect();
        let did_you_mean = nearest_known_field(key, known);
        let message = format!(
            "'{key}' is not a {} spec field; known: {}",
            kind.name(),
            listed.join(", "),
        );
        let mut data = json!({"field": key, "kind": kind.name(), "known": listed});
        if let Some(obj) = data.as_object_mut() {
            if !valid_for.is_empty() {
                obj.insert("valid_for".to_string(), json!(valid_for));
            }
            if let Some(did_you_mean) = did_you_mean {
                obj.insert("did_you_mean".to_string(), json!(did_you_mean));
            }
        }
        return Some(KindError::structured_with(UNKNOWN_SPEC_FIELD, message, data));
    }
    check_ui_spec(obj.get("ui")?)
}

/// PRD-mcphost-form-tool R1: the `ui` spec field's sub-fields. A key outside
/// [`crate::form_page::UI_FIELDS`] fails `unknown_spec_field` naming it
/// (`data.field = "ui.<key>"`); a known key of the wrong type or over its
/// cap fails `invalid_spec`.
fn check_ui_spec(ui: &Value) -> Option<KindError> {
    let known: Vec<&str> = crate::form_page::UI_FIELDS.iter().map(|(n, _, _)| *n).collect();
    let Some(obj) = ui.as_object() else {
        return Some(invalid_spec_error("ui", json_type_name(ui), "an object", json!({"form": true})));
    };
    for key in obj.keys() {
        if !known.contains(&key.as_str()) {
            let message = format!("'{key}' is not a ui spec field; known: {}", known.join(", "));
            return Some(KindError::structured_with(
                UNKNOWN_SPEC_FIELD,
                message,
                json!({"field": format!("ui.{key}"), "kind": "ui", "known": known}),
            ));
        }
    }
    for (name, ty, max) in crate::form_page::UI_FIELDS {
        let Some(value) = obj.get(*name) else { continue };
        let ok = match *ty {
            "boolean" => value.is_boolean(),
            _ => value.is_string(),
        };
        if !ok {
            return Some(invalid_spec_error(format!("ui.{name}"), json_type_name(value), &format!("a {ty}"), json!(null)));
        }
        if let (Some(max), Some(s)) = (max, value.as_str())
            && s.chars().count() > *max
        {
            return Some(invalid_spec_error(
                format!("ui.{name}"),
                "a longer string",
                &format!("at most {max} characters"),
                json!("Recorded, thanks"),
            ));
        }
    }
    None
}

/// The JSON type word a "received <type>" suffix names.
pub fn json_type_word(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Null => "null",
        Value::Object(_) => "object",
    }
}

/// PRD-mcphost-refusals-name-their-cause R5: `invalid_spec` for a value at
/// `site` (`spec`, `spec.steps[0]`, ...) of the wrong JSON type. The message is
/// `invalid spec: <site>: <requirement>, received <type>`; `data.received_type`
/// carries the same word beside the `field`/`expected` every shape error has.
pub fn wrong_json_type(site: &str, requirement: &str, got: &Value) -> KindError {
    let received = json_type_word(got);
    KindError::structured_with(
        crate::errors::INVALID_SPEC,
        format!("invalid spec: {site}: {requirement}, received {received}"),
        json!({"field": site, "expected": format!("{requirement}, received {received}"), "received_type": received}),
    )
}

/// [`wrong_json_type`] for a value that must be a JSON object.
pub fn not_a_json_object(site: &str, got: &Value) -> KindError {
    wrong_json_type(site, "must be a JSON object", got)
}

/// Requirement 1's structured `invalid_spec` shape: `field` (a dotted path),
/// `got` (the JSON type found there), `expected` (a plain phrase), `example`
/// (one accepted value) -- message `invalid spec: <field>: expected
/// <expected>, got <got>; e.g. <example>`. Used both by [`spec_parse_error`]
/// (a whole-struct deserialize failure) and [`normalize_outputs`] (an
/// `outputs` entry with the wrong shape).
fn invalid_spec_error(field: impl Into<String>, got: &str, expected: &str, example: Value) -> KindError {
    let field = field.into();
    let message = format!(
        "invalid spec: {field}: expected {expected}, got {got}; e.g. {}",
        serde_json::to_string(&example).unwrap_or_default()
    );
    KindError::structured_with(
        crate::errors::INVALID_SPEC,
        message,
        json!({"field": field, "got": got, "expected": expected, "example": example}),
    )
}

/// Same shape as [`invalid_spec_error`], but for requirement 3's path-syntax
/// rejections, whose message follows the "path "..." uses a wildcard;
/// supported: ..." phrasing the PRD's own user story spells out verbatim,
/// rather than the generic "expected X, got Y" template (there is no
/// meaningful "got" type distinct from "string" once a field has already
/// passed [`normalize_outputs`]'s own type check).
fn invalid_path_error(field: impl Into<String>, raw_path: &str, reason: &'static str) -> KindError {
    let field = field.into();
    let expected = "dotted keys and integer indices, e.g. \"$.items[0].ok\"";
    let example = json!("$.items[0].ok");
    let message = format!(
        "invalid spec: {field}: path \"{raw_path}\" {reason}; supported: {expected}"
    );
    KindError::structured_with(
        crate::errors::INVALID_SPEC,
        message,
        json!({"field": field, "got": "string", "expected": expected, "example": example}),
    )
}

/// Requirement 2/3: turns a raw `outputs` [`Value`] (as received on the
/// wire, before this function nothing has checked its shape beyond "valid
/// JSON") into normalized [`OutputDecl`]s. Accepts either a list of field
/// name strings (today's only form, unchanged -- entries get `path: None`)
/// or an object mapping each field name to a path string (requirement 2).
/// Every other shape -- a list entry that isn't a string, a map value that
/// isn't a string, or the top-level value being neither a list nor an
/// object -- is rejected with [`invalid_spec_error`]; a path string that
/// doesn't parse is rejected with [`invalid_path_error`] naming
/// `outputs.<name>` (requirement 3).
pub fn normalize_outputs(value: &Value) -> Result<Vec<OutputDecl>, KindError> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(name) => out.push(OutputDecl {
                        name: name.to_string(),
                        path: None,
                    }),
                    None => {
                        return Err(invalid_spec_error(
                            format!("outputs[{i}]"),
                            plain_json_type_name(item),
                            "a field name string",
                            json!("status"),
                        ));
                    }
                }
            }
            Ok(out)
        }
        Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (name, path_val) in map {
                let field = format!("outputs.{name}");
                let raw_path = path_val.as_str().ok_or_else(|| {
                    invalid_spec_error(
                        field.clone(),
                        plain_json_type_name(path_val),
                        "a path string (dotted keys and integer indices, e.g. \"$.a.b[0].c\")",
                        json!("$.json.a"),
                    )
                })?;
                let path = Path::parse(raw_path)
                    .map_err(|e| invalid_path_error(field.clone(), raw_path, e.reason()))?;
                out.push(OutputDecl {
                    name: name.clone(),
                    path: Some(path),
                });
            }
            Ok(out)
        }
        other => Err(invalid_spec_error(
            "outputs",
            plain_json_type_name(other),
            "a list of field names or an object mapping field names to path strings",
            json!({"status": "$.data.status"}),
        )),
    }
}

/// Requirement 1: turns a whole-spec-struct deserialize failure (run through
/// `serde_path_to_error` at each kind's `parse_spec`) into the same
/// structured `invalid_spec` shape [`invalid_spec_error`] builds by hand --
/// `field` is the dotted path `serde_path_to_error` names, `got` is looked
/// up by walking `raw_spec` (the original, still-untyped JSON) along that
/// same path, and `expected`/`example` come from `field_hint`, the calling
/// kind's own table of its raw struct's field names (an unlisted/nested
/// field -- there are none in either kind's flat raw struct today -- falls
/// back to a generic phrase built from serde's own error detail, so this
/// never panics or silently drops information).
pub fn spec_parse_error<E: std::fmt::Display>(
    raw_spec: &Value,
    err: serde_path_to_error::Error<E>,
    field_hint: impl Fn(&str) -> Option<(&'static str, Value)>,
) -> KindError {
    let field = err.path().to_string();
    let field = if field.is_empty() { "spec".to_string() } else { field };
    let got = value_at_dotted_path(raw_spec, &field)
        .map(plain_json_type_name)
        .unwrap_or("missing");
    match field_hint(&field) {
        Some((expected, example)) => invalid_spec_error(field, got, expected, example),
        None => {
            let inner = err.into_inner();
            KindError::InvalidSpec(format!("{field}: {inner}"))
        }
    }
}

/// Walks `root` along a `serde_path_to_error`-formatted dotted/bracketed
/// path (`"a.b[0].c"`, the same syntax [`Path`] parses, minus the leading
/// `$`) to find the JSON value actually present there -- used only to
/// compute [`spec_parse_error`]'s `got` type, so a lookup miss (the field is
/// simply absent, distinct from present-with-the-wrong-type) is `None`
/// rather than an error.
fn value_at_dotted_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    fn flush_key<'a>(cur: &'a Value, key: &str) -> Option<&'a Value> {
        if key.is_empty() {
            Some(cur)
        } else {
            cur.as_object()?.get(key)
        }
    }

    let mut cur = root;
    let mut pending_key = String::new();
    let mut chars = path.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '.' => {
                cur = flush_key(cur, &pending_key)?;
                pending_key.clear();
            }
            '[' => {
                cur = flush_key(cur, &pending_key)?;
                pending_key.clear();
                let start = i + 1;
                let mut end = start;
                for (j, c2) in chars.by_ref() {
                    if c2 == ']' {
                        end = j;
                        break;
                    }
                }
                let idx: usize = path.get(start..end)?.parse().ok()?;
                cur = cur.as_array()?.get(idx)?;
            }
            _ => pending_key.push(c),
        }
    }
    flush_key(cur, &pending_key)
}

/// Requirement 4: like [`promote_declared_outputs_with`], but per-declared
/// entry rather than per plain name -- an [`OutputDecl`] with a `path`
/// reads exactly that path from `source` (leaving the field absent, not an
/// error, when the path doesn't resolve); one with no path keeps the
/// existing wrapper-search promotion (`wrapper_keys`), unchanged (non-goal
/// 2).
///
/// A declared `path` is authoritative and is resolved (and, on a miss,
/// removed) unconditionally -- never skipped because `payload` already
/// carries a same-named key. `payload` starts as a clone of the raw body
/// (the "payload mirrors body" shape from PRD-mcphost-result-envelope-
/// contract), so a body whose top level happens to already have a key
/// named `bridge_status` must not let that native value silently win over
/// a declared `outputs: {"bridge_status": "$.json.bridge_status"}`; AC1/
/// AC4/AC5 all describe the path's own resolution, not whatever the body
/// already put there. The pre-existing-key skip stays for path-less
/// entries, which fall through to `promote_declared_outputs_with`'s own
/// (unchanged, non-goal 2) skip-if-present wrapper search.
pub fn apply_output_decls(
    payload: &mut Map<String, Value>,
    source: &Value,
    declared: &[OutputDecl],
    wrapper_keys: Option<&[&str]>,
) {
    let mut no_path_names = Vec::new();
    for decl in declared {
        match &decl.path {
            Some(path) => match path.resolve(source) {
                Some(v) => {
                    payload.insert(decl.name.clone(), v.clone());
                }
                None => {
                    payload.remove(&decl.name);
                }
            },
            None => {
                if !payload.contains_key(&decl.name) {
                    no_path_names.push(decl.name.clone());
                }
            }
        }
    }
    promote_declared_outputs_with(payload, source, &no_path_names, wrapper_keys);
}

/// Requirement 5: up to `max_results` dotted paths (`$.a.b`) where a key
/// named `field` exists anywhere in `source`, searched breadth-first by
/// depth (top-level keys are depth 1) up to `max_depth` -- so
/// `host.tool_test`'s report can tell a publisher who declared a bare name
/// exactly where in the body a same-named key actually sits, instead of
/// leaving them to guess (the defect AC6 names: a list-form `outputs` entry
/// whose value sits one key deeper than the wrapper search looks).
fn find_seen_at(source: &Value, field: &str, max_depth: usize, max_results: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut path = Vec::new();
    find_seen_at_walk(source, field, &mut path, 1, max_depth, max_results, &mut out);
    out
}

#[allow(clippy::too_many_arguments)]
fn find_seen_at_walk(
    value: &Value,
    field: &str,
    path: &mut Vec<String>,
    depth: usize,
    max_depth: usize,
    max_results: usize,
    out: &mut Vec<String>,
) {
    let Value::Object(map) = value else {
        return;
    };
    for (key, val) in map {
        if out.len() >= max_results {
            return;
        }
        path.push(key.clone());
        if key == field {
            out.push(format!("$.{}", path.join(".")));
        }
        if out.len() < max_results && depth < max_depth {
            find_seen_at_walk(val, field, path, depth + 1, max_depth, max_results, out);
        }
        path.pop();
    }
}

/// What a `Kind::describe` call reports about the tool it would publish.
#[derive(Debug, Clone)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// A complete, minimal, working example for this kind (PRD-mcphost-publish-first-try
/// requirement 1 / 4): a `spec` that `host.tool_publish` accepts as-is, `call_args`
/// that satisfy the resulting tool's own `describe`d schema, and a one-sentence
/// `blurb` naming which fields are optional and why. `host.tool_publish`'s wire
/// description (`handler::host_tools`) and `host.quickstart` are both built from
/// this single source per kind, so they cannot drift from each other -- though
/// (see the PRD's requirement 6, not attempted this tick) the crate's README is
/// still hand-maintained separately, not rendered from this same source.
#[derive(Debug, Clone)]
pub struct KindExample {
    pub spec: Value,
    pub call_args: Value,
    /// Owned, not `&'static str` (2026-09-04, requirement 6 / AC6): every
    /// registered kind's real `example()` now derives this from its own
    /// `docs/kinds/<name>.md` file via [`docs::parse_kind_doc`] rather than
    /// a hand-duplicated literal, so the crate's README and the on-wire
    /// description can't drift from each other -- see the `docs` module.
    pub blurb: String,
}

/// Resolves one of the calling tenant's stored secrets by name.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, name: &str) -> Option<String>;

    /// PRD-mcphost-secret-non-exfiltration-proof R1: the hosts `name` is
    /// bound to, or `None` for an unbound secret (the default).
    fn bound_hosts(&self, _name: &str) -> Option<Vec<String>> {
        None
    }
}

/// A resolver with no secrets, for contexts (like the conformance suite)
/// that don't need one.
pub struct NoSecrets;
impl SecretResolver for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Handle a `Kind::call` uses to append lines to that call's log, later
/// readable via `host.tool_logs`.
pub trait CallLog: Send + Sync {
    fn log(&self, line: &str);
}

/// A call log that discards everything, for contexts that don't need one.
pub struct NullLog;
impl CallLog for NullLog {
    fn log(&self, _line: &str) {}
}

/// Sink a [`Kind::call`] reports a sandboxed subprocess's resource usage to
/// (PRD-mcphost-code-tools requirement 8: the `calls` row records CPU time
/// and peak memory). A `Kind` with no subprocess to meter (`echo`, `http`)
/// never calls this; `handler.rs` reads back whatever was recorded (if
/// anything) after `Kind::call` returns and writes it into the `calls` row
/// alongside the rest of the call's metering.
pub trait ResourceSink: Send + Sync {
    fn record(&self, cpu_ms: i64, peak_rss_kb: i64);

    /// PRD-mcphost-sandbox-resource-limits-from-plan R4: the most sandbox
    /// processes alive at once during the call (`resources_used.
    /// pids_max_seen`). Default no-op: only a sandboxed kind samples it.
    fn record_pids(&self, _pids_max_seen: i64) {}

    /// PRD-mcphost-sandbox-timeout-clamp-visible R6: the limits this call
    /// runs under after the plan's clamp. Default no-op: only a sandboxed
    /// kind reports it.
    fn record_limits(&self, _limits: &EffectiveLimits) {}
}

/// R6: what a python call's spec asked for against what the plan allowed.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveLimits {
    pub timeout_s_requested: u64,
    pub timeout_s_effective: u64,
    pub wall_s: u64,
    /// Spec fields the plan clamped (`[]` when the spec fits).
    pub clamped: Vec<&'static str>,
}

/// A fresh [`NullResourceSink`] handle, for a caller that has no sink to hand.
pub fn null_resources() -> Arc<dyn ResourceSink> {
    Arc::new(NullResourceSink)
}

/// A resource sink that discards everything, for contexts (tests, kinds
/// with no subprocess) that don't need one.
pub struct NullResourceSink;
impl ResourceSink for NullResourceSink {
    fn record(&self, _cpu_ms: i64, _peak_rss_kb: i64) {}
}

/// A backend a stateful `Kind`'s sandboxed call can use for the tenant's
/// `host.state.*` store (PRD-mcphost-tenant-state requirement 3: `mcphost.
/// state` inside the python kind's sandbox). `op` names one of
/// `tenant_state.rs`'s own verbs (`"get"`, `"set"`, `"delete"`, `"list"`,
/// `"table_create"`, `"table_drop"`, `"insert"`, `"query"`,
/// `"delete_rows"`) and `args` is that verb's own JSON argument object --
/// the exact shapes `tenant_state::state_get`/`state_set`/etc. already
/// take, so `handler.rs`'s implementation is a one-line dispatch, not a
/// translation layer.
#[async_trait::async_trait]
pub trait StateBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;
}

/// A backend with no store behind it, for contexts (tests, the conformance
/// suite, and any `CallCtx` that hasn't wired a tenant's real state in) that
/// don't need one. Every op fails structured, naming itself unavailable
/// rather than silently no-op'ing -- a tool relying on `mcphost.state` in
/// one of these contexts should see a clear error, not state that quietly
/// never persists.
pub struct NoState;
#[async_trait::async_trait]
impl StateBackend for NoState {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            STATE_UNAVAILABLE,
            "no tenant state backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-tenant-tables requirement 3: `mcphost.table` inside the
/// python kind's sandbox -- the same shape [`StateBackend`] gives
/// `mcphost.state`, for the real-SQL `host.table.*` store instead of the
/// KV/filter-grammar one. `op` names one of `tables.rs`'s own verbs
/// (`"create"`, `"append"`, `"query"`, `"list"`, `"drop"`, `"schema"`,
/// `"chart"` -- PRD-mcphost-chart-in-a-minute AC11), or
/// (PRD-mcphost-table-concept-graph P1 requirement 8) one of
/// `tables_graph.rs`'s own (`"graph"`, `"join_paths"`, `"next_questions"`),
/// or `"handles"`/`"handle_drop"`, and `args` is that verb's own JSON
/// argument object.
#[async_trait::async_trait]
pub trait TableBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;

    /// PRD-mcphost-lineage-runtime-edge-writers R3: the backend a composed
    /// child named `tool_name` should use for its own table calls, so the
    /// tables it reads are recorded against the child and not the caller.
    /// `None` (the default) means "keep using this one": a backend that
    /// records no lineage -- a dry run, a spec test, [`NoTable`] -- has
    /// nothing to rescope.
    fn scoped_to_tool(&self, _tool_name: &str) -> Option<Arc<dyn TableBackend>> {
        None
    }

    /// R4: `caller` (a chain when `caller_is_chain`, else a tool) just
    /// composed a call to `callee`, named as the caller named it. A backend
    /// that records lineage writes the `runtime_call` edge, once the callee
    /// resolves to a tool the calling tenant can reach; the default
    /// records nothing.
    async fn record_call_edge(&self, _caller: &str, _caller_is_chain: bool, _callee: &str) {}
}

/// A backend with no table store behind it -- [`NoState`]'s counterpart for
/// [`TableBackend`], same "fail clearly rather than silently no-op" stance.
pub struct NoTable;
#[async_trait::async_trait]
impl TableBackend for NoTable {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            TABLE_UNAVAILABLE,
            "no tenant table backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-document-store P1 requirement 6: `mcphost.docs` inside the
/// python kind's sandbox -- the same shape [`StateBackend`]/[`TableBackend`]
/// give their own stores, for the document store instead. `op` names one of
/// `docs.rs`'s own verbs (`"get"`, plus `"search"` since
/// PRD-mcphost-docs-qa-recipe) and `args` is that verb's own JSON argument
/// object.
#[async_trait::async_trait]
pub trait DocsBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;
}

/// A backend with no document store behind it -- [`NoState`]/[`NoTable`]'s
/// counterpart for [`DocsBackend`], same "fail clearly rather than silently
/// no-op" stance.
pub struct NoDocs;
#[async_trait::async_trait]
impl DocsBackend for NoDocs {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            DOCS_UNAVAILABLE,
            "no tenant document backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-lineage-blast-radius P1 requirement 10 (AC12): `mcphost.lineage`
/// inside the python kind's sandbox -- the same shape [`TableBackend`]/
/// [`DocsBackend`] give their own stores, for the lineage graph instead.
/// `op` is `"trace"` or `"blast_radius"`, `args` that op's own JSON
/// argument object (the same shape `host.lineage.trace`/`blast_radius`
/// take) -- so a tool gets back exactly the object those tools return
/// (AC12), not a bespoke shape.
#[async_trait::async_trait]
pub trait LineageBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;
}

/// A backend with no lineage graph behind it -- [`NoTable`]/[`NoDocs`]'s
/// counterpart for [`LineageBackend`], same "fail clearly rather than
/// silently no-op" stance.
pub struct NoLineage;
#[async_trait::async_trait]
impl LineageBackend for NoLineage {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            LINEAGE_UNAVAILABLE,
            "no tenant lineage backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-drift-review P1 requirement 10 (AC12): `mcphost.drift`
/// inside the python kind's sandbox -- the same shape [`LineageBackend`]
/// gives its own report, for drift reviews instead. `op` is `"reviews"`,
/// `args` that op's own JSON argument object (the same shape
/// `host.drift.reviews` takes) -- so a tool gets back exactly the object
/// that tool returns (AC12).
#[async_trait::async_trait]
pub trait DriftBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;
}

/// A backend with no drift store behind it -- [`NoLineage`]'s counterpart
/// for [`DriftBackend`], same "fail clearly rather than silently no-op"
/// stance.
pub struct NoDrift;
#[async_trait::async_trait]
impl DriftBackend for NoDrift {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            DRIFT_UNAVAILABLE,
            "no tenant drift backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-sandbox-channel-msg-bridge requirement 2: `mcphost.channel`
/// inside the python kind's sandbox -- the same shape [`TableBackend`]/
/// [`DocsBackend`]/[`LineageBackend`] give their own stores, for
/// `host.channel.*` instead. `op` is `"post"` or `"read"`, `args` that op's
/// own JSON argument object (the same shape `host.channel.post`/`read`
/// take) -- the implementation calls those same `channels.rs` functions, not
/// the MCP handler, to avoid re-authenticating (Technical considerations).
#[async_trait::async_trait]
pub trait ChannelBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;
}

/// A backend with no channel service behind it -- [`NoTable`]/[`NoDocs`]/
/// [`NoLineage`]'s counterpart for [`ChannelBackend`], same "fail clearly
/// rather than silently no-op" stance.
pub struct NoChannel;
#[async_trait::async_trait]
impl ChannelBackend for NoChannel {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            CHANNEL_UNAVAILABLE,
            "no tenant channel backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-sandbox-channel-msg-bridge requirement 2: [`ChannelBackend`]'s
/// counterpart for `mcphost.msg` -- `op` is `"send"` or `"inbox"`, `args`
/// that op's own JSON argument object (the same shape `host.msg.send`/
/// `inbox` take), calling the same `messaging.rs` functions those tools do.
#[async_trait::async_trait]
pub trait MsgBackend: Send + Sync {
    async fn call(&self, op: &str, args: Value) -> Result<Value, KindError>;
}

/// A backend with no messaging service behind it -- [`NoChannel`]'s
/// counterpart for [`MsgBackend`], same "fail clearly rather than silently
/// no-op" stance.
pub struct NoMsg;
#[async_trait::async_trait]
impl MsgBackend for NoMsg {
    async fn call(&self, _op: &str, _args: Value) -> Result<Value, KindError> {
        Err(KindError::structured(
            MSG_UNAVAILABLE,
            "no tenant messaging backend is wired for this call context",
        ))
    }
}

/// PRD-mcphost-elicitation-with-ask-fallback: `mcphost.elicit`'s backend.
/// `args` is the sidecar request (`message`, `schema`, `timeout_s?`);
/// `remaining` is what is left of the calling tool's budget.
#[async_trait::async_trait]
pub trait ElicitBackend: Send + Sync {
    async fn elicit(&self, args: Value, remaining: Duration) -> Result<Value, KindError>;
}

/// PRD-mcphost-sampling-from-tools: `mcphost.sampling.ask`'s backend. `args`
/// is the sidecar request (`prompt`, `max_tokens?`, `system?`, `hints?`);
/// `remaining` is what is left of the calling tool's budget.
#[async_trait::async_trait]
pub trait SamplingBackend: Send + Sync {
    async fn ask(&self, args: Value, remaining: Duration) -> Result<Value, KindError>;
}

/// PRD-mcphost-chain-host-steps requirement 1: a step's target, as
/// [`compose_call`] wired into `handler.rs::dispatch_tenant_tool` can reach
/// a `host.*` verb -- `op` is the full dotted name (e.g.
/// `"host.table.append"`), `args` that verb's own JSON argument object
/// exactly as a direct call would send it. Distinct from
/// [`StateBackend`]/[`TableBackend`]/[`DocsBackend`] (each scoped to one
/// store's own small vocabulary of ops) because a chain step may name any
/// allowlisted verb across every one of those stores, plus
/// `host.channel.post`/`host.msg.send`/`host.tool_call`, which have no
/// backend of their own.
///
/// PRD-mcphost-dry-run-side-effects requirement 1 (AC5) also consults this
/// directly from [`kinds::chain`]'s own `ctx.test_mode` branch (not through
/// [`compose_call`]), so a chain step's write lands inside the already-open
/// `host.tool_test` `DryRunCtx` savepoint and is reported into
/// `dry_run.writes` -- `None` there outside `host.tool_test`.
#[async_trait::async_trait]
pub trait HostDispatch: Send + Sync {
    async fn call(&self, name: &str, args: Value) -> Result<Value, KindError>;
}

/// PRD-mcphost-chain-host-steps requirements 1/2: the allowlisted `host.*`
/// verbs a chain step may name, resolved by [`compose_call`] after a bare
/// tenant-tool lookup misses. Destructive or control-plane verbs
/// (`host.tool_remove`, `host.key_rotate`, `host.oauth.*`,
/// `host.self_offboard`, `billing.*`) are deliberately absent (Non-goals) --
/// a step naming one of those fails `step_tool_not_allowed` naming this
/// exact list (`data.allowed`), the same list `host.quickstart kind=chain`
/// reports as `host_steps_allowed` (requirement 1: "exported ... as one
/// Rust constant"). PRD-mcphost-dry-run-side-effects's own
/// `host.tool_test`-time [`HostDispatch`] (`DryRunHostStepBridge` in
/// `handler.rs`) only ever implements the first six (table/state) of
/// these -- a chain step naming one of the others still resolves fine at
/// publish time but fails if dry-run-dispatched under `host.tool_test`.
pub const HOST_STEPS_ALLOWED: &[&str] = &[
    "host.table.append",
    "host.table.query",
    "host.table.create",
    "host.state.get",
    "host.state.set",
    "host.state.delete",
    "host.channel.post",
    "host.msg.send",
    "host.docs.put",
    "host.docs.search",
    "host.tool_call",
];

/// PRD-mcphost-runs-and-jobs P0 requirement 5: where a sandboxed call's
/// `mcphost.progress(pct, msg)` (see `kinds::python`'s `ProgressSidecarBridge`)
/// lands. `handler.rs`'s real dispatch path wires this to a sink that
/// writes into the `runs` row this call is executing as (job triggers
/// only); every other context (an ordinary synchronous call, tests, the
/// conformance suite) gets [`NullProgress`], so a tool calling
/// `mcphost.progress` outside a job context is a harmless no-op rather than
/// an error -- unlike [`StateBackend`], there is no "progress unavailable"
/// failure mode a tool's own code needs to handle.
pub trait ProgressSink: Send + Sync {
    fn report(&self, pct: Option<i64>, msg: Option<String>);
}

/// A progress sink that discards everything -- every `CallCtx` not
/// executing as a job gets this.
pub struct NullProgress;
impl ProgressSink for NullProgress {
    fn report(&self, _pct: Option<i64>, _msg: Option<String>) {}
}

/// Context passed to every `Kind::call`: who is calling, how to reach their
/// secrets, when to give up, and where to log.
pub struct CallCtx {
    pub tenant_id: i64,
    pub namespace: String,
    pub secrets: Arc<dyn SecretResolver>,
    pub deadline: Instant,
    pub log: Arc<dyn CallLog>,
    /// Set by `host.tool_test` (P1 requirement 9): the call still hits the
    /// real upstream, but a `Kind` that supports test mode should include
    /// the rendered request (secrets redacted) in its result. Kinds that
    /// don't have a notion of a "rendered request" (e.g. `echo`) ignore
    /// this; it defaults to `false` for every ordinary call.
    pub test_mode: bool,
    /// See [`ResourceSink`]. Defaults to [`NullResourceSink`] everywhere but
    /// `handler.rs`'s real dispatch path.
    pub resources: Arc<dyn ResourceSink>,
    /// PRD-mcphost-code-tools-warm-pool: the tool's own local (unqualified)
    /// name, when the caller (`handler.rs`) already knows it -- i.e. every
    /// real dispatch path (`<namespace>.<name>`, `host.tool_call`,
    /// `host.tool_test`, `host.tool_run`). `Kind::call`'s signature has
    /// never carried the tool's name (see `kinds::python`'s own module docs
    /// on why its env directories can't be keyed by it either); this field
    /// is the additive fix, needed so a `Kind` that keeps per-tool
    /// out-of-process state (a warm sandbox pool) can key and evict it.
    /// `None` in every context that has no such name (`for_test`, the
    /// conformance suite) -- a `Kind` that needs it degrades to "always
    /// cold" rather than panicking when it's absent.
    pub tool_name: Option<String>,
    /// See [`StateBackend`]. Defaults to [`NoState`] everywhere but
    /// `handler.rs`'s real dispatch path, which wires this call's own
    /// tenant into `tenant_state.rs`.
    pub state: Arc<dyn StateBackend>,
    /// See [`TableBackend`]. Defaults to [`NoTable`] everywhere but
    /// `handler.rs`'s real dispatch path, which wires this call's own
    /// tenant into `tables.rs`.
    pub table: Arc<dyn TableBackend>,
    /// See [`DocsBackend`]. Defaults to [`NoDocs`] everywhere but
    /// `handler.rs`'s real dispatch path, which wires this call's own
    /// tenant into `docs.rs`.
    pub docs: Arc<dyn DocsBackend>,
    /// See [`LineageBackend`]. Defaults to [`NoLineage`] everywhere but
    /// `handler.rs`'s real dispatch path (and `runs.rs`'s async job
    /// executor), which wires this call's own tenant into `lineage.rs`.
    pub lineage: Arc<dyn LineageBackend>,
    /// See [`DriftBackend`]. Defaults to [`NoDrift`] everywhere but
    /// `handler.rs`'s real dispatch path, which wires this call's own
    /// tenant into `drift::review`.
    pub drift: Arc<dyn DriftBackend>,
    /// PRD-mcphost-composition requirement 2: how many levels of
    /// composition already led to this call -- `0` for every ordinary
    /// top-level `tools/call`/`host.tool_call`. [`compose_call`] refuses a
    /// dispatch that would push this past [`COMPOSE_DEPTH_MAX`].
    pub compose_depth: u32,
    /// PRD-mcphost-composition requirement 2: the running count of child
    /// calls made anywhere in this call's whole tree, shared (via the
    /// `Arc`) by every node so the ceiling ([`COMPOSE_CHILDREN_MAX`]) is
    /// per-tree, not per-node. `None` means this call is not part of a
    /// composable tree (composition unavailable) -- [`compose_call`]
    /// refuses rather than silently skipping the ceiling.
    pub compose_children: Option<Arc<std::sync::atomic::AtomicU32>>,
    /// PRD-mcphost-composition requirement 1: the tenant-tool table
    /// [`compose_call`] resolves a composed call's target name against.
    /// `None` in any context composition isn't wired into (most of
    /// `host.tool_test`/`host.tool_run` today) -- a `Kind` that tries to
    /// compose there gets a clear "unavailable" error rather than a panic.
    pub compose_db: Option<crate::db::Db>,
    /// PRD-mcphost-composition requirement 1: the kind registry
    /// [`compose_call`] dispatches a composed call's target through. See
    /// [`CallCtx::compose_db`]'s note on when this is `None`.
    pub compose_kinds: Option<KindRegistry>,
    /// PRD-mcphost-call-limits-honest requirement 3: this call's tenant's
    /// per-tenant concurrent-call admission cap, resolved by `handler.rs`
    /// from the tenant's plan (`PlanCatalog`) before dispatch -- a `Kind`
    /// with per-tenant admission control (`python`) reads this rather than
    /// reaching into `AppState` itself, matching every other resolved-value
    /// field this struct already carries (`deadline`, `secrets`).
    /// `usize::MAX` (effectively unbounded) in every context with no notion
    /// of a tenant plan (`for_test`, the conformance suite, `python.rs`'s
    /// own unit tests) -- unchanged behavior for every test that doesn't
    /// exercise per-tenant admission control.
    pub concurrent_calls_per_tenant: usize,
    /// PRD-mcphost-chain-fanout-and-join R3: this call's tenant's plan
    /// `chain_fanout_max`, resolved once by the real dispatch path like
    /// [`Self::concurrent_calls_per_tenant`]; `usize::MAX` where no plan applies.
    pub chain_fanout_max: usize,
    /// PRD-mcphost-runs-and-jobs requirement 4: this call's own `runs.id`,
    /// set only when this dispatch IS a job execution (the executor's own
    /// call into `Kind::call`, `runs.rs::run_one_job`). `None` for every
    /// ordinary synchronous call (`call_published_tool`'s own path,
    /// `for_test`, the conformance suite) -- a `Kind` never needs to branch
    /// on this itself; it exists so `ctx.progress`/`ctx.cancel_pid` have
    /// somewhere meaningful to report to.
    pub run_id: Option<String>,
    /// See [`ProgressSink`]. Defaults to [`NullProgress`] everywhere but
    /// the executor's job-dispatch path.
    pub progress: Arc<dyn ProgressSink>,
    /// PRD-mcphost-runs-and-jobs requirement 4 / AC4 (`host.runs.cancel`):
    /// the pid of the sandboxed subprocess currently serving this call, if
    /// any -- set by `kinds::python`'s call path around each
    /// `PersistentSandbox::call` round trip (warm or cold), cleared the
    /// instant that round trip returns. `host.runs.cancel` (via
    /// `AppState.runs`'s registry, which holds the SAME `Arc` this field
    /// holds for a job's `CallCtx`) reads this to `killpg` the actual OS
    /// process group -- independent of whatever the `Kind::call` future
    /// itself is doing, so cancellation works even though `Kind::call` is a
    /// plain `async fn` with no cooperative-cancellation contract of its
    /// own. A kind with no subprocess (`echo`, `http`) never touches this;
    /// it just stays `None` for the whole call, and `host.runs.cancel`
    /// degrades to "mark cancelled in the ledger, nothing to kill" (still
    /// correct: an `http` call has no process to leave running either).
    pub cancel_pid: Arc<crate::runs::CancelSlot>,
    /// PRD-mcphost-sandbox-egress-allowlist requirement 1/2/3: whether this
    /// call's tenant may be granted `network: "public"`/`"egress"` at all --
    /// resolved by `handler.rs`/`runs.rs` from the tenant's plan
    /// (`tenant.plan == "pro"`) before dispatch, same "resolved once by the
    /// real dispatch path, from the tenant's plan" convention
    /// [`Self::concurrent_calls_per_tenant`] already uses.
    /// `kinds::python::PythonKind::network_mode` is the one place that
    /// reads this (see its own doc comment for why the decision lives
    /// there, not here, and not in `handler.rs`). `true` in every context
    /// with no notion of a tenant plan (`for_test`, the conformance suite,
    /// `python.rs`'s own unit tests) -- same permissive default
    /// `concurrent_calls_per_tenant`'s `usize::MAX` already uses for the
    /// same class of context.
    pub egress_allowed: bool,
    /// PRD-mcphost-sandbox-resource-limits-from-plan R2: this call's
    /// tenant's plan sandbox ceilings (cpu/memory/wall/pids), resolved once
    /// at dispatch like `egress_allowed`; [`crate::plans::SandboxCeilings::
    /// HOST_CAPS`] in contexts with no tenant plan.
    pub sandbox_ceilings: crate::plans::SandboxCeilings,
    /// PRD-mcphost-end-user-identity requirement 1: the verified end user
    /// (if any) this call carries -- from the bearer token's `sub`/`iss`
    /// when the OAuth PRD validated it, or a verified `end_user_assertion`
    /// for a key-based caller. `None` for every call with no verified
    /// identity (an ordinary key-based call with no assertion, or any test
    /// context that hasn't wired one in) -- never fabricated (Goals: "an
    /// unverified claim is absent, not present").
    pub end_user: Option<crate::enduser::EndUser>,
    /// PRD-mcphost-upstream-token-vault requirement 4: the calling end
    /// user's already-resolved (and, if needed, already-refreshed) bearer
    /// token for the provider [`Kind::declared_upstream_provider`] names,
    /// resolved once by `handler.rs::call_published_tool` before `Kind::call`
    /// runs. `None` for a spec that declares no `upstream_provider`, and
    /// for every dispatch path that doesn't pre-resolve one (`host.tool_test`,
    /// `host.tool_run`, the conformance suite) -- `http`'s own `call` treats
    /// a declared provider with no resolved token here as `upstream_not_connected`
    /// rather than sending an unauthenticated request.
    pub vault_token: Option<String>,
    /// See [`ChannelBackend`]. Defaults to [`NoChannel`] everywhere but
    /// `handler.rs`'s real dispatch path, which wires this call's own
    /// tenant into `channels.rs`.
    pub channel: Arc<dyn ChannelBackend>,
    /// See [`MsgBackend`]. Defaults to [`NoMsg`] everywhere but
    /// `handler.rs`'s real dispatch path, which wires this call's own
    /// tenant into `messaging.rs`.
    pub msg: Arc<dyn MsgBackend>,
    /// PRD-mcphost-elicitation-with-ask-fallback: what `mcphost.elicit`
    /// reaches. [`crate::elicit::NoClientElicit`] everywhere but the real
    /// `tools/call` dispatch path, so a job run answers `elicit_unsupported`.
    pub elicit: Arc<dyn ElicitBackend>,
    /// PRD-mcphost-sampling-from-tools: what `mcphost.sampling.ask` reaches.
    /// [`crate::sampling::NoClientSampling`] everywhere but the real
    /// `tools/call` dispatch path, so a job run answers `sampling_unsupported`.
    pub sampling: Arc<dyn SamplingBackend>,
    /// PRD-mcphost-sandbox-channel-msg-bridge requirement 5: the running
    /// count of `mcphost.channel`/`mcphost.msg` sidecar calls made so far in
    /// this call (shared, via the `Arc`, the same "one counter for the whole
    /// tree" convention [`Self::compose_children`] already uses) -- checked
    /// against [`Self::sidecar_ops_max`] by `kinds::python`'s
    /// `ChannelSidecarBridge`/`MsgSidecarBridge` before each call reaches
    /// [`Self::channel`]/[`Self::msg`], so a tool that loops `channel.post`
    /// cannot flood a channel from one call (AC5). Fresh (`0`) for every
    /// top-level call; `for_test`/the conformance suite never check it
    /// (`sidecar_ops_max` is `i64::MAX` there).
    pub sidecar_ops: Arc<std::sync::atomic::AtomicI64>,
    /// PRD-mcphost-sandbox-channel-msg-bridge requirement 5: this call's
    /// tenant's `plans.toml` `state_ops_per_call_max` -- the same shared
    /// budget `tenant_state.rs`'s own per-call row-count check already
    /// enforces for `mcphost.state`/`mcphost.table`, resolved once by
    /// `handler.rs` from the tenant's plan before dispatch, same convention
    /// [`Self::concurrent_calls_per_tenant`] already uses. `i64::MAX` in
    /// every context with no notion of a tenant plan (`for_test`, the
    /// conformance suite) -- same permissive default that field's
    /// `usize::MAX` already uses for the same class of context.
    pub sidecar_ops_max: i64,
    /// PRD-mcphost-chain-host-steps requirement 1/3: lets a composing
    /// `Kind`'s step dispatch ([`compose_call`]) reach an allowlisted
    /// `host.*` verb through `handler.rs::dispatch_tenant_tool` without
    /// `kinds` depending on `handler` -- same "trait object bridge resolved
    /// by the real dispatch path" shape [`StateBackend`]/[`TableBackend`]/
    /// [`DocsBackend`]/[`LineageBackend`] already use. `None` in every
    /// context a host step can't run as a real composed dispatch (a real
    /// `host.tool_run`, `for_test`, the conformance suite) --
    /// [`compose_call`] reports a clear "unavailable" error rather than
    /// panicking when a step needs it and finds `None`.
    ///
    /// PRD-mcphost-dry-run-side-effects requirement 1 (AC5) also gives this
    /// a `Some` value for `host.tool_test`'s own `CallCtx` -- there,
    /// [`kinds::chain`]'s own `ctx.test_mode` branch consults it directly
    /// (never through [`compose_call`], which a dry run never calls) so a
    /// step's write lands inside the already-open `DryRunCtx` savepoint.
    /// `host.spec_test`'s dry run leaves it `None` (no savepoint backs that
    /// pre-publish check).
    pub host_dispatch: Option<Arc<dyn HostDispatch>>,
    /// PRD-mcphost-chain-run-lineage requirement 4: the run id [`compose_call`]
    /// should record as the `parent_run_id` of any child run row it writes
    /// for a call dispatched through this `ctx` -- the id of THIS call's
    /// own run row, set by `handler.rs::call_published_tool` (a synchronous
    /// dispatch, whose run row is otherwise only written after the call
    /// returns -- see that call site's own comment) and `runs::execute_job`
    /// (an async job's already-known `run.id`). `None` in every context
    /// with no run row of its own to hang children from (`for_test`, the
    /// conformance suite, `host.tool_test`/`host.tool_run`, which also
    /// leave `compose_db`/`compose_kinds` `None`) -- [`compose_call`] writes
    /// no run row at all when this is `None`, composition lineage simply
    /// isn't recorded, exactly like today.
    pub parent_run_id: Option<String>,
    /// PRD-mcphost-run-budget-governor requirement 4: this call tree's
    /// shared budget ledger, `Some` only for a dispatch [`crate::runs`]'s
    /// executor is running as a job (every ordinary synchronous call,
    /// `for_test`, and the conformance suite carry `None` -- no budget is
    /// enforced there). [`compose_call`] checks it before dispatching a
    /// child and records that child's cost after -- see
    /// [`crate::budget::BudgetTracker`].
    pub budget: Option<Arc<crate::budget::BudgetTracker>>,
    /// PRD-mcphost-jq-kind R3: the previous chain step's result, set by
    /// [`compose_call_ref`] for a call dispatched as a chain step (what a
    /// `jq` program reads as `$prev`); `None` for every other call.
    pub prev_result: Option<Value>,
}

impl CallCtx {
    /// Convenience constructor for tests and the conformance suite.
    pub fn for_test(tenant_id: i64, namespace: impl Into<String>) -> Self {
        Self {
            tenant_id,
            namespace: namespace.into(),
            secrets: Arc::new(NoSecrets),
            deadline: Instant::now() + Duration::from_secs(30),
            log: Arc::new(NullLog),
            test_mode: false,
            resources: Arc::new(NullResourceSink),
            tool_name: None,
            state: Arc::new(NoState),
            table: Arc::new(NoTable),
            docs: Arc::new(NoDocs),
            lineage: Arc::new(NoLineage),
            drift: Arc::new(NoDrift),
            compose_depth: 0,
            compose_children: None,
            compose_db: None,
            compose_kinds: None,
            concurrent_calls_per_tenant: usize::MAX,
            chain_fanout_max: usize::MAX,
            run_id: None,
            progress: Arc::new(NullProgress),
            cancel_pid: Arc::new(crate::runs::CancelSlot::default()),
            egress_allowed: true,
            sandbox_ceilings: crate::plans::SandboxCeilings::HOST_CAPS,
            end_user: None,
            vault_token: None,
            channel: Arc::new(NoChannel),
            msg: Arc::new(NoMsg),
            elicit: Arc::new(crate::elicit::NoClientElicit),
            sampling: Arc::new(crate::sampling::NoClientSampling { state: None }),
            sidecar_ops: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            sidecar_ops_max: i64::MAX,
            host_dispatch: None,
            parent_run_id: None,
            budget: None,
            prev_result: None,
        }
    }

    pub fn time_remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// PRD-mcphost-composition requirement 2: how many levels of composed
/// dispatch [`compose_call`] allows before refusing with
/// `compose_depth_exceeded` -- a call already at this depth may not
/// dispatch one more (AC4: nested five deep, the fifth is refused, naming
/// this limit).
pub const COMPOSE_DEPTH_MAX: u32 = 4;

/// PRD-mcphost-composition requirement 2: how many child calls a single
/// top-level call tree may make in total (shared across every node via
/// [`CallCtx::compose_children`]) before [`compose_call`] refuses with
/// `compose_children_exceeded`.
pub const COMPOSE_CHILDREN_MAX: u32 = 50;

/// PRD-mcphost-chain-run-lineage requirement 4: [`compose_call`]'s own
/// dispatch logic, unchanged from before this PRD except for
/// `validates_own_args` (requirement 3) and threading `child_run_id` into
/// the dispatched child's own `CallCtx::parent_run_id` (so a further-nested
/// composed call attributes to THIS dispatch, not the top of the tree).
/// Split out so [`compose_call`] can record a child run row around
/// whatever this returns, `Ok` or `Err`, without duplicating the dispatch
/// logic itself.
#[allow(clippy::too_many_arguments)]
async fn compose_dispatch(
    ctx: &CallCtx,
    tenant_id: i64,
    target_name: &str,
    args: Value,
    timeout_s: Option<u64>,
    child_run_id: &str,
    prev: Option<Value>,
) -> Result<Value, KindError> {
    if ctx.tool_name.as_deref() == Some(target_name) {
        return Err(KindError::structured(
            codes::COMPOSE_SELF_CALL,
            format!("tool '{target_name}' cannot call itself"),
        ));
    }

    let next_depth = ctx.compose_depth + 1;
    if next_depth > COMPOSE_DEPTH_MAX {
        return Err(KindError::structured_with(
            codes::COMPOSE_DEPTH_EXCEEDED,
            format!("composition nesting exceeds the limit of {COMPOSE_DEPTH_MAX}"),
            json!({"limit": COMPOSE_DEPTH_MAX}),
        ));
    }

    let Some(children) = ctx.compose_children.as_ref() else {
        return Err(KindError::Exec(
            "composition is unavailable in this call context".into(),
        ));
    };
    let used = children.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    if used > COMPOSE_CHILDREN_MAX {
        return Err(KindError::structured_with(
            codes::COMPOSE_CHILDREN_EXCEEDED,
            format!("this call tree has exceeded {COMPOSE_CHILDREN_MAX} child calls"),
            json!({"limit": COMPOSE_CHILDREN_MAX}),
        ));
    }

    let Some(db) = ctx.compose_db.as_ref() else {
        return Err(KindError::Exec(
            "composition is unavailable in this call context".into(),
        ));
    };
    let Some(kinds) = ctx.compose_kinds.as_ref() else {
        return Err(KindError::Exec(
            "composition is unavailable in this call context".into(),
        ));
    };

    let maybe_row = db
        .get_tool(tenant_id, target_name.to_string())
        .await
        .map_err(|e| KindError::Exec(format!("tool lookup failed: {e}")))?;
    // Requirement 1: a bare name that isn't one of this tenant's own tools
    // may still be an allowlisted `host.*` verb -- checked only on a lookup
    // miss, so a tenant tool happens to shadow a same-named host verb (none
    // collide today; `host.*` names are reserved, `validate_tool_name`
    // forbids a dot in a tenant's own tool name either way).
    let row = match maybe_row {
        Some(row) => row,
        None if HOST_STEPS_ALLOWED.contains(&target_name) => {
            let Some(host) = ctx.host_dispatch.as_ref() else {
                return Err(KindError::Exec(
                    "host-step dispatch is unavailable in this call context".into(),
                ));
            };
            return host.call(target_name, args).await;
        }
        None => {
            return Err(KindError::structured(
                codes::TOOL_NOT_FOUND,
                format!("no such tool: {target_name}"),
            ));
        }
    };
    // PRD-mcphost-pii-tagging-and-log-redaction-v2 (Sol PIIR-R5-003): the
    // child's tagged values join the enclosing call's redaction set before
    // the child runs, and stay there: the child's error and output come back
    // to the parent, which persists them (its trace, error summary, run
    // error) after this returns.
    crate::logsink::arm(&row.pii_args, &args);
    let kind = kinds.get(&row.kind).ok_or_else(|| {
        KindError::Exec(format!(
            "published tool names unregistered kind '{}'",
            row.kind
        ))
    })?;

    let descriptor = kind.describe(&row.spec);
    if !kind.validates_own_args()
        && let Ok(validator) = jsonschema::validator_for(&descriptor.input_schema)
        && let Err(e) = validator.validate(&args)
    {
        let args_err = describe_args_error(&e);
        return Err(KindError::Structured {
            code: crate::errors::ARGS_INVALID,
            message: args_err.message(),
            data: args_err.data(),
        });
    }

    // Requirement 1: an explicit `timeout_s` further bounds this one child
    // call, but never past the parent's own remaining deadline -- "a
    // parent's deadline bounds the whole tree" (Technical considerations),
    // so a child can only ask for less time, never more.
    let deadline = match timeout_s {
        Some(secs) => std::cmp::min(ctx.deadline, Instant::now() + Duration::from_secs(secs)),
        None => ctx.deadline,
    };

    let child_ctx = CallCtx {
        tenant_id,
        namespace: ctx.namespace.clone(),
        secrets: ctx.secrets.clone(),
        deadline,
        log: ctx.log.clone(),
        // PRD-mcphost-dry-run-side-effects requirement 1: a composed child
        // call is still part of the same test call tree -- `ctx.table`/
        // `ctx.state` (cloned just below) already carry this call's own
        // `DryRunCtx` baked into their `TenantTableBridge`/`TenantStateBridge`
        // construction, so inheriting `test_mode` here is what makes a
        // child's own bridge writes (and any kind-specific test-mode
        // behavior, e.g. `chain`'s own dry-run report) agree with the
        // parent's.
        test_mode: ctx.test_mode,
        resources: ctx.resources.clone(),
        tool_name: Some(target_name.to_string()),
        // PRD-mcphost-tenant-state: composition stays inside one tenant
        // (Non-goals), so the child's `mcphost.state` reaches the exact
        // same tenant's store the parent's does -- no re-derivation needed.
        state: ctx.state.clone(),
        // PRD-mcphost-tenant-tables: same reasoning as `state` above --
        // composition stays inside one tenant, so the child's
        // `mcphost.table` reaches the exact same tenant's table store.
        //
        // PRD-mcphost-lineage-runtime-edge-writers R3: but the child is its
        // own node in the lineage graph, so a lineage-recording backend
        // hands back a bridge named for it (sharing the run's write memo).
        table: ctx.table.scoped_to_tool(target_name).unwrap_or_else(|| ctx.table.clone()),
        // PRD-mcphost-document-store: same reasoning as `state`/`table`
        // above -- composition stays inside one tenant, so the child's
        // `mcphost.docs` reaches the exact same tenant's document store.
        docs: ctx.docs.clone(),
        // PRD-mcphost-lineage-blast-radius: same reasoning as `state`/
        // `table`/`docs` above -- composition stays inside one tenant, so
        // the child's `mcphost.lineage` reaches the exact same tenant's
        // lineage graph.
        lineage: ctx.lineage.clone(),
        // PRD-mcphost-drift-review: same reasoning as `state`/`table`/
        // `docs`/`lineage` above -- composition stays inside one tenant,
        // so the child's `mcphost.drift` reaches the exact same tenant's
        // drift reviews.
        drift: ctx.drift.clone(),
        compose_depth: next_depth,
        compose_children: Some(children.clone()),
        compose_db: Some(db.clone()),
        compose_kinds: Some(kinds.clone()),
        // PRD-mcphost-call-limits-honest requirement 3: a composed child
        // call is still the same tenant's traffic against the same
        // per-tenant admission cap -- inherit the parent's resolved value
        // rather than re-deriving it (this call site has no `Tenant`/plan
        // to resolve from, only the already-dispatched parent `ctx`).
        concurrent_calls_per_tenant: ctx.concurrent_calls_per_tenant,
        chain_fanout_max: ctx.chain_fanout_max,
        // PRD-mcphost-runs-and-jobs: a composed child call is still part of
        // the same job (if any) the parent is executing -- progress and
        // cancellation both reach through to the same run, so a chained
        // tool's own `mcphost.progress` calls land on the parent job's
        // `runs` row too, and `host.runs.cancel` still kills whichever
        // sandbox (parent or child) is currently in flight.
        run_id: ctx.run_id.clone(),
        progress: ctx.progress.clone(),
        cancel_pid: ctx.cancel_pid.clone(),
        // PRD-mcphost-sandbox-egress-allowlist: composition stays inside
        // one tenant (same reasoning as `state`/`table`/
        // `concurrent_calls_per_tenant` above) -- a composed child call is
        // still that tenant's own plan, inherited rather than re-derived
        // since this call site has no `Tenant` to resolve it from.
        egress_allowed: ctx.egress_allowed,
        sandbox_ceilings: ctx.sandbox_ceilings,
        // PRD-mcphost-end-user-identity: composition stays inside one
        // tenant AND one call's own identity -- same reasoning as
        // `state`/`table`/`docs` above -- so the child call carries
        // whatever end user (if any) the parent call already resolved.
        end_user: ctx.end_user.clone(),
        // PRD-mcphost-upstream-token-vault: composition stays inside one
        // tenant AND one call's own identity (same reasoning as `end_user`
        // above), so a composed child call carries whatever upstream token
        // the parent call already resolved.
        vault_token: ctx.vault_token.clone(),
        // PRD-mcphost-sandbox-channel-msg-bridge: composition stays inside
        // one tenant (same reasoning as `state`/`table`/`docs`/`lineage`
        // above), so the child's `mcphost.channel`/`mcphost.msg` reach the
        // exact same tenant's channel/messaging service, sharing the
        // parent's own `sidecar_ops` counter and cap (AC5's budget is per
        // call TREE, not per node, same convention `compose_children` uses).
        channel: ctx.channel.clone(),
        msg: ctx.msg.clone(),
        elicit: ctx.elicit.clone(),
        sampling: ctx.sampling.clone(),
        sidecar_ops: ctx.sidecar_ops.clone(),
        sidecar_ops_max: ctx.sidecar_ops_max,
        // PRD-mcphost-chain-host-steps: composition stays inside one tenant
        // (same reasoning as `state`/`table`/`docs` above) -- a nested
        // composed call (a chain step whose own tool is itself a chain) can
        // still reach a host step through the same bridge the parent call
        // was given. PRD-mcphost-dry-run-side-effects: this also means a
        // composed child under `host.tool_test` inherits the dry-run-aware
        // bridge, so a nested `mcphost.call`/chain step naming an
        // allowlisted host verb still lands inside the open savepoint.
        host_dispatch: ctx.host_dispatch.clone(),
        // PRD-mcphost-chain-run-lineage requirement 4: propagate lineage
        // downward only when it's actually active for this call tree (`ctx`
        // itself has a `parent_run_id`) -- a further-nested composed call
        // (this child dispatching its own children, e.g. a chain-of-chains)
        // attributes to THIS dispatch's own row (`child_run_id`), not the
        // top of the tree, so `host.runs.get`'s "one level" inlining stays
        // correct at every depth. `None` when lineage isn't active here
        // (`ctx.parent_run_id` is `None`), matching every other
        // composition-unavailable field above.
        parent_run_id: ctx.parent_run_id.is_some().then(|| child_run_id.to_string()),
        // PRD-mcphost-run-budget-governor requirement 4: the whole call
        // tree shares one ledger, same propagation shape as
        // `compose_children` above.
        budget: ctx.budget.clone(),
        prev_result: prev,
    };

    // PRD-mcphost-run-budget-governor requirement 4: "records the previous
    // child's estimated tokens and latency, then checks the verdict before
    // dispatching the next child" -- checked here, ahead of the dispatch
    // below, using whatever this call tree's ledger already holds from
    // earlier children. `Exceeded` refuses this child outright (it is never
    // dispatched at all) and persists the terminal verdict so a concurrent
    // `host.runs.get` reads `exceeded`, not a stale `alert`/`ok` from the
    // last child that actually ran.
    if let Some(budget) = ctx.budget.as_ref() {
        let now_ms = crate::state::now_unix_ms();
        if let Verdict::Exceeded { dimension } = budget.check(now_ms) {
            let detail = budget.exceeded_detail(dimension, now_ms);
            budget.persist(now_ms).await;
            return Err(KindError::structured_with(
                BUDGET_EXCEEDED,
                format!(
                    "this run's budget is exceeded on dimension '{}'",
                    dimension.as_str()
                ),
                detail,
            ));
        }
    }

    let args_for_estimate = args.clone();
    let dispatch_start = Instant::now();
    let result = kind.call(&row.spec, args, &child_ctx).await;
    let latency_ms = dispatch_start.elapsed().as_millis() as i64;

    if let (Ok(value), Some(budget)) = (&result, ctx.budget.as_ref()) {
        let est_tokens = crate::budget::estimate_tokens(&args_for_estimate, value);
        budget.record(est_tokens, latency_ms);
        budget.persist(crate::state::now_unix_ms()).await;
    }

    result
}

/// PRD-mcphost-composition requirements 1/2: dispatches `target_name` (in
/// `tenant_id`'s tool table) as a child of whatever call `ctx` belongs to.
/// The one entry point every composing `Kind` uses -- today `chain`'s step
/// dispatch; once the sandbox grows a nested-call channel, `python`'s
/// `mcphost.call` calls this too, unchanged.
///
/// Enforces, in order: requirement 2's immediate self-call refusal
/// (`compose_self_call`), the depth ceiling (`compose_depth_exceeded`,
/// [`COMPOSE_DEPTH_MAX`]), and the per-tree children ceiling
/// (`compose_children_exceeded`, [`COMPOSE_CHILDREN_MAX`]) -- all before
/// `target_name` is even looked up, so a refusal never touches the tool
/// table. `ctx.compose_children`/`compose_db`/`compose_kinds` all being
/// `Some` is this function's precondition for anything past the ceiling
/// checks; a caller with any of them `None` gets a plain `Exec` error
/// rather than a panic (composition not wired into this call context --
/// `host.tool_test`/`host.tool_run` today).
///
/// PRD-mcphost-chain-run-lineage requirement 4: when `ctx.parent_run_id` is
/// `Some` (lineage active for this call tree), records ONE run row for
/// THIS dispatch -- `trigger: "composition"`, `parent_run_id:
/// ctx.parent_run_id`, `status` following [`compose_dispatch`]'s own
/// `Ok`/`Err` outcome -- regardless of WHERE in `compose_dispatch` that
/// outcome came from (a refused self-call/depth/children-ceiling/
/// tool-lookup exactly as much as the target `Kind::call` itself failing):
/// every one of those is "this step was attempted," matching `chain.rs`'s
/// own pre-existing `steps` trace, which already reports a step's dispatch
/// refusal (e.g. `tool_not_found`) the same way it reports the target's own
/// failure. `step_no`/`parent_tool` (P1 requirement 8, AC11) are `chain`'s
/// own step-numbering (`None`/absent for every other composing kind, e.g.
/// python's `mcphost.call`) and the immediate caller's own tool name,
/// respectively -- NOT the top of the composition tree, so nested
/// composition attributes each row to its own immediate parent. When
/// `ctx.parent_run_id` is `None` (lineage not active, e.g. `host.tool_test`/
/// `host.tool_run`), this records nothing at all, unchanged from before
/// this PRD.
#[allow(clippy::too_many_arguments)]
pub async fn compose_call(
    ctx: &CallCtx,
    tenant_id: i64,
    target_name: &str,
    args: Value,
    timeout_s: Option<u64>,
    step_no: Option<i64>,
) -> Result<Value, KindError> {
    compose_call_ref(ctx, tenant_id, target_name, args, timeout_s, step_no, None, None).await
}

/// [`compose_call`] with `item_index`: PRD-mcphost-chain-fanout-and-join
/// R2 -- one item of a `for_each` step records its run row's `trigger_ref` as
/// `<parent_run_id>#<step_no>:<item_index>` (a log convention) instead of the
/// bare parent id, and (PRD-mcphost-chain-fanout-children-excludes-
/// composition-child R1) the index itself in the `item_index` column.
/// `prev` is the previous chain step's result, handed to the child as
/// [`CallCtx::prev_result`] (PRD-mcphost-jq-kind R3/R5).
#[allow(clippy::too_many_arguments)]
pub async fn compose_call_ref(
    ctx: &CallCtx,
    tenant_id: i64,
    target_name: &str,
    args: Value,
    timeout_s: Option<u64>,
    step_no: Option<i64>,
    item_index: Option<i64>,
    prev: Option<Value>,
) -> Result<Value, KindError> {
    let child_run_id = crate::state::new_ulid();
    let started_unix = crate::state::now_unix();
    let start = Instant::now();
    let (end_user_subject, end_user_issuer, end_user_method) = match &ctx.end_user {
        Some(e) => (Some(e.subject.clone()), e.issuer.clone(), Some(e.method.as_str().to_string())),
        None => (None, None, None),
    };
    // PRD-mcphost-job-timeline-tool R2: the step's row exists from the moment
    // it starts (`in_flight`), so a timeline read mid-run sees it `running`.
    let row_for = |parent_run_id: &String| crate::db::ComposedRun {
        run_id: child_run_id.clone(),
        tenant_id,
        trigger_ref: match (item_index, step_no) {
            (Some(index), Some(step)) => format!("{parent_run_id}#{step}:{index}"),
            _ => parent_run_id.clone(),
        },
        parent_run_id: parent_run_id.clone(),
        tool_name: target_name.to_string(),
        step_no,
        item_index,
        parent_tool: ctx.tool_name.clone().unwrap_or_default(),
        status: crate::db::COMPOSED_IN_FLIGHT.to_string(),
        error_class: None,
        result_ref: None,
        started_unix,
        finished_unix: None,
        duration_ms: None,
        end_user_subject: end_user_subject.clone(),
        end_user_issuer: end_user_issuer.clone(),
        end_user_method: end_user_method.clone(),
    };
    if let (Some(parent_run_id), Some(db)) = (ctx.parent_run_id.as_ref(), ctx.compose_db.as_ref()) {
        let _ = db.insert_composed_run(row_for(parent_run_id)).await;
    }
    let result = compose_dispatch(ctx, tenant_id, target_name, args, timeout_s, &child_run_id, prev).await;

    // PRD-mcphost-lineage-runtime-edge-writers R4: the caller now depends on
    // the callee. A chain step (`step_no` is a chain concept) hangs its edge
    // on the chain's own node. A dry run (`test_mode`) writes nothing.
    if !ctx.test_mode
        && let Some(caller) = ctx.tool_name.as_deref()
    {
        ctx.table.record_call_edge(caller, step_no.is_some(), target_name).await;
    }

    if let (Some(parent_run_id), Some(db)) = (ctx.parent_run_id.clone(), ctx.compose_db.as_ref()) {
        let duration_ms = start.elapsed().as_millis() as i64;
        let finished_unix = crate::state::now_unix();
        let (status, error_class, result_value): (&str, Option<String>, Option<&Value>) = match &result {
            Ok(value) => ("done", None, Some(value)),
            Err(e) => (
                "failed",
                Some(crate::errors::AppError::from(e.clone()).code().to_string()),
                None,
            ),
        };
        // requirement 4: "result storage for children follows the existing
        // parts rule" -- a successful child's result lives at the same
        // `runs/<id>/part/0` key `run_one_job` writes for a job, so
        // `host.runs.purge` (which already deletes every `runs/<id>/part/*`
        // key for a `done` row with a `result_ref`) cascades to a child's
        // stored result with no extra code of its own. Awaited (not
        // fire-and-forget) so the part is already readable by the time this
        // dispatch (and the whole chain call it's part of) returns.
        let mut result_ref = None;
        if let Some(value) = result_value {
            // PRD-mcphost-chain-publish-time-path-check requirement 1: a
            // chain step's finished child run teaches the publish gate the
            // step tool's real result keys, same as an async run does.
            let shape = chain::observed_shape(value);
            if !shape.is_empty() {
                let shape = shape.into_iter().map(|(k, t)| (k, t.to_string())).collect();
                let _ = db.merge_observed_outputs(tenant_id, target_name.to_string(), shape).await;
            }
            let value_json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
            let bytes = value_json.len() as i64;
            let _ = db
                .state_kv_set(tenant_id, crate::runs::part_key(&child_run_id, 0), String::new(), value_json)
                .await;
            result_ref = Some(json!({"parts": 1, "bytes": bytes, "content_type": "application/json"}).to_string());
        }
        let done = crate::db::ComposedRun {
            status: status.to_string(),
            error_class,
            result_ref,
            finished_unix: Some(finished_unix),
            duration_ms: Some(duration_ms),
            ..row_for(&parent_run_id)
        };
        if !db.finish_composed_run(done.clone()).await.unwrap_or(false) {
            let _ = db.insert_composed_run(done).await;
        }
    }

    result
}

/// PRD-mcphost-job-timeline-tool R2: records the run row of a chain step that
/// failed BEFORE any dispatch (its argument mapping resolved to nothing and
/// `on_error: continue` let the chain go on), so the step still has a row for
/// `host.job.timeline` to read. A no-op when lineage is not active, same as
/// [`compose_call_ref`].
pub async fn record_undispatched_step(ctx: &CallCtx, tenant_id: i64, target_name: &str, step_no: i64, error_class: &str) {
    let (Some(parent_run_id), Some(db)) = (ctx.parent_run_id.clone(), ctx.compose_db.as_ref()) else {
        return;
    };
    let now = crate::state::now_unix();
    let _ = db
        .insert_composed_run(crate::db::ComposedRun {
            run_id: crate::state::new_ulid(),
            tenant_id,
            trigger_ref: parent_run_id.clone(),
            parent_run_id,
            tool_name: target_name.to_string(),
            step_no: Some(step_no),
            item_index: None,
            parent_tool: ctx.tool_name.clone().unwrap_or_default(),
            status: "failed".to_string(),
            error_class: Some(error_class.to_string()),
            result_ref: None,
            started_unix: now,
            finished_unix: Some(now),
            duration_ms: Some(0),
            end_user_subject: None,
            end_user_issuer: None,
            end_user_method: None,
        })
        .await;
}

/// What [`Kind::pool_signals`] reports: python cold-call durations
/// `(unix ts, ms)` recent enough to be worth windowing, in-flight calls past
/// `wedge_factor` x their wall-clock timeout, and the warm pool's size.
/// PRD-mcphost-call-concurrency-visible R1: a tenant's live admission counts
/// (see [`Kind::admission_snapshot`]).
#[derive(Clone, Copy, Debug)]
pub struct AdmissionSnapshot {
    pub in_flight: usize,
    pub host_in_flight: usize,
    pub host_limit: usize,
}

#[derive(Clone, Debug, Default)]
pub struct PoolSignals {
    pub cold_starts: Vec<(i64, u64)>,
    pub wedged: usize,
    /// The `tenant/tool` key of each wedged call: for the tracing line only,
    /// never `/status.json`.
    pub wedged_keys: Vec<String>,
    /// Every child the pool tracks, idle or out on a call.
    pub pool_size: usize,
    /// Calls currently in flight (the wedged ones included).
    pub in_flight_count: usize,
    /// PRD-mcphost-sandbox-pool-self-restart-v2 R5: a restart is draining
    /// the pool; new calls wait for it.
    pub draining: bool,
}

/// PRD-mcphost-sandbox-pool-self-restart-v2 R3: how many children the pool
/// held when a restart looked at it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolCounts {
    pub wedged: usize,
    pub pool_size: usize,
    pub in_flight_count: usize,
}

/// What [`Kind::pool_restart`] is asked: which calls are wedged, and how
/// long healthy calls may keep running while the pool drains.
#[derive(Clone, Copy, Debug)]
pub struct PoolRestartRequest {
    pub wedge_factor: f64,
    pub drain_budget: Duration,
}

/// What a finished [`Kind::pool_restart`] reports for the ledger row.
#[derive(Clone, Debug, Default)]
pub struct PoolRestartEvidence {
    pub before: PoolCounts,
    pub after: PoolCounts,
    /// Stderr tail of each killed wedged child, at most
    /// [`POOL_STDERR_TAIL_MAX`] bytes each.
    pub stderr_tails: Vec<String>,
}

/// R7: the most stderr bytes one killed child contributes to a ledger row.
pub const POOL_STDERR_TAIL_MAX: usize = 2048;

/// A tool execution kind. Implementors are registered in a [`KindRegistry`]
/// under a fixed [`Kind::name`]; `host.tool_publish` names the kind by that
/// string and stores the caller's `spec` alongside it.
#[async_trait::async_trait]
pub trait Kind: Send + Sync {
    /// The registry key this kind is published under (e.g. `"echo"`).
    fn name(&self) -> &'static str;

    /// Validate a tenant-supplied `spec` before it is stored. Return
    /// [`KindError::InvalidSpec`] naming what's wrong.
    fn validate(&self, spec: &Value) -> Result<(), KindError>;

    /// PRD-mcphost-spec-unknown-field-rejection requirement 1: this kind's
    /// own top-level spec field names -- the same list its field-help table
    /// (or raw struct) already enumerates for error messages, now also used
    /// by [`check_unknown_spec_field`] to refuse a spec key no kind
    /// understands before it's ever parsed or stored. `&[]` (the default)
    /// for a `Kind` with no notion of this check (test-only fixtures in
    /// `tests/ac15_call_timeout.rs`/`tests/ac17_kind_conformance.rs`) --
    /// safe because [`check_unknown_spec_field`] is only ever invoked from
    /// `control::tool_publish`/`handler::spec_test`, never from `Kind::
    /// validate` itself, so a fixture `Kind` exercised only via direct
    /// `Kind` method calls (`kinds::conformance`) never reaches it.
    fn known_spec_fields(&self) -> &'static [&'static str] {
        &[]
    }

    /// PRD-mcphost-publish-schema-from-registry requirement 2: the one spec
    /// field this kind's parser requires unconditionally (`echo.schema`,
    /// `python.source`, `chain.steps`, `wasm.component`), rendered as the
    /// `required` of its `host.tool_publish` schema branch. `None` (the
    /// default) when a kind has no single unconditional field -- `http`'s
    /// `method`+`url` XOR `upstream` stays a runtime check.
    fn required_spec_field(&self) -> Option<&'static str> {
        None
    }

    /// PRD-mcphost-publish-schema-from-registry requirement 6: a one-line
    /// description of `field` for the published schema, read from the same
    /// per-field hints the kind's own error messages use. `None` (the
    /// default) when the kind keeps no hint for it.
    fn spec_field_description(&self, _field: &str) -> Option<String> {
        None
    }

    /// Every simultaneously-failing field, not just the first (requirement 3
    /// / AC2): a `Kind` that can cheaply check more than one field
    /// independently should override this to collect every violation
    /// instead of returning at the first with `?`, so `host.tool_publish`
    /// reports every failing field in one round trip instead of one per
    /// attempt. Defaults to running [`Kind::validate`] and wrapping its
    /// single `Err` in a one-element vec (empty on `Ok`) -- every existing
    /// `Kind` gets this for free with no behavior change until it opts in.
    fn validate_all(&self, spec: &Value) -> Vec<KindError> {
        match self.validate(spec) {
            Ok(()) => Vec::new(),
            Err(e) => vec![e],
        }
    }

    /// Deeper validation that needs to run out-of-process (PRD-mcphost-code-tools
    /// requirement 2: a `python` tool's source must be parsed and checked
    /// for `main` "in the sandbox, never in the host process", which means
    /// a subprocess call -- something [`Kind::validate`]'s synchronous
    /// signature can't do). Runs after `validate` succeeds, still before the
    /// spec is stored. Kinds with no such need (`echo`, `http`) use the
    /// default no-op.
    async fn validate_async(&self, _spec: &Value) -> Result<(), KindError> {
        Ok(())
    }

    /// Describe the tool this `spec` would publish: its (kind-local) name,
    /// description, and JSON Schema for arguments. The host overrides
    /// `ToolDescriptor::name` with `<namespace>.<published-name>` when it
    /// builds the wire-level `Tool`; what this method returns for `name` is
    /// only ever used as a hint (e.g. in error messages).
    fn describe(&self, spec: &Value) -> ToolDescriptor;

    /// PRD-mcphost-prompts-from-published-tools R2: a prompt-style kind
    /// renders its template from `args` here -- the dry-run path behind
    /// `prompts/get`, which never calls the provider and is never metered.
    /// `None` (the default) means this kind is not a prompt kind.
    fn render_prompt(&self, _spec: &Value, _args: &serde_json::Map<String, Value>) -> Option<Result<String, KindError>> {
        None
    }

    /// Names of `secret.<name>` references this `spec` would need at call
    /// time, so `host.tool_publish` can reject an unknown secret before the
    /// tool is ever called (requirement 3 / AC3: `secret_missing` naming
    /// the secret). Kinds with no secret-templating concept (`echo`) don't
    /// override this; the default is "none needed."
    fn referenced_secrets(&self, _spec: &Value) -> Vec<String> {
        Vec::new()
    }

    /// PRD-mcphost-upstream-token-vault requirement 4: the vault provider
    /// name this `spec` declares (`upstream_provider: "<provider>"`), if
    /// any. The host's real dispatch path (`handler.rs::call_published_tool`)
    /// resolves (and refreshes) the calling end user's stored token for
    /// this provider BEFORE `Kind::call` ever runs, so a call with no
    /// connected token never reaches the kind at all (`upstream_not_connected`,
    /// AC6) -- the resolved token then rides along on [`CallCtx::vault_token`].
    /// Kinds with no such notion (`echo`, `python`) don't override this;
    /// only `http` does.
    fn declared_upstream_provider(&self, _spec: &Value) -> Option<String> {
        None
    }

    /// PRD-mcphost-chain-run-lineage requirement 3: `true` for a `Kind`
    /// whose own [`Kind::call`] performs its own args-completeness check
    /// (and reports a kind-specific structured error naming every missing
    /// field) rather than relying on the generic `input_schema` validator
    /// every dispatch path (`call_published_tool`, `host.tool_test`,
    /// `host.tool_run`, [`compose_call`], `runs::enqueue[_shared]`) runs
    /// before ever reaching [`Kind::call`]. `chain`'s `input_schema.required`
    /// (requirement 1) exists for introspection (`tools/list`, `host.tool_spec`)
    /// -- if the generic validator also enforced it, a call missing an
    /// input would fail `args_invalid` before `chain`'s own call-time
    /// pre-check ever ran, so `compose_input_missing` (naming every missing
    /// field, not just the first) would be unreachable. Defaults to `false`
    /// (unchanged behavior) for every kind whose schema fully describes
    /// what the generic validator should enforce.
    fn validates_own_args(&self) -> bool {
        false
    }

    /// PRD-mcphost-python-kind-plain-env requirement 1: this `spec`'s own
    /// plain (non-secret) `env` map, if it declares one -- used for the
    /// env/secret collision check `host.tool_publish`/`host.secret_set`
    /// run (AC4), the descriptor surface returned to a caller (AC7), and
    /// (best effort) `admin.*` tool inspection reporting names and total
    /// size, never values (AC10). `BTreeMap::new()` (the default) for a
    /// kind with no such notion (`echo`, `http`); only `python` overrides
    /// it.
    fn env_map(&self, _spec: &Value) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// PRD-mcphost-sandbox-file-processing-libs R2: extra `host.tool_publish`
    /// response fields describing how this spec's runtime env is provided
    /// (`{env: "preinstalled", build_ms: 0}` for a python spec on the shared
    /// base env). `None` (the default) adds nothing.
    fn publish_env_report(&self, _spec: &Value) -> Option<Value> {
        None
    }

    /// PRD-mcphost-call-limits-honest requirement 1: the per-call deadline
    /// this `spec` itself declares (already bounded by the kind's own
    /// maximum, e.g. `python`'s `MAX_TIMEOUT_S`), if any. Every real
    /// dispatch site in `handler.rs` uses this in place of
    /// `AppState::call_timeout` when it returns `Some` -- `CALL_TIMEOUT`
    /// (or its `AppState` field) is the *default* a spec falls back to when
    /// this returns `None`, not a ceiling every call is silently held to
    /// regardless of what it declared. Defaults to `None` (unchanged
    /// behavior) for every kind with no per-tool notion of a timeout
    /// (`echo`, `http`); `python` is this PRD's only override.
    fn requested_timeout(&self, _spec: &Value) -> Option<Duration> {
        None
    }

    /// PRD-mcphost-shared-tool-spec-readback requirement 3: the redacted
    /// view of `spec` `host.tool_spec_shared` returns to a sharee -- an
    /// allowlist of fields (never a denylist over the stored spec), so a
    /// new field a kind's spec later gains is excluded by default instead
    /// of leaked. `json!({})` (the default) for a kind with no exposable
    /// fields defined yet; `python` is this PRD's only override.
    fn redacted_spec_for_sharing(&self, _spec: &Value) -> Value {
        json!({})
    }

    /// PRD-mcphost-tool-test AC1: the pip requirements a publish of this
    /// `spec` would build its environment with -- reported by
    /// `host.spec_test` alongside `describe`'s `input_schema` so a
    /// pre-publish dry run sees both halves of what publishing would infer.
    /// `Vec::new()` (the default) for a kind with no such notion (`echo`,
    /// `http`); only `python` overrides it.
    fn requirements(&self, _spec: &Value) -> Vec<String> {
        Vec::new()
    }

    /// A complete minimal working example for this kind (see
    /// [`KindExample`]), used to build `host.tool_publish`'s per-kind
    /// description and `host.quickstart`'s filled-in call sequence.
    /// Defaults to an empty placeholder so test-only `Kind` impls (e.g.
    /// `tests/ac15_call_timeout.rs`'s never-completing kind,
    /// `tests/ac17_kind_conformance.rs`'s conformance fixtures) don't have
    /// to implement it; every kind actually registered in `main.rs`
    /// (`echo`, `http`, `python`) overrides it.
    fn example(&self) -> KindExample {
        KindExample {
            spec: Value::Null,
            call_args: serde_json::json!({}),
            blurb: String::new(),
        }
    }

    /// PRD-mcphost-kind-docs-from-registry R1: the type and meaning of each
    /// of this kind's `known_spec_fields()`, one row per field, beside the
    /// field list itself. [`kinddoc::UNIVERSAL_FIELD_DOCS`] covers the
    /// universal fields.
    fn field_docs(&self) -> &'static [kinddoc::FieldDoc] {
        &[]
    }

    /// PRD-mcphost-kind-field-docs-required-from-parse-spec R1: one entry per
    /// accepted spec shape, each the smallest spec `validate` accepts.
    /// [`kinddoc::derive_requiredness`] probes `validate` with these to learn
    /// which fields are required, so requiredness is never hand-written.
    /// Empty (the default) for a test-only kind; every registered kind
    /// overrides it, which `kreqd_ac02` enforces.
    fn minimal_specs(&self) -> Vec<Value> {
        Vec::new()
    }

    /// The plan ceilings (`Plan::ceilings_flat` names) that bound a call to
    /// this kind, rendered with their free and pro values on its page.
    fn ceiling_fields(&self) -> &'static [&'static str] {
        &[]
    }

    /// The `mcphost.*` bridge modules a tool of this kind can import, for
    /// the one kind that has any (`python`).
    fn bridge_modules(&self) -> Option<&'static [python::BridgeModule]> {
        None
    }

    /// Everything this kind's page tables are generated from.
    fn doc(&self, plans: &crate::plans::PlanCatalog) -> kinddoc::KindDoc {
        // PRD-mcphost-kind-field-docs-required-from-parse-spec R2/R3: the
        // `required` column is probed from `validate`, never hand-written. A
        // kind with no minimal specs (a test-only kind) falls back to its
        // single `required_spec_field()`.
        let requiredness: Vec<(&'static str, kinddoc::Requiredness)> =
            if self.minimal_specs().is_empty() {
                self.known_spec_fields()
                    .iter()
                    .map(|f| {
                        let always = self.required_spec_field() == Some(*f);
                        (*f, if always { kinddoc::Requiredness::Always } else { kinddoc::Requiredness::Never })
                    })
                    .collect()
            } else {
                kinddoc::derive_requiredness(self).into_iter().map(|(d, r)| (d.name, r)).collect()
            };
        kinddoc::assemble(
            self.name(),
            self.example(),
            self.known_spec_fields(),
            requiredness,
            self.field_docs(),
            self.ceiling_fields(),
            self.contract(),
            self.bridge_modules(),
            self.minimal_specs(),
            plans,
        )
    }

    /// What this kind may return on failure and how the generated
    /// conformance suite ([`conformance::run_contract`]) drives it. Required:
    /// a kind without a contract does not compile.
    fn contract(&self) -> &'static contract::KindContract;

    /// Execute a call. `args` have not yet been validated against the
    /// descriptor's input schema when this is invoked directly (the host's
    /// dispatch path validates first); implementations that are exercised
    /// directly by the conformance suite should still validate defensively.
    async fn call(&self, spec: &Value, args: Value, ctx: &CallCtx) -> Result<Value, KindError>;

    /// PRD-mcphost-code-tools-warm-pool requirement 3: `host.tool_run` --
    /// the same execution `call` would do, minus a `calls` row and metering,
    /// returning whatever raw debug information (stdout, stderr, exit code,
    /// ...) this kind can produce. Kinds with no such notion (`echo`,
    /// `http`) don't override this; the default names the RPC unsupported
    /// for that kind rather than silently falling back to an ordinary call
    /// (which would defeat the "no calls row" guarantee `handler.rs` can't
    /// itself enforce for a kind it doesn't understand).
    async fn tool_run(
        &self,
        _spec: &Value,
        _args: Value,
        _ctx: &CallCtx,
    ) -> Result<Value, KindError> {
        Err(KindError::structured(
            codes::TOOL_RUN_UNSUPPORTED,
            "this tool's kind does not support host.tool_run",
        ))
    }

    /// A previously-published tool under this kind is gone -- republished
    /// (new source/spec under the same name) or removed outright. Kinds
    /// with no out-of-process state tied to a specific tool name (`echo`,
    /// `http`) don't override this. `kinds::python` overrides it to kill and
    /// evict any warm sandbox for `(tenant_id, local_name)` synchronously,
    /// so PRD-mcphost-code-tools-warm-pool AC3's "killed before the
    /// operation returns" holds regardless of the warm sandbox's TTL.
    async fn on_tool_changed(&self, _tenant_id: i64, _local_name: &str) {}

    /// PRD-mcphost-first-call-reliability requirement 4: a tool of this kind
    /// was just published (or republished) successfully -- pre-provision
    /// whatever out-of-process state (e.g. a build) the common "publish,
    /// then call a few seconds later" case would otherwise pay for at call
    /// time. Called with the freshly-stored `spec` right after
    /// `host.tool_publish` writes it, never awaited by the caller (a slow
    /// or failed provision here must not delay or fail the publish RPC).
    /// Kinds with no such notion (`echo`, `http`) don't override this.
    async fn on_tool_published(
        &self,
        _tenant_id: i64,
        _namespace: &str,
        _local_name: &str,
        _spec: &Value,
    ) {
    }

    /// A tenant is gone (disabled or deleted). Same idea as
    /// [`Kind::on_tool_changed`], but for every tool of this kind that
    /// tenant owns at once -- `kinds::python` evicts every warm sandbox
    /// keyed to `tenant_id`, regardless of tool name.
    async fn on_tenant_removed(&self, _tenant_id: i64) {}

    /// PRD-mcphost-sandbox-ready requirement 1/3: this kind's most recent
    /// sandbox self-test result, if it has one. `None` (the default) for a
    /// kind with no sandboxed-subprocess concept (`echo`, `http`) -- neither
    /// `/healthz` nor `host.tool_publish`'s readiness gate treat `None` as
    /// "unready", only an explicit `Some(status)` with `ready: false` does,
    /// so those kinds are entirely unaffected (PRD non-goal / AC4).
    /// `/healthz` and the publish-time gate both call this through
    /// [`KindRegistry::all`] rather than a concrete downcast, so a future
    /// second sandboxed kind (e.g. `wasm`) gets the same reporting for free.
    fn sandbox_status(&self) -> Option<crate::sandbox::SandboxStatus> {
        None
    }

    /// PRD-mcphost-sandbox-ready requirement 4: re-runs this kind's sandbox
    /// self-test immediately (`admin.sandbox_recheck`) and returns the
    /// fresh status, having already updated whatever [`Kind::sandbox_status`]
    /// reads from. `None` (the default) for a kind with none.
    async fn sandbox_recheck(&self) -> Option<crate::sandbox::SandboxStatus> {
        None
    }

    /// PRD-mcphost-golden-signals-self-probe R2: this kind's sandbox-pool
    /// readings for the cold-start and pool-health signals. `None` (the
    /// default) for a kind with no pool.
    fn pool_signals(&self, _wedge_factor: f64) -> Option<PoolSignals> {
        None
    }

    /// PRD-mcphost-sandbox-pool-self-restart-v2 R3: drains this kind's pool,
    /// kills its wedged calls, lets healthy ones finish inside the drain
    /// budget, cancels the rest, rebuilds the pool. `None` (the default) for
    /// a kind with no pool; `Err` names why the restart could not complete.
    async fn pool_restart(&self, _req: PoolRestartRequest) -> Option<Result<PoolRestartEvidence, String>> {
        None
    }

    /// R3: the ledger row id of the restart that just ran, for the calls it
    /// cancelled to put in their `tool_timeout`.
    fn pool_restart_published(&self, _heal_action_id: i64) {}

    /// PRD-mcphost-first-publish-real-kind requirement 3: this kind's own
    /// current estimate (in seconds) of how long a caller hitting
    /// `sandbox_unavailable` should wait before retrying, when it can offer
    /// one. `None` (the default, and every kind but `python` today) means
    /// "no estimate" -- [`crate::errors::AppError::sandbox_unavailable`]'s
    /// caller falls back to a fixed 5s in that case, same as a kind that
    /// never overrides this at all.
    fn queue_wait_estimate_s(&self) -> Option<u32> {
        None
    }

    /// PRD-mcphost-call-concurrency-visible R1: this kind's live admission
    /// counts for `tenant_id`, `None` (the default) for a kind with no
    /// admission cap.
    fn admission_snapshot(&self, _tenant_id: i64, _concurrent_calls_per_tenant: usize) -> Option<AdmissionSnapshot> {
        None
    }

    /// PRD-mcphost-call-cost-estimate: the `capacity` refusal a real call to
    /// this kind would get right now for `tenant_id`, read WITHOUT taking a
    /// slot -- what a dry run (`host.estimate`) asks. The real call keeps
    /// its own acquire inside [`Kind::call`] (it has to hold the slot);
    /// this and that build the same error. `None` (the default) for every
    /// kind with no admission cap.
    fn admission_capacity(&self, _tenant_id: i64, _concurrent_calls_per_tenant: usize) -> Option<KindError> {
        None
    }

    /// PRD-mcphost-result-envelope-contract requirement 1 (extended by
    /// PRD-mcphost-spec-output-paths requirement 2/3 to carry each entry's
    /// optional [`Path`]): the output fields this `spec` declares (its own
    /// `outputs`, when present) -- `Kind::call` promotes each to
    /// `result.payload.<field>` (directly from its `path`, when it has one,
    /// else via the wrapper search) and `host.tool_test` reports any that
    /// never land there. `Vec::new()` (the default) for a kind with no
    /// declared-outputs concept, or an unparseable spec (publish-time
    /// validation already rejects that spec before this is ever reached in
    /// practice; this fallback exists only so the method never panics) -- a
    /// tool that declares nothing gets no envelope changes at all (additive,
    /// see Migration/compatibility).
    fn declared_outputs(&self, _spec: &Value) -> Vec<OutputDecl> {
        Vec::new()
    }

    /// PRD-mcphost-result-envelope-contract requirement 4: locates the
    /// envelope contract's `payload` object inside whatever `Value`
    /// `Kind::call` returned, so `host.tool_test` can check declared
    /// fields against it without knowing each kind's own test-mode
    /// wrapping. The default covers an ordinary (non-test-mode) call,
    /// where `payload` sits at the result's own top level; a kind whose
    /// `test_mode` echo nests the response elsewhere (`http`'s
    /// `response.payload`, `python`'s `result.payload`) overrides this to
    /// also check that path.
    fn payload_from_call_result<'a>(&self, call_result: &'a Value) -> Option<&'a Value> {
        call_result.get("payload")
    }

    /// PRD-mcphost-spec-output-paths requirement 5: the *un-promoted* body
    /// [`envelope_report`]'s `seen_at` hint searches for a bare-name
    /// declared field the contract path never got -- distinct from
    /// [`Kind::payload_from_call_result`] (which is already the promoted
    /// result and so, by definition, never contains the missing field at any
    /// depth `find_seen_at` would need to search). Defaults to the same spot
    /// `payload_from_call_result` reads, which is a reasonable
    /// (non-panicking) answer for a kind that doesn't override either; the
    /// `http` kind overrides this to point at the upstream response body
    /// instead, since that -- not the already-promoted payload -- is what
    /// AC6's `seen_at` example is found in.
    fn source_for_output_search<'a>(&self, call_result: &'a Value) -> Option<&'a Value> {
        self.payload_from_call_result(call_result)
    }
}

/// Registry of known [`Kind`]s, keyed by [`Kind::name`]. `host.tool_publish`
/// looks kinds up here; an unregistered kind fails naming the registered
/// set.
#[derive(Clone, Default)]
pub struct KindRegistry {
    kinds: BTreeMap<&'static str, Arc<dyn Kind>>,
}

/// PRD-mcphost-unknown-import-domain-hint R1: the `http` and `python` kinds
/// as `main.rs` registers them, both handed the one `own_domain` derived
/// from `public_url` -- so the SSRF rule and the python `unknown_import`
/// hint can never read different domains.
pub fn network_kinds(
    public_url: &str,
    data_dir: &std::path::Path,
) -> Result<(http::HttpKind, python::PythonKind), KindError> {
    let own_domain = http::own_domain_from_url(public_url);
    let python_kind = python::PythonKind::new(data_dir).with_own_domain(own_domain.clone());
    Ok((http::HttpKind::new(own_domain)?, python_kind))
}

/// Registers the kinds that need no OS probe or domain first -- `chain`
/// (host-side composition) and `wasm` (in-process Wasmtime). The one place
/// `serve` and [`production_registry`] both take them from.
pub fn register_host_side_kinds(registry: &mut KindRegistry) {
    registry.register(Arc::new(chain::ChainKind));
    registry.register(Arc::new(wasm::WasmKind::new()));
    registry.register(Arc::new(jq::JqKind));
}

/// The kinds `serve` registers -- echo, http, python, chain, wasm -- built
/// the way `main.rs` builds them (minus the python sandbox self-test and the
/// deployment's own `public_url`/data dir), so a conformance test or
/// `examples check` runs over exactly the production kind set.
pub fn production_registry() -> KindRegistry {
    let mut registry = KindRegistry::with_builtin();
    let (http_kind, python_kind) = network_kinds(
        "https://mcphost.dev",
        &std::env::temp_dir().join("mcphost-production-registry"),
    )
    .expect("the production http kind builds from a fixed public_url");
    registry.register(Arc::new(http_kind));
    registry.register(Arc::new(python_kind));
    registry.register(Arc::new(js::JsKind::new(&std::env::temp_dir().join("mcphost-production-registry"))));
    register_host_side_kinds(&mut registry);
    registry
}

/// The kinds `serve` registers, rooted at `data_dir` with the python
/// isolation chosen by the caller (`None` = auto-detect, as `serve` does) --
/// the one constructor `mcphost dev` uses, so the emulator runs the same
/// kind set production does. Returns the registry and the python kind's
/// mechanism name, for the `emulator.sandbox` stamp.
pub fn dev_registry(
    data_dir: &std::path::Path,
    isolation: Option<crate::sandbox::IsolationMechanism>,
) -> Result<(KindRegistry, &'static str), KindError> {
    let own_domain = http::own_domain_from_url("https://mcphost.dev");
    let mut registry = KindRegistry::with_builtin();
    registry.register(Arc::new(http::HttpKind::new(own_domain.clone())?));
    let python_kind = python::PythonKind::with_isolation(
        data_dir,
        isolation.unwrap_or_else(crate::sandbox::detect_mechanism),
    )
    .with_own_domain(own_domain);
    let mechanism = python_kind.mechanism();
    registry.register(Arc::new(python_kind));
    registry.register(Arc::new(js::JsKind::new(data_dir)));
    register_host_side_kinds(&mut registry);
    Ok((registry, mechanism))
}

impl KindRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The registry shipped by this crate: `echo` only. Feature-PRD crates
    /// extend this by calling [`KindRegistry::register`] with their own
    /// kinds after constructing this base.
    pub fn with_builtin() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(echo::EchoKind));
        registry
    }

    pub fn register(&mut self, kind: Arc<dyn Kind>) -> &mut Self {
        self.kinds.insert(kind.name(), kind);
        self
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Kind>> {
        if let Some(kind) = self.kinds.get(name) {
            return Some(kind.clone());
        }
        // PRD-mcphost-uptime-probe-recipe-green: the internal `uptime` kind
        // is built on demand over this registry's own `http` kind, so every
        // registry (production, test fixtures) resolves it without listing
        // it in `names()`/`publish_kind_enum()`.
        (name == crate::uptime::KIND_NAME)
            .then(|| Arc::new(crate::uptime::UptimeKind::new(self.kinds.get("http").cloned())) as Arc<dyn Kind>)
    }

    /// PRD-mcphost-refusals-name-their-cause R5: the one place a spec's shape
    /// is checked, before any kind's `validate`/`validate_all`: a spec that is
    /// not a JSON object is refused for every kind, present or future, as
    /// `spec: must be a JSON object, received <type>`.
    pub fn check_spec_shape(spec: &Value) -> Result<(), KindError> {
        if spec.is_object() { Ok(()) } else { Err(not_a_json_object("spec", spec)) }
    }

    /// [`Kind::validate_all`] behind [`Self::check_spec_shape`].
    pub fn validate_all_checked(kind: &dyn Kind, spec: &Value) -> Vec<KindError> {
        match Self::check_spec_shape(spec) {
            Ok(()) => kind.validate_all(spec),
            Err(e) => vec![e],
        }
    }

    /// [`Kind::validate`] behind [`Self::check_spec_shape`].
    pub fn validate_checked(kind: &dyn Kind, spec: &Value) -> Result<(), KindError> {
        Self::check_spec_shape(spec)?;
        kind.validate(spec)
    }

    /// Registered kind names, stable order, for error messages.
    pub fn names(&self) -> Vec<&'static str> {
        self.kinds.keys().copied().collect()
    }

    /// PRD-mcphost-publish-schema-from-registry requirement 1: every value
    /// the server resolves on `host.tool_publish`'s `kind` -- registered
    /// names, then job-word aliases (`aliases::alias_names`, what
    /// `resolve_kind` falls back to), then outcome words
    /// (`outcomes::all_words`, what `did_you_mean` answers), first
    /// occurrence wins so the enum has no duplicates.
    pub fn publish_kind_enum(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        for name in self
            .names()
            .into_iter()
            .chain(aliases::alias_names())
            .chain(outcomes::all_words())
        {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    /// Every registered kind, for a lifecycle notification
    /// (`on_tool_changed`/`on_tenant_removed`) that must reach whichever
    /// kind actually owns the affected tool -- `control.rs`/`admin.rs` don't
    /// know which kind that is at the call site (a republish's row may have
    /// just been overwritten, and a tenant delete's cascade doesn't name
    /// kinds at all), so both simply notify every kind and let each decide
    /// whether it has any state to clean up (the default no-op costs
    /// nothing for `echo`/`http`).
    pub fn all(&self) -> impl Iterator<Item = &Arc<dyn Kind>> {
        self.kinds.values()
    }
}

crate::err_code! {
    pub BUDGET_EXCEEDED,
    code: "budget_exceeded", family: Call, class: PlanLimit, retryable: false,
    remedy: "Raise the run budget on data.dimension within the plan ceiling, or reduce the work per call.",
}

crate::err_code! {
    pub CHANNEL_UNAVAILABLE,
    code: "channel_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no channel backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub DOCS_UNAVAILABLE,
    code: "docs_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no document backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub DRIFT_UNAVAILABLE,
    code: "drift_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no drift backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub LINEAGE_UNAVAILABLE,
    code: "lineage_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no lineage backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub MSG_UNAVAILABLE,
    code: "msg_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no messaging backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub STATE_UNAVAILABLE,
    code: "state_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no state backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub TABLE_UNAVAILABLE,
    code: "table_unavailable", family: Internal, class: HostRefusal, retryable: false,
    remedy: "This call context has no table backend; call the tool directly instead of from a sandbox.",
}

crate::err_code! {
    pub UNKNOWN_SPEC_FIELD,
    code: "unknown_spec_field", family: Spec, class: AgentFault, retryable: false,
    remedy: "Remove the spec field or use one the kind documents.",
}


#[cfg(test)]
mod spec_output_paths_tests {
    use super::*;

    #[test]
    fn path_parses_dotted_keys_and_bracketed_indices() {
        let path = Path::parse("$.a.b[0].c").expect("valid path");
        let source = json!({"a": {"b": [{"c": "found"}]}});
        assert_eq!(path.resolve(&source), Some(&json!("found")));
        assert_eq!(path.as_str(), "$.a.b[0].c");
    }

    #[test]
    fn path_resolve_returns_none_rather_than_erroring_on_a_miss() {
        let path = Path::parse("$.a.b").expect("valid path");
        assert_eq!(path.resolve(&json!({"a": {}})), None);
        assert_eq!(path.resolve(&json!({"x": 1})), None);
        assert_eq!(path.resolve(&json!([1, 2, 3])), None);
    }

    #[test]
    fn path_rejects_a_wildcard_filter_and_recursive_descent() {
        assert_eq!(Path::parse("$.items[*].a"), Err(PathParseError::Wildcard));
        assert_eq!(Path::parse("$.*"), Err(PathParseError::Wildcard));
        assert_eq!(Path::parse("$.items[?(@.ok)]"), Err(PathParseError::Filter));
        assert_eq!(Path::parse("$..a"), Err(PathParseError::RecursiveDescent));
        assert_eq!(Path::parse("a.b"), Err(PathParseError::Malformed));
        assert_eq!(Path::parse("$.a[x]"), Err(PathParseError::Malformed));
    }

    #[test]
    fn normalize_outputs_accepts_the_list_form_unchanged() {
        let decls = normalize_outputs(&json!(["status", "score"])).expect("valid list");
        assert_eq!(
            decls,
            vec![
                OutputDecl {
                    name: "status".to_string(),
                    path: None
                },
                OutputDecl {
                    name: "score".to_string(),
                    path: None
                },
            ]
        );
    }

    #[test]
    fn normalize_outputs_accepts_the_map_form() {
        let decls = normalize_outputs(&json!({"a": "$.json.a"})).expect("valid map");
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].name, "a");
        assert_eq!(decls[0].path.as_ref().map(Path::as_str), Some("$.json.a"));
    }

    #[test]
    fn normalize_outputs_rejects_a_non_string_map_value() {
        let err = normalize_outputs(&json!({"a": 5})).unwrap_err();
        let KindError::Structured { code, message, data } = err else {
            panic!("expected a Structured error");
        };
        assert_eq!(code, "invalid_spec");
        assert_eq!(data["field"], "outputs.a");
        assert_eq!(data["got"], "number");
        assert!(message.starts_with("invalid spec: outputs.a:"));
    }

    #[test]
    fn normalize_outputs_rejects_an_unsupported_top_level_shape() {
        let err = normalize_outputs(&json!("not a list or map")).unwrap_err();
        let KindError::Structured { data, .. } = err else {
            panic!("expected a Structured error");
        };
        assert_eq!(data["field"], "outputs");
        assert_eq!(data["got"], "string");
    }

    #[test]
    fn find_seen_at_finds_a_key_nested_up_to_depth_three() {
        let source = json!({"json": {"ingestion_status": "ok"}});
        let hints = find_seen_at(&source, "ingestion_status", 3, 3);
        assert_eq!(hints, vec!["$.json.ingestion_status".to_string()]);
    }

    #[test]
    fn find_seen_at_respects_the_depth_and_result_bounds() {
        let deep = json!({"a": {"b": {"c": {"target": 1}}}});
        // depth 3 only reaches a.b.c, not a.b.c.target (depth 4).
        assert!(find_seen_at(&deep, "target", 3, 3).is_empty());
        assert_eq!(find_seen_at(&deep, "target", 4, 3), vec!["$.a.b.c.target"]);

        let many = json!({"a": 1, "b": 1, "c": 1, "d": 1});
        assert_eq!(find_seen_at(&many, "z", 3, 0).len(), 0);
    }

    #[test]
    fn envelope_report_keeps_missing_as_plain_names_and_adds_detail() {
        let declared = vec![
            OutputDecl {
                name: "found_field".to_string(),
                path: None,
            },
            OutputDecl {
                name: "absent_with_path".to_string(),
                path: Some(Path::parse("$.json.absent").unwrap()),
            },
            OutputDecl {
                name: "absent_bare".to_string(),
                path: None,
            },
        ];
        let payload = json!({"found_field": "x"});
        let seen_at_source = json!({"json": {"absent_bare": "here"}});
        let report =
            envelope_report(&declared, Some(&payload), Some(&seen_at_source)).expect("some report");

        let missing = report["missing"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert_eq!(missing, vec!["absent_with_path", "absent_bare"]);

        let detail = report["missing_detail"].as_array().unwrap();
        let with_path = detail
            .iter()
            .find(|d| d["name"] == "absent_with_path")
            .unwrap();
        assert_eq!(with_path["path"], "$.json.absent");

        let bare = detail.iter().find(|d| d["name"] == "absent_bare").unwrap();
        assert_eq!(bare["seen_at"], json!(["$.json.absent_bare"]));

        assert_eq!(report["found_at_contract_path"], json!(["found_field"]));
        assert_eq!(report["green"], false);
    }

    /// PRD-mcphost-spec-output-paths AC1/AC4, reviewer-agent counter_attack
    /// at 708cf46 ("declared-path-silently-shadowed-by-native-top-level-
    /// key"): `payload` starts as a clone of the raw body (http.rs seeds it
    /// that way for the "payload mirrors body" shape), so a body whose top
    /// level already has a same-named key must not let that native value
    /// win over a declared path -- the path is what the publisher wrote and
    /// is what must land at `result.payload.<name>`.
    #[test]
    fn apply_output_decls_lets_a_declared_path_win_over_a_colliding_native_top_level_key() {
        let declared = vec![OutputDecl {
            name: "bridge_status".to_string(),
            path: Some(Path::parse("$.json.bridge_status").unwrap()),
        }];
        let source = json!({"bridge_status": "stale", "json": {"bridge_status": "active"}});
        // http.rs seeds payload as a full clone of the body before calling
        // apply_output_decls -- reproduce that here.
        let mut payload = source.as_object().unwrap().clone();

        apply_output_decls(&mut payload, &source, &declared, Some(&ENVELOPE_WRAPPER_KEYS));

        assert_eq!(payload["bridge_status"], "active");
    }

    /// Same shadowing bug, the AC5 half: a path that fails to resolve must
    /// leave the field genuinely absent, even when the raw body already had
    /// a same-named top-level key -- "absent" means the path's own
    /// resolution, not whatever the body happened to put there.
    #[test]
    fn apply_output_decls_removes_a_colliding_native_key_when_the_declared_path_misses() {
        let declared = vec![OutputDecl {
            name: "bridge_status".to_string(),
            path: Some(Path::parse("$.json.absent").unwrap()),
        }];
        let source = json!({"bridge_status": "stale", "json": {}});
        let mut payload = source.as_object().unwrap().clone();

        apply_output_decls(&mut payload, &source, &declared, Some(&ENVELOPE_WRAPPER_KEYS));

        assert!(!payload.contains_key("bridge_status"));
    }
}
