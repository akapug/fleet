//! The duty seam: the one way a duty crate plugs its handlers into the front (duty 1, docs/duty1-front.md "The duty
//! seam"). The front owns everything about a call but its body: the frame, the proof, the route's fields and proof
//! requirement, admission and the wait pool, the deadline, attempts and pages, and the words router that hands each
//! `cli.run` verb to the duty its ledger row names. A duty answers the ops the route table gives its number and the verbs
//! the CLI ledger gives it, and nothing else. It lives here, beneath both, because the front's binary links every duty
//! crate: a trait in the front would make each duty crate depend on the crate that depends on it.

use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

/// The op that carries the CLI's words (gen3 `cli.run`); the front routes it by its first words, not by the op.
pub const WORDS_OP: &str = "cli.run";

/// The one member of an answer whose duty wrote its data as JSON text, because the text's bytes are the contract: gen3's
/// key order and Python's escapes, which a `serde_json` map (sorted, unescaped) cannot keep, and which a client that prints
/// the raw data (`fleet chat meld contests --json`) shows. The front writes the text as the data, byte for byte
/// (fleetd-front wire.rs `encode`); a reader inside the process reads it back with [`plain`].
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

/// The member of an answer's data naming work its duty staged for that answer alone (gen3 fleetd/server.py:1368-1382, the
/// `_after` a hook body's result carries). The front takes it out before the write, writes the answer, and then hands it
/// back through [`Duty::settled`] saying whether the whole answer was written. The caller never sees it.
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
    /// The `cli.run` verbs this duty answers, each the first words of a CLI ledger row naming this duty (`q`,
    /// `capacity`). Such a call reaches `call` with op [`WORDS_OP`] and its `words` ([`Call::words`]).
    /// The caller-environment names this duty reads for one call (gen3 `ctx.peer_env`, fleetd/seats/ops.py `peer_facts`),
    /// and no other. The front reads only these from the kernel's peer, when it runs as the connection's uid, and hands
    /// them as the request's `env`, for any op this duty answers (cli.run's words, or a keyless op such as duty 2's
    /// `seat.restore`, which reads `env`'s presence as the front's proof of a same-uid caller); a route that asks for it
    /// names no `env` in its fields, so a client never sets it. Empty (the default) hands none.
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
    /// The classifier for `op`, when the route table marks it `writes_by_request` (one route, several verbs: gen3
    /// `Handler.writes`), and for [`WORDS_OP`] when this duty answers verbs. Every other route's answer is the table's
    /// `mutating`. No default: a duty that answers such an op and gives no classifier refuses the front's start, so a
    /// write can never silently skip the attempts memo that makes its retry join the first run.
    fn writes(&self, op: &str) -> Option<Writes>;
    /// Seal background admission before the front waits for anything. No I/O or joins here:
    /// `stop` may run late or be skipped, and must not extend this absolute deadline.
    fn closing(&self, _deadline: Instant) {}
    /// Stop what the duty runs on its own (a clock thread). The front calls it once, as it stops.
    fn stop(&self) {}
    /// The front is serving: its socket is bound and its phase says ready. A duty that held work back so the start
    /// never waits on it (a clock's first runs) starts it now. The front calls it once, right after it says ready.
    fn serving(&self) {}
    /// The work this duty staged under `token` (its answer's [`SETTLE`] member), once the front has tried to write that
    /// answer: `delivered` when the whole answer was written to the caller's socket, false when the write failed. That a
    /// write succeeded is not proof the caller read it, only the boundary gen3 settles at. Called at most once a token;
    /// an answer the front never wrote (past its deadline) is never settled, so a duty bounds what it holds.
    fn settled(&self, _token: &str, _delivered: bool) {}
    /// Whether the warm state this duty's answers read is loaded (its indexes and folds, saved across a restart and
    /// rebuilt only for what changed). The front asks after it says ready and marks its phase record `warm` once every
    /// duty says so (gen3 fleetd/ready.py `publish_warm`). A duty with no warm state is warm from its start.
    fn warm(&self) -> bool {
        true
    }
    /// The duty's long-lived in-memory structures, each with its entries, heap bytes and bound (the heap census the front
    /// writes every `fleetd.heap_census_s`). A duty that holds nothing between calls reports nothing. A reading takes
    /// the structure's lock only as long as it counts, and a heavy walk runs on the census thread, never a caller's.
    #[cfg(target_os = "linux")]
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

    /// The enrolled SEAT's stored label for `name` (casefold match; an identity with no seat_id is not a seat):
    /// Some(Some(label)), Some(None) when no seat has that name, None when the roster could not be read (UNKNOWN).
    /// gen3 `seatauth.enrolled_label`. The default answers from [`Roster::known`] for a roster that holds only seats.
    fn seat_label(&self, name: &str) -> Option<Option<String>> {
        self.known(name).map(|k| k.then(|| name.to_owned()))
    }

    /// Reconfirm the proved seat (including its label) for a queued identity-only read.
    /// This grants no mutation capability. A roster without the live binding cannot confirm it.
    fn current_seat(&self, _caller: &Value) -> bool { false }

    /// Whether `caller`, the row the front attested when the key proved itself, holds `capability` NOW, read from the
    /// live identity store in this call (gen3 `Store._authorize` inside the read's own transaction, `storage.py:720-755`):
    /// a key revoked, a session ended, an incarnation retired or a project moved to another team since the proof refuses
    /// `AUTH_DENIED`, before any answer. The row is never the authority. A roster with no live store refuses: fail closed.
    fn authorize(&self, caller: &Value, capability: &str) -> Result<(), Refusal> {
        self.with_authorized(caller, capability, &mut || {})
    }

    /// Current live, unrevoked identity row for `public_key_hex` from the live identity store, with its effective
    /// capabilities net of the live deny policy. `Ok(None)` when the key is unknown or revoked, or when no live identity
    /// store backs this roster (fail closed); `Err` when the store did not read, which decides nothing about the key.
    fn identity_by_key(&self, _public_key_hex: &str) -> Result<Option<Value>, Refusal> {
        Ok(None)
    }

    /// The authoritative domain id of the front / identity store serving this call, or None when no store-backed
    /// domain is attached to this roster.
    fn domain_id(&self) -> Option<String> {
        None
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

/// One call, as its duty sees it: the request without its transport members (`auth`, `pages`, `attempt`), the
/// caller the proof named, who the fleet knows by name, and when the caller stops waiting.
pub struct Call<'a> {
    pub op: &'a str,
    pub request: &'a Map<String, Value>,
    /// The proved caller's identity row (gen3's context), or None for an unauthenticated call.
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

    /// The seat the caller's key proves, by NAME: the identity row's `name`, held only beside a `seat_id` (gen3
    /// `context.get("name") if context.get("seat_id") else None`, fleetd/hooks/store/ops.py and taskread.py). The
    /// `seat_id` is the identity store's key for the seat, a fresh id (fleetd-seats identity/store/write.rs), never its
    /// name, so nothing keyed, labelled or authorized by seat reads it. A key with no seat (a unit's, an administrator's)
    /// proves none, and neither does a seat row with no name.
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

/// What a `cli.run` verb answers, in the shape gen3's client prints (client/cmd/fleet/seat.go `cliAnswer`): stdout
/// lines, stderr notes, and the exit code.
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

    /// gen3 `as_help` (fleetd/seats/verbs.py:110-122), which cli.run applies to every verb's answer whose words ask for
    /// help (ops.py:1242): asked-for help is not an error. A usage refusal (exit 2) becomes its text on stdout at exit 0:
    /// parse's own "<flag> asks for usage" words are dropped, a blank line or one ending in `:` goes, and a line carrying
    /// `usage:` keeps it and what follows. Any other answer, and any call that did not ask for help, is kept as it is.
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

/// gen3's `re.sub(r"\s*(?:--help|-h) asks for usage", "", line)`: every such phrase and the whitespace before it.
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

    /// gen3 fleetd/seats/verbs.py:110-122 `as_help` on the shapes it meets: a parse refusal, a multi-line usage, a line
    /// past which nothing is usage, an answer that is not exit 2, and a call that never asked.
    #[test]
    fn as_help_is_gen3s_reading_of_asked_for_help() {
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
