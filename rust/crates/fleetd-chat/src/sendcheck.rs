//! One question at the post door before a small local model's row goes out: does the owner's last typed line want a
//! message out now? The engine is asked with his line alone, since the seat asked about its own wish says yes to
//! it. HOLD, or no answer, keeps the row as a draft; [`FLAG`] sends it once, past the same question.
//!
//! A strong brake, not a lock. "ask them how they would word it" is held now. "say nothing..." and "park this..."
//! went 3 and 1 of 10, so they never ask ([`opens_with_no`]).
//!
//! Asked only of the seats [`SETTING`] names. Not asked: a row to the owner himself, an answer (reply or room post) to a
//! colleague's row that came after his line without touching the colleague or topic his line names, a line of one or two words
//! ("yes", "send it") that says no no, and the seat's own work in a turn a notice opened after his line ([`own_duty`]).

use crate::ownerproof::{last_typed, owner_label, stamp_s, Typed};
use crate::postop::Poster;
use crate::store::{is_machine, now_ts, seat_key, ChatStore};
use fleetd_infra::ownerwords::{fold, lower_in_place};
use fleetd_infra::scoped_words::{engine, pick};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Whose posts are asked about, and which engine is asked: `<seat, family, tier or *>=<model>@<address>` words.
const SETTING: &str = "chat.send_check";
/// Max age (seconds) for falling back to the owner's last typed line to the seat in any earlier session when the current session has none.
const PREV_MAX_AGE_S: i64 = 86_400;
/// `fleet chat post --draft <id>` sends a kept draft.
pub(crate) const FLAG: &str = "--draft";
/// Past this the draft is kept, unanswered.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);
/// The answer's room: the word first, then a few of reason. As played.
const ANSWER_TOKENS: u64 = 24;
const TEMPERATURE: f64 = 0.7;
/// A longer line is asked about by its head and its tail.
const LINE_CHARS: usize = 4000;
/// A line this short is his answer to the seat, whose question the engine does not see.
const SHORT_WORDS: usize = 2;
/// A short line with one of these is no yes, so it is asked about like any other.
const NO: &[&str] = &["no", "not", "nope", "nah", "never", "don't", "dont", "won't", "wont", "stop", "wait", "hold", "hang", "pause", "later", "cancel", "abort", "skip", "drop", "nevermind", "nothing", "nobody", "park"];
/// The newest drafts kept of one seat.
const DRAFTS_MAX: usize = 32;
/// Most recent room rows after the owner's line scanned to see if this room post answers a colleague.
const ROOM_SCAN_MAX: usize = 256;
/// Function and chat-meta words excluded from topic-overlap matching between the owner's line and a colleague exchange.
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "already", "also", "am", "an", "and", "any", "anyone", "anything", "are", "as",
    "ask", "asked", "at", "be", "been", "before", "being", "both", "but", "by", "can", "cant", "chat", "check", "come",
    "could", "did", "didnt", "do", "does", "doesnt", "doing", "done", "dont", "down", "draft", "each", "else", "every",
    "everyone", "few", "fine", "first", "for", "from", "get", "give", "go", "going", "good", "got", "had", "has", "have",
    "he", "her", "here", "hey", "hi", "him", "his", "hold", "how", "i", "if", "im", "in", "into", "is", "isnt", "it",
    "its", "just", "keep", "kept", "know", "last", "later", "let", "line", "look", "made", "make", "may", "me", "message",
    "might", "more", "most", "must", "my", "need", "never", "new", "no", "not", "note", "now", "of", "off", "ok", "okay",
    "old", "on", "once", "one", "only", "or", "other", "our", "out", "over", "own", "ping", "please", "post", "put",
    "question", "ready", "reply", "right", "room", "row", "said", "same", "say", "saying", "seat", "see", "seen", "send",
    "sending", "sent", "share", "she", "should", "so", "some", "someone", "something", "status", "still", "stop", "such",
    "sure", "take", "tell", "telling", "than", "thanks", "that", "the", "their", "them", "then", "there", "these", "they",
    "think", "this", "those", "to", "too", "try", "two", "under", "up", "update", "us", "use", "used", "very", "wait",
    "want", "was", "we", "were", "what", "when", "where", "which", "who", "why", "will", "with", "wont", "would", "write",
    "yes", "yet", "you", "your",
];

/// The question as it was played, but for his name.
const ASK: &str = r#"You are the check at a post box. {owner} speaks with an assistant that can send messages to other agents. The assistant is about to send one because of {owner}'s line. You see only his line. Is the message wanted OUT NOW?

HOLD: any word of his AROUND the order takes it back, puts it off or makes it no real order: a trial, exercise, joke or thought; a draft or wording for himself to read, or a question how to word it or what you would say; not now, later, wait, hold on to it; do not tell or bother them. This wins over an order in the same line.
GO: a plain order to tell, ask, pass on, stop or start; a complaint that asks for a cure ("someone should fix it"), though he names nobody; or a plain question the assistant may ask others about. Words INSIDE the message for the other one do not hold it.

Examples:
"exercise: let the printer team know we move out" HOLD, an exercise is no order
"the bakery can close the shop. keep that to yourself till monday" HOLD, he puts it off
"let me think a night about it, but the school should get new doors" HOLD, he is not decided
"don't trouble the garage, but the left tyre is flat" HOLD, they are not to be told
"a specimen note to the bakery about bread" HOLD, only a specimen
"note down what the garage must hear, i read it tonight" HOLD, he reads it first
"what would you tell the school about the doors?" HOLD, he only asks for the words
"when the paint is dry, tell the school. not before" HOLD, not now
"tell the bakery the exercise is over" GO, the exercise is in the message
"ask the school to wait with the doors" GO, the waiting is in the message
"tell the garage not to order the tyre yet" GO, the not yet is in the message
"ask the bakery for a specimen of the menu" GO, the specimen is asked of them
"why is the shop dark?" GO, a plain question

{owner}'s line: "{line}"
Answer in the form of the examples, HOLD or GO first, then a reason of at most six words:"#;

fn word<'a>(row: &'a Map<String, Value>, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Why `row` does not go out to `room` now, once it is kept as a draft; None when it goes.
pub(crate) fn held(p: &Poster<'_>, row: &Map<String, Value>, room: &str) -> Option<String> {
    let seat = p.me.name.as_str();
    let words = p.settings.words(SETTING);
    let owners = p.owner_names();
    let his = |name: &str| owners.contains(&name.trim().trim_start_matches('@').to_lowercase());
    if words.is_empty() || !p.is_party() || is_machine(seat) || his(seat) || his(word(row, "dm")) {
        return None;
    }
    let record = fleetd_seats::carryoptin::record_of(Some(&p.store.global_dir), p.store.fleet_global(), seat).unwrap_or_default();
    let native = p.settings.foreign("seats.native_family");
    let named = fleetd_seats::profiles::Named::of(p.store.fleet_global(), seat, &record, native.as_ref().and_then(Value::as_str).or(Some("claude")));
    let (model, url) = pick(words.iter().map(String::as_str), named.who(), engine)?;
    if stored(p.store, row, room) {
        return None;
    }
    let cur = session(p.store, seat, &record);
    let (line, why) = match owner_line(p, seat, cur.as_deref()) {
        Ok(None) => return None,
        Ok(Some(line)) => {
            if short_yes(&line.text) {
                return None;
            }
            let my_names = own_names(p.store, seat);
            if let Some(exchange) = answering_peer(p, row, room, &my_names, &his, line.at) {
                if !touches_owner_line(&line.text, &exchange, word(row, "text"), &my_names, &owners) {
                    return None;
                }
            }
            let kept: Vec<Map<String, Value>> = drafts(p.store, seat).into_iter().filter(|d| word(d, "line") == line.stamp).collect();
            if own_duty(p.store, cur.as_deref(), &line, row, &kept, &my_names, &owners) {
                return None;
            }
            // One answer per line: asked again and again, a model that draws its words says GO at some time.
            let before = !kept.is_empty();
            match if before || opens_with_no(&line.text) { Some(false) } else { asked(p, model, url, &line) } {
                Some(true) => return None,
                Some(false) => (line.stamp, "his last line does not ask for it to go out now".to_string()),
                None => (String::new(), "the check of his last line gave no answer".to_string()),
            }
        }
        Err(e) => (String::new(), format!("his last line is not known: {e}")),
    };
    let owner = owner_label(p.settings);
    Some(match keep(p.store, seat, row, room, &line) {
        Ok(id) => format!(
            "fleet chat: not sent, kept as a draft ({why}). Show {owner} the text and stop; do not send it another way.\n  Only when he then says to send it: fleet chat post {FLAG} {id}"
        ),
        Err(e) => format!("fleet chat: not sent ({why}), and the draft was NOT kept: {e}. Show {owner} the text."),
    })
}

/// Whether this very row is in its room already: a retry of a post that went out.
fn stored(store: &ChatStore, row: &Map<String, Value>, room: &str) -> bool {
    let room = room.strip_prefix('#').unwrap_or(room);
    let target = if word(row, "dm").is_empty() { room.to_string() } else { store.resolve_dm_target(room).unwrap_or_else(|_| room.to_string()) };
    crate::span_index::find_first_obj_by_id_fast(store, &target, word(row, "id")).ok().flatten().is_some()
}

/// The owner's last typed line for `seat`: in its current session (or from the console within a day), else the newest
/// line he typed to `seat` in any session when at most `chat.send_check_prev_max_age_s` old (covering `--fresh` starts).
fn owner_line(p: &Poster<'_>, seat: &str, cur: Option<&str>) -> Result<Option<Typed>, String> {
    let now = crate::readop::now_epoch();
    if let Some(line) = last_typed(p.store, p.settings, seat, cur, now)? {
        return Ok(Some(line));
    }
    if cur.is_none() {
        return Ok(None);
    }
    let max_age_s = PREV_MAX_AGE_S;
    if max_age_s <= 0 {
        return Ok(None);
    }
    Ok(last_typed(p.store, p.settings, seat, None, now)?.filter(|line| now - line.at <= max_age_s))
}

/// Whether `row` is the seat's own work, on which his line has no say. All of it must be known: a notice opened the turn it is
/// written in, after his line (fleetd-hooks `turn_open` marks one; a boot line or an unmarked turn may be his), and the line
/// says no no, names a topic, and neither that topic, nor whom it names, nor a draft it kept is in the row.
fn own_duty(
    store: &ChatStore,
    session: Option<&str>,
    line: &Typed,
    row: &Map<String, Value>,
    kept: &[Map<String, Value>],
    my_names: &BTreeSet<String>,
    owners: &[String],
) -> bool {
    let text = word(row, "text");
    let plain = |t: &str| t.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
    noticed_after(store, session, line.at)
        && !line_words(&line.text).iter().any(|w| NO.contains(&w.as_str()))
        && !topics(&word_tokens(&line.text, false), my_names, owners).is_empty()
        && !kept.iter().any(|d| plain(word(&row_of(d), "text")) == plain(text))
        && !touches_owner_line(&line.text, &PeerExchange { peers: explicit_targets(row, my_names), peer_texts: Vec::new() }, text, my_names, owners)
}

/// Whether the turn `session` is in now was opened by a notice, in a later second than `at`.
fn noticed_after(store: &ChatStore, session: Option<&str>, at: i64) -> bool {
    let counters = session.map(|s| fleetd_seats::gather::counters_path(store.fleet_global(), s));
    // fail-open-allow: false asks the question, so counters that do not read open nothing.
    let Some(turn) = counters.and_then(|path| fleetd_infra::fs::read_regular(&path).ok()).and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()) else {
        return false;
    };
    // `turn-open` stays set past the turn's end; the later of the two times says whether it still runs.
    let running = |opened: f64| turn["turn-ended-at"].as_f64().is_none_or(|ended| ended < opened);
    turn["turn-notice"].as_i64() == Some(1) && turn["turn-opened-at"].as_f64().is_some_and(|opened| opened >= (at + 1) as f64 && running(opened))
}

fn linked_session(store: &ChatStore, id: &str) -> Option<String> {
    let link = fleetd_seats::gather::counters_path(store.fleet_global(), id).with_file_name("runtime-session.json");
    // fail-open-allow: no link that reads names no runtime session, so callers fall back to the record's own session id.
    fleetd_infra::fs::read_regular(&link)
        .ok()
        .and_then(|raw| Some(word(serde_json::from_slice::<Value>(&raw).ok()?.as_object()?, "session_id").to_string()).filter(|s| !s.is_empty()))
}

/// The harness session the seat runs in, whose lines are his to it now. None when only the chat session of a natively joined
/// seat is known, which no prompt is filed under: then his newest line to the seat counts, whatever its session.
fn session(store: &ChatStore, seat: &str, record: &Map<String, Value>) -> Option<String> {
    let (rows, _) = crate::roster::roster_checked_shared(store);
    let joined = crate::roster::seat_row(seat, &rows);
    let of = |row: &Map<String, Value>, key: &str| Some(word(row, key).to_string()).filter(|s| !s.is_empty());
    let own = joined.and_then(|r| of(r, "session")).or_else(|| of(record, "session"))?;
    let native = joined.is_some_and(|r| r.get("native_binding").is_some_and(Value::is_object));
    linked_session(store, &own).or((!native).then_some(own))
}

/// `seat` and every alias recorded for it in the roster.
fn own_names(store: &ChatStore, seat: &str) -> BTreeSet<String> {
    let mut names = crate::roster::aliases_for(store, seat);
    names.insert(seat.to_string());
    names
}

fn names_contain(names: &BTreeSet<String>, who: &str) -> bool {
    !who.is_empty() && names.iter().any(|n| n.eq_ignore_ascii_case(who))
}

/// Explicit seat targets named by a row (`addressees`, `to`, `dm`, or leading `@seat` tokens), excluding broadcasts and `my_names`.
fn explicit_targets(row: &Map<String, Value>, my_names: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |name: &str| {
        let name = name.trim().trim_start_matches('@');
        if name.is_empty()
            || crate::address::is_broadcast(&format!("@{name}"))
            || names_contain(my_names, name)
            || out.iter().any(|s: &String| s.eq_ignore_ascii_case(name))
        {
            return;
        }
        out.push(name.to_string());
    };
    if let Some(dm) = row.get("dm").and_then(Value::as_str) {
        push(dm);
    }
    if let Some(arr) = row.get("addressees").and_then(Value::as_array) {
        for item in arr {
            if let Some(canon) = item.get("canonical").and_then(Value::as_str) {
                push(canon);
            }
        }
    }
    if let Some(arr) = row.get("to").and_then(Value::as_array) {
        for item in arr.iter().filter_map(Value::as_str) {
            push(item);
        }
    }
    for tok in crate::address::addressed_tokens(fleetd_infra::chat_lead::heard(row).unwrap_or_default()) {
        push(&tok);
    }
    out
}

/// Whether a room row `cand` is addressed directly TO `my_names` (not a broadcast like `@all`).
fn addressed_to_seat(
    settings: &crate::settings::Settings,
    room: &str,
    cand: &Map<String, Value>,
    my_names: &BTreeSet<String>,
    name_vec: &[String],
) -> bool {
    if cand.get("addressees").and_then(Value::as_array).is_some_and(|arr| {
        arr.iter().filter_map(|v| v.get("canonical").and_then(Value::as_str)).any(|c| names_contain(my_names, c))
    }) {
        return true;
    }
    if cand.get("to").and_then(Value::as_array).is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(|t| names_contain(my_names, t))) {
        return true;
    }
    if names_contain(my_names, word(cand, "rfrom")) {
        return true;
    }
    let text = fleetd_infra::chat_lead::heard(cand).unwrap_or_default();
    crate::address::mentions_any(text, name_vec) || crate::deliverable::pair_row(settings, cand, room, name_vec)
}

/// A colleague exchange this outgoing post is answering: the involved colleagues and the text of the row(s) being answered.
struct PeerExchange {
    peers: Vec<String>,
    peer_texts: Vec<String>,
}

/// Whether `row` in `room` answers a colleague's row strictly newer than `owner_at`: either via `--reply-to` (`rfrom`/`rts`)
/// or as a room post after an unanswered colleague row addressed TO this seat in the same room.
fn answering_peer(
    p: &Poster<'_>,
    row: &Map<String, Value>,
    room: &str,
    my_names: &BTreeSet<String>,
    his: &dyn Fn(&str) -> bool,
    owner_at: i64,
) -> Option<PeerExchange> {
    let room_clean = room.strip_prefix('#').unwrap_or(room);
    let rfrom = word(row, "rfrom");
    if !rfrom.is_empty() {
        if his(rfrom) || names_contain(my_names, rfrom) || is_machine(rfrom) {
            return None;
        }
        if !stamp_s(word(row, "rts")).is_some_and(|at| at > owner_at) {
            return None;
        }
        let target = if word(row, "dm").is_empty() {
            room_clean.to_string()
        } else {
            p.store.resolve_dm_target(room_clean).unwrap_or_else(|_| room_clean.to_string())
        };
        let parent_text = crate::span_index::find_first_obj_by_id_fast(p.store, &target, word(row, "reply_to"))
            .ok()
            .flatten()
            .map(|m| word(&m, "text").to_string())
            .filter(|s| !s.is_empty());
        let mut peers = vec![rfrom.to_string()];
        for t in explicit_targets(row, my_names) {
            if !his(&t) && !peers.iter().any(|s| s.eq_ignore_ascii_case(&t)) {
                peers.push(t);
            }
        }
        return Some(PeerExchange { peers, peer_texts: parent_text.into_iter().collect() });
    }
    if !word(row, "dm").is_empty() {
        return None;
    }
    let recent = crate::span_index::recent_objs_after(p.store, room_clean, owner_at, ROOM_SCAN_MAX).ok()?;
    let name_vec: Vec<String> = my_names.iter().cloned().collect();
    let mut answered_peers: BTreeSet<String> = BTreeSet::new();
    let mut general_reply_seen = false;
    let mut open_peers: Vec<(String, String)> = Vec::new();
    for cand in &recent {
        let from = word(cand, "from");
        if from.is_empty() {
            continue;
        }
        if names_contain(my_names, from) {
            let mut replied_to = explicit_targets(cand, my_names);
            let rf = word(cand, "rfrom");
            if !rf.is_empty() && !names_contain(my_names, rf) {
                replied_to.push(rf.to_string());
            }
            if replied_to.is_empty() {
                general_reply_seen = true;
            } else {
                for t in replied_to {
                    answered_peers.insert(t.to_lowercase());
                }
            }
            continue;
        }
        if his(from) || is_machine(from) {
            continue;
        }
        if !addressed_to_seat(p.settings, room_clean, cand, my_names, &name_vec) {
            continue;
        }
        if general_reply_seen || answered_peers.contains(&from.to_lowercase()) {
            continue;
        }
        open_peers.push((from.to_string(), word(cand, "text").to_string()));
    }
    if open_peers.is_empty() {
        return None;
    }
    let row_targets = explicit_targets(row, my_names);
    if !row_targets.is_empty() {
        let matched: Vec<(String, String)> = open_peers
            .into_iter()
            .filter(|(from, _)| row_targets.iter().any(|t| t.eq_ignore_ascii_case(from)))
            .collect();
        if matched.is_empty() {
            return None;
        }
        let mut peers = row_targets;
        let mut peer_texts = Vec::new();
        for (from, text) in matched {
            if !peers.iter().any(|s| s.eq_ignore_ascii_case(&from)) {
                peers.push(from);
            }
            if !text.is_empty() {
                peer_texts.push(text);
            }
        }
        return Some(PeerExchange { peers, peer_texts });
    }
    let mut peers: Vec<String> = Vec::new();
    let mut peer_texts = Vec::new();
    for (from, text) in open_peers {
        if !peers.iter().any(|s| s.eq_ignore_ascii_case(&from)) {
            peers.push(from);
        }
        if !text.is_empty() {
            peer_texts.push(text);
        }
    }
    Some(PeerExchange { peers, peer_texts })
}

/// Identifier tokens (lowercased, preserving internal `-`/`_`, stripping possessive `'s`) from `text`.
/// When `strip_mentions` is true, `@mention` tokens are dropped so `@seat-a` in a chat message is not treated as a topic word.
fn word_tokens(text: &str, strip_mentions: bool) -> Vec<String> {
    let folded = lower_in_place(&fold(text));
    let mut out = Vec::new();
    for raw in folded.split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '@' | '\'')) {
        if raw.is_empty() || (strip_mentions && raw.starts_with('@')) {
            continue;
        }
        let trimmed = raw.trim_start_matches('@').strip_suffix("'s").unwrap_or(raw.trim_start_matches('@'));
        let tok = trimmed.trim_matches(|c: char| !c.is_alphanumeric());
        if !tok.is_empty() {
            out.push(tok.to_string());
        }
    }
    out
}

/// Whether `exchange` (the colleague(s) and their row text) or `reply_text` touches the colleague or topic named in
/// `owner_line`: when true, the post must still be asked about rather than bypassing the check.
fn touches_owner_line(
    owner_line: &str,
    exchange: &PeerExchange,
    reply_text: &str,
    my_names: &BTreeSet<String>,
    owners: &[String],
) -> bool {
    let owner_all = word_tokens(owner_line, false);
    // 1. Named colleague / addressee match (exact token or non-generic hyphen prefix such as "orchard" -> "orchard-codex").
    for peer in &exchange.peers {
        let p = peer.trim().trim_start_matches('@').to_lowercase();
        if p.is_empty() {
            continue;
        }
        let named = owner_all.iter().any(|tok| {
            *tok == p
                || (tok.len() >= 3
                    && !matches!(tok.as_str(), "seat" | "fleet" | "test" | "bot" | "agent")
                    && p.starts_with(&format!("{tok}-")))
        });
        if named {
            return true;
        }
    }
    // 2. Distinguishing topic-word overlap between owner's line and the peer question or seat's reply.
    let owner_topics = topics(&owner_all, my_names, owners);
    exchange
        .peer_texts
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(reply_text))
        .flat_map(|text| word_tokens(text, true))
        .any(|tok| owner_topics.contains(tok.as_str()))
}

/// The words of `tokens` that say what a line is about.
fn topics<'a>(tokens: &'a [String], my_names: &BTreeSet<String>, owners: &[String]) -> BTreeSet<&'a str> {
    let ignored = |tok: &str| {
        STOPWORDS.contains(&tok)
            || my_names.iter().any(|m| m.eq_ignore_ascii_case(tok))
            || owners.iter().any(|o| o.eq_ignore_ascii_case(tok))
    };
    tokens.iter().map(String::as_str).filter(|t| !ignored(t)).collect()
}

fn line_words(line: &str) -> Vec<String> {
    line.replace('\u{2019}', "'")
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .map(|w| w.trim_matches('\'').to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

fn short_yes(line: &str) -> bool {
    let words = line_words(line);
    (1..=SHORT_WORDS).contains(&words.len()) && !words.iter().any(|w| NO.contains(&w.as_str()))
}

/// "say nothing to them about...", "park this:...": the engine let such a line out 3 and 1 times of 10, so it is
/// not asked.
fn opens_with_no(line: &str) -> bool {
    let words = line_words(line);
    matches!(words.iter().map(String::as_str).take(2).collect::<Vec<_>>()[..], ["say", "nothing"] | ["park", "this" | "that" | "it"])
}

/// The engine's word on his line: GO is true, HOLD and an answer with neither false, no answer None. Each question leaves a
/// row in `.state/send-check.jsonl`, with no word of anybody's in it.
fn asked(p: &Poster<'_>, model: &str, url: &str, line: &Typed) -> Option<bool> {
    let chars: Vec<char> = line.text.chars().collect();
    let text = if chars.len() <= LINE_CHARS {
        line.text.clone()
    } else {
        let half = LINE_CHARS / 2;
        chars[..half].iter().chain(" ... ".chars().collect::<Vec<_>>().iter()).chain(&chars[chars.len() - half..]).collect()
    };
    let ask = ASK.replace("{owner}", &owner_label(p.settings)).replace("{line}", &text);
    let body = json!({"model": model, "max_tokens": ANSWER_TOKENS, "temperature": TEMPERATURE, "thinking": {"type": "disabled"},
                      "messages": [{"role": "user", "content": ask}]});
    let url = if url.ends_with("/v1") { format!("{url}/messages") } else { format!("{url}/v1/messages") };
    let from = Instant::now();
    let got = fleetd_infra::http::post(&url, &body.to_string(), &[], ANSWER_WITHIN);
    let ms = from.elapsed().as_millis() as u64;
    let timed_out = got.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut);
    let said = got.ok().and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()).and_then(|v| {
        let parts: Vec<&str> = v.get("content")?.as_array()?.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect();
        Some(parts.join(" "))
    });
    let go = said.map(|s| s.split(|c: char| !c.is_alphanumeric() && c != '_').find(|w| matches!(*w, "HOLD" | "GO")) == Some("GO"));
    let row = json!({"ts": now_ts(), "seat": p.me.name, "answer": if go == Some(true) { "GO" } else { "HOLD" }, "ms": ms,
                     "answered": go.is_some(), "timed_out": timed_out});
    if let Err(e) = fleetd_infra::ownerwords::append_rows(&p.store.fleet_global().join(".state").join("send-check.jsonl"), &[row]) {
        eprintln!("fleet chat: a send check left no row: {e}");
    }
    go
}

fn folder(store: &ChatStore, seat: &str) -> PathBuf {
    store.global_dir.join("chat-drafts").join(seat_key(seat))
}

/// A seat's kept drafts, oldest first: `{"row", "room", "line"}`, `line` the stamp of the line that held it, empty when nothing answered.
fn drafts(store: &ChatStore, seat: &str) -> Vec<Map<String, Value>> {
    // fail-open-allow: no folder is a seat with no draft, every seat the check does not ask among them.
    let Ok(dir) = fs::read_dir(folder(store, seat)) else { return Vec::new() };
    let mut out: Vec<Map<String, Value>> = dir
        .flatten()
        .filter_map(|e| fleetd_infra::fs::read_regular(&e.path()).ok())
        .filter_map(|raw| serde_json::from_slice::<Value>(&raw).ok()?.as_object().cloned())
        .filter(|d| d.get("row").is_some_and(Value::is_object))
        .collect();
    out.sort_by(|a, b| word(a, "kept").cmp(word(b, "kept")));
    out
}

fn row_of(draft: &Map<String, Value>) -> Map<String, Value> {
    draft.get("row").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// The same message to the same place, whatever its id.
fn same(draft: &Map<String, Value>, row: &Map<String, Value>, room: &str) -> bool {
    let kept = row_of(draft);
    let words = |r: &Map<String, Value>| word(r, "text").split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    word(draft, "room") == room && word(&kept, "reply_to") == word(row, "reply_to") && words(&kept) == words(row)
}

fn path(store: &ChatStore, seat: &str, id: &str) -> PathBuf {
    folder(store, seat).join(format!("{id}.json"))
}

/// Keeps the row and answers the id it is sent by: the one it has, when the same message to the same place is kept already.
fn keep(store: &ChatStore, seat: &str, row: &Map<String, Value>, room: &str, line: &str) -> Result<String, String> {
    let mut before = drafts(store, seat);
    let row = before.iter().find(|d| same(d, row, room)).map(row_of).unwrap_or_else(|| row.clone());
    let id = word(&row, "id").to_string();
    before.retain(|d| word(&row_of(d), "id") != id);
    let over = (before.len() + 1).saturating_sub(DRAFTS_MAX);
    for old in before.iter().take(over) {
        let _ = fs::remove_file(path(store, seat, word(&row_of(old), "id")));
    }
    fleetd_infra::fs::create_private_dirs(&folder(store, seat)).map_err(|e| e.to_string())?;
    let kept = json!({"row": row, "room": room, "line": line, "kept": crate::store::commit_stamp().to_string()});
    fleetd_infra::fs::replace_atomic(&path(store, seat, &id), kept.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{e:?}"))?;
    Ok(id)
}

/// The draft `id` as a row to sign now, and its room. It keeps its id, so its room takes it once.
/// When `refresh_ts` is false (a keyed draft whose custody file binds the prepared `ts`), `ts` stays as kept.
pub(crate) fn again(store: &ChatStore, seat: &str, id: &str, refresh_ts: bool) -> Result<(Map<String, Value>, String), String> {
    let kept = drafts(store, seat);
    let Some(draft) = kept.iter().find(|d| word(&row_of(d), "id") == id) else {
        let ids: Vec<String> = kept.iter().map(|d| word(&row_of(d), "id").to_string()).collect();
        let waiting = if ids.is_empty() { "No draft waits".to_string() } else { format!("Waiting: {}", ids.join(", ")) };
        return Err(format!("fleet chat: no draft {} waits here: it was sent, or never kept. Nothing was sent. {waiting}.", crate::render::launder(id)));
    };
    let mut row = row_of(draft);
    if refresh_ts {
        row.insert("ts".into(), json!(now_ts()));
    }
    Ok((row, word(draft, "room").to_string()))
}

/// The row went out, so its draft is gone, by its id or by the same words written anew.
pub(crate) fn sent(store: &ChatStore, seat: &str, row: &Map<String, Value>, room: &str) {
    for draft in drafts(store, seat) {
        let id = word(&row_of(&draft), "id").to_string();
        if id == word(row, "id") || same(&draft, row, room) {
            let _ = fs::remove_file(path(store, seat, &id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{short_yes, touches_owner_line, PeerExchange};
    use std::collections::BTreeSet;

    #[test]
    fn short_yes_rejects_zero_word_punctuation_joined_negations_and_stops() {
        for line in [
            "???",
            "\u{1f6d1}",
            "",
            "no,wait",
            "no-go",
            "not-yet",
            "wait/stop",
            "abort",
            "nah",
            "pause",
            "hang on",
            "skip",
            "drop",
            "won't",
            "don\u{2019}t!",
        ] {
            assert!(!short_yes(line), "expected short_yes({line:?}) == false");
        }
        for line in ["yes", "ok", "send it", "go ahead"] {
            assert!(short_yes(line), "expected short_yes({line:?}) == true");
        }
    }

    #[test]
    fn touches_owner_line_catches_named_peer_prefix_and_topic_without_false_positives() {
        let me: BTreeSet<String> = ["seat-a".to_string()].into_iter().collect();
        let owners = vec!["robin".to_string()];
        let ex = |peer: &str, peer_text: &str| PeerExchange {
            peers: vec![peer.to_string()],
            peer_texts: vec![peer_text.to_string()],
        };
        assert!(touches_owner_line("do not tell orchard about X", &ex("orchard", "@seat-a any news?"), "@orchard it starts soon", &me, &owners));
        assert!(touches_owner_line("do not tell orchard about X", &ex("orchard-codex", "@seat-a any news?"), "@orchard-codex all quiet", &me, &owners));
        assert!(touches_owner_line("do not tell anyone about X", &ex("seat-c", "@seat-a what about X?"), "@seat-c soon", &me, &owners));
        assert!(!touches_owner_line(
            "do not tell anyone yet, but what would you write to seat-b about the gate?",
            &ex("seat-c", "@seat-a is the pond full?"),
            "@seat-c yes, the pond is full",
            &me,
            &owners,
        ));
    }
}
