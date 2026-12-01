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
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};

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
    /// `tools.observed_outputs_json`, the key names (and their JSON types)
    /// a tool's finished runs returned (Sol PIIR-R11-001): a returned key
    /// can itself be a tagged value (`{args["email"]: true}`).
    ObservedOutputs,
    /// `tools.test_verdict`, the verdict of a tool's last `host.tool.test`:
    /// a kind whose result is the tool's own output (`echo`, `jq`) sets it
    /// to any text the tool returns as `verdict`, a tagged value included.
    TestVerdict,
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
            LogSink::ObservedOutputs => "ObservedOutputs",
            LogSink::TestVerdict => "TestVerdict",
        })
    }
}

impl LogSink {
    /// Every variant. `piir_ac07` reads the enum's own source and fails when a
    /// variant is missing here.
    pub const ALL: [LogSink; 8] = [
        LogSink::ToolLog,
        LogSink::CallTrace,
        LogSink::CallErrorSummary,
        LogSink::RunError,
        LogSink::Message,
        LogSink::TriggerReceipt,
        LogSink::ObservedOutputs,
        LogSink::TestVerdict,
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
            LogSink::ObservedOutputs => &[("src/db.rs", "merge_observed_outputs")],
            LogSink::TestVerdict => &[("src/db.rs", "record_test_verdict")],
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

    /// [`Self::write_through_json_with`] for a stored call request: an
    /// overflowed set keeps its `{tool, args}` shape
    /// ([`PiiSet::redact_request_json`]), so a replay still refuses.
    pub fn write_through_request_with(self, pii: &PiiSet, text: &str) -> String {
        let _ = self;
        pii.redact_request_json(text)
    }

    /// [`Self::write_through_with`] for a lookup key (a message's
    /// `dedupe_key`): a key holding a tagged value is stored as
    /// [`digest_key`] of the raw key ([`StoredKey::Digest`]), so the same raw
    /// key still finds its row and two different tagged keys never collide
    /// on one marker; any other key is stored as given ([`StoredKey::Raw`]).
    /// A lookup matches either stored form (the raw key as a raw key, its
    /// digest as a digest) whatever the current scope, so a retry that
    /// crosses into or out of a tagged call still finds its row. The two
    /// forms are kept apart (Sol R9-001): a raw key that spells a digest is
    /// still a raw key, never the digest of another.
    pub fn write_through_key_with(self, pii: &PiiSet, key: &str) -> StoredKey {
        let _ = self;
        if pii.redact(key) == key {
            return StoredKey::Raw(key.to_string());
        }
        StoredKey::Digest(digest_key(key))
    }

    /// [`Self::write_through_with`] for the key names of an observed shape
    /// (`"<key>"` and `"<key>.<sub>"`, each mapped to a value the names do
    /// not affect): every name is redacted as stored text, so a tagged value
    /// in a top-level or a nested name becomes [`REDACTION`] and the rest of
    /// the name survives (`nested.[redacted:pii]`). Names that redact to the
    /// same text are one entry, holding the value of the greatest raw name
    /// among them (the map's order), so the result is deterministic and
    /// never has more entries than `names`. An untagged set returns `names`
    /// as given.
    pub fn write_through_names_with<V>(
        self,
        pii: &PiiSet,
        names: std::collections::BTreeMap<String, V>,
    ) -> std::collections::BTreeMap<String, V> {
        let _ = self;
        if pii.is_empty() {
            return names;
        }
        names.into_iter().map(|(k, v)| (pii.redact(&k), v)).collect()
    }

    /// [`Self::write_through_with`] for a stored test verdict: the host's own
    /// verdict words ([`HOST_VERDICTS`]) are stored as they are, since their
    /// text is the host's and a tagged value inside one (`will` in
    /// `will_fail`) must not change what the catalog ranks by; any other
    /// verdict is text a tool returned and is redacted like any other sink
    /// text. An untagged set returns `verdict` as given.
    pub fn write_through_verdict_with(self, pii: &PiiSet, verdict: &str) -> String {
        if HOST_VERDICTS.contains(&verdict) {
            return verdict.to_string();
        }
        self.write_through_with(pii, verdict)
    }

    /// [`Self::write_through_json_with`] with the current call's set.
    pub fn write_through_json(self, text: &str) -> String {
        self.write_through_json_with(&current(), text)
    }
}

/// The verdicts the host itself gives a dry run (`handler::tool_test`'s
/// default `pass`, `chain`'s and the python kind's own): fixed text that
/// [`LogSink::write_through_verdict_with`] stores unredacted.
pub const HOST_VERDICTS: [&str; 3] = ["pass", "will_fail", "unverifiable"];

/// How [`LogSink::write_through_key_with`] stores a lookup key: as given, or
/// as its digest. The two are stored apart (`messages.dedupe_key` and
/// `messages.dedupe_key_digest`), so neither form is read as the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredKey {
    Raw(String),
    Digest(String),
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

/// The most distinct tagged leaves one call's set holds (Claude R6-001): a
/// tagged array or object argument can carry a 1 MiB request's worth of
/// values, and every sink write scans every needle. Past this, or past
/// [`MAX_PII_NEEDLE_BYTES`], the set is overflowed and fails closed.
pub const MAX_PII_LEAVES: usize = 4096;

/// The most bytes the needle forms of one call's set hold, all forms
/// counted (see [`MAX_PII_LEAVES`]).
pub const MAX_PII_NEEDLE_BYTES: usize = 1 << 20;

/// The forms one leaf expands to: raw, JSON-escaped, two percent encodings
/// and the form encoding. A set over more than `MAX_PII_LEAVES * FORMS`
/// needles is overflowed.
const FORMS: usize = 5;

/// How many passes [`PiiSet::redact`] runs before it gives up on a stable
/// result and fails closed. A pass changes the text only by replacing raw
/// text, or touching markers, with one marker; a second pass is needed only
/// when a replacement creates a new match across its own edge.
const MAX_REDACT_PASSES: usize = 8;

/// A call's tagged argument names and the needles their values expand to.
///
/// An overflowed set (more than [`MAX_PII_LEAVES`] distinct leaves or
/// [`MAX_PII_NEEDLE_BYTES`] of needles) keeps its keys but no needles: every
/// non-empty text it redacts becomes [`REDACTION`] whole, because a value
/// past the cap was never collected and could be anywhere. The call itself
/// runs and its caller's result is unchanged, as for any tagged call.
#[derive(Clone, Debug, Default)]
pub struct PiiSet {
    /// The tagged argument names, in declaration order, each once.
    keys: Vec<String>,
    /// `keys` again, for membership (Sol R9-002 / Claude R9-001): a lookup
    /// per object key of a request, and every merge, is one hash probe
    /// rather than a walk over every name.
    key_set: HashSet<String>,
    needles: Vec<(String, String)>,
    /// The needle forms of `needles`, for de-duplication.
    forms: HashSet<String>,
    /// The bytes of every form in `needles`.
    bytes: usize,
    overflow: bool,
    /// The matcher over `needles`, built on the first [`Self::redact`] and
    /// dropped whenever `needles` changes ([`Self::settle`]).
    matcher: OnceLock<Arc<Matcher>>,
}

/// Everything but RFC 3986 unreserved characters: the form a URL component
/// carries (`a%40b.io`); [`NON_ALPHANUMERIC`] covers the stricter one (`a%40b%2Eio`).
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

impl PiiSet {
    /// The tagged `names` present in `args`: each name's string leaves of at
    /// least [`MIN_PII_NEEDLE`] characters and number leaves of at least
    /// [`MIN_PII_NEEDLE`] digits (objects and arrays flattened) become
    /// needles, in raw, JSON-escaped and percent-encoded form.
    ///
    /// More than [`MAX_PII_LEAVES`] distinct leaves, or more than
    /// [`MAX_PII_NEEDLE_BYTES`] of needles, gives an overflowed set (see
    /// [`PiiSet`]); the walk stops at the cap, so its cost is bounded by
    /// the caps, not by the argument.
    pub fn from_args(names: &[String], args: &Value) -> Self {
        let mut leaves = Leaves::default();
        for name in names {
            if let Some(v) = args.get(name) {
                flatten(v, &mut leaves);
            }
        }
        let mut set = PiiSet { overflow: leaves.overflow, ..Default::default() };
        for name in names {
            set.push_key(name);
        }
        for leaf in leaves.list {
            if set.overflow {
                break;
            }
            let json_escaped = serde_json::to_string(&leaf).map(|j| j[1..j.len() - 1].to_string()).unwrap_or_default();
            let encoded_component = utf8_percent_encode(&leaf, COMPONENT).to_string();
            let encoded_strict = utf8_percent_encode(&leaf, NON_ALPHANUMERIC).to_string();
            let form_encoded = encoded_component.replace("%20", "+");
            for form in [leaf, json_escaped, encoded_component, encoded_strict, form_encoded] {
                set.push_form(form);
            }
        }
        set.settle(true);
        set
    }

    /// Adds one argument name unless already held.
    fn push_key(&mut self, name: &str) {
        if !self.has_key(name) {
            self.key_set.insert(name.to_string());
            self.keys.push(name.to_string());
        }
    }

    /// `true` when `name` is a tagged argument name: one hash probe.
    pub fn has_key(&self, name: &str) -> bool {
        #[cfg(test)]
        tally(1);
        self.key_set.contains(name)
    }

    /// Adds one needle form unless it is empty or already held.
    fn push_form(&mut self, form: String) {
        if form.is_empty() || self.forms.contains(&form) {
            return;
        }
        self.bytes += form.len();
        self.forms.insert(form.clone());
        self.needles.push((form, REDACTION.to_string()));
        if self.bytes > MAX_PII_NEEDLE_BYTES || self.needles.len() > MAX_PII_LEAVES * FORMS {
            self.overflow = true;
        }
    }

    /// Sorts the needles longest first when `changed`; an overflowed set
    /// drops them (it redacts every text whole).
    fn settle(&mut self, changed: bool) {
        if self.overflow {
            self.needles = Vec::new();
            self.forms = HashSet::new();
            self.bytes = 0;
            self.matcher = OnceLock::new();
        } else if changed {
            self.needles.sort_by_key(|(f, _)| std::cmp::Reverse(f.len()));
            self.matcher = OnceLock::new();
        }
    }

    /// `true` when `other` adds nothing to this set: no new key, no new
    /// needle, no overflow this set does not already have.
    pub fn covers(&self, other: &PiiSet) -> bool {
        (self.overflow || !other.overflow)
            && other.keys.iter().all(|k| self.has_key(k))
            && (self.overflow || other.needles.iter().all(|(f, _)| self.forms.contains(f)))
    }

    /// This set plus `other`: keys and needles joined, needles longest
    /// first (sorted again only when `other` adds a needle), overflowed when
    /// either is or the joined needles pass the caps.
    pub fn union(&self, other: &PiiSet) -> PiiSet {
        let mut out = self.clone();
        for k in &other.keys {
            out.push_key(k);
        }
        out.overflow |= other.overflow;
        let before = out.needles.len();
        for (form, _) in &other.needles {
            if out.overflow {
                break;
            }
            out.push_form(form.clone());
        }
        let changed = out.needles.len() != before;
        out.settle(changed);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// `true` when the set passed [`MAX_PII_LEAVES`] or
    /// [`MAX_PII_NEEDLE_BYTES`] and redacts every text whole.
    pub fn is_overflowed(&self) -> bool {
        self.overflow
    }

    /// The tagged argument names.
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// `(value form, replacement)`, longest first.
    pub fn needles(&self) -> &[(String, String)] {
        &self.needles
    }

    /// `text` with every tagged value replaced through [`scrub`], repeated
    /// until a pass changes nothing, so `redact(redact(t)) == redact(t)`
    /// (Sol PIIR-R6-003: a replacement can create a match across its own
    /// edge, `abc` + `pii]x` over `abcx`). A text still changing after
    /// [`MAX_REDACT_PASSES`] becomes [`REDACTION`] whole. An overflowed set
    /// returns [`REDACTION`] for any non-empty text.
    pub fn redact(&self, text: &str) -> String {
        if self.overflow {
            return if text.is_empty() { String::new() } else { REDACTION.to_string() };
        }
        if self.needles.is_empty() || text.is_empty() {
            return text.to_string();
        }
        let matcher = self.matcher.get_or_init(|| Arc::new(Matcher::new(&self.needles)));
        let mut work = ScrubWork::default();
        let mut cur = std::borrow::Cow::Borrowed(text);
        let mut stable = None;
        for _ in 0..MAX_REDACT_PASSES {
            let next = scrub(matcher, &self.needles, &cur, &mut work);
            if next == *cur {
                stable = Some(next);
                break;
            }
            cur = std::borrow::Cow::Owned(next);
        }
        #[cfg(test)]
        tally(work.total());
        stable.unwrap_or_else(|| REDACTION.to_string())
    }

    /// [`Self::redact`] for a serialized JSON document. Plain-text
    /// substitution can break the document (a tagged number `123` becomes a
    /// bare marker), so a document that parses is redacted leaf by leaf: a
    /// string leaf and an object key are scrubbed, a number leaf whose text
    /// holds a needle becomes the marker string. A document that already
    /// holds no needle is returned byte for byte; text that does not parse is
    /// redacted as plain text. An overflowed set stores the document as the
    /// JSON string `"[redacted:pii]"`, which still parses.
    pub fn redact_json(&self, text: &str) -> String {
        if self.overflow && !text.is_empty() {
            return Value::String(REDACTION.to_string()).to_string();
        }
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

    /// [`Self::redact_json`] for a stored call request, `{"tool", "args"}`
    /// (Sol/Claude R7-002). An overflowed set keeps the request's shape: the
    /// tool name and every top-level argument name, each value masked as
    /// `***` (the tagged-argument mask of [`crate::calltrace::Redactor`]); a
    /// truncated request keeps its `_truncated` stub, which holds no value.
    /// A replay of it then still refuses with `replay_needs_secret` naming an
    /// argument, instead of running the tool on its defaults. Anything else
    /// is [`Self::redact_json`], except that a set that is not overflowed
    /// leaves the request's own `tool` and `args` keys as they are (Claude
    /// R8-002): they are the trace's fixed syntax, not tool data, and a
    /// tagged value inside one (`rgs`) would store a request without its
    /// arguments, which `host.call_trace`'s output schema rejects and which a
    /// replay can only refuse. Every value and every other key is redacted.
    ///
    /// Documented residual (Claude R8-003): the kept argument NAMES are
    /// stored verbatim, so a tagged value used as a top-level argument name
    /// survives here (a set that is not overflowed redacts such a key). It
    /// takes a tool admitting arbitrary argument names and an overflowed set
    /// whose own request stayed under the trace's request cut (a child's
    /// values overflowing the scope). Storing `{"_redacted": true}` instead
    /// would end replay with full `replay.args` for every overflowed call,
    /// which the published `pii` description promises.
    pub fn redact_request_json(&self, text: &str) -> String {
        if !self.overflow {
            if self.needles.is_empty() {
                return text.to_string();
            }
            let Ok(Value::Object(mut doc)) = serde_json::from_str::<Value>(text) else {
                return self.redact_json(text);
            };
            return if self.redact_entries(&mut doc, &["tool", "args"]) {
                serde_json::to_string(&doc).unwrap_or_else(|_| self.redact(text))
            } else {
                text.to_string()
            };
        }
        let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(text) else {
            return self.redact_json(text);
        };
        let (Some(Value::String(tool)), Some(Value::Object(args))) = (doc.get("tool"), doc.get("args")) else {
            return self.redact_json(text);
        };
        let args: serde_json::Map<String, Value> = if args.get("_truncated") == Some(&Value::Bool(true)) {
            args.iter()
                .filter(|(k, v)| k.as_str() == "_truncated" || (k.as_str() == "bytes" && v.is_number()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        } else {
            args.keys().map(|k| (k.clone(), Value::String("***".to_string()))).collect()
        };
        serde_json::json!({"tool": tool, "args": args}).to_string()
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
            Value::Object(map) => self.redact_entries(map, &[]),
            Value::Bool(_) | Value::Null => false,
        }
    }

    /// Redacts every value of `map` and every key but those in `kept`;
    /// `true` when anything changed.
    fn redact_entries(&self, map: &mut serde_json::Map<String, Value>, kept: &[&str]) -> bool {
        let mut changed = false;
        let entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
        for (k, mut val) in entries {
            changed |= self.redact_value(&mut val);
            let nk = if kept.contains(&k.as_str()) { k.clone() } else { self.redact(&k) };
            if nk != k {
                changed = true;
            }
            map.insert(nk, val);
        }
        changed
    }
}

/// A multi-pattern matcher (Aho-Corasick over bytes) for a set's needle
/// forms (Sol/Claude R7-001). One pass over a text reports, at each end
/// position, only the longest needle ending there, so [`scrub`]'s work and
/// memory grow with the text and the needles, never with the number of
/// overlapping occurrences (`a` x 3..=1002 over 400k `a` is 4e8 of those).
/// A shorter needle ending at the same position lies inside the longest one,
/// so dropping it changes no span (see [`scrub`]). Built once per set; its
/// states are bounded by [`MAX_PII_NEEDLE_BYTES`].
struct Matcher {
    /// State `s`'s children are `edges[child_start[s]..child_start[s + 1]]`,
    /// sorted by byte.
    child_start: Vec<u32>,
    edges: Vec<(u8, u32)>,
    /// The state of the longest proper suffix of a state's path.
    fail: Vec<u32>,
    /// 1 + the index of the longest needle that is a suffix of a state's
    /// path (its own needle when it ends one); 0 for none.
    longest: Vec<u32>,
    /// The needles' distinct non-empty replacements, found once here (Sol/
    /// Claude R8-001): [`scrub`] looks for each in its text, and walking
    /// every needle per text made each text cost the needle count. A
    /// [`PiiSet`]'s needles all share [`REDACTION`].
    replacements: Vec<String>,
}

impl fmt::Debug for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Matcher").field("states", &self.fail.len()).finish()
    }
}

impl Matcher {
    fn new(needles: &[(String, String)]) -> Self {
        // The trie, built from the needles in byte order: a new state's
        // parent is on the previous needle's path, and each parent's
        // children arrive in increasing byte order, so the edges need no
        // per-state map. Ties keep the earlier index, as the span rank does.
        let mut order: Vec<usize> = (0..needles.len()).filter(|&i| !needles[i].0.is_empty()).collect();
        order.sort_unstable_by(|&a, &b| needles[a].0.as_bytes().cmp(needles[b].0.as_bytes()).then(a.cmp(&b)));
        let mut created: Vec<(u32, u8)> = Vec::new();
        let mut own: Vec<u32> = vec![0];
        let mut path: Vec<u32> = vec![0];
        let mut prev: &[u8] = &[];
        for idx in order {
            let needle = needles[idx].0.as_bytes();
            let common = needle.iter().zip(prev).take_while(|(x, y)| x == y).count();
            path.truncate(common + 1);
            for &b in &needle[common..] {
                let parent = path[path.len() - 1];
                path.push(own.len() as u32);
                created.push((parent, b));
                own.push(0);
            }
            let state = path[path.len() - 1] as usize;
            if own[state] == 0 {
                own[state] = idx as u32 + 1;
            }
            prev = needle;
        }
        // State `n + 1` is the child `created[n]`; lay the edges out by parent.
        let mut child_start = vec![0u32; own.len() + 1];
        for &(parent, _) in &created {
            child_start[parent as usize + 1] += 1;
        }
        let mut sum = 0;
        for start in child_start.iter_mut() {
            sum += *start;
            *start = sum;
        }
        let mut cursor = child_start.clone();
        let mut edges = vec![(0u8, 0u32); created.len()];
        for (n, &(parent, b)) in created.iter().enumerate() {
            let slot = &mut cursor[parent as usize];
            edges[*slot as usize] = (b, n as u32 + 1);
            *slot += 1;
        }
        drop((created, cursor));
        let mut seen = HashSet::new();
        let replacements =
            needles.iter().filter(|(_, r)| !r.is_empty() && seen.insert(r.as_str())).map(|(_, r)| r.clone()).collect();
        let mut m = Matcher { child_start, edges, fail: vec![0; own.len()], longest: own, replacements };
        // Breadth first, so a state's failure (shallower) is final before it.
        let mut queue: VecDeque<u32> = m.children(0).iter().map(|&(_, c)| c).collect();
        // The build's own work, for the bound tests: one per needle byte laid
        // into the trie plus the failure links' moves.
        let mut work: usize = needles.iter().map(|(n, _)| n.len()).sum();
        while let Some(u) = queue.pop_front() {
            let u = u as usize;
            if m.longest[u] == 0 {
                m.longest[u] = m.longest[m.fail[u] as usize];
            }
            for i in m.child_start[u] as usize..m.child_start[u + 1] as usize {
                let (b, v) = m.edges[i];
                let fail = m.step(m.fail[u] as usize, b, &mut work);
                m.fail[v as usize] = fail as u32;
                queue.push_back(v);
            }
        }
        #[cfg(test)]
        tally(work);
        m
    }

    fn children(&self, s: usize) -> &[(u8, u32)] {
        &self.edges[self.child_start[s] as usize..self.child_start[s + 1] as usize]
    }

    /// The state after reading `b` in state `s`, following failures; each
    /// move counts one in `work` (a scan makes at most two per byte).
    fn step(&self, mut s: usize, b: u8, work: &mut usize) -> usize {
        loop {
            *work += 1;
            let kids = self.children(s);
            if let Ok(k) = kids.binary_search_by_key(&b, |&(c, _)| c) {
                return kids[k].1 as usize;
            }
            if s == 0 {
                return 0;
            }
            s = self.fail[s] as usize;
        }
    }

    /// Calls `each(end, needle index)` at every byte position of `s` where a
    /// needle ends, with the longest needle ending there.
    fn longest_ends(&self, s: &[u8], work: &mut usize, mut each: impl FnMut(usize, usize)) {
        let mut state = 0;
        for (i, &b) in s.iter().enumerate() {
            state = self.step(state, b, work);
            if let Some(idx) = self.longest[state].checked_sub(1) {
                each(i + 1, idx as usize);
            }
        }
    }
}

/// What one [`scrub`] did, for the bound tests: calls, automaton moves,
/// needle ends reported (at most one per byte), marker discovery (one per
/// replacement looked for plus the bytes each marker scan reads), and the
/// most spans held at once.
#[derive(Debug, Default)]
struct ScrubWork {
    calls: usize,
    steps: usize,
    ends: usize,
    markers: usize,
    held: usize,
}

impl ScrubWork {
    /// Everything counted but `held` (a peak, not work).
    #[cfg(test)]
    fn total(&self) -> usize {
        self.calls + self.steps + self.ends + self.markers
    }
}

#[cfg(test)]
thread_local! {
    /// The work of every [`PiiSet::redact`] and [`Matcher::new`] on this
    /// thread, so a bound test can measure a whole path (a trace build, a
    /// JSON column) rather than one [`scrub`].
    static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn tally(work: usize) {
    WORK.with(|w| w.set(w.get() + work));
}

/// What a kept occurrence absorbs or is dropped inside (see [`scrub`] steps
/// 1 and 3).
struct Marked {
    /// Whole replacements and whole placeholders.
    markers: Vec<(usize, usize)>,
    /// Whole replacements and placeholder syntax only, sorted.
    spared: Vec<(usize, usize)>,
    /// `reach[k]`: the furthest end of `spared[..=k]`, so "some spared
    /// interval starting at or before `start` ends at or after `end`" is one
    /// binary search.
    reach: Vec<usize>,
}

impl Marked {
    /// The markers already in `s`: one placeholder scan and one scan per
    /// distinct replacement of `matcher` (one for a [`PiiSet`]), each
    /// counted in `work` with the bytes it reads.
    fn find(matcher: &Matcher, s: &str, work: &mut usize) -> Self {
        let mut markers: Vec<(usize, usize)> = secret_placeholders(s);
        *work += s.len();
        let mut spared: Vec<(usize, usize)> = markers
            .iter()
            .flat_map(|&(start, end)| [(start, start + PLACEHOLDER_OPEN.len()), (end - PLACEHOLDER_CLOSE.len(), end)])
            .collect();
        for replacement in &matcher.replacements {
            *work += 1 + s.len();
            let found: Vec<(usize, usize)> =
                s.match_indices(replacement.as_str()).map(|(at, m)| (at, at + m.len())).collect();
            markers.extend(&found);
            spared.extend(found);
        }
        markers.sort_unstable();
        spared.sort_unstable();
        let reach: Vec<usize> = spared
            .iter()
            .scan(0, |far, &(_, end)| {
                *far = (*far).max(end);
                Some(*far)
            })
            .collect();
        Marked { markers, spared, reach }
    }
}

/// Replaces every `(needle, replacement)` occurrence in `s` (the tagged
/// values of a [`PiiSet`], `matcher` built over the same needles), working
/// on intervals of the original text rather than on a cursor. Personal data
/// only: the secret redaction ([`crate::calltrace::Redactor`]) keeps its own
/// longest-first replacement, whose placeholders a stored request replays.
///
/// 1. every marker already in `s`: a replacement (`[redacted:pii]`, left by
///    an earlier pass) or a secret placeholder (`{{ secret.NAME }}`, left by
///    the secret redaction that ran first). Found at the first needle end
///    ([`Marked::find`]), so a text no needle occurs in costs one automaton
///    pass and nothing per needle (Sol/Claude R8-001: the trace redacts every
///    string leaf of a call's arguments, a 1 MiB request can hold 200k of
///    them, and a set can hold 20k needles);
/// 2. every occurrence of every needle, overlapping ones included, as the
///    longest occurrence ending at each position (every other occurrence lies
///    inside one of those, so it adds no span and never wins one);
/// 3. an occurrence lying wholly inside a replacement, or wholly inside a
///    placeholder's fixed syntax (`{{ secret.` or ` }}`), is dropped, so
///    `pii` inside `[redacted:pii]` or `secret` inside `{{ secret.S }}` is
///    never matched (a shorter occurrence inside a dropped one is dropped
///    with it). A placeholder's NAME is never spared (Sol PIIR-R6-002):
///    tool output can print `{{ secret.a@b.io }}` itself, and only the fixed
///    syntax is provably not tool data, so an occurrence in the name is kept
///    and takes the whole placeholder with it (step 4);
/// 4. the kept occurrences that overlap (share at least one byte) merge into
///    one span as they are found, which also takes in every marker one of
///    them overlaps (a tagged `pii]alice@example.com` starting inside a
///    marker is raw value territory end to end). Each span is replaced once,
///    by the replacement of the longest needle in it, so no tail of a partial
///    overlap survives. Occurrences that merely touch stay separate spans.
///
/// Markers no kept occurrence overlaps are copied unchanged. Every interval
/// edge is a match edge, so slicing stays on char boundaries. Work is one
/// pass of at most two automaton moves per byte plus, once a needle occurs,
/// one scan per marker kind; memory the markers and the merged spans (Sol/
/// Claude R7-001: never one entry per occurrence). Nothing here walks the
/// needles: their distinct replacements are the matcher's.
fn scrub(matcher: &Matcher, needles: &[(String, String)], s: &str, work: &mut ScrubWork) -> String {
    work.calls += 1;
    if needles.is_empty() || s.is_empty() {
        return s.to_string();
    }
    let mut marked: Option<Marked> = None;
    let mut marker_work = 0;

    // The longer needle wins a span; equal lengths keep the earlier one.
    let rank = |idx: usize| (needles[idx].0.len(), std::cmp::Reverse(idx));
    let pick = |a: Option<usize>, b: Option<usize>| match (a, b) {
        (Some(x), Some(y)) => Some(if rank(y) > rank(x) { y } else { x }),
        (x, None) => x,
        (None, y) => y,
    };
    // Ends arrive in increasing order, so the spans overlapping a new
    // occurrence are the last ones held (spans are disjoint, sorted).
    let mut spans: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let (mut ends, mut held) = (0, 0);
    matcher.longest_ends(s.as_bytes(), &mut work.steps, |end, idx| {
        ends += 1;
        let Marked { spared, reach, .. } = marked.get_or_insert_with(|| Marked::find(matcher, s, &mut marker_work));
        let start = end - needles[idx].0.len();
        let k = spared.partition_point(|&(m, _)| m <= start);
        if k > 0 && reach[k - 1] >= end {
            return;
        }
        let mut span = (start, end, Some(idx));
        // Overlap only: a span ending where this one starts is its own.
        while let Some(&(last_start, last_end, last_best)) = spans.last()
            && start < last_end
        {
            spans.pop();
            span.0 = span.0.min(last_start);
            span.2 = pick(last_best, span.2);
        }
        spans.push(span);
        held = held.max(spans.len());
    });
    work.ends += ends;
    work.markers += marker_work;
    work.held = work.held.max(held);
    // No span means no needle was kept; with one, `marked` was found at its end.
    let Some(Marked { markers, .. }) = marked.filter(|_| !spans.is_empty()) else {
        return s.to_string();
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

/// The fixed syntax around a secret placeholder's name.
const PLACEHOLDER_OPEN: &str = "{{ secret.";
const PLACEHOLDER_CLOSE: &str = " }}";

/// The `{{ secret.NAME }}` placeholders in `s` (a name of at least one
/// character with no space or brace), as byte intervals.
fn secret_placeholders(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    // The first close found so far: every later opening before it closes
    // there too, so a text of openings is one scan for the close, not one
    // per opening (R7-001: bounded work per text). No close after one
    // opening means none after any later one.
    let mut close_at: Option<usize> = None;
    for (at, _) in s.match_indices(PLACEHOLDER_OPEN) {
        let name_start = at + PLACEHOLDER_OPEN.len();
        let close = match close_at {
            Some(c) if c >= name_start => c,
            _ => match s[name_start..].find(PLACEHOLDER_CLOSE) {
                Some(off) => *close_at.insert(name_start + off),
                None => break,
            },
        };
        let name = &s[name_start..close];
        if !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c == '{' || c == '}') {
            out.push((at, close + PLACEHOLDER_CLOSE.len()));
        }
    }
    out
}

/// The distinct leaves [`flatten`] collected, in first-seen order, and
/// whether there were more than [`MAX_PII_LEAVES`] of them.
#[derive(Default)]
struct Leaves {
    seen: HashSet<String>,
    list: Vec<String>,
    overflow: bool,
}

impl Leaves {
    fn push(&mut self, leaf: String) {
        if self.overflow || self.seen.contains(&leaf) {
            return;
        }
        if self.list.len() >= MAX_PII_LEAVES {
            self.overflow = true;
            return;
        }
        self.seen.insert(leaf.clone());
        self.list.push(leaf);
    }
}

/// The leaves of `v` long enough to be needles: a string by its characters,
/// a number by its digits (R3: `-12` and `1.2` stay readable). Stops once
/// `out` overflows.
fn flatten(v: &Value, out: &mut Leaves) {
    if out.overflow {
        return;
    }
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
    let _ = ARMED.try_with(|cell| {
        let added = PiiSet::from_args(names, args);
        // Re-arming what the scope already holds (the same tool armed at
        // execution and again at recording) leaves the set as it is.
        if cell.borrow().covers(&added) {
            return;
        }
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
        let StoredKey::Digest(k1) = LogSink::Message.write_through_key_with(&set, "order-a@b.io") else {
            panic!("a tagged key is stored as a digest");
        };
        assert!(!k1.contains("a@b.io") && k1.starts_with(REDACTION), "{k1}");
        assert_eq!(LogSink::Message.write_through_key_with(&set, "order-a@b.io"), StoredKey::Digest(k1.clone()), "same raw key, same stored key");
        let other = PiiSet::from_args(&["email".to_string()], &json!({"email": "c@d.io"}));
        assert_ne!(LogSink::Message.write_through_key_with(&other, "order-c@d.io"), StoredKey::Digest(k1.clone()), "different values never collide");
        assert_eq!(LogSink::Message.write_through_key_with(&set, "plain-key"), StoredKey::Raw("plain-key".to_string()));
        // Sol R9-001: an untagged key that spells a digest stays a raw key.
        assert_eq!(LogSink::Message.write_through_key_with(&PiiSet::default(), &k1), StoredKey::Raw(k1.clone()));
    }

    /// Sol PIIR-R11-001: an observed shape's names pass the sink; an
    /// untagged set keeps them as given, a tagged one masks the value inside
    /// a top-level and a nested name, and names that mask alike are one
    /// entry, the greatest raw name's.
    #[test]
    fn observed_names_are_redacted_deterministically_and_untagged_ones_kept() {
        use std::collections::BTreeMap;
        let shape: BTreeMap<String, &str> = [
            ("a@b.io", "boolean"),
            ("c@d.io", "string"),
            ("nested", "object"),
            ("nested.a@b.io", "number"),
            ("a%40b.io", "array"),
            ("plain", "string"),
        ]
        .into_iter()
        .map(|(k, t)| (k.to_string(), t))
        .collect();
        let sink = LogSink::ObservedOutputs;
        assert_eq!(sink.write_through_names_with(&PiiSet::default(), shape.clone()), shape, "an untagged run stores its names as given");
        let untouched = PiiSet::from_args(&["email".to_string()], &json!({"other": "a@b.io"}));
        assert_eq!(sink.write_through_names_with(&untouched, shape.clone()), shape, "a tag with no value in the call masks nothing");

        let set = PiiSet::from_args(&["email".to_string()], &json!({"email": ["a@b.io", "c@d.io"]}));
        let got = sink.write_through_names_with(&set, shape.clone());
        let want: BTreeMap<String, &str> = [
            // `a%40b.io` < `a@b.io` < `c@d.io`: the last of them holds the entry.
            (REDACTION.to_string(), "string"),
            ("nested".to_string(), "object"),
            (format!("nested.{REDACTION}"), "number"),
            ("plain".to_string(), "string"),
        ]
        .into_iter()
        .collect();
        assert_eq!(got, want);
        assert!(got.len() <= shape.len());
        assert_eq!(sink.write_through_names_with(&set, shape.clone()), got, "the same names give the same entries");

        let mut overflowed = set.clone();
        overflowed.overflow = true;
        overflowed.settle(false);
        let all: Vec<String> = sink.write_through_names_with(&overflowed, shape).into_keys().collect();
        assert_eq!(all, vec![REDACTION.to_string()], "an overflowed set fails closed to one marked name");
    }

    /// A stored test verdict: a tool-set verdict holding a tagged value is
    /// redacted, the host's own words are kept even when a tagged value sits
    /// inside one, and an untagged set stores any verdict as given.
    #[test]
    fn a_tool_set_verdict_is_redacted_and_the_host_words_kept() {
        let sink = LogSink::TestVerdict;
        let set = PiiSet::from_args(&["email".to_string()], &json!({"email": "a@b.io", "name": "will"}));
        assert_eq!(sink.write_through_verdict_with(&set, "a@b.io"), REDACTION);
        assert_eq!(sink.write_through_verdict_with(&set, "bad a%40b.io"), format!("bad {REDACTION}"));
        assert_eq!(sink.write_through_verdict_with(&set, "flaky"), "flaky", "a verdict holding no tagged value is kept");
        let names = PiiSet::from_args(&["name".to_string()], &json!({"name": "will"}));
        for word in HOST_VERDICTS {
            assert_eq!(sink.write_through_verdict_with(&set, word), word);
            assert_eq!(sink.write_through_verdict_with(&names, word), word, "a tagged `will` leaves `will_fail` whole");
        }
        assert_eq!(sink.write_through_verdict_with(&names, "will"), REDACTION);
        for v in ["a@b.io", "pass", "anything"] {
            assert_eq!(sink.write_through_verdict_with(&PiiSet::default(), v), v, "untagged: stored as given");
        }
        let mut overflowed = set.clone();
        overflowed.overflow = true;
        overflowed.settle(false);
        assert_eq!(sink.write_through_verdict_with(&overflowed, "c@d.io"), REDACTION, "an overflowed set fails closed");
        assert_eq!(sink.write_through_verdict_with(&overflowed, "pass"), "pass");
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
        let names: Vec<String> = args.as_object().unwrap_or_else(|| panic!("object")).keys().cloned().collect();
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
    fn a_tagged_value_inside_a_tool_authored_placeholder_is_redacted() {
        // Sol PIIR-R6-002: placeholder-shaped text in tool output spares
        // only its fixed syntax, never the name.
        let tagged = set(json!({"email": "a@b.io"}));
        assert_eq!(stable(&tagged, "saw {{ secret.a@b.io }} here"), "saw [redacted:pii] here");
        assert_eq!(stable(&tagged, "{{ secret.x-a@b.io-y }}"), "[redacted:pii]");
        // A genuine placeholder for a secret name holding no tagged value stays whole.
        assert_eq!(stable(&tagged, "key {{ secret.API_KEY }} for a@b.io"), "key {{ secret.API_KEY }} for [redacted:pii]");
        // A value spanning the syntax into the name is not spared either.
        let tagged = set(json!({"v": "secret.a@b"}));
        assert_eq!(stable(&tagged, "{{ secret.a@b.io }}"), "[redacted:pii]");
    }

    #[test]
    fn a_match_created_across_a_replacement_edge_is_resolved_in_the_first_redaction() {
        // Sol PIIR-R6-003: `abc` then `pii]x` across the new marker's edge.
        let tagged = set(json!({"a": "abc", "b": "pii]x"}));
        let once = tagged.redact("abcx");
        assert_eq!(once, "[redacted:pii]");
        assert_eq!(tagged.redact(&once), once);
        assert_eq!(stable(&tagged, "1 abcx 2 abc 3"), "1 [redacted:pii] 2 [redacted:pii] 3");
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
        let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("still parses: {e}"));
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
    async fn a_tool_authored_placeholder_holding_a_tagged_value_is_redacted_through_a_sink() {
        scoped(async {
            arm(&["email".to_string()], &json!({"email": "a@b.io"}));
            for sink in LogSink::ALL {
                let out = sink.write_through("bad {{ secret.a@b.io }}");
                assert!(!out.contains("a@b.io"), "{sink}: {out}");
            }
            assert_eq!(LogSink::ToolLog.write_through("{{ secret.TOKEN }} ok"), "{{ secret.TOKEN }} ok");
        })
        .await;
    }

    #[test]
    fn a_huge_tagged_array_overflows_in_bounded_time_and_redacts_whole() {
        // Claude R6-001: 100k distinct leaves (more than a 1 MiB body holds).
        let leaves: Vec<Value> = (0..100_000).map(|i| json!(format!("person{i}@example.com"))).collect();
        let args = json!({"emails": leaves, "note": "keep"});
        let started = std::time::Instant::now();
        let set = PiiSet::from_args(&["emails".to_string()], &args);
        let joined = PiiSet::from_args(&["email".to_string()], &json!({"email": "a@b.io"})).union(&set);
        let line = joined.redact("sent to person99999@example.com and person1@example.com");
        let doc = joined.redact_json(r#"{"to":"person5@example.com","n":1}"#);
        let elapsed = started.elapsed();
        // Generous ceiling for a debug build; the quadratic de-duplication
        // this replaces took minutes at this size.
        assert!(elapsed < std::time::Duration::from_secs(10), "took {elapsed:?}");
        assert!(set.is_overflowed() && joined.is_overflowed());
        assert!(set.needles().is_empty(), "an overflowed set holds no needles");
        assert_eq!(line, REDACTION);
        assert_eq!(serde_json::from_str::<Value>(&doc).unwrap_or_else(|e| panic!("still JSON: {e}")), json!(REDACTION));
        assert_eq!(joined.redact(""), "");
        assert_eq!(joined.redact(&line), line, "stable");
        // Arming it fails closed for every write in the scope.
        assert_eq!(LogSink::ToolLog.write_through_with(&joined, "unrelated text"), REDACTION);
    }

    #[test]
    fn a_tagged_array_at_the_cap_keeps_its_needles() {
        let leaves: Vec<Value> = (0..MAX_PII_LEAVES).map(|i| json!(format!("p{i}@x.io"))).collect();
        // Duplicates do not count toward the cap.
        let mut with_dupes = leaves.clone();
        with_dupes.extend(leaves.iter().cloned());
        let set = PiiSet::from_args(&["e".to_string()], &json!({"e": with_dupes}));
        assert!(!set.is_overflowed());
        assert_eq!(set.redact("to p4095@x.io, cc keep@me.io"), "to [redacted:pii], cc keep@me.io");
        let one_more: Vec<Value> = (0..=MAX_PII_LEAVES).map(|i| json!(format!("p{i}@x.io"))).collect();
        assert!(PiiSet::from_args(&["e".to_string()], &json!({"e": one_more})).is_overflowed());
    }

    #[test]
    fn re_arming_held_values_changes_nothing() {
        let a = PiiSet::from_args(&["email".to_string()], &json!({"email": "a@b.io"}));
        let same = PiiSet::from_args(&["email".to_string()], &json!({"email": "a@b.io"}));
        assert!(a.covers(&same) && a.covers(&PiiSet::default()));
        let other = PiiSet::from_args(&["phone".to_string()], &json!({"phone": "555-0101"}));
        assert!(!a.covers(&other));
        let both = a.union(&other);
        assert!(both.covers(&a) && both.covers(&other));
        assert_eq!(both.union(&same).needles(), both.needles(), "nothing new, same order");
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

#[cfg(test)]
mod bound_tests {
    //! Sol/Claude R7-001 and R7-002: [`scrub`]'s work and memory are bounded
    //! by the text and the needles, its output is the replaced algorithm's,
    //! and an overflowed set keeps a stored request's shape.
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    /// The replaced algorithm (r8), kept as the oracle and as the known-bad
    /// control: it stores every overlapping occurrence of every needle before
    /// merging. Returns its output and how many occurrences it stored.
    fn scrub_reference(needles: &[(String, String)], s: &str) -> (String, usize) {
        if needles.is_empty() || s.is_empty() {
            return (s.to_string(), 0);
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
        let found_hits = hits.len();
        if hits.is_empty() {
            return (s.to_string(), 0);
        }

        let mut seen = HashSet::new();
        // `markers`: what a kept occurrence absorbs when it overlaps it (whole
        // replacements, whole placeholders). `spared`: where an occurrence lying
        // wholly inside is dropped (whole replacements, placeholder syntax only).
        let mut markers: Vec<(usize, usize)> = secret_placeholders(s);
        let mut spared: Vec<(usize, usize)> = markers
            .iter()
            .flat_map(|&(start, end)| [(start, start + PLACEHOLDER_OPEN.len()), (end - PLACEHOLDER_CLOSE.len(), end)])
            .collect();
        for (_, replacement) in needles {
            if !replacement.is_empty() && seen.insert(replacement.as_str()) {
                let found: Vec<(usize, usize)> =
                    s.match_indices(replacement.as_str()).map(|(at, m)| (at, at + m.len())).collect();
                markers.extend(&found);
                spared.extend(found);
            }
        }
        markers.sort_unstable();
        spared.sort_unstable();
        // reach[k]: the furthest end of spared[..=k], so "some spared interval
        // starting at or before `start` ends at or after `end`" is one binary
        // search.
        let reach: Vec<usize> = spared
            .iter()
            .scan(0, |far, &(_, end)| {
                *far = (*far).max(end);
                Some(*far)
            })
            .collect();
        hits.retain(|&(start, end, _)| {
            let k = spared.partition_point(|&(m, _)| m <= start);
            k == 0 || reach[k - 1] < end
        });
        if hits.is_empty() {
            return (s.to_string(), found_hits);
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
        (out, found_hits)
    }

    fn scrub_once(needles: &[(String, String)], s: &str) -> (String, ScrubWork) {
        let matcher = Matcher::new(needles);
        let mut work = ScrubWork::default();
        let out = scrub(&matcher, needles, s, &mut work);
        (out, work)
    }

    /// The bound [`scrub`] keeps over `s`: at most two automaton moves, one
    /// reported needle end and one held span per byte, and marker discovery
    /// of one look for the one replacement plus two scans of `s` (R8-001:
    /// nothing per needle).
    fn within_budget(s: &str, work: &ScrubWork) -> bool {
        work.calls == 1
            && work.steps <= 2 * s.len()
            && work.ends <= s.len()
            && work.held <= s.len()
            && work.markers <= 2 * s.len() + 1
    }

    fn a_run(lengths: std::ops::RangeInclusive<usize>) -> Value {
        json!({"t": lengths.map(|n| "a".repeat(n)).collect::<Vec<_>>()})
    }

    #[test]
    fn overlapping_needles_over_a_long_text_scrub_in_linear_work() {
        // The review's case: 1000 tagged leaves `a` x 3..=1002 (under both
        // caps) and an untagged 400k `a` string, one request under 1 MiB.
        let mut args = a_run(3..=1002);
        let untagged = "a".repeat(400_000);
        args["u"] = json!(untagged);
        assert!(args.to_string().len() < 1 << 20, "fits a 1 MiB request");
        let started = Instant::now();
        let set = PiiSet::from_args(&["t".to_string()], &args);
        assert!(!set.is_overflowed() && set.needles().len() == 1000, "premise: under both caps");
        let (out, work) = scrub_once(set.needles(), &untagged);
        assert_eq!(out, REDACTION);
        assert!(within_budget(&untagged, &work), "{work:?}");
        assert_eq!(set.redact(&untagged), REDACTION, "the public path, to its fixed point");
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(20), "took {elapsed:?}");
        // The replaced algorithm stored one entry per occurrence here.
        let stored: usize = (3..=1002).map(|n| untagged.len() - n + 1).sum();
        assert!(stored > 390_000_000, "{stored}");
    }

    #[test]
    fn the_replaced_algorithm_breaks_the_budget_the_matcher_keeps() {
        // Known-bad control, scaled down so it runs: the same shape, 100
        // needles over 20k bytes. Same output; only the work differs.
        let set = PiiSet::from_args(&["t".to_string()], &a_run(3..=102));
        let text = format!("x{}y", "a".repeat(20_000));
        let (old, stored) = scrub_reference(set.needles(), &text);
        let (new, work) = scrub_once(set.needles(), &text);
        assert_eq!(new, old);
        assert_eq!(new, format!("x{REDACTION}y"));
        assert!(within_budget(&text, &work), "{work:?}");
        assert!(stored > text.len() * 50, "the replaced algorithm stores {stored} occurrences over {} bytes", text.len());
    }

    /// A small deterministic generator (xorshift64), so the cases below are
    /// the same on every run.
    struct Gen(u64);

    impl Gen {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn scrub_matches_the_replaced_algorithm_on_generated_texts() {
        // Pieces that overlap each other, the marker and a placeholder's syntax.
        const PIECES: [&str; 10] =
            ["a", "b", "é", "ab", "pii]", REDACTION, "{{ secret.", " }}", "{{ secret.ab }}", "{{ secret.a@b }}"];
        let mut g = Gen(0x9e37_79b9_7f4a_7c15);
        let text = |g: &mut Gen| -> String { (0..g.below(14)).map(|_| PIECES[g.below(PIECES.len())]).collect() };
        let mut changed = 0;
        for case in 0..4000 {
            let mut needles: Vec<(String, String)> = Vec::new();
            for _ in 0..1 + g.below(4) {
                let source = text(&mut g);
                let bounds: Vec<usize> = (0..=source.len()).filter(|&i| source.is_char_boundary(i)).collect();
                let (x, y) = (bounds[g.below(bounds.len())], bounds[g.below(bounds.len())]);
                let needle = &source[x.min(y)..x.max(y)];
                if !needle.is_empty() && !needles.iter().any(|(n, _)| n == needle) {
                    needles.push((needle.to_string(), REDACTION.to_string()));
                }
            }
            needles.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
            let s = text(&mut g);
            let (old, _) = scrub_reference(&needles, &s);
            let (new, work) = scrub_once(&needles, &s);
            assert_eq!(new, old, "case {case}: needles {needles:?} over {s:?}");
            assert!(within_budget(&s, &work), "case {case}: {work:?}");
            changed += usize::from(new != s);
        }
        assert!(changed > 1000, "premise: most cases replace something ({changed})");
    }

    #[test]
    fn a_text_of_placeholder_openings_is_one_scan() {
        let set = PiiSet::from_args(&["v".to_string()], &json!({"v": "zzz"}));
        let text = "{{ secret.".repeat(100_000);
        let started = Instant::now();
        assert!(secret_placeholders(&text).is_empty());
        assert_eq!(set.redact(&text), text);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn the_trace_of_the_overlapping_case_is_built_in_bounded_time() {
        let mut args = a_run(3..=1002);
        args["u"] = json!("a".repeat(400_000));
        let before = args.clone();
        scoped(async {
            arm(&["t".to_string()], &args);
            let started = Instant::now();
            let trace = crate::calltrace::build_trace(&HashMap::new(), "ns.t", &args, None, None);
            let elapsed = started.elapsed();
            assert!(elapsed < Duration::from_secs(20), "took {elapsed:?}");
            let request: Value = serde_json::from_str(&trace.request_json).unwrap_or_else(|e| panic!("JSON: {e}"));
            assert_eq!(request, json!({"tool": "ns.t", "args": {"t": "***", "u": REDACTION}}));
        })
        .await;
        assert_eq!(args, before, "the caller's arguments are untouched");
    }

    /// Sol/Claude R8-001: `tagged` distinct values (three forms each) and
    /// `untagged` one-character strings, every one a leaf the trace redacts.
    fn many_small_leaves(tagged: usize, untagged: usize) -> Value {
        json!({"e": (0..tagged).map(|i| format!("p{i}@x.io")).collect::<Vec<_>>(), "u": vec!["a"; untagged]})
    }

    /// `f`'s result and the redaction work [`tally`]ed on this thread while it ran.
    fn tallied<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = WORK.with(std::cell::Cell::get);
        let out = f();
        (out, WORK.with(std::cell::Cell::get) - before)
    }

    /// Builds the trace of a call over `args` (tagged `e`) and redacts the
    /// arguments as a JSON column, each path's whole redaction work held to
    /// a constant times the needle bytes plus the document bytes. The
    /// replaced scrub walked every needle per text: 12288 needles x 200k
    /// leaves, 2.4e9 steps, at the review's size.
    async fn many_small_leaves_redact_in_work_linear_in_needles_and_document(tagged: usize, untagged: usize) {
        let args = many_small_leaves(tagged, untagged);
        let doc = args.to_string();
        assert!(doc.len() < 1 << 20, "fits a 1 MiB request: {}", doc.len());
        let started = Instant::now();
        scoped(async {
            arm(&["e".to_string()], &args);
            let set = current();
            assert!(!set.is_overflowed() && set.needles().len() == 3 * tagged, "premise: under both caps");
            let budget = 8 * (set.bytes + doc.len());

            let (trace, work) = tallied(|| crate::calltrace::build_trace(&HashMap::new(), "ns.t", &args, None, None));
            println!("build_trace: {work} work, budget {budget}");
            assert!(work <= budget, "build_trace: {work} work over a budget of {budget}");
            let request: Value = serde_json::from_str(&trace.request_json).unwrap_or_else(|e| panic!("JSON: {e}"));
            assert_eq!(request["args"]["_truncated"], json!(true), "{request}");

            let (stored, work) = tallied(|| set.redact_json(&doc));
            println!("redact_json: {work} work, budget {budget}");
            assert!(work <= budget, "redact_json: {work} work over a budget of {budget}");
            let stored: Value = serde_json::from_str(&stored).unwrap_or_else(|e| panic!("JSON: {e}"));
            assert_eq!(stored["e"][tagged - 1], json!(REDACTION));
            assert_eq!(stored["u"], args["u"], "the untagged leaves are kept");
        })
        .await;
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(60), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn many_small_leaves_at_the_review_size_redact_in_linear_work() {
        // The review's case: 4096 tagged leaves (12288 forms) and 200000
        // one-character untagged strings, under 1 MiB.
        many_small_leaves_redact_in_work_linear_in_needles_and_document(MAX_PII_LEAVES, 200_000).await;
    }

    #[tokio::test]
    async fn many_small_leaves_at_a_reduced_size_redact_in_linear_work() {
        // The same shape scaled down, so the known-bad control (the per-text
        // walk over every needle reinstated) runs: 1536 needles x 20000
        // leaves breaks the budget about 30 times over.
        many_small_leaves_redact_in_work_linear_in_needles_and_document(512, 20_000).await;
    }

    /// Sol R9-002 / Claude R9-001: `names` declared tagged argument names,
    /// none present (so no needle), and `objects` small untagged objects.
    /// The trace looks every object key up among the tagged names; that work,
    /// each name probe [`tally`]ed, is held to a constant times the names
    /// plus the document bytes. The replaced lookup walked every name per
    /// key: 4096 names x 100000 objects, 4.1e8 comparisons, at the review's
    /// size.
    async fn many_tagged_names_trace_in_work_linear_in_names_and_document(names: usize, objects: usize) {
        let names: Vec<String> = (0..names).map(|i| format!("n{i}")).collect();
        let args = json!({"items": vec![json!({"q": 0}); objects]});
        let doc = args.to_string();
        assert!(doc.len() < 1 << 20, "fits a 1 MiB request: {}", doc.len());
        let started = Instant::now();
        scoped(async {
            arm(&names, &args);
            let set = current();
            assert_eq!(set.keys().len(), names.len(), "premise: every name is declared");
            assert!(set.needles().is_empty(), "premise: no tagged value is present");
            let budget = 8 * (names.len() + doc.len());

            let (trace, work) = tallied(|| crate::calltrace::build_trace(&HashMap::new(), "ns.t", &args, None, None));
            println!("build_trace: {work} work, budget {budget}");
            assert!(work > objects, "premise: every object key is a counted name probe: {work}");
            assert!(work <= budget, "build_trace: {work} work over a budget of {budget}");
            let request: Value = serde_json::from_str(&trace.request_json).unwrap_or_else(|e| panic!("JSON: {e}"));
            assert_eq!(request["args"]["_truncated"], json!(true), "{request}");
        })
        .await;
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(20), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn many_tagged_names_at_the_review_size_trace_in_linear_work() {
        // The review's case: 4096 optional tagged properties and an untagged
        // array of 100000 `{"q":0}` objects, under 1 MiB.
        many_tagged_names_trace_in_work_linear_in_names_and_document(4096, 100_000).await;
    }

    #[tokio::test]
    async fn many_tagged_names_at_a_reduced_size_trace_in_linear_work() {
        // The same shape scaled down, so the known-bad control (a walk over
        // every name per key) runs: 512 names x 20000 keys breaks the
        // budget about 8 times over.
        many_tagged_names_trace_in_work_linear_in_names_and_document(512, 20_000).await;
    }

    #[test]
    fn a_merge_probes_each_name_once() {
        // The union and the cover check of two sets of `n` names each cost
        // one probe per name, not one walk over the other set's names.
        let n = 4096;
        let a: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..n).map(|i| format!("b{i}")).collect();
        let (a, b) = (PiiSet::from_args(&a, &json!({})), PiiSet::from_args(&b, &json!({})));
        let (both, work) = tallied(|| a.union(&b));
        assert!(work <= 4 * n, "union: {work} probes for {n} names");
        assert_eq!(both.keys().len(), 2 * n);
        assert_eq!(&both.keys()[..n], a.keys(), "declaration order is kept");
        let (covered, work) = tallied(|| both.covers(&a) && both.covers(&b) && !a.covers(&b));
        assert!(covered);
        assert!(work <= 4 * n, "covers: {work} probes for {n} names");
    }

    #[tokio::test]
    async fn an_error_summary_is_redacted_before_it_is_cut() {
        // Claude R7-003: a tagged value straddling the summary's 512-byte cut.
        let value = "straddle-value@example.com";
        let message = format!("{}{value} tail", "x".repeat(490));
        let summary = scoped(async {
            arm(&["email".to_string()], &json!({"email": value}));
            let raw = crate::doctor::error_summary("tool_exception", &message, &Value::Null);
            LogSink::CallErrorSummary.write_through(&raw)
        })
        .await;
        assert!(summary.len() <= crate::doctor::MAX_SUMMARY_BYTES, "{}", summary.len());
        assert!(summary.starts_with("tool_exception: xxx"), "{summary}");
        assert!(!summary.contains("stradd"), "no partial value survives the cut: {summary}");
    }

    fn overflowed() -> PiiSet {
        let leaves: Vec<String> = (0..=MAX_PII_LEAVES).map(|i| format!("p{i}@x.io")).collect();
        let set = PiiSet::from_args(&["e".to_string()], &json!({"e": leaves}));
        assert!(set.is_overflowed());
        set
    }

    #[test]
    fn an_overflowed_set_keeps_a_stored_requests_shape_so_replay_refuses() {
        let over = overflowed();
        let sink = LogSink::CallTrace;
        let parse = |s: String| serde_json::from_str::<Value>(&s).unwrap_or_else(|e| panic!("still JSON: {e}"));
        let stored = parse(sink.write_through_request_with(&over, r#"{"tool":"ns.t","args":{"e":"***","note":"p1@x.io","n":5}}"#));
        assert_eq!(stored, json!({"tool": "ns.t", "args": {"e": "***", "n": "***", "note": "***"}}));
        let mut replay = stored["args"].clone();
        assert!(crate::calltrace::unresolved_secret_key(&mut replay, &HashMap::new()).is_some(), "a replay refuses");
        // A truncated request keeps its stub, which holds no value.
        let stub = r#"{"tool":"ns.t","args":{"_truncated":true,"bytes":90000}}"#;
        assert_eq!(parse(sink.write_through_request_with(&over, stub)), parse(stub.to_string()));
        // Not a request: the whole marker, as for any JSON column.
        assert_eq!(sink.write_through_request_with(&over, "[1,2]"), json!(REDACTION).to_string());
        // A set that is not overflowed redacts a request as any JSON column.
        let small = PiiSet::from_args(&["e".to_string()], &json!({"e": "a@b.io"}));
        let req = r#"{"tool":"ns.t","args":{"e":"***","q":"to a@b.io"}}"#;
        assert_eq!(sink.write_through_request_with(&small, req), small.redact_json(req));
    }

    #[test]
    fn a_request_keeps_its_own_keys_when_a_tagged_value_is_inside_one() {
        // Claude R8-002: tagged `rgs` and `ool` would take the request's own
        // `args` and `tool` keys; every value and every argument name is
        // still redacted, and a replay of the stored arguments refuses.
        let set = PiiSet::from_args(&["e".to_string()], &json!({"e": ["rgs", "ool"]}));
        let req = r#"{"tool":"ns.tool","args":{"rgs":"rgs x","e":"***"}}"#;
        let stored: Value = serde_json::from_str(&LogSink::CallTrace.write_through_request_with(&set, req)).unwrap_or_else(|e| panic!("JSON: {e}"));
        assert_eq!(
            stored,
            json!({"tool": format!("ns.t{REDACTION}"), "args": {REDACTION: format!("{REDACTION} x"), "e": "***"}})
        );
        let as_column: Value = serde_json::from_str(&set.redact_json(req)).unwrap_or_else(|e| panic!("JSON: {e}"));
        assert!(as_column.get("args").is_none(), "premise: a JSON column redacts the key: {as_column}");
        let mut replay = stored["args"].clone();
        assert!(crate::calltrace::unresolved_secret_key(&mut replay, &HashMap::new()).is_some(), "a replay refuses");
    }
}
