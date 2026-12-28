//! The duty seam: the one way a duty crate plugs its handlers into the front (duty 1, docs/duty1-front.md "The duty
//! seam"). The front owns everything about a call but its body: the frame, the proof, the route's fields and proof
//! requirement, admission and the wait pool, the deadline, attempts and pages, and the words router that hands each
//! `cli.run` verb to the duty its ledger row names. A duty answers the ops the route table gives its number and the verbs
//! the CLI ledger gives it, and nothing else. It lives here, beneath both, because the front's binary links every duty
//! crate: a trait in the front would make each duty crate depend on the crate that depends on it.

use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

pub const WORDS_OP: &str = "cli.run";

pub const RAW_DATA: &str = "\u{0}raw-json";

/// An answer's data written as JSON text: `{RAW_DATA: text}`.
pub fn raw_data(text: String) -> Value {
    let mut out = Map::new();
    out.insert(RAW_DATA.to_string(), Value::String(text));
    Value::Object(out)
}

/// The JSON text of data a duty wrote with [`raw_data`], or None for any other value.
pub fn raw_text(data: &Value) -> Option<&str> {
    let object = data.as_object().filter(|o| o.len() == 1)?;
    object.get(RAW_DATA).and_then(Value::as_str)
}

/// An answer's data as a value: raw text parsed back (keys sorted again), any other data as it is.
pub fn plain(data: Value) -> Value {
    match raw_text(&data).map(serde_json::from_str::<Value>) {
        Some(Ok(parsed)) => parsed,
        _ => data,
    }
}

pub const SETTLE: &str = "\u{0}settle";

/// Whether one request writes: a duty's classifier for a route the table marks `writes_by_request`.
pub type Writes = fn(&Map<String, Value>) -> bool;

/// One request's caller-env admission. Static duties keep their exact names; a settings-backed duty may own a
/// bounded selection and its canonical alias matcher. The front still has one same-uid kernel capture path.
#[derive(Debug)]
pub struct CallerEnv {
    exact: &'static [&'static str],
    selected: Vec<String>,
    matches: fn(&str, &str) -> bool,
}

impl CallerEnv {
    pub fn exact(names: &'static [&'static str]) -> Self {
        Self { exact: names, selected: Vec::new(), matches: |a, b| a == b }
    }
    pub fn selected(exact: &'static [&'static str], selected: Vec<String>, matches: fn(&str, &str) -> bool) -> Self {
        Self { exact, selected, matches }
    }
    pub fn is_empty(&self) -> bool { self.exact.is_empty() && self.selected.is_empty() }
    pub fn admits(&self, name: &str) -> bool {
        self.exact.contains(&name) || self.selected.iter().any(|selected| (self.matches)(selected, name))
    }
}

/// A duty crate's handlers, as the front calls them.
pub trait Duty: Send + Sync {
    /// The duty's number in PLAN.md. The front gives it only route rows and verbs that name this number.
    fn number(&self) -> u8;
    /// The ops this duty answers. Each must be a handler row of this duty in the route table, and no other duty may
    /// name it, or the front refuses to start.
    fn ops(&self) -> &[&'static str];
    /// The `cli.run` verbs this duty answers, each the first words of a CLI ledger row naming this duty (`q`, `capacity`).
    fn caller_env(&self, _request: &Map<String, Value>) -> &'static [&'static str] {
        &[]
    }
    /// Request-scoped admission, including owned setting names and a duty-owned alias matcher when needed. The default
    /// preserves the static exact-name contract of `caller_env`; callers capturing peer env must use this method.
    fn caller_env_filter(&self, request: &Map<String, Value>) -> CallerEnv {
        CallerEnv::exact(self.caller_env(request))
    }
    /// them as the request's `env`; cli.run's route names no `env`, so a client never sets it. Empty (the default) hands
    /// none.
    fn verbs(&self) -> &[&'static str] {
        &[]
    }
    /// Answer one call. `Ok(data)` goes out as `{"ok":true,"data":data}`, `Err` as the refusal. It runs on its own
    /// thread: past `call.deadline` the caller was answered `handler_deadline`, and the answer is kept only for a retry
    /// that carries the same attempt. A panic answers `internal_error` and is never kept.
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal>;
    fn writes(&self, op: &str) -> Option<Writes>;
    /// Seal background admission before the front waits for anything. No I/O or joins here:
    /// `stop` may run late or be skipped, and must not extend this absolute deadline.
    fn closing(&self, _deadline: Instant) {}
    /// Stop what the duty runs on its own (a clock thread). The front calls it once, as it stops.
    fn stop(&self) {}
    /// The front is serving: its socket is bound and its phase says ready. A duty that held work back so the start
    /// never waits on it (a clock's first runs) starts it now. The front calls it once, right after it says ready.
    fn serving(&self) {}
    /// The work this duty staged under `token` (its answer's [`SETTLE`] member), once the front has tried to write that answer: `delivered` when the whole answer was written to the caller's socket, false when the write failed.
    fn settled(&self, _token: &str, _delivered: bool) {}
    /// Whether the warm state this duty's answers read is loaded (its indexes and folds, saved across a restart and rebuilt only for what changed).
    fn warm(&self) -> bool {
        true
    }
    /// The duty's long-lived in-memory structures, each with its entries, heap bytes and bound (the heap census the front
    /// writes every `fleetd.heap_census_s`). A duty that holds nothing between calls reports nothing. A reading takes
    /// the structure's lock only as long as it counts, and a heavy walk runs on the census thread, never a caller's.
    #[cfg(unix)]
    fn census(&self) -> Vec<crate::heap::Reading> {
        Vec::new()
    }

    /// The concrete duty, for a composition that binds one duty's own reader into another surface: the console's Work
    /// page reads duty 8's one task record through it, never a second fold of the same ledger. None lends nothing.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Who the fleet knows, and whether a proved caller still holds what it proved: the front's identities today, duty 2's
/// roster later.
pub trait Roster: Send + Sync {
    /// Some(true) when `name` is an enrolled identity's name, Some(false) when it is not, None when the roster could not
    /// be read (UNKNOWN, never "no one").
    fn known(&self, name: &str) -> Option<bool>;

    /// The enrolled SEAT's stored label for `name` (casefold match; an identity with no seat_id is not a seat): Some(Some(label)), Some(None) when no seat has that name, None when the roster could not be read (UNKNOWN).
    fn seat_label(&self, name: &str) -> Option<Option<String>> {
        self.known(name).map(|k| k.then(|| name.to_owned()))
    }

    /// Reconfirm the proved seat (including its label) for a queued identity-only read.
    /// This grants no mutation capability. A roster without the live binding cannot confirm it.
    fn current_seat(&self, _caller: &Value) -> bool { false }

    fn authorize(&self, caller: &Value, capability: &str) -> Result<(), Refusal> {
        self.with_authorized(caller, capability, &mut || {})
    }

    /// Recheck and publish one already prepared mutation without releasing the identity store in between.
    /// Acquire any ledger locks first. The callback must not call back into the roster or the store, and must not wait on
    /// a disk: every identity read in the process waits for it. Open before this call, and sync after it.
    fn with_authorized(&self, _caller: &Value, capability: &str, _publish: &mut dyn FnMut()) -> Result<(), Refusal> {
        Err(Refusal::with(
            "AUTH_DENIED",
            format!("{capability}: no live identity store answers for this caller; nothing was read"),
        ))
    }
}

/// The member of a caller row that says the call is a press on the owner's own signed-in page. The front makes such a row
/// itself, for the verbs it binds behind the page, whose door proves the session before any press reaches them. A row the
/// front proves from a key is its typed identity (fleetd-front auth.rs `Identity`), which holds no such member, so no key,
/// name, capability or word of a call can say it.
const OWNER_PRESS: &str = "\u{0}owner-press";

/// The caller row of a press on the owner's signed-in page, as `owner` with `capabilities`.
pub fn owner_press(owner: &str, capabilities: &[&str]) -> Value {
    json!({"principal_id": owner, "name": owner, "capabilities": capabilities, OWNER_PRESS: true})
}

/// Whether `caller` is a press on the owner's signed-in page ([`owner_press`]).
pub fn is_owner_press(caller: &Value) -> bool { caller.get(OWNER_PRESS) == Some(&Value::Bool(true)) }

/// One call, as its duty sees it: the request without its transport members (`auth`, `pages`, `attempt`), the
/// caller the proof named, who the fleet knows by name, and when the caller stops waiting.
pub struct Call<'a> {
    pub op: &'a str,
    pub request: &'a Map<String, Value>,
    pub caller: Option<&'a Value>,
    pub roster: &'a dyn Roster,
    pub deadline: Instant,
}

impl Call<'_> {
    /// What is left of the caller's patience: a body that loops checks it, and stops at zero.
    pub fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// A `cli.run` call's words, which the front checked are a non-empty list of strings before routing them.
    pub fn words(&self) -> Vec<String> {
        words(self.request).unwrap_or_default()
    }

    /// A `cli.run` call's stdin, when it carries one.
    pub fn stdin(&self) -> Option<&str> {
        self.request.get("stdin").and_then(Value::as_str)
    }

    /// The caller's identity row member `key` as text, when attested.
    pub fn caller_text(&self, key: &str) -> Option<&str> {
        self.caller.and_then(|c| c.get(key)).and_then(Value::as_str)
    }

    /// The session the caller's key is enrolled under, which a lease records beside its holder.
    pub fn session_id(&self) -> Option<&str> {
        self.caller_text("session_id")
    }

    pub fn seat(&self) -> Option<&str> {
        self.caller_text("seat_id").filter(|s| !s.trim().is_empty())?;
        self.caller_text("name").map(str::trim).filter(|s| !s.is_empty())
    }
}

/// A `cli.run` request's words: a non-empty list of strings, else None.
pub fn words(request: &Map<String, Value>) -> Option<Vec<String>> {
    let words = request
        .get("words")?
        .as_array()?
        .iter()
        .map(|w| w.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()?;
    (!words.is_empty()).then_some(words)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliAnswer {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i32,
}

impl CliAnswer {
    pub fn out(rc: i32, lines: Vec<String>) -> CliAnswer {
        CliAnswer {
            lines,
            notes: Vec::new(),
            rc,
        }
    }

    /// A refusal: one stderr line and its exit code.
    pub fn refuse(rc: i32, note: String) -> CliAnswer {
        CliAnswer {
            lines: Vec::new(),
            notes: vec![note],
            rc,
        }
    }

    pub fn to_value(&self) -> Value {
        json!({"lines": self.lines, "notes": self.notes, "rc": self.rc})
    }

    pub fn as_help(self, words: &[String]) -> CliAnswer {
        if self.rc != 2 || !crate::argv::asks_help(words) {
            return self;
        }
        let lines = self
            .lines
            .into_iter()
            .chain(self.notes)
            .map(|line| drop_help_ask(&line).trim_end().to_owned())
            .filter(|line| !line.is_empty() && !line.ends_with(':'))
            .map(|line| match line.find("usage:") {
                Some(at) => line[at..].to_owned(),
                None => line,
            })
            .collect();
        CliAnswer::out(0, lines)
    }
}

fn drop_help_ask(line: &str) -> String {
    let mut out = line.to_owned();
    for phrase in ["--help asks for usage", "-h asks for usage"] {
        while let Some(at) = out.find(phrase) {
            let start = out[..at].trim_end().len();
            out.replace_range(start..at + phrase.len(), "");
        }
    }
    out
}

/// A refusal: a stable machine reason, and an owner-authored safe detail when there is one (never a payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: &'static str,
    pub detail: Option<String>,
}

impl Refusal {
    pub fn new(reason: &'static str) -> Refusal {
        Refusal {
            reason,
            detail: None,
        }
    }

    pub fn with(reason: &'static str, detail: impl Into<String>) -> Refusal {
        Refusal {
            reason,
            detail: Some(detail.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn caller_env_admission_keeps_static_exact_names_and_owned_request_names() {
        let empty = CallerEnv::exact(&[]);
        assert!(empty.is_empty() && !empty.admits("UNSELECTED"));
        let exact = CallerEnv::exact(&["STATIC"]);
        assert!(!exact.is_empty() && exact.admits("STATIC") && !exact.admits("static"));
        let selection = vec![String::from("TMPDIR")];
        let selected = CallerEnv::selected(&["STATIC"], selection, |a, b| a == b);
        assert!(selected.admits("STATIC") && selected.admits("TMPDIR"));
        assert!(!selected.admits("PATH") && !selected.admits("tmpdir"));
    }

    #[test]
    fn as_help_handles_usage_refusals_and_help_flags() {
        let refusal = CliAnswer::refuse(2, "fleet x: --help asks for usage\nusage: fleet x [--json]".into());
        let refusal = CliAnswer { notes: refusal.notes[0].split('\n').map(str::to_owned).collect(), ..refusal };
        assert_eq!(refusal.clone().as_help(&w(&["--help"])), CliAnswer::out(0, w(&["usage: fleet x [--json]"])));
        let table = CliAnswer { lines: w(&["verbs:", "  a  one", ""]), notes: w(&["fleet: say usage: fleet a"]), rc: 2 };
        assert_eq!(table.as_help(&w(&["-h"])), CliAnswer::out(0, w(&["  a  one", "usage: fleet a"])));
        let plain = CliAnswer::refuse(2, "fleet: 'nope' is not served here".into());
        assert_eq!(plain.clone().as_help(&w(&["nope", "--help"])), CliAnswer::out(0, w(&["fleet: 'nope' is not served here"])));
        // Help after `--` is a word, not an ask; an answer that is not a usage refusal is kept.
        assert_eq!(plain.clone().as_help(&w(&["nope", "--", "--help"])), plain);
        let failed = CliAnswer::refuse(1, "fleet x: the store did not read".into());
        assert_eq!(failed.clone().as_help(&w(&["--help"])), failed);
        assert!(crate::argv::asks_help(&["-h"]) && crate::argv::asks_help(&w(&["a", "--help"])));
        assert!(!crate::argv::asks_help(&["--", "-h"]) && !crate::argv::asks_help(&["help"]));
    }
}
