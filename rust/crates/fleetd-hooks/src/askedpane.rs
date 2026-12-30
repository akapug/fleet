//! A question a seat put to the owner in the last text of its turn, where he reads it in the pane, and what he said
//! on it before (fleetd_chat::askedbefore::turn_notes), plus a non-blocking hint when the closing text repeats an
//! already-open owner card (settle::ownerask::oa_cards). A Stop's own answer carries no note and nothing here holds
//! a turn: the lookup runs once that answer has left, its notes wait in the session's state, and the seat's next
//! answer that carries notes gives each once.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fleetd_chat::askedbefore::{nearest_texts, turn_notes, Asker};
use fleetd_chat::needs_act::owner_names;
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_infra::ownerwords::STOP;
use serde_json::{json, Map, Value};

use crate::effects::ValidatedEffect;
use crate::settle::{atomic_write_no_sync, ownerask::oa_cards, record::Env, session_dir, Settlement};

const OWED: &str = "asked-before-owed.json";
const MAX_OPEN_CARD_HINTS: usize = 2;
const MIN_CARD_ID_LEN: usize = 6;
const SIMILAR_SCORE_RATIO: f64 = 0.75;

const REMINDER_CUES: &[&str] = &[
    "on you",
    "on your page",
    "your page",
    "need your",
    "needs your",
    "waiting on you",
    "waiting for you",
    "for you to",
    "reminder:",
    "still open",
    "still needs",
    "card ",
];

/// Calendar words and generic prompt/card glue excluded from distinctive card-topic coverage so two unrelated cards
/// sharing only a deadline month or generic verb (e.g. "renew ... before January") never cross-match.
const GENERIC_TOPIC_WORDS: &[&str] = &[
    "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december",
    "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec",
    "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
    "mon", "tue", "wed", "thu", "fri", "sat", "sun",
    "before", "after", "still", "please", "need", "needs", "wait", "waiting", "open", "card", "cards",
    "owner", "page", "ask", "asked", "asking", "leave", "there", "small", "old", "new", "put", "our", "your",
    "reminder", "remind", "today", "tomorrow", "tonight", "week", "month", "day", "days",
];

struct OpenCard {
    id: String,
    label: String,
    searchable: String,
}

fn steer(key: &str) -> String {
    format!("asked-before.{key}")
}

fn session(payload: &Map<String, Value>) -> Option<&str> {
    let helper = payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty());
    payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty() && !helper)
}

fn has_word_ci(low: &str, needle_low: &str) -> bool {
    if needle_low.is_empty() {
        return false;
    }
    if needle_low.contains(' ') {
        return low.contains(needle_low);
    }
    low.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| tok == needle_low)
}

fn stem_topic(word: &str) -> &str {
    let cut = if word.len() > 4 {
        ["ing", "ed", "es", "s"].iter().find_map(|end| word.strip_suffix(end)).unwrap_or(word)
    } else {
        word
    };
    if cut.len() > 4 { cut.strip_suffix('e').unwrap_or(cut) } else { cut }
}

fn topic_tokens(low: &str, owners_low: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for tok in low.split(|c: char| !c.is_ascii_alphanumeric()) {
        if tok.len() <= 2 || tok.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if STOP.contains(&tok) || GENERIC_TOPIC_WORDS.contains(&tok) || owners_low.iter().any(|o| o == tok) {
            continue;
        }
        out.push(stem_topic(tok).to_string());
    }
    out
}

fn topic_matches_card(query_low: &str, card_searchable: &str, owners_low: &[String]) -> bool {
    let card_list = topic_tokens(&card_searchable.to_lowercase(), owners_low);
    let card_set: BTreeSet<&str> = card_list.iter().map(String::as_str).collect();
    if card_set.len() < 2 {
        return false;
    }
    let query_list = topic_tokens(query_low, owners_low);
    let query_set: BTreeSet<&str> = query_list.iter().map(String::as_str).collect();
    let overlap = card_set.iter().filter(|t| query_set.contains(**t)).count();
    if overlap < 2 {
        return false;
    }
    if overlap * 5 >= card_set.len() * 3 {
        return true;
    }
    let lead_hit = card_list.first().is_some_and(|lead| query_set.contains(lead.as_str()));
    lead_hit && overlap * 3 >= query_set.len() * 2
}

fn fold_excerpt(raw: &str, limit: usize) -> String {
    let flat: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn open_cards(global_dir: &Path) -> Vec<OpenCard> {
    let mut cards = Vec::new();
    for (ledger, is_decision) in [("owner-decisions.jsonl", true), ("owner-asks.jsonl", false)] {
        let held = oa_cards(global_dir, ledger);
        for (rid, row) in held.as_deref().into_iter().flatten() {
            let Some(obj) = row.as_object() else { continue };
            let field = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").trim();
            if field("filed_by") == "owner" || field("status") != "open" {
                continue;
            }
            let (label, searchable) = if is_decision {
                let title = field("title");
                let text = if title.is_empty() { field("ask") } else { title };
                (text.to_string(), text.to_string())
            } else {
                let do_text = field("do");
                let ask_text = field("ask");
                let label = if do_text.is_empty() { ask_text } else { do_text };
                let searchable = if !do_text.is_empty() && !ask_text.is_empty() {
                    format!("{do_text} {ask_text}")
                } else {
                    label.to_string()
                };
                (label.to_string(), searchable)
            };
            if label.is_empty() {
                continue;
            }
            cards.push(OpenCard { id: rid.clone(), label, searchable });
        }
    }
    cards.sort_by(|a, b| a.id.cmp(&b.id));
    cards
}

fn looks_like_owner_ask_or_reminder(low: &str, owners_low: &[String]) -> bool {
    if low.contains('?') {
        return true;
    }
    if owners_low.iter().any(|name| has_word_ci(low, name))
        || has_word_ci(low, "owner")
    {
        return true;
    }
    REMINDER_CUES.iter().any(|cue| low.contains(cue))
}

fn open_card_note(card: &OpenCard, owner: &str) -> (String, String) {
    let key = format!("open-card.{}", card.id);
    let text = format!(
        "[fleet open-card] card {} (\"{}\") is already open on {}'s page — do not repeat or remind him of it in pane text, headlines, or another ask; its card on his page is enough.",
        card.id,
        fold_excerpt(&card.label, 80),
        owner
    );
    (key, text)
}

fn open_card_notes(global_dir: &Path, text: &str) -> Vec<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Vec::new();
    }
    let cards = open_cards(global_dir);
    if cards.is_empty() {
        return Vec::new();
    }
    let owners = owner_names(&ChatSettings::new(global_dir));
    let owners_low: Vec<String> = owners.iter().map(|s| s.to_lowercase()).collect();
    let owner = owners.first().map(String::as_str).unwrap_or("the owner");
    let low = trimmed.to_lowercase();
    let mut matched: Vec<usize> = Vec::new();

    for (idx, card) in cards.iter().enumerate() {
        if card.id.len() >= MIN_CARD_ID_LEN && has_word_ci(&low, &card.id.to_lowercase()) {
            matched.push(idx);
            if matched.len() >= MAX_OPEN_CARD_HINTS {
                break;
            }
        }
    }

    if matched.len() < MAX_OPEN_CARD_HINTS && looks_like_owner_ask_or_reminder(&low, &owners_low) {
        let docs: Vec<&str> = cards.iter().map(|c| c.searchable.as_str()).collect();
        let hits = nearest_texts(trimmed, &docs, MAX_OPEN_CARD_HINTS);
        if let Some(top) = hits.first() {
            let floor = top.score * SIMILAR_SCORE_RATIO;
            for hit in hits {
                if hit.score < floor || !topic_matches_card(&low, &cards[hit.index].searchable, &owners_low) {
                    continue;
                }
                if !matched.contains(&hit.index) {
                    matched.push(hit.index);
                    if matched.len() >= MAX_OPEN_CARD_HINTS {
                        break;
                    }
                }
            }
        }
    }

    matched.into_iter().map(|i| open_card_note(&cards[i], owner)).collect()
}

/// The turn ended: keep the notes on the questions in its last text, or drop what the turn before left.
pub fn at_stop(env: &Env<'_>, s: &Settlement) {
    let (Some(session), Some(seat)) = (session(&s.payload), s.chat_name.as_ref()) else { return };
    let path = session_dir(env.global_dir, session).join(OWED);
    let text = s.payload.get("last_assistant_message").and_then(Value::as_str).unwrap_or("");
    let asker = Asker { global: env.global_dir.to_path_buf(), seats: env.state_root.to_path_buf(), seat: Some(seat.clone()), limit: None };
    let mut notes = turn_notes(&asker, text);
    notes.extend(open_card_notes(env.global_dir, text));
    if notes.is_empty() {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return;
    }
    let rows: Vec<Value> = notes.iter().map(|(key, text)| json!({"key": key, "text": text})).collect();
    let _ = atomic_write_no_sync(&path, Value::from(rows).to_string().as_bytes(), 0o600);
}

/// The kept notes this session was not given yet, with the mark that gives each once however often the question is put.
pub fn deliver(global_dir: &Path, state_root: &Path, payload: &Map<String, Value>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) {
    let Some(session) = session(payload) else { return };
    let path: PathBuf = session_dir(global_dir, session).join(OWED);
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&raw) else { return };
    for row in &rows {
        let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        let steer = steer(word("key"));
        if word("text").is_empty() || crate::facts::lane_stop::scope_spent(state_root, session, None, &steer) {
            continue;
        }
        let Ok(mark) = ValidatedEffect::from_value(&json!({"op": "mark_scope_note", "args": {"session": session, "agent": null, "steer": steer}})) else { continue };
        notes.push(word("text").to_string());
        after.push(mark);
    }
}
