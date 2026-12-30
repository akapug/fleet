//! Does this row need an ACT from this seat?
//!
//! Unclassifiable is ACT: every arm that cannot prove a row inert answers `true`. Nothing here consumes, parks or drops a row;
//! FYI means "delivered at the next wake". The urgency and ask word lists are settings (`needs_act.urgent_words`,
//! `needs_act.urgent_over_fyi_words`, `chat.dm_ask_words`); a list that does not read answers ACT, never "no urgency".

use crate::address::{broadcast, declared_act, has_tag, lead_tokens, strip_code_spans, FYI_LEAD};
use crate::names::names_match;
use crate::render::{py_str, truthy};
use crate::settings::Settings;
use crate::store::is_machine;
use crate::wordre::{AskWords, WordList};
use serde_json::{Map, Value};
use std::sync::OnceLock;

/// fleet/seatevents.py's sender (`SEAT_EVENTS`).
pub const SEAT_EVENTS: &str = "seat-events";
/// The recovery notice's tag (`_FYI_TAG` is any `[FYI...]`; this is the stale-bot sweep's).
const STALEBOT: &str = "stale-bot";
const STALEBOT_TAG: &str = "[stale-bot]";

pub const RING: &str = "ring";
pub const FILE: &str = "file";
pub const LEAVE: &str = "leave";

/// A chat row: the JSON object the door and the readers pass around (`needs_act.py` rows are dicts).
pub type Row = crate::render::Row;

/// What the classifier reads besides the row: the settings and the owner's names (machine.owner_names, read once a pass).
/// The argument bundle the meld door passes through their readers; each method delegates to this module's
/// free functions so there is one classifier, not a second copy behind the type.
pub struct Law<'a> {
    pub settings: &'a Settings,
    pub owners: Vec<String>,
}

impl Law<'_> {
    /// Read the owner names once; every method below uses the bundle rather than re-reading the setting.
    pub fn of(settings: &Settings) -> Law<'_> { Law { settings, owners: owner_names(settings) } }
    /// Delivery includes approved windows, not just full-authority doors.
    pub fn owner_message(&self, row: &Row) -> bool { owner_message_with_names(row, &self.owners) }
    /// Does this row need an ACT from the seat whose names are given?
    pub fn needs_act(&self, row: &Row, names: &[String]) -> bool { needs_act(self.settings, row, names) }
}

fn from_str(row: &Row) -> String { py_str(row.get("from").unwrap_or(&Value::Null)) }
fn sender_key(row: &Row) -> String { from_str(row).trim().to_lowercase() }
fn body_after_lead(text: &str) -> &str { &text[lead_tokens(text).len()..] }
fn is_word_char(c: char) -> bool { c.is_alphanumeric() || c == '_' }
fn is_ident_char(c: char) -> bool { c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') }

fn addr_resolved(a: &Map<String, Value>, trim: bool) -> bool {
    !truthy(a.get("error"))
        && a.get("membership").and_then(Value::as_str) == Some("JOINED")
        && a.get("canonical").and_then(Value::as_str).is_some_and(|c| !(if trim { c.trim() } else { c }).is_empty())
}

fn addr_matches(a: &Map<String, Value>, names: &[String]) -> bool {
    ["canonical", "raw"].iter().any(|k| names_match(&py_str(a.get(*k).unwrap_or(&Value::Null)), names.iter()))
}

fn rfrom_matches(row: &Row, names: &[String]) -> bool {
    row.get("rfrom").is_some_and(|v| names_match(&py_str(v), names.iter()))
}

fn is_broadcast(settings: &Settings, row: &Row, text: &str) -> bool {
    broadcast(text, settings.flag("wake.broadcast_lead_only"), owner_message(row, settings))
}

/// The `addressees` stamp is one the classifier can read: every entry a JOINED, resolved, named seat.
pub fn stamp_resolved(row: &Row) -> bool {
    match row.get("addressees") {
        None | Some(Value::Null) => true,
        Some(Value::Array(caps)) => caps.iter().all(|a| a.as_object().is_some_and(|a| addr_resolved(a, true))),
        Some(_) => false,
    }
}

/// An approved console tab can send chat, but cannot supply an owner authorization.
pub const WINDOW_ORIGIN: &str = "approved-window";

/// What he said on the phone. It wakes and is delivered like a message of his, and is never his typed word.
pub const PHONE_ORIGIN: &str = "phone";

/// Delivery only. Use `owner_rail` for decisions that require full owner authority.
pub fn owner_message_origin(origin: &str) -> bool {
    origin == WINDOW_ORIGIN || origin == PHONE_ORIGIN || crate::owneraway::OWNER_RAILS.contains(&origin)
}

pub(crate) fn owner_message_parts(origin: &str, foreign: bool, from: &str, names: &[String]) -> bool {
    if foreign || !owner_message_origin(origin) || from.is_empty() { return false; }
    let from = from.to_lowercase();
    names.iter().any(|n| n.to_lowercase() == from)
}

/// For readers that already have the owner's names, including the console unread count.
pub fn owner_message_with_names(row: &Row, names: &[String]) -> bool {
    owner_message_parts(
        row.get("origin").and_then(Value::as_str).unwrap_or_default(),
        row.get("foreign").is_some_and(|v| !v.is_null()),
        row.get("from").and_then(Value::as_str).unwrap_or_default(),
        names,
    )
}

/// The row bears the owner's name, proven or not: it is read FIRST. For the order of reading only, never for authority.
pub fn bears_owner_name(row: &Row, names: &[String]) -> bool {
    let from = row.get("from").and_then(Value::as_str).unwrap_or_default().to_lowercase();
    !row.get("foreign").is_some_and(|v| !v.is_null()) && names.iter().any(|n| n.to_lowercase() == from)
}

/// A local owner message, including one sent from an approved window.
pub fn owner_message(row: &Row, settings: &Settings) -> bool {
    row.get("origin").and_then(Value::as_str).is_some_and(owner_message_origin)
        && owner_message_with_names(row, &owner_names(settings))
}

/// A message he said on the phone.
pub fn by_phone(row: &Row, settings: &Settings) -> bool {
    row.get("origin").and_then(Value::as_str) == Some(PHONE_ORIGIN) && owner_message(row, settings)
}

/// Full owner authority only. Never use the broader message origins here.
pub fn owner_rail(row: &Row, settings: &Settings) -> bool {
    if row.get("foreign").is_some_and(|v| !v.is_null()) { return false; }
    let origin = row.get("origin").and_then(Value::as_str).unwrap_or_default();
    crate::owneraway::OWNER_RAILS.contains(&origin) && owner_names(settings).iter().any(|n| *n == from_str(row).to_lowercase())
}

/// `machine.owner_names()`: `chat.owner_names`, then the login, then `owner`.
pub fn owner_names(settings: &Settings) -> Vec<String> {
    let configured: Vec<String> = settings.words("chat.owner_names").iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect();
    if !configured.is_empty() { return configured; }
    for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Some(v) = std::env::var(var).ok().filter(|v| !v.is_empty()) { return vec![v.to_lowercase()]; }
    }
    vec!["owner".into()]
}

/// `classify._text(row)`: the row's text when it is a string, `None` otherwise. An EMPTY string is text.
pub fn text_of(row: &Row) -> Option<&str> { fleetd_infra::chat_lead::heard(row) }

/// `_known_names(names)`: a reader identity is a populated list of usable seat names.
pub fn known_names(names: &[String]) -> bool {
    !names.is_empty() && names.iter().all(|n| !n.trim().is_empty() && n.trim() == n)
}

const URGENT_WORDS: &[&str] = &[
    "deadline",
    "overdue",
    r"due\s+(?:by|before|at|in)",
    r"veto\s+window",
    "expir(?:e|es|ed|ing|y)",
    "fail(?:s|ed|ing|ure|ures)?",
    "refused",
    "broken",
    "outage",
    "error",
    "regress(?:ed|ion|ions)?",
    "blocker",
    "urgent",
    "p0",
];

const URGENT_OVER_FYI_WORDS: &[&str] = &[
    "deadline",
    "overdue",
    r"due\s+(?:by|before|at|in)",
    r"veto\s+window",
    "expiry",
    "outage",
    "urgent",
    "p0",
];

static URGENT_RE: OnceLock<Option<WordList>> = OnceLock::new();
static URGENT_OVER_FYI_RE: OnceLock<Option<WordList>> = OnceLock::new();

fn urgent_list(cell: &OnceLock<Option<WordList>>, words: &[&str], row: &Row) -> bool {
    let Some(text) = text_of(row).filter(|t| !t.is_empty()) else { return false };
    cell.get_or_init(|| {
        let owned: Vec<String> = words.iter().map(|s| (*s).to_owned()).collect();
        WordList::compile(&owned)
    })
    .as_ref()
    .is_none_or(|list| list.hits(text))
}

pub fn urgent(_settings: &Settings, row: &Row) -> bool { urgent_list(&URGENT_RE, URGENT_WORDS, row) }

/// Narrower urgency words that still outrank a non-machine poster's typed FYI.
pub fn urgent_over_fyi(_settings: &Settings, row: &Row) -> bool {
    urgent_list(&URGENT_OVER_FYI_RE, URGENT_OVER_FYI_WORDS, row)
}

/// `stalebot_sweep`: from stale-bot and tagged `[stale-bot]`.
pub fn stalebot_sweep(row: &Row) -> bool {
    text_of(row).is_some_and(|t| t.contains(STALEBOT_TAG)) && sender_key(row) == STALEBOT
}

/// `declared_fyi`: the poster TYPED it FYI past its leading mentions/tags.
pub fn declared_fyi(row: &Row) -> bool {
    let Some(text) = text_of(row) else { return false };
    let lead = lead_tokens(text);
    has_tag(&lead, "FYI") || text[lead.len()..].starts_with(FYI_LEAD)
}

/// `own_fyi_declaration`: the poster's OWN `[FYI]` tag, not a pasted lead.
pub fn own_fyi_declaration(row: &Row) -> bool {
    let Some(text) = text_of(row) else { return false };
    let lead = lead_tokens(text);
    has_tag(&lead, "FYI") || text[lead.len()..].strip_prefix(FYI_LEAD).is_some_and(|after| has_tag(&lead_tokens(after), "FYI"))
}

/// `machine_typed_fyi`: the canonical FYI lead from a declared machine producer.
pub fn machine_typed_fyi(row: &Row) -> bool {
    let who = sender_key(row);
    let Some(text) = text_of(row).filter(|t| !t.is_empty()) else { return false };
    who != SEAT_EVENTS && is_machine(&who) && body_after_lead(text).starts_with(FYI_LEAD)
}

/// `_owner_named(low)`: the owner is named as a word, not inside a path or an address.
fn owner_named(low: &str, owners: &[String]) -> bool {
    let t: Vec<char> = low.chars().collect();
    owners.iter().filter(|n| !n.is_empty()).any(|n| {
        let want: Vec<char> = format!("@{n}").chars().collect();
        let bare: Vec<char> = n.chars().collect();
        [bare, want].into_iter().any(|pat| {
            (0..t.len().saturating_sub(pat.len() - 1)).any(|i| {
                t.len() >= i + pat.len()
                    && t[i..i + pat.len()] == pat[..]
                    && (i == 0 || !(is_word_char(t[i - 1]) || "/@.-".contains(t[i - 1])))
                    && t.get(i + pat.len()).is_none_or(|c| !(is_word_char(*c) || "/@-".contains(*c)))
            })
        })
    })
}

pub(crate) const DM_ASK_WORDS: &[&str] = &[
    "please", "pls", "can you", "could you", "would you", "will you", "would it", "you must", "(you)",
    "you should", "you need", "need", "needs", "needed", "if you", "let me know", "lmk", "your row",
    "your move", "your turn", "your call", "yours", "waiting on you", "waiting for you", "back with you",
    "owner", "asap", "red", "`fleet", "^read", "^re-read", "^run", "^rerun", "^re-run", "^record",
    "^review", "^check", "^confirm", "^approve", "^answer", "^reply", "^respond", "^send", "^post",
    "^land", "^merge", "^rebase", "^push", "^pull", "^take", "^claim", "^stop", "^start", "^restart",
    "^resume", "^relaunch", "^re-arm", "^rearm", "^fix", "^cure", "^apply", "^use", "^dispatch",
    "^re-dispatch", "^redispatch", "^ask", "^tell", "^look", "^verify", "^retry", "^release", "^cancel",
    "^kill", "^set", "^raise", "^file", "^close", "^reopen", "^assign", "^route", "^decide", "^choose",
    "^pick", "^add", "^remove", "^drop", "^revert", "^ping", "^wake", "^join", "^ack", "^acknowledge",
    "^sign", "^accept", "^reject", "^concur", "^mark", "^rule", "^go", "^do", "^don't", "^dont", "^never",
    "^try", "^put", "^grant", "^allow", "^unblock", "^present", "^hand", "^give", "^share", "^report",
    "^ship", "^build", "^test", "^measure", "^note", "^see", "^hold", "^keep",
];

pub(crate) const REPORT_LEADS: &[&str] = &["LANDED", "CONCUR", "CLOSED", "ACK", "taking", "accepted", "read recorded"];

fn dm_ask_words_compiled() -> Option<AskWords> {
    AskWords::compile(&DM_ASK_WORDS.iter().map(|s| (*s).to_string()).collect::<Vec<_>>())
}

/// `asks(text)`: THE ONE ASK HEURISTIC. Unreadable words, or no text, answer true.
pub fn asks(settings: &Settings, text: &str) -> bool {
    let Some(words) = dm_ask_words_compiled() else { return true };
    if text.contains('?') { return true; }
    let low = text.to_lowercase();
    if words.loose_hit(&low) || owner_named(&low, &owner_names(settings)) { return true; }
    for sentence in split_sentences(body_after_lead(text)) {
        let sentence = strip_enumerator(sentence.trim());
        let first: String = body_after_lead(&sentence).chars().take_while(|c| c.is_ascii_alphabetic() || *c == '\'' || *c == '-').collect();
        if words.imperative(&first, body_after_lead(&sentence)) { return true; }
    }
    false
}

/// `_SENTENCES.split`: at `.` `!` `;` `:` or a newline, or at a spaced dash (en/em dash, `--`, `-`).
fn split_sentences(text: &str) -> Vec<String> {
    let t: Vec<char> = text.chars().collect();
    let (mut out, mut start, mut i) = (Vec::new(), 0, 0);
    while i < t.len() {
        let terminator = matches!(t[i], '.' | '!' | ';' | ':' | '\n');
        let dash = !terminator && i > 0 && t[i - 1].is_whitespace()
            && (matches!(t[i], '\u{2014}' | '\u{2013}') || (t[i] == '-' && t.get(i + 1).is_some_and(|c| c.is_whitespace() || *c == '-')));
        if !terminator && !dash { i += 1; continue; }
        if i > start { out.push(t[start..i].iter().collect()); }
        if terminator {
            i += 1;
        } else {
            while i < t.len() && (t[i].is_whitespace() || t[i] == '-') { i += 1; }
            while i < t.len() && !t[i].is_alphabetic() { i += 1; }
        }
        start = i;
    }
    if start < t.len() { out.push(t[start..].iter().collect()); }
    out
}

/// `_ENUM`: a leading enumerator `(a)`, `1)`, `2.`, `-`, `*`, with its decoration.
fn strip_enumerator(sentence: &str) -> String {
    let t: Vec<char> = sentence.chars().collect();
    let mut i = t.iter().take_while(|c| !c.is_alphanumeric() && **c != '(').count();
    if t.get(i) == Some(&'(') { i += 1; }
    let start = i;
    while i < t.len() && t[i].is_ascii_alphanumeric() { i += 1; }
    if i - start <= 2 && t.get(i).is_some_and(|c| matches!(c, ')' | '.')) {
        i += 1;
        while i < t.len() && !t[i].is_alphabetic() { i += 1; }
        return t[i..].iter().collect();
    }
    sentence.to_string()
}

/// `friction_report`: `None` unless the row is a friction-autopilot report; else whether this reader must act.
pub fn friction_report(row: &Row, names: &[String]) -> Option<bool> {
    if sender_key(row) != SEAT_EVENTS { return None; }
    let text = text_of(row).unwrap_or_default();
    let lead = lead_tokens(text);
    let body = text[lead.len()..].strip_prefix(FYI_LEAD)?;
    if !friction_body(body) { return None; }
    if let Some(owner) = owner_of(body) { return Some(names_match(&owner, names.iter())); }
    Some(lead.is_empty() || mentions_any(text, names))
}

/// `_FRICTION` (`(?:fleet friction|seat pain): .*\btask/\d+`, DOTALL): the pilot's report body.
fn friction_body(body: &str) -> bool {
    let lower = body.to_lowercase();
    let Some(at) = lower.find("fleet friction").or_else(|| lower.find("seat pain")) else { return false };
    let Some((_, rest)) = body[at..].split_once(':') else { return false };
    if !rest.starts_with(' ') { return false; }
    // `.*\btask/\d+` with DOTALL: the nearest `task/<digits>` anywhere after the colon.
    let mut from = 0;
    while let Some(pos) = rest[from..].find("task/") {
        let at = from + pos;
        let boundary = at == 0 || !is_word_char(rest[..at].chars().next_back().unwrap_or(' '));
        if boundary && rest[at + 5..].chars().next().is_some_and(|c| c.is_ascii_digit()) { return true; }
        from = at + 5;
    }
    false
}

/// `_OWNER` (`\bOwner: @([A-Za-z0-9._-]+)`): the owner a report names.
fn owner_of(body: &str) -> Option<String> {
    let at = body.find("Owner: @")?;
    if at > 0 && is_word_char(body[..at].chars().next_back().unwrap_or(' ')) { return None; }
    let name: String = body[at + "Owner: @".len()..].chars().take_while(|c| is_ident_char(*c)).collect();
    (!name.is_empty()).then_some(name)
}

pub fn sender_is_machine(row: &Row) -> bool { is_machine(&sender_key(row)) }

/// `seat_event_recovery`: a `#seats` recovery notice from seat-events.
pub fn seat_event_recovery(row: &Row) -> bool {
    sender_key(row) == SEAT_EVENTS && text_of(row).is_some_and(|t| body_after_lead(t).starts_with(FYI_LEAD))
}

/// `addressed_elsewhere`: PROVABLY addressed to other seats and not this one. An [ACT] or urgent row is not read so: it wakes.
pub fn addressed_elsewhere(settings: &Settings, row: &Row, names: &[String]) -> bool {
    text_of(row).is_some_and(|text| !declared_act(text)) && !urgent(settings, row) && stamped_elsewhere(settings, row, names)
}

/// The stamp's own reading of [`addressed_elsewhere`], whatever tag the row leads with: every addressee resolved and none
/// of them this seat, which the row neither @-names, answers nor shares with everyone; not the owner's row. Its urgent words are its addressee's: "blocked" wakes that seat.
fn stamped_elsewhere(settings: &Settings, row: &Row, names: &[String]) -> bool {
    if !known_names(names) { return false; }
    let (Some(addrs), Some(text)) = (row.get("addressees").and_then(Value::as_array), text_of(row)) else { return false };
    if addrs.is_empty() || truthy(row.get("dm")) || truthy(row.get("react")) || is_broadcast(settings, row, text)
        || owner_message(row, settings) || rfrom_matches(row, names)
    {
        return false;
    }
    addrs.iter().all(|a| a.as_object().is_some_and(|a| addr_resolved(a, false) && !addr_matches(a, names)))
        && !mentions_any(text, names)
}

/// Does `text` (outside code spans and quotes) ask `role` directly: `@<role>` / `@<role>s`, or when the row's
/// address lead names no other seat, a role-addressing phrase (`for the <role>`, `to the <role>`, `ask the <role>`,
/// `asking the <role>`, `for <role>:`, `to <role>:`, or a line opening with `<role>:` / `<role>s:`)?
fn asks_role(clean: &str, raw_text: &str, role: &str) -> bool {
    let role = role.trim().to_ascii_lowercase();
    if role.is_empty() {
        return false;
    }
    let plural = format!("{role}s");
    if mentions(clean, &role) || mentions(clean, &plural) {
        return true;
    }
    if !crate::address::addressed_tokens(raw_text).is_empty() {
        return false;
    }
    let unquoted = crate::ownerorder::unquoted(clean);
    let contains_phrase = |hay: &str, needle: &str| -> bool {
        let bytes = hay.as_bytes();
        let mut from = 0;
        while let Some(rel) = hay[from..].find(needle) {
            let start = from + rel;
            let end = start + needle.len();
            let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let right_ok = end == bytes.len()
                || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-' || bytes[end] == b'_');
            if left_ok && right_ok {
                return true;
            }
            from = start + 1;
        }
        false
    };
    for prefix in ["for the ", "to the ", "ask the ", "asking the "] {
        if contains_phrase(&unquoted, &format!("{prefix}{role}"))
            || contains_phrase(&unquoted, &format!("{prefix}{plural}"))
        {
            return true;
        }
    }
    for prefix in ["for ", "to "] {
        if contains_phrase(&unquoted, &format!("{prefix}{role}:"))
            || contains_phrase(&unquoted, &format!("{prefix}{plural}:"))
        {
            return true;
        }
    }
    unquoted.lines().any(|line| {
        let rest = &line[lead_tokens(line).len()..];
        let trimmed = rest.trim_start();
        trimmed.starts_with(&format!("{role}:")) || trimmed.starts_with(&format!("{plural}:"))
    })
}

pub fn for_seat_at_boundary(settings: &Settings, row: &Row, room: &str, names: &[String], role: Option<&str>) -> bool {
    if !known_names(names) {
        return true;
    }
    if room.starts_with(crate::store::DM_PREFIX)
        || truthy(row.get("dm"))
        || room.starts_with("meld-")
        || crate::meld::is_pair(room)
        || owner_message(row, settings)
        || bears_owner_name(row, &owner_names(settings))
        || ["TEAM", "OWNER"].iter().any(|tag| from_fleet(settings, row, tag))
        || never_waits(row, room)
        || sealed_form(settings, row, names) == Some(RING)
        || rfrom_matches(row, names)
        || (truthy(row.get("react"))
            && row.get("tfrom").is_some_and(|v| names_match(&py_str(v), names.iter())))
    {
        return true;
    }
    if row
        .get("addressees")
        .and_then(Value::as_array)
        .is_some_and(|addrs| addrs.iter().any(|a| a.as_object().is_some_and(|a| addr_matches(a, names))))
    {
        return true;
    }
    let Some(text) = text_of(row) else {
        return !fleetd_infra::chat_lead::is_foreign(row);
    };
    if mentions_any(text, names)
        || crate::deliverable::parent_addressed(row, names)
        || is_broadcast(settings, row, text)
    {
        return true;
    }
    let clean = strip_code_spans(text);
    if mentions(&clean, "here") {
        return true;
    }
    let named = |w: &str| names_match(w.trim_end_matches('.'), names.iter());
    if clean.split(|c: char| !(is_ident_char(c) || c == '/')).any(|w| !w.is_empty() && named(w)) {
        return true;
    }
    role.is_some_and(|r| asks_role(&clean, text, r))
}

/// `mentions_any(text, names)`: does the text @-name one of `names`, outside code spans?
pub fn mentions_any(text: &str, names: &[String]) -> bool {
    if text.is_empty() || names.is_empty() { return false; }
    let clean = strip_code_spans(text);
    names.iter().any(|n| !n.is_empty() && mentions(&clean, n))
}

pub fn mentions(clean: &str, seat: &str) -> bool {
    if clean.is_empty() || seat.is_empty() { return false; }
    let t: Vec<char> = clean.chars().collect();
    let seat_low = seat.to_lowercase();
    let want_len = seat_low.chars().count();
    let child = !seat.contains('/');
    (0..t.len()).any(|i| {
        if t[i] != '@' || t.len() < i + 1 + want_len { return false; }
        if t[i + 1..i + 1 + want_len].iter().collect::<String>().to_lowercase() != seat_low { return false; }
        let mut end = i + 1 + want_len;
        // `(?:/[A-Za-z0-9][A-Za-z0-9._-]*)?`: a child address is the same seat's.
        if child && t.get(end) == Some(&'/') && t.get(end + 1).is_some_and(char::is_ascii_alphanumeric) {
            end += 1;
            while t.get(end).is_some_and(|c| is_ident_char(*c)) { end += 1; }
        }
        // `(?![A-Za-z0-9_/`-]|\.[A-Za-z0-9_`-])`: a full stop ends a sentence, not a name.
        match t.get(end) {
            None => true,
            Some(&c) if c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '\u{60}' | '-') => false,
            Some('.') => !t.get(end + 1).is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\u{60}' | '-')),
            _ => true,
        }
    })
}

/// `addresses`: does the row ADDRESS this seat? A DM to it, a reply, a reaction, an @mention, an @all, an addressee stamp.
pub fn addresses(settings: &Settings, row: &Row, names: &[String]) -> bool {
    if !known_names(names) { return true; }
    if let Some(dm) = row.get("dm").filter(|v| truthy(Some(v))) {
        return dm.as_str().filter(|d| !d.trim().is_empty()).is_none_or(|dm| names_match(dm, names.iter()));
    }
    let Some(text) = text_of(row) else { return true };
    if truthy(row.get("react")) || rfrom_matches(row, names) || is_broadcast(settings, row, text) { return true; }
    for a in row.get("addressees").and_then(Value::as_array).into_iter().flatten() {
        let Some(a) = a.as_object() else { return true };
        if addr_matches(a, names) { return true; }
    }
    mentions_any(text, names)
}

/// `sealed_form`: RING, FILE or LEAVE for a row whose door sealed its form; `None` for every other row.
pub fn sealed_form(settings: &Settings, row: &Row, names: &[String]) -> Option<&'static str> {
    let field = crate::tags::form(row)?;
    if !known_names(names) { return None; }
    let addressed = addresses(settings, row, names);
    if truthy(row.get("dm")) && !addressed { return Some(LEAVE); }
    let mut loud = LEAVE;
    for item in field {
        let Some(tag) = item.get("tag").and_then(Value::as_str) else { continue };
        let of = item.get("attrs").and_then(Value::as_object).and_then(|a| a.get("of")).and_then(Value::as_str).unwrap_or_default();
        if tag == "ask" && names_match(of.strip_prefix("seat:").unwrap_or(of), names.iter()) { return Some(RING); }
        if matches!(tag, "say" | "verdict" | "finding") {
            if addressed { return Some(RING); }
            loud = FILE;
        } else if addressed {
            loud = FILE;
        }
    }
    Some(loud)
}

/// Words that ring a seat wherever the row names it: its lead's control and a meld's verdicts.
const ORDER_WORDS: [&str; 9] = ["STOP", "P0", "HOLD", "AGREE", "AGREED", "SPLIT", "REFUTE", "REFUTED", "RED"];

/// Phrases that ask out loud, whole words wherever they stand.
const CLEAR_ASKS: [&str; 16] = [
    "please", "pls", "can you", "could you", "would you", "will you", // a request
    "must", "waiting on you", "waiting for you", // somebody is held up
    "let me know", "lmk", "asap", "tell me", "asked you", "to me", "yours to", // an answer is wanted
];

pub(crate) fn has_question_or_ask(text: &str) -> bool {
    let clean = strip_code_spans(text);
    if clean
        .split_whitespace()
        .any(|w| !(w.starts_with("http://") || w.starts_with("https://")) && w.contains('?'))
    {
        return true;
    }
    clean
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|tok| tok == "ASK" || tok.eq_ignore_ascii_case("asking"))
}

/// Does the row plainly ask: a "?", a [CLEAR_ASKS] phrase, or an imperative of `chat.dm_ask_words` (its `^` entries) opening
/// what follows this seat's own name? A pair room's row that does not name the seat speaks to it from the start. Words that
/// do not read answer `true`.
fn clear_ask(_settings: &Settings, text: &str, names: &[String]) -> bool {
    let compile = |w: Vec<String>| AskWords::compile(&w);
    let (Some(words), Some(phrases)) = (
        dm_ask_words_compiled(),
        compile(CLEAR_ASKS.map(String::from).to_vec()),
    ) else {
        return true;
    };
    if has_question_or_ask(text) || phrases.loose_hit(&text.to_lowercase()) { return true; }
    let opens_with_verb = |mut rest: &str| {
        loop {
            rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != '[');
            let lead = lead_tokens(rest).len();
            if lead == 0 { break; }
            rest = &rest[lead..];
        }
        let first: String = rest.chars().take_while(|c| c.is_ascii_alphabetic() || *c == '\'' || *c == '-').collect();
        words.imperative(&first, rest)
    };
    let clean = strip_code_spans(text);
    if !mentions_any(text, names) { return opens_with_verb(&clean); }
    clean.match_indices('@').any(|(at, _)| {
        let after = clean[at + 1..].split('@').next().unwrap_or_default();
        let this = &clean[at..at + 1 + after.len()];
        names.iter().filter(|n| crate::address::mentions(this, n)).any(|n| this.get(1 + n.len()..).is_some_and(&opens_with_verb))
    })
}

/// Does an [ACT] or [ASK] stand beside one of `names` in `clean`: in the run of @names and tags that holds the mention, or
/// after it and before the next `@` of its line?
fn order_beside(clean: &str, names: &[String]) -> bool {
    let tagged = |s: &str| has_tag(s, "ACT") || has_tag(s, "ASK");
    clean.split('\n').any(|line| {
        line.match_indices('@').any(|(at, _)| {
            // This one mention and what follows it, up to the next `@`.
            let after = line[at + 1..].split('@').next().unwrap_or_default();
            if !names.iter().any(|n| crate::address::mentions(&line[at..at + 1 + after.len()], n)) {
                return false;
            }
            tagged(after)
                || line.match_indices(['@', '[']).take_while(|(from, _)| *from <= at).any(|(from, _)| {
                    let run = lead_tokens(&line[from..]);
                    run.len() > at - from && tagged(&run)
                })
        })
    })
}

/// May a row the seat is only named under wait? [`orders_nothing`], and not private, a reaction, a meld turn or a reply.
fn may_hold(settings: &Settings, row: &Row, names: &[String]) -> bool {
    !["dm", "react", "meld_marker"].iter().any(|k| truthy(row.get(*k)))
        && !rfrom_matches(row, names)
        && orders_nothing(settings, row, names)
}

/// Is there no order in this row for the seat? Not the owner's, no broadcast, no [MELD] or [LOCK] lead, no order word,
/// not routed to it, nothing sealed for it. Any doubt is `false`.
fn orders_nothing(settings: &Settings, row: &Row, names: &[String]) -> bool {
    let Some(text) = text_of(row) else { return false };
    if !known_names(names) || owner_message(row, settings) || is_broadcast(settings, row, text) {
        return false;
    }
    let lead = lead_tokens(text);
    if has_tag(&lead, "MELD") || has_tag(&lead, "LOCK")
        || words(&strip_code_spans(text)).any(|w| ORDER_WORDS.contains(&w))
    {
        return false;
    }
    // A routed row is an order; an <ask> or a verdict sealed for the seat is one too.
    let sealed_order = crate::tags::form(row).into_iter().flatten().any(|item| match item.get("tag").and_then(Value::as_str) {
        Some("verdict") => true,
        Some("ask") => item.get("attrs").and_then(|a| a.get("of")).and_then(Value::as_str)
            .is_none_or(|of| names_match(of.strip_prefix("seat:").unwrap_or(of), names.iter())),
        _ => false,
    });
    !routed_here(row, names) && !sealed_order
}

/// Words that, right before a name, speak about its agent and ask it nothing ("report to @x", "from @x").
const BEFORE_ABOUT: [&str; 11] = ["to", "tell", "from", "by", "with", "of", "for", "after", "until", "via", "ask"];
/// What, right after a name that neither opens its sentence nor follows a colon, only tells of its agent.
const AFTER_ABOUT: [&str; 11] = ["said", "says", "has", "had", "was", "is", "wrote", "found", "landed", "asked", "took"];

/// Is every mention of `names` in this unquoted sentence PROVEN to ask it nothing? Any doubt is `false`.
fn only_spoken(sentence: &str, names: &[String]) -> bool {
    let asks = words(sentence).any(|w| matches!(w, "please" | "pls" | "you" | "your"));
    sentence.match_indices('@').all(|(at, _)| {
        let tail = sentence[at + 1..].split('@').next().unwrap_or_default();
        let this = &sentence[at..at + 1 + tail.len()];
        if !names.iter().any(|n| mentions(this, n)) {
            return true;
        }
        let after = sentence[at + 1..].trim_start_matches(|c| is_ident_char(c) || c == '/');
        if asks || after.contains('?') || after.starts_with(':') {
            return false;
        }
        let before = &sentence[..at];
        let near = before.ends_with(char::is_whitespace)
            && before.split_whitespace().next_back().is_some_and(|w| BEFORE_ABOUT.contains(&w.trim_start_matches('(')));
        if near || (before.ends_with('(') && after.starts_with(')')) {
            return true;
        }
        // The sender's own [FYI] on the name, or a mood notice's "@x check-in".
        if after.starts_with(" [fyi]") || after.starts_with(" check-in") {
            return true;
        }
        // A name that opens its sentence, or follows a colon, may be given a job ("...: @x has read it, it says why").
        let start = before.trim_start_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '@' | '['));
        if lead_tokens(start).len() >= start.len() || before.trim_end().ends_with(':') {
            return false;
        }
        after.starts_with("'s ") || after.split_whitespace().next().is_some_and(|w| {
            after.starts_with(' ') && AFTER_ABOUT.contains(&w.trim_end_matches([',', '.', ';', ')']))
        })
    })
}

pub fn spoken_about(row: &Row, names: &[String]) -> bool {
    let Some(text) = text_of(row) else { return false };
    if ["dm", "react"].iter().any(|k| truthy(row.get(*k))) || rfrom_matches(row, names) || routed_here(row, names)
        || row.get("origin").and_then(Value::as_str).is_some_and(owner_message_origin)
    {
        return false;
    }
    let lead = crate::address::addressed_tokens(text);
    let clean = crate::ownerorder::unquoted(&strip_code_spans(text));
    !lead.is_empty()
        && !lead.iter().any(|t| crate::address::is_broadcast(&format!("@{t}")))
        && !crate::address::lead_names_match(&lead, names)
        && mentions_any(text, names)
        && !order_beside(&clean, names)
        && crate::ownerorder::sentences(&clean).iter().all(|s| only_spoken(s, names))
}

/// A rest's router added this seat to the row (restroute.rs).
fn routed_here(row: &Row, names: &[String]) -> bool {
    row.get("addressees").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
        .any(|a| a.contains_key(crate::restroute::ROUTED_FROM) && addr_matches(a, names))
}

/// Is this a row that only speaks about the seat ([`spoken_about`]) and orders it nothing ([`orders_nothing`])? It needs
/// no act of it and does not start it; the seat reads it at its next tool boundary.
pub fn named_only_below(settings: &Settings, row: &Row, names: &[String]) -> bool {
    may_hold(settings, row, names) && spoken_about(row, names)
}

/// A meeting's room (`meld-<number>...`), not a pair's standing room.
fn meeting_room(room: &str) -> bool { room.starts_with("meld-") && !crate::meld::standing::is_standing_room(room) }

/// The words of `text` outside its code spans: how an order word such as RED is read.
fn words(clean: &str) -> impl Iterator<Item = &str> { clean.split(|c: char| !c.is_alphanumeric()) }

/// May this row not be held by the gap between two wakes (`beacon_doorbell.min_gap_s`)? A meeting's turn, a [P0] or
/// [CLEAR] or P0 row, or one that says RED of main. The owner's own rows are read apart, by `owner`.
pub fn never_waits(row: &Row, room: &str) -> bool {
    let clean = strip_code_spans(text_of(row).unwrap_or_default());
    // P0 as a tag anywhere, or as the first word past the leading names and tags ("[ACT] P0: ...").
    let head = words(&clean[lead_tokens(&clean).len()..]).find(|w| !w.is_empty());
    meeting_room(room) || head == Some("P0") || ["P0", "CLEAR"].iter().any(|tag| has_tag(&clean, tag))
        || (words(&clean).any(|w| w == "RED") && words(&clean).any(|w| w == "main"))
}

/// Is there nothing in this row for the seat to do as it is written? No meeting or task room, no order
/// ([`orders_nothing`]), no [ACT] or [ASK], no [CLEAR_ASKS] ask and no deadline. Any doubt is `false`.
fn only_tells(settings: &Settings, row: &Row, room: &str, names: &[String]) -> bool {
    let Some(text) = text_of(row) else { return false };
    // What another system's words ask is never read, so such a row is never held as one that only tells.
    !(fleetd_infra::chat_lead::is_foreign(row) || meeting_room(room) || (crate::meld::is_pair(room) && !room.starts_with("meld-")))
        && orders_nothing(settings, row, names)
        && !["ACT", "ASK", "MELD", "LOCK"].iter().any(|tag| has_tag(text, tag))
        && !clear_ask(settings, text, names)
        && !urgent_over_fyi(settings, row)
}

pub fn named_report(settings: &Settings, row: &Row, room: &str, names: &[String]) -> bool {
    let Some(text) = text_of(row) else { return false };
    !room.starts_with(crate::store::DM_PREFIX)
        && may_hold(settings, row, names)
        && (mentions_any(text, names) || crate::deliverable::pair_row(settings, row, room, names))
        && !crate::store::is_service_name(settings, &from_str(row))
        && only_tells(settings, row, room, names)
}

pub fn asks_nothing(settings: &Settings, row: &Row, room: &str, names: &[String]) -> bool {
    let Some(text) = text_of(row) else { return false };
    let marker = row.get("meld_marker").and_then(Value::as_str).unwrap_or_default();
    only_tells(settings, row, room, names)
        && !truthy(row.get("react"))
        && ["", "YIELD", "DONE"].contains(&marker)
        // A free-text private message stays an ask whatever its words (chat.dm_ask_words): only its sender's [FYI] tells.
        && (own_fyi_declaration(row) || !(room.starts_with(crate::store::DM_PREFIX) || truthy(row.get("dm")) || asks(settings, text)))
        && !(crate::store::is_verify_sender(&from_str(row)) && urgent(settings, row))
}

pub fn from_fleet(settings: &Settings, row: &Row, tag: &str) -> bool {
    crate::store::is_service_name(settings, &from_str(row)) && text_of(row).is_some_and(|text| has_tag(text, tag))
}

/// `needs_act(row, names)`: does this row need an ACT from the seat whose names are given?
pub fn needs_act(settings: &Settings, row: &Row, names: &[String]) -> bool {
    if !known_names(names) { return true; }
    let from = from_str(row);
    if from.trim().is_empty() || !stamp_resolved(row) || owner_message(row, settings) { return true; }
    if named_only_below(settings, row, names) { return false; }
    if let Some(sealed) = sealed_form(settings, row, names) { return sealed == RING; }
    let text = text_of(row).unwrap_or_default();
    if declared_act(text) && !crate::address::declared_fyi_for(text, names) { return true; }
    if row.get("text").and_then(Value::as_str).is_none_or(|t| t.trim().is_empty()) { return true; }
    if stalebot_sweep(row) || machine_typed_fyi(row) { return false; }
    if settings.flag("chat.lean") && friction_report(row, names).is_some() { return false; }
    if own_fyi_declaration(row) && !is_machine(&from.trim().to_lowercase()) { return urgent_over_fyi(settings, row); }
    if urgent(settings, row) { return true; }
    if let Some(owned) = friction_report(row, names) { return owned; }
    if seat_event_recovery(row) { return urgent(settings, row); }
    if declared_fyi(row) { return false; }
    urgent(settings, row) || !addressed_elsewhere(settings, row, names)
}

/// `post.report_lead`: the failure-report precedence word a text leads with past its mentions, or `None`.
pub fn report_lead(_settings: &Settings, text: &str) -> Option<String> {
    if text.trim().is_empty() { return None; }
    let low = body_after_lead(text).to_lowercase();
    REPORT_LEADS.iter().find(|word| {
        let lead = word.to_lowercase();
        low.starts_with(&lead) && low.chars().nth(lead.chars().count()).is_none_or(|c| !(is_word_char(c) || c == '-'))
    }).map(|w| (*w).to_string())
}

/// `lead_mention`: `text` led by this seat's @mention when the delivery line would cut every mention of it.
pub fn lead_mention(text: &str, names: &[String], cap: usize) -> String {
    let (shown, cut) = crate::names::scrub_cut(text, cap);
    if !cut { return text.to_string(); }
    let clean = strip_code_spans(text);
    let hits: Vec<(&String, usize)> = names.iter().filter(|n| !n.is_empty()).filter_map(|n| mention_at(&clean, n).map(|at| (n, at))).collect();
    if hits.is_empty() || hits.iter().any(|(n, _)| mention_in(&shown, n)) { return text.to_string(); }
    let lead: String = clean.chars().skip(hits[0].1).take_while(|c| *c != ' ' && *c != '\n').collect();
    format!("{lead}, named past the cut: {text}")
}

fn mention_at(clean: &str, seat: &str) -> Option<usize> {
    let (t, want): (Vec<char>, String) = (clean.chars().collect(), format!("@{seat}").to_lowercase());
    let wlen = want.chars().count();
    (0..t.len()).find(|&i| t.len() >= i + wlen && t[i..i + wlen].iter().collect::<String>().to_lowercase() == want)
}

fn mention_in(shown: &str, seat: &str) -> bool {
    let (t, w): (Vec<char>, Vec<char>) = (shown.to_lowercase().chars().collect(), format!("@{}", seat.to_lowercase()).chars().collect());
    (0..t.len()).any(|i| t.len() >= i + w.len() && t[i..i + w.len()] == w[..] && t.get(i + w.len()).is_none_or(|c| !is_ident_char(*c)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Row;
    use serde_json::json;
    use std::path::Path;

    fn settings() -> Settings {
        Settings::new(Path::new("/nonexistent-store-for-tests"))
    }

    fn row(v: serde_json::Value) -> Row {
        v.as_object().cloned().unwrap()
    }

    fn names() -> Vec<String> {
        vec!["seat-b".to_string()]
    }

    #[test]
    fn approved_window_delivers_owner_fyi_without_owner_authority() {
        let s = settings();
        let law = Law::of(&s);
        let mut msg = row(json!({"from":law.owners[0], "origin":"approved-window", "text":"[FYI] the build is green"}));
        assert!(law.owner_message(&msg));
        assert!(law.needs_act(&msg, &names()));
        assert!(!owner_rail(&msg, &s));
        msg.insert("foreign".into(), json!(false));
        assert!(!owner_message(&msg, &s));
        msg.insert("foreign".into(), Value::Null);
        msg.insert("from".into(), json!(format!("{}-peer", law.owners[0])));
        assert!(!owner_message(&msg, &s));
        assert!(!law.needs_act(&msg, &names()));
        // What he said by phone, the same: delivered, and no authority.
        let spoken = row(json!({"from":law.owners[0], "origin":PHONE_ORIGIN, "text":"[FYI] the build is green"}));
        assert!(law.owner_message(&spoken) && law.needs_act(&spoken, &names()) && by_phone(&spoken, &s));
        assert!(!owner_rail(&spoken, &s) && !crate::owneraway::is_owner_rail(PHONE_ORIGIN, crate::owneraway::PROMPT_DOOR_PREFIX));
    }

    #[test]
    fn an_ask_leads_with_a_question_and_a_typed_fyi_does_not() {
        let s = settings();
        let ask = row(json!({"from": "seat-a", "text": "can you land this?"}));
        assert!(needs_act(&s, &ask, &names()));
        let fyi = row(json!({"from": "seat-a", "text": "@seat-b [FYI] the build is green"}));
        assert!(
            !needs_act(&s, &fyi, &names()),
            "a typed [FYI] with no ask word is not an ACT"
        );
        let urgent_fyi =
            row(json!({"from": "seat-a", "text": "@seat-b [FYI] the deadline moved up"}));
        assert!(
            needs_act(&s, &urgent_fyi, &names()),
            "a deadline outranks the poster's own FYI"
        );
        let unreadable = row(json!({"from": "", "text": "hi"}));
        assert!(
            needs_act(&s, &unreadable, &names()),
            "no sender is unclassifiable: ACT"
        );
    }

    #[test]
    fn a_sealed_ask_rings_only_the_seat_it_is_of() {
        let s = settings();
        let ask = row(json!({
            "from": "seat-a",
            "text": "<ask of=\"seat:b\" wants=\"verdict:tip:abc\">go</ask>",
            "tagged": [{"tag": "ask", "attrs": {"of": "seat:b", "wants": "verdict:tip:abc"}}],
        }));
        assert_eq!(
            sealed_form(&s, &ask, &names()),
            Some(LEAVE),
            "seat:b is token b, not seat-b"
        );
        assert!(!needs_act(&s, &ask, &names()));
        let of_b = vec!["b".to_string()];
        assert_eq!(
            sealed_form(&s, &ask, &of_b),
            Some(RING),
            "the seat named b is the one the ask is of"
        );
        assert!(needs_act(&s, &ask, &of_b));
        let other = vec!["seat-c".to_string()];
        assert_eq!(
            sealed_form(&s, &ask, &other),
            Some(LEAVE),
            "a DM-less ask of another seat is left for it"
        );
        assert!(!needs_act(&s, &ask, &other));
        let fact = row(json!({
            "from": "seat-a",
            "text": "@seat-b <fact kind=\"landed\" about=\"tip:abc\"/>",
            "tagged": [{"tag": "fact", "attrs": {"kind": "landed", "about": "tip:abc"}}],
        }));
        assert_eq!(
            sealed_form(&s, &fact, &names()),
            Some(FILE),
            "a fact is filed for the seat it addresses"
        );
        assert!(!needs_act(&s, &fact, &names()));
    }

    #[test]
    fn a_mention_is_a_whole_name() {
        assert!(mentions("@seat-b go", "seat-b"));
        assert!(
            !mentions("@seat-b2 go", "seat-b"),
            "a longer name is another seat"
        );
        assert!(!mentions("@seat-b-extra go", "seat-b"));
        assert!(
            mentions("tell @seat-b. now", "seat-b"),
            "a full stop ends a sentence, not a name"
        );
        assert!(
            !mentions("tell @seat-b.keeper now", "seat-b"),
            "a dotted child is another name"
        );
        assert!(
            mentions("@seat-b/child go", "seat-b"),
            "a child address is the canonical parent's"
        );
    }

    #[test]
    fn needs_act_scopes_mixed_act_fyi_per_addressee() {
        let s = settings();
        for text in [
            "@seat-orca [ACT] @seat-meta @seat-claude [FYI] ready for READ FIRST",
            "[ACT] @seat-orca [FYI] @seat-meta @seat-claude ready for READ FIRST",
            "@seat-meta @seat-claude [FYI] @seat-orca [ACT] reversed postfix",
            "[FYI] @seat-meta @seat-claude [ACT] @seat-orca reversed prefix",
        ] {
            let msg = row(json!({"from": "peer-a", "text": text}));
            assert!(needs_act(&s, &msg, &["seat-orca".into()]), "ACT addressee must need act: {text}");
            assert!(!needs_act(&s, &msg, &["seat-meta".into()]), "FYI addressee must not need act: {text}");
            assert!(!needs_act(&s, &msg, &["seat-claude".into()]), "FYI addressee must not need act: {text}");
        }
        let adjacent = row(json!({"from": "peer-a", "text": "@seat-orca [FYI] [ACT] still an act"}));
        assert!(needs_act(&s, &adjacent, &["seat-orca".into()]), "adjacent [FYI] [ACT] keeps ACT");
    }
}
