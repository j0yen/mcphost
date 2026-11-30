//! PRD-mcphost-pii-tagging-and-log-redaction-v2: the registry of every
//! persisted sink of tool output, and the one redaction every write into a
//! sink passes through.
//!
//! A tool's publisher tags the arguments that carry personal data
//! (`pii: ["email"]` on `host.tool.publish`, or `"x-pii": true` on a schema
//! property). The call's tagged values become a [`PiiSet`] held in a per-call
//! task-local, the way `subkeys::CALL_KEY` carries the key id, so no writer
//! signature changes. Each writer named in [`LogSink::writers`] calls
//! [`LogSink::write_through`] on the text it persists; the drift test
//! `piir_sinks_cover_every_write` scans the source for a write that does not.

use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// What replaces a tagged value in a sink.
pub const REDACTION: &str = "[redacted:pii]";

/// Tagged values shorter than this stay readable (`NY`): the floor is 3, one
/// below the secret redactor's `MIN_NEEDLE`, on purpose.
pub const MIN_PII_NEEDLE: usize = 3;

/// The persisted sinks of tool output. The `Display` names are the sink list
/// a contract or a posture reports; nothing else lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogSink {
    /// `logs.line`, what a kind writes through `CallLog` (`host.tool.logs`).
    ToolLog,
    /// `call_traces`: the request, both output tails and the error.
    CallTrace,
    /// `calls.error_summary`.
    CallErrorSummary,
    /// `runs.error_data_json`, an async run's error data.
    RunError,
    /// `messages`, a message written while a tool call runs.
    Message,
    /// `trigger_receipts.output_excerpt`, the cut of a trigger-fired run's
    /// result or error text.
    TriggerReceipt,
}

impl fmt::Display for LogSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LogSink::ToolLog => "ToolLog",
            LogSink::CallTrace => "CallTrace",
            LogSink::CallErrorSummary => "CallErrorSummary",
            LogSink::RunError => "RunError",
            LogSink::Message => "Message",
            LogSink::TriggerReceipt => "TriggerReceipt",
        })
    }
}

impl LogSink {
    /// Every variant. `piir_ac07` reads the enum's own source and fails when a
    /// variant is missing here.
    pub const ALL: [LogSink; 6] = [
        LogSink::ToolLog,
        LogSink::CallTrace,
        LogSink::CallErrorSummary,
        LogSink::RunError,
        LogSink::Message,
        LogSink::TriggerReceipt,
    ];

    /// The `Display` name of every variant, in declaration order: the list the
    /// generated contract carries.
    pub fn names() -> Vec<String> {
        Self::ALL.iter().map(ToString::to_string).collect()
    }

    /// The functions that write into this sink, as `(file, function)`. The
    /// drift test requires every write into a sink table or column to sit in
    /// one of these or in its allowlist.
    pub fn writers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            LogSink::ToolLog => &[("src/db.rs", "append_log")],
            LogSink::CallTrace => &[("src/db.rs", "insert_call_trace")],
            LogSink::CallErrorSummary => {
                &[("src/db.rs", "record_call_traced"), ("src/db.rs", "record_refused_call")]
            }
            LogSink::RunError => &[("src/db.rs", "finalize_run")],
            LogSink::Message => &[("src/db.rs", "insert_message")],
            LogSink::TriggerReceipt => &[("src/receipts.rs", "insert_trigger_receipt")],
        }
    }

    /// `text` with the current call's tagged values replaced by
    /// [`REDACTION`]; outside a tool call, or for an untagged tool, `text`
    /// unchanged.
    pub fn write_through(self, text: &str) -> String {
        write_through(self, text)
    }

    /// [`Self::write_through`] with an explicit `pii` set, for a writer whose
    /// insert runs on `with_conn`'s blocking thread, where the task-local is
    /// not visible: it reads [`current`] first and passes the set in.
    pub fn write_through_with(self, pii: &PiiSet, text: &str) -> String {
        let _ = self;
        pii.redact(text)
    }

    /// [`Self::write_through_with`] for text that is a serialized JSON
    /// document: redacts at the value level so the stored column still
    /// parses and unrelated fields survive.
    pub fn write_through_json_with(self, pii: &PiiSet, text: &str) -> String {
        let _ = self;
        pii.redact_json(text)
    }

    /// [`Self::write_through_with`] for a lookup key (a message's
    /// `dedupe_key`): a key holding a tagged value is stored as
    /// [`digest_key`] of the raw key, so the same raw key still finds its
    /// row and two different tagged keys never collide on one marker; any
    /// other key is stored as given. A lookup matches either stored form
    /// (the raw key or its digest) whatever the current scope, so a retry
    /// that crosses into or out of a tagged call still finds its row.
    pub fn write_through_key_with(self, pii: &PiiSet, key: &str) -> String {
        let _ = self;
        if pii.redact(key) == key {
            return key.to_string();
        }
        digest_key(key)
    }

    /// [`Self::write_through_json_with`] with the current call's set.
    pub fn write_through_json(self, text: &str) -> String {
        self.write_through_json_with(&current(), text)
    }
}

/// The stored form of a lookup key holding a tagged value: [`REDACTION`]
/// plus the SHA-256 of the raw key.
pub fn digest_key(key: &str) -> String {
    let digest: String = Sha256::digest(key.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("{REDACTION}sha256:{digest}")
}

/// A function that writes into a sink table or column without going through
/// [`LogSink::write_through`], and why that is safe. `piir_sinks_cover_every_write`
/// fails on a write that is in neither [`LogSink::writers`] nor this list.
#[derive(Clone, Copy, Debug)]
pub struct AllowedWriter {
    pub file: &'static str,
    pub function: &'static str,
    pub reason: &'static str,
}

/// Writers outside the sink table, each with its reason.
///
/// A message a person wrote by hand through `host.msg.send` is not here: it
/// goes through [`LogSink::Message`]'s `insert_message`, and a call that is
/// not a tool call carries no tagged values, so it is stored as written.
pub const ALLOWLIST: &[AllowedWriter] = &[
    AllowedWriter {
        file: "src/db.rs",
        function: "insert_contact_request_notice",
        reason: "host-authored notice of a contact request: fixed text and the requester's namespace, no tool output",
    },
    AllowedWriter {
        file: "src/db.rs",
        function: "insert_alert_notice",
        reason: "host-authored operator alert: the alert's severity, title and id, no tool output",
    },
    AllowedWriter {
        file: "src/db.rs",
        function: "insert_host_notice",
        reason: "host-authored notice from the host's own code paths, no tool output",
    },
    AllowedWriter {
        file: "src/db.rs",
        function: "insert_email_notice",
        reason: "host-authored notice that an email was received or refused: addresses and a fixed sentence, no tool output",
    },
    AllowedWriter {
        file: "src/tasks.rs",
        function: "insert_dead_message",
        reason: "host-authored `task.dead` message: the task id and the fixed reason `deadline`, no tool output",
    },
];

/// [`LogSink::write_through`]: the one redaction every sink write passes.
pub fn write_through(sink: LogSink, text: &str) -> String {
    sink.write_through_with(&current(), text)
}

/// Replaces the current call's tagged values in `text`.
pub fn redact_pii(text: &str) -> String {
    current().redact(text)
}

/// A call's tagged argument names and the needles their values expand to.
#[derive(Clone, Debug, Default)]
pub struct PiiSet {
    keys: Vec<String>,
    needles: Vec<(String, String)>,
}

/// Everything but RFC 3986 unreserved characters: the form a URL component
/// carries (`a%40b.io`); [`NON_ALPHANUMERIC`] covers the stricter one (`a%40b%2Eio`).
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

impl PiiSet {
    /// The tagged `names` present in `args`: each name's string leaves of at
    /// least [`MIN_PII_NEEDLE`] characters and number leaves of at least
    /// [`MIN_PII_NEEDLE`] digits (objects and arrays flattened) become
    /// needles, in raw, JSON-escaped and percent-encoded form.
    pub fn from_args(names: &[String], args: &Value) -> Self {
        let mut leaves = Vec::new();
        for name in names {
            if let Some(v) = args.get(name) {
                flatten(v, &mut leaves);
            }
        }
        let mut forms: Vec<String> = Vec::new();
        for leaf in leaves {
            let json_escaped = serde_json::to_string(&leaf).map(|j| j[1..j.len() - 1].to_string()).unwrap_or_default();
            let encoded_component = utf8_percent_encode(&leaf, COMPONENT).to_string();
            let encoded_strict = utf8_percent_encode(&leaf, NON_ALPHANUMERIC).to_string();
            let form_encoded = encoded_component.replace("%20", "+");
            for form in [leaf, json_escaped, encoded_component, encoded_strict, form_encoded] {
                if !form.is_empty() && !forms.contains(&form) {
                    forms.push(form);
                }
            }
        }
        forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
        Self {
            keys: names.to_vec(),
            needles: forms.into_iter().map(|f| (f, REDACTION.to_string())).collect(),
        }
    }

    /// This set plus `other`: keys and needles joined, needles longest first.
    pub fn union(&self, other: &PiiSet) -> PiiSet {
        let mut keys = self.keys.clone();
        for k in &other.keys {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
        let mut needles = self.needles.clone();
        for n in &other.needles {
            if !needles.contains(n) {
                needles.push(n.clone());
            }
        }
        needles.sort_by_key(|(f, _)| std::cmp::Reverse(f.len()));
        PiiSet { keys, needles }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The tagged argument names.
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// `(value form, replacement)`, longest first.
    pub fn needles(&self) -> &[(String, String)] {
        &self.needles
    }

    /// `text` with every tagged value replaced through [`scrub`].
    pub fn redact(&self, text: &str) -> String {
        scrub(&self.needles, text)
    }

    /// [`Self::redact`] for a serialized JSON document. Plain-text
    /// substitution can break the document (a tagged number `123` becomes a
    /// bare marker), so a document that parses is redacted leaf by leaf: a
    /// string leaf and an object key are scrubbed, a number leaf whose text
    /// holds a needle becomes the marker string. A document that already
    /// holds no needle is returned byte for byte; text that does not parse is
    /// redacted as plain text.
    pub fn redact_json(&self, text: &str) -> String {
        if self.needles.is_empty() {
            return text.to_string();
        }
        match serde_json::from_str::<Value>(text) {
            Ok(mut doc) => {
                if self.redact_value(&mut doc) {
                    serde_json::to_string(&doc).unwrap_or_else(|_| self.redact(text))
                } else {
                    text.to_string()
                }
            }
            Err(_) => self.redact(text),
        }
    }

    /// Redacts every leaf of `v` in place; `true` when anything changed.
    pub fn redact_value(&self, v: &mut Value) -> bool {
        match v {
            Value::String(s) => {
                let r = self.redact(s);
                let changed = r != *s;
                if changed {
                    *s = r;
                }
                changed
            }
            Value::Number(n) => {
                let text = n.to_string();
                let r = self.redact(&text);
                if r != text {
                    *v = Value::String(r);
                    true
                } else {
                    false
                }
            }
            Value::Array(items) => items.iter_mut().fold(false, |acc, i| self.redact_value(i) | acc),
            Value::Object(map) => {
                let mut changed = false;
                let entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
                for (k, mut val) in entries {
                    changed |= self.redact_value(&mut val);
                    let nk = self.redact(&k);
                    if nk != k {
                        changed = true;
                    }
                    map.insert(nk, val);
                }
                changed
            }
            Value::Bool(_) | Value::Null => false,
        }
    }
}

/// Replaces every `(needle, replacement)` occurrence in `s` (the tagged
/// values of a [`PiiSet`]), working on intervals of the original text rather
/// than on a cursor. Personal data only: the secret redaction
/// ([`crate::calltrace::Redactor`]) keeps its own longest-first replacement,
/// whose placeholders a stored request replays.
///
/// 1. every occurrence of every needle, overlapping ones included;
/// 2. every marker already in `s`: a replacement (`[redacted:pii]`, left by
///    an earlier pass) or a secret placeholder (`{{ secret.NAME }}`, left by
///    the secret redaction that ran first);
/// 3. an occurrence lying wholly inside a marker is dropped, so `pii` inside
///    `[redacted:pii]` or `secret` inside `{{ secret.S }}` is never matched
///    and a second pass is stable;
/// 4. the kept occurrences that overlap (share at least one byte) merge into
///    one span, which also takes in every marker one of them overlaps (a
///    tagged `pii]alice@example.com` starting inside a marker is raw value
///    territory end to end). Each span is replaced once, by the replacement
///    of the longest needle in it, so no tail of a partial overlap survives.
///    Occurrences that merely touch stay separate spans.
///
/// Markers no kept occurrence overlaps are copied unchanged. Every interval
/// edge is a match edge, so slicing stays on char boundaries.
fn scrub(needles: &[(String, String)], s: &str) -> String {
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
    let mut markers: Vec<(usize, usize)> = secret_placeholders(s);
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
                // Overlap only: a span starting where the last one ends is its own.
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

/// The `{{ secret.NAME }}` placeholders in `s` (a name of at least one
/// character with no space or brace), as byte intervals.
fn secret_placeholders(s: &str) -> Vec<(usize, usize)> {
    const OPEN: &str = "{{ secret.";
    const CLOSE: &str = " }}";
    let mut out = Vec::new();
    for (at, _) in s.match_indices(OPEN) {
        let name_start = at + OPEN.len();
        let Some(len) = s[name_start..].find(CLOSE) else { continue };
        let name = &s[name_start..name_start + len];
        if !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c == '{' || c == '}') {
            out.push((at, name_start + len + CLOSE.len()));
        }
    }
    out
}

/// The leaves of `v` long enough to be needles: a string by its characters,
/// a number by its digits (R3: `-12` and `1.2` stay readable).
fn flatten(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) if s.chars().count() >= MIN_PII_NEEDLE => out.push(s.clone()),
        Value::Number(n) => {
            let text = n.to_string();
            if text.chars().filter(char::is_ascii_digit).count() >= MIN_PII_NEEDLE {
                out.push(text);
            }
        }
        Value::Array(items) => items.iter().for_each(|i| flatten(i, out)),
        Value::Object(map) => map.values().for_each(|i| flatten(i, out)),
        Value::String(_) | Value::Bool(_) | Value::Null => {}
    }
}

tokio::task_local! {
    /// The tagged values of the tool call running on this task. Filled by
    /// [`arm`] once the tool row and the arguments are known, read by every
    /// sink writer.
    static ARMED: RefCell<Arc<PiiSet>>;
}

/// Runs `fut` as a tool call's redaction scope. Outside any scope it opens
/// a new one, empty until [`arm`]. Inside one (a published call reached from
/// another call: a nested `host.tool_call`, a shared tool) it runs `fut` in
/// the enclosing scope itself: one call tree, one set. A value tagged
/// anywhere in the tree is personal data for the whole tree for the rest of
/// the call, so the child redacts its parent's values and what the child
/// arms stays armed after it returns, when the parent persists the child's
/// output (its trace, its error summary). The set only grows.
pub async fn scoped<F: Future>(fut: F) -> F::Output {
    if ARMED.try_with(|_| ()).is_ok() {
        fut.await
    } else {
        ARMED.scope(RefCell::new(Arc::default()), fut).await
    }
}

/// Arms the current scope with the tagged values `args` holds under `names`,
/// added to what the scope already holds (a parent's values, a sibling's);
/// a no-op for an untagged tool or outside a [`scoped`] call. Every place
/// a published tool's row is resolved to run inside a call arms it: the
/// call itself, and each composed child (`kinds::compose_dispatch`), whose
/// values thereby join the enclosing call's set.
pub fn arm(names: &[String], args: &Value) {
    if names.is_empty() {
        return;
    }
    let added = PiiSet::from_args(names, args);
    let _ = ARMED.try_with(|cell| {
        let merged = Arc::new(cell.borrow().union(&added));
        *cell.borrow_mut() = merged;
    });
}

/// The current call's tagged values (empty outside a tool call).
pub fn current() -> Arc<PiiSet> {
    ARMED.try_with(|cell| cell.borrow().clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expands_leaves_and_encodings_longest_first() {
        let set = PiiSet::from_args(&["email".to_string()], &json!({"email": "a@b.io", "other": "keep@me.io"}));
        let forms: Vec<&str> = set.needles().iter().map(|(f, _)| f.as_str()).collect();
        assert!(forms.contains(&"a@b.io") && forms.contains(&"a%40b.io") && forms.contains(&"a%40b%2Eio"), "{forms:?}");
        assert!(!forms.iter().any(|f| f.contains("keep")));
        assert!(forms.windows(2).all(|w| w[0].len() >= w[1].len()));
    }

    #[test]
    fn a_tagged_lookup_key_is_stored_as_a_stable_digest() {
        let set = PiiSet::from_args(&["email".to_string()], &json!({"email": "a@b.io"}));
        let k1 = LogSink::Message.write_through_key_with(&set, "order-a@b.io");
        assert!(!k1.contains("a@b.io") && k1.starts_with(REDACTION), "{k1}");
        assert_eq!(LogSink::Message.write_through_key_with(&set, "order-a@b.io"), k1, "same raw key, same stored key");
        let other = PiiSet::from_args(&["email".to_string()], &json!({"email": "c@d.io"}));
        assert_ne!(LogSink::Message.write_through_key_with(&other, "order-c@d.io"), k1, "different values never collide");
        assert_eq!(LogSink::Message.write_through_key_with(&set, "plain-key"), "plain-key");
    }

    #[test]
    fn a_number_needs_three_digits_not_three_characters() {
        let names = ["neg", "dec", "big", "word"].map(String::from);
        let set = PiiSet::from_args(&names, &json!({"neg": -12, "dec": 1.2, "big": 123, "word": "-12"}));
        let forms: Vec<&str> = set.needles().iter().map(|(f, _)| f.as_str()).collect();
        assert!(!forms.contains(&"1.2"), "{forms:?}");
        assert!(forms.contains(&"123"), "{forms:?}");
        // A string argument still counts characters: "-12" is a needle.
        assert!(forms.contains(&"-12"), "{forms:?}");
        let numbers_only = PiiSet::from_args(&names[..3], &json!({"neg": -12, "dec": 1.2, "big": 123}));
        assert_eq!(numbers_only.redact("-12 1.2 123"), "-12 1.2 [redacted:pii]");
    }

    #[test]
    fn redaction_is_stable_under_a_second_pass() {
        let set = PiiSet::from_args(&["v".to_string()], &json!({"v": "pii"}));
        let once = set.redact("a pii b");
        assert_eq!(once, "a [redacted:pii] b");
        assert_eq!(set.redact(&once), once);
    }

    #[tokio::test]
    async fn write_through_redacts_only_inside_an_armed_scope() {
        assert_eq!(LogSink::ToolLog.write_through("x a@b.io"), "x a@b.io");
        scoped(async {
            assert_eq!(LogSink::ToolLog.write_through("x a@b.io"), "x a@b.io");
            arm(&["email".to_string()], &json!({"email": "a@b.io"}));
            assert_eq!(LogSink::ToolLog.write_through("x a@b.io"), "x [redacted:pii]");
        })
        .await;
        assert_eq!(LogSink::ToolLog.write_through("x a@b.io"), "x a@b.io");
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::*;
    use serde_json::json;

    fn set(args: Value) -> PiiSet {
        let names: Vec<String> = args.as_object().expect("object").keys().cloned().collect();
        PiiSet::from_args(&names, &args)
    }

    fn stable(set: &PiiSet, s: &str) -> String {
        let once = set.redact(s);
        assert_eq!(set.redact(&once), once, "second pass over {s:?}");
        once
    }

    #[test]
    fn a_tagged_value_holding_the_whole_marker_is_redacted() {
        let tagged = set(json!({"v": "[redacted:pii]alice@example.com", "w": "pii"}));
        assert_eq!(stable(&tagged, "x [redacted:pii]alice@example.com y"), "x [redacted:pii] y");
    }

    #[test]
    fn a_tagged_value_starting_inside_the_marker_is_redacted() {
        // Sol PIIR-R3-001: `pii]alice@example.com` starts inside `[redacted:pii]`.
        let tagged = set(json!({"v": "pii]alice@example.com"}));
        let out = stable(&tagged, "to [redacted:pii]alice@example.com.");
        assert!(!out.contains("alice"), "{out}");
        assert_eq!(out, "to [redacted:pii].");
    }

    #[test]
    fn overlapping_tagged_values_leave_no_tail() {
        let two = set(json!({"a": "abcdef", "b": "defghi"}));
        assert_eq!(stable(&two, "x abcdefghi y"), "x [redacted:pii] y");
        // The earlier, shorter value must not leave the longer one's tail.
        let two = set(json!({"a": "abc", "b": "bcde"}));
        assert_eq!(stable(&two, "abcde!"), "[redacted:pii]!");
        // Overlapping occurrences of one value are one span.
        assert_eq!(stable(&set(json!({"a": "aXa"})), "aXaXa"), "[redacted:pii]");
        // Values side by side keep a marker each.
        let side = set(json!({"a": "alice@example.com", "b": "bob@example.com"}));
        assert_eq!(stable(&side, "to alice@example.combob@example.com."), "to [redacted:pii][redacted:pii].");
    }

    #[test]
    fn a_tagged_value_inside_a_marker_or_a_secret_placeholder_is_not_rematched() {
        let tagged = set(json!({"a": "pii", "b": "secret"}));
        let s = "[redacted:pii] and {{ secret.x }} stay; pii and secret go";
        assert_eq!(stable(&tagged, s), "[redacted:pii] and {{ secret.x }} stay; [redacted:pii] and [redacted:pii] go");
        // A value running out of a placeholder into raw text is raw text: the span takes both.
        let tagged = set(json!({"a": "x }}tail"}));
        assert_eq!(stable(&tagged, "{{ secret.x }}tail!"), "[redacted:pii]!");
    }

    #[test]
    fn redaction_handles_non_ascii_text_and_values() {
        let tagged = set(json!({"a": "café-ü", "b": "ééé"}));
        assert_eq!(stable(&tagged, "é café-ü café-üé"), "é [redacted:pii] [redacted:pii]é");
        assert_eq!(stable(&tagged, "éééé"), "[redacted:pii]");
    }
}

#[cfg(test)]
mod json_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_redaction_keeps_the_document_valid_and_unrelated_fields() {
        let set = PiiSet::from_args(&["n".to_string()], &json!({"n": 123}));
        let out = set.redact_json(r#"{"received":123,"detail":"keep","list":[123,4567]}"#);
        let v: Value = serde_json::from_str(&out).expect("still parses");
        assert_eq!(v["received"], "[redacted:pii]");
        assert_eq!(v["detail"], "keep");
        assert_eq!(v["list"][1], 4567);
        let untouched = r#"{"a":  1}"#;
        assert_eq!(set.redact_json(untouched), untouched);
    }

    #[tokio::test]
    async fn a_nested_scope_inherits_the_parent_set_and_its_own_tags_flow_up() {
        scoped(async {
            arm(&["email".to_string()], &json!({"email": "parent@b.io"}));
            let inner = scoped(async {
                // An untagged child arms nothing yet still redacts the parent's value.
                arm(&[], &json!({}));
                assert_eq!(redact_pii("saw parent@b.io"), "saw [redacted:pii]");
                // A tagged child adds its own value to the parent's.
                arm(&["phone".to_string()], &json!({"phone": "555-0101"}));
                assert_eq!(redact_pii("parent@b.io 555-0101"), "[redacted:pii] [redacted:pii]");
                current()
            })
            .await;
            assert_eq!(inner.keys(), ["email".to_string(), "phone".to_string()]);
            // Sol PIIR-R5-003: the parent persists the child's output after the
            // child returns, so the child's value stays armed in the parent.
            assert_eq!(current().keys(), ["email".to_string(), "phone".to_string()]);
            assert_eq!(redact_pii("parent@b.io 555-0101"), "[redacted:pii] [redacted:pii]");
        })
        .await;
    }

    #[tokio::test]
    async fn an_untagged_parent_keeps_a_tagged_childs_values_for_the_rest_of_the_call() {
        scoped(async {
            // The parent is untagged; its first child is tagged, its second is not.
            arm(&[], &json!({}));
            scoped(async { arm(&["email".to_string()], &json!({"email": "child@b.io"})) }).await;
            let sibling = scoped(async { redact_pii("sibling saw child@b.io") }).await;
            assert_eq!(sibling, "sibling saw [redacted:pii]");
            // The parent's own error summary, written after both returned.
            assert_eq!(LogSink::CallErrorSummary.write_through("step 1: bad email child@b.io"), "step 1: bad email [redacted:pii]");
            // A composed child resolved in place (no scope of its own) arms the same set.
            arm(&["phone".to_string()], &json!({"phone": "555-0101"}));
            assert_eq!(current().keys(), ["email".to_string(), "phone".to_string()]);
        })
        .await;
        // A new top-level call starts empty again.
        scoped(async { assert!(current().is_empty()) }).await;
    }

    #[tokio::test]
    async fn a_scope_outside_any_parent_starts_empty() {
        scoped(async {
            assert!(current().is_empty());
            assert_eq!(redact_pii("a@b.io"), "a@b.io");
        })
        .await;
    }
}
