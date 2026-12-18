
use crate::post::{dm as chat_dm, PostOptions};
use crate::rows::read_checked;
use crate::store::ChatStore;
use fleetd_infra::child::capped;
use fleetd_infra::fs::{chain, effective_settings_root, read_regular, shared_target, LockGuard};
use fleetd_infra::ledger::{Bounds, Fault, Ledger};
pub use fleetd_infra::ledger::Row;
use fleetd_infra::text::repr;
use fleetd_infra::time::{strict_ts_epoch, UtcTimestamp};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const DECISIONS_LEDGER: &str = "owner-decisions.jsonl";
pub const FILED_BY: &str = "filed_by";
pub const CLAIM: &str = "owner_push_claim";
pub const WITHDRAWN: &str = "withdrawn";
pub const DISMISSED: &str = "dismissed";
pub const ANSWERED: &str = "answered";
pub const OWNER: &str = "owner";
pub const CLOSED_SHOWN: usize = 8;
pub const DECISION_LOSS_WINDOW_S: f64 = 48.0 * 3600.0;
pub const MAX_OPTIONS: usize = 9;
/// A ledger read's tries when the causal chain moves under the cold verify: the first read plus two more, each a
/// `lock_poll` apart — a writer's seal lands well inside that, a chain that keeps moving does not.
const READ_VERIFY_ATTEMPTS: usize = 3;
/// Test seam for the read retry: called with the 1-based attempt number before each try, so a test can move the
/// chain at a deterministic boundary instead of racing a timer. Never set outside `#[cfg(test)]`.
#[cfg(test)]
type RetrySeam = std::sync::Mutex<Option<std::sync::Arc<dyn Fn(usize) + Send + Sync>>>;
#[cfg(test)]
static READ_RETRY_SEAM: RetrySeam = std::sync::Mutex::new(None);
pub const OWNER_DOORS: &str = "the owner's doors are the web queue (fleet web, the work tab) and his phone";
pub const REVISE_DOOR: &str = "the ASKER revises its own card; the owner says \"not yet\" with a comment, and another seat adds to the card with `fleet decide comment <id> <text>`";
pub const WITHDRAW_DOOR: &str = "the ASKER withdraws its own open card, and another seat adds to a card with `fleet decide comment <id> <text>`";
pub const ANSWER_DOOR: &str = "the seat a request card names answers it with `fleet decide answer <id> <choice>`; a card filed by a seat is the owner's to rule on, and its seat adds to it with `fleet decide comment <id> <text>`";
/// What a DM's failure says where no chat is bound (NoChat): the record is written, and the message is not.
pub const NO_CHAT: &str = "no chat store bound to this queue, so no DM was written";
/// Fallback refusal if the shipped settings catalog fails to load when judging a typed grant.
pub const GRANTS_NOT_BUILT: &str = "the shipped settings catalog could not be loaded to judge this typed grant; file the card without the `:: authorize` tail";
pub const CITATIONS_NOT_BUILT: &str = "not scanned: no clone under no project";
const REFUSAL_HEADS: [&str; 19] = [
    "no", "nope", "not", "never", "dont", "don't", "reject", "deny", "refuse", "veto", "block", "decline", "cancel", "defer",
    "later", "wait", "hold", "pass", "skip",
];

fn verdict_door() -> String {
    format!("A verdict on an owner decision card is the OWNER's ruling, and a seat never casts it; {OWNER_DOORS}. A seat adds to a card with `fleet decide comment <id> <text>`.")
}

fn file_door() -> String {
    format!("a request card is filed by the OWNER through his own door ({OWNER_DOORS}); a seat asks the owner with `fleet decide file`")
}

fn dismiss_door() -> String {
    format!("the OWNER sets a seat's card aside through his own door ({OWNER_DOORS}); the ASKER takes its own back with `fleet decide withdraw`")
}

// -- Python's readings of a row -----------------------------------------------------------------------------------------

/// A string member of a row, or "".
pub fn s<'a>(row: &'a Row, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Python's `str(row.get(key) or "")`.
pub fn sk(row: &Row, key: &str) -> String {
    if truthy(row.get(key)) {
        py(row.get(key))
    } else {
        String::new()
    }
}

/// Python's truth of a JSON value that may be absent: fleetd-infra's one copy.
pub use fleetd_infra::json::truthy_opt as truthy;

/// Python's `a or b` over two members.
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}

/// A value as Python's `%s` prints it.
pub fn py(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        other => pyrepr(other),
    }
}

/// A value as Python's `%r` prints it.
pub fn pyrepr(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => repr(s),
        Some(Value::Array(items)) => format!("[{}]", items.iter().map(|i| pyrepr(Some(i))).collect::<Vec<_>>().join(", ")),
        Some(Value::Object(o)) => {
            format!("{{{}}}", o.iter().map(|(k, v)| format!("{}: {}", repr(k), pyrepr(Some(v)))).collect::<Vec<_>>().join(", "))
        }
    }
}

/// A member that is an object, or an empty one (Python's `row.get(k) or {}`).
pub fn sub(row: &Row, key: &str) -> Row {
    match row.get(key) {
        Some(Value::Object(o)) => o.clone(),
        _ => Row::new(),
    }
}

fn obj(v: Value) -> Row {
    match v {
        Value::Object(o) => o,
        _ => Row::new(),
    }
}

/// The objects a list member holds (Python's `[x for x in row.get(k) or [] if isinstance(x, dict)]`).
pub fn objects(row: &Row, key: &str) -> Vec<Row> {
    match row.get(key) {
        Some(Value::Array(items)) => items.iter().filter_map(|i| i.as_object().cloned()).collect(),
        _ => Vec::new(),
    }
}

/// A card's options, each an object.
pub fn options(row: &Row) -> Vec<Row> {
    objects(row, "options")
}

/// A card the OWNER filed to a seat.
pub fn filed_by_owner(row: &Row) -> bool {
    s(row, FILED_BY) == OWNER
}

pub fn canonical(v: &str) -> Result<String, String> {
    crate::names::canonical(v).ok_or_else(|| "canonical recipient must be an exact seat token".into())
}

pub use crate::names::recipient_matches;

pub fn now_ts() -> String {
    iso(now())
}

fn now() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

fn iso(epoch: f64) -> String {
    UtcTimestamp::from_unix_parts(epoch.floor() as i64, 0).map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}

pub fn new_id() -> Result<String, String> {
    fleetd_infra::crypto::random_bytes::<4>()
        .map(|b| fleetd_infra::crypto::hex_encode(&b))
        .map_err(|e| format!("urandom: {e}"))
}

fn said(subject: &str, state: &str) -> String {
    format!("{subject}: already {state}: nothing was written and nobody was told")
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// -- the card's own readings --------------------------------------------------------------------------------------------

pub fn card_rev(row: &Row) -> Option<i64> {
    match row.get("rev") {
        None | Some(Value::Null) => Some(1),
        Some(Value::Number(n)) => n.as_i64().filter(|r| *r >= 1),
        _ => None,
    }
}

fn rev_word(rev: Option<i64>) -> String {
    rev.map_or("None".into(), |r| r.to_string())
}

pub fn claimed(r: &Row) -> bool {
    let (Some(claim), Some(stamp)) = (r.get(CLAIM).and_then(Value::as_str), r.get("owner_pushed_ts")) else {
        return false;
    };
    if !truthy(Some(stamp)) {
        return false;
    }
    let parts: Vec<&str> = claim.split('#').collect();
    parts.len() == 3 && Some(parts[0]) == stamp.as_str() && parts[1] == rev_word(card_rev(r))
}

pub fn pushed(r: &Row) -> bool {
    truthy(r.get("owner_pushed_ts")) && !claimed(r)
}

pub fn default_options() -> Vec<Value> {
    vec![
        json!({"key": "approve", "label": "Approve", "consequence": "proceed as proposed", "recommended": false}),
        json!({"key": "reject", "label": "Reject", "consequence": "do not proceed — the asker re-plans", "recommended": false}),
    ]
}

pub fn request_options() -> Vec<Value> {
    vec![
        json!({"key": "yes", "label": "Yes", "consequence": "it is done; the comment says how", "recommended": false}),
        json!({"key": "no", "label": "No", "consequence": "it will not be done; the comment says why", "recommended": false}),
    ]
}

/// Python's `str.splitlines()`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn parse_body(body: &str, max_options: usize) -> Result<(String, Vec<Value>), String> {
    let (mut context, mut opts): (Vec<&str>, Vec<Value>) = (Vec::new(), Vec::new());
    for line in splitlines(body) {
        let st = line.trim();
        if !st.starts_with('*') {
            if !opts.is_empty() && !st.is_empty() {
                return Err(format!("context must come BEFORE the option lines — {} follows an option", repr(&first_chars(st, 40))));
            }
            if opts.is_empty() {
                context.push(line);
            }
            continue;
        }
        let rec = st.starts_with("*!");
        let st = st[if rec { 2 } else { 1 }..].trim();
        let Some((label, consequence)) = st.split_once("::") else {
            return Err(format!("option {} has no `:: <consequence>` — every option names its one-line consequence, or the owner is left to reconstruct the trade-off the card exists to spell out", repr(&first_chars(st, 40))));
        };
        let (label, mut consequence) = (label.trim(), consequence.trim().to_owned());
        let mut authorize = None;
        let mut idx = consequence.len();
        loop {
            let cut = consequence[..idx].rfind("::");
            let grant = cut.map_or(consequence.as_str(), |c| &consequence[c + 2..]).trim().to_owned();
            let words: Vec<&str> = grant.split_whitespace().take(2).collect();
            if words.len() >= 2 && words[0] == "authorize" && words[1] == "settings" {
                authorize = Some(parse_grant(&grant).map_err(|why| format!("option {}: {why}", repr(label)))?);
                consequence = cut.map_or("", |c| &consequence[..c]).trim().to_owned();
                break;
            }
            match cut {
                None => break,
                Some(c) => idx = c,
            }
        }
        if label.is_empty() || consequence.is_empty() {
            return Err("option needs BOTH halves: `* <label> :: <one-line consequence>`".into());
        }
        let mut opt = obj(json!({"key": (opts.len() + 1).to_string(), "label": label, "consequence": consequence, "recommended": rec}));
        if let Some(fact) = authorize {
            opt.insert("authorize".into(), fact);
        }
        opts.push(Value::Object(opt));
    }
    let context = context.join("\n").trim().to_owned();
    if context.is_empty() {
        return Err("a card needs a CONTEXT paragraph (the body before any option lines) — a title alone makes the owner go find the story".into());
    }
    if opts.len() > max_options {
        return Err(format!("{} options — more than {max_options} is a questionnaire, not a decision", opts.len()));
    }
    if opts.iter().filter(|o| o["recommended"] == true).count() > 1 {
        return Err("at most ONE option may carry the `*!` recommend mark".into());
    }
    Ok((context, if opts.is_empty() { default_options() } else { opts }))
}

/// Python's `str.split(None, 4)`: at most four words, then the rest as it stands.
fn split5(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while out.len() < 4 && !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        out.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

fn parse_grant(spec: &str) -> Result<Value, String> {
    let words = split5(spec);
    if words.len() < 4 || words[0] != "authorize" || words[1] != "settings" || !["set", "revert"].contains(&words[2]) {
        return Err(format!("a grant is spelled `authorize settings set <key> <json>` or `authorize settings revert <key>`, not {}", repr(spec)));
    }
    let (action, key) = (words[2], words[3]);
    let mut fact = obj(json!({"kind": "settings", "action": action, "key": key}));
    if action == "set" {
        if words.len() != 5 {
            return Err("`authorize settings set <key> <json>` needs the value as its last word — what the card grants is exactly what a write may set".into());
        }
        let value: Value = fleetd_infra::json::decode(words[4].as_bytes())
            .map_err(|e| format!("the authorized value is not JSON ({e}): {}", repr(&first_chars(words[4], 60))))?;
        fact.insert("value".into(), value);
    } else if words.len() != 4 {
        return Err("`authorize settings revert <key>` takes no value — reverting names the key, never a replacement".into());
    }
    Ok(Value::Object(fact))
}

fn shipped_fleet_catalog() -> Option<&'static Row> {
    static CATALOG: OnceLock<Option<Row>> = OnceLock::new();
    CATALOG
        .get_or_init(|| {
            serde_json::from_str::<Value>(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))
                .ok()
                .and_then(|v| v.get("keys").and_then(Value::as_object).cloned())
        })
        .as_ref()
}

fn is_owner_only_setting(entry: &Row) -> bool {
    entry.get("owner_only").and_then(Value::as_bool) == Some(true)
        || entry
            .get("authority")
            .and_then(Value::as_object)
            .and_then(|a| a.get("act"))
            .and_then(Value::as_str)
            == Some("owner")
}

fn catalog_value_error(key: &str, value: &Value, entry: &Row) -> Option<String> {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "int" | "number" => {
            if kind == "int" && value.as_i64().is_none() && value.as_u64().is_none() {
                return Some(format!("{key} must be a whole number, not {}", pyrepr(Some(value))));
            }
            let Some(got) = value.as_f64().filter(|f| f.is_finite()) else {
                return Some(format!("{key} must be a finite number, not {}", pyrepr(Some(value))));
            };
            if let Some(min_v) = entry.get("min").filter(|v| !v.is_null()) {
                if min_v.as_f64().is_some_and(|floor| got < floor) {
                    return Some(format!("{key} {} is under its floor of {}", pyrepr(Some(value)), pyrepr(Some(min_v))));
                }
            }
            if let Some(max_v) = entry.get("max").filter(|v| !v.is_null()) {
                if max_v.as_f64().is_some_and(|ceil| got > ceil) {
                    return Some(format!("{key} {} is over its ceiling of {}", pyrepr(Some(value)), pyrepr(Some(max_v))));
                }
            }
            None
        }
        "bool" => (!value.is_boolean()).then(|| format!("{key} must be true or false, not {}", pyrepr(Some(value)))),
        "text" => match value.as_str() {
            Some(s) => {
                let empty_ok = entry.get("empty_ok").and_then(Value::as_bool) == Some(true)
                    || entry.get("default").and_then(Value::as_str).is_some_and(str::is_empty);
                (s.trim().is_empty() && !empty_ok).then(|| format!("{key} must be non-empty text"))
            }
            None => Some(format!("{key} must be text, not {}", pyrepr(Some(value)))),
        },
        "choice" => {
            let choices: Vec<&str> = entry
                .get("choices")
                .and_then(Value::as_array)
                .map(|xs| xs.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            match value.as_str() {
                Some(s) if choices.contains(&s) => None,
                _ => Some(format!("{key} must be one of {}, not {}", choices.join(", "), pyrepr(Some(value)))),
            }
        }
        "words" => {
            let Some(items) = value.as_array() else {
                return Some(format!("{key} must be a list of non-empty words, not {}", pyrepr(Some(value))));
            };
            let empty_ok = entry.get("empty_ok").and_then(Value::as_bool) == Some(true)
                || entry.get("default").and_then(Value::as_array).is_some_and(Vec::is_empty);
            if items.is_empty() && !empty_ok {
                return Some(format!("{key} must be a non-empty list of words"));
            }
            for item in items {
                if !item.as_str().is_some_and(|s| !s.trim().is_empty()) {
                    return Some(format!("{key} words must be non-empty strings, not {}", pyrepr(Some(item))));
                }
            }
            None
        }
        "ranks" => (!value.is_object()).then(|| format!("{key} must be a rank map, not {}", pyrepr(Some(value)))),
        _ => Some(format!("{key} has unsupported catalog type {}", repr(kind))),
    }
}

fn authorize_field_error(authorize: &Value, catalog: &Row) -> Option<String> {
    let Some(auth) = authorize.as_object() else {
        return Some(format!("authorize is a typed fact dict, not {}", pyrepr(Some(authorize))));
    };
    let action = auth.get("action").and_then(Value::as_str).unwrap_or("");
    let key = auth.get("key").and_then(Value::as_str);
    if auth.get("kind").and_then(Value::as_str) != Some("settings") || !matches!(action, "set" | "revert") || key.is_none() {
        return Some(format!("authorize needs kind 'settings', action set/revert and a key — got {}", pyrepr(Some(authorize))));
    }
    let key = key.expect("checked above");
    let Some(entry) = catalog.get(key).and_then(Value::as_object) else {
        return Some(format!("authorize names no settings key: {}", repr(key)));
    };
    if !is_owner_only_setting(entry) {
        return Some(format!(
            "authorize names {}, which is not an owner-only settings key — only an owner-only key's write needs his ruling (settings' owner_only flag names them)",
            repr(key)
        ));
    }
    if action == "set" {
        let Some(value) = auth.get("value") else {
            return Some(format!("`authorize settings set {key} <value>` grants nothing without the value"));
        };
        if let Some(why) = catalog_value_error(key, value, entry) {
            return Some(format!("the authorized value cannot ever be written: {why}"));
        }
    } else if auth.contains_key("value") {
        return Some(format!("`authorize settings revert {key}` carries no value — reverting names the key, never a replacement"));
    }
    None
}

fn grant_error(options: &[Value]) -> Option<String> {
    for o in options.iter().filter_map(Value::as_object) {
        let Some(authorize) = o.get("authorize") else { continue };
        let label = py(o.get("label"));
        let folded = label.trim().to_lowercase();
        let head = folded.split(|c: char| c.is_whitespace() || c == '(').next().unwrap_or("");
        let head = head.trim_matches(['!', '"', '\'', '(', ')', ',', '.', ':', ';', '?']);
        if REFUSAL_HEADS.contains(&head) {
            return Some(format!("option {} is refusal-labelled but carries an authorize grant — the label and the grant must agree: only an affirmative option may mint the write", repr(&label)));
        }
        let Some(catalog) = shipped_fleet_catalog() else {
            return Some(format!("option {}: {GRANTS_NOT_BUILT}", repr(&label)));
        };
        if let Some(why) = authorize_field_error(authorize, catalog) {
            return Some(format!("option {}: {why}", repr(&label)));
        }
    }
    None
}

pub const OWN_WORDS: &str = "own-words";

/// What an [`OWN_WORDS`] verdict picks. Read before the card's options, so an option that borrows the word can never
/// mint its grant from a typed answer.
fn own_words(comment: &str) -> Result<Row, Refused> {
    if comment.trim().is_empty() {
        return Err(Refused::No("an answer in your own words needs the words. Nothing was recorded".into()));
    }
    Ok(obj(json!({"key": OWN_WORDS, "label": "Answered in own words", "consequence": "the comment that follows is the answer"})))
}

pub fn pick(row: &Row, choice: &str) -> Option<Row> {
    let want = choice.trim();
    let opts = options(row);
    opts.iter()
        .find(|o| py(o.get("key")) == want)
        .or_else(|| opts.iter().find(|o| py(o.get("label")).to_lowercase() == want.to_lowercase()))
        .cloned()
}

fn option_choices(row: &Row) -> String {
    options(row).iter().map(|o| format!("{} ({})", py(o.get("key")), py(o.get("label")))).collect::<Vec<_>>().join(", ")
}

fn no_option(row: &Row, rid: &str, choice: &str) -> String {
    format!("choice {} matches no option on card {rid} — one of: {}", repr(choice), option_choices(row))
}

fn closed_text(r: &Row, kind: &str, default_by: Option<&Value>) -> String {
    let c = sub(r, kind);
    format!(
        "card {} was {kind} by {} at {} ({}), so it no longer needs an answer. Nothing was recorded",
        py(r.get("id")),
        py(or(c.get("by"), default_by)),
        py(or(c.get("ts"), r.get("last_updated"))),
        py(or(c.get("because"), Some(&json!("no reason recorded"))))
    )
}

fn withdrawn_text(r: &Row) -> String { closed_text(r, WITHDRAWN, r.get("asker")) }
fn dismissed_text_refusal(r: &Row) -> String { closed_text(r, DISMISSED, Some(&json!(OWNER))) }

fn already_closed(r: &Row, rid: &str, kind: &str, default_by: Option<&Value>) -> Refused {
    let c = sub(r, kind);
    let state = format!("{kind} (by {} at {})", py(or(c.get("by"), default_by)), py(or(c.get("ts"), r.get("last_updated"))));
    same(&format!("card {rid}"), &state)
}

fn arr_of(r: &Row, key: &str) -> Vec<Value> {
    match r.get(key) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

fn trim_refs(refs: &[String]) -> Vec<&str> {
    refs.iter().map(|r| r.trim()).filter(|r| !r.is_empty()).collect()
}

fn goal_criteria_refusal(r: &Row, rid: &str) -> Result<(), Refused> {
    if carries_goal_criteria(r) {
        return Err(Refused::No(format!(
            "card {rid} carries a goal's criteria (refs: {}), and the goal reads it. Change the goal with `fab goal revise`. Nothing was recorded",
            refs_of(r).join(" ")
        )));
    }
    Ok(())
}

fn check_title_context(kind: &str, title: &str, context: &str) -> Result<String, String> {
    let title = collapse(title);
    if title.is_empty() {
        return Err(format!("a {kind} card needs a title"));
    }
    if context.trim().is_empty() {
        return Err(format!("a {kind} card needs its context paragraph"));
    }
    Ok(title)
}

fn closed_refusal(r: &Row) -> Option<Refused> {
    match s(r, "status") {
        WITHDRAWN => Some(Refused::Withdrawn(withdrawn_text(r))),
        DISMISSED => Some(Refused::Dismissed(dismissed_text_refusal(r))),
        _ => None,
    }
}

fn carries_goal_criteria(r: &Row) -> bool {
    refs_of(r).iter().any(|x| x.starts_with("goal-criteria:"))
}

fn refs_of(r: &Row) -> Vec<String> {
    refs_list(r.get("refs"))
}

fn verdict_author(r: &Row, cards: &Cards) -> Option<String> {
    let v = sub(r, "verdict");
    let by = v.get("by");
    (truthy(by) && !cards.is_owner(&py(by))).then(|| py(by))
}

fn decision_dm(mut head: String, id: &str, sub_row: &Row) -> String {
    if truthy(sub_row.get("comment")) {
        head.push_str(&format!(". {}", py(sub_row.get("comment"))));
    }
    head + &format!(" — full card: fleet decide show {id}")
}

/// A limited door, not a grant. Check the original typed fields, not the
/// simplified options shown to the browser. Legacy decisions may have no kind.
pub const WINDOW_DOOR: &str = "from an approved window";
pub const WINDOW_REFUSAL: &str = "Press this on your phone or laptop. This window cannot grant authority.";

fn everyday_card(row: &Row) -> bool {
    let ordinary = |r: &Row| {
        ["authorize", "grant", "grants", "permission"].iter().all(|k| r.get(*k).is_none_or(Value::is_null))
            && ["kind", "action_kind", "card_kind", "decision_kind", "action", "grant_kind"].iter().all(|k| {
                r.get(*k).is_none_or(|v| v.is_null() || matches!(v.as_str(), Some("decision" | "ordinary" | "answer")))
            })
    };
    ordinary(row) && row.get("options").and_then(Value::as_array)
        .is_some_and(|opts| !opts.is_empty() && opts.iter().all(|o| o.as_object().is_some_and(ordinary)))
}

fn verdict_text(r: &Row, author: Option<&str>) -> String {
    let v = sub(r, "verdict");
    let id = py(r.get("id"));
    let ruled = v.get("rev").and_then(Value::as_i64).filter(|n| *n > 1);
    let head = format!(
        "[decision {id}] verdict{} on {}{}: {} — {}",
        author.map_or(String::new(), |a| format!(" by {a}")),
        pyrepr(r.get("title")),
        ruled.map_or(String::new(), |n| format!(" (rev {n})")),
        py(v.get("label")),
        py(v.get("consequence"))
    );
    let head = if s(&v, "door") == WINDOW_DOOR { format!("[{WINDOW_DOOR}] {head}") } else { head };
    decision_dm(head, &id, &v)
}

fn decision_recent(r: &Row, now: f64) -> bool {
    strict_ts_epoch(&closed_ts(r)).is_some_and(|then| now - then <= DECISION_LOSS_WINDOW_S)
}

fn request_text(r: &Row) -> String {
    let id = py(r.get("id"));
    format!(
        "[decision {id}] the owner asks {} — answer it as its seat: fleet decide answer {id} <choice> ({}). Full card: fleet decide show {id}",
        pyrepr(r.get("title")),
        option_choices(r)
    )
}

fn answer_text(r: &Row) -> String {
    let a = sub(r, "answer");
    let id = py(r.get("id"));
    let head = format!(
        "[decision {id}] {} answered {}: {} — {}",
        py(or(a.get("by"), Some(&json!("a seat")))),
        pyrepr(r.get("title")),
        py(a.get("label")),
        py(a.get("consequence"))
    );
    decision_dm(head, &id, &a)
}

fn dismissed_text(r: &Row) -> String {
    let d = sub(r, DISMISSED);
    let id = py(r.get("id"));
    format!(
        "[decision {id}] the owner set your card {} aside: {} — nothing is needed; file a new card if it still matters (fleet decide show {id} reads it as dismissed)",
        pyrepr(r.get("title")),
        py(or(d.get("because"), Some(&json!("no reason recorded"))))
    )
}

fn cites(text: &str) -> Vec<String> {
    let edge = |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'));
    text.match_indices("decide:")
        .filter_map(|(at, _)| {
            let id = text.get(at + 7..at + 15)?;
            (edge(text[..at].chars().next_back())
                && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && edge(text[at + 15..].chars().next()))
            .then(|| id.to_owned())
        })
        .collect()
}

pub fn close_tail(row: &Row) -> String {
    let cited = refs_list(row.get("cited_by"));
    let mut tail = if !cited.is_empty() {
        format!(" — cited by {}: update each to this answer by {}", cited.join(", "), py(or(row.get("update_due"), Some(&json!("now")))))
    } else if truthy(row.get("cited_scan")) {
        format!(" — citations {}", py(row.get("cited_scan")))
    } else if row.contains_key("cited_by") {
        format!(" — no doc or card cites decide:{}", py(row.get("id")))
    } else {
        return String::new();
    };
    if truthy(row.get("cited_scan")) && !cited.is_empty() {
        tail.push_str(&format!(" ({})", py(row.get("cited_scan"))));
    }
    tail
}

fn refs_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(c)) => c.iter().map(|x| py(Some(x))).collect(),
        _ => Vec::new(),
    }
}

// -- the ports: the ledger fold, the chat, the author ---------------------------------------------------------------------

pub struct Book {
    path: PathBuf,
    bounds: Bounds,
    cards: bool,
    web_read_bytes: Option<usize>,
    ledger: Option<Ledger>,
    pub rows: HashMap<String, Row>,
}

impl Book {
    pub fn new(path: PathBuf, bounds: Bounds, cards: bool) -> Book {
        Book { path, bounds, cards, web_read_bytes: None, ledger: None, rows: HashMap::new() }
    }

    pub fn path(&self) -> String {
        self.path.display().to_string()
    }

    pub fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = bounds;
        if let Some(ledger) = self.ledger.as_mut() {
            ledger.set_bounds(bounds);
        }
    }

    /// Web folds require valid complete JSON lines and cap the whole ledger, including on a cold open.
    pub fn set_web_read_bytes(&mut self, max_bytes: usize) {
        if self.web_read_bytes.is_none() {
            self.ledger = None;
        }
        self.web_read_bytes = Some(max_bytes);
    }

    fn ledger(&mut self, max_bytes: Option<usize>) -> Result<&mut Ledger, Fault> {
        if self.ledger.is_none() {
            self.ledger = Some(Ledger::open_bounded(self.path.clone(), self.bounds, max_bytes)?);
        }
        Ok(self.ledger.as_mut().expect("opened above"))
    }

    pub fn read(&mut self) -> Result<(), String> {
        let path = self.path();
        let cards = self.cards;
        let max_bytes = self.web_read_bytes;
        // A writer seals `<ledger>.chain` while this read's cold verify checks it, and the verify's closing compare
        // then reads a chain that moved under it ("causal chain changed during verification"): the append's race,
        // not a torn ledger. The read re-proves the whole seal+ledger a bounded few times — `lock_poll` apart, the
        // cadence the ledger's own waits poll at — before it says "cannot read"; a chain that keeps moving, or is
        // really torn, still refuses once the bound is spent.
        let mut fault = Fault::Read(String::new());
        for attempt in 0..READ_VERIFY_ATTEMPTS {
            #[cfg(test)]
            if let Some(hook) = READ_RETRY_SEAM.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                hook(attempt + 1);
            }
            if attempt > 0 {
                std::thread::sleep(self.bounds.lock_poll);
            }
            let read = self.ledger(max_bytes).and_then(|l| match max_bytes {
                Some(limit) => l.read_bounded_jsonl(limit),
                None => l.read(),
            });
            match read {
                Ok(tail) => {
                    if tail.reset {
                        self.rows.clear();
                    }
                    for row in tail.rows.into_iter().flatten() {
                        let kind = row.get("kind");
                        if cards && !(matches!(kind, None | Some(Value::Null)) || kind.and_then(Value::as_str) == Some("decision")) {
                            continue;
                        }
                        let id = match row.get("id") {
                            None | Some(Value::Null) => continue,
                            Some(id) => py(Some(id)),
                        };
                        self.rows.insert(id, row);
                    }
                    return Ok(());
                }
                Err(f @ Fault::Read(_)) => fault = f,
                Err(f) => return Err(unreadable(&path, f)),
            }
        }
        Err(unreadable(&path, fault))
    }

    pub fn lock(&mut self) -> Option<LockGuard> {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        // The web fold's existing-card arms then do their bounded read under this lock.
        chain::lock(&self.path, Instant::now() + self.bounds.lock_wait, self.bounds.lock_poll).ok()
    }

    /// Append one whole row. The seat fold catches up eagerly; the web fold catches up at its next bounded read.
    pub fn append(&mut self, row: &Row) -> bool {
        let written = self.ledger(None).and_then(|l| l.append(row)).is_ok();
        // A successful append can grow the log past the web read ceiling. It was still written.
        written && (self.web_read_bytes.is_some() || self.read().is_ok())
    }

    pub fn append_locked(&mut self, row: &Row) -> bool {
        match self.lock() {
            Some(_held) => self.append(row),
            None => false,
        }
    }
}

fn unreadable(path: &str, fault: Fault) -> String {
    match fault {
        Fault::Read(why) => format!("cannot read {path}: {why}"),
        Fault::NotPrivate => format!("cannot read {path}: not a private regular file"),
        other => format!("cannot read {path}: {other:?}"),
    }
}

pub trait Chat: Send + Sync {
    /// Write a DM from `sender` to `to`: its row id, or why not.
    fn dm(&self, to: &str, text: &str, sender: &str) -> Result<String, String>;
    /// Post a verified dispatch to its pair room; only a confirmed id can mark it delivered.
    fn dispatch_ask(&self, _room: &str, _text: &str, _key: &str) -> Result<String, String> {
        Err(NO_CHAT.into())
    }
    /// Dispatches are verified machine rows, never a plain DM using a subsystem name.
    fn dispatch_notice(&self, _to: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err(NO_CHAT.into())
    }
    fn dm_present(&self, to: &str, id: &str) -> Option<bool>;
}

/// No chat bound: every DM fails by name, and no DM's presence can be read.
pub struct NoChat;

impl Chat for NoChat {
    fn dm(&self, _to: &str, _text: &str, _sender: &str) -> Result<String, String> {
        Err(NO_CHAT.into())
    }

    fn dm_present(&self, _to: &str, _id: &str) -> Option<bool> {
        None
    }
}

pub struct StoreChat {
    chat_dir: PathBuf,
    state_root: PathBuf,
    settings_root: Option<PathBuf>,
}

impl StoreChat {
    pub fn new(chat_dir: &Path, state_root: &Path) -> StoreChat {
        StoreChat { chat_dir: chat_dir.to_path_buf(), state_root: state_root.to_path_buf(), settings_root: None }
    }

    /// Bind the estate's `_global` settings root onto the underlying `ChatStore`.
    pub fn with_settings_root(mut self, settings_root: &Path) -> StoreChat {
        self.settings_root = Some(settings_root.to_path_buf());
        self
    }

    fn store(&self) -> ChatStore {
        let store = ChatStore::new(&self.chat_dir, &self.state_root);
        match &self.settings_root {
            Some(root) => store.with_settings_root(root),
            None => store,
        }
    }
}

impl Chat for StoreChat {
    fn dm(&self, to: &str, text: &str, sender: &str) -> Result<String, String> {
        let store = self.store();
        let (_, row) = chat_dm(&store, to, sender, text, &PostOptions::default()).map_err(|e| e.to_string())?;
        Ok(row.id.unwrap_or_default())
    }

    fn dispatch_ask(&self, room: &str, text: &str, key: &str) -> Result<String, String> {
        let store = self.store();
        let seed = crate::agreement::load_machine_seed(&store).map_err(|e| e.to_string())?;
        crate::post::machine_row(&store, room, "dispatches", text, seed.as_ref(), Some(key))
            .map_err(|e| e.to_string())?.id.filter(|id| !id.is_empty()).ok_or_else(|| "no dispatch receipt".into())
    }

    fn dispatch_notice(&self, to: &str, text: &str, key: &str) -> Result<(), String> {
        let store = self.store();
        let target = store.resolve_dm_target(&crate::store::dm_room(to)).map_err(|e| e.to_string())?;
        let seed = crate::agreement::load_machine_seed(&store).map_err(|e| e.to_string())?;
        crate::post::machine_row(&store, &target, "dispatches", text, seed.as_ref(), Some(key))
            .map(drop).map_err(|e| e.to_string())
    }

    fn dm_present(&self, to: &str, id: &str) -> Option<bool> {
        if to.is_empty() || id.is_empty() {
            return Some(false);
        }
        let store = self.store();
        let Ok(target) = store.resolve_dm_target(&crate::store::dm_room(to)) else {
            return None;
        };
        let checked = read_checked(&store, &target);
        if checked.fault.is_some() {
            return None;
        }
        Some(!checked.matching(id).is_empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum By<'a> {
    Owner(&'a str),
    Seat(&'a str),
    Nobody,
}

impl<'a> By<'a> {
    /// The seat a call's key proved, or nobody.
    pub fn seat(name: Option<&'a str>) -> By<'a> {
        name.map_or(By::Nobody, By::Seat)
    }
}

/// Why an arm wrote nothing.
#[derive(Debug)]
pub enum Refused {
    No(String),
    Unavailable(String),
    Same(String),
    Stale(String, i64),
    Withdrawn(String),
    Dismissed(String),
}

impl Refused {
    pub fn text(&self) -> &str {
        match self {
            Refused::No(t) | Refused::Unavailable(t) | Refused::Same(t) | Refused::Stale(t, _) | Refused::Withdrawn(t) | Refused::Dismissed(t) => t,
        }
    }
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused::No(why)
    }
}

fn same(subject: &str, state: &str) -> Refused {
    Refused::Same(said(subject, state))
}

fn author_error(e: &str) -> &str {
    e.trim_end_matches(['.', ' '])
}

// -- the queue --------------------------------------------------------------------------------------------------------

pub struct Cards {
    pub book: Book,
    owner_names: BTreeSet<String>,
    pub max_options: usize,
    /// `owner_asks.enabled`: whether a close records what cites the card.
    pub citations: bool,
    /// `owner_asks.update_due_h`: the hours a citer has to follow a close.
    pub citation_due_h: u64,
}

impl std::fmt::Debug for Cards {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cards").field("ledger", &self.book.path).field("owner_names", &self.owner_names).finish()
    }
}

impl Cards {
    /// The card ledger at `path`, opened on its first read; the owner's names are the word owner alone until set.
    pub fn new(path: PathBuf, bounds: Bounds) -> Cards {
        Cards {
            book: Book::new(path, bounds, true),
            owner_names: BTreeSet::new(),
            max_options: MAX_OPTIONS,
            citations: true,
            citation_due_h: 24,
        }
    }

    pub fn set_owner_names<I: IntoIterator<Item = String>>(&mut self, names: I) {
        self.owner_names = names.into_iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect();
    }

    pub fn is_owner(&self, name: &str) -> bool {
        let s = name.trim().to_lowercase();
        !s.is_empty() && (s == OWNER || self.owner_names.contains(&s))
    }

    pub fn owner_name(&self) -> String {
        self.owner_names.iter().next().cloned().unwrap_or_else(|| OWNER.to_owned())
    }

    pub fn author(&self, by: By<'_>, act: &str) -> Result<(String, Option<String>), String> {
        match by {
            By::Owner(door) => Ok((OWNER.to_owned(), Some(door.to_owned()))),
            By::Seat(name) if self.is_owner(name) => Err(format!(
                "refusing to {act}: this agent session is rostered under the owner's own name {}, and an agent never writes in his voice. Run it from a seat with its own FLEET_CHAT_NAME",
                repr(name)
            )),
            By::Seat(name) => Ok((name.to_owned(), None)),
            By::Nobody => Err("author UNKNOWN — no seat key was proved on this call. Nothing was written".into()),
        }
    }

    pub fn waiting_on_him(&mut self) -> usize {
        let _ = self.book.read();
        self.book.rows.values().filter(|r| s(r, "status") == "open" && !filed_by_owner(r)).count()
    }

    fn locked<T>(
        &mut self,
        rid: &str,
        what: &str,
        write: impl FnOnce(&mut Cards, Row) -> Result<T, Refused>,
    ) -> Result<T, Refused> {
        let path = self.book.path();
        let Some(_held) = self.book.lock() else {
            return Err(Refused::No(format!("ledger unwritable ({path}) — {what} NOT recorded")));
        };
        self.book.read().map_err(|why| {
            let text = format!("decision ledger unavailable: {why}");
            if self.book.web_read_bytes.is_some() { Refused::Unavailable(text) } else { Refused::No(text) }
        })?;
        let Some(r) = self.book.rows.get(rid).cloned() else {
            return Err(Refused::No(format!("no such decision card: {rid} (fleet decide list)")));
        };
        write(self, r)
    }

    fn put(&mut self, row: &Row, what: &str) -> Result<(), Refused> {
        if self.book.append(row) {
            Ok(())
        } else {
            Err(Refused::No(format!("ledger unwritable ({}) — {what} NOT recorded", self.book.path())))
        }
    }

    fn require_owner_door(&self, by: By<'_>, act: &str, refuse_act: &str, door_msg: &str) -> Result<(String, String), String> {
        let (author, door) = self.author(by, act).map_err(|e| format!("{}. {door_msg}", author_error(&e)))?;
        let Some(door) = door else {
            return Err(format!("refusing to {refuse_act} as {}. {door_msg}", repr(&author)));
        };
        Ok((author, door))
    }

    fn seat_or_owner(&self, by: By<'_>, act: &str, door_msg: &str) -> Result<(bool, String), Refused> {
        if matches!(by, By::Owner(_)) {
            return Ok((true, OWNER.to_owned()));
        }
        Ok((false, self.author(by, act).map_err(|e| format!("{}. {door_msg}.", author_error(&e)))?.0))
    }

    pub fn file_decision(
        &mut self,
        title: &str,
        context: &str,
        options: Vec<Value>,
        asker: &str,
        refs: Vec<String>,
        source: Option<String>,
    ) -> Result<Row, String> {
        let title = check_title_context("decision", title, context)?;
        let asker = asker.trim().trim_start_matches('@');
        if asker.is_empty() {
            return Err("a decision card needs --asker <seat> — the verdict's return address".into());
        }
        if let Err(why) = canonical(asker) {
            return Err(format!("asker {} is not a deliverable seat address — {why} (1-64 chars of [A-Za-z0-9._-], the exact seat token)", repr(asker)));
        }
        if self.is_owner(asker) {
            return Err(format!("asker {} is one of the owner's own names — the asker is the SEAT the verdict returns to; filed under his name, the card would announce itself in his voice and DM his ruling back to himself", repr(asker)));
        }
        if let Some(why) = grant_error(&options) {
            return Err(why);
        }
        let options = if options.is_empty() { default_options() } else { options };
        let ts = now_ts();
        let row = obj(json!({
            "id": new_id()?, "ts": ts, "kind": "decision", "title": title, "context": context.trim(), "options": options,
            "asker": asker, "refs": trim_refs(&refs),
            "source": source.unwrap_or_else(|| "cli".into()), "status": "open", "verdict": null, "comments": [],
            "owner_pushed_ts": null, "delivered_ref": null, "last_updated": ts, "rev": 1, "revisions": [], "rev_ts": ts,
            "answering_comment_ts": null, CLAIM: null,
        }));
        if !self.book.append_locked(&row) {
            return Err(format!("ledger unwritable ({}) — card NOT recorded", self.book.path()));
        }
        Ok(row)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn file_request(
        &mut self,
        chat: &dyn Chat,
        title: &str,
        context: &str,
        options: Option<Vec<Value>>,
        to: &str,
        by: By<'_>,
        refs: Vec<String>,
    ) -> Result<(Row, Option<String>), String> {
        let _ = self.require_owner_door(by, "file a request card", "file a request card", &file_door())?;
        let title = check_title_context("request", title, context)?;
        let to = to.trim().trim_start_matches('@');
        if to.is_empty() {
            return Err("a request card needs the seat it is filed to (to <seat>)".into());
        }
        if let Err(why) = canonical(to) {
            return Err(format!("to {} is not a deliverable seat address — {why} (1-64 chars of [A-Za-z0-9._-], the exact seat token)", repr(to)));
        }
        if self.is_owner(to) {
            return Err(format!("refusing to file a request card to {}: a request returns from another seat, and that is one of his own names", repr(to)));
        }
        let options = options.filter(|o| !o.is_empty()).unwrap_or_else(request_options);
        if options.iter().any(|o| o.get("authorize").is_some_and(Value::is_object)) {
            return Err("a request card the owner files to a seat carries no typed grant: a seat's answer mints nothing (typed grants on cards are owner-deferred)".into());
        }
        let ts = now_ts();
        let owner = self.owner_name();
        let row = obj(json!({
            "id": new_id()?, "ts": ts, "kind": "decision", "title": title, "context": context.trim(), "options": options,
            "asker": owner, "to": to, FILED_BY: OWNER, "refs": trim_refs(&refs), "source": "web",
            "status": "open", "verdict": null, "comments": [], "owner_pushed_ts": ts, CLAIM: null, "delivered_ref": null,
            "last_updated": ts, "rev": 1, "revisions": [], "rev_ts": ts, "answering_comment_ts": null,
        }));
        if !self.book.append_locked(&row) {
            return Err(format!("ledger unwritable ({}) — card NOT recorded", self.book.path()));
        }
        let problem = chat.dm(to, &request_text(&row), &owner).err().map(|e| {
            format!("the card is on the ledger, but telling {to} failed: {e} — it reads it at its next inbox (fleet decide show {})", s(&row, "id"))
        });
        Ok((row, problem))
    }

    pub fn decide(&mut self, rid: &str, choice: &str, comment: &str, by: By<'_>, rev: Option<i64>) -> Result<Row, Refused> {
        let (author, door) = self.require_owner_door(by, "cast a verdict", "cast a verdict", &verdict_door())?;
        self.locked(rid, "verdict", |cards, r| {
            // The writer lock covers classification, revision check and append.
            if door == WINDOW_DOOR && !everyday_card(&r) {
                return Err(Refused::No(WINDOW_REFUSAL.to_owned()));
            }
            if filed_by_owner(&r) {
                return Err(Refused::No(format!("card {rid} is a request you filed to {}, and its answer is that seat's; edit or withdraw it, and answer a card filed to you. Nothing was recorded", py(or(r.get("to"), Some(&json!("a seat")))))));
            }
            if let Some(closed) = closed_refusal(&r) {
                return Err(closed);
            }
            if s(&r, "status") != "open" {
                let v = sub(&r, "verdict");
                return Err(Refused::No(format!("card {rid} already decided ({}) — the ruling stands; comment on it or file a new card", py(or(v.get("label"), v.get("choice"))))));
            }
            let Some(now_rev) = card_rev(&r) else {
                return Err(Refused::No(format!("card {rid} carries an unreadable revision number ({}) — no verdict can say which text it approves, so none is recorded", pyrepr(r.get("rev")))));
            };
            let seen = rev.unwrap_or(1);
            if seen != now_rev {
                let after = if truthy(r.get("answering_comment_ts")) { " (revised after your comment)" } else { "" };
                return Err(Refused::Stale(format!("card {rid} changed since you read it: you ruled on rev {seen}, and it now reads rev {now_rev}{after}; reload the queue and read rev {now_rev} before you rule. Nothing was recorded"), now_rev));
            }
            let opt = if choice.trim() == OWN_WORDS {
                own_words(comment)?
            } else {
                pick(&r, choice).ok_or_else(|| Refused::No(no_option(&r, rid, choice)))?
            };
            let ts = now_ts();
            let mut verdict = obj(json!({
                "choice": opt.get("key"), "label": opt.get("label"), "consequence": opt.get("consequence"),
                "comment": comment.trim(), "by": author, "door": door, "ts": ts, "rev": now_rev,
            }));
            if let Some(Value::Object(grant)) = opt.get("authorize") {
                let mut fact = grant.clone();
                fact.insert("card".into(), json!(rid));
                verdict.insert("authorize".into(), Value::Object(fact));
            }
            let mut row = r;
            row.insert("verdict".into(), Value::Object(verdict));
            row.insert("status".into(), json!("decided"));
            row.insert("last_updated".into(), json!(ts));
            cards.put(&row, "verdict")?;
            Ok(row)
        })
    }

    fn close_fields(&mut self, rid: &str) -> Row {
        if !self.citations || self.book.read().is_err() {
            return Row::new();
        }
        let Some(card) = self.book.rows.get(rid) else {
            return Row::new();
        };
        let asker = s(card, "asker").to_owned();
        let (mut found, scan_why) = match self.book.path.parent() {
            Some(global_dir) => cite_project_docs(global_dir, &asker, rid),
            None => (Vec::new(), Some(CITATIONS_NOT_BUILT.to_owned())),
        };
        let mut citers: Vec<(&String, &Row)> = self.book.rows.iter().filter(|(id, _)| id.as_str() != rid).collect();
        citers.sort_by_key(|(id, _)| id.as_str());
        for (id, row) in citers {
            let mut text = vec![sk(row, "title"), sk(row, "context")];
            text.extend(refs_of(row));
            if cites(&text.join(" ")).iter().any(|c| c == rid) {
                found.push(format!("decide:{id}"));
            }
        }
        let mut out = obj(json!({"cited_by": found}));
        if let Some(why) = scan_why {
            out.insert("cited_scan".into(), json!(why));
        }
        if !found.is_empty() {
            out.insert("update_due".into(), json!(iso(now() + self.citation_due_h as f64 * 3600.0)));
        }
        out
    }

    pub fn deliver(&mut self, chat: &dyn Chat, rid: &str) -> Result<(Row, bool), Refused> {
        let cited = self.close_fields(rid);
        let owner = self.owner_name();
        self.locked(rid, "delivery", |cards, r| {
            match s(&r, "status") {
                "open" => return Err(Refused::No(format!("card {rid} has no verdict yet — the owner decides first (web queue, or fleet decide verdict)"))),
                WITHDRAWN => return Err(Refused::Withdrawn(withdrawn_text(&r))),
                DISMISSED => return Err(Refused::Dismissed(dismissed_text_refusal(&r))),
                ANSWERED => {
                    let a = sub(&r, "answer");
                    return Err(Refused::No(format!(
                        "card {rid} is a request the owner filed, and the seat's answer is already on the ledger ({}) — there is no verdict to deliver (fleet decide show {rid})",
                        py(or(a.get("label"), Some(&json!("answered"))))
                    )));
                }
                _ => {}
            }
            let asker = s(&r, "asker").to_owned();
            let mut r = r;
            if s(&r, "status") == "delivered" {
                let dm = py(r.get("delivered_ref"));
                match chat.dm_present(&asker, &dm) {
                    Some(true) => return Ok((r, true)),
                    None => return Err(Refused::No(format!("card {rid} reads delivered (dm {dm}), and whether that DM is still in {asker}'s lane is UNKNOWN: the lane could not be read. Nothing was re-sent"))),
                    Some(false) => {
                        r.insert("status".into(), json!("decided"));
                        r.insert("delivered_ref".into(), Value::Null);
                        r.insert("last_updated".into(), json!(now_ts()));
                        if !cards.book.append(&r) {
                            return Err(Refused::No(format!("delivery evidence for {rid} is GONE but the ledger refused the reopen snapshot ({}) — NOT resending: the durable record precedes the side effect", cards.book.path())));
                        }
                    }
                }
            }
            r.extend(cited);
            let author = verdict_author(&r, cards);
            let text = verdict_text(&r, author.as_deref()) + &close_tail(&r);
            let dm = match chat.dm(&asker, &text, author.as_deref().unwrap_or(&owner)) {
                Ok(id) if !id.is_empty() => id,
                other => {
                    let why = other.err().unwrap_or_else(|| "no row".into());
                    return Err(Refused::No(format!("delivery to {asker} failed: {why} — card stays '{}' (visible on the queue); retry: fleet decide deliver {rid}", s(&r, "status"))));
                }
            };
            let mut row = r.clone();
            row.insert("status".into(), json!("delivered"));
            row.insert("delivered_ref".into(), json!(dm));
            row.insert("last_updated".into(), json!(now_ts()));
            if !cards.book.append(&row) {
                return Err(Refused::No(format!("DM sent to {asker} but the ledger append failed ({}) — card still reads '{}'; a retry WILL re-DM (at-least-once, by design)", cards.book.path(), s(&r, "status"))));
            }
            Ok((row, false))
        })
    }

    pub fn comment(&mut self, chat: &dyn Chat, rid: &str, text: &str, by: By<'_>) -> Result<(Row, Option<String>), Refused> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Refused::No("an empty comment says nothing".into()));
        }
        let (who, door) =
            self.author(by, "comment on a decision card").map_err(|e| format!("{}; {OWNER_DOORS}.", author_error(&e)))?;
        let row = self.locked(rid, "comment", |cards, r| {
            if let Some(closed) = closed_refusal(&r) {
                return Err(closed);
            }
            let ts = now_ts();
            let mut comments = arr_of(&r, "comments");
            comments.push(json!({"ts": ts, "text": text, "by": who, "door": door, "rev": card_rev(&r)}));
            let mut row = r;
            row.insert("comments".into(), Value::Array(comments));
            row.insert("last_updated".into(), json!(ts));
            cards.put(&row, "comment")?;
            Ok(row)
        })?;
        let asker = s(&row, "asker").to_owned();
        if door.is_some() && filed_by_owner(&row) || door.is_none() && recipient_matches(&who, &asker) {
            return Ok((row, None));
        }
        let sender = if door.is_some() { self.owner_name() } else { who.clone() };
        let note = format!("[decision {rid}] {who} comment on {}: {text}", pyrepr(row.get("title")));
        let problem = chat.dm(&asker, &note, &sender).err().map(|e| format!("comment recorded; DM to {asker} failed: {e}"));
        Ok((row, problem))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn revise(
        &mut self,
        chat: &dyn Chat,
        rid: &str,
        context: &str,
        options: Vec<Value>,
        title: &str,
        rev: Option<i64>,
        by: By<'_>,
        refs: Option<Vec<String>>,
    ) -> Result<(Row, Option<String>), Refused> {
        let (door, author) = self.seat_or_owner(by, "revise a decision card", REVISE_DOOR)?;
        if context.trim().is_empty() {
            return Err(Refused::No("a revised card needs its context paragraph".into()));
        }
        let options = if options.is_empty() { default_options() } else { options };
        if door && options.iter().any(|o| o.get("authorize").is_some_and(Value::is_object)) {
            return Err(Refused::No("a request card the owner files to a seat carries no typed grant: a seat's answer mints nothing (typed grants on cards are owner-deferred). Nothing was recorded".into()));
        }
        if let Some(why) = grant_error(&options) {
            return Err(Refused::No(why));
        }
        let row = self.locked(rid, "revision", |cards, r| {
            if !door && !recipient_matches(&author, s(&r, "asker")) {
                return Err(Refused::No(format!("card {rid} answers to {}, and only its asker revises it; you are {author}. {REVISE_DOOR}", py(r.get("asker")))));
            }
            if door && !filed_by_owner(&r) {
                return Err(Refused::No(format!("refusing to revise card {rid} through the owner's door: it was filed by {}, and {REVISE_DOOR}", py(r.get("asker")))));
            }
            if let Some(closed) = closed_refusal(&r) {
                return Err(closed);
            }
            if s(&r, "status") == ANSWERED {
                let a = sub(&r, "answer");
                return Err(Refused::No(format!(
                    "card {rid} was answered by {} ({}) — an answered request is never revised; a changed scope is a new card (file one to that seat)",
                    py(or(a.get("by"), Some(&json!("its seat")))),
                    py(or(a.get("label"), Some(&json!("answered"))))
                )));
            }
            if s(&r, "status") != "open" {
                return Err(Refused::No(format!("card {rid} is already {} — a decided card is never revised; a changed scope is a new card (fleet decide file)", py(r.get("status")))));
            }
            let Some(now_rev) = card_rev(&r) else {
                return Err(Refused::No(format!("card {rid} carries an unreadable revision number ({}) — nothing was recorded", pyrepr(r.get("rev")))));
            };
            if let Some(rev) = rev.filter(|rev| *rev != now_rev) {
                return Err(Refused::No(format!("card {rid} changed since you read it: you revised rev {rev}, and it now reads rev {now_rev}; read it again (fleet decide show {rid}). Nothing was recorded")));
            }
            let new_title = match collapse(title) {
                t if t.is_empty() => r.get("title").cloned().unwrap_or(Value::Null),
                t => Value::from(t),
            };
            let old_options = arr_of(&r, "options");
            if Some(&new_title) == r.get("title") && context.trim() == sk(&r, "context").trim() && options == old_options {
                return Err(same(&format!("card {rid}"), &format!("rev {now_rev} word for word")));
            }
            let owner_said = objects(&r, "comments").into_iter().rev().find(|c| {
                truthy(c.get("door"))
                    && cards.is_owner(&py(c.get("by")))
                    && c.get("rev").filter(|v| !v.is_null()).map_or(Some(1), Value::as_i64) == Some(now_rev)
            });
            let ts = now_ts();
            let mut revisions = arr_of(&r, "revisions");
            revisions.push(json!({
                "rev": now_rev, "ts": or(r.get("rev_ts"), r.get("ts")), "title": r.get("title"), "context": r.get("context"),
                "options": old_options, "refs": r.get("refs").filter(|v| v.is_array()).cloned().unwrap_or(json!([])),
                "answering_comment_ts": r.get("answering_comment_ts"),
            }));
            let mut row = r;
            for (k, v) in [
                ("revisions", Value::Array(revisions)), ("rev", json!(now_rev + 1)), ("rev_ts", json!(ts)),
                ("title", new_title), ("context", json!(context.trim())), ("options", Value::Array(options)),
                ("answering_comment_ts", owner_said.and_then(|c| c.get("ts").cloned()).unwrap_or(Value::Null)),
                ("last_updated", json!(ts)), ("owner_pushed_ts", Value::Null), (CLAIM, Value::Null),
            ] {
                row.insert(k.into(), v);
            }
            if let Some(refs) = refs {
                row.insert("refs".into(), json!(trim_refs(&refs)));
            }
            cards.put(&row, "revision")?;
            Ok(row)
        })?;
        if !door {
            return Ok((row, None));
        }
        let to = py(row.get("to"));
        let problem = chat.dm(&to, &request_text(&row), &self.owner_name()).err().map(|e| {
            format!("revised, but telling {to} failed: {e} — it reads the new text at fleet decide show {rid}")
        });
        Ok((row, problem))
    }

    pub fn withdraw(&mut self, chat: &dyn Chat, rid: &str, because: &str, by: By<'_>) -> Result<(Row, Option<String>), Refused> {
        let (door, author) = self.seat_or_owner(by, "withdraw a decision card", WITHDRAW_DOOR)?;
        let because = collapse(because);
        if because.is_empty() {
            return Err(Refused::No("a withdrawal needs its reason (--because). Nothing was recorded".into()));
        }
        let cited = self.close_fields(rid);
        let row = self.locked(rid, "withdrawal", |cards, r| {
            if door && !filed_by_owner(&r) {
                return Err(Refused::No(format!("refusing to withdraw card {rid} through the owner's door: it was filed by {}, and {WITHDRAW_DOOR}", py(r.get("asker")))));
            }
            if !door && filed_by_owner(&r) {
                return Err(Refused::No(format!("card {rid} is a request the owner filed to {}; only he withdraws it. Nothing was recorded", py(r.get("to")))));
            }
            if !door && !recipient_matches(&author, s(&r, "asker")) {
                return Err(Refused::No(format!("card {rid} answers to {}, and only its asker withdraws it; you are {author}. {WITHDRAW_DOOR}", py(r.get("asker")))));
            }
            match s(&r, "status") {
                WITHDRAWN => return Err(already_closed(&r, rid, WITHDRAWN, r.get("asker"))),
                DISMISSED => return Err(already_closed(&r, rid, DISMISSED, Some(&json!(OWNER)))),
                ANSWERED => {
                    let a = sub(&r, "answer");
                    return Err(Refused::No(format!(
                        "card {rid} was answered by {} ({}): its answer stands, so it is not withdrawn. Nothing was recorded",
                        py(or(a.get("by"), Some(&json!("its seat")))),
                        py(or(a.get("label"), a.get("choice")))
                    )));
                }
                "open" => {}
                status => {
                    let v = sub(&r, "verdict");
                    return Err(Refused::No(format!(
                        "card {rid} is already {status} ({}): the owner has answered it, and his answer stands. Nothing was recorded",
                        py(or(v.get("label"), v.get("choice")))
                    )));
                }
            }
            goal_criteria_refusal(&r, rid)?;
            let ts = now_ts();
            let rev = card_rev(&r);
            let mut row = r;
            row.insert("status".into(), json!(WITHDRAWN));
            row.insert("last_updated".into(), json!(ts));
            row.extend(cited);
            row.insert(WITHDRAWN.into(), json!({"by": author, "ts": ts, "because": because, "rev": rev}));
            cards.put(&row, "withdrawal")?;
            Ok(row)
        })?;
        if !door {
            return Ok((row, None));
        }
        let to = py(row.get("to"));
        let note = format!(
            "[decision {rid}] the owner withdrew {}: {because} — nothing is needed of you now (fleet decide show {rid} reads it as withdrawn)",
            pyrepr(row.get("title"))
        );
        let problem = chat.dm(&to, &note, &self.owner_name()).err().map(|e| {
            format!("withdrawn, but telling {to} failed: {e} — it reads it at its next inbox (fleet decide show {rid})")
        });
        Ok((row, problem))
    }

    pub fn dismiss(&mut self, chat: &dyn Chat, rid: &str, because: &str, by: By<'_>) -> Result<(Row, Option<String>), Refused> {
        let (_, door) = self.require_owner_door(by, "dismiss a decision card", &format!("dismiss card {rid}"), &dismiss_door())?;
        let because = collapse(because);
        if because.is_empty() {
            return Err(Refused::No("a dismissal needs its reason (because). Nothing was recorded".into()));
        }
        let cited = self.close_fields(rid);
        let row = self.locked(rid, "dismissal", |cards, r| {
            if filed_by_owner(&r) {
                return Err(Refused::No(format!("card {rid} is a request the owner filed to {}: he withdraws it, and a dismissal is for a card a seat filed. Nothing was recorded", py(or(r.get("to"), Some(&json!("a seat")))))));
            }
            match s(&r, "status") {
                DISMISSED => return Err(already_closed(&r, rid, DISMISSED, Some(&json!(OWNER)))),
                WITHDRAWN => return Err(Refused::Withdrawn(withdrawn_text(&r))),
                "open" => {}
                status => {
                    let v = sub(&r, "verdict");
                    return Err(Refused::No(format!(
                        "card {rid} is already {status} ({}): the asking seat has its answer, and an answer stands. Nothing was recorded",
                        py(or(v.get("label"), v.get("choice")))
                    )));
                }
            }
            goal_criteria_refusal(&r, rid)?;
            let ts = now_ts();
            let rev = card_rev(&r);
            let mut row = r;
            row.insert("status".into(), json!(DISMISSED));
            row.insert("last_updated".into(), json!(ts));
            row.extend(cited);
            row.insert(DISMISSED.into(), json!({"by": OWNER, "door": door, "ts": ts, "because": because, "rev": rev}));
            cards.put(&row, "dismissal")?;
            Ok(row)
        })?;
        let asker = py(row.get("asker"));
        let note = dismissed_text(&row) + &close_tail(&row);
        let problem = chat.dm(&asker, &note, &self.owner_name()).err().map(|e| {
            format!("dismissed, but telling {asker} failed: {e} — it reads it at its next inbox (fleet decide show {rid})")
        });
        Ok((row, problem))
    }

    pub fn answer(
        &mut self,
        chat: &dyn Chat,
        rid: &str,
        choice: &str,
        comment: &str,
        by: By<'_>,
        rev: Option<i64>,
    ) -> Result<(Row, Option<String>), Refused> {
        if matches!(by, By::Owner(_)) {
            return Err(Refused::No(format!("refusing to answer card {rid} through the owner's door: he filed it to a seat, and its answer is that seat's")));
        }
        let (author, _) = self.author(by, "answer a request card").map_err(|e| format!("{}. {ANSWER_DOOR}.", author_error(&e)))?;
        let row = self.locked(rid, "answer", |cards, r| {
            if !filed_by_owner(&r) {
                return Err(Refused::No(format!("card {rid} asks the owner to rule, and only his door answers it; a seat adds to it with `fleet decide comment {rid} <text>`. Nothing was recorded")));
            }
            if !recipient_matches(&author, s(&r, "to")) {
                return Err(Refused::No(format!("card {rid} asks {}, and only that seat answers it; you are {author}. Nothing was recorded", py(or(r.get("to"), Some(&json!("a seat")))))));
            }
            if let Some(closed) = closed_refusal(&r) {
                return Err(closed);
            }
            if s(&r, "status") != "open" {
                let a = sub(&r, "answer");
                return Err(Refused::No(format!(
                    "card {rid} is already answered ({}, by {}) — the answer stands; comment on it with `fleet decide comment {rid} <text>`",
                    py(or(a.get("label"), a.get("choice"))),
                    py(or(a.get("by"), Some(&json!("its seat"))))
                )));
            }
            let Some(now_rev) = card_rev(&r) else {
                return Err(Refused::No(format!("card {rid} carries an unreadable revision number ({}) — no answer can say which text it answers, so none is recorded", pyrepr(r.get("rev")))));
            };
            let seen = rev.unwrap_or(1);
            if seen != now_rev {
                return Err(Refused::Stale(format!("card {rid} changed since you read it: you answered rev {seen}, and it now reads rev {now_rev}; read it again (fleet decide show {rid}) before you answer. Nothing was recorded"), now_rev));
            }
            let Some(opt) = pick(&r, choice) else {
                return Err(Refused::No(no_option(&r, rid, choice)));
            };
            let ts = now_ts();
            let mut row = r;
            row.insert("status".into(), json!(ANSWERED));
            row.insert("last_updated".into(), json!(ts));
            row.insert("answer".into(), json!({
                "choice": opt.get("key"), "label": opt.get("label"), "consequence": opt.get("consequence"),
                "comment": comment.trim(), "by": author, "ts": ts, "rev": now_rev,
            }));
            cards.put(&row, "answer")?;
            Ok(row)
        })?;
        let to = if truthy(row.get("asker")) { s(&row, "asker").to_owned() } else { self.owner_name() };
        let problem = chat.dm(&to, &answer_text(&row), &author).err().map(|e| {
            format!("answer recorded, but telling the owner failed: {e} — he reads it at fleet decide show {rid}")
        });
        Ok((row, problem))
    }

    pub fn web_queue(&mut self, chat: &dyn Chat) -> Value {
        if let Err(why) = self.book.read() {
            return json!({"unavailable": true, "why": why});
        }
        let now = now();
        let (mut rows, mut requests, mut closed): (Vec<(&Row, bool)>, Vec<&Row>, Vec<&Row>) = (Vec::new(), Vec::new(), Vec::new());
        let mut sent: Vec<&Row> = Vec::new();
        for r in self.book.rows.values() {
            if filed_by_owner(r) {
                requests.push(r);
                continue;
            }
            if matches!(s(r, "status"), WITHDRAWN | DISMISSED) {
                closed.push(r);
                continue;
            }
            let delivered = s(r, "status") == "delivered";
            let lost = delivered && decision_recent(r, now) && chat.dm_present(&sk(r, "asker"), &sk(r, "delivered_ref")) == Some(false);
            if !delivered || lost {
                rows.push((r, lost));
            } else if decision_recent(r, now) {
                sent.push(r);
            }
        }
        rows.sort_by_key(|(r, _)| (sk(r, "ts"), sk(r, "id")));
        requests.sort_by_key(|r| std::cmp::Reverse((sk(r, "ts"), sk(r, "id"))));
        closed.sort_by_key(|r| std::cmp::Reverse((closed_ts(r), sk(r, "id"))));
        sent.sort_by_key(|r| std::cmp::Reverse((closed_ts(r), sk(r, "id"))));
        let count = |r: &Row, key: &str| match r.get(key) {
            Some(Value::Array(a)) => a.len(),
            _ => 0,
        };
        let or_none = |v: Option<&Value>| if truthy(v) { v.cloned().unwrap_or(Value::Null) } else { Value::Null };
        let rev = |r: &Row| card_rev(r).map_or(Value::Null, Value::from);
        let entries: Vec<Value> = rows
            .iter()
            .map(|(r, lost)| {
                let mut entry = json!({
                    "id": sk(r, "id"), "title": sk(r, "title"), "context": sk(r, "context"),
                    "options": options(r).iter().map(|o| json!({"key": sk(o, "key"), "label": sk(o, "label"),
                        "consequence": sk(o, "consequence"), "recommended": truthy(o.get("recommended"))})).collect::<Vec<_>>(),
                    "asker": sk(r, "asker"), "refs": refs_of(r), "status": sk(r, "status"), "ts": sk(r, "ts"),
                    "verdict": or_none(r.get("verdict")), "comments": count(r, "comments"),
                    "replies": objects(r, "comments").iter().map(|c| json!({"by": sk(c, "by"), "ts": sk(c, "ts"),
                        "text": sk(c, "text"), "rev": c.get("rev").cloned().unwrap_or(Value::Null)})).collect::<Vec<_>>(),
                    "dm_lost": lost, "rev": rev(r), "revised_after_comment": truthy(r.get("answering_comment_ts")),
                });
                if !everyday_card(r) { entry["device_required"] = json!(true); }
                entry
            })
            .collect();
        let asked: Vec<Value> = requests
            .iter()
            .map(|r| {
                json!({
                    "id": sk(r, "id"), "title": sk(r, "title"), "context": sk(r, "context"), "to": sk(r, "to"),
                    "status": sk(r, "status"), "ts": sk(r, "ts"), "rev": rev(r),
                    "options": options(r).iter().map(|o| json!({"key": sk(o, "key"), "label": sk(o, "label")})).collect::<Vec<_>>(),
                    "answer": or_none(r.get("answer")), "withdrawn": or_none(r.get(WITHDRAWN)), "comments": count(r, "comments"),
                })
            })
            .collect();
        let recent: Vec<Value> = closed
            .iter()
            .take(CLOSED_SHOWN)
            .map(|r| {
                let because = match or(r.get(WITHDRAWN), r.get(DISMISSED)) {
                    Some(Value::Object(o)) => sk(o, "because"),
                    _ => String::new(),
                };
                json!({"id": sk(r, "id"), "title": sk(r, "title"), "asker": sk(r, "asker"), "status": sk(r, "status"),
                    "ts": closed_ts(r), "because": because})
            })
            .collect();
        // His rulings that reached their asker lately: the page says who got them, and no count includes them.
        let sent: Vec<Value> = sent
            .iter()
            .take(CLOSED_SHOWN)
            .map(|r| {
                let v = sub(r, "verdict");
                json!({"id": sk(r, "id"), "title": sk(r, "title"), "asker": sk(r, "asker"), "ts": closed_ts(r),
                    "choice": sk(&v, "choice"), "label": sk(&v, "label"), "comment": sk(&v, "comment")})
            })
            .collect();
        let open = entries.iter().filter(|e| e["status"] == "open").count();
        let undelivered = entries.iter().filter(|e| e["status"] == "decided" || e["dm_lost"] == true).count();
        let asked_n = asked.iter().filter(|e| e["status"] == "open").count();
        json!({"entries": entries, "requests": asked, "closed": recent, "sent": sent,
            "counts": {"open": open, "undelivered": undelivered, "asked": asked_n}})
    }
}

/// Python's `str(r.get("last_updated") or r.get("ts") or "")`.
fn closed_ts(r: &Row) -> String {
    match sk(r, "last_updated") {
        t if t.is_empty() => sk(r, "ts"),
        t => t,
    }
}

const DEFAULT_DOC_GLOBS: &[&str] = &["*.md", "*.markdown", "*.rst", "*.txt"];
const DEFAULT_MAX_REPOS: usize = 40;
const CITE_GIT_MAX_BYTES: usize = 16 << 20;

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with('/')) {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(format!("{home}{rest}"));
            }
        }
    }
    PathBuf::from(path)
}

fn cite_git(repo: &Path, args: &[&str]) -> Result<(i32, Vec<u8>), String> {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n.starts_with("GIT_") && n != "GIT_CEILING_DIRECTORIES" {
            cmd.env_remove(&name);
        }
    }
    cmd.arg("-C")
        .arg(repo)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = capped(&mut cmd, None, Duration::from_secs(10), CITE_GIT_MAX_BYTES).map_err(|e| e.to_string())?;
    got.code().map(|c| (c, got.out)).ok_or_else(|| "git timed out".to_owned())
}

/// The registered projects (`registry.json`), by name; None when the registry does not read.
pub fn registered_projects(global_dir: &Path) -> Option<Row> {
    let reg_path = shared_target(&global_dir.join("registry.json")).ok()?;
    match serde_json::from_slice::<Value>(&read_regular(&reg_path).ok()?).ok()?.get_mut("projects")?.take() {
        Value::Object(projects) => Some(projects),
        _ => None,
    }
}

/// The registered project a seat's name belongs to: the longest one its name is, or begins with.
pub fn project_of<'a>(projects: &'a Row, seat: &str) -> Option<&'a str> {
    projects
        .keys()
        .filter(|k| seat == k.as_str() || seat.strip_prefix(k.as_str()).is_some_and(|rest| rest.starts_with('-')))
        .max_by_key(|k| k.chars().count())
        .map(String::as_str)
}

fn cite_project_root(global_dir: &Path, asker: &str) -> Option<PathBuf> {
    let projects = registered_projects(global_dir)?;
    let name = project_of(&projects, asker)?;
    let path = projects.get(name)?.as_object()?.get("path")?.as_str().filter(|p| !p.is_empty())?;
    Some(expand_tilde(path))
}

fn cite_settings(global_dir: &Path) -> (Vec<String>, usize) {
    let mut globs: Vec<String> = DEFAULT_DOC_GLOBS.iter().map(|s| (*s).to_owned()).collect();
    let mut max_repos = DEFAULT_MAX_REPOS;
    let file = effective_settings_root(global_dir).join("settings.json");
    let Ok(bytes) = read_regular(&file) else {
        return (globs, max_repos);
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return (globs, max_repos);
    };
    if let Some(items) = map.get("owner_asks.doc_globs").and_then(Value::as_array) {
        let parsed: Vec<String> = items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !parsed.is_empty() {
            globs = parsed;
        }
    }
    if let Some(n) = map.get("owner_asks.max_repos").and_then(Value::as_u64) {
        if (1..=500).contains(&n) {
            max_repos = n as usize;
        }
    }
    (globs, max_repos)
}

fn cite_clones(root: &Path, limit: usize) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }
    if root.join(".git").exists() {
        return vec![root.to_path_buf()];
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
    names.sort();
    let mut out: Vec<(f64, PathBuf)> = names
        .into_iter()
        .map(|n| root.join(n))
        .filter(|p| p.join(".git").is_dir())
        .map(|p| {
            let when = cite_git(&p, &["log", "-1", "--format=%ct", "HEAD"])
                .ok()
                .filter(|(rc, _)| *rc == 0)
                .and_then(|(_, o)| String::from_utf8_lossy(&o).trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            (when, p)
        })
        .collect();
    out.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    out.into_iter().take(limit).map(|(_, p)| p).collect()
}

fn cite_project_docs(global_dir: &Path, asker: &str, rid: &str) -> (Vec<String>, Option<String>) {
    let Some(root) = cite_project_root(global_dir, asker) else {
        return (Vec::new(), Some(CITATIONS_NOT_BUILT.to_owned()));
    };
    let (globs, max_repos) = cite_settings(global_dir);
    let repos = cite_clones(&root, max_repos);
    if repos.is_empty() {
        return (Vec::new(), Some(format!("not scanned: no clone under {}", root.display())));
    }
    let needle = format!("decide:{rid}");
    let mut out = Vec::new();
    let mut failed = Vec::new();
    for repo in repos {
        let base = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| repo.display().to_string());
        let mut args = vec!["grep", "-n", "-I", "-F", "-e", needle.as_str(), "HEAD", "--"];
        args.extend(globs.iter().map(String::as_str));
        match cite_git(&repo, &args) {
            Err(err) => failed.push(format!("{base} ({err})")),
            Ok((rc, _)) if rc != 0 && rc != 1 => failed.push(format!("{base} (git grep exited {rc})")),
            Ok((_, data)) => {
                for raw in String::from_utf8_lossy(&data).lines() {
                    let mut parts = raw.splitn(4, ':');
                    if let (Some(_head), Some(path), Some(line_no), Some(text)) =
                        (parts.next(), parts.next(), parts.next(), parts.next())
                    {
                        if cites(text).iter().any(|c| c == rid) {
                            let site = format!("{base}/{path}:{line_no}");
                            if !out.contains(&site) {
                                out.push(site);
                            }
                        }
                    }
                }
            }
        }
    }
    let why = (!failed.is_empty()).then(|| format!("not scanned: {}", failed.join("; ")));
    (out, why)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_parses_as_priors_grammar() {
        let (context, opts) = parse_body("Why.\r\n* Yes :: go :: authorize settings revert seat.x\n", 9).unwrap();
        assert_eq!(context, "Why.");
        assert_eq!(opts[0]["consequence"], "go");
        assert_eq!(opts[0]["authorize"], json!({"kind": "settings", "action": "revert", "key": "seat.x"}));
        let (_, opts) = parse_body("Why.\n* Set :: a :: b :: authorize settings set k {\"a\":\"x :: y\"}\n", 9).unwrap();
        assert_eq!(opts[0]["consequence"], "a :: b");
        assert_eq!(opts[0]["authorize"]["value"], json!({"a": "x :: y"}));
        assert!(parse_body("Why.\n* A :: b :: authorize settings frob k\n", 9).unwrap_err().contains("a grant is spelled"));
    }

    #[test]
    fn cites_reads_whole_card_ids_only() {
        assert_eq!(cites("see decide:0a1b2c3d, and decide:0a1b2c3dd or x-decide:11111111"), vec!["0a1b2c3d"]);
        assert!(cites("decide:0A1B2C3D").is_empty());
    }

    #[test]
    fn a_split_keeps_the_rest_whole() {
        assert_eq!(split5("authorize settings set k [1, 2]"), vec!["authorize", "settings", "set", "k", "[1, 2]"]);
        assert_eq!(splitlines("a\r\nb\rc\n"), vec!["a", "b", "c"]);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("owner-cards-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_chat_dm_present_resolves_canonical_dm_room_and_redirects() {
        let root = temp_dir("dm-present");
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let chat = StoreChat::new(&chat_dir, &root);

        let id = chat.dm("fleet-main-neon", "verdict delivered", "owner").unwrap();
        assert_eq!(
            chat.dm_present("fleet-main-neon", &id),
            Some(true),
            "StoreChat::dm_present must read dm_room(to), not unhashed dm-{{to}}"
        );
        assert_eq!(chat.dm_present("fleet-main-neon", "missing-id"), Some(false));

        // Delivered card must leave web_queue immediately (not dm_lost) and deliver() must be re-entrant.
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let filed = cards
            .file_decision("Ship cure?", "Need review.", default_options(), "fleet-main-neon", Vec::new(), None)
            .unwrap();
        let rid = s(&filed, "id").to_owned();
        cards.decide(&rid, "approve", "go", By::Owner("web"), Some(1)).unwrap();
        let (first, unchanged_first) = cards.deliver(&chat, &rid).unwrap();
        assert!(!unchanged_first);
        let first_dm = s(&first, "delivered_ref").to_owned();
        let q = cards.web_queue(&chat);
        assert_eq!(q["entries"].as_array().map(Vec::len), Some(0), "delivered card falsely marked dm_lost: {q}");
        assert_eq!(q["counts"]["undelivered"], 0, "delivered card falsely counted undelivered: {q}");
        let (second, unchanged_second) = cards.deliver(&chat, &rid).unwrap();
        assert!(unchanged_second, "re-entrant deliver must see standing DM instead of re-sending");
        assert_eq!(s(&second, "delivered_ref"), first_dm);

        // Redirected DM lane: dm_present follows .dm-redirect and fails closed (None) on a redirect cycle.
        let store = ChatStore::new(&chat_dir, &root);
        let old_lane = crate::store::dm_room("old-seat");
        let new_lane = crate::store::dm_room("new-seat");
        std::fs::write(store.dm_redirect_path(&old_lane), format!("{new_lane}\n")).unwrap();
        let redir_id = chat.dm("old-seat", "redirected verdict", "owner").unwrap();
        assert_eq!(chat.dm_present("old-seat", &redir_id), Some(true));

        let loop_a = crate::store::dm_room("loop-a");
        let loop_b = crate::store::dm_room("loop-b");
        std::fs::write(store.dm_redirect_path(&loop_a), format!("{loop_b}\n")).unwrap();
        std::fs::write(store.dm_redirect_path(&loop_b), format!("{loop_a}\n")).unwrap();
        assert_eq!(
            chat.dm_present("loop-a", "any-id"),
            None,
            "redirect loop must fail closed as UNKNOWN (None), never Some(false)"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn book_lock_acquires_lock_before_verifying_damaged_chain() {
        let root = temp_dir("lock-order");
        let ledger_path = root.join(DECISIONS_LEDGER);
        let mut writer = Cards::new(ledger_path.clone(), Bounds::default());
        let filed = writer
            .file_decision("Check lock order", "Verify under lock.", default_options(), "seat-a", Vec::new(), None)
            .unwrap();
        let rid = s(&filed, "id").to_owned();

        // Corrupt a byte in the FLCHAIN2 sidecar so cold verification fails.
        let chain_path = fleetd_infra::fs::chain::chain_path(&ledger_path);
        let mut chain_bytes = std::fs::read(&chain_path).unwrap();
        let last = chain_bytes.len() - 1;
        chain_bytes[last] ^= 0xff;
        std::fs::write(&chain_path, &chain_bytes).unwrap();

        // A fresh Cards (ledger not opened yet) must take the lock first and report
        // "decision ledger unavailable: ...", never "ledger unwritable".
        let mut fresh = Cards::new(ledger_path, Bounds::default());
        let err = fresh.decide(&rid, "approve", "", By::Owner("web"), Some(1)).unwrap_err();
        assert!(
            err.text().starts_with("decision ledger unavailable:"),
            "expected 'decision ledger unavailable: ...' after taking lock, got: {}",
            err.text()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn book_read_retries_a_chain_that_stabilizes_inside_the_bound() {
        let root = temp_dir("read-retry-heals");
        let ledger_path = root.join(DECISIONS_LEDGER);
        let mut writer = Cards::new(ledger_path.clone(), Bounds::default());
        let filed = writer
            .file_decision("Ship the cure?", "A write seals while a read verifies.", default_options(), "seat-a", Vec::new(), None)
            .unwrap();
        let rid = s(&filed, "id").to_owned();

        // The chain moves under the first cold verify, then holds still: the read's bounded retry must see the healed
        // chain and fold the card, never say "cannot read". The seam heals at the second attempt's boundary — after
        // the first verify has already failed on the torn chain — so the retry is what is exercised, with no timer.
        let chain_path = chain::chain_path(&ledger_path);
        let good = std::fs::read(&chain_path).unwrap();
        let mut torn = good.clone();
        let last = torn.len() - 1;
        torn[last] ^= 0xff;
        std::fs::write(&chain_path, &torn).unwrap();
        let heal_path = chain_path.clone();
        *READ_RETRY_SEAM.lock().unwrap() = Some(std::sync::Arc::new(move |attempt| {
            if attempt == 2 {
                // Write in place so the chain keeps its inode and private mode.
                let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(&heal_path).unwrap();
                std::io::Write::write_all(&mut f, &good).unwrap();
            }
        }));

        let bounds = Bounds { lock_poll: Duration::from_millis(1), ..Bounds::default() };
        let mut cards = Cards::new(ledger_path, bounds);
        cards.book.read().unwrap();
        *READ_RETRY_SEAM.lock().unwrap() = None;
        assert!(cards.book.rows.contains_key(&rid), "the healed read must fold the filed card");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn book_read_still_refuses_a_chain_that_never_settles() {
        let root = temp_dir("read-retry-torn");
        let ledger_path = root.join(DECISIONS_LEDGER);
        let mut writer = Cards::new(ledger_path.clone(), Bounds::default());
        writer
            .file_decision("Ship the cure?", "The chain stays torn.", default_options(), "seat-a", Vec::new(), None)
            .unwrap();

        // A chain that does not verify on ANY try — here torn for good — spends the bound and still refuses, and the
        // refusal still names the read failure rather than reading as an empty ledger.
        let chain_path = chain::chain_path(&ledger_path);
        let mut torn = std::fs::read(&chain_path).unwrap();
        let last = torn.len() - 1;
        torn[last] ^= 0xff;
        std::fs::write(&chain_path, &torn).unwrap();

        let bounds = Bounds { lock_poll: Duration::from_millis(1), ..Bounds::default() };
        let mut cards = Cards::new(ledger_path.clone(), bounds);
        let why = cards.book.read().unwrap_err();
        assert!(why.starts_with(&format!("cannot read {}", ledger_path.display())), "got: {why}");
        assert!(why.contains("causal chain"), "the refusal still names the moved chain: {why}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn typed_grant_validates_against_shipped_catalog_and_mints_on_verdict() {
        let root = temp_dir("typed-grants");
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());

        // Valid owner-only `set` grant files cleanly and mints onto the verdict when selected.
        let (_, opts) = parse_body(
            "Admit metered family.\n*! Admit :: lists family :: authorize settings set seat.paid_families_allowed [\"devin\"]\n* Reject :: stay off\n",
            9,
        )
        .unwrap();
        let filed = cards
            .file_decision("Admit devin", "Admit metered family.", opts, "seat-a", Vec::new(), None)
            .unwrap();
        let rid = s(&filed, "id").to_owned();
        let ruled = cards.decide(&rid, "1", "ok", By::Owner("web"), Some(1)).unwrap();
        assert_eq!(
            ruled["verdict"]["authorize"],
            json!({"kind": "settings", "action": "set", "key": "seat.paid_families_allowed", "value": ["devin"], "card": rid})
        );

        // Valid owner-only `revert` grant also files cleanly.
        let (_, rev_opts) = parse_body(
            "Revert paid families.\n* Revert :: restore default :: authorize settings revert seat.paid_families_allowed\n",
            9,
        )
        .unwrap();
        cards
            .file_decision("Revert devin", "Revert paid families.", rev_opts, "seat-a", Vec::new(), None)
            .unwrap();

        // Unknown key, non-owner-only key, wrong value type, and refusal-labelled grant all refuse.
        let (_, unk_opts) = parse_body("Ctx.\n* Yes :: ok :: authorize settings revert no.such.key\n", 9).unwrap();
        let err = cards.file_decision("Bad", "Ctx.", unk_opts, "seat-a", Vec::new(), None).unwrap_err();
        assert!(err.contains("authorize names no settings key"), "unexpected: {err}");

        let (_, non_owner) = parse_body("Ctx.\n* Yes :: ok :: authorize settings set owner_asks.enabled true\n", 9).unwrap();
        let err = cards.file_decision("Bad", "Ctx.", non_owner, "seat-a", Vec::new(), None).unwrap_err();
        assert!(err.contains("not an owner-only settings key"), "unexpected: {err}");

        let (_, bad_val) = parse_body(
            "Ctx.\n* Yes :: ok :: authorize settings set seat.paid_families_allowed 42\n",
            9,
        )
        .unwrap();
        let err = cards.file_decision("Bad", "Ctx.", bad_val, "seat-a", Vec::new(), None).unwrap_err();
        assert!(err.contains("the authorized value cannot ever be written"), "unexpected: {err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn own_words_settle_a_card_and_never_mint_its_grant() {
        let root = temp_dir("own-words");
        let mut cards = Cards::new(root.join("owner-decisions.jsonl"), Bounds::default());
        // An option that borrows the word and carries a grant: a typed answer must not pick it.
        let options = vec![json!({"key": OWN_WORDS, "label": OWN_WORDS, "consequence": "sets it", "recommended": false,
            "authorize": {"kind": "settings", "action": "revert", "key": "seat.paid_families_allowed"}})];
        let row = cards.file_decision("Which one?", "Pick.", options, "seat-a", Vec::new(), None).unwrap();
        let rid = sk(&row, "id");
        let web = || By::Owner("web");
        let Err(empty) = cards.decide(&rid, OWN_WORDS, "  ", web(), Some(1)) else { panic!("no words, no verdict") };
        assert!(empty.text().contains("needs the words"), "{}", empty.text());
        assert!(matches!(cards.decide(&rid, OWN_WORDS, "keep 3", web(), Some(7)), Err(Refused::Stale(..))), "the same stale check");
        assert!(cards.decide(&rid, OWN_WORDS, "keep 3", By::Seat("seat-b"), Some(1)).is_err(), "only the owner's doors rule");
        let ruled = cards.decide(&rid, OWN_WORDS, " keep 3 only? ", web(), Some(1)).unwrap();
        let verdict = sub(&ruled, "verdict");
        assert_eq!((s(&ruled, "status"), s(&verdict, "choice"), s(&verdict, "comment")), ("decided", OWN_WORDS, "keep 3 only?"));
        assert!(verdict.get("authorize").is_none(), "a typed answer grants nothing: {verdict:?}");
        let told = verdict_text(&ruled, None);
        assert!(told.contains("Answered in own words") && told.contains("keep 3 only?"), "{told}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn close_fields_scans_registered_project_docs_and_card_citers() {
        let root = temp_dir("close-doc-cites");
        let repo = root.join("demo-repo");
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(
            root.join("registry.json"),
            json!({"projects": {"demo": {"path": repo.display().to_string()}}}).to_string(),
        )
        .unwrap();

        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let filed = cards
            .file_decision("Ship cache", "Need ruling.", default_options(), "demo-lead", Vec::new(), None)
            .unwrap();
        let rid = s(&filed, "id").to_owned();
        let citer = cards
            .file_decision("Follow-up", &format!("Depends on decide:{rid}."), default_options(), "demo-lead", Vec::new(), None)
            .unwrap();
        let citer_id = s(&citer, "id").to_owned();

        std::fs::write(repo.join("docs/plan.md"), format!("# Plan\nOwner decides cache cap (decide:{rid}).\n")).unwrap();
        run_git(&["add", "docs/plan.md"]);
        run_git(&["commit", "-qm", "cite card"]);

        let (closed, _) = cards.withdraw(&NoChat, &rid, "superseded", By::Seat("demo-lead")).unwrap();
        assert_eq!(closed["cited_by"], json!(["demo-repo/docs/plan.md:2", format!("decide:{citer_id}")]));
        assert!(closed.get("cited_scan").is_none(), "clean scan must omit cited_scan: {closed:?}");
        assert!(truthy(closed.get("update_due")), "cited close must stamp update_due");

        // Unregistered asker falls back to CITATIONS_NOT_BUILT.
        let orphan = cards
            .file_decision("Orphan", "No project.", default_options(), "unregistered-seat", Vec::new(), None)
            .unwrap();
        let oid = s(&orphan, "id").to_owned();
        let (closed_orphan, _) = cards.withdraw(&NoChat, &oid, "done", By::Seat("unregistered-seat")).unwrap();
        assert_eq!(closed_orphan["cited_scan"], CITATIONS_NOT_BUILT);

        let _ = std::fs::remove_dir_all(&root);
    }
}
