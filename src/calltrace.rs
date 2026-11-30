//! PRD-mcphost-call-trace-replay: a bounded, sanitized trace per tenant tool
//! call, addressable by the `calls.id` the call's result returns as
//! `call_id`.
//!
//! Three small pieces live here:
//!
//! * a per-call [`Capture`] the python kind fills in while it runs (output
//!   tails, the runner's phase stamps, when the payload was handed to the
//!   sandbox and when the answer came back). It travels in a tokio task-local,
//!   the same way `dryrun` scopes a savepoint, so `Kind::call`'s signature and
//!   every `CallCtx` construction stay untouched;
//! * [`Redactor`], which masks secret-looking argument keys and tenant secret
//!   values before anything is stored;
//! * the call-id slot `host.tool.call` reads back after dispatch.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};

/// stdout/stderr tail bound (requirement 2).
pub const TAIL_BYTES: usize = 4096;
/// `request_json` bound (requirement 2).
pub const REQUEST_BYTES: usize = 8192;
/// Retention: newest N traces per tenant ...
pub const RETAIN_PER_TENANT: i64 = 200;
/// ... and none older than this many seconds.
pub const RETAIN_SECS: i64 = 86_400;

static ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether new calls are traced. On by default; `MCPHOST_CALL_TRACE=0` (read
/// once at startup by [`init_from_env`]) turns it off, the sampling escape
/// hatch the PRD's falsifier asks for if the cost ever exceeds its budget.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn init_from_env() {
    if matches!(std::env::var("MCPHOST_CALL_TRACE").ok().as_deref(), Some("0" | "off" | "false")) {
        set_enabled(false);
    }
}

/// What a kind learned about one call while running it.
pub struct Capture {
    t_call: Instant,
    dispatched: Option<Instant>,
    responded: Option<Instant>,
    stdout: String,
    stderr: String,
    /// `(args_ms, tool_code_ms, serialize_ms)` as the python runner stamped them.
    runner: Option<(f64, f64, f64)>,
    /// Phase timings a kind reports whole (the http kind).
    phases: Option<Value>,
}

pub type SharedCapture = Arc<Mutex<Capture>>;

tokio::task_local! {
    static CAPTURE: SharedCapture;
    static CALL_ID: Arc<AtomicI64>;
}

pub fn new_capture() -> SharedCapture {
    Arc::new(Mutex::new(Capture {
        t_call: Instant::now(),
        dispatched: None,
        responded: None,
        stdout: String::new(),
        stderr: String::new(),
        runner: None,
        phases: None,
    }))
}

/// Runs `fut` with `cap` as the current call's capture.
pub async fn scope<F: Future>(cap: SharedCapture, fut: F) -> F::Output {
    CAPTURE.scope(cap, fut).await
}

fn with<R>(f: impl FnOnce(&mut Capture) -> R) -> Option<R> {
    CAPTURE
        .try_with(|c| {
            let mut guard = c.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard)
        })
        .ok()
}

/// The last `max` bytes of `s`, cut on a char boundary.
pub fn tail_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// The payload is about to be handed to the sandbox: everything before this
/// is host-side admission (`queue_ms`). Called again by a cold fallback, so
/// the latest handoff wins.
pub fn mark_dispatch() {
    with(|c| c.dispatched = Some(Instant::now()));
}

/// A parsed runner envelope came back: its output captures, its phase
/// stamps, and (for an exception) the traceback, which is what the tool
/// "wrote to stderr" last.
pub fn note_envelope(envelope: &Value) {
    if CAPTURE.try_with(|_| ()).is_err() {
        return;
    }
    let text = |key: &str| envelope.get(key).and_then(Value::as_str).unwrap_or("");
    let mut stderr = text("stderr_capture").to_string();
    let traceback = text("traceback");
    if envelope.get("ok").and_then(Value::as_bool) != Some(true) && !traceback.is_empty() {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(traceback);
    }
    let stdout = tail_bytes(text("stdout_capture"), TAIL_BYTES).to_string();
    let stderr = tail_bytes(&stderr, TAIL_BYTES).to_string();
    let phase = |t: &Value, key: &str| t.get(key).and_then(Value::as_f64);
    let runner = envelope.get("timings").and_then(|t| {
        Some((phase(t, "args_ms")?, phase(t, "tool_code_ms")?, phase(t, "serialize_ms")?))
    });
    with(|c| {
        c.responded = Some(Instant::now());
        c.stdout = stdout;
        c.stderr = stderr;
        c.runner = runner;
    });
}

/// The sandbox died without a readable envelope: the process's own tails are
/// all there is.
pub fn note_process_tails(stdout: &str, stderr: &str) {
    if CAPTURE.try_with(|_| ()).is_err() {
        return;
    }
    let stdout = tail_bytes(stdout, TAIL_BYTES).to_string();
    let stderr = tail_bytes(stderr, TAIL_BYTES).to_string();
    with(|c| {
        c.responded = Some(Instant::now());
        c.stdout = stdout;
        c.stderr = stderr;
    });
}

/// A kind that measures its own phases (http) reports them whole.
pub fn note_phases(phases: Value) {
    with(|c| c.phases = Some(phases));
}

impl Capture {
    /// Records output captured outside the python envelope path.
    pub fn set_output(&mut self, stdout: &str, stderr: &str) {
        self.stdout = tail_bytes(stdout, TAIL_BYTES).to_string();
        self.stderr = tail_bytes(stderr, TAIL_BYTES).to_string();
    }

    pub fn stdout(&self) -> &str {
        &self.stdout
    }

    pub fn stderr(&self) -> &str {
        &self.stderr
    }

    /// `queue_ms` is the host's own admission-to-handoff time; the
    /// runner reports its three internal phases; `runner_start_ms` is what is
    /// left of the sandbox round trip once those are taken out (interpreter
    /// boot, the tool module's import, pipe transit) -- so the five add up to
    /// the call's `duration_ms` by construction of what each one measures.
    pub fn timings(&self) -> Value {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        let queue = self.dispatched.map(|d| ms(d.duration_since(self.t_call))).unwrap_or(0.0);
        if let Some(Value::Object(phases)) = &self.phases {
            let mut out = phases.clone();
            out.insert("queue_ms".to_string(), json!(queue.round() as i64));
            return Value::Object(out);
        }
        match (self.dispatched, self.responded, self.runner) {
            (Some(dispatched), Some(responded), Some((args, tool, ser))) => {
                let round_trip = ms(responded.duration_since(dispatched));
                json!({
                    "queue_ms": queue.round() as i64,
                    "runner_start_ms": (round_trip - args - tool - ser).max(0.0).round() as i64,
                    "args_ms": args.round() as i64,
                    "tool_code_ms": tool.round() as i64,
                    "serialize_ms": ser.round() as i64,
                })
            }
            _ => json!({"queue_ms": queue.round() as i64}),
        }
    }
}

/// Runs `fut` with a fresh call-id slot; returns its output and the id the
/// innermost `call_published_tool` published (`None` if none did).
pub async fn with_call_id_slot<F: Future>(fut: F) -> (F::Output, Option<i64>) {
    let slot = Arc::new(AtomicI64::new(0));
    let out = CALL_ID.scope(slot.clone(), fut).await;
    let id = slot.load(Ordering::SeqCst);
    (out, (id > 0).then_some(id))
}

/// Publishes the `calls.id` just written to the enclosing slot, if any.
pub fn publish_call_id(id: i64) {
    let _ = CALL_ID.try_with(|slot| slot.store(id, Ordering::SeqCst));
}

/// Adds `call_id` (a string, per requirement 1) to a result object, or to the
/// `data` of a structured error; anything else is returned unchanged.
pub fn attach_call_id(result: Result<Value, crate::errors::AppError>, id: i64) -> Result<Value, crate::errors::AppError> {
    use crate::errors::AppError;
    match result {
        Ok(Value::Object(mut map)) => {
            map.insert(crate::envelope::CALL_ID_KEY.to_string(), json!(id.to_string()));
            Ok(Value::Object(map))
        }
        Err(AppError::Structured { code, message, data }) => {
            let data = match data {
                Value::Object(mut map) => {
                    map.insert(crate::envelope::CALL_ID_KEY.to_string(), json!(id.to_string()));
                    Value::Object(map)
                }
                Value::Null => {
                    let mut map = serde_json::Map::new();
                    map.insert(crate::envelope::CALL_ID_KEY.to_string(), json!(id.to_string()));
                    Value::Object(map)
                }
                other => other,
            };
            Err(AppError::Structured { code, message, data })
        }
        other => other,
    }
}

/// Key names whose value is never stored (requirement 3).
fn secret_looking(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    ["key", "token", "secret", "password", "authorization"].iter().any(|p| k.contains(p))
}

/// Strings shorter than this are never used as a redaction needle: a 1-2
/// character "secret" would mangle every unrelated value.
const MIN_NEEDLE: usize = 4;

/// Masks a request before it is stored, and remembers every raw value it
/// masked so the output tails can be scrubbed of the same strings.
pub struct Redactor {
    needles: Vec<(String, String)>,
    /// PRD-mcphost-pii-tagging-and-log-redaction-v2 R3: argument names the
    /// tool's publisher tagged as personal data, masked like a secret key.
    pii_keys: Vec<String>,
}

impl Redactor {
    pub fn new(secrets: &HashMap<String, String>) -> Self {
        let needles = secrets
            .iter()
            .filter(|(_, v)| v.len() >= MIN_NEEDLE)
            .map(|(name, v)| (v.clone(), format!("{{{{ secret.{name} }}}}")))
            .collect();
        Self { needles, pii_keys: Vec::new() }
    }

    /// Adds the call's tagged personal-data values (the 3-character floor of
    /// [`crate::logsink::MIN_PII_NEEDLE`] lives in the set, not here) and keys.
    pub fn with_pii(mut self, pii: &crate::logsink::PiiSet) -> Self {
        self.needles.extend(pii.needles().iter().cloned());
        self.pii_keys.extend(pii.keys().iter().cloned());
        self
    }

    /// Key-pattern masking plus by-value secret replacement over a JSON tree.
    pub fn value(&mut self, v: &Value) -> Value {
        match v {
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| {
                        if secret_looking(k) {
                            self.learn(v);
                            (k.clone(), json!("***"))
                        } else if self.pii_keys.contains(k) {
                            // Its values are already needles of the PII set.
                            (k.clone(), json!("***"))
                        } else {
                            (k.clone(), self.value(v))
                        }
                    })
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(|i| self.value(i)).collect()),
            Value::String(s) => Value::String(self.text(s)),
            other => other.clone(),
        }
    }

    /// Remember every string under a masked key as something to scrub from
    /// output text.
    fn learn(&mut self, v: &Value) {
        match v {
            Value::String(s) if s.len() >= MIN_NEEDLE => self.needles.push((s.clone(), "***".to_string())),
            Value::Array(items) => items.iter().for_each(|i| self.learn(i)),
            Value::Object(map) => map.values().for_each(|i| self.learn(i)),
            _ => {}
        }
    }

    /// Replaces every known secret or personal-data value in `s` through
    /// [`scrub`]: overlapping values merge into one span replaced by the
    /// longest one's replacement, so a value that contains another is fully
    /// covered and no partial value survives.
    pub fn text(&self, s: &str) -> String {
        scrub(&self.needles, s)
    }
}

/// Replaces every `(needle, replacement)` occurrence in `s`, working on
/// intervals of the original text rather than on a cursor:
///
/// 1. every occurrence of every needle, overlapping ones included;
/// 2. every replacement marker already in `s` (`[redacted:pii]`, `***`,
///    `{{ secret.x }}`, left by an earlier writer's pass);
/// 3. an occurrence lying wholly inside a marker is dropped, so `pii` inside
///    `[redacted:pii]` is never matched again and a second pass is stable;
/// 4. the kept occurrences that overlap (share at least one byte) merge into
///    one span, which also takes in every marker one of them overlaps
///    (`***abc` holding the secret `*abc` is raw-needle territory end to
///    end). Each span is replaced once, by the replacement of the longest
///    needle in it (ties: the first in `needles`), so no tail of a partial
///    overlap survives. Occurrences that merely touch stay separate spans,
///    each with its own replacement in order, so two adjacent distinct
///    values both keep their placeholder (`{{ secret.A }}{{ secret.B }}`)
///    and a replay restores both.
///
/// Markers no kept occurrence overlaps are copied unchanged. Every interval
/// edge is a match edge, so slicing stays on char boundaries.
pub fn scrub(needles: &[(String, String)], s: &str) -> String {
    if needles.is_empty() || s.is_empty() {
        return s.to_string();
    }
    // (start, end, needle index)
    let mut hits: Vec<(usize, usize, usize)> = Vec::new();
    for (idx, (needle, _)) in needles.iter().enumerate() {
        if needle.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(off) = s[from..].find(needle.as_str()) {
            let at = from + off;
            hits.push((at, at + needle.len(), idx));
            from = at + s[at..].chars().next().map_or(1, char::len_utf8);
        }
    }
    if hits.is_empty() {
        return s.to_string();
    }

    let mut seen = std::collections::HashSet::new();
    let mut markers: Vec<(usize, usize)> = Vec::new();
    for (_, replacement) in needles {
        if !replacement.is_empty() && seen.insert(replacement.as_str()) {
            markers.extend(s.match_indices(replacement.as_str()).map(|(at, m)| (at, at + m.len())));
        }
    }
    markers.sort_unstable();
    // reach[k]: the furthest end of markers[..=k], so "some marker starting
    // at or before `start` ends at or after `end`" is one binary search.
    let reach: Vec<usize> = markers
        .iter()
        .scan(0, |far, &(_, end)| {
            *far = (*far).max(end);
            Some(*far)
        })
        .collect();
    hits.retain(|&(start, end, _)| {
        let k = markers.partition_point(|&(m, _)| m <= start);
        k == 0 || reach[k - 1] < end
    });
    if hits.is_empty() {
        return s.to_string();
    }

    // The longer needle wins a span; equal lengths keep the earlier one.
    let rank = |idx: usize| (needles[idx].0.len(), std::cmp::Reverse(idx));
    let pick = |a: Option<usize>, b: Option<usize>| match (a, b) {
        (Some(x), Some(y)) => Some(if rank(y) > rank(x) { y } else { x }),
        (x, None) => x,
        (None, y) => y,
    };
    let merge = |mut items: Vec<(usize, usize, Option<usize>)>| {
        items.sort_unstable_by_key(|&(start, end, _)| (start, end));
        let mut spans: Vec<(usize, usize, Option<usize>)> = Vec::with_capacity(items.len());
        for (start, end, best) in items {
            match spans.last_mut() {
                // Overlap only: a span starting where the last one ends
                // keeps its own replacement.
                Some(last) if start < last.1 => {
                    last.1 = last.1.max(end);
                    last.2 = pick(last.2, best);
                }
                _ => spans.push((start, end, best)),
            }
        }
        spans
    };
    let mut spans = merge(hits.into_iter().map(|(start, end, idx)| (start, end, Some(idx))).collect());
    let overlapped: Vec<(usize, usize, Option<usize>)> = markers
        .into_iter()
        .filter(|&(start, end)| {
            let k = spans.partition_point(|&(_, span_end, _)| span_end <= start);
            spans.get(k).is_some_and(|&(span_start, _, _)| span_start < end)
        })
        .map(|(start, end)| (start, end, None))
        .collect();
    if !overlapped.is_empty() {
        spans.extend(overlapped);
        spans = merge(spans);
    }

    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    for (start, end, best) in spans {
        out.push_str(&s[pos..start]);
        // Every span holds at least one needle: a marker joins only through one.
        out.push_str(best.map_or("", |idx| needles[idx].1.as_str()));
        pos = end;
    }
    out.push_str(&s[pos..]);
    out
}

/// The failure a trace records: the wire `code`, the message, and for a
/// python exception the `tool.py` line and its source text.
pub fn kind_error_info(err: &crate::kinds::KindError) -> Value {
    use crate::kinds::KindError;
    match err {
        KindError::Structured { code, message, data } => {
            let mut info = json!({"code": code, "message": message});
            for key in ["line", "source_line", "exception_class"] {
                if let Some(v) = data.get(key) {
                    info[key] = v.clone();
                }
            }
            info
        }
        KindError::InvalidSpec(m) => json!({"code": "invalid_spec", "message": m}),
        KindError::InvalidArgs(m) => json!({"code": "args_invalid", "message": m}),
        KindError::Exec(m) => json!({"code": "internal", "message": m}),
    }
}

/// Assembles the row one call stores: sanitized request, redacted and
/// bounded output tails, phase timings, and the parsed failure (if any).
pub fn build_trace(
    secrets: &HashMap<String, String>,
    tool: &str,
    args: &Value,
    capture: Option<&SharedCapture>,
    error: Option<Value>,
) -> crate::db::NewCallTrace {
    let mut redactor = Redactor::new(secrets).with_pii(&crate::logsink::current());
    let mut request = json!({"tool": tool, "args": redactor.value(args)});
    let mut request_json = request.to_string();
    if request_json.len() > REQUEST_BYTES {
        request = json!({"tool": tool, "args": {"_truncated": true, "bytes": request_json.len()}});
        request_json = request.to_string();
    }
    let (stdout, stderr, timings) = match capture {
        Some(cap) => {
            let c = cap.lock().unwrap_or_else(|e| e.into_inner());
            (redactor.text(c.stdout()), redactor.text(c.stderr()), c.timings())
        }
        None => (String::new(), String::new(), json!({"queue_ms": 0})),
    };
    let error_json = error.map(|mut e| {
        for key in ["message", "source_line"] {
            if let Some(Value::String(text)) = e.get(key) {
                e[key] = Value::String(redactor.text(text));
            }
        }
        e.to_string()
    });
    crate::db::NewCallTrace {
        request_json,
        stdout_tail: tail_bytes(&stdout, TAIL_BYTES).to_string(),
        stderr_tail: tail_bytes(&stderr, TAIL_BYTES).to_string(),
        timings_json: timings.to_string(),
        error_json,
    }
}

/// PRD-mcphost-sandbox-timeout-clamp-visible R6: the limits the call ran
/// under ride the untyped `timings_json` blob as `limits`.
pub fn attach_limits(trace: &mut crate::db::NewCallTrace, limits: Option<Value>) {
    let Some(limits) = limits else { return };
    if let Ok(mut timings) = serde_json::from_str::<Value>(&trace.timings_json)
        && let Some(map) = timings.as_object_mut()
    {
        map.insert("limits".to_string(), limits);
        trace.timings_json = timings.to_string();
    }
}

/// Resolves `{{ secret.NAME }}` placeholders in a replay's arguments from the
/// tenant's own secrets, in place. Returns the key of the first value that
/// cannot be restored: one still masked as `***`, or one naming a secret the
/// tenant no longer has.
pub fn unresolved_secret_key(args: &mut Value, secrets: &HashMap<String, String>) -> Option<String> {
    fn walk(v: &mut Value, key: &str, secrets: &HashMap<String, String>) -> Option<String> {
        match v {
            Value::Object(map) => map.iter_mut().find_map(|(k, v)| walk(v, k, secrets)),
            Value::Array(items) => items.iter_mut().find_map(|i| walk(i, key, secrets)),
            Value::String(s) => {
                for (name, value) in secrets {
                    *s = s.replace(&format!("{{{{ secret.{name} }}}}"), value);
                }
                (s == "***" || s.contains("{{ secret.") || s.contains(crate::logsink::REDACTION)).then(|| key.to_string())
            }
            _ => None,
        }
    }
    walk(args, "args", secrets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_last_bytes_on_a_char_boundary() {
        let s = format!("{}{}", "a".repeat(10), "é".repeat(3));
        let t = tail_bytes(&s, 5);
        assert!(t.len() <= 5 && s.ends_with(t));
        assert_eq!(tail_bytes("short", 100), "short");
    }

    #[test]
    fn redactor_masks_keys_and_secret_values_and_scrubs_text() {
        let mut secrets = HashMap::new();
        secrets.insert("S".to_string(), "hunter2-value".to_string());
        let mut r = Redactor::new(&secrets);
        let out = r.value(&json!({"api_key": "sk-live-1", "q": "hunter2-value", "n": 3}));
        assert_eq!(out, json!({"api_key": "***", "q": "{{ secret.S }}", "n": 3}));
        assert_eq!(r.text("saw sk-live-1 and hunter2-value"), "saw *** and {{ secret.S }}");
    }

    fn n(a: &str, b: &str) -> (String, String) {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn a_raw_needle_longer_than_a_replacement_prefix_is_still_redacted() {
        // A tagged value that starts with the marker, and a secret that
        // starts with `***`, must not survive as a "replacement already there".
        let tagged = [n("[redacted:pii]alice@example.com", "[redacted:pii]"), n("pii", "[redacted:pii]")];
        assert_eq!(scrub(&tagged, "x [redacted:pii]alice@example.com y"), "x [redacted:pii] y");
        let secret = [n("***abc", "***")];
        assert_eq!(scrub(&secret, "pw=***abc!"), "pw=***!");
        let templ = [n("{{ secret.x }}tail", "{{ secret.x }}")];
        assert_eq!(scrub(&templ, "{{ secret.x }}tail"), "{{ secret.x }}");
    }

    #[test]
    fn scrub_is_stable_under_a_second_pass_and_never_rematches_inside_a_replacement() {
        let needles = [n("alice@example.com", "[redacted:pii]"), n("pii", "[redacted:pii]")];
        let once = scrub(&needles, "mail alice@example.com, pii");
        assert_eq!(once, "mail [redacted:pii], [redacted:pii]");
        assert_eq!(scrub(&needles, &once), once);
        let secret = [n("***abc", "***")];
        let once = scrub(&secret, "***abc");
        assert_eq!(scrub(&secret, &once), once);
    }

    #[test]
    fn a_needle_starting_inside_a_replacement_and_running_past_it_is_redacted() {
        // Sol PIIR-R3-001: the secret `*abc` learned under a password key,
        // then seen right after a `***` an earlier pass left behind.
        let mut r = Redactor::new(&HashMap::new());
        assert_eq!(r.value(&json!({"password": "*abc"})), json!({"password": "***"}));
        let out = r.text("pw=***abc!");
        assert!(!out.contains("*abc"), "{out}");
        assert_eq!(out, "pw=***!");
    }

    #[test]
    fn a_tagged_value_starting_inside_the_pii_marker_is_redacted() {
        // Sol PIIR-R3-001: `pii]alice@example.com` starts inside `[redacted:pii]`.
        let tagged = [n("pii]alice@example.com", "[redacted:pii]")];
        let out = scrub(&tagged, "to [redacted:pii]alice@example.com.");
        assert!(!out.contains("alice"), "{out}");
        assert_eq!(out, "to [redacted:pii].");
    }

    #[test]
    fn partially_overlapping_needles_leave_no_tail() {
        let two = [n("abcd", "<1>"), n("cdef", "<2>")];
        assert_eq!(scrub(&two, "x abcdef y"), "x <1> y", "one span, equal lengths keep the first needle");
        // Claude R3-001: the earlier, shorter needle must not leave the longer one's tail.
        let two = [n("abc", "<short>"), n("bcde", "<long>")];
        assert_eq!(scrub(&two, "abcde!"), "<long>!");
        // Overlapping occurrences of one needle are one span too.
        assert_eq!(scrub(&[n("aXa", "R")], "aXaXa"), "R");
    }

    #[test]
    fn a_needle_inside_a_marker_is_not_rematched_and_markers_are_copied() {
        let needles = [n("pii", "[redacted:pii]"), n("secret", "{{ secret.x }}")];
        let s = "[redacted:pii] and {{ secret.x }} stay; pii goes";
        assert_eq!(scrub(&needles, s), "[redacted:pii] and {{ secret.x }} stay; [redacted:pii] goes");
    }

    #[test]
    fn scrub_handles_non_ascii_text_and_needles() {
        let needles = [n("*ü12", "***"), n("café-ü", "[redacted:pii]")];
        let out = scrub(&needles, "é ***ü12 — café-ü café-üé");
        assert_eq!(out, "é *** — [redacted:pii] [redacted:pii]é");
        assert_eq!(scrub(&needles, &out), out);
        assert_eq!(scrub(&[n("ééé", "R")], "éééé"), "R");
    }

    #[test]
    fn every_case_is_stable_under_a_second_pass() {
        let cases: [(&[(String, String)], &str); 5] = [
            (&[n("*abc", "***")], "***abc"),
            (&[n("pii]alice@example.com", "[redacted:pii]"), n("pii", "[redacted:pii]")], "[redacted:pii]alice@example.com pii"),
            (&[n("[redacted:pii]alice@example.com", "[redacted:pii]")], "[redacted:pii]alice@example.com"),
            (&[n("abcd", "<1>"), n("cdef", "<2>")], "abcdef"),
            (&[n("***abc", "***")], "***abc***abc"),
        ];
        for (needles, s) in cases {
            let once = scrub(needles, s);
            assert_eq!(scrub(needles, &once), once, "{s:?}");
        }
    }

    #[test]
    fn touching_needles_keep_their_own_replacements_in_order() {
        // Sol PIIR-R4-002: adjacent, non-overlapping matches are two spans.
        let mut secrets = HashMap::new();
        secrets.insert("A".to_string(), "abcd".to_string());
        secrets.insert("B".to_string(), "uvwxyz".to_string());
        let r = Redactor::new(&secrets);
        assert_eq!(r.text("abcduvwxyz"), "{{ secret.A }}{{ secret.B }}");
        assert_eq!(r.text("x uvwxyzabcd y"), "x {{ secret.B }}{{ secret.A }} y");
        // Tagged personal-data values side by side are two markers.
        let tagged = [n("alice@example.com", "[redacted:pii]"), n("bob@example.com", "[redacted:pii]")];
        let out = scrub(&tagged, "to alice@example.combob@example.com.");
        assert_eq!(out, "to [redacted:pii][redacted:pii].");
        assert_eq!(scrub(&tagged, &out), out);
        // Mixed: overlapping pair merges, the touching neighbour stays apart.
        let mixed = [n("abcd", "<1>"), n("cdef", "<2>"), n("ghij", "<3>")];
        assert_eq!(scrub(&mixed, "abcdefghij"), "<1><3>");
        // Repeated touching occurrences of one needle are one replacement each.
        assert_eq!(scrub(&[n("***abc", "***")], "***abc***abc"), "******");
    }

    #[test]
    fn a_request_with_two_adjacent_secrets_replays_both() {
        // Sol PIIR-R4-002: the stored request must restore the whole
        // argument, as on main, rather than only the longer secret.
        let mut secrets = HashMap::new();
        secrets.insert("A".to_string(), "abcd".to_string());
        secrets.insert("B".to_string(), "uvwxyz".to_string());
        let mut r = Redactor::new(&secrets);
        let mut stored = r.value(&json!({"q": "abcduvwxyz", "list": ["uvwxyzabcd"]}));
        assert_eq!(
            stored,
            json!({"q": "{{ secret.A }}{{ secret.B }}", "list": ["{{ secret.B }}{{ secret.A }}"]})
        );
        assert_eq!(unresolved_secret_key(&mut stored, &secrets), None);
        assert_eq!(stored, json!({"q": "abcduvwxyz", "list": ["uvwxyzabcd"]}));
    }

    #[test]
    fn redactor_text_longest_value_containing_a_shorter_one_is_fully_covered() {
        let mut secrets = HashMap::new();
        secrets.insert("SHORT".to_string(), "hunter2".to_string());
        secrets.insert("LONG".to_string(), "hunter2-extended".to_string());
        let r = Redactor::new(&secrets);
        assert_eq!(r.text("a hunter2-extended b hunter2 c"), "a {{ secret.LONG }} b {{ secret.SHORT }} c");
    }
}
