//! What a page shows a reader without a signed-in session: titles, names, states, counts and ages, and no words: of
//! a transcript, a command, a chat row, a task beyond its title, or a reason somebody gave. The rule is closed. A
//! text stays only under a name on SAFE; every other text goes, wherever it sits, so a new field is hidden until
//! somebody says it is a title. The data itself loses the words, after the hold and before the page is drawn. A
//! JSON answer needs a session, whole ([`refusal`]), but for the one probes read ([`PROBE`]).

use crate::backing::PageData;
use crate::http::HttpResponse;
use serde_json::{Map, Value};

/// Names under which a text is a title, a name, a state, an age or a line of the product itself. In order.
const SAFE: &[&str] = &[
    "account", "age", "caption", "cli", "cpu", "doc", "face", "gpu", "group", "heading", "kind", "kinds", "label", "last_turn",
    "last_used", "mode", "mood", "mount", "name", "p25", "p75", "path", "pillar", "plan", "project", "role", "size", "stage",
    "state", "status", "subject", "tip", "title", "track", "url",
];

/// Safe names that hold somebody's words in the rows of one list: a helper's task and title are its brief, a chosen option's label is
/// the owner's answer, a map region is named by the first line of what it holds, and one entry of a signed record is a command whole.
const WORDS_IN: &[(&str, &str)] = &[("agents", "task"), ("agents", "title"), ("options", "label"), ("record", "line"), ("record", "values"), ("regions", "name"), ("sent", "label"), ("verdict", "label")];

/// State lines the console makes itself, under a name that holds somebody's words elsewhere.
const STATES: &[(&str, &str)] = &[("bar", "text"), ("can_work", "text"), ("lands", "text"), ("record", "command"), ("signals", "signal")];

/// Names that hold somebody's words even where they hold only one: a one-word note is no state.
const WORDS: &[&str] = &[
    "answer", "ask", "because", "body", "comment", "comments", "content", "context", "description", "detail", "excerpt", "gist", "message",
    "messages", "next", "next_text", "note", "notes", "options", "output", "prompt", "prompts", "quotes", "reason", "result", "said",
    "snippet", "spoke", "stderr", "stdout", "summary", "text", "words",
    // A command and what it is started with.
    "agent_cmd", "argv", "cmd", "cmdline", "command", "commands", "launch_args", "launch_env", "post_cmd", "require_cmd",
];

/// Whether a value is text: more than one word, or a word in no ASCII. An id, a time, a path or a one-word state is none.
fn is_text(s: &str) -> bool {
    let s = s.trim();
    s.chars().any(|c| c.is_whitespace() || (!c.is_ascii() && c.is_alphanumeric()))
}

/// Text of this very field: its own, or in its list. What an object holds has names of its own.
fn has(v: &Value, test: fn(&str) -> bool) -> bool {
    match v {
        Value::String(s) => test(s),
        Value::Array(a) => a.iter().any(|v| has(v, test)),
        _ => false,
    }
}

fn hidden(parent: &str, key: &str, v: &Value) -> bool {
    if STATES.contains(&(parent, key)) { return false; }
    // A count under such a name says nothing: "last": 40, "comments": 3.
    if WORDS.contains(&key) || WORDS_IN.contains(&(parent, key)) { return v.is_object() || has(v, |s| !s.is_empty()); }
    is_text(key) || has(v, is_text) && SAFE.binary_search(&key).is_err()
}

/// The text without what it quotes: somebody's words, or a command in backticks. None when nothing changes. A quote that
/// is not closed on its line goes to the line's end.
fn without_quotes(s: &str) -> Option<String> {
    const OPEN: [char; 5] = ['"', '\u{201c}', '\'', '\u{2018}', '`'];
    if !s.contains(OPEN) { return None; }
    let (mut out, mut changed) = (String::with_capacity(s.len()), false);
    for line in s.split_inclusive('\n') {
        let mut rest = line;
        let mut before = ' ';
        while let Some((at, open)) = rest.char_indices().find(|&(i, c)| {
            // An apostrophe inside a word opens nothing.
            OPEN.contains(&c) && (c != '\'' || !rest[..i].chars().next_back().unwrap_or(before).is_alphanumeric())
        }) {
            let inner = &rest[at + open.len_utf8()..];
            let close = match open { '\u{201c}' => '\u{201d}', '\u{2018}' => '\u{2019}', c => c };
            let end = inner.char_indices().find(|&(i, c)| {
                c == close && (!matches!(close, '\'' | '\u{2019}') || !inner[i + c.len_utf8()..].starts_with(|n: char| n.is_alphanumeric()))
            }).map(|(i, _)| i);
            let quoted = &inner[..end.unwrap_or(inner.trim_end_matches('\n').len())];
            out.push_str(&rest[..at]);
            out.push(open);
            // One word in quotes is a name or a value.
            if quoted.split_whitespace().nth(1).is_some() { out.push('\u{2026}'); changed = true; } else { out.push_str(quoted); }
            rest = &inner[quoted.len()..];
            if end.is_some() { out.push(close); rest = &rest[close.len_utf8()..]; }
            before = close;
        }
        out.push_str(rest);
    }
    changed.then_some(out)
}

/// Judge every field by its own name, and by the list it is a row of only to hide more. True when something went.
fn pass(o: &mut Map<String, Value>, parent: &str) -> bool {
    let before = o.len();
    o.retain(|key, v| !hidden(parent, key, v));
    let mut hid = o.len() < before;
    for (key, v) in o.iter_mut() { hid |= inside(v, key); }
    hid
}

fn inside(v: &mut Value, key: &str) -> bool {
    match v {
        Value::Object(o) => pass(o, key),
        Value::Array(a) => a.iter_mut().fold(false, |hid, v| inside(v, key) | hid),
        Value::String(s) => without_quotes(s).map(|kept| *s = kept).is_some(),
        _ => false,
    }
}

/// Take the words off a page's data: its facts, and what the reason a source did not read quotes of it. The page then says
/// so ([`line`]). Returns true when any field or reason changed.
pub(crate) fn hide(data: &mut PageData) -> bool {
    // Health's reasons keep their number: each is a line it counts, and Home counts them before the words are off.
    let reasons = data.facts.get("reasons").and_then(Value::as_array).map(Vec::len);
    let mut hid = pass(&mut data.facts, "");
    if let Some(n) = reasons.filter(|_| !data.facts.contains_key("reasons")) {
        data.facts.insert("reasons".into(), vec![Value::from(""); n].into());
    }
    for why in data.sources.iter_mut().filter_map(|s| s.why.as_mut()) {
        if let Some(kept) = without_quotes(why) { *why = kept; hid = true; }
    }
    if hid { data.facts.insert("hidden".into(), Value::Bool(true)); }
    hid
}

/// `fleet seat check` is asked over the local socket by an agent, who needs each reason to mend a seat: it loses only what
/// the seat's agent said and what its helpers were told.
pub(crate) fn hide_said(data: &mut PageData) {
    fn forget(agents: Option<&mut Value>) {
        for helper in agents.and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
            helper.retain(|key, _| key != "task" && key != "title");
        }
    }
    for rec in data.facts.get_mut("records").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
        rec.remove("said");
        if let Some(mood) = rec.get_mut("mood").and_then(Value::as_object_mut) { mood.remove("said"); }
        forget(rec.get_mut("agents"));
        for swarm in rec.get_mut("swarms").and_then(Value::as_array_mut).into_iter().flatten() { forget(swarm.get_mut("agents")); }
    }
}

/// The one line that says why, where something was hidden.
pub(crate) fn line(data: &PageData) -> Option<&'static str> {
    data.facts.contains_key("hidden")
        .then_some(r#"<p class="sub">What was said, run and written is hidden here until you sign in: it can name private work.</p>"#)
}

/// What a request without a session gets where nothing may be told: every JSON answer, the change streams, the door's reads.
pub(crate) fn refusal() -> HttpResponse {
    HttpResponse::plain(401, "Sign in to read this: run fleet door on this computer, or sign in on your device.")
}

/// The page whose JSON answers without a session: the land's live probe, the staging fleet and the front's own checks read
/// `/health?format=json` for whether the console is up.
pub(crate) const PROBE: &str = "health";

/// What the probe gets: numbers and states, and none of the seats.
pub(crate) fn probe(data: &mut PageData) {
    data.facts.retain(|key, _| ["bars", "console", "degraded", "gauges"].contains(&key.as_str()));
    data.sources.clear();
}

/// The owner's session for the unit tests of pages: the cookie "fleet_owner=owner".
#[cfg(test)]
pub(crate) struct SignedIn;

#[cfg(test)]
impl crate::http::OwnerAuthority for SignedIn {
    fn valid_owner_session(&self, token: &str) -> bool { token == "owner" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn left(facts: Value) -> Value {
        let mut data = PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().unwrap().clone() };
        hide(&mut data);
        Value::Object(data.facts)
    }

    #[test]
    fn titles_states_counts_and_ages_stay_and_every_other_text_goes() {
        let got = left(json!({"rows": [{"id": "task/1", "title": "Fix the door", "state": "not read", "last_used": "2m ago", "n": 3, "at": "2026-12-22T13:00:00Z", "path": "/srv/x", "up": true,
            "why": "somebody wrote this", "came_later": "in words", "list": ["one", "two words"], "other": "\u{65e5}\u{672c}", "note": "one", "comments": 4, "a name in words": 1}]}));
        assert_eq!(got["rows"], json!([{"id": "task/1", "title": "Fix the door", "state": "not read", "last_used": "2m ago", "n": 3, "at": "2026-12-22T13:00:00Z", "path": "/srv/x", "up": true, "comments": 4}]));
        assert_eq!(got["hidden"], json!(true));
        assert_eq!(left(json!({"rows": [{"host": "n", "note": "", "text": null}]})), json!({"rows": [{"host": "n", "note": "", "text": null}]}), "nothing hidden, nothing said");
    }

    /// The list a row stands in never makes a field of it safe, whatever the list is called.
    #[test]
    fn a_row_is_judged_by_its_own_fields() {
        for list in ["projects", "sources", "faces", "edges", "title", "anything"] {
            let got = left(json!({list: [{"name": "x", "came_later": "in words"}]}));
            assert_eq!(got[list], json!([{"name": "x"}]), "{list}");
        }
        let got = left(json!({"closed": [{"title": "Which day?", "verdict": {"label": "Not on Monday, ever", "choice": "b"}, "sent": [{"label": "Not on Monday, ever", "at": 1}], "options": [{"key": "a", "label": "On Monday, then"}]}],
            "seats": [{"can_work": {"text": "can work now"}, "said": {"text": "w"}, "agents": [{"id": "h", "title": "read the plan"}]}], "regions": [{"name": "he said so", "count": 2}, {"name": "lanes"}]}));
        assert_eq!(got["closed"], json!([{"title": "Which day?", "verdict": {"choice": "b"}, "sent": [{"at": 1}], "options": [{"key": "a"}]}]));
        assert_eq!(got["seats"], json!([{"can_work": {"text": "can work now"}, "agents": [{"id": "h"}]}]));
        assert_eq!(got["regions"], json!([{"count": 2}, {}]));
    }

    #[test]
    fn why_a_source_did_not_read_keeps_no_word_it_met() {
        let why = "line 2: invalid type: string \"a word said\", expected a number";
        let mut data = PageData::unknown(crate::backing::SourceReport::unknown("asks", std::path::Path::new("/x"), true, why));
        hide(&mut data);
        assert_eq!(data.sources[0].why.as_deref(), Some("line 2: invalid type: string \"\u{2026}\", expected a number"));
        assert!(line(&data).is_some());
    }

    #[test]
    fn a_safe_name_is_on_one_list() {
        assert!(SAFE.windows(2).all(|w| w[0] < w[1]), "the list is looked up by halves");
        assert!(SAFE.iter().all(|name| !WORDS.contains(name)) && WORDS_IN.iter().all(|(_, name)| !WORDS.contains(name)));
    }

    #[test]
    fn quoted_words_and_commands_leave_a_text_and_the_rest_of_it_stays() {
        let cut = |s: &str| without_quotes(s).unwrap_or_else(|| s.to_owned());
        assert_eq!(cut("parked since noon"), "parked since noon");
        assert_eq!(cut("Sam said \u{201c}not today\u{201d}, then 'do it now' at the lead's desk"), "Sam said \u{201c}\u{2026}\u{201d}, then '\u{2026}' at the lead's desk");
        assert_eq!(cut("owner: \"it never ends\nnext line"), "owner: \"\u{2026}\nnext line");
        assert_eq!(cut("the owner's key \"console.port\" isn't set"), "the owner's key \"console.port\" isn't set");
        assert_eq!(cut("pid 9 `run --as me 'now'` is `busy`"), "pid 9 `\u{2026}` is `busy`");
    }
}
