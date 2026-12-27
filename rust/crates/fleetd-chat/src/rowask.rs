//! One question at the post door about a row that costs every reader: one that says nearly what the seat's own row
//! said a moment ago in the same place, or one longer than the seat's limit.
//!
//! What counts is what the seat said there within [`ONE_TEXT_S`], this row included, as ONE text.
//!
//! Only seats named by [`SETTING`] are asked. An unchanged retry answers an open ask immediately; different words
//! answer it after [`SAME_BREATH_S`], except a rewritten answer still over `<characters>` is asked a second time
//! (at most [`MAX_LONG_ASKS`] asks). What was said is kept whole in a file before the refusal; where that file cannot
//! be written the row goes.

use crate::postop::Poster;
use crate::store::{is_service_name, seat_key};
use fleetd_infra::scoped_words::pick;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// `<seat, family, tier or *>=<characters>/<seconds>` words; 0 turns that half off.
const SETTING: &str = "chat.row_ask";
/// Bare on a post: the word the refusal names. An unchanged retry answers the ask with or without it.
pub(crate) const FLAG: &str = "--again";
/// Two rows are near-equal when this share of the words of both is in each.
const ALIKE: f64 = 0.8;
/// The shortest time an ask stays open for the send that answers it.
const ASKED_FOR_S: u64 = 600;
/// Rows of one seat to one place under one parent count as one text for this long.
const ONE_TEXT_S: f64 = 60.0;
/// Other words this soon after an ask are the next piece of a script that sends several rows, not the seat's
/// answer: it has not read the ask yet.
const SAME_BREATH_S: u64 = 3;
/// The newest kept texts of one seat.
const KEPT_MAX: usize = 32;
/// How many times an overlong text (including a rewritten answer still over the limit) is asked before it goes.
const MAX_LONG_ASKS: u8 = 2;
/// How far back from a room file's end the seat's earlier rows are read.
const TAIL_BYTES: u64 = 512 * 1024;

fn limits(word: &str) -> Option<(usize, u64)> {
    let (chars, seconds) = word.split_once('/')?;
    Some((chars.parse().ok()?, seconds.parse().ok()?))
}

fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

fn alike(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    let both = a.intersection(b).count();
    let all = a.len() + b.len() - both;
    all > 0 && both as f64 >= ALIKE * all as f64
}

/// Reads `(digest, asks)` from an open mark file; a legacy single-line mark counts as 1 ask.
fn read_mark(mark: &Path) -> Option<(String, u8)> {
    // fail-open-allow: an unreadable mark names no words or ask count, so only its age says whether this row answers it.
    let raw = fs::read_to_string(mark).ok()?;
    let mut lines = raw.lines();
    let hash = lines.next()?.trim().to_string();
    let asks = lines.next().and_then(|s| s.trim().parse::<u8>().ok()).unwrap_or(1).max(1);
    Some((hash, asks))
}

/// The mark of one text, whitespace aside.
fn digest(text: &str) -> String {
    fleetd_infra::crypto::sha256_hex(text.split_whitespace().collect::<Vec<_>>().join(" ").as_bytes())
}

/// The id of an older row, or run of rows that were one text, of which `texts` says nearly the same again; with its time.
fn said_before<'a>(older: &'a [(&'a str, &'a str, f64)], texts: &[HashSet<String>]) -> Option<(&'a str, f64)> {
    let again = |text: &str| texts.iter().any(|t| alike(&words(text), t));
    let mut rest = older;
    while let Some((id, _, at)) = rest.first() {
        let one = rest.iter().take_while(|(_, _, t)| at - t < ONE_TEXT_S).count().max(1);
        if let Some((id, _, at)) = rest[..one].iter().find(|(_, text, _)| again(text)) {
            return Some((id, *at));
        }
        if one > 1 && again(&rest[..one].iter().rev().map(|(_, text, _)| *text).collect::<Vec<_>>().join("\n")) {
            return Some((id, *at));
        }
        rest = &rest[one..];
    }
    None
}

/// Why `row` is asked about before it goes to `target`; None when it goes.
pub(crate) fn ask(p: &Poster<'_>, row: &Map<String, Value>, target: &str) -> Option<String> {
    let set = p.settings.words(SETTING);
    let seat = p.me.name.as_str();
    if set.is_empty() || is_service_name(p.settings, seat) {
        return None;
    }
    let text = row.get("text").and_then(Value::as_str)?;
    let to = row.get("dm").and_then(Value::as_str);
    let owners = p.owner_names();
    let is_owner = |who: &str| owners.contains(&who.trim().trim_start_matches('@').to_lowercase());
    let to_owner = |get: &dyn Fn(&str) -> Option<String>| {
        get("dm").is_some_and(|who| is_owner(&who)) || get("rfrom").is_some_and(|who| is_owner(&who)) || get("text").is_some_and(|t| crate::address::mentions_any(&t, &owners))
    };
    if to_owner(&|key| row.get(key).and_then(Value::as_str).map(str::to_string)) {
        return None;
    }
    let record = fleetd_seats::carryoptin::record_of(Some(&p.store.global_dir), p.store.fleet_global(), seat).unwrap_or_default();
    let native = p.settings.foreign("seats.native_family");
    let named = fleetd_seats::profiles::Named::of(p.store.fleet_global(), seat, &record, native.as_ref().and_then(Value::as_str).or(Some("claude")));
    let (chars, seconds) = pick(set.iter().map(String::as_str), named.who(), limits)?;
    let folder = p.store.state_family_dir("row-ask").join(seat_key(seat));
    let mark = folder.join(format!("{}.asked", crate::store::slug(target)));
    let open = Duration::from_secs(seconds.max(ASKED_FOR_S));
    // The send that answers an ask goes, uses the ask up, and starts the seat's next text: what follows it is not added to it.
    let went = mark.with_extension("went");
    let age = fs::metadata(&mark).and_then(|m| m.modified()).ok().and_then(|at| SystemTime::now().duration_since(at).ok()).filter(|age| *age < open);
    let text_digest = digest(text);
    // fail-open-allow: a mark that does not read names no words or ask count, so only its age says whether this row answers it.
    let marked = age.map(|age| (age, read_mark(&mark)));
    if marked.as_ref().is_some_and(|(_, info)| info.as_ref().is_some_and(|(of, _)| of == &text_digest)) && fs::remove_file(&mark).is_ok() {
        // fail-open-allow: without this note the next row is counted with this one and may be asked once more.
        let _ = write(&went, text_digest.as_bytes());
        return None;
    }
    let parent = |r: &Value| r.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let place = to.map_or_else(|| format!("#{target}"), |to| format!("@{to}"));
    let now = crate::readop::now_epoch() as f64;
    let rows: Vec<_> = crate::postop::rows_from(&p.store.room_path(target), seat, TAIL_BYTES)
        .into_iter()
        .take_while(|(_, at)| *at >= now - ONE_TEXT_S.max(seconds as f64))
        .filter(|(before, _)| before.get("reply_to").and_then(parent) == row.get("reply_to").and_then(parent))
        .filter(|(before, _)| !to_owner(&|key| before.get(key).and_then(Value::as_str).map(str::to_string)))
        .collect();
    let field = |r: &Value, key: &str| r.get(key).and_then(Value::as_str).map(str::to_string).unwrap_or_default();
    let rows: Vec<(String, String, f64)> = rows.iter().map(|(r, at)| (field(r, "id"), field(r, "text"), *at)).collect();
    let rows: Vec<(&str, &str, f64)> = rows.iter().map(|(id, text, at)| (id.as_str(), text.as_str(), *at)).collect();
    // fail-open-allow: no note of an answered ask means that every row of the last minute counts.
    let settled = fs::read_to_string(&went).unwrap_or_default();
    // The pieces this row goes on from, newest first.
    let pieces = rows.iter().take_while(|(_, before, at)| *at > now - ONE_TEXT_S && digest(before) != settled).count();
    let (pieces, older) = rows.split_at(pieces);
    let whole = pieces.iter().rev().map(|(_, before, _)| *before).chain([text]).collect::<Vec<_>>().join("\n");
    let near = (seconds > 0)
        .then(|| {
            let older = &older[..older.iter().take_while(|(_, _, at)| *at >= now - seconds as f64).count()];
            pieces.iter().find(|(_, before, _)| alike(&words(before), &words(text))).map(|(id, _, at)| (*id, *at)).or_else(|| said_before(older, &[words(text), words(&whole)]))
        })
        .flatten();
    let long = pieces.iter().map(|(_, before, _)| before.chars().count()).sum::<usize>() + text.chars().count();
    let still_long = chars > 0 && long > chars;
    let mut second_long_ask = false;
    let mut next_asks: u8 = 1;
    if let Some((age, info)) = marked {
        if age >= Duration::from_secs(SAME_BREATH_S) {
            let prior_asks = info.map_or(MAX_LONG_ASKS, |(_, n)| n);
            if !still_long || prior_asks >= MAX_LONG_ASKS {
                if fs::remove_file(&mark).is_ok() {
                    // fail-open-allow: without this note the next row is counted with this one and may be asked once more.
                    let _ = write(&went, text_digest.as_bytes());
                    return None;
                }
            } else {
                second_long_ask = true;
                next_asks = prior_asks.saturating_add(1);
            }
        } else {
            // Same-breath piece of a script (< SAME_BREATH_S): does not answer the ask and does not spend Ask #2.
            next_asks = info.map_or(1, |(_, n)| n);
        }
    }
    let this = match pieces {
        [] => String::new(),
        [(id, ..)] => format!("This and your row {id} are one text of "),
        [..] => format!("This and your rows {} are one text of ", pieces.iter().rev().map(|(id, ..)| *id).collect::<Vec<_>>().join(", ")),
    };
    let why = if second_long_ask {
        let over = long - chars;
        let combined = if this.is_empty() { String::new() } else { format!("{this}{long} characters. ") };
        format!(
            "STILL TOO LONG: {long} chars, max {chars}, cut {over} more. Send 3 lines: what; sha; ask of whom. {combined}Do not split it ({SETTING}); detail goes on the task row. To send to {place}, retry unchanged or wait {SAME_BREATH_S} seconds before sending different words."
        )
    } else {
        match near {
            Some((id, at)) => format!(
                "fleet chat: not sent: your row {id} {}s ago in {place} says nearly the same: say only what is new, or repeat with {FLAG}.",
                (now - at).max(0.0) as i64
            ),
            // What to do stands first, with nothing before it: the seat's post script keeps 60 characters of the last line, 12
            // of them "NOT STORED: ".
            None if still_long => format!(
                "TOO LONG, send 3 lines: what; sha; ask of whom. {this}{long} characters, max {chars} a minute ({SETTING}). Do not split it; detail goes on the task row. To send to {place}, retry unchanged or wait {SAME_BREATH_S} seconds before sending different words."
            ),
            None => return None,
        }
    };
    // fail-open-allow: with nothing kept or no mark left a refusal would lose the words or repeat for ever, so the row goes.
    let kept = keep(&folder, &mark, text, next_asks).ok()?;
    Some(format!("{why}\n  Your words are kept whole in {kept}"))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fleetd_infra::fs::replace_atomic(path, bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{e:?}"))
}

/// Writes `text` and then the mark, drops the oldest kept texts, and answers the text's path.
fn keep(folder: &Path, mark: &Path, text: &str, asks: u8) -> Result<String, String> {
    fleetd_infra::fs::create_private_dirs(folder).map_err(|e| e.to_string())?;
    let file = folder.join(format!("{}.txt", crate::store::commit_stamp()));
    write(&file, text.as_bytes())?;
    write(mark, format!("{}\n{asks}", digest(text)).as_bytes())?;
    let mut kept: Vec<_> = fs::read_dir(folder)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "txt"))
        .collect();
    kept.sort();
    for old in kept.iter().take(kept.len().saturating_sub(KEPT_MAX)) {
        let _ = fs::remove_file(old);
    }
    Ok(file.display().to_string())
}
