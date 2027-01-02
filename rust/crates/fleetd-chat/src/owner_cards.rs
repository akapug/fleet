
use crate::pasted::{Reader, RIGHT_WAY};
use crate::post::PostOptions;
use crate::rows::read_checked_render;
use crate::settings::Settings;
use crate::store::ChatStore;
use fleetd_infra::child::capped;
use fleetd_infra::fs::{effective_settings_root, read_regular, shared_target};
use fleetd_infra::ledger::Bounds;
use fleetd_infra::ownerwords::of_another;
pub use fleetd_infra::ledger::Row;
use fleetd_infra::text::repr;
use fleetd_room::people::{may, By as Known, Of, Person, Right, To};
use fleetd_infra::time::{strict_ts_epoch, UtcTimestamp};
use fleetd_store::settings::catalog::{Catalog, shipped_fleet_json};
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::{RevertOpts, SetOpts, WordOp, WriteResult};
use fleetd_store::settings::val;
use fleetd_store::settings::wordgrammar;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

mod book;
pub use book::Book;

pub const DECISIONS_LEDGER: &str = "owner-decisions.jsonl";
pub const FILED_BY: &str = "filed_by";
pub const CLAIM: &str = "owner_push_claim";
pub const WITHDRAWN: &str = "withdrawn";
pub const DISMISSED: &str = "dismissed";
pub const ANSWERED: &str = "answered";
pub const OWNER: &str = "owner";
/// The field of a card filed for the people of a project: that project's registered name. A card without it is the owner's.
pub const FOR: &str = "for";
/// Beside [`FOR`], the kind of right an answer needs: [`EVERYDAY`], or [`KEPT`] for the owner of this computer.
pub const RIGHT: &str = "right";
pub const EVERYDAY: &str = "everyday";
pub const KEPT: &str = "kept";
/// The setting by which the owner lets a project's people answer the everyday cards filed for it; off, every card is his.
pub const PEOPLE_ANSWER: &str = "chat.members_may_answer";
/// The longest name, id or address kept of a person who answered.
const PERSON_WORD_MAX: usize = 200;
pub const CLOSED_SHOWN: usize = 8;
pub const DECISION_LOSS_WINDOW_S: f64 = 48.0 * 3600.0;
pub const MAX_OPTIONS: usize = 9;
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

pub const PAGE_BUTTON_NOT_NOW: &str = "Not now";
pub const PAGE_BUTTON_DONE: &str = "Done";
pub const PAGE_BUTTON_SEND: &str = "Send";
/// The whole list of the page's words, read by [`page_word_error`].
pub const PAGE_BUTTON_WORDS: [&str; 3] = [PAGE_BUTTON_NOT_NOW, PAGE_BUTTON_DONE, PAGE_BUTTON_SEND];

/// A card option's words folded to compare: small letters and spaces aside (`"Not now"` and `"not  now"` both fold to
/// `"notnow"`).
fn fold_option_words(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<String>()
}

fn page_word_error(options: &[Value]) -> Option<String> {
    for o in options.iter().filter_map(Value::as_object) {
        let label = py(o.get("label"));
        let folded = fold_option_words(&label);
        let Some(word) = PAGE_BUTTON_WORDS.iter().find(|w| fold_option_words(w) == folded) else { continue };
        return Some(format!(
            "option {} is named like a button of the page ({}) — the owner cannot tell which of the two he read; name it in your own words, e.g. \"No, ask again in February\"",
            repr(&label),
            repr(word)
        ));
    }
    None
}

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
    v.map_or_else(|| "None".into(), fleetd_infra::json::py_str)
}

/// A value as Python's `%r` prints it.
pub fn pyrepr(v: Option<&Value>) -> String {
    v.map_or_else(|| "None".into(), fleetd_infra::json::py_repr)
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

use fleetd_infra::time::now_epoch as now;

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

use fleetd_seats::pytext::one_line as collapse;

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

pub fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn parse_body(body: &str, max_options: usize) -> Result<(String, Vec<Value>), String> {
    let (mut context, mut opts): (Vec<&str>, Vec<Value>) = (Vec::new(), Vec::new());
    for line in fleetd_infra::attribution::py_splitlines(body) {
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
    if words.len() < 4 || words[0] != "authorize" || words[1] != "settings" || !["set", "revert", "add", "remove"].contains(&words[2]) {
        return Err(format!(
            "a grant is spelled `authorize settings set <key> <json>`, `authorize settings add <key> <word>`, `authorize settings remove <key> <word>`, or `authorize settings revert <key>`, not {}",
            repr(spec)
        ));
    }
    let (action, key) = (words[2], words[3]);
    let mut fact = obj(json!({"kind": "settings", "action": action, "key": key}));
    match action {
        "set" => {
            if words.len() != 5 {
                return Err("`authorize settings set <key> <json>` needs the value as its last word — what the card grants is exactly what a write may set".into());
            }
            let value: Value = fleetd_infra::json::decode(words[4].as_bytes())
                .map_err(|e| format!("the authorized value is not JSON ({e}): {}", repr(&first_chars(words[4], 60))))?;
            fact.insert("value".into(), value);
        }
        "add" | "remove" => {
            if words.len() != 5 {
                return Err(format!("`authorize settings {action} <key> <word>` needs the single word to {action} as its last token"));
            }
            let raw = words[4].trim();
            let word = if raw.starts_with('"') {
                match fleetd_infra::json::decode::<Value>(raw.as_bytes()) {
                    Ok(Value::String(s)) if !s.trim().is_empty() => s,
                    Ok(_) => return Err(format!("`authorize settings {action} <key> <word>` takes one non-empty word string, not {}", repr(&first_chars(raw, 60)))),
                    Err(e) => return Err(format!("the authorized word is not a valid JSON string ({e}): {}", repr(&first_chars(raw, 60)))),
                }
            } else {
                if raw.starts_with('[') || raw.starts_with('{') {
                    return Err(format!("`authorize settings {action} <key> <word>` takes one word, not a JSON container: {}", repr(&first_chars(raw, 60))));
                }
                if raw.is_empty() || raw.chars().any(char::is_whitespace) {
                    return Err(format!("`authorize settings {action} <key> <word>` takes one whitespace-free word, not {}", repr(&first_chars(raw, 60))));
                }
                raw.to_owned()
            };
            fact.insert("value".into(), Value::String(word));
        }
        _ => {
            if words.len() != 4 {
                return Err("`authorize settings revert <key>` takes no value — reverting names the key, never a replacement".into());
            }
        }
    }
    Ok(Value::Object(fact))
}

fn shipped_fleet_catalog() -> Option<&'static Row> {
    fleetd_infra::json::compiled_in(shipped_fleet_json()).get("keys").and_then(Value::as_object)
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
    if auth.get("kind").and_then(Value::as_str) != Some("settings")
        || !matches!(action, "set" | "revert" | "add" | "remove")
        || key.is_none()
    {
        return Some(format!("authorize needs kind 'settings', action set/add/remove/revert and a key — got {}", pyrepr(Some(authorize))));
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
    match action {
        "set" => {
            let Some(value) = auth.get("value") else {
                return Some(format!("`authorize settings set {key} <value>` grants nothing without the value"));
            };
            if let Some(why) = catalog_value_error(key, value, entry) {
                return Some(format!("the authorized value cannot ever be written: {why}"));
            }
        }
        "add" | "remove" => {
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if kind != "words" {
                return Some(format!(
                    "`authorize settings {action} {key}` only applies to list-valued (`words`) settings; {key} is type {}",
                    repr(kind)
                ));
            }
            let Some(word) = auth.get("value").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
                return Some(format!("`authorize settings {action} {key} <word>` requires one non-empty word string"));
            };
            if action == "add" {
                if let Some(grammar) = entry.get("word_grammar").and_then(Value::as_str) {
                    let is_sentinel = entry
                        .get("default")
                        .and_then(Value::as_array)
                        .is_some_and(|xs| xs.iter().any(|w| w.as_str() == Some(word)));
                    if !is_sentinel {
                        if let Some(why) = wordgrammar::refused_word(grammar, word) {
                            return Some(format!(
                                "the authorized word cannot ever be written: {key}'s reader would read this word malformed: {why}"
                            ));
                        }
                    }
                }
            }
        }
        _ => {
            if auth.contains_key("value") {
                return Some(format!("`authorize settings revert {key}` carries no value — reverting names the key, never a replacement"));
            }
        }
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

/// Which of his two ledgers holds a card.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnerLedger { Decisions, Asks }

impl OwnerLedger {
    /// Its name on the page and in a press.
    pub fn kind(self) -> &'static str { match self { Self::Decisions => "decision", Self::Asks => "ask" } }

    pub fn of_kind(kind: &str) -> Option<Self> { [Self::Decisions, Self::Asks].into_iter().find(|l| l.kind() == kind) }
}

/// What he presses on a card that waits for him: it is over, with his words if he wrote any, or it comes back later.
#[derive(Clone, Copy, Debug)]
pub enum Press<'a> {
    Done(&'a str),
    /// His own words for an ask: they go to the seat that asked and the ask closes with them. A decision card takes them
    /// as a verdict instead.
    Answer(&'a str),
    /// `until` is when it waits for him again; `back` says that in his own clock.
    NotNow { until: i64, back: &'a str },
}

/// The seat to tell about an ask: the one that filed it (`seat`), else a `source` that is a seat's own name. A task id,
/// a quote's stamp and `cli` name none.
pub fn asker_of(row: &Row) -> Option<String> {
    ["seat", "source"].into_iter().filter_map(|k| canonical(row.get(k)?.as_str()?).ok()).find(|name| name != "cli")
}

/// The member a row of either ledger carries once he pressed Not now.
const PUT_OFF: &str = "put_off";

/// When a row he put off waits for him again, while that is still ahead.
pub fn back_at(row: &Row) -> Option<i64> {
    row.get(PUT_OFF)?.get("until")?.as_i64().filter(|until| *until as f64 > now())
}

fn put_off_row(mut row: Row, until: i64, door: &str) -> Result<Row, Refused> {
    if back_at(&row) == Some(until) { return Err(same(&format!("card {}", sk(&row, "id")), "put off until then")); }
    let ts = now_ts();
    row.insert("last_updated".into(), json!(ts));
    row.insert(PUT_OFF.into(), json!({"by": OWNER, "door": door, "ts": ts, "until": until}));
    Ok(row)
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

/// What a second answer hears: `who` gave the first, and which it was.
fn stands(who: &str, verdict: &Row) -> String {
    format!("{who}: {}. That answer stands.", py(or(verdict.get("label"), verdict.get("choice"))))
}

fn carries_goal_criteria(r: &Row) -> bool {
    refs_of(r).iter().any(|x| x.starts_with("goal-criteria:"))
}

fn refs_of(r: &Row) -> Vec<String> {
    refs_list(r.get("refs"))
}

/// The kind of right a card needs as it reads now; `named` is what its asker called it, "" when it did not. A grant and a
/// goal's criteria are kept whatever it is called, and so is a card whose words may name a kept kind and that nobody called.
fn right_of(row: &Row, named: &str) -> &'static str {
    let kept = named == KEPT || !everyday_card(row) || carries_goal_criteria(row)
        || named != EVERYDAY && fleetd_infra::owner_wait::kept_for_him(&all_words(row));
    if kept { KEPT } else { EVERYDAY }
}

/// Whether an approved window leaves this card to a device he is signed in on: what [`right_of`] keeps for him, by its typed
/// fields, its words or what its asker called it.
fn his_alone(row: &Row) -> bool { right_of(row, s(row, RIGHT)) == KEPT }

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

pub const VOICE_DOOR: &str = "by voice";
/// What he hears when the card's own kinds keep it for his press, never for a spoken yes.
pub const VOICE_REFUSAL: &str = "That card is yours to press, not to say yes to.";
/// Whether `door` is the voice's: `by voice` or `by voice, call <id>`.
pub fn is_voice_door(door: &str) -> bool { door == VOICE_DOOR || door.starts_with("by voice, call ") }

pub const VOICE_YES_KEYS: &[&str] = &["chat.room_move"];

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

/// Every word of a card that he reads before he answers it.
fn all_words(row: &Row) -> String {
    let four = fleetd_infra::owner_wait::CARD_ANSWERS.map(|(key, _)| key);
    let said = ["title", "context", fleetd_infra::owner_wait::TRIED_KEY].into_iter().chain(four).map(|key| sk(row, key));
    said.chain(options(row).iter().flat_map(|o| [sk(o, "label"), sk(o, "consequence")])).collect::<Vec<_>>().join("\n")
}

/// Whether he may answer this card in a room of another computer: it waits for him, it reads whole, and it is none of what is
/// kept for his own page: a grant, a goal's criteria, money, a sign-in or a key, something public, a deletion. Its words say
/// so, or its asker ([`RIGHT`]), who can keep a card here and not let one go; what does not read is kept.
pub fn answered_from_afar(row: &Row) -> bool {
    let options = options(row);
    let words = |key: &str| options.iter().map(|o| s(o, key).trim().to_owned()).filter(|w| !w.is_empty() && w.len() <= 200).collect::<BTreeSet<_>>();
    s(row, "status") == "open" && !filed_by_owner(row) && card_rev(row).is_some() && !s(row, "title").trim().is_empty() && !s(row, "context").trim().is_empty()
        && (2..=MAX_OPTIONS).contains(&options.len()) && row.get("options").and_then(Value::as_array).is_some_and(|all| all.len() == options.len())
        && words("key").len() == options.len() && words("label").len() == options.len()
        && s(row, RIGHT) != KEPT && everyday_card(row) && !carries_goal_criteria(row) && !fleetd_infra::owner_wait::kept_for_him(&all_words(row))
}

/// Whether every typed field of the card and its options is the plain decision shape but for the one grant a
/// plain yes may write: no `grant`, `grants` or `permission` anywhere, no kind but decision/ordinary/answer, and
/// `authorize` only on options — on exactly one of them.
fn voice_typed(row: &Row, options: &[Row]) -> bool {
    let kinds = ["kind", "action_kind", "card_kind", "decision_kind", "action", "grant_kind"];
    let plain = |r: &Row| {
        ["grant", "grants", "permission"].iter().all(|k| r.get(*k).is_none_or(Value::is_null))
            && kinds.iter().all(|k| r.get(*k).is_none_or(|v| v.is_null() || matches!(v.as_str(), Some("decision" | "ordinary" | "answer"))))
    };
    plain(row) && row.get("authorize").is_none_or(Value::is_null)
        && options.iter().all(|o| plain(o) && o.get("authorize").is_none_or(|a| a.is_object() || a.is_null()))
        && options.iter().filter(|o| o.get("authorize").is_some_and(|a| a.is_object())).count() == 1
}

pub fn voice_grant(row: &Row) -> Option<Row> {
    let options = options(row);
    let words = |key: &str| options.iter().map(|o| s(o, key).trim().to_owned()).filter(|w| !w.is_empty() && w.len() <= 200).collect::<BTreeSet<_>>();
    if !(s(row, "status") == "open" && !filed_by_owner(row) && card_rev(row).is_some() && back_at(row).is_none()
        && !s(row, "title").trim().is_empty() && !s(row, "context").trim().is_empty()
        && (2..=MAX_OPTIONS).contains(&options.len()) && row.get("options").and_then(Value::as_array).is_some_and(|all| all.len() == options.len())
        && words("key").len() == options.len() && words("label").len() == options.len()
        && !carries_goal_criteria(row) && voice_typed(row, &options)) {
        return None;
    }
    let grant = options.iter().find(|o| o.get("authorize").is_some_and(Value::is_object))?;
    let auth = grant.get("authorize")?.as_object()?;
    if s(auth, "kind") != "settings" || s(auth, "key").is_empty() {
        return None;
    }
    VOICE_YES_KEYS.contains(&s(auth, "key")).then(|| grant.clone())
}

/// The typed grant of an option in the words the voice reads the exact change aloud.
pub fn grant_said(authorize: &Row) -> String {
    let (action, key) = (s(authorize, "action"), s(authorize, "key"));
    match action {
        "set" => format!("set {key} to {}", py(authorize.get("value"))),
        "add" => format!("add the word {} to {key}", py(authorize.get("value"))),
        "remove" => format!("remove the word {} from {key}", py(authorize.get("value"))),
        _ => format!("revert {key}"),
    }
}

/// A setting's value in one short line: a list as its words.
fn plain_value(v: &Value) -> String {
    let text = match v {
        Value::Array(words) if words.is_empty() => "empty".to_owned(),
        Value::Array(words) => words.iter().map(|w| py(Some(w))).collect::<Vec<_>>().join(", "),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if text.chars().count() > 200 { first_chars(&text, 200) + "..." } else { text }
}

/// How much of a card its answer from afar repeats to who asked, in characters.
const CARD_SAID: usize = 600;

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
    // His press wrote the setting (`apply_grant`): the asker is told so, and runs no command after it.
    let head = match s(&v, "set") { "" => head, set => format!("{head}. Set: {set} His press wrote it, nothing is left to run") };
    let head = if s(&v, "door") == WINDOW_DOOR { format!("[{WINDOW_DOOR}] {head}") } else { head };
    let head = if s(&v, "door").trim().is_empty() { head } else { format!("[ACT] {head}") };
    // Pressed in a room of another computer (`Cards::answer_from_afar`) or by somebody who is not the owner: the turn it opens is
    // refused `fleet decide show`, as each one asked from outside is, so what the card said stands here.
    if !s(&v, "press").is_empty() || of_another(&v) { let said = sk(r, "context");
        return format!("{head} — the card said: {}{}", first_chars(&said, CARD_SAID), if said.chars().nth(CARD_SAID).is_some() { "..." } else { "" });
    }
    decision_dm(head, &id, &v)
}

fn decision_recent(r: &Row, now: f64) -> bool {
    strict_ts_epoch(&delivered_at(r)).is_some_and(|then| now - then <= DECISION_LOSS_WINDOW_S)
}

/// When a delivered ruling reached its asker: its own stamp, else (rows written before it) his verdict's. A later note moves
/// `last_updated` and delivers nothing.
fn delivered_at(r: &Row) -> String {
    [sk(r, "delivered_ts"), sk(&sub(r, "verdict"), "ts")].into_iter().find(|t| !t.is_empty()).unwrap_or_else(|| closed_ts(r))
}

fn request_text(r: &Row) -> String {
    let id = py(r.get("id"));
    format!(
        "[ACT] [decision {id}] the owner asks {} — answer it as its seat: fleet decide answer {id} <choice> ({}). Full card: fleet decide show {id}",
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

// -- the ports: the chat, the author ---------------------------------------------------------------------

/// Record the exact DM identity and, for typed words, its proof before the row becomes visible.
pub type BeforeVerdict<'a> = dyn FnMut(&crate::types::ChatRow, Option<&str>) -> crate::error::Result<()> + 'a;

pub trait Chat: Send + Sync {
    /// Write a DM from `sender` to `to`: its row id, or why not.
    fn dm(&self, to: &str, text: &str, sender: &str) -> Result<String, String>;
    fn verdict_dm(&self, to: &str, text: &str, sender: &str, _before: &mut BeforeVerdict<'_>) -> Result<String, String> {
        self.dm(to, text, sender)
    }
    /// Only a confirmed absence allows a new send after an interrupted verdict.
    fn retry_verdict(&self, _to: &str, _pending: &Row) -> Result<bool, String> { Err(NO_CHAT.into()) }
    fn on_roster(&self, _to: &str) -> Option<bool> {
        None
    }
    /// Post a verified dispatch of `kind` to its pair room; only a confirmed id can mark it delivered.
    fn dispatch_ask(&self, _room: &str, _kind: &str, _text: &str, _key: &str) -> Result<String, String> {
        Err(NO_CHAT.into())
    }
    /// Dispatches are verified machine rows, never a plain DM using a subsystem name.
    fn dispatch_notice(&self, _to: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err(NO_CHAT.into())
    }
    /// Close dispatch ask `id` for `seat`, whose recorded verdict on `tip` answered it.
    fn close_ask(&self, _seat: &str, _id: &str, _tip: &str) -> Result<(), String> {
        Err(NO_CHAT.into())
    }
    /// Post one keyed, signed `ask-close` state-change notice to the asking seat's DM lane.
    fn ask_state_notice(&self, _change: &crate::ackop::AskStateChange<'_>) -> Result<bool, String> {
        Err(NO_CHAT.into())
    }
    fn dm_present(&self, to: &str, id: &str) -> Option<bool>;
    /// The id in the record of the owner's words of what he typed for the DM this chat just wrote; None when none was kept.
    fn words_record(&self) -> Option<String> {
        None
    }
}

/// The member a card's row carries when the act that wrote it has words of his in that record: its id there, and no other
/// copy of them. Every later act drops it — `locked()`'s `remove` above, and `StoreChat::dm`'s clearing of `kept` before it
/// writes — so a row never names another act's record, and a row no record was kept for names none.
const WORDS_RECORD: &str = "words_record";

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
    /// What he typed for this one press, and the signed-in device he typed it on.
    said: Option<(crate::post::Sender, String)>,
    /// The card and option of a press with no word typed, and the signed-in device it was pressed on.
    pressed: Option<(crate::post::Sender, String)>,
    /// The record of those words, once the row to the seat has put them there, and for THIS chat only: `dm` clears it before
    /// it writes, so an act whose words did not reach the record names no record, never the last act's.
    kept: Mutex<Option<String>>,
}

impl StoreChat {
    pub fn new(chat_dir: &Path, state_root: &Path) -> StoreChat {
        StoreChat { chat_dir: chat_dir.to_path_buf(), state_root: state_root.to_path_buf(), settings_root: None, said: None, pressed: None, kept: Mutex::default() }
    }

    /// Bind the estate's `_global` settings root onto the underlying `ChatStore`.
    pub fn with_settings_root(mut self, settings_root: &Path) -> StoreChat {
        self.settings_root = Some(settings_root.to_path_buf());
        self
    }

    /// The words he typed for this press, which the row to the seat then carries with their record. Only a signed-in device of
    /// his gives them; from anywhere else the row says what it always said.
    pub fn with_said(mut self, from: Option<&crate::post::Sender>, words: &str) -> StoreChat {
        self.said = Self::on_his_device(from, words);
        self
    }

    /// The card and option of this press, when he typed no word with it: the row to the seat is then proven his by the record
    /// of the press. Only a signed-in device of his gives it.
    pub fn with_press(mut self, from: Option<&crate::post::Sender>, what: &str) -> StoreChat {
        self.pressed = Self::on_his_device(from, what);
        self
    }

    fn on_his_device(from: Option<&crate::post::Sender>, did: &str) -> Option<(crate::post::Sender, String)> {
        from.filter(|f| f.is_his() && f.from == fleetd_infra::ownerwords::SentFrom::Device && !did.is_empty()).map(|f| (f.clone(), did.to_owned()))
    }

    fn store(&self) -> ChatStore {
        let store = ChatStore::new(&self.chat_dir, &self.state_root);
        match &self.settings_root {
            Some(root) => store.with_settings_root(root),
            None => store,
        }
    }
}

/// The lane of a card's asker, for an answer that somebody pressed who is not the owner, or that he pressed at another computer:
/// a row that this machine signs and that says where it comes from, so no reader takes it for the owner's own word.
pub struct PressChat<'a> {
    pub store: &'a ChatStore,
    pub seed: [u8; 32],
    /// Who pressed, and where, as a sentence says it.
    pub who: String,
    pub place: String,
    /// The same press again is the same row.
    pub key: String,
    pub foreign: Value,
    /// The choice he pressed, as the owner reads it (`members::own_words`).
    pub label: String,
    /// The row that was written, for whoever rings its reader.
    pub row: Mutex<Option<String>>,
}

impl Chat for PressChat<'_> {
    fn dm(&self, to: &str, text: &str, sender: &str) -> Result<String, String> {
        self.verdict_dm(to, text, sender, &mut |_, _| Ok(()))
    }

    fn retry_verdict(&self, to: &str, pending: &Row) -> Result<bool, String> {
        let found = sync_verdict(self.store, to, pending).map_err(|e| e.to_string())?;
        if found { *self.row.lock().unwrap_or_else(|e| e.into_inner()) = Some(sk(pending, "id")); }
        Ok(found)
    }

    fn verdict_dm(&self, to: &str, text: &str, _sender: &str, before: &mut BeforeVerdict<'_>) -> Result<String, String> {
        // Whom the owner lets answer and ask for no work is a guest in the turn this opens, and the words say the same.
        let may = if self.foreign[fleetd_infra::outside::MEMBER] == true { crate::members::MEMBER_MAY } else { crate::members::GUEST_MAY };
        let text = format!("@{to} {text}\nPressed by {} on {}, not said in Fleet: it answers this card and nothing beside it. {may} No answer is needed.", self.who, self.place);
        let mut foreign = self.foreign.clone();
        foreign[crate::members::ANSWERED] = self.label.as_str().into();
        let id = crate::post::foreign_row_before(self.store, &crate::store::dm_room(to), &text, &self.seed, &self.key, foreign, |row| before(row, None)).map_err(|e| e.to_string())?.id.unwrap_or_default();
        if let Ok(mut row) = self.row.lock() { *row = Some(id.clone()); }
        Ok(id)
    }

    fn dm_present(&self, to: &str, id: &str) -> Option<bool> {
        StoreChat::new(&self.store.chat_dir, &self.store.global_dir).with_settings_root(self.store.settings_root()).dm_present(to, id)
    }
}

impl Chat for StoreChat {
    /// The same look Chat's DM asks ([`crate::roster::on_roster`]), read the way a card's name is delivered: a name the
    /// roster does not hold under any spelling may still BE the seat, under a rename or an alias, which
    /// [`crate::roster::resolve_live_seat`] follows to its live key (a rename writes `.dm-redirect`, which the DM follows).
    /// As in Chat, an empty roster is a proven empty one, not a read that failed.
    fn on_roster(&self, to: &str) -> Option<bool> {
        let store = self.store();
        match crate::roster::on_roster(&store, to) {
            Some(true) => Some(true),
            None => None,
            Some(false) => {
                let now = fleetd_infra::time::UtcTimestamp::now().map(|n| n.as_unix_f64() as i64).unwrap_or_default();
                Some(crate::roster::resolve_live_seat(&store, to, now).is_some())
            }
        }
    }

    fn dm(&self, to: &str, text: &str, sender: &str) -> Result<String, String> {
        self.verdict_dm(to, text, sender, &mut |_, _| Ok(()))
    }

    fn retry_verdict(&self, to: &str, pending: &Row) -> Result<bool, String> {
        sync_verdict(&self.store(), to, pending).map_err(|e| e.to_string())
    }

    fn verdict_dm(&self, to: &str, text: &str, sender: &str, before: &mut BeforeVerdict<'_>) -> Result<String, String> {
        let mut store = self.store();
        let attempted = store.card_post.insert(Default::default()).clone();
        // Whatever a previous DM on this chat kept is not this act's record, so it goes before this act writes; the record
        // is named only when this act's own words reached the record of his words.
        *self.kept.lock().unwrap_or_else(|e| e.into_inner()) = None;
        use crate::ownerproof::Did;
        let typed = self.said.as_ref().map(|(from, words)| (from, Did::Typed(words)));
        if let Some((from, did)) = typed.or(self.pressed.as_ref().map(|(from, what)| (from, Did::Pressed(what)))) {
            match crate::ownerproof::dm_with_did(&store, to, sender, text, from, did, before) {
                Ok((id, record)) => {
                    // The card names the record of his words; a press alone left none there.
                    if matches!(did, Did::Typed(_)) {
                        *self.kept.lock().unwrap_or_else(|e| e.into_inner()) = Some(record);
                    }
                    return Ok(id);
                }
                // Only failure of the proof itself permits the fallback. The
                // keyed DM may already stand even when its journal sync failed.
                Err(why) if attempted.get().is_some() => return Err(why),
                // A record that does not write holds nothing back: the seat is told as before, and no record is named.
                Err(why) => eprintln!("chat: what he did on a card was not kept in its record: {why}"),
            }
        }
        let (_, row) = crate::post::dm_before(&store, to, sender, text, &PostOptions::default(), |row| before(row, None)).map_err(|e| e.to_string())?;
        Ok(row.id.unwrap_or_default())
    }

    fn words_record(&self) -> Option<String> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn dispatch_ask(&self, room: &str, kind: &str, text: &str, key: &str) -> Result<String, String> {
        let store = self.store();
        let seed = crate::agreement::load_machine_seed(&store).map_err(|e| e.to_string())?;
        let mut opts = crate::post::machine_options("dispatches", seed.as_ref(), Some(key), None).map_err(|e| e.to_string())?;
        opts.kind = Some(kind.to_owned());
        crate::post::post(&store, room, "dispatches", text, &opts)
            .map_err(|e| e.to_string())?.id.filter(|id| !id.is_empty()).ok_or_else(|| "no dispatch receipt".into())
    }

    fn dispatch_notice(&self, to: &str, text: &str, key: &str) -> Result<(), String> {
        let store = self.store();
        let target = store.resolve_dm_target(&crate::store::dm_room(to)).map_err(|e| e.to_string())?;
        let seed = crate::agreement::load_machine_seed(&store).map_err(|e| e.to_string())?;
        crate::post::machine_row(&store, &target, "dispatches", text, seed.as_ref(), Some(key))
            .map(drop).map_err(|e| e.to_string())
    }

    /// `fleet chat ack ID done --sha TIP` as `seat`: the one ack door, so the ask stops counting as owed everywhere at once.
    fn close_ask(&self, seat: &str, id: &str, tip: &str) -> Result<(), String> {
        let store = self.store();
        // The ack's evidence is a sha of at most 40 hex; a dispatch may name a 64-hex tip.
        let sha = tip.get(..40).unwrap_or(tip).to_owned();
        let args = [id.to_owned(), "done".to_owned(), "--sha".to_owned(), sha];
        let (_, notes, rc) = crate::ackop::Acker { store: &store, settings: &store.settings() }.render(&args, seat, None, None);
        if rc == 0 { Ok(()) } else { Err(notes.join("; ")) }
    }

    fn ask_state_notice(&self, change: &crate::ackop::AskStateChange<'_>) -> Result<bool, String> {
        let store = self.store();
        crate::ackop::tell_ask_state(&store, change, None)
    }

    fn dm_present(&self, to: &str, id: &str) -> Option<bool> {
        if to.is_empty() || id.is_empty() {
            return Some(false);
        }
        let store = self.store();
        let Ok(lanes) = store.dm_lanes(&crate::store::dm_room(to)) else {
            return None;
        };
        // A renamed seat's DM stands in the lane it was sent to. Not found anywhere while one lane does not read is unknown.
        let mut answer = Some(false);
        for lane in &lanes {
            match lane_holds(&store, lane, id) {
                Some(true) => return Some(true),
                None => answer = None,
                Some(false) => {}
            }
        }
        // A restart of the machine takes the notes of renames along with the rooms, and the rooms come back under the names of
        // now: only what stands nowhere in the chat was not delivered.
        lanes.first().filter(|_| answer == Some(false)).map_or(answer, |lane| stands_elsewhere(&store, lane, id))
    }
}

const PENDING_DM: &str = "pending_verdict_dm";

fn verdict_identity(row: &crate::types::ChatRow) -> String {
    fleetd_infra::crypto::sha256_hex(json!([row.from, row.text, row.foreign]).to_string().as_bytes())
}

/// A new door need not have the original device, words or press. Recover the actual
/// row, not a newly rendered verdict, and prove its journal barrier before delivery.
fn sync_verdict(store: &ChatStore, to: &str, pending: &Row) -> crate::error::Result<bool> {
    use crate::error::ChatError;
    let id = s(pending, "id");
    let unknown = || ChatError::UnknownStorage("cannot verify the pending verdict DM; not resending".into());
    if id.is_empty() || s(pending, "body").is_empty() { return Err(unknown()); }
    for lane in store.dm_lanes(&crate::store::dm_room(to))? {
        let _lock = store.room_lock(&lane)?;
        // An interrupted append can leave a torn tail, then be repaired in place.
        // Do not treat an incremental index miss as permission to repeat an order.
        use crate::read::{each_row_span_from, open_room, Line};
        let Some(file) = open_room(&store.room_path(&lane))? else { continue };
        let (mut found, mut damaged) = (None, false);
        let end = each_row_span_from(&file, 0, |_, _, line| match line {
            Line::Row(row) if row.id.as_deref() == Some(id) => {
                if found.replace(row).is_some() { damaged = true; }
            }
            Line::Row(_) => (),
            Line::Torn | Line::Undecodable => damaged = true,
        })?;
        if damaged || end != file.metadata()?.len() { return Err(unknown()); }
        let Some(row) = found else { continue };
        if verdict_identity(&row) != s(pending, "body") { return Err(unknown()); }
        file.sync_data()?;
        crate::rotate_flush::journal_replayed(store, &lane, &row)?;
        return Ok(true);
    }
    Ok(false)
}

/// Whether the row `id` stands in the lane `target`; None when the lane does not read.
fn lane_holds(store: &ChatStore, target: &str, id: &str) -> Option<bool> {
    let path = store.room_path(target);
    // Fail closed on symlinks or non-regular files (matching `read_checked_render`'s `open_no_follow`).
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => {}
        Ok(_) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    }
    let pre = crate::statkey::settled(&path);
    let key = |stamp: crate::statkey::Stamp| (path.clone(), stamp, id.to_owned());
    if let Some(stamp) = pre {
        if let Some(&present) = dm_present_hold().lock().ok().as_ref().and_then(|m| m.get(&key(stamp))) {
            return Some(present);
        }
    }
    // The room's row index file names its ids, so a long DM lane is not read whole; `read_checked_render` only when the
    // index is suspect.
    let tids = std::collections::BTreeSet::from([id.to_owned()]);
    let present = match crate::rowindex::scan_room(store, target, &tids, &[]) {
        crate::rowindex::RoomScan::Covered { found, fault } => {
            if fault.is_some() {
                return None;
            }
            !found.is_empty()
        }
        crate::rowindex::RoomScan::Suspect => {
            let checked = read_checked_render(store, target);
            if checked.fault.is_some() {
                return None;
            }
            !checked.matching(id).is_empty()
        }
    };
    if let Some(one) = pre {
        if crate::statkey::settled(&path) == Some(one) {
            hold_dm_present(key(one), present);
        }
    }
    Some(present)
}

/// Whether the chat holds the row `id` in another lane, or cut it out of one when that grew too long
/// ([`crate::locate::stood`]); None while one of the lanes it may stand in does not read, and that is never held. Held until a lane comes, goes or is cut: each of those changes the folder of the lanes.
fn stands_elsewhere(store: &ChatStore, lane: &str, id: &str) -> Option<bool> {
    let path = store.room_path(lane);
    let folder = path.parent()?;
    let stamp = || std::fs::symlink_metadata(folder).ok().and_then(|m| crate::statkey::checked_stamp_of(&m)).filter(|s| crate::statkey::is_settled(*s));
    let pre = stamp();
    let key = |stamp| (folder.to_path_buf(), stamp, id.to_owned());
    if let Some(stood) = pre.and_then(|at| dm_present_hold().lock().ok()?.get(&key(at)).copied()) { return Some(stood); }
    let stood = crate::locate::stood(store, id)?;
    if let Some(at) = pre.filter(|at| stamp() == Some(*at)) { hold_dm_present(key(at), stood); }
    Some(stood)
}

fn hold_dm_present(key: DmPresentKey, present: bool) {
    if let Ok(mut held) = dm_present_hold().lock() {
        if held.len() >= DM_PRESENT_CACHE_MAX { held.clear(); }
        held.insert(key, present);
    }
}

/// Bounded per-(lane path, settled stamp, id) memory of [`StoreChat::dm_present`] answers.
const DM_PRESENT_CACHE_MAX: usize = 2048;

type DmPresentKey = (PathBuf, crate::statkey::Stamp, String);

static DM_PRESENT_HOLD: OnceLock<Mutex<HashMap<DmPresentKey, bool>>> = OnceLock::new();

fn dm_present_hold() -> &'static Mutex<HashMap<DmPresentKey, bool>> {
    DM_PRESENT_HOLD.get_or_init(|| Mutex::new(HashMap::new()))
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
    /// [`PEOPLE_ANSWER`] as it was read last; until then no.
    people_answer: bool,
    /// Only a line’s own book carries this narrow exception, never the console’s.
    site_admins: Option<String>,
    pub max_options: usize,
    /// `owner_asks.enabled`: whether a close records what cites the card.
    pub citations: bool,
    /// `owner_asks.update_due_h`: the hours a citer has to follow a close.
    pub citation_due_h: u64,
    /// `asks.refuse_pasted_command`: whether a seat's card that hands the owner a command to paste is refused.
    pub refuse_commands: bool,
}

/// One verified ruling of the owner on a setting: the card, the verdict's time as it stands there, and the words that it sets, in
/// his order; None takes the setting back.
pub struct Ruling<'a> {
    pub card: &'a str,
    pub at: &'a str,
    pub words: Option<Vec<String>>,
    /// Its time, then its place among the ledger's rulings.
    rank: (i64, u32, usize),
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
            people_answer: false,
            site_admins: None,
            max_options: MAX_OPTIONS,
            citations: true,
            citation_due_h: 24,
            refuse_commands: true,
        }
    }

    /// Why a seat's card may not be written: its title, body or an option hands the owner a command to paste. The card
    /// writers ask it themselves; a door asks first only when it writes something else before its card.
    pub fn pasted_command<'a>(&self, title: &str, context: &str, options: &'a [Value]) -> Option<String> {
        let half = |o: &'a Value, key: &str| o.get(key).and_then(Value::as_str).unwrap_or_default();
        let options: Vec<(&str, &str)> = options.iter().map(|o| (half(o, "label"), half(o, "consequence"))).collect();
        (self.refuse_commands && Reader.card(title, context, &options))
            .then(|| format!("REFUSED — {RIGHT_WAY} A card says what each choice leads to; the agent runs what he picks."))
    }

    pub fn set_owner_names<I: IntoIterator<Item = String>>(&mut self, names: I) {
        self.owner_names = names.into_iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect();
    }

    /// Whether a project's people answer its everyday cards, as the owner has set it by now. Whoever asks reads it anew.
    pub fn set_people_answer(&mut self, settings: &Settings) { self.people_answer = settings.flag(PEOPLE_ANSWER); }

    /// Refresh even when the settings cannot be read: a cached book must not keep yesterday's Yes.
    pub fn set_line_answers(&mut self, people: bool, admins: Option<String>) {
        self.people_answer = people;
        self.site_admins = admins;
    }

    /// The project whose people may answer this card, beside the owner: it was filed for that project, it is an everyday one by
    /// its name and by its words, it waits, and the owner has let them. None: it is the owner's alone, as every card before.
    pub fn people_of(&self, row: &Row) -> Option<String> {
        (s(row, RIGHT) == EVERYDAY && answered_from_afar(row)).then(|| sk(row, FOR))
            .filter(|project| !project.is_empty() && (self.people_answer || self.site_admins.as_ref() == Some(project)))
    }

    /// The project whose people read this card on their own page: one that waits for them ([`Self::people_of`]), or that did and was
    /// answered lately, so that everybody there sees whose answer stands. Like the first, only while the owner lets them answer.
    pub fn people_read(&self, row: &Row) -> Option<String> {
        if !matches!(s(row, "status"), "decided" | "delivered") || !decision_recent(row, now()) { return self.people_of(row); }
        let mut asked = row.clone();
        asked.insert("status".into(), json!("open"));
        self.people_of(&asked)
    }

    /// Who gave the answer that stands on a card, and which, for whoever answers second; None while there is none.
    pub fn first_answer(&self, row: &Row) -> Option<String> {
        let verdict = Some(sub(row, "verdict")).filter(|verdict| !verdict.is_empty())?;
        let who = self.answered_by(&verdict).unwrap_or_else(|| "The owner".to_owned());
        Some(stands(&format!("{who} answered it already"), &verdict))
    }

    pub fn is_owner(&self, name: &str) -> bool {
        let s = name.trim().to_lowercase();
        !s.is_empty() && (s == OWNER || self.owner_names.contains(&s))
    }

    pub fn owner_name(&self) -> String {
        self.owner_names.iter().next().cloned().unwrap_or_else(|| OWNER.to_owned())
    }

    /// Who answered when it was not the owner, as a page or a message names them; None for his own answer. A person's name that
    /// is also one of his is said with the home it came from. A row with no person on it names the home alone.
    pub fn answered_by(&self, verdict: &Row) -> Option<String> {
        if !of_another(verdict) {
            return Some(sk(verdict, "by")).filter(|by| !by.is_empty() && !self.is_owner(by));
        }
        Some(match sk(&sub(verdict, "person"), "name") {
            name if name.is_empty() => "Somebody else".to_owned(),
            name if self.is_owner(&name) => match sk(verdict, "home") { home if home.is_empty() => format!("another {name}"), home => format!("{name} of {home}") },
            name => name,
        })
    }

    /// The project a card is filed for and the kind of right its asker named ("" when it named none), or why it is not filed.
    /// A name found here is registered on this computer; whether its people read Fleet's rooms is not said by it.
    fn addressed(&self, answers: &Map<String, Value>) -> Result<Option<(String, String)>, String> {
        let word = |key: &str| answers.get(key).map(|v| v.as_str().unwrap_or("").trim().to_owned());
        let Some(project) = word(FOR) else {
            return if answers.contains_key(RIGHT) { Err("--right says who of a project may answer, so it goes with --for PROJECT. Nothing was filed".into()) } else { Ok(None) };
        };
        let right = word(RIGHT);
        if let Some(other) = right.as_deref().filter(|r| ![EVERYDAY, KEPT].contains(r)) {
            return Err(format!("--right is {EVERYDAY} or {KEPT}, not {}. Nothing was filed", repr(other)));
        }
        let known = self.book.path.parent().and_then(registered_projects)
            .ok_or_else(|| format!("the list of projects (registry.json) does not read, so whether {} is one is UNKNOWN. Nothing was filed", repr(&project)))?;
        if !known.contains_key(&project) {
            return Err(format!("--for takes a project's name as `fleet projects list` writes it, and {} is none. Nothing was filed", repr(&project)));
        }
        Ok(Some((project, right.unwrap_or_default())))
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
        self.book.rows.values().filter(|r| s(r, "status") == "open" && !filed_by_owner(r) && back_at(r).is_none()).count()
    }

    fn locked<T>(
        &mut self,
        rid: &str,
        what: &str,
        write: impl FnOnce(&mut Cards, Row) -> Result<T, Refused>,
    ) -> Result<T, Refused> {
        let path = self.book.path();
        let _held = self.book.lock()
            .map_err(|why| Refused::No(format!("ledger unwritable ({path}) — {what} NOT recorded: {why}")))?;
        self.book.read().map_err(|why| {
            let text = format!("decision ledger unavailable: {why}");
            if self.book.strict { Refused::Unavailable(text) } else { Refused::No(text) }
        })?;
        let Some(mut r) = self.book.rows.get(rid).cloned() else {
            return Err(Refused::No(format!("no such decision card: {rid} (fleet decide list)")));
        };
        r.remove(WORDS_RECORD);
        write(self, r)
    }

    /// The record of his words exists once the DM of an act is written, after the card's row: the card's next row names it.
    /// The act stands without it, so a ledger that refuses this row only says so in the log.
    fn name_record(&mut self, chat: &dyn Chat, row: &mut Row) {
        let Some(record) = chat.words_record() else { return };
        let rid = sk(row, "id");
        let named = self.locked(&rid, "record id", |cards, mut r| {
            r.insert(WORDS_RECORD.into(), json!(record));
            cards.put(&r, "record id")?;
            Ok(r)
        });
        match named {
            Ok(r) => *row = r,
            Err(Refused::No(why) | Refused::Unavailable(why)) => eprintln!("chat: card {rid} does not name record {record}: {why}"),
            Err(_) => eprintln!("chat: card {rid} does not name record {record}"),
        }
    }

    fn put(&mut self, row: &Row, what: &str) -> Result<(), Refused> {
        self.book.append(row).map_err(|why| Refused::No(format!("ledger unwritable ({}) — {what} NOT recorded: {why}", self.book.path())))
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

    #[allow(clippy::too_many_arguments)] // as `file_request` below: a card is filed with everything it is made of.
    pub fn file_decision(
        &mut self,
        title: &str,
        context: &str,
        options: Vec<Value>,
        asker: &str,
        refs: Vec<String>,
        source: Option<String>,
        answers: &Map<String, Value>,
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
        if let Some(why) = grant_error(&options)
            .or_else(|| self.pasted_command(&title, context, &options))
            .or_else(|| page_word_error(&options))
        {
            return Err(why);
        }
        let addressed = self.addressed(answers)?;
        let options = if options.is_empty() { default_options() } else { options };
        let ts = now_ts();
        let row = obj(json!({
            "id": new_id()?, "ts": ts, "kind": "decision", "title": title, "context": context.trim(), "options": options,
            "asker": asker, "refs": trim_refs(&refs),
            "source": source.unwrap_or_else(|| "cli".into()), "status": "open", "verdict": null, "comments": [],
            "owner_pushed_ts": null, "delivered_ref": null, "last_updated": ts, "rev": 1, "revisions": [], "rev_ts": ts,
            "answering_comment_ts": null, CLAIM: null,
        }));
        let mut row = row;
        for key in fleetd_infra::owner_wait::CARD_ANSWERS.iter().map(|(key, _)| *key)
            .chain([fleetd_infra::owner_wait::TRIED_KEY, fleetd_infra::owner_wait::NOT_READ_BACK_KEY]) {
            if let Some(words) = answers.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
                row.insert(key.to_owned(), Value::from(words.to_owned()));
            }
        }
        if let Some((project, named)) = addressed {
            row.insert(RIGHT.into(), json!(right_of(&row, &named)));
            row.insert(FOR.into(), json!(project));
        }
        self.book.append_locked(&row)
            .map_err(|why| format!("ledger unwritable ({}) — card NOT recorded: {why}", self.book.path()))?;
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
        once: &str,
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
        if let Some(why) = page_word_error(&options) {
            return Err(why);
        }
        // The page's `once`, as a room's message has it: the same request sent again under it finds the card the first send
        // filed, and files and tells nothing.
        if !once.is_empty() {
            self.book.read()?;
            if let Some(row) = self.book.rows.values().find(|r| s(r, "idem_key") == once && filed_by_owner(r)) {
                return Ok((row.clone(), None));
            }
        }
        let ts = now_ts();
        let owner = self.owner_name();
        let mut row = obj(json!({
            "id": new_id()?, "ts": ts, "kind": "decision", "title": title, "context": context.trim(), "options": options,
            "asker": owner, "to": to, FILED_BY: OWNER, "refs": trim_refs(&refs), "source": "web",
            "status": "open", "verdict": null, "comments": [], "owner_pushed_ts": ts, CLAIM: null, "delivered_ref": null,
            "last_updated": ts, "rev": 1, "revisions": [], "rev_ts": ts, "answering_comment_ts": null,
        }));
        if !once.is_empty() {
            row.insert("idem_key".into(), Value::from(once));
        }
        self.book.append_locked(&row)
            .map_err(|why| format!("ledger unwritable ({}) — card NOT recorded: {why}", self.book.path()))?;
        let problem = chat.dm(to, &request_text(&row), &owner).err().map(|e| {
            format!("the card is on the ledger, but {to} was not told: {e} (fleet decide show {})", s(&row, "id"))
        });
        self.name_record(chat, &mut row);
        Ok((row, problem))
    }

    pub fn decide(&mut self, rid: &str, choice: &str, comment: &str, by: By<'_>, rev: Option<i64>) -> Result<Row, Refused> {
        let (author, door) = self.require_owner_door(by, "cast a verdict", "cast a verdict", &verdict_door())?;
        self.locked(rid, "verdict", |cards, r| {
            // The writer lock covers classification, revision check and append.
            if door == WINDOW_DOOR && his_alone(&r) {
                return Err(Refused::No(WINDOW_REFUSAL.to_owned()));
            }
            if is_voice_door(&door) && voice_grant(&r).is_none() {
                return Err(Refused::No(VOICE_REFUSAL.to_owned()));
            }
            if filed_by_owner(&r) {
                return Err(Refused::No(format!("card {rid} is a request you filed to {}, and its answer is that seat's; edit or withdraw it, and answer a card filed to you. Nothing was recorded", py(or(r.get("to"), Some(&json!("a seat")))))));
            }
            if let Some(closed) = closed_refusal(&r) {
                return Err(closed);
            }
            if s(&r, "status") != "open" {
                let v = sub(&r, "verdict");
                let who = cards.answered_by(&v).map_or_else(|| "You already answered this one".to_owned(), |who| format!("{who} answered it already"));
                return Err(Refused::No(stands(&who, &v)));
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
                let action = grant.get("action").and_then(Value::as_str).unwrap_or("");
                let key = s(grant, "key");
                let live = cards.apply_grant(rid, grant, &door)?;
                verdict.insert("set".into(), json!(format!("{key} is now {}.", plain_value(&live))));
                if matches!(action, "add" | "remove") {
                    let word = s(grant, "value");
                    let ruled = cards.newest_ruled_words(key);
                    let value: Vec<&str> = live.as_array().into_iter().flatten().filter_map(Value::as_str)
                        .filter(|w| *w == word || ruled.contains(*w)).collect();
                    fact.insert("action".into(), json!("set"));
                    fact.insert("op".into(), json!(action));
                    fact.insert("word".into(), json!(word));
                    fact.insert("value".into(), json!(value));
                }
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

    /// His press on a card in a room of `home`, another computer, by the id `press` it has there: the same press again is the
    /// same answer. It is no word of his own in Fleet: `by` is that home, never one of his names, and it came through no door of
    /// his, so nothing that asks a verdict for his grant (those two are what it asks) finds one here, and it mints none.
    pub fn answer_from_afar(&mut self, rid: &str, label: &str, rev: i64, home: &str, press: &str) -> Result<Row, Refused> {
        if self.is_owner(home) || home.is_empty() || press.is_empty() {
            return Err(Refused::No("no other computer is named for this answer. Nothing was recorded".into()));
        }
        self.pressed(rid, label, rev, home, press, None)
    }

    /// The press of one of the people a card is for ([`FOR`]): at the home of that project, `afar` the home and the id the press
    /// has there, or on this console, where he stands on the owner's list. `by` is his id, never one of the owner's names,
    /// whatever he is called; like [`Cards::answer_from_afar`] it came through no door of the owner's and mints nothing. Who may
    /// is said by [`may`] alone, of the project the card is for, or of this computer where it is the owner's ([`Cards::people_of`]).
    pub fn answer_from_person(&mut self, rid: &str, label: &str, rev: i64, who: &Person, afar: Option<(&str, &str)>) -> Result<Row, Refused> {
        let (project, (home, press)) = match (&who.by, afar) {
            (Known::Linked { project, .. }, Some((home, press))) if !press.is_empty() && !self.is_owner(home) => (project, (home, press)),
            (Known::LocalProject { project, .. }, None) => (project, (fleetd_infra::outside::HERE, "")),
            _ => return Err(Refused::No("this is no press of a project's own people. Nothing was recorded".into())),
        };
        if ![&who.id, &who.name, project, home].into_iter().all(|word| !word.trim().is_empty() && word.len() <= PERSON_WORD_MAX) || self.is_owner(&who.id) {
            return Err(Refused::No("it is not said whole who pressed. Nothing was recorded".into()));
        }
        let said = obj(json!({"person": crate::ownerproof::person(who), "project": project, "home": home}));
        self.pressed(rid, label, rev, &who.id, press, Some((who, said)))
    }

    /// The one writer of an answer that is not the owner's own ruling. `person`: one of the people a card is for, with what the
    /// record says of him; None: the owner, pressing at another computer.
    fn pressed(&mut self, rid: &str, label: &str, rev: i64, by: &str, press: &str, person: Option<(&Person, Row)>) -> Result<Row, Refused> {
        self.locked(rid, "answer", |cards, mut r| {
            let before = sub(&r, "verdict");
            if !press.is_empty() && s(&before, "press") == press && s(&before, "by") == by {
                return Ok(r);
            }
            if let Some(closed) = closed_refusal(&r) {
                return Err(closed);
            }
            if let Some(first) = cards.first_answer(&r) {
                return Err(Refused::No(first));
            }
            if let Some((who, _)) = &person {
                let project = cards.people_of(&r);
                if !cards.people_answer && cards.site_admins.is_some() {
                    use fleetd_room::people::Role;
                    if !matches!(who.by, Known::Linked { .. }) || !matches!(who.role, Role::Owner | Role::Admin) {
                        return Err(Refused::No("Only this project’s owner and admins can answer here.".into()));
                    }
                }
                if !may(who, Right { to: To::AnswerCard, of: project.as_deref().map_or(Of::Computer, Of::Project) }) {
                    return Err(Refused::No(format!("card {rid} does not wait for an answer of {}. Nothing was recorded", who.name)));
                }
            }
            if !answered_from_afar(&r) {
                return Err(Refused::No(format!("card {rid} is not open, or it is answered on his own page alone. Nothing was recorded")));
            }
            if let Some(now) = card_rev(&r).filter(|now| *now != rev) {
                return Err(Refused::Stale(format!("card {rid} reads rev {now} now, and the answer is to rev {rev}. Nothing was recorded"), now));
            }
            let Some(opt) = options(&r).into_iter().find(|o| s(o, "label").trim() == label) else {
                return Err(Refused::No(no_option(&r, rid, label)));
            };
            let ts = now_ts();
            let mut verdict = obj(json!({"choice": opt.get("key"), "label": opt.get("label"), "consequence": opt.get("consequence"),
                "comment": "", "by": by, "door": null, "press": press, "ts": ts, "rev": rev}));
            if press.is_empty() { verdict.remove("press"); }
            verdict.extend(person.map(|(_, said)| said).unwrap_or_default());
            r.insert("verdict".into(), Value::Object(verdict));
            r.insert("status".into(), json!("decided"));
            r.insert("last_updated".into(), json!(ts));
            cards.put(&r, "answer")?;
            Ok(r)
        })
    }

    /// His newest verified ruling on `key`; same-second ties go by the ledger's order. The hooks ask this before work outside.
    pub fn newest_ruling<'a>(&'a self, key: &'a str) -> Option<Ruling<'a>> { self.rulings(key).max_by_key(|ruling| ruling.rank) }

    /// The words that ruling names. Read under the ledger lock `decide` holds.
    fn newest_ruled_words(&self, key: &str) -> BTreeSet<String> {
        self.newest_ruling(key).and_then(|ruling| ruling.words).into_iter().flatten().collect()
    }

    /// Every word any of his rulings on `key` named: the projects that ever stood there (the console's Guards page).
    pub fn every_ruled_word(&self, key: &str) -> BTreeSet<String> {
        self.rulings(key).filter_map(|ruling| ruling.words).flatten().collect()
    }

    /// Each verified ruling on `key`: a decided or delivered card that a seat filed, ruled by him and nobody else, through a door.
    fn rulings<'a>(&'a self, key: &'a str) -> impl Iterator<Item = Ruling<'a>> + 'a {
        self.book.rows.iter().filter_map(move |(id, r)| {
            if id.is_empty() || s(r, "id") != id || filed_by_owner(r) || !matches!(s(r, "status"), "decided" | "delivered") {
                return None;
            }
            let v = r.get("verdict")?.as_object()?;
            if s(v, "door").trim().is_empty() || of_another(v) || !self.is_owner(s(v, "by")) {
                return None;
            }
            let at = s(v, "ts");
            let (secs, nanos) = UtcTimestamp::parse_rfc3339(at).or_else(|| UtcTimestamp::parse_iso_utc(at))?.unix_parts();
            let auth = v.get("authorize")?.as_object()?;
            if s(auth, "kind") != "settings" || s(auth, "key") != key {
                return None;
            }
            let words = match s(auth, "action") {
                "set" => Some(auth.get("value")?.as_array()?.iter()
                    .map(|word| word.as_str().filter(|word| !word.trim().is_empty()).map(str::to_owned)).collect::<Option<Vec<_>>>()?),
                "revert" => None,
                _ => return None,
            };
            Some(Ruling { card: id, at, words, rank: (secs, nanos, self.book.verdict_seq(id).unwrap_or(0)) })
        })
    }

    /// Write the grant he pressed (`set`, `add`, `remove` or `revert`) as him, atomically against live `settings.json`
    /// under `settings.json.lock`, re-validating catalog and `word_grammar` laws fail-closed before any write. Answers
    /// what the key then reads; a value that stood already is no error.
    fn apply_grant(&self, rid: &str, grant: &Row, door: &str) -> Result<Value, Refused> {
        let Some(catalog) = shipped_fleet_catalog() else {
            return Err(Refused::No(GRANTS_NOT_BUILT.into()));
        };
        if let Some(why) = authorize_field_error(&Value::Object(grant.clone()), catalog) {
            return Err(Refused::No(why));
        }
        let (action, key, word) = (s(grant, "action"), s(grant, "key"), s(grant, "value"));
        let Some(global_dir) = self.book.path.parent() else {
            return Err(Refused::No(format!("cannot resolve settings directory beside {}", self.book.path())));
        };
        let settings_root = effective_settings_root(global_dir);
        let product = Product::fleet(settings_root, None, Catalog::shipped_fleet_arc());
        let named = if word.is_empty() { String::new() } else { format!("{word} ") };
        let because = format!("owner decision card decide:{rid} ({action} {named}via {door})");
        let opts = SetOpts { because: &because, ends_elsewhere: true, ..SetOpts::default() };
        let (owner, admit) = (self.owner_name(), |_: &str| Ok(()));
        let wrote = match action {
            "add" | "remove" => {
                let op = if action == "add" { WordOp::Add } else { WordOp::Remove };
                return product.apply_word_op(key, op, word, &owner, &opts, &admit).map(|a| json!(a.new_words)).map_err(Refused::No);
            }
            // As the settings page writes: he named the whole value, so it may take out words and empty the list.
            "set" => product.set_key(key, val::from_serde(&grant["value"]), &owner, &SetOpts { follow_default: true, replace: true, ..opts }, &admit),
            _ => product.revert_keys(Some(&[key.to_owned()]), false, &owner, &RevertOpts { because: &because, ..RevertOpts::default() }, &admit),
        };
        match wrote {
            WriteResult::Wrote { new_value, .. } => Ok(val::to_serde(&new_value)),
            WriteResult::Unchanged(_) => Ok(product.lookup(key, None).map_or(Value::Null, |(v, _)| val::to_serde(&v))),
            WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => Err(Refused::No(why)),
            WriteResult::UnknownKey(key) => Err(Refused::No(format!("{key} is not a settings key"))),
            WriteResult::VersionConflict => Err(Refused::No("the settings changed while this press was read; nothing was set".into())),
        }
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
                        if let Err(why) = cards.book.append(&r) {
                            return Err(Refused::No(format!("delivery evidence for {rid} is GONE but the ledger refused the reopen snapshot ({}: {why}) — NOT resending: the durable record precedes the side effect", cards.book.path())));
                        }
                    }
                }
            }
            let pending = sub(&r, PENDING_DM);
            let resume = r.contains_key(PENDING_DM) && chat.retry_verdict(&asker, &pending)
                .map_err(|e| Refused::No(format!("delivery to {asker} not confirmed: {e}")))?;
            let (dm, record) = if resume {
                (sk(&pending, "id"), pending.get(WORDS_RECORD).and_then(Value::as_str).map(str::to_owned))
            } else {
                r.extend(cited);
                let ruled = sub(&r, "verdict");
                let who = cards.answered_by(&ruled);
                let text = verdict_text(&r, who.as_deref()) + &close_tail(&r);
                let sender = if who.is_some() { s(&ruled, "by") } else { &owner };
                // Under the card lock, before the room write. A failure to save the
                // final delivered snapshot must not invite another order either.
                let dm = chat.verdict_dm(&asker, &text, sender, &mut |dm, proof| {
                    r.insert(PENDING_DM.into(), json!({"id":dm.id, "body":verdict_identity(dm), WORDS_RECORD:proof}));
                    cards.put(&r, "pending delivery").map_err(|e| crate::error::ChatError::UnknownStorage(e.text().into()))
                }).and_then(|id| if id.is_empty() { Err("no row".into()) } else { Ok(id) })
                    .map_err(|why| Refused::No(format!("delivery to {asker} failed: {why} — card stays '{}' (visible on the queue); retry: fleet decide deliver {rid}", s(&r, "status"))))?;
                (dm, chat.words_record())
            };
            let mut row = r;
            row.remove(PENDING_DM);
            row.insert("status".into(), json!("delivered"));
            row.insert("delivered_ref".into(), json!(dm));
            if let Some(record) = record { row.insert(WORDS_RECORD.into(), json!(record)); }
            let ts = now_ts();
            row.insert("delivered_ts".into(), json!(ts));
            row.insert("last_updated".into(), json!(ts));
            if let Err(why) = cards.book.append(&row) {
                return Err(Refused::No(format!("DM sent to {asker} but the ledger append failed ({}: {why}); retry: fleet decide deliver {rid}", cards.book.path())));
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
        let mut row = self.locked(rid, "comment", |cards, r| {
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
        if door.is_none() && recipient_matches(&who, &asker) {
            return Ok((row, None));
        }
        let to = if door.is_some() && filed_by_owner(&row) { py(row.get("to")) } else { asker };
        let sender = if door.is_some() { self.owner_name() } else { who.clone() };
        let tag = if door.is_some() { "[ACT] " } else { "" };
        let note = format!("{tag}[decision {rid}] {who} comment on {}: {text}", pyrepr(row.get("title")));
        let problem = chat.dm(&to, &note, &sender).err().map(|e| format!("comment recorded; DM to {to} failed: {e}"));
        self.name_record(chat, &mut row);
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
        answers: &Map<String, Value>,
    ) -> Result<(Row, Option<String>), Refused> {
        let (door, author) = self.seat_or_owner(by, "revise a decision card", REVISE_DOOR)?;
        if context.trim().is_empty() {
            return Err(Refused::No("a revised card needs its context paragraph".into()));
        }
        let options = if options.is_empty() { default_options() } else { options };
        if door && options.iter().any(|o| o.get("authorize").is_some_and(Value::is_object)) {
            return Err(Refused::No("a request card the owner files to a seat carries no typed grant: a seat's answer mints nothing (typed grants on cards are owner-deferred). Nothing was recorded".into()));
        }
        let pasted = || self.pasted_command(title, context, &options).filter(|_| !door);
        if let Some(why) = grant_error(&options).or_else(pasted).or_else(|| page_word_error(&options)) {
            return Err(Refused::No(why));
        }
        let mut row = self.locked(rid, "revision", |cards, r| {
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
            let answers: Vec<_> = answers.iter().filter(|(key, words)| r.get(*key) != Some(words)).collect();
            if answers.is_empty() && Some(&new_title) == r.get("title") && context.trim() == sk(&r, "context").trim() && options == old_options {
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
            // Of those too the words that stood before stay with their revision.
            if let Some(Value::Object(before)) = revisions.last_mut() { before.extend(answers.iter().map(|(key, _)| ((*key).clone(), r.get(*key).cloned().unwrap_or(Value::Null)))); }
            let mut row = r;
            row.extend(answers.into_iter().map(|(key, words)| (key.clone(), words.clone())));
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
            // New words need a new look, and a revision calls them nothing: what was kept stays so.
            if row.contains_key(FOR) {
                let right = right_of(&row, if s(&row, RIGHT) == KEPT { KEPT } else { "" });
                row.insert(RIGHT.into(), json!(right));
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
        self.name_record(chat, &mut row);
        Ok((row, problem))
    }

    pub fn withdraw(&mut self, chat: &dyn Chat, rid: &str, because: &str, by: By<'_>) -> Result<(Row, Option<String>), Refused> {
        let (door, author) = self.seat_or_owner(by, "withdraw a decision card", WITHDRAW_DOOR)?;
        let because = collapse(because);
        if because.is_empty() {
            return Err(Refused::No("a withdrawal needs its reason (--because). Nothing was recorded".into()));
        }
        let cited = self.close_fields(rid);
        let mut row = self.locked(rid, "withdrawal", |cards, r| {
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
            format!("withdrawn, but {to} was not told: {e} (fleet decide show {rid})")
        });
        self.name_record(chat, &mut row);
        Ok((row, problem))
    }

    pub fn dismiss(&mut self, chat: &dyn Chat, rid: &str, because: &str, by: By<'_>) -> Result<(Row, Option<String>), Refused> {
        let (_, door) = self.require_owner_door(by, "dismiss a decision card", &format!("dismiss card {rid}"), &dismiss_door())?;
        let because = collapse(because);
        if because.is_empty() {
            return Err(Refused::No("a dismissal needs its reason (because). Nothing was recorded".into()));
        }
        let cited = self.close_fields(rid);
        let mut row = self.locked(rid, "dismissal", |cards, r| {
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
            format!("dismissed, but {asker} was not told: {e} (fleet decide show {rid})")
        });
        self.name_record(chat, &mut row);
        Ok((row, problem))
    }

    /// His press on a card that waits for him, in the ledger the card names. The two ledgers mint their ids apart, so one id
    /// may stand in both: a caller that names no ledger is refused then, and never closes the other one. A press that changes
    /// nothing writes nothing and tells nobody.
    pub fn press(&mut self, asks: &mut Book, chat: &dyn Chat, ledger: Option<OwnerLedger>, rid: &str, press: Press<'_>, by: By<'_>) -> Result<(Row, Option<String>), Refused> {
        let (_, door) = self.require_owner_door(by, "close or put off a card", &format!("press on card {rid}"), &dismiss_door())?;
        let ledger = match ledger {
            Some(named) => named,
            None => {
                asks.read().map_err(|why| Refused::Unavailable(format!("owner-ask ledger unavailable: {why}")))?;
                self.book.read().map_err(|why| Refused::Unavailable(format!("decision ledger unavailable: {why}")))?;
                match (asks.rows.contains_key(rid), self.book.rows.contains_key(rid)) {
                    (true, true) => return Err(Refused::No(format!("{rid} is a decision card and an ask: name its kind. Nothing was recorded"))),
                    (true, false) => OwnerLedger::Asks,
                    (false, _) => OwnerLedger::Decisions,
                }
            }
        };
        match (ledger, press) {
            (OwnerLedger::Asks, press) => self.press_ask(asks, chat, rid, press, &door),
            (OwnerLedger::Decisions, Press::Done(words)) => self.dismiss(chat, rid, if words.trim().is_empty() { "no answer needed" } else { words }, by),
            (OwnerLedger::Decisions, Press::NotNow { until, back }) => self.put_off(chat, rid, until, back, &door),
            (OwnerLedger::Decisions, Press::Answer(_)) => Err(Refused::No(format!("card {rid} takes his words as its verdict. Nothing was recorded"))),
        }
    }

    fn put_off(&mut self, chat: &dyn Chat, rid: &str, until: i64, back: &str, door: &str) -> Result<(Row, Option<String>), Refused> {
        let mut row = self.locked(rid, "Not now", |cards, r| {
            if filed_by_owner(&r) || s(&r, "status") != "open" {
                return Err(closed_refusal(&r).unwrap_or_else(|| Refused::No(format!("card {rid} does not wait for the owner. Nothing was recorded"))));
            }
            let row = put_off_row(r, until, door)?;
            cards.put(&row, "Not now")?;
            Ok(row)
        })?;
        let note = format!("[decision {rid}] the owner pressed Not now on {}: it stays open and comes back to him {back}", repr(&sk(&row, "title")));
        let problem = self.tell(chat, &sk(&row, "asker"), &note);
        self.name_record(chat, &mut row);
        Ok((row, problem))
    }

    fn press_ask(&self, asks: &mut Book, chat: &dyn Chat, rid: &str, press: Press<'_>, door: &str) -> Result<(Row, Option<String>), Refused> {
        let unwritable = |path: String| Refused::No(format!("ledger unwritable ({path}), so the press was NOT recorded"));
        let _held = asks.lock().map_err(unwritable)?;
        asks.read().map_err(|why| Refused::Unavailable(format!("owner-ask ledger unavailable: {why}")))?;
        let Some(mut r) = asks.rows.get(rid).cloned() else { return Err(Refused::No(format!("no such ask: {rid}"))) };
        r.remove(WORDS_RECORD);
        if s(&r, "status") != "open" { return Err(same(&format!("ask {rid}"), "closed")); }
        let told = asker_of(&r);
        let (mut row, did) = match press {
            Press::Answer(words) => {
                let words = words.trim();
                if words.is_empty() { return Err(Refused::No("write your answer first. Nothing was recorded".into())); }
                if told.is_none() { return Err(Refused::No(format!("no agent's name is on ask {rid}, so nobody would get your answer. Say it in Chat. Nothing was recorded"))); }
                let mut row = r;
                row.insert("status".into(), json!("reported"));
                row.insert("done_ref".into(), json!(format!("the owner answered ({door}): {words}")));
                row.insert("report_ref".into(), json!(format!("his own press ({door})")));
                row.insert("last_updated".into(), json!(now_ts()));
                (row, format!("Send. His answer: {words}\nIt is closed. Your ask"))
            }
            Press::Done(words) => {
                let (mut row, words) = (r, collapse(words));
                let said = if words.is_empty() { String::new() } else { format!(": {words}") };
                // He closed it himself, so nobody owes him a report of it.
                row.insert("status".into(), json!("reported"));
                row.insert("done_ref".into(), json!(format!("the owner pressed Done ({door}){said}")));
                row.insert("report_ref".into(), json!(format!("his own press ({door})")));
                row.insert("last_updated".into(), json!(now_ts()));
                (row, format!("Done{said}. It is closed"))
            }
            Press::NotNow { until, back } => (put_off_row(r, until, door)?, format!("Not now. It stays open and comes back to him {back}")),
        };
        asks.append(&row).map_err(unwritable)?;
        let what = match sk(&row, "do") { what if what.is_empty() => sk(&row, "ask"), what => what };
        let note = format!("[ask {rid}] the owner pressed {did}: {}", repr(&first_chars(&collapse(&what), 160)));
        let problem = told.and_then(|to| self.tell(chat, &to, &note));
        if let Some(record) = chat.words_record() {
            row.insert(WORDS_RECORD.into(), json!(record));
            if let Err(why) = asks.append(&row) { eprintln!("chat: ask {rid} does not name record {record}: {why}"); }
        }
        Ok((row, problem))
    }

    /// One line to the seat that asked. A row no seat wrote (a machine's, a quote's) has nobody to tell.
    fn tell(&self, chat: &dyn Chat, to: &str, note: &str) -> Option<String> {
        let to = canonical(to).ok()?;
        chat.dm(&to, note, &self.owner_name()).err().map(|e| format!("recorded, but telling {to} failed: {e}"))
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
        self.web_queue_inner(Some(chat))
    }

    pub fn open_queue(&mut self) -> Value {
        self.web_queue_inner(None)
    }

    /// Says on a card's entry for his page who answered it, when that was not he: the name, and in brackets what they are in the
    /// project and where they pressed, as "mia (member of garden, this Fleet)".
    fn name_answerer(&self, row: &Row, entry: &mut Value) {
        let verdict = sub(row, "verdict");
        let Some(who) = self.answered_by(&verdict) else { return };
        let (role, project, home) = (sk(&sub(&verdict, "person"), "role"), sk(&verdict, "project"), sk(&verdict, "home"));
        let is = if role.is_empty() || project.is_empty() { String::new() } else { format!("{role} of {project}") };
        // A name that is one of his has its home beside it already.
        let home = if who.ends_with(&home) { String::new() } else { home };
        let more = [is, home].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(", ");
        entry["answered_by"] = json!({"who": if more.is_empty() { who } else { format!("{who} ({more})") }});
    }

    fn web_queue_inner(&mut self, chat: Option<&dyn Chat>) -> Value {
        if let Err(why) = self.book.read() {
            return json!({"unavailable": true, "why": why});
        }
        let now = now();
        let (mut rows, mut requests, mut closed): (Vec<(&Row, bool)>, Vec<&Row>, Vec<&Row>) = (Vec::new(), Vec::new(), Vec::new());
        let mut sent: Vec<&Row> = Vec::new();
        for r in self.book.rows.values() {
            // His own requests are in every projection: an answer he sent about a task takes its card off the count.
            if filed_by_owner(r) {
                requests.push(r);
                continue;
            }
            if matches!(s(r, "status"), WITHDRAWN | DISMISSED) {
                if chat.is_some() {
                    closed.push(r);
                }
                continue;
            }
            let delivered = s(r, "status") == "delivered";
            if delivered {
                let Some(chat) = chat else { continue };
                let lost = decision_recent(r, now) && chat.dm_present(&sk(r, "asker"), &sk(r, "delivered_ref")) == Some(false);
                if lost {
                    rows.push((r, true));
                } else if decision_recent(r, now) {
                    sent.push(r);
                }
            } else {
                rows.push((r, false));
            }
        }
        rows.sort_by_key(|(r, _)| (sk(r, "ts"), sk(r, "id")));
        requests.sort_by_key(|r| std::cmp::Reverse((sk(r, "ts"), sk(r, "id"))));
        closed.sort_by_key(|r| std::cmp::Reverse((closed_ts(r), sk(r, "id"))));
        sent.sort_by_key(|r| std::cmp::Reverse((delivered_at(r), sk(r, "id"))));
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
                    "options": options(r).iter().map(|o| {
                        let mut opt = json!({"key": sk(o, "key"), "label": sk(o, "label"),
                            "consequence": sk(o, "consequence"), "recommended": truthy(o.get("recommended"))});
                        if let Some(auth) = o.get("authorize").filter(|v| v.is_object()) {
                            opt["authorize"] = auth.clone();
                        }
                        opt
                    }).collect::<Vec<_>>(),
                    "asker": sk(r, "asker"), "refs": refs_of(r), "status": sk(r, "status"), "ts": sk(r, "ts"),
                    "verdict": or_none(r.get("verdict")), "comments": count(r, "comments"),
                    "replies": objects(r, "comments").iter().map(|c| json!({"by": sk(c, "by"), "ts": sk(c, "ts"),
                        "text": sk(c, "text"), "rev": c.get("rev").cloned().unwrap_or(Value::Null)})).collect::<Vec<_>>(),
                    "dm_lost": lost, "rev": rev(r), "revised_after_comment": truthy(r.get("answering_comment_ts")),
                });
                if his_alone(r) { entry["device_required"] = json!(true); }
                if let Some(at) = back_at(r) { entry["back_at"] = json!(at); }
                if !s(r, FOR).is_empty() { entry[FOR] = json!(s(r, FOR)); }
                self.name_answerer(r, &mut entry);
                entry
            })
            .collect();
        let asked: Vec<Value> = requests
            .iter()
            .map(|r| {
                json!({
                    "id": sk(r, "id"), "title": sk(r, "title"), "context": sk(r, "context"), "to": sk(r, "to"),
                    "status": sk(r, "status"), "ts": sk(r, "ts"), "rev": rev(r), "rev_ts": sk(r, "rev_ts"),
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
                let mut item = json!({"id": sk(r, "id"), "title": sk(r, "title"), "asker": sk(r, "asker"), "ts": delivered_at(r),
                    "choice": sk(&v, "choice"), "label": sk(&v, "label"), "comment": sk(&v, "comment"), "set": sk(&v, "set")});
                self.name_answerer(r, &mut item);
                item
            })
            .collect();
        let open = entries.iter().filter(|e| e["status"] == "open" && e["back_at"].is_null()).count();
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

const CITE_GIT_MAX_BYTES: usize = 16 << 20;

fn expand_tilde(path: &str) -> PathBuf {
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty());
    fleetd_infra::fs::configwrite::tilde_path(path, home.as_deref().map(Path::new), fleetd_infra::fs::configwrite::TILDE_SLASH)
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
    let repos = cite_clones(&root, fleetd_infra::owner_wait::OWNER_ASK_MAX_REPOS);
    if repos.is_empty() {
        return (Vec::new(), Some(format!("not scanned: no clone under {}", root.display())));
    }
    let needle = format!("decide:{rid}");
    let mut out = Vec::new();
    let mut failed = Vec::new();
    for repo in repos {
        let base = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| repo.display().to_string());
        let mut args = vec!["grep", "-n", "-I", "-F", "-e", needle.as_str(), "HEAD", "--"];
        args.extend_from_slice(fleetd_infra::owner_wait::OWNER_ASK_DOC_GLOBS);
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
    use super::book::READ_RETRY_SEAM;
    use fleetd_infra::fs::{chain, LockGuard};
    use std::time::Instant;

    #[test]
    fn a_body_parses_card_options_and_grants() {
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
    fn an_option_named_like_a_page_button_is_refused_and_names_it() {
        let opt = |label: &str| json!({"key": "1", "label": label, "consequence": "go"});
        // "not now" folds to "notnow", the page's own button: refused, naming it.
        let why = page_word_error(&[opt("not now")]).expect("refused");
        assert!(why.contains("'not now'"), "names the option: {why}");
        assert!(why.contains("'Not now'"), "names the button it borrows: {why}");
        assert!(why.contains("ask again in February"), "gives a better name: {why}");
        // "Done" and "Send" are buttons too.
        assert!(page_word_error(&[opt("Done")]).is_some());
        assert!(page_word_error(&[opt("send")]).is_some());
        // "Not before February" only starts like a button: taken.
        assert!(page_word_error(&[opt("Not before February")]).is_none());
        // A normal option is taken.
        assert!(page_word_error(&[opt("Yes")]).is_none());
    }

    #[test]
    fn cites_reads_whole_card_ids_only() {
        assert_eq!(cites("see decide:0a1b2c3d, and decide:0a1b2c3dd or x-decide:11111111"), vec!["0a1b2c3d"]);
        assert!(cites("decide:0A1B2C3D").is_empty());
    }

    #[test]
    fn a_split_keeps_the_rest_whole() {
        assert_eq!(split5("authorize settings set k [1, 2]"), vec!["authorize", "settings", "set", "k", "[1, 2]"]);
        assert_eq!(fleetd_infra::attribution::py_splitlines("a\r\nb\rc\n"), vec!["a", "b", "c"]);
    }

    #[test]
    fn a_plain_yes_rules_only_a_card_of_a_settleable_kind() {
        let grant = |key: &str| json!({"kind": "settings", "action": "revert", "key": key});
        let opts = |first: Value| json!([
            {"key": "1", "label": "Yes, do it", "consequence": "it is done", "authorize": first},
            {"key": "2", "label": "Leave it", "consequence": "nothing happens"},
        ]);
        let row = |options: Value| obj(json!({"id": "decide:aaaa1111", "kind": "decision", "status": "open", "title": "Move the shed route?", "context": "Why now.", "options": options, "rev": 1}));
        // The one grantable key left to a yes.
        let settleable = row(opts(grant("chat.room_move")));
        assert_eq!(voice_grant(&settleable).and_then(|o| o.get("key").and_then(Value::as_str).map(str::to_owned)), Some("1".to_owned()));
        // Every other key the catalog knows — a command that runs, money, where tokens are sent, this switch, the
        // kept kinds — is his press alone, and so is any key the catalog does not know yet.
        for key in [
            "seats.guest_wake_argv", "seat.paid_families_allowed", "codexbudget.usage_url", "release.check_commands",
            "console.lan_name", "post_guard.rules", "console.voice_card_yes", "chat.members_may_ask", "judge.rungs",
            "tool_secrets.vault", "a.key.not.yet.invented",
        ] {
            assert!(voice_grant(&row(opts(grant(key)))).is_none(), "{key} is not his to say yes to");
        }
        // The whole catalog, enumerated: only the allowlist passes, so a key added later defaults to refused.
        let catalog = shipped_fleet_catalog().expect("the shipped catalog reads");
        assert!(catalog.len() > 100, "the sweep covers the catalog, not a stub");
        for key in catalog.keys() {
            assert_eq!(voice_grant(&row(opts(grant(key)))).is_some(), VOICE_YES_KEYS.contains(&key.as_str()), "{key}");
        }
        // No grant, two grants, a grant that is no settings one, and a card already decided: nothing for a yes.
        assert!(voice_grant(&row(json!([{"key": "1", "label": "Yes", "consequence": "go"}, {"key": "2", "label": "No", "consequence": "stop"}]))).is_none());
        assert!(voice_grant(&row(json!([
            {"key": "1", "label": "Yes", "consequence": "go", "authorize": grant("chat.room_move")},
            {"key": "2", "label": "Also", "consequence": "go", "authorize": grant("chat.room_move")},
        ]))).is_none());
        let mut other = grant("chat.room_move");
        other["kind"] = json!("seat");
        assert!(voice_grant(&row(opts(other))).is_none());
        let mut decided = settleable.clone();
        decided.insert("status".into(), json!("decided"));
        assert!(voice_grant(&decided).is_none());
        // A grant card filed to himself, or one carrying a goal's criteria, is his press alone too.
        let mut his = settleable.clone();
        his.insert(FILED_BY.into(), json!(OWNER));
        assert!(voice_grant(&his).is_none());
        let mut goaled = settleable.clone();
        goaled.insert("refs".into(), json!(["goal-criteria:v1 task/1"]));
        assert!(voice_grant(&goaled).is_none());
    }

    #[test]
    fn the_voice_door_rules_and_the_kept_kind_refuses() {
        let root = temp_dir("voice-door");
        let settle = |key: &str| {
            let options = vec![
                json!({"key": "1", "label": "Yes, do it", "consequence": "it is done", "authorize": {"kind": "settings", "action": "revert", "key": key}}),
                json!({"key": "2", "label": "Leave it", "consequence": "nothing happens"}),
            ];
            Cards::new(root.join(DECISIONS_LEDGER), Bounds::default())
                .file_decision("Move the shed route?", "Why now.", options, "seat-neon", Vec::new(), None, &Map::new())
                .unwrap()["id"].as_str().unwrap().to_owned()
        };
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let good = settle("chat.room_move");
        let kept = settle("console.voice_card_yes");
        let door = "by voice, call test-1";
        let ruled = cards.decide(&good, "1", "", By::Owner(door), Some(1)).expect("a settleable card takes the yes");
        assert_eq!(ruled["verdict"]["door"], json!(door));
        assert_eq!(ruled["verdict"]["authorize"]["key"], json!("chat.room_move"));
        let refused = cards.decide(&kept, "1", "", By::Owner(door), Some(1)).expect_err("a kept kind is his press alone");
        assert!(matches!(&refused, Refused::No(why) if why.as_str() == VOICE_REFUSAL), "{refused:?}");
        assert_eq!(cards.book.rows.get(&kept).map(|r| s(r, "status")), Some("open"), "the kept card stands untouched");
        std::fs::remove_dir_all(root).unwrap();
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

    fn deliver_decision(cards: &mut Cards, chat: &StoreChat, title: &str, asker: &str) -> String {
        let filed = cards
            .file_decision(title, "Need review.", default_options(), asker, Vec::new(), None, &Map::new())
            .unwrap();
        let rid = s(&filed, "id").to_owned();
        cards.decide(&rid, "approve", "go", By::Owner("web"), Some(1)).unwrap();
        let (done, unchanged) = cards.deliver(chat, &rid).unwrap();
        assert!(!unchanged);
        s(&done, "delivered_ref").to_owned()
    }

    // danger: lost-data: retrying an uncertain verdict must sync its only copy, not give the asker a second order.
    #[test]
    fn fresh_delivery_retries_the_standing_verdict_before_sending_another() {
        use std::fs;
        let root = temp_dir("verdict-retry");
        let store = ChatStore::new(root.join("chat"), &root);
        store.ensure_dirs().unwrap();
        let cards = || Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let chat = || StoreChat::new(&store.chat_dir, &root);
        let filed = cards().file_decision("Ship?", "Need review.", default_options(), "seat-neon", Vec::new(), None, &Map::new()).unwrap();
        let rid = s(&filed, "id");
        cards().decide(rid, "approve", "ship once", By::Owner("web"), Some(1)).unwrap();
        let from = crate::post::Sender::his(fleetd_infra::ownerwords::SentFrom::Device);
        let typed = || chat().with_said(Some(&from), "ship once");
        let path = store.room_path(&crate::store::dm_room("seat-neon"));
        let words = crate::ackop::owner_record_path(&store, &store.settings());
        let journal = store.journal_dir();
        fs::write(&journal, "temporarily unavailable").unwrap();
        assert!(cards().deliver(&typed(), rid).is_err());
        let first = fs::read(&path).unwrap();
        let dm: Value = serde_json::from_slice(&first).unwrap();
        let proof = fs::read(&words).unwrap();
        let record: Value = serde_json::from_slice(&proof).unwrap();
        assert!(cards().deliver(&chat(), rid).is_err(), "no ACK while the journal is blocked");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1, "fresh chat must not send another verdict");
        fs::remove_file(&journal).unwrap();
        fs::write(&path, "torn").unwrap();
        assert!(cards().deliver(&chat(), rid).is_err(), "unknown is not missing");
        let mut altered = dm.clone();
        altered["text"] = json!("another order");
        fs::write(&path, format!("{altered}\n")).unwrap();
        assert!(cards().deliver(&chat(), rid).is_err(), "an id alone is not the verdict");
        fs::write(&path, &first).unwrap();
        let (done, _) = cards().deliver(&chat(), rid).unwrap();
        let log = journal.join(format!("chat-{}.log", crate::store::today_utc_date()));
        assert_eq!(fs::read_to_string(log).unwrap().matches(dm["id"].as_str().unwrap()).count(), 1);
        assert_eq!(done["delivered_ref"], dm["id"]);
        assert_eq!(done[WORDS_RECORD], record["id"]);
        assert_eq!(fs::read(&words).unwrap(), proof);
        assert_eq!(fs::read(&path).unwrap(), first);
        assert!(cards().deliver(&chat(), rid).unwrap().1);
        fs::remove_file(&path).unwrap();
        assert!(!cards().deliver(&chat(), rid).unwrap().1, "a genuinely missing delivered DM is sent again");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn store_chat_dm_present_resolves_canonical_dm_room_and_redirects() {
        let root = temp_dir("dm-present");
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let chat = StoreChat::new(&chat_dir, &root);

        let id = chat.dm("seat-neon", "verdict delivered", "owner").unwrap();
        assert_eq!(
            chat.dm_present("seat-neon", &id),
            Some(true),
            "StoreChat::dm_present must read dm_room(to), not unhashed dm-{{to}}"
        );
        assert_eq!(chat.dm_present("seat-neon", "missing-id"), Some(false));

        // Delivered card must leave web_queue immediately (not dm_lost) and deliver() must be re-entrant.
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let first_dm = deliver_decision(&mut cards, &chat, "Ship cure?", "seat-neon");
        let rid = cards.book.rows.keys().next().unwrap().clone();
        let q = cards.web_queue(&chat);
        assert_eq!(q["entries"].as_array().map(Vec::len), Some(0), "delivered card falsely marked dm_lost: {q}");
        assert_eq!(q["counts"]["undelivered"], 0, "delivered card falsely counted undelivered: {q}");
        let (second, unchanged_second) = cards.deliver(&chat, &rid).unwrap();
        assert!(unchanged_second, "re-entrant deliver must see standing DM instead of re-sending");
        assert_eq!(s(&second, "delivered_ref"), first_dm);

        // A lane that does not read may hold it: unknown, and not remembered once it reads.
        let lost = root.join("chat/dm/other.jsonl");
        std::os::unix::fs::symlink(root.join("nowhere"), &lost).unwrap();
        assert_eq!(chat.dm_present("seat-neon", "missing-id"), None);
        std::fs::remove_file(&lost).unwrap();
        assert_eq!(chat.dm_present("seat-neon", "missing-id"), Some(false));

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

        let device = crate::post::Sender::his(fleetd_infra::ownerwords::SentFrom::Device);
        let said = StoreChat::new(&chat_dir, &root).with_said(Some(&device), "his own words");
        assert!(said.dm("seat-neon", "a card row", "owner").is_ok(), "the DM goes when his words are kept");
        assert!(said.words_record().is_some(), "words that reached the record are named");
        let path = crate::ackop::owner_record_path(&store, &store.settings());
        let _held = LockGuard::dir_until(path.parent().unwrap(), Instant::now() + Duration::from_secs(2), Duration::from_millis(20))
            .expect("the record's folder");
        assert!(said.dm("seat-neon", "another card row", "owner").is_ok(), "the row still goes when the record does not");
        assert_eq!(said.words_record(), None, "a row whose words reached no record must name no record");
        drop(_held);

        let _ = std::fs::remove_dir_all(&root);
    }
    /// A delivered card's DM is found in a lane too long to hold parsed, a dropped one is counted undelivered, and a torn or
    /// linked lane answers nothing.
    #[test]
    fn a_delivered_dm_is_found_in_a_long_lane_and_a_dropped_one_is_counted() {
        use std::io::Write as _;
        let root = temp_dir("dm-present");
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        // Bound `chat.rows_hold_bytes` below the DM lane's size to reproduce live hub pressure where `rows::HOLD`
        // cannot pin the full parsed JSON rows of oversized DM lanes.
        std::fs::write(root.join("settings.json"), json!({"chat.rows_hold_bytes": 524_288}).to_string()).unwrap();
        let chat = StoreChat::new(&chat_dir, &root).with_settings_root(&root);
        let store = ChatStore::new(&chat_dir, &root).with_settings_root(&root);

        // Seed 25 delivered decision cards to `seat-meta` + 1 open card.
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let mut delivered_dms = Vec::new();
        for i in 0..25 {
            delivered_dms.push(deliver_decision(&mut cards, &chat, &format!("Ship cure {i}?"), "seat-meta"));
        }
        let _open = cards
            .file_decision("Still waiting?", "Open card.", default_options(), "seat-meta", Vec::new(), None, &Map::new())
            .unwrap();

        // Pad `seat-meta`'s DM lane past `chat.rows_hold_bytes` (~2.3 MiB).
        let lane = crate::store::dm_room("seat-meta");
        let lane_path = store.room_path(&lane);
        let pad = "p".repeat(1024);
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&lane_path).unwrap();
            for j in 0..2200 {
                writeln!(
                    f,
                    "{}",
                    json!({"id": format!("pad-{j:04}"), "from": "peer", "ts": "2026-12-23T00:00:00Z", "text": &pad})
                )
                .unwrap();
            }
        }
        let lane_size = std::fs::metadata(&lane_path).unwrap().len();
        assert!(lane_size > 2_200_000, "DM lane fixture must exceed 2 MiB, got {lane_size}");

        // Cold pass warms the index/caches.
        let q0 = cards.web_queue(&chat);
        assert_eq!(q0["entries"].as_array().map(Vec::len), Some(1), "only the 1 open card should be in entries");
        assert_eq!(q0["counts"]["undelivered"], 0);

        // Append 1 new DM row (~200 B) so the lane's stat stamp changes, just like live DM traffic.
        let fresh_id = chat.dm("seat-meta", "one more ping", "owner").unwrap();

        let q1 = cards.web_queue(&chat);
        assert_eq!(q1["entries"].as_array().map(Vec::len), Some(1));
        assert_eq!(q1["counts"]["undelivered"], 0);
        assert_eq!(chat.dm_present("seat-meta", &fresh_id), Some(true));
        assert_eq!(chat.dm_present("seat-meta", "no-such-id"), Some(false));

        let qo = cards.open_queue();
        assert_eq!(qo["entries"], q1["entries"]);
        assert_eq!(qo["counts"]["open"], q1["counts"]["open"]);

        // Atomic replace dropping the first delivered DM row must invalidate immediately and report dm_lost.
        let dropped = &delivered_dms[0];
        let kept_lines: String = std::fs::read_to_string(&lane_path)
            .unwrap()
            .lines()
            .filter(|l| !l.contains(dropped.as_str()))
            .map(|l| format!("{l}\n"))
            .collect();
        let tmp_lane = lane_path.with_extension("jsonl.new");
        std::fs::write(&tmp_lane, kept_lines).unwrap();
        std::fs::rename(&tmp_lane, &lane_path).unwrap();
        assert_eq!(chat.dm_present("seat-meta", dropped), Some(false), "dropped DM must read Some(false) after atomic replace");
        assert_eq!(chat.dm_present("seat-meta", &delivered_dms[1]), Some(true), "retained DM must still read Some(true)");
        let q2 = cards.web_queue(&chat);
        assert_eq!(q2["counts"]["undelivered"], 1, "dropped DM must surface as undelivered/dm_lost");

        // Torn line in DM lane must fail closed (None), never Some(false).
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&lane_path).unwrap();
            writeln!(f, "{{not-valid-json").unwrap();
        }
        assert_eq!(chat.dm_present("seat-meta", dropped), None, "torn DM lane must fail closed as None");

        // Symlink replacement of DM lane must fail closed (None).
        let decoy = root.join("decoy-dm.jsonl");
        std::fs::write(&decoy, format!("{}\n", json!({"id": dropped, "from": "owner", "text": "ok"}))).unwrap();
        std::fs::remove_file(&lane_path).unwrap();
        std::os::unix::fs::symlink(&decoy, &lane_path).unwrap();
        assert_eq!(chat.dm_present("seat-meta", dropped), None, "symlinked DM lane must fail closed as None");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn book_lock_acquires_lock_before_verifying_damaged_chain() {
        let root = temp_dir("lock-order");
        let ledger_path = root.join(DECISIONS_LEDGER);
        let mut writer = Cards::new(ledger_path.clone(), Bounds::default());
        let filed = writer
            .file_decision("Check lock order", "Verify under lock.", default_options(), "seat-a", Vec::new(), None, &Map::new())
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
            .file_decision("Ship the cure?", "A write seals while a read verifies.", default_options(), "seat-a", Vec::new(), None, &Map::new())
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
            .file_decision("Ship the cure?", "The chain stays torn.", default_options(), "seat-a", Vec::new(), None, &Map::new())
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

    // danger: login: a pressed grant left unwritten, or written without his press, loses who may pass his guards.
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
            .file_decision("Admit devin", "Admit metered family.", opts, "seat-a", Vec::new(), None, &Map::new())
            .unwrap();
        let rid = s(&filed, "id").to_owned();
        let ruled = cards.decide(&rid, "1", "ok", By::Owner("web"), Some(1)).unwrap();
        assert_eq!(
            ruled["verdict"]["authorize"],
            json!({"kind": "settings", "action": "set", "key": "seat.paid_families_allowed", "value": ["devin"], "card": rid})
        );
        // His press wrote it, as him.
        let live = || serde_json::from_slice::<Value>(&std::fs::read(root.join("settings.json")).unwrap_or_default()).unwrap_or_default();
        assert_eq!(live()["seat.paid_families_allowed"], json!(["devin"]));
        let changes = std::fs::read_to_string(root.join("settings-changes.jsonl")).unwrap();
        let wrote: Value = serde_json::from_str(changes.lines().last().unwrap()).unwrap();
        assert_eq!(wrote["who"], json!(cards.owner_name()), "{wrote}");
        assert!(wrote["why"].as_str().unwrap().contains(&format!("decide:{rid}")), "{wrote}");
        let told = verdict_text(&ruled, None);
        assert!(told.contains("Set: seat.paid_families_allowed is now devin."), "{told}");

        // The value already stands: the verdict is recorded all the same. One that no longer fits is refused in words.
        for (value, fits) in [(json!(["devin"]), true), (json!(42), false)] {
            let mut again = obj(filed.clone().into_iter().collect());
            again.insert("id".into(), json!(new_id().unwrap()));
            again["options"][0]["authorize"]["value"] = value;
            cards.book.append(&again).unwrap();
            let id = sk(&again, "id");
            match cards.decide(&id, "1", "", By::Owner("web"), Some(1)) {
                Ok(row) => assert!(fits && row["status"] == "decided", "{row:?}"),
                Err(why) => assert!(!fits && why.text().contains("cannot ever be written"), "{}", why.text()),
            }
            assert_eq!(cards.book.rows[&id]["status"] == "open", !fits);
            assert_eq!(live()["seat.paid_families_allowed"], json!(["devin"]));
        }

        // Valid owner-only `revert` grant also files cleanly, and its press takes the value back.
        let (_, rev_opts) = parse_body(
            "Revert paid families.\n* Revert :: restore default :: authorize settings revert seat.paid_families_allowed\n",
            9,
        )
        .unwrap();
        let back = cards
            .file_decision("Revert devin", "Revert paid families.", rev_opts, "seat-a", Vec::new(), None, &Map::new())
            .unwrap();
        let ruled = cards.decide(&sk(&back, "id"), "1", "", By::Owner("web"), Some(1)).unwrap();
        assert_eq!(live().get("seat.paid_families_allowed"), None);
        assert!(verdict_text(&ruled, None).contains("Set: seat.paid_families_allowed is now empty."));

        // Unknown key, non-owner-only key, wrong value type, and refusal-labelled grant all refuse.
        let (_, unk_opts) = parse_body("Ctx.\n* Yes :: ok :: authorize settings revert no.such.key\n", 9).unwrap();
        let err = cards.file_decision("Bad", "Ctx.", unk_opts, "seat-a", Vec::new(), None, &Map::new()).unwrap_err();
        assert!(err.contains("authorize names no settings key"), "unexpected: {err}");

        let (_, non_owner) = parse_body("Ctx.\n* Yes :: ok :: authorize settings set owner_asks.enabled true\n", 9).unwrap();
        let err = cards.file_decision("Bad", "Ctx.", non_owner, "seat-a", Vec::new(), None, &Map::new()).unwrap_err();
        assert!(err.contains("not an owner-only settings key"), "unexpected: {err}");

        let (_, bad_val) = parse_body(
            "Ctx.\n* Yes :: ok :: authorize settings set seat.paid_families_allowed 42\n",
            9,
        )
        .unwrap();
        let err = cards.file_decision("Bad", "Ctx.", bad_val, "seat-a", Vec::new(), None, &Map::new()).unwrap_err();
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
        let row = cards.file_decision("Which one?", "Pick.", options, "seat-a", Vec::new(), None, &Map::new()).unwrap();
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

    /// Captures each DM a card act sends, so a test reads the row's lead tag and sender.
    struct CapturedChat(std::sync::Mutex<Vec<(String, String, String)>>);

    impl Chat for CapturedChat {
        fn dm(&self, to: &str, text: &str, sender: &str) -> Result<String, String> {
            let mut seen = self.0.lock().unwrap();
            seen.push((to.to_owned(), text.to_owned(), sender.to_owned()));
            Ok(format!("dm-{}", seen.len()))
        }

        fn dm_present(&self, _to: &str, _id: &str) -> Option<bool> {
            Some(true)
        }
    }

    // danger: reached-people: a comment of the owner wakes nobody
    #[test]
    fn his_comment_on_a_card_is_tagged_act_and_wakes_the_asker() {
        let root = temp_dir("comment-act");
        let mut cards = Cards::new(root.join("owner-decisions.jsonl"), Bounds::default());
        let chat = CapturedChat(std::sync::Mutex::new(Vec::new()));
        let filed = cards
            .file_decision("Pick a shade", "Two are close.", Vec::new(), "seat-a", Vec::new(), None, &Map::new())
            .unwrap();
        let rid = sk(&filed, "id");
        let settings = crate::settings::Settings::new(root.as_path());
        let names = vec!["seat-a".to_owned()];

        cards.comment(&chat, &rid, "hm, the blue one maybe", By::Owner("web")).unwrap();
        let (to, text, sender) = chat.0.lock().unwrap().last().unwrap().clone();
        assert_eq!(to, "seat-a");
        assert!(text.starts_with("[ACT] [decision "), "his comment went out untagged: {text}");
        assert_eq!(sender, OWNER);
        assert!(crate::address::declared_act(&text), "the wake readers find no ACT in his comment: {text}");
        let msg = json!({"from": sender, "text": text, "dm": "seat-a"}).as_object().cloned().unwrap();
        assert!(crate::needs_act::needs_act(&settings, &msg, &names), "his comment did not wake the asker");

        // An agent's comment on the same card stays an ordinary message that asks nobody: no ACT tag,
        // so the wake readers that key on it (declared_act inside needs_act) see nothing to act on.
        cards.comment(&chat, &rid, "I would take the blue one", By::Seat("seat-b")).unwrap();
        let (_, text, _) = chat.0.lock().unwrap().last().unwrap().clone();
        assert!(!text.starts_with("[ACT]"), "an agent's comment was tagged: {text}");
        assert!(!crate::address::declared_act(&text), "an agent's comment reads as an ACT: {text}");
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
            .file_decision("Ship cache", "Need ruling.", default_options(), "demo-lead", Vec::new(), None, &Map::new())
            .unwrap();
        let rid = s(&filed, "id").to_owned();
        let citer = cards
            .file_decision("Follow-up", &format!("Depends on decide:{rid}."), default_options(), "demo-lead", Vec::new(), None, &Map::new())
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
            .file_decision("Orphan", "No project.", default_options(), "unregistered-seat", Vec::new(), None, &Map::new())
            .unwrap();
        let oid = s(&orphan, "id").to_owned();
        let (closed_orphan, _) = cards.withdraw(&NoChat, &oid, "done", By::Seat("unregistered-seat")).unwrap();
        assert_eq!(closed_orphan["cited_scan"], CITATIONS_NOT_BUILT);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn authorize_settings_add_appends_atomically_without_clobbering_concurrent_words_and_records_set_ruling() {
        let root = temp_dir("add-word-atomic");
        let ledger_path = root.join(DECISIONS_LEDGER);
        let settings_path = root.join("settings.json");
        let mut cards = Cards::new(ledger_path.clone(), Bounds::default());

        // t=0: Card A filed at noon to add wordA.
        let word_a = "push:akapug/repo-a@2026-12-30T13:00:00Z";
        let word_b = "push:akapug/repo-b@2026-12-30T13:00:00Z";
        let (ctx_a, opts_a) = parse_body(
            &format!(
                "Allow push to repo-a.\n*! Allow repo-a :: adds one outward word :: authorize settings add judge.outward_allowed {word_a}\n* Reject :: stay closed\n"
            ),
            9,
        )
        .expect("authorize settings add must parse");
        assert_eq!(
            opts_a[0]["authorize"],
            json!({"kind": "settings", "action": "add", "key": "judge.outward_allowed", "value": word_a})
        );
        let card_a = cards
            .file_decision("Allow repo-a push", &ctx_a, opts_a, "seat-a", Vec::new(), None, &Map::new())
            .expect("card A files cleanly");
        let id_a = s(&card_a, "id").to_owned();

        // t=1: Another word (wordB) is set on judge.outward_allowed before Card A is pressed.
        std::fs::write(&settings_path, json!({"judge.outward_allowed": [word_b]}).to_string()).unwrap();

        // t=2: Owner presses Card A -> settings.json holds BOTH wordB and wordA, AND
        // owner-decisions.jsonl records a verified `set` ruling containing BOTH wordB and wordA.
        let ruled_a = cards
            .decide(&id_a, "1", "go", By::Owner("web"), Some(1))
            .expect("owner pressing add card must succeed");
        let auth_a = ruled_a["verdict"]["authorize"].as_object().expect("verdict authorize object");
        assert_eq!(auth_a.get("kind").and_then(Value::as_str), Some("settings"));
        assert_eq!(auth_a.get("action").and_then(Value::as_str), Some("set"));
        assert_eq!(auth_a.get("op").and_then(Value::as_str), Some("add"));
        assert_eq!(auth_a.get("word").and_then(Value::as_str), Some(word_a));
        assert_eq!(auth_a.get("key").and_then(Value::as_str), Some("judge.outward_allowed"));
        assert_eq!(auth_a.get("card").and_then(Value::as_str), Some(id_a.as_str()));
        assert_eq!(auth_a.get("value"), Some(&json!([word_a])));

        let live: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(
            live["judge.outward_allowed"],
            json!([word_b, word_a]),
            "pressing Card A must append wordA without clobbering wordB"
        );

        // Duplicate word already in list -> idempotent (no duplicate entry in settings.json or ledger ruling).
        let (ctx_dup, opts_dup) = parse_body(
            &format!(
                "Repeat allow repo-a.\n*! Allow again :: idempotent :: authorize settings add judge.outward_allowed {word_a}\n"
            ),
            9,
        )
        .unwrap();
        let card_dup = cards
            .file_decision("Repeat repo-a", &ctx_dup, opts_dup, "seat-a", Vec::new(), None, &Map::new())
            .unwrap();
        let id_dup = s(&card_dup, "id").to_owned();
        let ruled_dup = cards.decide(&id_dup, "1", "", By::Owner("web"), Some(1)).unwrap();
        assert_eq!(ruled_dup["verdict"]["authorize"]["value"], json!([word_a]));
        let live_dup: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(live_dup["judge.outward_allowed"], json!([word_b, word_a]));

        // Symmetrical remove: removes wordB while preserving wordA in BOTH settings.json and ledger ruling.
        let (ctx_rm, opts_rm) = parse_body(
            &format!(
                "Revoke repo-b.\n*! Revoke repo-b :: drops only repo-b :: authorize settings remove judge.outward_allowed {word_b}\n"
            ),
            9,
        )
        .expect("authorize settings remove must parse");
        let card_rm = cards
            .file_decision("Revoke repo-b", &ctx_rm, opts_rm, "seat-a", Vec::new(), None, &Map::new())
            .unwrap();
        let id_rm = s(&card_rm, "id").to_owned();
        let ruled_rm = cards.decide(&id_rm, "1", "revoke b", By::Owner("web"), Some(1)).unwrap();
        assert_eq!(ruled_rm["verdict"]["authorize"]["action"], json!("set"));
        assert_eq!(ruled_rm["verdict"]["authorize"]["op"], json!("remove"));
        assert_eq!(ruled_rm["verdict"]["authorize"]["word"], json!(word_b));
        assert_eq!(ruled_rm["verdict"]["authorize"]["value"], json!([word_a]));
        let live_rm: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(live_rm["judge.outward_allowed"], json!([word_a]));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn authorize_settings_add_refuses_non_list_and_malformed_words_fail_closed() {
        let root = temp_dir("add-word-refuse");
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());

        // Non-list owner-only keys (text / bool) must be refused fail-closed.
        let (_, text_opts) = parse_body(
            "Ctx.\n* Yes :: set host :: authorize settings add console.host_name alpha\n",
            9,
        )
        .unwrap();
        let err = cards.file_decision("Bad text", "Ctx.", text_opts, "seat-a", Vec::new(), None, &Map::new()).unwrap_err();
        assert!(err.contains("words"), "non-list text setting must be refused: {err}");

        let (_, bool_opts) = parse_body(
            "Ctx.\n* Yes :: set bool :: authorize settings add capacity.fable_lanes_allowed true\n",
            9,
        )
        .unwrap();
        let err = cards.file_decision("Bad bool", "Ctx.", bool_opts, "seat-a", Vec::new(), None, &Map::new()).unwrap_err();
        assert!(err.contains("words"), "non-list bool setting must be refused: {err}");

        // Multiple words, JSON array, or missing word must be refused at parse_body.
        assert!(parse_body("Ctx.\n* Yes :: go :: authorize settings add judge.outward_allowed\n", 9).is_err());
        assert!(parse_body("Ctx.\n* Yes :: go :: authorize settings add judge.outward_allowed a b\n", 9).is_err());
        assert!(parse_body("Ctx.\n* Yes :: go :: authorize settings add judge.outward_allowed [\"a\"]\n", 9).is_err());

        // Word-grammar enforcement: invalid word against a catalog entry with word_grammar must refuse fail-closed.
        let synthetic_catalog = obj(json!({
            "test.owner_caps": {
                "type": "words",
                "default": [],
                "owner_only": true,
                "word_grammar": "capword",
                "empty_ok": true
            }
        }));
        let bad_grant = json!({"kind": "settings", "action": "add", "key": "test.owner_caps", "value": "not-a-capword"});
        let why = authorize_field_error(&bad_grant, &synthetic_catalog)
            .expect("invalid word_grammar word must be refused fail-closed");
        assert!(why.contains("not-a-capword"), "refusal must name bad word: {why}");
        let good_grant = json!({"kind": "settings", "action": "add", "key": "test.owner_caps", "value": "seat-a=2"});
        assert!(
            authorize_field_error(&good_grant, &synthetic_catalog).is_none(),
            "valid word_grammar word must pass"
        );

        // Press-time fail-closed: a symlink at settings.json refuses the verdict and keeps the card open.
        let victim = root.join("victim.json");
        std::fs::write(&victim, "{\"judge.outward_allowed\":[\"keep\"]}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, root.join("settings.json")).unwrap();
        let (ctx_sym, opts_sym) = parse_body(
            "Ctx.\n*! Allow :: add word :: authorize settings add judge.outward_allowed push:owner/repo@2026-12-30T13:00:00Z\n",
            9,
        )
        .unwrap();
        let sym_card = cards
            .file_decision("Symlink guard", &ctx_sym, opts_sym, "seat-a", Vec::new(), None, &Map::new())
            .unwrap();
        let sym_id = s(&sym_card, "id").to_owned();
        let err = cards.decide(&sym_id, "1", "go", By::Owner("web"), Some(1)).unwrap_err();
        assert!(err.text().contains("override file"), "expected symlink/override refusal, got: {}", err.text());
        cards.book.read().unwrap();
        assert_eq!(s(cards.book.rows.get(&sym_id).unwrap(), "status"), "open", "failed add must leave card open");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn press_word(cards: &mut Cards, action: &str, word: &str) -> Result<Row, Refused> {
        let (ctx, opts) = parse_body(
            &format!("Ctx.\n*! Do it :: one word :: authorize settings {action} judge.outward_allowed {word}\n"),
            9,
        )
        .unwrap();
        let card = cards.file_decision("One word", &ctx, opts, "seat-a", Vec::new(), None, &Map::new()).unwrap();
        let id = s(&card, "id").to_owned();
        cards.decide(&id, "1", "go", By::Owner("web"), Some(1))
    }

    #[test]
    fn a_word_press_rules_only_its_word_never_a_live_word_no_owner_ruling_named() {
        let root = temp_dir("word-no-launder");
        let settings_path = root.join("settings.json");
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let ruled = "push:akapug/ruled@2026-12-30T13:00:00Z";
        let seat_word = "push:someone/else@2026-12-30T13:00:00Z";
        let asked = "push:akapug/asked@2026-12-30T13:00:00Z";

        let first = press_word(&mut cards, "add", ruled).unwrap();
        assert_eq!(first["verdict"]["authorize"]["value"], json!([ruled]));
        // A seat holding identity.add lists a word no card asked the owner about.
        std::fs::write(&settings_path, json!({"judge.outward_allowed": [ruled, seat_word]}).to_string()).unwrap();

        let second = press_word(&mut cards, "add", asked).unwrap();
        let live: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(live["judge.outward_allowed"], json!([ruled, seat_word, asked]), "the live list keeps every concurrent word");
        assert_eq!(
            second["verdict"]["authorize"]["value"],
            json!([ruled, asked]),
            "the ruling names the pressed word and the live words an earlier ruling named, never the seat's word"
        );

        let third = press_word(&mut cards, "remove", ruled).unwrap();
        let live: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(live["judge.outward_allowed"], json!([seat_word, asked]));
        assert_eq!(third["verdict"]["authorize"]["value"], json!([asked]));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_word_press_refuses_a_timed_list_and_never_ends_its_timer() {
        // judge.outward_allowed written with --until ends by its _settings_until record (facts/git.rs
        // read_outward_setting_until). A press that rewrote the list without it would keep a temporary grant for good.
        let root = temp_dir("word-timed");
        let settings_path = root.join("settings.json");
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let before = json!({
            "judge.outward_allowed": ["akapug/temp"],
            "_settings_until": {"judge.outward_allowed": {
                "value": ["akapug/temp"], "until": 4_102_444_800.0_f64, "prior": null, "prior_present": false
            }}
        })
        .to_string();
        std::fs::write(&settings_path, &before).unwrap();

        let err = press_word(&mut cards, "add", "push:akapug/asked@2026-12-30T13:00:00Z").unwrap_err();
        assert!(err.text().contains("timed"), "expected a timed-list refusal, got: {}", err.text());
        assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), before, "a refused press writes nothing");
        cards.book.read().unwrap();
        assert!(cards.book.rows.values().all(|r| s(r, "status") == "open"), "a refused press leaves the card open");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn newest_ruled_words_breaks_same_second_ties_by_ledger_sequence() {
        let root = temp_dir("word-same-sec-tie");
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        let ts = "2026-12-18T12:00:00Z";
        let word_first = "push:akapug/first@2026-12-30T13:00:00Z";
        let word_second = "push:akapug/second@2026-12-30T13:00:00Z";

        // Append earlier ruling with a lexicographically higher id ("zzzz") and later ruling with "aaaa" at the same
        // second, then append a delivery update for "zzzz" afterwards: the newer verdict ("aaaa") must still win.
        let earlier = obj(json!({
            "id": "zzzz", "kind": "decision", "status": "decided", "asker": "seat-a",
            "verdict": {
                "by": "owner", "door": "web", "ts": ts,
                "authorize": {"kind": "settings", "action": "set", "key": "judge.outward_allowed", "value": [word_first]}
            }
        }));
        let later = obj(json!({
            "id": "aaaa", "kind": "decision", "status": "decided", "asker": "seat-a",
            "verdict": {
                "by": "owner", "door": "web", "ts": ts,
                "authorize": {"kind": "settings", "action": "set", "key": "judge.outward_allowed", "value": [word_first, word_second]}
            }
        }));
        let mut earlier_delivered = earlier.clone();
        earlier_delivered.insert("status".into(), json!("delivered"));

        cards.book.append_locked(&earlier).unwrap();
        cards.book.append_locked(&later).unwrap();
        cards.book.append_locked(&earlier_delivered).unwrap();

        // Verify both incremental read and a cold reopen agree on the newer verdict's words.
        let want: BTreeSet<String> = [word_first.to_owned(), word_second.to_owned()].into_iter().collect();
        assert_eq!(cards.newest_ruled_words("judge.outward_allowed"), want);

        let mut cold = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        cold.book.read().unwrap();
        assert_eq!(cold.newest_ruled_words("judge.outward_allowed"), want);

        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a guest, a viewer or another project's member answers a card, or a member's press counts as the owner's
    #[test]
    fn a_card_for_a_project_is_answered_once_by_its_people_and_never_as_the_owner() {
        use fleetd_room::people::Role;
        let root = temp_dir("person");
        std::fs::write(root.join("registry.json"), json!({"projects": {"lantern": {}}}).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({PEOPLE_ANSWER: true}).to_string()).unwrap();
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        cards.set_owner_names(["sam".to_owned()]);
        let who = |id: &str, name: &str, role: Role, project: &str| Person { id: id.into(), name: name.into(), role, by: Known::Linked { project: project.into(), may_ask: None } };
        let file = |cards: &mut Cards, title: &str, answers: Value| sk(&cards.file_decision(title, "It hangs in the hall.", Vec::new(), "seat-a", Vec::new(), None, answers.as_object().unwrap()).unwrap(), "id");
        let id = file(&mut cards, "Paint the shelf red?", json!({"for": "lantern"}));
        let mia = who("acct-7", "Sam", Role::Member, "lantern");
        let (there, ann) = (Some(("rooms.example", "e1")), who("acct-8", "Ann", Role::Admin, "lantern"));
        assert!(cards.answer_from_person(&id, "Approve", 1, &mia, there).unwrap_err().text().contains("does not wait for an answer of Sam"), "he has not let them");
        cards.set_people_answer(&Settings::new(&root).try_snapshot().unwrap());
        let nobody = [(who("acct-7", "Mia", Role::Viewer, "lantern"), there), (who("acct-7", "Mia", Role::Member, "other"), there), (who("sam", "Mia", Role::Member, "lantern"), there),
            (who("owner", "Mia", Role::Owner, "lantern"), there), (who("", "Mia", Role::Member, "lantern"), there), (who("acct-7", " ", Role::Member, "lantern"), there),
            (mia.clone(), Some(("sam", "e1"))), (mia.clone(), Some(("", "e1"))), (mia.clone(), Some(("rooms.example", ""))), (mia.clone(), None),
            (Person { by: Known::Local, ..mia.clone() }, there), (Person { by: Known::Local, ..mia.clone() }, None)];
        for (person, afar) in &nobody { assert!(cards.answer_from_person(&id, "Approve", 1, person, *afar).is_err(), "{person:?} {afar:?}"); }
        for answers in [json!({}), json!({"for": "lantern", "right": "kept"}), json!({"for": "lantern", "right": "everyday", "where": "where he pays the invoice"})] {
            let other = file(&mut cards, "Paint the door red?", answers);
            assert!(cards.answer_from_person(&other, "Approve", 1, &mia, there).unwrap_err().text().contains("does not wait for an answer of Sam"));
        }
        let row = cards.answer_from_person(&id, "Approve", 1, &mia, there).unwrap();
        let verdict = sub(&row, "verdict");
        assert_eq!(verdict["person"], json!({"id": "acct-7", "name": "Sam", "role": "member", "by": "linked"}));
        assert_eq!([&verdict["by"], &verdict["project"], &verdict["home"], &verdict["press"], &verdict["door"]], [&json!("acct-7"), &json!("lantern"), &json!("rooms.example"), &json!("e1"), &Value::Null]);
        // The same press again is the same answer; the next person hears who was first, and so does the owner.
        assert_eq!(sub(&cards.answer_from_person(&id, "Approve", 1, &mia, there).unwrap(), "verdict"), verdict);
        let second = "Sam of rooms.example answered it already: Approve. That answer stands.";
        assert_eq!(cards.answer_from_person(&id, "Reject", 1, &ann, Some(("rooms.example", "e2"))).unwrap_err().text(), second);
        assert_eq!(cards.decide(&id, "reject", "", By::Owner("web"), None).unwrap_err().text(), second);
        // The owner's fresh retry door must recover the person's original signed row,
        // never send a substitute in their name.
        let store = ChatStore::new(root.join("chat"), &root);
        store.ensure_dirs().unwrap();
        let pressed = PressChat { store: &store, seed: [7; 32], who: "Sam".into(), place: "rooms.example".into(),
            key: "press-e1".into(), foreign: json!({"service":"room", "remote_id":"e1"}), label: sk(&verdict, "label"), row: Mutex::default() };
        std::fs::write(store.journal_dir(), "blocked").unwrap();
        assert!(cards.deliver(&pressed, &id).is_err());
        let lane = store.room_path(&crate::store::dm_room("seat-a"));
        let original = std::fs::read(&lane).unwrap();
        std::fs::remove_file(store.journal_dir()).unwrap();
        let (done, _) = cards.deliver(&StoreChat::new(&store.chat_dir, &root), &id).unwrap();
        assert_eq!(done["delivered_ref"], serde_json::from_slice::<Value>(&original).unwrap()["id"]);
        assert_eq!(std::fs::read(&lane).unwrap(), original);
        let his = file(&mut cards, "Paint the lamp red?", json!({"for": "lantern"}));
        cards.decide(&his, "approve", "", By::Owner("web"), None).unwrap();
        assert_eq!(cards.answer_from_person(&his, "Reject", 1, &ann, there).unwrap_err().text(), "The owner answered it already: Approve. That answer stands.");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: refusal: the one card that lets a project's people answer is itself answered by one of them
    #[test]
    fn the_card_that_lets_people_answer_is_the_owners_alone() {
        let root = temp_dir("lets");
        std::fs::write(root.join("registry.json"), json!({"projects": {"lantern": {}}}).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({PEOPLE_ANSWER: true}).to_string()).unwrap();
        let mut cards = Cards::new(root.join(DECISIONS_LEDGER), Bounds::default());
        cards.set_people_answer(&Settings::new(&root).try_snapshot().unwrap());
        let (context, options) = parse_body(&format!("They ask for it.\n* Yes :: they answer :: authorize settings set {PEOPLE_ANSWER} true\n* No :: he does"), 9).unwrap();
        let id = sk(&cards.file_decision("May they answer?", &context, options, "seat-a", Vec::new(), None, json!({"for": "lantern", "right": "everyday"}).as_object().unwrap()).unwrap(), "id");
        let mia = Person { id: "acct-7".into(), name: "Mia".into(), role: fleetd_room::people::Role::Owner, by: Known::Linked { project: "lantern".into(), may_ask: None } };
        assert!(cards.answer_from_person(&id, "Yes", 1, &mia, Some(("rooms.example", "e1"))).is_err());
        assert_eq!(cards.decide(&id, "Yes", "", By::Owner("web"), None).unwrap()["status"], "decided");
        let _ = std::fs::remove_dir_all(&root);
    }
}
